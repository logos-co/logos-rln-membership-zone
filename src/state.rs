//! One node's state: the LEZ chain as the Zone SDK reports it (`LezChain`: the final tier on
//! disk, the adopted blocks replayed over it), the zone channel as the SDK reports it
//! (`ZoneChain`), the changes no batch carries yet, our own publishes, and the Zone SDK
//! checkpoints of both channels. It lives under the data dir in small pieces, each written only
//! when it changed: the zone channel (`zone.json`, plus `final.jsonl`, one line per finalized
//! entry, appended), the mirrored registry (`registry.json`) and the LEZ channel (`lez.json`:
//! the SDK checkpoint and the adopted LEZ blocks). The files are written in an order a crash
//! between two writes cannot break: the final tier of the zone channel first (what the Zone SDK
//! never reports again), then `zone.json`, then the registry, then the LEZ channel's checkpoint
//! and view (the SDK reports again what a checkpoint behind the registry has not passed, and
//! `zone.json` keeps the pending changes of a finalized block the registry has not saved yet).

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail};
use lb_core::mantle::ops::channel::MsgId;
use lee::AccountId;
use prost::Message as _;
use rln_layouts::MEMBERSHIP_TREE_DEPTH;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::{
    batch::{Batch, Change, FIRST_TREE_NUMBER, TreeChange, TreeEntry, group_by_tree},
    channel::{
        AcceptOutcome, BatchIngestError, ChannelEntry, Derivation, FinalEntry, PublishRecord,
        ZoneChain,
    },
    lez::{Block, StoredBlock},
    registry::{
        Adopted, BlockIngestError, EMPTY_ROOT, Finalized, LezChain, Mirror, REGISTRY_FILE,
        Registry, parse_32, short, write_atomic,
    },
};

/// The LEZ block the channel's first batch starts at: LEZ's genesis, so a batch span is a span
/// of LEZ heights whatever block the LEZ channel is first read at.
pub const FIRST_LEZ_BLOCK_ID: u64 = lee::GENESIS_BLOCK_ID;

/// A state file past this size is warned about: the state is meant to stay small (bytes per
/// membership, per batch, per adopted block).
const STATE_FILE_WARN_BYTES: usize = 1 << 20;

/// The indexer decides a batch against the trees of the finalized LEZ blocks only.
impl Derivation for LezChain {
    fn derived_roots_at(&self, to_lez_block_id: u64) -> Option<BTreeMap<[u8; 32], [u8; 32]>> {
        self.final_registry().roots_at(to_lez_block_id)
    }

    fn lez_read_to(&self) -> Option<(u64, u64)> {
        Some((
            self.final_registry().lez_block_id,
            self.final_read_to_slot(),
        ))
    }
}

/// The trees of the adopted LEZ blocks: what the sequencer checks a batch of its own against
/// before publishing it. A batch names only the trees it changes, so its replay alone cannot
/// tell a batch that leaves a change out.
struct Head<'a>(&'a Registry);

impl Derivation for Head<'_> {
    fn derived_roots_at(&self, to_lez_block_id: u64) -> Option<BTreeMap<[u8; 32], [u8; 32]>> {
        self.0.roots_at(to_lez_block_id)
    }
}

/// The first tree whose root differs between what the channel states (`stated`: the trees a
/// batch has named) and what LEZ derives (`derived`: the trees mirrored), with both roots: a
/// tree only one side knows counts as the empty tree on the other, and a named tree the
/// derivation does not mirror differs whatever its root.
fn first_difference(
    stated: &BTreeMap<[u8; 32], [u8; 32]>,
    derived: &BTreeMap<[u8; 32], [u8; 32]>,
) -> Option<([u8; 32], [u8; 32], [u8; 32])> {
    stated.keys().chain(derived.keys()).find_map(|tree_id| {
        let theirs = stated.get(tree_id).copied().unwrap_or(*EMPTY_ROOT);
        let ours = derived.get(tree_id).copied().unwrap_or(*EMPTY_ROOT);
        (theirs != ours || !derived.contains_key(tree_id)).then_some((*tree_id, theirs, ours))
    })
}

/// Where the finality scan continues from: the Bedrock slot read up to, and the LEZ block the
/// final statement covers to there (kept for inspection).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FinalityScanCursor {
    pub slot: u64,
    pub to_lez_block_id: u64,
}

/// Where a channel entry stands on Bedrock, the Zone SDK's words: `pending` (a publish of ours
/// no Bedrock block holds yet), `adopted` (in a Bedrock block on the current branch: the view)
/// or `finalized` (the final tier).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelStatus {
    Pending,
    Adopted,
    Finalized,
}

/// A batch on the channel a root of which LEZ has since contradicted: the tree of `tree_id`
/// mirrored from LEZ is at `derived` at the batch's `to_lez_block_id`, the channel states
/// `stated` there (the first such tree).
#[derive(Debug, Clone, PartialEq)]
pub struct Contradicted {
    pub msg: [u8; 32],
    pub from_lez_block_id: u64,
    pub to_lez_block_id: u64,
    pub tree_id: [u8; 32],
    pub stated: [u8; 32],
    pub derived: [u8; 32],
}

/// A pending change as `zone.json` keeps it: the LEZ block that made it, the registry's
/// `tree_id` in hex and the change, prost in hex.
#[derive(Serialize, Deserialize)]
struct PendingChangeRecord {
    block: u64,
    tree: String,
    change: String,
}

/// The zone channel side of the state (`zone.json`): the view and what goes with it. Small,
/// rewritten when it changed (the checkpoint moves with every Zone SDK block).
#[derive(Serialize, Deserialize)]
struct ZoneState {
    /// The config PDAs of the channel's registries, base58, sorted: a store of another set of
    /// registries is refused.
    registries: Vec<String>,
    /// Depth of the Merkle trees whose roots the zone channel carries; a mismatch (or a legacy
    /// file without one) is refused on start.
    #[serde(default)]
    tree_depth: Option<usize>,
    /// The view in its persisted form (`ZoneChain::encode_view`), hex.
    view: String,
    scan_cursor: Option<FinalityScanCursor>,
    /// Publishes of ours not seen in a Bedrock block yet, hex, in publish order.
    own_pending: Vec<String>,
    orphaned: u64,
    pending_changes: Vec<PendingChangeRecord>,
    /// Orphaned batches of ours whose publish again failed, prost in hex, in publish order: the
    /// tick publishes them before any new batch.
    #[serde(default)]
    to_republish: Vec<String>,
    /// The Zone SDK checkpoint on the zone channel, its `channel_notes` emptied.
    checkpoint: Option<Value>,
}

/// The LEZ channel side of the state (`lez.json`): the Zone SDK checkpoint on the LEZ channel
/// and the adopted LEZ blocks (not finalized yet).
#[derive(Default, Serialize, Deserialize)]
struct LezState {
    /// The Zone SDK checkpoint on the LEZ channel, its `channel_notes` emptied; `None` before
    /// the SDK reported a block, when a start begins at `LEZ_FIRST_SLOT`.
    checkpoint: Option<Value>,
    view: Vec<StoredBlock>,
}

/// The zone channel state file under a data dir.
pub const ZONE_FILE: &str = "zone.json";
/// The finalized entries of the zone channel under a data dir: one JSON line each, appended.
pub const FINAL_FILE: &str = "final.jsonl";
/// The LEZ channel checkpoint and the adopted LEZ blocks under a data dir.
pub const LEZ_FILE: &str = "lez.json";

/// What a data dir held when the state opened.
struct StateFiles {
    dir: Option<PathBuf>,
    zone: Option<ZoneState>,
    zone_bytes: Vec<u8>,
    final_entries: Vec<FinalEntry>,
    /// `final.jsonl` must be written whole at the next save: a torn line was dropped, or the
    /// entries were changed on the way in.
    final_rewrite: bool,
    lez: LezState,
    lez_bytes: Vec<u8>,
}

impl StateFiles {
    #[cfg(test)]
    fn none() -> Self {
        Self {
            dir: None,
            zone: None,
            zone_bytes: vec![],
            final_entries: vec![],
            final_rewrite: false,
            lez: LezState::default(),
            lez_bytes: vec![],
        }
    }

    fn read(dir: &Path) -> Result<Self> {
        let read = |name: &str| -> Result<Option<Vec<u8>>> {
            let path = dir.join(name);
            if !path.exists() {
                return Ok(None);
            }
            fs::read(&path)
                .map(Some)
                .with_context(|| format!("read {}", path.display()))
        };
        let zone_bytes = read(ZONE_FILE)?.unwrap_or_default();
        let zone = (!zone_bytes.is_empty())
            .then(|| serde_json::from_slice(&zone_bytes).context(ZONE_FILE))
            .transpose()?;
        let lez_bytes = read(LEZ_FILE)?.unwrap_or_default();
        let lez = if lez_bytes.is_empty() {
            LezState::default()
        } else {
            serde_json::from_slice(&lez_bytes).context(LEZ_FILE)?
        };
        // One finalized entry per line; a torn last line (a crash while appending) is dropped
        // with a warning and the file is written whole at the next save; the entry comes again
        // from the finality scan (the files are written final tier first, so the cursor is
        // still before it).
        let mut final_entries = vec![];
        let mut final_rewrite = false;
        if let Some(bytes) = read(FINAL_FILE)? {
            for (i, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<FinalEntry>(line) {
                    Ok(entry) => final_entries.push(entry),
                    Err(e) => {
                        warn!(
                            "{FINAL_FILE} line {}: {e}; the line and the rest are dropped",
                            i + 1
                        );
                        final_rewrite = true;
                        break;
                    }
                }
            }
        }
        Ok(Self {
            dir: Some(dir.to_path_buf()),
            zone,
            zone_bytes,
            final_entries,
            final_rewrite,
            lez,
            lez_bytes,
        })
    }
}

/// One node's state: the LEZ chain, the zone channel, the changes no batch carries yet, the
/// publishes in flight and the Zone SDK checkpoints, persisted under the data dir.
pub struct NodeState {
    /// The LEZ chain: the final tier on disk, the adopted blocks replayed over it.
    pub lez: LezChain,
    /// The channel: final tier and view.
    pub zone: ZoneChain,
    /// Changes of the LEZ blocks after the head statement, in derivation-rule order, each with
    /// the block that made it and its registry's tree: the next batch's content for the
    /// sequencer, the head's lead over the channel for the indexer; trimmed as the statement
    /// advances.
    pub pending_changes: Vec<(u64, TreeChange)>,
    /// Our own publishes not seen in a Bedrock block yet, in publish order.
    own_pending: Vec<[u8; 32]>,
    /// Publishes of ours a Bedrock reorg orphaned (the SDK's word), published again.
    orphaned: u64,
    /// Orphaned batches whose publish again failed, in publish order: the tick publishes them
    /// before any new batch, so their changes (trimmed from `pending_changes` when they were
    /// first published) reach the channel.
    to_republish: Vec<Batch>,
    scan_cursor: Option<FinalityScanCursor>,
    /// The Zone SDK checkpoint on the zone channel, as JSON, `channel_notes` emptied.
    checkpoint: Option<Value>,
    /// The Zone SDK checkpoint on the LEZ channel, as JSON, `channel_notes` emptied.
    lez_checkpoint: Option<Value>,
    /// The indexer decides every batch against its tree; the sequencer trusts its own.
    indexer: bool,
    /// Where the state files live; `None` for a temporary state, which persists nothing.
    state_dir: Option<PathBuf>,
    /// What `zone.json` and `lez.json` hold, so unchanged state is not written again.
    written_zone: Vec<u8>,
    written_lez: Vec<u8>,
    /// How many final entries `final.jsonl` holds, and whether an entry it holds changed (the
    /// derivation decided one) so the file is written whole again.
    final_written: usize,
    final_rewrite: bool,
    /// Adopted LEZ blocks that did not chain on the head because blocks before them were
    /// missing (the SDK reported them ahead of the finality of the same block, or out of
    /// order): by block id, in memory only, applied again after every LEZ channel block once the
    /// head reaches them, dropped once the final tier passes them.
    deferred: BTreeMap<u64, Block>,
    /// The finalized LEZ blocks skipped since this start (in memory only).
    lez_skipped: LezSkipped,
}

/// After this many finalized LEZ blocks skipped in a row the tier is reported as standing
/// (`ERROR`, and again every ten times as many).
const LEZ_SKIPPED_ALARM: u64 = 10;

/// The finalized LEZ blocks that did not extend the final tier: how many since this start, how
/// many since the tier last moved (a tier that stands while LEZ moves on holds a block LEZ
/// skipped, or files of different runs), and the newest one.
#[derive(Debug, Default, Clone, Serialize)]
pub struct LezSkipped {
    pub count: u64,
    pub since_final: u64,
    pub last: Option<SkippedBlock>,
}

/// A finalized LEZ block the final tier skipped.
#[derive(Debug, Clone, Serialize)]
pub struct SkippedBlock {
    pub lez_block_id: u64,
    #[serde(with = "hex::serde")]
    pub hash: [u8; 32],
    pub reason: String,
}

impl NodeState {
    /// Open the state under `data_dir` (created when missing) for the registries whose config
    /// PDAs are `configs` on the registration program `registration`. With `rebuild`, the mirror
    /// and the LEZ channel's checkpoint and view are dropped and read again from the LEZ
    /// channel, while the zone channel state is kept; an indexer then decides again the
    /// finalized batches the old tree parked, once the new tree reaches them. A parked batch
    /// that a later applied batch (a correction) already answered stays parked: the chain moved
    /// past it, deciding it again could only fail on its range.
    pub fn open(
        data_dir: &Path,
        registration: AccountId,
        configs: &[AccountId],
        rebuild: bool,
        indexer: bool,
    ) -> Result<Self> {
        fs::create_dir_all(data_dir).with_context(|| format!("create {}", data_dir.display()))?;
        if rebuild {
            for name in [REGISTRY_FILE, LEZ_FILE] {
                let path = data_dir.join(name);
                if path.exists() {
                    fs::remove_file(&path).with_context(|| format!("drop {}", path.display()))?;
                }
            }
            info!("the mirrored registry is dropped; it is read again from the LEZ channel");
        }
        let final_registry = Registry::open(data_dir, registration, configs)?;
        let mut files = StateFiles::read(data_dir)?;
        if rebuild && indexer {
            let answered = files
                .final_entries
                .iter()
                .rposition(|entry| entry.error.is_none() && entry.batch.is_some())
                .map_or(0, |last_applied| last_applied + 1);
            for entry in files.final_entries.iter_mut().skip(answered) {
                if let Some(error) = &entry.error
                    && !error.is_retryable()
                    && let Some(batch) = entry.batch()
                {
                    entry.error = Some(BatchIngestError::LezNotRead {
                        to: batch.to_lez_block_id,
                    });
                    files.final_rewrite = true;
                }
            }
        }
        Self::from_parts(final_registry, files, indexer)
    }

    /// A throwaway state of the tests' one registry: nothing is written.
    #[cfg(test)]
    pub fn open_temporary(indexer: bool) -> Result<Self> {
        Self::open_temporary_of(&[crate::lez::test_blocks::config_account()], indexer)
    }

    /// A throwaway state of the registries whose config PDAs are `configs`: nothing is written.
    #[cfg(test)]
    pub fn open_temporary_of(configs: &[AccountId], indexer: bool) -> Result<Self> {
        let final_registry = Registry::new(crate::lez::test_blocks::REGISTRATION, configs);
        Self::from_parts(final_registry, StateFiles::none(), indexer)
    }

    fn from_parts(final_registry: Registry, files: StateFiles, indexer: bool) -> Result<Self> {
        let registries = sorted_registries(&final_registry);
        if let Some(zone) = &files.zone {
            if zone.registries != registries {
                bail!(
                    "{ZONE_FILE} follows the registries [{}], REGISTRY_ID says [{}]: another set \
                     of registries is another Zone channel, or this is another data dir",
                    zone.registries.join(", "),
                    registries.join(", ")
                );
            }
            if zone.tree_depth != Some(MEMBERSHIP_TREE_DEPTH) {
                bail!(
                    "{ZONE_FILE} follows a depth-{} zone channel (expected \
                     {MEMBERSHIP_TREE_DEPTH}): use a fresh DATA_DIR on another Zone channel",
                    zone.tree_depth
                        .map_or_else(|| "unknown (legacy)".into(), |d| d.to_string())
                );
            }
        }
        let mut lez = LezChain::new(final_registry);
        // The adopted LEZ blocks of the last run: the SDK reports them again from the LEZ
        // checkpoint's LIB, minutes later; the file brings them back at once, their changes
        // pending again below.
        let blocks: Vec<Block> = files.lez.view.iter().map(Block::from_stored).collect();
        let restored_view = lez.restore_view(&blocks)?;
        let view = files
            .zone
            .as_ref()
            .map(|z| hex::decode(&z.view).context("view in zone.json"))
            .transpose()?
            .unwrap_or_default();
        let final_written = files.final_entries.len();
        let derivation = indexer.then_some(&lez as &dyn Derivation);
        let zone = ZoneChain::restore(FIRST_LEZ_BLOCK_ID, files.final_entries, &view, derivation)?;
        // A publish of ours is in flight only while the view holds it: `zone.json` may be
        // behind the final tier by one write.
        let held: HashSet<[u8; 32]> = zone.view().iter().map(|e| e.msg.into()).collect();
        let own_pending = files.zone.as_ref().map_or(Ok(vec![]), |z| {
            z.own_pending
                .iter()
                .map(|h| parse_32(h, "own_pending msg"))
                .filter(|msg| msg.as_ref().is_ok_and(|m| held.contains(m)))
                .collect::<Result<Vec<_>>>()
        })?;
        // The changes applied but not yet in a batch survive a restart with the tree they
        // changed, as far as the final tier goes (the adopted blocks bring theirs again below).
        let final_block_id = lez.final_registry().lez_block_id;
        let pending_changes = files.zone.as_ref().map_or(Ok(vec![]), |z| {
            z.pending_changes
                .iter()
                .filter(|record| record.block <= final_block_id)
                .map(|record| {
                    let tree_id = parse_32(&record.tree, "pending change tree_id")?;
                    let bytes = hex::decode(&record.change).context("pending change is not hex")?;
                    let change = Change::decode(bytes.as_slice()).context("pending change")?;
                    Ok((record.block, TreeChange { tree_id, change }))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let to_republish = files.zone.as_ref().map_or(Ok(vec![]), |z| {
            z.to_republish
                .iter()
                .map(|h| {
                    let bytes = hex::decode(h).context("batch to publish again is not hex")?;
                    Batch::decode(bytes.as_slice()).context("batch to publish again")
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let mut state = Self {
            lez,
            zone,
            pending_changes,
            own_pending,
            orphaned: files.zone.as_ref().map_or(0, |z| z.orphaned),
            to_republish,
            scan_cursor: files.zone.as_ref().and_then(|z| z.scan_cursor),
            checkpoint: files.zone.as_ref().and_then(|z| z.checkpoint.clone()),
            // A `lez.json` written before the shape was fixed is reduced on the way in too, so
            // the SDK never restores a LEZ tip.
            lez_checkpoint: files.lez.checkpoint.map(lez_checkpoint_shape),
            indexer,
            state_dir: files.dir,
            written_zone: files.zone_bytes,
            written_lez: files.lez_bytes,
            final_written,
            final_rewrite: files.final_rewrite,
            deferred: BTreeMap::new(),
            lez_skipped: LezSkipped::default(),
        };
        for (block_id, changes) in restored_view {
            state.add_pending(block_id, changes);
        }
        // The stored LEZ checkpoint is never ahead of the final tier (it is saved after it).
        if let Some(slot) = state.lez_checkpoint.as_ref().and_then(lib_slot_of) {
            state.lez.read_through(slot);
        }
        Ok(state)
    }

    /// Write what changed, in the order a crash between two writes leaves recoverable: the
    /// finalized entries appended to `final.jsonl` (the Zone SDK never reports them again),
    /// then `zone.json`, then the registry, then `lez.json` (a LEZ checkpoint behind the
    /// registry makes the SDK report blocks the final tier already holds, which it ignores;
    /// `zone.json` keeps the pending changes of a finalized block the registry has not saved
    /// yet). A temporary state writes nothing.
    pub fn save(&mut self) -> Result<()> {
        let Some(dir) = self.state_dir.clone() else {
            return Ok(());
        };
        self.save_final(&dir)?;
        let zone = ZoneState {
            registries: sorted_registries(self.lez.final_registry()),
            tree_depth: Some(MEMBERSHIP_TREE_DEPTH),
            view: hex::encode(self.zone.encode_view()),
            scan_cursor: self.scan_cursor,
            own_pending: self.own_pending.iter().map(hex::encode).collect(),
            orphaned: self.orphaned,
            pending_changes: self
                .pending_changes
                .iter()
                .map(|(block, pending)| PendingChangeRecord {
                    block: *block,
                    tree: hex::encode(pending.tree_id),
                    change: hex::encode(pending.change.encode_to_vec()),
                })
                .collect(),
            to_republish: self
                .to_republish
                .iter()
                .map(|batch| hex::encode(batch.encode_to_vec()))
                .collect(),
            checkpoint: self.checkpoint.clone(),
        };
        let bytes = serde_json::to_vec(&zone)?;
        if bytes != self.written_zone {
            write_sized(&dir.join(ZONE_FILE), &bytes)?;
            self.written_zone = bytes;
        }
        self.lez.persist()?;
        let lez = LezState {
            checkpoint: self.lez_checkpoint.clone(),
            view: self.lez.view().iter().map(Block::to_stored).collect(),
        };
        let bytes = serde_json::to_vec(&lez)?;
        if bytes != self.written_lez {
            write_sized(&dir.join(LEZ_FILE), &bytes)?;
            self.written_lez = bytes;
        }
        Ok(())
    }

    /// `final.jsonl`: the new entries appended, or the file written whole when an entry it
    /// holds changed (the derivation decided one) or a torn line was dropped on the way in.
    fn save_final(&mut self, dir: &Path) -> Result<()> {
        let final_entries = self.zone.final_entries();
        let path = dir.join(FINAL_FILE);
        if self.final_rewrite || final_entries.len() < self.final_written {
            let mut bytes = vec![];
            for entry in final_entries {
                serde_json::to_writer(&mut bytes, entry)?;
                bytes.push(b'\n');
            }
            write_sized(&path, &bytes)?;
            self.final_rewrite = false;
        } else if final_entries.len() > self.final_written {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            for entry in &final_entries[self.final_written..] {
                let mut line = serde_json::to_vec(entry)?;
                line.push(b'\n');
                file.write_all(&line)
                    .with_context(|| format!("append to {}", path.display()))?;
            }
        }
        self.final_written = final_entries.len();
        Ok(())
    }

    /// The size of every state file, for the start-up report.
    pub fn state_sizes(&self) -> Vec<(&'static str, u64)> {
        let Some(dir) = &self.state_dir else {
            return vec![];
        };
        [REGISTRY_FILE, ZONE_FILE, FINAL_FILE, LEZ_FILE]
            .into_iter()
            .map(|name| (name, fs::metadata(dir.join(name)).map_or(0, |m| m.len())))
            .collect()
    }

    pub fn checkpoint(&self) -> Option<&Value> {
        self.checkpoint.as_ref()
    }

    /// The Zone SDK checkpoint on the zone channel, kept without its `channel_notes`: the
    /// notes the channel owns on the ledger, which only a withdraw spends and this node never
    /// does; the SDK restores from a checkpoint without them (and the set can be large).
    pub fn set_checkpoint(&mut self, checkpoint: Value) {
        self.checkpoint = Some(without_notes(checkpoint));
    }

    pub fn lez_checkpoint(&self) -> Option<&Value> {
        self.lez_checkpoint.as_ref()
    }

    /// The Zone SDK checkpoint on the LEZ channel, reduced to what makes a restart fast: `lib`,
    /// `lib_slot` (the SDK backfills finalized history from there, not from `LEZ_FIRST_SLOT`) and
    /// `finalized_config`. Everything else is reset to a cold start's: `last_msg_id` to the root
    /// id, `pending_txs`, `channel_notes` and `funding` to empty. The SDK treats a checkpoint's
    /// `last_msg_id` as history it already knows (a restored message proves its ancestors were
    /// the view) and reports only what comes after it, while the zone's adopted view is its own
    /// and may lag the SDK's: a restored tip would hide the non-finalized lineage from the zone
    /// for good. With the root id the SDK reports the whole non-finalized lineage on its first
    /// live block, and `apply_lez_adopted` answers `AlreadyApplied` for the blocks the restored
    /// view holds. Saved after the registry, so a restart never finds it ahead of the final tier.
    /// The zone channel's checkpoint is kept whole (`set_checkpoint`): there `last_msg_id` is
    /// the parent of the next publish.
    pub fn set_lez_checkpoint(&mut self, checkpoint: Value) {
        // The finalized LEZ blocks the SDK reported up to its LIB are applied by now: the
        // final tier holds every LEZ block inscribed through that slot.
        if let Some(slot) = lib_slot_of(&checkpoint) {
            self.lez.read_through(slot);
        }
        self.lez_checkpoint = Some(lez_checkpoint_shape(checkpoint));
    }

    /// The registries at the newest adopted LEZ block: what the API serves and the sequencer
    /// batches.
    pub fn head(&self) -> &Registry {
        self.lez.head()
    }

    pub fn scan_cursor(&self) -> Option<FinalityScanCursor> {
        self.scan_cursor
    }

    /// The LEZ block the head statement covers to: the block before the first while no batch
    /// does.
    pub fn covered_to(&self) -> u64 {
        self.zone
            .head_statement()
            .map_or(FIRST_LEZ_BLOCK_ID.saturating_sub(1), |s| s.to_lez_block_id)
    }

    fn add_pending(&mut self, block_id: u64, changes: Vec<TreeChange>) {
        if block_id > self.covered_to() {
            self.pending_changes
                .extend(changes.into_iter().map(|change| (block_id, change)));
        }
    }

    /// A LEZ block adopted on Bedrock (the SDK's `Extension` on the LEZ channel): onto the
    /// head; its changes after the head statement become pending. A block skipping blocks
    /// before it is deferred (said once) and applied by `retry_deferred_adopted` once the head
    /// reaches it. `Err` when it does not chain on the head for another reason (a lineage a
    /// `Conflict` is due for): nothing applied, the SDK reports the lineage again.
    pub fn apply_lez_adopted(&mut self, block: &Block) -> Result<()> {
        match self.lez.apply_adopted(block)? {
            Adopted::Applied(changes) => {
                self.add_pending(block.block_id(), changes);
                Ok(())
            }
            Adopted::AlreadyApplied => Ok(()),
            Adopted::DoesNotChain(BlockIngestError::UnexpectedBlockId { expected, got })
                if got > expected =>
            {
                if !self.deferred.contains_key(&got) {
                    warn!(
                        "adopted LEZ block {got} skips LEZ blocks {expected}..{}: deferred until \
                         the head reaches it",
                        got - 1
                    );
                }
                self.deferred.insert(got, block.clone());
                Ok(())
            }
            Adopted::DoesNotChain(e) => Err(anyhow!(
                "adopted LEZ block {} does not chain on the head: {e}; not applied",
                block.block_id()
            )),
        }
    }

    /// The deferred adopted blocks the head has reached, applied in block order; the ones the
    /// final tier passed, or that do not chain any more, are dropped. Returns how many applied.
    pub fn retry_deferred_adopted(&mut self) -> Result<usize> {
        let final_block_id = self.lez.final_registry().lez_block_id;
        self.deferred.retain(|id, _| *id > final_block_id);
        let mut applied = 0;
        while let Some(id) = self.deferred.keys().next().copied() {
            if id > self.head().lez_block_id + 1 {
                break;
            }
            let block = self.deferred.remove(&id).expect("listed above");
            match self.lez.apply_adopted(&block)? {
                Adopted::Applied(changes) => {
                    self.add_pending(id, changes);
                    applied += 1;
                }
                Adopted::AlreadyApplied => {}
                Adopted::DoesNotChain(e) => {
                    warn!("deferred LEZ block {id} does not chain on the head: {e}; dropped");
                }
            }
        }
        Ok(applied)
    }

    /// A Bedrock reorg on the LEZ channel (the SDK's `Conflict`): the head is the final tier
    /// again, the pending changes of the adopted blocks go with it; the caller adopts the
    /// canonical lineage again.
    pub fn apply_lez_conflict(&mut self) {
        let final_block_id = self.lez.final_registry().lez_block_id;
        self.pending_changes
            .retain(|(block, _)| *block <= final_block_id);
        // The canonical lineage carries the whole view: nothing deferred is worth keeping.
        self.deferred.clear();
        self.lez.reset_to_final();
    }

    /// A LEZ block Bedrock finalized (the SDK's `finalized` on the LEZ channel): onto the final
    /// tier. One that does not extend the tier is skipped, as LEZ's nodes skip it, and counted
    /// (`lez_skipped`): never fatal, since a member of the LEZ committee can inscribe such a
    /// block at will. The checkpoint of the LEZ channel is saved after the registry, so a
    /// restart never finds it ahead of the tier: a gap here is the channel's, not ours.
    pub fn apply_lez_finalized(&mut self, block: &Block) -> Result<()> {
        match self.lez.apply_finalized(block)? {
            Finalized::Applied {
                changes,
                new_to_head,
                view_dropped,
            } => {
                if view_dropped {
                    // The adopted blocks from this id on left the head: so do their changes.
                    self.pending_changes
                        .retain(|(held, _)| *held < block.block_id());
                }
                if new_to_head {
                    self.add_pending(block.block_id(), changes);
                }
                self.lez_skipped.since_final = 0;
                Ok(())
            }
            Finalized::AlreadyApplied => Ok(()),
            Finalized::Skipped(reason) => {
                let skipped = &mut self.lez_skipped;
                skipped.count += 1;
                skipped.since_final += 1;
                skipped.last = Some(SkippedBlock {
                    lez_block_id: block.block_id(),
                    hash: block.hash(),
                    reason: reason.to_string(),
                });
                let (since, at) = (skipped.since_final, self.lez.final_registry().lez_block_id);
                warn!(
                    "finalized LEZ block {} ({}) does not extend the final tier at LEZ block \
                     {at}: {reason}; skipped, as LEZ's nodes skip a block that does not extend \
                     their tip ({since} since the tier last moved)",
                    block.block_id(),
                    short(&block.hash())
                );
                if since == LEZ_SKIPPED_ALARM || since % (10 * LEZ_SKIPPED_ALARM) == 0 {
                    error!(
                        "the final tier has stood at LEZ block {at} for {since} finalized LEZ \
                         blocks: either the tier holds a block LEZ itself skipped (this node \
                         executes nothing and cannot tell; compare LEZ block {} with a LEZ \
                         node), or registry.json and lez.json are of different runs \
                         (REBUILD_TREE=true reads the LEZ channel again)",
                        at
                    );
                }
                Ok(())
            }
        }
    }

    /// The finalized LEZ blocks that did not extend the final tier since this start.
    pub fn lez_skipped(&self) -> &LezSkipped {
        &self.lez_skipped
    }

    /// The applied batches after which a tree the channel states is not what the trees mirrored
    /// from LEZ are at their `to_lez_block_id`: statements LEZ has since contradicted, not
    /// corrected yet (a parked or superseded batch is decided already). The channel's roots
    /// after a batch are those of the batches it stands by up to it: a batch names only the
    /// trees it changes. An indexer parks on them once LEZ finality reaches them; the sequencer
    /// answers with a correction.
    pub fn contradicted(&self) -> Vec<Contradicted> {
        let superseded = self.zone.superseded();
        let final_batches = self
            .zone
            .final_entries()
            .iter()
            .filter(|f| f.error.is_none())
            .filter_map(|f| Some((f.msg, f.batch()?)));
        let view_batches = self
            .zone
            .view_outcomes()
            .filter(|(_, outcome)| outcome.is_ok())
            .filter_map(|(e, _)| Some((e.msg.into(), e.batch.clone()?)));
        let mut stated: BTreeMap<[u8; 32], [u8; 32]> = BTreeMap::new();
        final_batches
            .chain(view_batches)
            .filter(|(msg, _)| !superseded.contains(msg))
            .filter_map(|(msg, batch)| {
                for entry in &batch.entries {
                    if let (Some(tree_id), Some(root)) = (entry.tree(), entry.root()) {
                        stated.insert(tree_id, root);
                    }
                }
                let derived = self.head().roots_at(batch.to_lez_block_id)?;
                let (tree_id, theirs, ours) = first_difference(&stated, &derived)?;
                Some(Contradicted {
                    msg,
                    from_lez_block_id: batch.from_lez_block_id,
                    to_lez_block_id: batch.to_lez_block_id,
                    tree_id,
                    stated: theirs,
                    derived: ours,
                })
            })
            .collect()
    }

    /// A batch over LEZ blocks `from..=to` carrying `changes`: one entry per tree they change,
    /// in increasing `tree_id`, each with the root the head's mirror of that registry has at
    /// `to` (the empty tree's for a tree the head does not mirror, which a correction empties).
    fn batch_of(&self, from: u64, to: u64, changes: BTreeMap<[u8; 32], Vec<Change>>) -> Batch {
        let head = self.head();
        Batch {
            from_lez_block_id: from,
            to_lez_block_id: to,
            entries: changes
                .into_iter()
                .map(|(tree_id, changes)| TreeEntry {
                    tree_id: tree_id.to_vec(),
                    tree_number: FIRST_TREE_NUMBER,
                    changes,
                    root_after: head
                        .mirror_of_tree(&tree_id)
                        .and_then(|mirror| mirror.root_at(to))
                        .unwrap_or(*EMPTY_ROOT)
                        .to_vec(),
                })
                .collect(),
        }
    }

    /// The correction the channel needs, if any: a tree the head statement states is not that
    /// tree at its block (a Bedrock reorg replaced a LEZ block a batch covered, or a key
    /// published a wrong batch), so a batch from the first contradicted batch's block restates
    /// the trees from there up to the head: its changes take the trees the channel states
    /// before that batch to the head's trees. `None` while the channel's statements hold.
    pub fn correction_batch(&self) -> Option<Batch> {
        let statement = self.zone.head_statement()?;
        let derived = self.head().roots_at(statement.to_lez_block_id)?;
        first_difference(&self.zone.head_state().roots(), &derived)?;
        let from = self.contradicted().first()?.from_lez_block_id;
        let before = self.zone.state_before(from, false)?;
        let head = self.head();
        Some(self.batch_of(from, head.lez_block_id, before.changes_to(&head.leaves())))
    }

    /// The next batch: every LEZ block after the head statement up to the head, with the
    /// pending changes and the root after them; `None` when the head is already covered. When
    /// the changes would not fit one inscription of `max_bytes` (the era's bound, read from the
    /// node), the batch stops at the last LEZ block whose changes still fit (whole blocks, at
    /// least one) and the next batch continues from there.
    pub fn next_batch(&self, max_bytes: usize) -> Option<Batch> {
        let covered_to = self.covered_to();
        let head = self.head();
        if head.lez_block_id <= covered_to {
            return None;
        }
        let from = covered_to + 1;
        let over = |to: u64, changes: &[TreeChange]| {
            self.batch_of(from, to, group_by_tree(changes.iter().cloned()))
        };
        let mut taken: Vec<TreeChange> = vec![];
        for block in self.pending_changes.chunk_by(|(a, _), (b, _)| a == b) {
            let block_id = block[0].0;
            let mut longer = taken.clone();
            longer.extend(block.iter().map(|(_, change)| change.clone()));
            if over(head.lez_block_id, &longer).encoded_len() > max_bytes && !taken.is_empty() {
                // Stop before this block: the batch covers up to the block before it.
                return Some(over(block_id - 1, &taken));
            }
            taken = longer;
        }
        Some(over(head.lez_block_id, &taken))
    }

    /// Whether `batch` would apply on the head of the channel and leave every tree where this
    /// node's mirror has it at the batch's last block (the adopted LEZ blocks for the sequencer,
    /// the finalized ones for an indexer): checked before publishing, so a batch this node
    /// would park, or one that leaves a change out, never reaches Bedrock.
    pub fn would_apply(&self, batch: &Batch) -> Result<(), BatchIngestError> {
        if self.indexer {
            self.zone.would_apply(batch, Some(&self.lez))
        } else {
            self.zone.would_apply(batch, Some(&Head(self.head())))
        }
    }

    /// A batch of ours handed to the SDK: into the view on the parent it was built on.
    pub fn record_publish(&mut self, msg: MsgId, parent: MsgId, batch: &Batch) -> PublishRecord {
        let entry = ChannelEntry {
            msg,
            parent,
            batch: Some(batch.clone()),
        };
        let derivation = self.indexer.then_some(&self.lez as &dyn Derivation);
        let record = self.zone.record_publish(entry, derivation);
        // A stale publish chained on a parent the view moved past: no Bedrock block will ever
        // hold it, so nothing waits for it.
        if matches!(record, PublishRecord::Extended | PublishRecord::Skipped) {
            self.own_pending.push(msg.into());
        }
        self.trim_pending();
        record
    }

    /// Drops the publishes of ours recorded in flight that the view does not hold (a stale
    /// publish of an earlier run, which no Bedrock block will ever hold). Returns how many.
    pub fn drop_pending_not_in_view(&mut self) -> usize {
        let held: HashSet<[u8; 32]> = self.zone.view().iter().map(|e| e.msg.into()).collect();
        let before = self.own_pending.len();
        self.own_pending.retain(|m| held.contains(m));
        before - self.own_pending.len()
    }

    /// Sets the Zone SDK checkpoint's `last_msg_id` to `tip`, the channel's tip on chain, when
    /// it differs: the SDK restores the channel's tip from the checkpoint alone (and from the
    /// pending publishes it holds), never from the node, so a checkpoint whose tip fell behind
    /// would make it publish on a parent that is no longer the tip. The pending publishes the
    /// checkpoint holds take precedence over its tip at restore, so with nothing of ours in
    /// flight they are dropped too (a stale publish of an earlier run would stand as the tip).
    /// Returns whether the tip changed and how many pending publishes were dropped.
    pub fn align_checkpoint_tip(&mut self, tip: [u8; 32]) -> (bool, usize) {
        let idle = self.own_pending.is_empty();
        let Some(fields) = self.checkpoint.as_mut().and_then(Value::as_object_mut) else {
            return (false, 0);
        };
        let wanted = serde_json::to_value(MsgId::from(tip)).expect("a message id serializes");
        let tip_changed = fields.get("last_msg_id") != Some(&wanted);
        if tip_changed {
            fields.insert("last_msg_id".into(), wanted);
        }
        let pending = fields
            .get("pending_txs")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let dropped = if idle && pending > 0 {
            fields.insert("pending_txs".into(), json!([]));
            pending
        } else {
            0
        };
        (tip_changed, dropped)
    }

    /// Entries that entered the view (`ChannelUpdate::Extension`).
    pub fn apply_zone_extension(&mut self, adopted: Vec<ChannelEntry>) {
        let derivation = self.indexer.then_some(&self.lez as &dyn Derivation);
        self.zone.apply_extension(adopted, derivation);
        self.trim_pending();
    }

    /// The channel's tip on chain is one of our entries and the view holds entries after it:
    /// they are not on chain (a reorg while this node was down, which the Zone SDK never
    /// reported). Treated as orphaned: out of the view, their batches queued to publish again
    /// in order, the Zone SDK checkpoint moved back to the tip (it would chain on them
    /// otherwise). Returns how many left the view.
    pub fn reconcile_with_chain(&mut self, tip: [u8; 32]) -> usize {
        let canonical: Vec<ChannelEntry> = match self
            .zone
            .view()
            .iter()
            .position(|e| <[u8; 32]>::from(e.msg) == tip)
        {
            Some(at) => self.zone.view()[..=at].to_vec(),
            None => vec![],
        };
        self.mark_adopted_up_to(tip);
        let orphaned = self.apply_zone_conflict(canonical);
        self.to_republish
            .extend(orphaned.iter().filter_map(|e| e.batch.clone()));
        if let Some(fields) = self.checkpoint.as_mut().and_then(Value::as_object_mut) {
            fields.insert(
                "last_msg_id".into(),
                serde_json::to_value(MsgId::from(tip)).expect("a message id serializes"),
            );
            fields.insert("pending_txs".into(), json!([]));
        }
        orphaned.len()
    }

    /// The whole view at the new tip (`ChannelUpdate::Conflict`); returns the entries the reorg
    /// orphaned: the sequencer's own, to publish again (an indexer publishes nothing and counts
    /// nothing as orphaned).
    pub fn apply_zone_conflict(&mut self, canonical: Vec<ChannelEntry>) -> Vec<ChannelEntry> {
        let derivation = self.indexer.then_some(&self.lez as &dyn Derivation);
        let orphaned = self.zone.apply_conflict(canonical, derivation);
        if !self.indexer {
            self.orphaned += orphaned.len() as u64;
        }
        for entry in &orphaned {
            let msg: [u8; 32] = entry.msg.into();
            self.own_pending.retain(|m| *m != msg);
        }
        self.trim_pending();
        orphaned
    }

    /// Refuses the first finalized entry an indexer reads when it does not rest on the
    /// channel's root: the channel has messages from before the slot this node read it from
    /// (`ZONE_FIRST_SLOT`), so every batch it would decide lacks the ones before. The
    /// sequencer wrote the channel's first message itself and is not asked.
    pub fn check_channel_read_from_its_root(&self, entry: &ChannelEntry) -> Result<()> {
        if !self.indexer {
            return Ok(());
        }
        if let Some(unread) = self.zone.unread_history_before(entry) {
            bail!(
                "finalized channel entry msg {} rests on msg {}, which this node never read: \
                 the Zone channel has messages from before the slot it was read from; start \
                 again on an empty DATA_DIR with ZONE_FIRST_SLOT before the channel's first \
                 message (0 reads the channel from the chain's first block)",
                short(&entry.msg.into()),
                short(&unread.into())
            );
        }
        Ok(())
    }

    /// A finalized inscription of the channel (the SDK stream or the finality scan). A publish
    /// of ours the finalized lineage does not hold leaves the view: Bedrock orphaned it without
    /// a `Conflict`, so it is treated as one (counted, its batch queued to publish again) and
    /// nothing waits for it any more.
    pub fn apply_zone_finalized(
        &mut self,
        entry: ChannelEntry,
        l1_slot: u64,
    ) -> Option<AcceptOutcome> {
        let derivation = self.indexer.then_some(&self.lez as &dyn Derivation);
        let ours: Vec<(MsgId, Option<Batch>)> = self
            .zone
            .view()
            .iter()
            .filter(|e| self.own_pending.contains(&<[u8; 32]>::from(e.msg)))
            .map(|e| (e.msg, e.batch.clone()))
            .collect();
        let outcome = self.zone.apply_finalized(entry, l1_slot, derivation);
        let held: HashSet<[u8; 32]> = self.zone.view().iter().map(|e| e.msg.into()).collect();
        for (msg, batch) in ours {
            let msg: [u8; 32] = msg.into();
            if held.contains(&msg) || self.zone.final_entries().iter().any(|f| f.msg == msg) {
                continue;
            }
            self.orphaned += 1;
            if let Some(batch) = batch {
                self.to_republish.push(batch);
            }
        }
        self.own_pending.retain(|m| held.contains(m));
        let statement = self.zone.final_statement();
        self.scan_cursor = Some(FinalityScanCursor {
            slot: l1_slot.max(self.scan_cursor.map_or(0, |c| c.slot)),
            to_lez_block_id: statement
                .map_or(FIRST_LEZ_BLOCK_ID.saturating_sub(1), |s| s.to_lez_block_id),
        });
        self.trim_pending();
        outcome
    }

    /// The channel tip is one of our batches: it and every pending publish before it are in a
    /// Bedrock block. Returns the ones that just landed.
    pub fn mark_adopted_up_to(&mut self, tip: [u8; 32]) -> Vec<[u8; 32]> {
        let Some(at) = self.own_pending.iter().position(|m| *m == tip) else {
            return vec![];
        };
        self.own_pending.drain(..=at).collect()
    }

    /// Our newest publish not seen in a Bedrock block yet.
    pub fn in_flight(&self) -> Option<[u8; 32]> {
        self.own_pending.last().copied()
    }

    /// How many publishes of ours a Bedrock reorg orphaned (published again each time).
    pub fn orphaned_count(&self) -> u64 {
        self.orphaned
    }

    /// An orphaned batch whose publish again failed: the tick publishes it before any new
    /// batch.
    pub fn queue_republish(&mut self, batch: Batch) {
        self.to_republish.push(batch);
    }

    /// The oldest orphaned batch still to publish again, if any.
    pub fn next_republish(&self) -> Option<Batch> {
        self.to_republish.first().cloned()
    }

    /// The oldest orphaned batch is published: out of the queue.
    pub fn republished(&mut self) {
        if !self.to_republish.is_empty() {
            self.to_republish.remove(0);
        }
    }

    /// Whether this node decides the batches instead of publishing them.
    pub fn is_indexer(&self) -> bool {
        self.indexer
    }

    /// The finality scan read the finalized L1 blocks up to `slot`: the cursor moves there, so
    /// the next scan starts after it.
    pub fn scanned_to(&mut self, slot: u64) {
        if let Some(cursor) = &mut self.scan_cursor {
            cursor.slot = cursor.slot.max(slot);
        }
    }

    /// A cursor for a channel with no finalized entry yet, at the slot the Zone SDK starts
    /// from: the finality scan covers everything after it.
    pub fn seed_scan_cursor(&mut self, slot: u64) {
        if self.scan_cursor.is_none() {
            self.scan_cursor = Some(FinalityScanCursor {
                slot,
                to_lez_block_id: FIRST_LEZ_BLOCK_ID.saturating_sub(1),
            });
        }
    }

    /// The indexer replays again what the derivation could not decide: LEZ read further. A
    /// decision changes finalized entries already on disk, so `final.jsonl` is written whole
    /// again.
    pub fn retry_replays(&mut self) -> usize {
        let decided = self.zone.retry_replays(Some(&self.lez));
        if decided > 0 {
            self.final_rewrite = true;
        }
        self.trim_pending();
        decided
    }

    fn trim_pending(&mut self) {
        let to = self.covered_to();
        self.pending_changes.retain(|(block, _)| *block > to);
    }

    /// Whether `msg` is a publish of ours no Bedrock block holds yet.
    pub fn is_pending(&self, msg: &[u8; 32]) -> bool {
        self.own_pending.contains(msg)
    }

    /// Every entry of the channel in lineage order, final tier first then the view, with where
    /// it stands on Bedrock.
    pub fn lineage(&self) -> Vec<([u8; 32], ChannelStatus)> {
        let final_entries = self
            .zone
            .final_entries()
            .iter()
            .map(|f| (f.msg, ChannelStatus::Finalized));
        let view = self.zone.view().iter().map(|e| {
            let msg: [u8; 32] = e.msg.into();
            let status = if self.is_pending(&msg) {
                ChannelStatus::Pending
            } else {
                ChannelStatus::Adopted
            };
            (msg, status)
        });
        final_entries.chain(view).collect()
    }
}

/// The config PDAs of a tier's registries, base58, sorted: what a state file is checked against.
fn sorted_registries(registry: &Registry) -> Vec<String> {
    let mut registries: Vec<String> = registry
        .mirrors()
        .iter()
        .map(|mirror: &Mirror| mirror.config_account().to_string())
        .collect();
    registries.sort_unstable();
    registries
}

/// The LIB slot of a Zone SDK checkpoint as JSON.
fn lib_slot_of(checkpoint: &Value) -> Option<u64> {
    checkpoint.get("lib_slot").and_then(Value::as_u64)
}

/// A Zone SDK checkpoint of the LEZ channel as JSON, reduced to its LIB and finalized config
/// (`set_lez_checkpoint`): `last_msg_id` the root id, `pending_txs`, `channel_notes` and
/// `funding` empty.
fn lez_checkpoint_shape(mut checkpoint: Value) -> Value {
    if let Some(fields) = checkpoint.as_object_mut() {
        fields.insert(
            "last_msg_id".into(),
            serde_json::to_value(MsgId::root()).expect("a message id serializes"),
        );
        for emptied in ["pending_txs", "channel_notes", "funding"] {
            fields.insert(emptied.into(), json!([]));
        }
    }
    checkpoint
}

/// A Zone SDK checkpoint as JSON with its `channel_notes` emptied.
fn without_notes(mut checkpoint: Value) -> Value {
    if let Some(fields) = checkpoint.as_object_mut() {
        fields.insert("channel_notes".into(), json!([]));
    }
    checkpoint
}

/// `write_atomic`, and a warning (at every write) when one state file is past
/// `STATE_FILE_WARN_BYTES`.
fn write_sized(path: &Path, bytes: &[u8]) -> Result<()> {
    if bytes.len() > STATE_FILE_WARN_BYTES {
        warn!(
            "{} is {} KB: the state should stay small, look at what grows",
            path.display(),
            bytes.len() / 1024
        );
    }
    write_atomic(path, bytes)
}

#[cfg(test)]
mod test {
    use common::HashType;
    use rln_layouts::Message;

    use super::*;
    use crate::{
        channel::ReplayTree,
        lez::{
            RegistryMessage,
            test_blocks::{
                REGISTRATION, config_account, initialize, mix_config_account, mix_initialize,
                mix_register, mix_tree_id, of_mix, tree_id,
            },
        },
    };

    /// No inscription bound in the tests: every batch fits.
    const MAX: usize = usize::MAX;

    /// A `Register` of commitment `n` that never expires within the tests' clock.
    fn registered(n: u8) -> RegistryMessage {
        let mut id_commitment = [0u8; 32];
        id_commitment[0] = n;
        Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: [4; 32],
            now_ms: u64::MAX / 2,
        }
        .into()
    }

    /// Block `block_id` at 1_000 ms; block 1 carries the registry's `Initialize` first.
    fn block(block_id: u64, messages: Vec<RegistryMessage>) -> Block {
        let mut all = vec![];
        if block_id == 1 {
            all.push(initialize().into());
        }
        all.extend(messages);
        Block {
            header: common::block::BlockHeader {
                block_id,
                prev_block_hash: HashType([0; 32]),
                hash: HashType([0; 32]),
                timestamp: 1_000,
            },
            messages: all,
            inconsistencies: 0,
            reverted: 0,
        }
    }

    fn msg(n: u8) -> MsgId {
        MsgId::from([n; 32])
    }

    fn open(dir: &Path, rebuild: bool, indexer: bool) -> Result<NodeState> {
        NodeState::open(dir, REGISTRATION, &[config_account()], rebuild, indexer)
    }

    #[test]
    fn test_sequencer_builds_publishes_and_sees_its_batches_land() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        state.apply_lez_adopted(&block(2, vec![])).unwrap();
        assert_eq!(state.pending_changes.len(), 1);
        let batch = state.next_batch(MAX).unwrap();
        assert_eq!((batch.from_lez_block_id, batch.to_lez_block_id), (1, 2));
        assert_eq!(batch.changes().len(), 1);
        assert_eq!(
            state.record_publish(msg(1), MsgId::root(), &batch),
            PublishRecord::Extended
        );
        // Published: the changes are no longer pending, the head is covered, one in flight.
        assert!(state.pending_changes.is_empty());
        assert_eq!(state.covered_to(), 2);
        assert_eq!(state.next_batch(MAX), None);
        assert_eq!(state.in_flight(), Some([1; 32]));
        assert_eq!(state.lineage(), vec![([1; 32], ChannelStatus::Pending)]);
        // The channel tip is our batch: adopted.
        assert_eq!(state.mark_adopted_up_to([1; 32]), vec![[1; 32]]);
        assert_eq!(state.in_flight(), None);
        assert_eq!(state.lineage(), vec![([1; 32], ChannelStatus::Adopted)]);
        // Finality: into the final tier, the cursor moves.
        let entry = ChannelEntry {
            msg: msg(1),
            parent: MsgId::root(),
            batch: Some(batch.clone()),
        };
        assert!(matches!(
            state.apply_zone_finalized(entry, 500),
            Some(AcceptOutcome::Applied(_))
        ));
        assert_eq!(state.lineage(), vec![([1; 32], ChannelStatus::Finalized)]);
        assert_eq!(state.zone.final_entries()[0].l1_slot, 500);
        assert_eq!(state.scan_cursor().unwrap().slot, 500);
        assert_eq!(state.scan_cursor().unwrap().to_lez_block_id, 2);
        // The finality scan moves the cursor's slot forward only.
        state.scanned_to(900);
        assert_eq!(state.scan_cursor().unwrap().slot, 900);
        state.scanned_to(100);
        assert_eq!(state.scan_cursor().unwrap().slot, 900);
        assert_eq!(state.scan_cursor().unwrap().to_lez_block_id, 2);
        // A heartbeat carries the root on.
        state.apply_lez_adopted(&block(3, vec![])).unwrap();
        let heartbeat = state.next_batch(MAX).unwrap();
        assert!(heartbeat.changes().is_empty());
        state.record_publish(msg(2), msg(1), &heartbeat);
        assert_eq!(state.lineage().len(), 2);
        // Nothing LEZ contradicts; a batch stating another root at its block does not even
        // apply (its changes replay to the statement's root): parked in the view, decided, so
        // not among the contradicted (an applied batch LEZ contradicts is the correction's
        // case).
        assert!(state.contradicted().is_empty());
        let mut liar = heartbeat.clone();
        liar.set_entry(vec![], vec![9; 32]);
        state.apply_lez_adopted(&block(4, vec![])).unwrap();
        liar.from_lez_block_id = 4;
        liar.to_lez_block_id = 4;
        state.apply_zone_extension(vec![ChannelEntry {
            msg: msg(3),
            parent: msg(2),
            batch: Some(liar),
        }]);
        assert!(matches!(
            state.zone.view_outcomes().last().unwrap().1,
            Err(BatchIngestError::HashMismatch { .. })
        ));
        assert!(state.contradicted().is_empty());
        assert_eq!(state.covered_to(), 3);
    }

    #[test]
    fn test_reopen_keeps_the_channel_state_and_the_pending_changes() {
        let dir = std::env::temp_dir().join(format!("zone-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let batch;
        {
            let mut state = open(&dir, false, false).unwrap();
            // Finalized blocks persist with the registry; adopted ones persist as the view and
            // are replayed again on the next start (the SDK does not echo them).
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            batch = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &batch);
            state
                .apply_lez_finalized(&block(2, vec![registered(2)]))
                .unwrap();
            assert_eq!(state.pending_changes.len(), 1);
            state
                .apply_lez_adopted(&block(3, vec![registered(3)]))
                .unwrap();
            // Adopted block 5 with 4 missing: deferred, not applied; applied once block 4 is
            // adopted and the deferred ones are retried.
            state.apply_lez_adopted(&block(5, vec![])).unwrap();
            assert_eq!(state.head().lez_block_id, 3);
            assert_eq!(state.retry_deferred_adopted().unwrap(), 0);
            assert_eq!(state.pending_changes.len(), 2);
            state.apply_lez_adopted(&block(4, vec![])).unwrap();
            assert_eq!(state.retry_deferred_adopted().unwrap(), 1);
            assert_eq!(state.head().lez_block_id, 5);
            assert_eq!(state.lez.view().len(), 3);
            assert_eq!(state.pending_changes.len(), 2);
            state.set_checkpoint(
                json!({"lib": 7, "channel_notes": [{"note_id": "aa", "value": 5}]}),
            );
            state.set_lez_checkpoint(json!({"lib": 9, "channel_notes": [{"note_id": "bb"}]}));
            state.save().unwrap();
        }
        {
            let mut state = open(&dir, false, false).unwrap();
            assert_eq!(state.zone.view().len(), 1);
            assert_eq!(state.in_flight(), Some([1; 32]));
            assert_eq!(state.covered_to(), 1);
            // The final tier and the adopted blocks 3 to 5 over it (the deferred one included),
            // with the changes of block 2 and 3.
            assert_eq!(state.lez.final_registry().lez_block_id, 2);
            assert_eq!(state.head().lez_block_id, 5);
            assert_eq!(state.lez.view().len(), 3);
            assert_eq!(state.pending_changes.len(), 2);
            // The checkpoints come back without the channel notes, which this node never
            // spends.
            assert_eq!(
                state.checkpoint(),
                Some(&json!({"lib": 7, "channel_notes": []}))
            );
            // The LEZ one keeps the LIB alone: the tip is the root id, nothing pending.
            assert_eq!(
                state.lez_checkpoint(),
                Some(&json!({
                    "lib": 9,
                    "last_msg_id": serde_json::to_value(MsgId::root()).unwrap(),
                    "pending_txs": [],
                    "channel_notes": [],
                    "funding": [],
                }))
            );
            // The next batch continues from the view's statement up to the head.
            let next = state.next_batch(MAX).unwrap();
            assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (2, 5));
            // A Bedrock reorg on the LEZ channel: back to the final tier, the adopted blocks'
            // changes leave the pending ones until they are adopted again.
            state.apply_lez_conflict();
            assert_eq!(state.head().lez_block_id, 2);
            assert_eq!(state.pending_changes.len(), 1);
            state
                .apply_lez_adopted(&block(3, vec![registered(3)]))
                .unwrap();
            assert_eq!(state.pending_changes.len(), 2);
            // Finalize the first: reopen keeps the final tier.
            state.apply_zone_finalized(
                ChannelEntry {
                    msg: msg(1),
                    parent: MsgId::root(),
                    batch: Some(batch.clone()),
                },
                100,
            );
            state.save().unwrap();
        }
        {
            let state = open(&dir, false, false).unwrap();
            assert_eq!(state.zone.final_entries().len(), 1);
            assert_eq!(state.zone.final_statement().unwrap().to_lez_block_id, 1);
            assert_eq!(state.scan_cursor().unwrap().slot, 100);
            assert!(state.zone.view().is_empty());
            // The state on disk: four small files, one line per finalized entry.
            for name in [REGISTRY_FILE, ZONE_FILE, FINAL_FILE, LEZ_FILE] {
                assert!(dir.join(name).exists(), "{name}");
            }
            let lines = std::fs::read_to_string(dir.join(FINAL_FILE)).unwrap();
            assert_eq!(lines.lines().count(), 1);
            assert!(state.state_sizes().iter().all(|(_, size)| *size < 10_000));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_indexer_decides_batches_against_its_own_tree() {
        let mut state = NodeState::open_temporary(true).unwrap();
        // The indexer decides over the final tier: the blocks arrive finalized here.
        state
            .apply_lez_finalized(&block(1, vec![registered(1), registered(2)]))
            .unwrap();
        let root_1 = state.head().only().root();
        let changes: Vec<Change> = state
            .pending_changes
            .iter()
            .map(|(_, c)| c.change.clone())
            .collect();
        let honest = Batch::of(1, 1, changes.clone(), root_1.to_vec());
        // Adopted on the channel: applied, the pending changes are the head's lead no more.
        state.apply_zone_extension(vec![ChannelEntry {
            msg: msg(1),
            parent: MsgId::root(),
            batch: Some(honest.clone()),
        }]);
        assert!(state.zone.view_outcomes().next().unwrap().1.is_ok());
        assert_eq!(state.lineage()[0].1, ChannelStatus::Adopted);
        assert!(state.pending_changes.is_empty());
        // A batch for blocks the indexer has not read yet: it replays (a heartbeat keeps the
        // root), so only the derivation is missing; retryable, decided once LEZ is read.
        let early = Batch::of(2, 3, vec![], root_1.to_vec());
        state.apply_zone_extension(vec![ChannelEntry {
            msg: msg(2),
            parent: msg(1),
            batch: Some(early),
        }]);
        let outcome =
            |state: &NodeState, i: usize| state.zone.view_outcomes().nth(i).unwrap().1.clone();
        assert!(
            outcome(&state, 1)
                .as_ref()
                .is_err_and(BatchIngestError::is_retryable)
        );
        // Adopted, not finalized: the derivation waits.
        state.apply_lez_adopted(&block(2, vec![])).unwrap();
        state
            .apply_lez_adopted(&block(3, vec![registered(3)]))
            .unwrap();
        assert_eq!(state.retry_replays(), 0);
        state.apply_lez_finalized(&block(2, vec![])).unwrap();
        state
            .apply_lez_finalized(&block(3, vec![registered(3)]))
            .unwrap();
        assert_eq!(state.retry_replays(), 1);
        // Decided: block 3 registered someone, the tree mirrored from LEZ moved on.
        assert!(matches!(
            outcome(&state, 1),
            Err(BatchIngestError::DerivationMismatch { .. })
        ));
        // The head statement stays at the last applied batch.
        assert_eq!(state.covered_to(), 1);
        // A conflict replaces the parked entry by an honest one for the same blocks.
        let root_3 = state.head().only().root();
        let changes_3: Vec<Change> = state
            .pending_changes
            .iter()
            .map(|(_, c)| c.change.clone())
            .collect();
        let honest_3 = Batch::of(2, 3, changes_3, root_3.to_vec());
        let dropped = state.apply_zone_conflict(vec![
            ChannelEntry {
                msg: msg(1),
                parent: MsgId::root(),
                batch: Some(honest),
            },
            ChannelEntry {
                msg: msg(3),
                parent: msg(1),
                batch: Some(honest_3),
            },
        ]);
        assert_eq!(dropped.len(), 1);
        // The dropped entry was the sequencer's: an indexer counts nothing as orphaned.
        assert_eq!(state.orphaned_count(), 0);
        assert!(outcome(&state, 1).is_ok());
        assert_eq!(state.covered_to(), 3);
        assert_eq!(state.zone.head_root(), root_3);
        // A sequencer counts its own.
        let mut sequencer = NodeState::open_temporary(false).unwrap();
        sequencer.apply_lez_adopted(&block(1, vec![])).unwrap();
        let own = sequencer.next_batch(MAX).unwrap();
        sequencer.record_publish(msg(1), MsgId::root(), &own);
        assert_eq!(sequencer.apply_zone_conflict(vec![]).len(), 1);
        assert_eq!(sequencer.orphaned_count(), 1);
    }

    /// Block `block_id` with hash `hash` chaining on hash `prev`.
    fn chained(block_id: u64, prev: u8, hash: u8, messages: Vec<RegistryMessage>) -> Block {
        let mut b = block(block_id, messages);
        b.header.prev_block_hash = HashType([prev; 32]);
        b.header.hash = HashType([hash; 32]);
        b
    }

    /// Bedrock finalizes a LEZ block with another hash than the adopted one at its id, with
    /// no `Conflict` first: the view goes, and so do the pending changes derived from it; the
    /// next batch carries the finalized block's changes only.
    #[test]
    fn test_finality_dropping_the_view_drops_its_pending_changes() {
        let mut state = NodeState::open_temporary(false).unwrap();
        let b1 = chained(1, 0, 1, vec![]);
        state.apply_lez_adopted(&b1).unwrap();
        state.apply_lez_finalized(&b1).unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        // Adopted: block 2 registers leaf 0, block 3 registers leaf 1.
        state
            .apply_lez_adopted(&chained(2, 1, 2, vec![registered(1)]))
            .unwrap();
        state
            .apply_lez_adopted(&chained(3, 2, 3, vec![registered(2)]))
            .unwrap();
        assert_eq!(state.pending_changes.len(), 2);
        // Finalized: another block 2, registering leaf 0 for someone else.
        state
            .apply_lez_finalized(&chained(2, 1, 9, vec![registered(3)]))
            .unwrap();
        assert_eq!(state.head().lez_block_id, 2);
        assert_eq!(state.lez.view().len(), 0);
        assert_eq!(state.pending_changes.len(), 1);
        assert_eq!(state.pending_changes[0].0, 2);
        let next = state.next_batch(MAX).unwrap();
        assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (2, 2));
        assert_eq!(next.changes().len(), 1);
        state.would_apply(&next).unwrap();
        // Its changes are the finalized block's: the leaf is the third commitment's.
        assert_eq!(
            state.head().only().membership_at(0).map(|(id, _)| id[0]),
            Some(3)
        );
    }

    #[test]
    fn test_a_store_of_another_registry_is_refused() {
        let dir = std::env::temp_dir().join(format!("zone-state-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut state = open(&dir, false, false).unwrap();
            state.save().unwrap();
        }
        assert!(
            NodeState::open(&dir, REGISTRATION, &[AccountId::new([9; 32])], false, false).is_err()
        );
        assert!(open(&dir, false, false).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reorg drops a published batch and publishing it again fails: its changes left
    /// `pending_changes` when it was first published, so the batch waits in a queue the tick
    /// drains before any new batch, across a restart.
    #[test]
    fn test_a_dropped_batch_whose_republish_failed_waits_for_the_tick() {
        let dir =
            std::env::temp_dir().join(format!("zone-state-republish-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let batch;
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            batch = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &batch);
            assert!(state.pending_changes.is_empty());
            // The reorg drops it; the view is empty again and no new batch carries leaf 0.
            let dropped = state.apply_zone_conflict(vec![]);
            assert_eq!(dropped.len(), 1);
            assert_eq!(state.orphaned_count(), 1);
            assert!(state.in_flight().is_none());
            assert!(state.next_batch(MAX).unwrap().changes().is_empty());
            state.queue_republish(batch.clone());
            state.save().unwrap();
        }
        let mut state = open(&dir, false, false).unwrap();
        assert_eq!(state.next_republish(), Some(batch.clone()));
        // Published again: the same payload applies on the head, the queue is empty.
        assert!(state.would_apply(&batch).is_ok());
        assert_eq!(
            state.record_publish(msg(2), MsgId::root(), &batch),
            PublishRecord::Extended
        );
        state.republished();
        assert_eq!(state.next_republish(), None);
        assert_eq!(state.covered_to(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A Bedrock reorg on the LEZ channel replaces an adopted block the sequencer already
    /// batched (LEZ produced it again with other contents): the batch on the channel states a
    /// root the canonical lineage contradicts. The sequencer reports it and refuses to publish
    /// on top of it (`would_apply` fails on its own head), instead of publishing a root the
    /// channel replay cannot reach; the correction is RFC "Failure Handling": from the
    /// contradicted batch's block, on the tree the batch before it left.
    #[test]
    fn test_a_lez_reorg_contradicting_a_published_batch_is_reported_and_stops_the_batches() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        assert_eq!(
            state.record_publish(msg(1), MsgId::root(), &first),
            PublishRecord::Extended
        );
        state
            .apply_lez_adopted(&block(2, vec![registered(2)]))
            .unwrap();
        let batch = state.next_batch(MAX).unwrap();
        assert_eq!((batch.from_lez_block_id, batch.to_lez_block_id), (2, 2));
        assert_eq!(
            state.record_publish(msg(2), msg(1), &batch),
            PublishRecord::Extended
        );
        assert!(state.contradicted().is_empty());
        // The reorg: block 1 stays, block 2 comes back with another registration.
        state.apply_lez_conflict();
        assert_eq!(state.head().lez_block_id, 0);
        assert!(state.pending_changes.is_empty());
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        state
            .apply_lez_adopted(&block(2, vec![registered(3)]))
            .unwrap();
        // Block 2 is covered by the second batch, so its changes are not pending again; that
        // batch's root is not the tree's root at block 2 any more, the first batch stands.
        assert!(state.pending_changes.is_empty());
        let contradicted = state.contradicted();
        assert_eq!(contradicted.len(), 1);
        assert_eq!(contradicted[0].msg, [2; 32]);
        assert_eq!(
            (
                contradicted[0].from_lez_block_id,
                contradicted[0].to_lez_block_id
            ),
            (2, 2)
        );
        assert_eq!(contradicted[0].tree_id, tree_id());
        assert_eq!(contradicted[0].stated.to_vec(), batch.root_after());
        assert_eq!(contradicted[0].derived, state.head().only().root());
        assert!(state.next_batch(MAX).is_none());
        // The next block: a batch from the replay's root cannot reach the tree's root.
        state
            .apply_lez_adopted(&block(3, vec![registered(4)]))
            .unwrap();
        let next = state.next_batch(MAX).unwrap();
        assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (3, 3));
        assert!(matches!(
            state.would_apply(&next),
            Err(BatchIngestError::HashMismatch { .. })
        ));
        // The correction: from the contradicted batch's block to the head, on the tree the
        // first batch left: leaf 1 as LEZ has it now, and leaf 2. It applies, supersedes the
        // wrong batch alone, and the channel's statements hold again.
        let correction = state.correction_batch().unwrap();
        assert_eq!(
            (correction.from_lez_block_id, correction.to_lez_block_id),
            (2, 3)
        );
        let leaf = |index: u64| {
            state
                .head()
                .only()
                .membership_at(index)
                .unwrap()
                .1
                .rate_commitment
        };
        assert_eq!(
            correction.changes(),
            vec![
                Change::insert(1, leaf(1).to_vec()),
                Change::insert(2, leaf(2).to_vec()),
            ]
        );
        assert_eq!(correction.root_after(), state.head().only().root().to_vec());
        assert!(state.would_apply(&correction).is_ok());
        assert_eq!(
            state.record_publish(msg(3), msg(2), &correction),
            PublishRecord::Extended
        );
        assert_eq!(
            state.zone.superseded(),
            std::collections::HashSet::from([[2; 32]])
        );
        assert!(state.contradicted().is_empty());
        assert!(state.correction_batch().is_none());
        assert_eq!(state.covered_to(), 3);
        assert!(state.pending_changes.is_empty());
        assert!(state.next_batch(MAX).is_none());
        // Life goes on: the next block batches as usual.
        state
            .apply_lez_adopted(&block(4, vec![registered(5)]))
            .unwrap();
        let next = state.next_batch(MAX).unwrap();
        assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (4, 4));
        assert!(state.would_apply(&next).is_ok());
    }

    /// A Bedrock reorg drops two published batches at once: they leave the view in order and
    /// go back in order, each on the one before (`Stale` when not), and no new batch can stand
    /// in for them, since their changes left `pending_changes` when they were first published.
    #[test]
    fn test_two_dropped_batches_go_back_in_order() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        state
            .apply_lez_adopted(&block(2, vec![registered(2)]))
            .unwrap();
        let second = state.next_batch(MAX).unwrap();
        assert_eq!((second.from_lez_block_id, second.to_lez_block_id), (2, 2));
        state.record_publish(msg(2), msg(1), &second);
        assert_eq!(state.mark_adopted_up_to([2; 32]), vec![[1; 32], [2; 32]]);
        assert_eq!(state.covered_to(), 2);
        // The reorg drops both.
        let dropped = state.apply_zone_conflict(vec![]);
        assert_eq!(
            dropped.iter().map(|e| e.msg).collect::<Vec<_>>(),
            vec![msg(1), msg(2)]
        );
        assert_eq!(state.orphaned_count(), 2);
        assert_eq!(state.covered_to(), 0);
        assert!(state.in_flight().is_none());
        // A new batch over the same span would carry no changes: it cannot replace them.
        let instead = state.next_batch(MAX).unwrap();
        assert_eq!((instead.from_lez_block_id, instead.to_lez_block_id), (1, 2));
        assert!(instead.changes().is_empty());
        assert!(matches!(
            state.would_apply(&instead),
            Err(BatchIngestError::DerivationMismatch { .. })
        ));
        // Published again in order, each on the one before.
        assert!(state.would_apply(&first).is_ok());
        assert_eq!(
            state.record_publish(msg(3), MsgId::root(), &first),
            PublishRecord::Extended
        );
        // The second on the root would be stale: the parent moved to the first.
        assert_eq!(
            state.record_publish(msg(4), MsgId::root(), &second),
            PublishRecord::Stale
        );
        assert!(state.would_apply(&second).is_ok());
        assert_eq!(
            state.record_publish(msg(5), msg(3), &second),
            PublishRecord::Extended
        );
        assert_eq!(state.covered_to(), 2);
        assert_eq!(state.in_flight(), Some([5; 32]));
        assert_eq!(
            state.lineage(),
            vec![
                ([3; 32], ChannelStatus::Pending),
                ([5; 32], ChannelStatus::Pending)
            ]
        );
        assert!(state.contradicted().is_empty());
    }

    /// A fresh data dir for a test, removed first.
    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zone-state-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn file(dir: &Path, name: &str) -> Vec<u8> {
        fs::read(dir.join(name)).unwrap()
    }

    fn entry(n: u8, parent: Option<u8>, batch: &Batch) -> ChannelEntry {
        ChannelEntry {
            msg: msg(n),
            parent: parent.map_or(MsgId::root(), msg),
            batch: Some(batch.clone()),
        }
    }

    /// `save` writes `zone.json` before `registry.json`: a crash between them leaves the
    /// registry a block behind, with the pending changes of that block in `zone.json` filtered
    /// out on the way in (`block > final`) and made again when the SDK finalizes the block
    /// again.
    #[test]
    fn test_the_pending_changes_of_a_finalized_block_survive_a_crash_before_the_registry_saved() {
        let dir = dir("crash-registry");
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            let first = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &first);
            state.save().unwrap();
            let registry_before = file(&dir, REGISTRY_FILE);
            state
                .apply_lez_finalized(&block(2, vec![registered(2)]))
                .unwrap();
            assert_eq!(state.pending_changes.len(), 1);
            state.save().unwrap();
            // The crash: zone.json is on disk, registry.json is the one from before.
            fs::write(dir.join(REGISTRY_FILE), registry_before).unwrap();
        }
        let mut state = open(&dir, false, false).unwrap();
        assert_eq!(state.lez.final_registry().lez_block_id, 1);
        assert!(state.pending_changes.is_empty());
        // The SDK finalizes block 2 again: its changes are pending again.
        state
            .apply_lez_finalized(&block(2, vec![registered(2)]))
            .unwrap();
        state.apply_lez_adopted(&block(3, vec![])).unwrap();
        let next = state.next_batch(MAX).unwrap();
        assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (2, 3));
        assert_eq!(next.changes().len(), 1);
        assert!(state.would_apply(&next).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// `save` appends `final.jsonl` before writing `zone.json`: a crash between them leaves a
    /// `zone.json` whose view and in-flight list still hold an entry the final tier has. The
    /// final tier wins: the entry leaves the view and the in-flight list.
    #[test]
    fn test_a_zone_json_behind_the_final_tier_defers_to_it() {
        let dir = dir("crash-zone");
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_adopted(&block(1, vec![registered(1)]))
                .unwrap();
            let first = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &first);
            state.apply_zone_finalized(entry(1, None, &first), 10);
            state
                .apply_lez_adopted(&block(2, vec![registered(2)]))
                .unwrap();
            let second = state.next_batch(MAX).unwrap();
            state.record_publish(msg(2), msg(1), &second);
            state.save().unwrap();
            let zone_before = file(&dir, ZONE_FILE);
            state.apply_zone_finalized(entry(2, Some(1), &second), 20);
            state.save().unwrap();
            // The crash: final.jsonl holds entry 2, zone.json is the one from before.
            fs::write(dir.join(ZONE_FILE), zone_before).unwrap();
        }
        let state = open(&dir, false, false).unwrap();
        assert_eq!(state.zone.final_entries().len(), 2);
        assert_eq!(state.zone.final_msg(), msg(2));
        assert!(state.zone.view().is_empty());
        assert_eq!(state.covered_to(), 2);
        assert!(state.in_flight().is_none());
        assert!(state.next_batch(MAX).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A torn last line of `final.jsonl` (a crash while appending) is dropped on the way in and
    /// the file is written whole at the next save, so nothing is appended onto the torn line.
    #[test]
    fn test_a_torn_final_jsonl_line_is_dropped_and_the_file_heals() {
        let dir = dir("torn");
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_adopted(&block(1, vec![registered(1)]))
                .unwrap();
            let first = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &first);
            state.apply_zone_finalized(entry(1, None, &first), 10);
            state.save().unwrap();
        }
        let mut torn = file(&dir, FINAL_FILE);
        torn.extend_from_slice(b"{\"msg\":\"ab");
        fs::write(dir.join(FINAL_FILE), torn).unwrap();
        {
            let mut state = open(&dir, false, false).unwrap();
            assert_eq!(state.zone.final_entries().len(), 1);
            state
                .apply_lez_adopted(&block(2, vec![registered(2)]))
                .unwrap();
            let second = state.next_batch(MAX).unwrap();
            state.record_publish(msg(2), msg(1), &second);
            state.apply_zone_finalized(entry(2, Some(1), &second), 20);
            state.save().unwrap();
        }
        let state = open(&dir, false, false).unwrap();
        assert_eq!(state.zone.final_entries().len(), 2);
        let lines = String::from_utf8(file(&dir, FINAL_FILE)).unwrap();
        assert_eq!(lines.lines().count(), 2);
        assert!(
            lines
                .lines()
                .all(|l| l.starts_with('{') && l.ends_with('}'))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The indexer's verdict on a finalized batch it had to wait for reaches the disk: the
    /// entry is written again without its error, so a restart replays it.
    #[test]
    fn test_a_decided_final_entry_is_written_again_on_disk() {
        let dir = dir("decided");
        {
            let mut state = open(&dir, false, true).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            let first = state.next_batch(MAX).unwrap();
            assert!(matches!(
                state.apply_zone_finalized(entry(1, None, &first), 10),
                Some(AcceptOutcome::Applied(_))
            ));
            let heartbeat = Batch::of(2, 3, vec![], state.head().only().root().to_vec());
            assert!(matches!(
                state.apply_zone_finalized(entry(2, Some(1), &heartbeat), 20),
                Some(AcceptOutcome::RetryableFailure(_))
            ));
            state.save().unwrap();
            state.apply_lez_finalized(&block(2, vec![])).unwrap();
            state.apply_lez_finalized(&block(3, vec![])).unwrap();
            assert_eq!(state.retry_replays(), 1);
            state.save().unwrap();
        }
        let state = open(&dir, false, true).unwrap();
        assert!(state.zone.final_entries()[1].error.is_none());
        assert_eq!(state.zone.final_statement().unwrap().to_lez_block_id, 3);
        assert!(state.zone.stall().is_none());
        assert_eq!(
            String::from_utf8(file(&dir, FINAL_FILE))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A frozen final tier (a parked batch, one parked after it) and the correction that ends
    /// the stall come back the same from disk: the stall is derived from the entries, the
    /// correction (one from the registry's first block, replayed on the empty tree) supersedes
    /// the first batch, the roots exclude the parked and the superseded.
    #[test]
    fn test_reopen_restores_a_frozen_final_tier_and_its_correction() {
        let dir = dir("frozen");
        let (truth, correction) = {
            let mut state = open(&dir, false, true).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            state
                .apply_lez_finalized(&block(2, vec![registered(2)]))
                .unwrap();
            let leaf_0 = state
                .head()
                .only()
                .membership_at(0)
                .unwrap()
                .1
                .rate_commitment;
            let honest = Batch::of(
                1,
                1,
                vec![Change::insert(0, leaf_0.to_vec())],
                state.head().only().root_at(1).unwrap().to_vec(),
            );
            assert!(matches!(
                state.apply_zone_finalized(entry(1, None, &honest), 10),
                Some(AcceptOutcome::Applied(_))
            ));
            // A batch stating another leaf 1 than LEZ gave: parked; the heartbeat after it too.
            let mut wrong_tree = ReplayTree::empty();
            wrong_tree.apply_changes(&honest.changes()).unwrap();
            wrong_tree
                .apply_changes(&[Change::insert(1, vec![9; 32])])
                .unwrap();
            let wrong = Batch::of(
                2,
                2,
                vec![Change::insert(1, vec![9; 32])],
                wrong_tree.root().to_vec(),
            );
            assert!(matches!(
                state.apply_zone_finalized(entry(2, Some(1), &wrong), 20),
                Some(AcceptOutcome::Parked(
                    BatchIngestError::DerivationMismatch { .. }
                ))
            ));
            let heartbeat = Batch::of(3, 3, vec![], wrong_tree.root().to_vec());
            assert!(matches!(
                state.apply_zone_finalized(entry(3, Some(2), &heartbeat), 30),
                Some(AcceptOutcome::Parked(_))
            ));
            state.save().unwrap();
            let truth = state.head().only().root();
            let correction = Batch::of(
                1,
                2,
                state
                    .head()
                    .only()
                    .leaves()
                    .iter()
                    .map(|(index, leaf)| Change::insert(*index, leaf.to_vec()))
                    .collect(),
                truth.to_vec(),
            );
            (truth, correction)
        };
        {
            let mut state = open(&dir, false, true).unwrap();
            let stall = state.zone.stall().unwrap();
            assert_eq!(
                (stall.msg, stall.l1_slot, stall.orphans_since),
                ([2; 32], 20, 1)
            );
            assert_eq!(state.zone.final_statement().unwrap().to_lez_block_id, 1);
            assert_eq!(
                crate::http::roots_of(&state, state.head().only(), 5).len(),
                1
            );
            assert!(matches!(
                state.apply_zone_finalized(entry(4, Some(3), &correction), 40),
                Some(AcceptOutcome::Applied(_))
            ));
            assert!(state.zone.stall().is_none());
            state.save().unwrap();
        }
        let state = open(&dir, false, true).unwrap();
        assert!(state.zone.stall().is_none());
        assert_eq!(state.zone.final_entries().len(), 4);
        assert_eq!(state.zone.head_root(), truth);
        assert_eq!(state.zone.superseded(), HashSet::from([[1; 32]]));
        let roots = crate::http::roots_of(&state, state.head().only(), 5);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].produced_by().msg_id, hex::encode([4; 32]));
        assert!(state.contradicted().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// `REBUILD_TREE` drops the mirror and the LEZ channel's checkpoint and view, keeps the
    /// zone channel state and its checkpoint, and derives the pending changes again from LEZ
    /// for the blocks the channel does not cover.
    #[test]
    fn test_rebuild_tree_keeps_the_channel_and_derives_the_tree_again() {
        let dir = dir("rebuild");
        let root_before = {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            state
                .apply_lez_finalized(&block(2, vec![registered(2)]))
                .unwrap();
            let first = state.next_batch(MAX).unwrap();
            state.record_publish(msg(1), MsgId::root(), &first);
            state.apply_zone_finalized(entry(1, None, &first), 10);
            state
                .apply_lez_adopted(&block(3, vec![registered(3)]))
                .unwrap();
            state.set_checkpoint(json!({"lib": 7}));
            state.set_lez_checkpoint(json!({"lib": 7}));
            state.save().unwrap();
            state.head().only().root()
        };
        let mut state = open(&dir, true, false).unwrap();
        assert_eq!(state.head().lez_block_id, 0);
        assert!(!dir.join(LEZ_FILE).exists());
        assert!(state.lez_checkpoint().is_none());
        assert_eq!(state.zone.final_entries().len(), 1);
        assert_eq!(state.covered_to(), 2);
        assert!(state.checkpoint().is_some());
        assert!(state.pending_changes.is_empty());
        // LEZ again: the covered blocks add nothing pending, the adopted one does.
        state
            .apply_lez_finalized(&block(1, vec![registered(1)]))
            .unwrap();
        state
            .apply_lez_finalized(&block(2, vec![registered(2)]))
            .unwrap();
        assert!(state.pending_changes.is_empty());
        state
            .apply_lez_adopted(&block(3, vec![registered(3)]))
            .unwrap();
        assert_eq!(state.pending_changes.len(), 1);
        assert_eq!(state.head().only().root(), root_before);
        let next = state.next_batch(MAX).unwrap();
        assert_eq!((next.from_lez_block_id, next.to_lez_block_id), (3, 3));
        assert!(state.would_apply(&next).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// An indexer whose old tree parked a batch (a decoder that skipped a transaction, say)
    /// decides it again after `REBUILD_TREE`: the verdict becomes a wait, the new tree decides.
    #[test]
    fn test_rebuild_tree_on_an_indexer_decides_the_parked_batches_again() {
        let dir = dir("redecide");
        let honest = {
            let mut sequencer = NodeState::open_temporary(false).unwrap();
            sequencer
                .apply_lez_adopted(&block(1, vec![registered(1)]))
                .unwrap();
            sequencer.next_batch(MAX).unwrap()
        };
        {
            // The old tree read block 1 wrong (another registration): the honest batch parks.
            let mut state = open(&dir, false, true).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(9)]))
                .unwrap();
            assert!(matches!(
                state.apply_zone_finalized(entry(1, None, &honest), 10),
                Some(AcceptOutcome::Parked(
                    BatchIngestError::DerivationMismatch { .. }
                ))
            ));
            state.save().unwrap();
        }
        {
            let mut state = open(&dir, true, true).unwrap();
            assert!(state.zone.final_entries()[0].is_waiting());
            assert!(state.zone.stall().is_none());
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            assert_eq!(state.retry_replays(), 1);
            assert!(state.zone.final_entries()[0].error.is_none());
            assert_eq!(state.zone.final_statement().unwrap().to_lez_block_id, 1);
            state.save().unwrap();
        }
        let state = open(&dir, false, true).unwrap();
        assert!(state.zone.final_entries()[0].error.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Finality on a lineage that does not hold our publishes (no `Conflict` came): they leave
    /// the view, nothing waits for them, and their batches are queued to publish again like
    /// orphaned ones.
    #[test]
    fn test_finality_on_another_lineage_orphans_the_publishes_in_flight() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        state
            .apply_lez_adopted(&block(2, vec![registered(2)]))
            .unwrap();
        let second = state.next_batch(MAX).unwrap();
        state.record_publish(msg(2), msg(1), &second);
        assert_eq!(state.in_flight(), Some([2; 32]));
        // Entry 7 on the root carries the first batch and finalizes: our entries are gone.
        assert!(matches!(
            state.apply_zone_finalized(entry(7, None, &first), 10),
            Some(AcceptOutcome::Applied(_))
        ));
        assert!(state.zone.view().is_empty());
        assert_eq!(state.zone.final_msg(), msg(7));
        assert!(state.in_flight().is_none());
        assert_eq!(state.orphaned_count(), 2);
        assert_eq!(state.covered_to(), 1);
        // Both go back to the queue in order; the first is covered by entry 7 already and
        // fails to apply (the tick drops it as any orphaned batch that no longer applies).
        assert_eq!(state.next_republish(), Some(first.clone()));
        state.republished();
        assert_eq!(state.next_republish(), Some(second.clone()));
        assert!(state.would_apply(&second).is_ok());
    }

    /// The finality scan cursor: seeded once at the slot the SDK starts from, moved forward
    /// only, untouched by an entry delivered again (the stream, then the finality scan).
    #[test]
    fn test_the_scan_cursor_is_seeded_once_and_moves_forward_only() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state.scanned_to(5);
        assert!(state.scan_cursor().is_none());
        state.seed_scan_cursor(100);
        state.seed_scan_cursor(200);
        let seeded = state.scan_cursor().unwrap();
        assert_eq!((seeded.slot, seeded.to_lez_block_id), (100, 0));
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        state.apply_zone_finalized(entry(1, None, &first), 150);
        let moved = state.scan_cursor().unwrap();
        assert_eq!((moved.slot, moved.to_lez_block_id), (150, 1));
        assert_eq!(
            state.apply_zone_finalized(entry(1, None, &first), 150),
            Some(AcceptOutcome::AlreadyApplied)
        );
        assert_eq!(state.scan_cursor(), Some(moved));
        state.scanned_to(120);
        assert_eq!(state.scan_cursor().unwrap().slot, 150);
        state.scanned_to(300);
        assert_eq!(state.scan_cursor().unwrap().slot, 300);
        // A batchless entry has no outcome, twice.
        let bare = ChannelEntry::new(msg(2), msg(1), &[]);
        assert_eq!(state.apply_zone_finalized(bare.clone(), 310), None);
        assert_eq!(state.apply_zone_finalized(bare, 310), None);
    }

    /// Corners: a channel tip that is not ours lands nothing; a checkpoint that is not an object
    /// is kept as it is; a canonical lineage listing an entry twice holds it once; the next
    /// batch stops where its changes stop fitting the inscription bound.
    #[test]
    fn test_state_corners() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        assert!(state.mark_adopted_up_to([9; 32]).is_empty());
        assert_eq!(state.in_flight(), Some([1; 32]));
        state.set_checkpoint(json!(5));
        assert_eq!(state.checkpoint(), Some(&json!(5)));
        let twice = vec![entry(1, None, &first), entry(1, None, &first)];
        assert!(state.apply_zone_conflict(twice).is_empty());
        assert_eq!(state.zone.view().len(), 1);
        // Three registrations in block 2, one in block 3, an inscription that holds two
        // changes: the batch covers block 2 whole (at least one block, over the size), the next
        // one block 3; a wider bound holds both.
        state
            .apply_lez_adopted(&block(2, vec![registered(2), registered(3), registered(4)]))
            .unwrap();
        state
            .apply_lez_adopted(&block(3, vec![registered(5)]))
            .unwrap();
        let two_changes = Batch::of(
            2,
            3,
            vec![
                Change::insert(1, vec![0; 32]),
                Change::insert(2, vec![0; 32]),
            ],
            vec![0; 32],
        )
        .encoded_len();
        let cut = state.next_batch(two_changes).unwrap();
        assert_eq!((cut.from_lez_block_id, cut.to_lez_block_id), (2, 2));
        assert_eq!(cut.changes().len(), 3);
        assert_eq!(
            cut.root_after(),
            state.head().only().root_at(2).unwrap().to_vec()
        );
        assert!(state.would_apply(&cut).is_ok());
        let whole = state.next_batch(MAX).unwrap();
        assert_eq!((whole.from_lez_block_id, whole.to_lez_block_id), (2, 3));
        assert_eq!(whole.changes().len(), 4);
        assert!(state.would_apply(&whole).is_ok());
    }

    /// `zone.json` records `tree_depth` and refuses a file written for another depth (or a legacy
    /// file without one).
    #[test]
    fn test_zone_json_refuses_mismatched_or_missing_tree_depth() {
        let dir = std::env::temp_dir().join(format!("zone-depth-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            state.save().unwrap();
        }
        let path = dir.join(ZONE_FILE);
        let mut raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["tree_depth"], MEMBERSHIP_TREE_DEPTH);
        // Round-trips cleanly at the matching depth.
        open(&dir, false, false).unwrap();
        // Refuses another depth.
        raw["tree_depth"] = json!(MEMBERSHIP_TREE_DEPTH - 1);
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(open(&dir, false, false).is_err());
        // Refuses a legacy file without `tree_depth`.
        raw.as_object_mut().unwrap().remove("tree_depth");
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(open(&dir, false, false).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
    /// A `Register` of commitment `n` in the tests' second registry.
    fn mix_registered(n: u8) -> RegistryMessage {
        of_mix(mix_register(n))
    }

    /// Block 1 of a Zone of two registries: both `Initialize`, then `messages`.
    fn first_of_two(messages: Vec<RegistryMessage>) -> Block {
        let mut all = vec![of_mix(mix_initialize())];
        all.extend(messages);
        block(1, all)
    }

    /// A throwaway state of the tests' two registries.
    fn two(indexer: bool) -> NodeState {
        NodeState::open_temporary_of(&[config_account(), mix_config_account()], indexer).unwrap()
    }

    fn root_of(state: &NodeState, config: AccountId) -> [u8; 32] {
        state.head().mirror(&config).unwrap().root()
    }

    /// One batch carries the changes of every registry: one entry per tree changed, in tree
    /// order, each with its own root; a registry nothing happened to has no entry; a
    /// heartbeat has none at all.
    #[test]
    fn test_one_batch_carries_the_changes_of_every_registry() {
        let mut state = two(false);
        state
            .apply_lez_adopted(&first_of_two(vec![registered(1), mix_registered(7)]))
            .unwrap();
        state
            .apply_lez_adopted(&block(2, vec![mix_registered(8)]))
            .unwrap();
        assert_eq!(state.pending_changes.len(), 3);
        let batch = state.next_batch(MAX).unwrap();
        assert_eq!((batch.from_lez_block_id, batch.to_lez_block_id), (1, 2));
        let mut in_order = vec![tree_id(), mix_tree_id()];
        in_order.sort_unstable();
        assert_eq!(
            batch
                .entries
                .iter()
                .map(|entry| entry.tree().unwrap())
                .collect::<Vec<_>>(),
            in_order
        );
        let relay = batch.entry(&tree_id()).unwrap();
        let mix = batch.entry(&mix_tree_id()).unwrap();
        assert_eq!((relay.changes.len(), mix.changes.len()), (1, 2));
        assert_eq!((relay.tree_number, mix.tree_number), (0, 0));
        assert_eq!(relay.root().unwrap(), root_of(&state, config_account()));
        assert_eq!(mix.root().unwrap(), root_of(&state, mix_config_account()));
        assert_eq!(state.would_apply(&batch), Ok(()));
        assert_eq!(
            state.record_publish(msg(1), MsgId::root(), &batch),
            PublishRecord::Extended
        );
        assert!(state.pending_changes.is_empty());
        assert_eq!(state.covered_to(), 2);
        // Block 3 changes the first registry alone: one entry, the other tree untouched.
        state
            .apply_lez_adopted(&block(3, vec![registered(2)]))
            .unwrap();
        let next = state.next_batch(MAX).unwrap();
        assert_eq!(next.entries.len(), 1);
        assert!(next.entry(&mix_tree_id()).is_none());
        assert_eq!(state.would_apply(&next), Ok(()));
        assert_eq!(
            state.record_publish(msg(2), msg(1), &next),
            PublishRecord::Extended
        );
        assert_eq!(
            state.zone.head_state().roots(),
            state.head().roots_at(3).unwrap()
        );
        // Block 4 changes nothing: a heartbeat names no tree.
        state.apply_lez_adopted(&block(4, vec![])).unwrap();
        let heartbeat = state.next_batch(MAX).unwrap();
        assert!(heartbeat.entries.is_empty());
        assert_eq!(state.would_apply(&heartbeat), Ok(()));
        assert_eq!(
            state.record_publish(msg(3), msg(2), &heartbeat),
            PublishRecord::Extended
        );
        assert!(state.contradicted().is_empty());
        assert!(state.correction_batch().is_none());
        assert_eq!(state.next_batch(MAX), None);
    }

    /// A batch cut to the inscription bound stops at a whole LEZ block and states every tree
    /// at that block; the next batch carries the rest.
    #[test]
    fn test_a_batch_cut_to_the_bound_states_every_tree_at_its_last_block() {
        let mut state = two(false);
        state
            .apply_lez_adopted(&first_of_two(vec![registered(1), mix_registered(7)]))
            .unwrap();
        state
            .apply_lez_adopted(&block(2, vec![registered(2), mix_registered(8)]))
            .unwrap();
        let whole = state.next_batch(MAX).unwrap();
        assert_eq!((whole.from_lez_block_id, whole.to_lez_block_id), (1, 2));
        assert_eq!(whole.change_count(), 4);
        let cut = state.next_batch(whole.encoded_len() - 1).unwrap();
        assert_eq!((cut.from_lez_block_id, cut.to_lez_block_id), (1, 1));
        assert_eq!(cut.change_count(), 2);
        for (tree, config) in [
            (tree_id(), config_account()),
            (mix_tree_id(), mix_config_account()),
        ] {
            let at_1 = state.head().mirror(&config).unwrap().root_at(1).unwrap();
            assert_eq!(cut.entry(&tree).unwrap().root().unwrap(), at_1);
            assert_ne!(at_1, root_of(&state, config));
        }
        assert_eq!(state.would_apply(&cut), Ok(()));
        state.record_publish(msg(1), MsgId::root(), &cut);
        let rest = state.next_batch(MAX).unwrap();
        assert_eq!((rest.from_lez_block_id, rest.to_lez_block_id), (2, 2));
        assert_eq!(rest.change_count(), 2);
        assert_eq!(state.would_apply(&rest), Ok(()));
        state.record_publish(msg(2), msg(1), &rest);
        assert_eq!(
            state.zone.head_state().roots(),
            state.head().roots_at(2).unwrap()
        );
        // A bound smaller than one block's changes still takes that block whole.
        let mut tight = two(false);
        tight
            .apply_lez_adopted(&first_of_two(vec![registered(1), mix_registered(7)]))
            .unwrap();
        tight
            .apply_lez_adopted(&block(2, vec![registered(2)]))
            .unwrap();
        let first = tight.next_batch(1).unwrap();
        assert_eq!((first.to_lez_block_id, first.change_count()), (1, 2));
    }

    /// A batch names only the trees it changes, so its replay alone cannot tell one that
    /// leaves a registry's change out: the sequencer checks its own batch against its mirrors
    /// before publishing, and refuses it.
    #[test]
    fn test_the_sequencer_does_not_publish_a_batch_that_leaves_a_registry_out() {
        let mut state = two(false);
        state
            .apply_lez_adopted(&first_of_two(vec![registered(1), mix_registered(7)]))
            .unwrap();
        let honest = state.next_batch(MAX).unwrap();
        assert_eq!(state.would_apply(&honest), Ok(()));
        let mut partial = honest.clone();
        partial
            .entries
            .retain(|entry| entry.tree() != Some(mix_tree_id()));
        assert!(matches!(
            state.would_apply(&partial),
            Err(BatchIngestError::DerivationMismatch { tree_id, .. })
                if tree_id == hex::encode(mix_tree_id())
        ));
        // Nor one that names a tree the Zone does not carry.
        let mut foreign = honest.clone();
        foreign.entries.push(TreeEntry {
            tree_id: vec![0xFF; 32],
            tree_number: FIRST_TREE_NUMBER,
            changes: vec![],
            root_after: EMPTY_ROOT.to_vec(),
        });
        assert!(matches!(
            state.would_apply(&foreign),
            Err(BatchIngestError::DerivationMismatch { tree_id, .. })
                if tree_id == "ff".repeat(32)
        ));
        // Nor one that ends past the adopted LEZ blocks.
        let mut ahead = honest;
        ahead.to_lez_block_id = 5;
        assert!(matches!(
            state.would_apply(&ahead),
            Err(BatchIngestError::LezNotRead { to: 5 })
        ));
    }

    /// A batch on the channel that leaves a registry's change out: the sequencer sees the
    /// contradiction on that tree and corrects it from the batch's first block; an indexer
    /// parks the batch and applies the correction on its frozen statement.
    #[test]
    fn test_a_batch_that_leaves_a_registry_out_is_contradicted_parked_and_corrected() {
        let first = first_of_two(vec![registered(1), mix_registered(7)]);
        let mut state = two(false);
        state.apply_lez_adopted(&first).unwrap();
        let honest = state.next_batch(MAX).unwrap();
        let mut partial = honest.clone();
        partial
            .entries
            .retain(|entry| entry.tree() != Some(mix_tree_id()));
        // Another holder of the key published it: it reaches the view from the channel.
        state.apply_zone_extension(vec![entry(1, None, &partial)]);
        assert_eq!(state.covered_to(), 1);
        let contradicted = state.contradicted();
        assert_eq!(contradicted.len(), 1);
        assert_eq!(
            (
                contradicted[0].msg,
                contradicted[0].tree_id,
                contradicted[0].stated,
                contradicted[0].derived
            ),
            (
                [1; 32],
                mix_tree_id(),
                *EMPTY_ROOT,
                root_of(&state, mix_config_account())
            )
        );
        // The correction starts at the first block, on no tree: it restates both.
        let correction = state.correction_batch().unwrap();
        assert_eq!(correction, honest);
        assert_eq!(state.would_apply(&correction), Ok(()));
        assert_eq!(
            state.record_publish(msg(2), msg(1), &correction),
            PublishRecord::Extended
        );
        assert!(state.contradicted().is_empty());
        assert!(state.correction_batch().is_none());
        assert_eq!(state.zone.superseded(), HashSet::from([[1; 32]]));
        assert_eq!(
            state.zone.head_state().roots(),
            state.head().roots_at(1).unwrap()
        );
        // The indexer, on finalized LEZ: the partial batch parks on the tree it left out.
        let mut indexer = two(true);
        indexer.apply_lez_finalized(&first).unwrap();
        assert!(matches!(
            indexer.apply_zone_finalized(entry(1, None, &partial), 10),
            Some(AcceptOutcome::Parked(BatchIngestError::DerivationMismatch { tree_id, .. }))
                if tree_id == hex::encode(mix_tree_id())
        ));
        assert!(indexer.zone.stall().is_some());
        assert!(indexer.zone.head_state().roots().is_empty());
        assert!(matches!(
            indexer.apply_zone_finalized(entry(2, Some(1), &correction), 20),
            Some(AcceptOutcome::Applied(entries)) if entries.len() == 2
        ));
        assert!(indexer.zone.stall().is_none());
        assert_eq!(
            indexer.zone.head_state().roots(),
            indexer.head().roots_at(1).unwrap()
        );
    }

    /// A correction after a wrong batch on one registry restates that tree and leaves the
    /// other out: its changes are those since the state the channel stands by.
    #[test]
    fn test_a_correction_names_only_the_trees_that_differ() {
        let mut state = two(false);
        state
            .apply_lez_adopted(&first_of_two(vec![registered(1), mix_registered(7)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        // LEZ block 2 registers in the mix registry; the batch on the channel states another
        // leaf there.
        state
            .apply_lez_adopted(&block(2, vec![mix_registered(8)]))
            .unwrap();
        let honest = state.next_batch(MAX).unwrap();
        let mut trees = state.zone.head_state().clone();
        let wrong_changes = vec![Change::insert(1, vec![9; 32])];
        trees.apply(&mix_tree_id(), &wrong_changes).unwrap();
        let wrong = Batch {
            from_lez_block_id: 2,
            to_lez_block_id: 2,
            entries: vec![TreeEntry {
                tree_id: mix_tree_id().to_vec(),
                tree_number: FIRST_TREE_NUMBER,
                changes: wrong_changes,
                root_after: trees.root_of(&mix_tree_id()).to_vec(),
            }],
        };
        state.apply_zone_extension(vec![entry(2, Some(1), &wrong)]);
        let contradicted = state.contradicted();
        assert_eq!(contradicted.len(), 1);
        assert_eq!(contradicted[0].tree_id, mix_tree_id());
        let correction = state.correction_batch().unwrap();
        assert_eq!(correction, honest);
        assert_eq!(correction.entries.len(), 1);
        assert!(correction.entry(&tree_id()).is_none());
        assert_eq!(
            state.record_publish(msg(3), msg(2), &correction),
            PublishRecord::Extended
        );
        assert_eq!(
            state.zone.head_state().roots(),
            state.head().roots_at(2).unwrap()
        );
        assert_eq!(state.zone.superseded(), HashSet::from([[2; 32]]));
    }

    /// The state files are of one set of registries: the pending changes come back with their
    /// trees whatever order the set is given in, and another set is refused by `zone.json` as
    /// by `registry.json`.
    #[test]
    fn test_the_state_files_are_of_one_set_of_registries() {
        let dir = dir("two-registries");
        let both = [config_account(), mix_config_account()];
        {
            let mut state = NodeState::open(&dir, REGISTRATION, &both, false, false).unwrap();
            state
                .apply_lez_finalized(&first_of_two(vec![registered(1), mix_registered(7)]))
                .unwrap();
            assert_eq!(state.pending_changes.len(), 2);
            state.save().unwrap();
        }
        let raw: Value = serde_json::from_slice(&file(&dir, ZONE_FILE)).unwrap();
        assert_eq!(raw["registries"].as_array().unwrap().len(), 2);
        assert_eq!(
            raw["pending_changes"][1]["tree"],
            json!(hex::encode(mix_tree_id()))
        );
        {
            let state =
                NodeState::open(&dir, REGISTRATION, &[both[1], both[0]], false, false).unwrap();
            assert_eq!(
                state
                    .pending_changes
                    .iter()
                    .map(|(block, change)| (*block, change.tree_id))
                    .collect::<Vec<_>>(),
                vec![(1, tree_id()), (1, mix_tree_id())]
            );
            assert_eq!(state.next_batch(MAX).unwrap().entries.len(), 2);
        }
        assert!(NodeState::open(&dir, REGISTRATION, &[config_account()], false, false).is_err());
        // Without the mirrors' file, `zone.json` alone still refuses another set.
        fs::remove_file(dir.join(REGISTRY_FILE)).unwrap();
        let refused = NodeState::open(&dir, REGISTRATION, &[config_account()], false, false);
        assert!(
            refused
                .err()
                .is_some_and(|e| e.to_string().contains(ZONE_FILE))
        );
        assert!(NodeState::open(&dir, REGISTRATION, &both, false, false).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// An indexer that joined a channel after its first message (a `ZONE_FIRST_SLOT` past it)
    /// refuses the first finalized entry it reads, naming the setting; one read from the
    /// channel's root goes on, and so does everything after the first final entry. The
    /// sequencer, which wrote the first message itself, is never asked.
    #[test]
    fn test_an_indexer_refuses_a_channel_read_from_after_its_first_message() {
        let heartbeat = Batch::of(1, 1, vec![], vec![]);
        let mut indexer = NodeState::open_temporary(true).unwrap();
        let late = indexer
            .check_channel_read_from_its_root(&entry(5, Some(4), &heartbeat))
            .unwrap_err()
            .to_string();
        assert!(late.contains("ZONE_FIRST_SLOT"), "{late}");
        assert!(late.contains("never read"), "{late}");
        // Nothing was applied by the refusal.
        assert!(indexer.zone.final_entries().is_empty());
        assert!(
            indexer
                .check_channel_read_from_its_root(&entry(1, None, &heartbeat))
                .is_ok()
        );
        indexer.apply_zone_finalized(entry(1, None, &heartbeat), 10);
        assert_eq!(indexer.zone.final_entries().len(), 1);
        assert!(
            indexer
                .check_channel_read_from_its_root(&entry(9, Some(8), &heartbeat))
                .is_ok()
        );
        let sequencer = NodeState::open_temporary(false).unwrap();
        assert!(
            sequencer
                .check_channel_read_from_its_root(&entry(5, Some(4), &heartbeat))
                .is_ok()
        );
    }

    /// A finalized LEZ block that does not extend the final tier (blocks missing before it,
    /// another parent, another block at the final block's id) is skipped and counted, as LEZ's
    /// nodes skip it: the node goes on, and the block that does extend the tier still applies.
    /// A member of the LEZ committee can inscribe such a block at will, so none of them may
    /// stop the node.
    #[test]
    fn test_a_finalized_lez_block_that_does_not_extend_the_tier_is_skipped_and_counted() {
        let mut state = NodeState::open_temporary(true).unwrap();
        state
            .apply_lez_finalized(&chained(1, 0, 1, vec![]))
            .unwrap();
        assert_eq!(state.lez_skipped().count, 0);
        // Blocks missing before it.
        state
            .apply_lez_finalized(&chained(3, 2, 3, vec![]))
            .unwrap();
        // Another parent.
        state
            .apply_lez_finalized(&chained(2, 7, 2, vec![registered(9)]))
            .unwrap();
        let skipped = state.lez_skipped().clone();
        assert_eq!((skipped.count, skipped.since_final), (2, 2));
        let last = skipped.last.unwrap();
        assert_eq!((last.lez_block_id, last.hash), (2, [2; 32]));
        assert!(
            last.reason.contains("not on the final block"),
            "{}",
            last.reason
        );
        assert_eq!(state.lez.final_registry().lez_block_id, 1);
        assert!(state.head().only().live().is_empty());
        // The block that extends the tier applies: the tier moves, the run of skips ends.
        state
            .apply_lez_finalized(&chained(2, 1, 2, vec![registered(1)]))
            .unwrap();
        assert_eq!(state.lez.final_registry().lez_block_id, 2);
        assert_eq!(state.head().only().live().len(), 1);
        assert_eq!(
            (state.lez_skipped().count, state.lez_skipped().since_final),
            (2, 0)
        );
        // Another block at the final block's id: said, the tier keeps the one it applied. The
        // same block again says nothing.
        state
            .apply_lez_finalized(&chained(2, 1, 8, vec![registered(5)]))
            .unwrap();
        state
            .apply_lez_finalized(&chained(2, 1, 2, vec![registered(1)]))
            .unwrap();
        let skipped = state.lez_skipped();
        assert_eq!((skipped.count, skipped.since_final), (3, 1));
        assert!(
            skipped
                .last
                .as_ref()
                .unwrap()
                .reason
                .contains("applied another block")
        );
        assert_eq!(state.head().only().live().len(), 1);
        // The chain goes on from the block the tier holds.
        state
            .apply_lez_finalized(&chained(3, 2, 3, vec![]))
            .unwrap();
        assert_eq!(state.lez.final_registry().lez_block_id, 3);
    }

    /// The indexer's derivation says how far it has read the finalized LEZ channel: the LEZ
    /// block of its final tier and the LIB slot of the newest LEZ channel checkpoint (never
    /// moved back, absent before the first one).
    #[test]
    fn test_the_lez_derivation_says_how_far_the_finalized_channel_was_read() {
        let mut state = NodeState::open_temporary(true).unwrap();
        assert_eq!(state.lez.lez_read_to(), Some((0, 0)));
        state
            .apply_lez_finalized(&chained(1, 0, 1, vec![]))
            .unwrap();
        state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": 700}));
        assert_eq!(state.lez.lez_read_to(), Some((1, 700)));
        state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": 650}));
        state.set_lez_checkpoint(json!({"lib": 9}));
        assert_eq!(state.lez.lez_read_to(), Some((1, 700)));
        // The sequencer's own head follows no finality: a batch past it only waits.
        assert_eq!(Head(state.head()).lez_read_to(), None);
    }

    /// An indexer, with its own mirror as the derivation: a final batch that ends far past
    /// anything LEZ holds waits while the LEZ channel is read up to the batch's Bedrock slot
    /// and a margin, then is parked as ahead of LEZ (the stall names it), and the batch after
    /// it, which continues the frozen tip, ends the stall. Before, that one batch kept every
    /// later one waiting for good, with nothing parked and no stall served.
    #[test]
    fn test_an_indexer_parks_a_batch_ahead_of_lez_and_the_next_batch_ends_the_stall() {
        use crate::channel::LEZ_AHEAD_MARGIN_SLOTS;
        let mut state = NodeState::open_temporary(true).unwrap();
        state
            .apply_lez_finalized(&block(1, vec![registered(1)]))
            .unwrap();
        state
            .apply_lez_finalized(&block(2, vec![registered(2)]))
            .unwrap();
        let leaf = |state: &NodeState, index: u64| {
            let mirror = state.head().only();
            mirror
                .membership_at(index)
                .unwrap()
                .1
                .rate_commitment
                .to_vec()
        };
        let root_at =
            |state: &NodeState, block: u64| state.head().only().root_at(block).unwrap().to_vec();
        let honest = Batch::of(
            1,
            1,
            vec![Change::insert(0, leaf(&state, 0))],
            root_at(&state, 1),
        );
        assert!(matches!(
            state.apply_zone_finalized(entry(1, None, &honest), 10),
            Some(AcceptOutcome::Applied(_))
        ));
        // Final in Bedrock slot 20, the LEZ channel read through slot 20: it may be early.
        let far = Batch::of(2, u64::MAX - 1, vec![], vec![]);
        state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": 20}));
        assert!(matches!(
            state.apply_zone_finalized(entry(2, Some(1), &far), 20),
            Some(AcceptOutcome::RetryableFailure(
                BatchIngestError::LezNotRead { .. }
            ))
        ));
        // The batch that continues the tip waits behind it.
        let next = Batch::of(
            2,
            2,
            vec![Change::insert(1, leaf(&state, 1))],
            root_at(&state, 2),
        );
        assert!(matches!(
            state.apply_zone_finalized(entry(3, Some(2), &next), 30),
            Some(AcceptOutcome::RetryableFailure(_))
        ));
        assert_eq!(state.retry_replays(), 0);
        assert!(state.zone.stall().is_none());
        // The LEZ channel is read past the margin and LEZ is still at block 2: ahead of LEZ.
        state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": 20 + LEZ_AHEAD_MARGIN_SLOTS}));
        assert_eq!(state.retry_replays(), 1);
        let stall = state.zone.stall().unwrap();
        assert_eq!(stall.msg, [2; 32]);
        assert!(matches!(
            stall.error,
            BatchIngestError::AheadOfLez {
                to,
                lez_block_id: 2,
                ..
            } if to == u64::MAX - 1
        ));
        assert_eq!(stall.l1_slot, 20);
        assert_eq!(state.zone.parked(), 1);
        // The next batch applies on the frozen tip: the stall is over, the wrong batch stays
        // parked.
        assert_eq!(state.retry_replays(), 1);
        assert!(state.zone.stall().is_none());
        assert_eq!(state.zone.final_statement().unwrap().to_lez_block_id, 2);
        assert_eq!(state.zone.parked(), 1);
        assert_eq!(
            state.zone.head_state().roots(),
            state.head().roots_at(2).unwrap()
        );
    }

    /// How far the finalized LEZ channel was read comes back from disk with the LEZ
    /// checkpoint (which is saved after the registry, so it is never ahead of the final
    /// tier): an indexer that restarts still knows when a batch is ahead of LEZ.
    #[test]
    fn test_reopen_restores_how_far_the_lez_channel_was_read() {
        let dir = dir("read-to");
        {
            let mut state = open(&dir, false, true).unwrap();
            state
                .apply_lez_finalized(&block(1, vec![registered(1)]))
                .unwrap();
            state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": 700}));
            state.save().unwrap();
        }
        let state = open(&dir, false, true).unwrap();
        assert_eq!(state.lez.lez_read_to(), Some((1, 700)));
        // A rebuild drops the mirror and the LEZ checkpoint together: nothing is read yet.
        drop(state);
        let rebuilt = open(&dir, true, true).unwrap();
        assert_eq!(rebuilt.lez.lez_read_to(), Some((0, 0)));
        let _ = fs::remove_dir_all(&dir);
    }
}
