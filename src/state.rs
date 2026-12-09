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
use tracing::{info, warn};

use crate::{
    batch::{Batch, Change},
    channel::{
        AcceptOutcome, BatchIngestError, ChannelEntry, Derivation, FinalEntry, PublishRecord,
        Statement, ZoneChain,
    },
    lez::{Block, StoredBlock},
    registry::{
        Adopted, BlockIngestError, EMPTY_ROOT, Finalized, LezChain, REGISTRY_FILE, Registry,
        parse_32, write_atomic,
    },
};

/// The LEZ block the channel's first batch starts at: LEZ's genesis, so a batch span is a span
/// of LEZ heights whatever block the LEZ channel is first read at.
pub const FIRST_LEZ_BLOCK_ID: u64 = lee::GENESIS_BLOCK_ID;

/// A state file past this size is warned about: the state is meant to stay small (bytes per
/// membership, per batch, per adopted block).
const STATE_FILE_WARN_BYTES: usize = 1 << 20;

/// The indexer decides a batch against the tree of the finalized LEZ blocks only.
impl Derivation for LezChain {
    fn derived_root_at(&self, to_lez_block_id: u64) -> Option<[u8; 32]> {
        self.final_registry().root_at(to_lez_block_id)
    }
}

/// Where the finality scan continues from: the Bedrock slot read up to, and the final
/// statement there (kept for inspection).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FinalityScanCursor {
    pub slot: u64,
    pub to_lez_block_id: u64,
    #[serde(with = "hex::serde")]
    pub root: [u8; 32],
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

/// A batch on the channel whose root LEZ has since contradicted: the tree mirrored from LEZ
/// says `derived` at its `to_lez_block_id`, the batch states `stated`.
#[derive(Debug, Clone, PartialEq)]
pub struct Contradicted {
    pub msg: [u8; 32],
    pub from_lez_block_id: u64,
    pub to_lez_block_id: u64,
    pub stated: [u8; 32],
    pub derived: [u8; 32],
}

/// A pending change as `zone.json` keeps it: the LEZ block that made it and the change, prost
/// in hex.
#[derive(Serialize, Deserialize)]
struct PendingChangeRecord {
    block: u64,
    change: String,
}

/// The zone channel side of the state (`zone.json`): the view and what goes with it. Small,
/// rewritten when it changed (the checkpoint moves with every Zone SDK block).
#[derive(Serialize, Deserialize)]
struct ZoneState {
    /// The registry's config PDA, base58: another registry's store is refused.
    registry: String,
    /// Depth of the Merkle tree whose roots the zone channel carries; a mismatch (or a legacy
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
    /// the block that made it: the next batch's content for the sequencer, the head's lead over
    /// the channel for the indexer; trimmed as the statement advances.
    pub pending_changes: Vec<(u64, Change)>,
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
}

impl NodeState {
    /// Open the state under `data_dir` (created when missing) for the registry whose config
    /// PDA is `config` on the registration program `registration`, for a node on the Zone
    /// channel `zone_channel_id` (a registry that names another channel is refused, from the
    /// files here and from the LEZ channel later). With `rebuild`, the mirror
    /// and the LEZ channel's checkpoint and view are dropped and read again from the LEZ
    /// channel, while the zone channel state is kept; an indexer then decides again the
    /// finalized batches the old tree parked, once the new tree reaches them. A parked batch
    /// that a later applied batch (a correction) already answered stays parked: the chain moved
    /// past it, deciding it again could only fail on its range.
    pub fn open(
        data_dir: &Path,
        registration: AccountId,
        config: AccountId,
        zone_channel_id: [u8; 32],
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
        let final_registry = Registry::open(data_dir, registration, config, zone_channel_id)?;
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

    /// A throwaway state, for tests: nothing is written.
    #[cfg(test)]
    pub fn open_temporary(indexer: bool) -> Result<Self> {
        use crate::lez::test_blocks::{REGISTRATION, ZONE_CHANNEL, config_account};
        let final_registry = Registry::new(REGISTRATION, config_account(), ZONE_CHANNEL);
        Self::from_parts(final_registry, StateFiles::none(), indexer)
    }

    fn from_parts(final_registry: Registry, files: StateFiles, indexer: bool) -> Result<Self> {
        let registry_id = final_registry.config_account().to_string();
        if let Some(zone) = &files.zone {
            if zone.registry != registry_id {
                bail!(
                    "{ZONE_FILE} follows registry {}, REGISTRY_ID says {registry_id}: another \
                     registry, or another data dir",
                    zone.registry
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
                    let bytes = hex::decode(&record.change).context("pending change is not hex")?;
                    let change = Change::decode(bytes.as_slice()).context("pending change")?;
                    Ok((record.block, change))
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
        };
        for (block_id, changes) in restored_view {
            state.add_pending(block_id, changes);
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
            registry: self.lez.final_registry().config_account().to_string(),
            tree_depth: Some(MEMBERSHIP_TREE_DEPTH),
            view: hex::encode(self.zone.encode_view()),
            scan_cursor: self.scan_cursor,
            own_pending: self.own_pending.iter().map(hex::encode).collect(),
            orphaned: self.orphaned,
            pending_changes: self
                .pending_changes
                .iter()
                .map(|(block, change)| PendingChangeRecord {
                    block: *block,
                    change: hex::encode(change.encode_to_vec()),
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
        self.lez_checkpoint = Some(lez_checkpoint_shape(checkpoint));
    }

    /// The tree at the newest adopted LEZ block: what the API serves and the sequencer batches.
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

    fn add_pending(&mut self, block_id: u64, changes: Vec<Change>) {
        if block_id > self.covered_to() {
            self.pending_changes
                .extend(changes.into_iter().map(|change| (block_id, change)));
        }
    }

    /// A LEZ block adopted on Bedrock (the SDK's `Extension` on the LEZ channel): onto the
    /// head; its changes after the head statement become pending. A block skipping blocks
    /// before it is deferred (said once) and applied by `retry_deferred_adopted` once the head
    /// reaches it. `Err` when it does not chain on the head for another reason (a lineage a
    /// `Conflict` is due for): nothing applied, the SDK reports the lineage again. `Err` too, an
    /// `AnotherZoneChannel` the caller must not pass over, when the block carries the
    /// registry's `Initialize` and it names another Zone channel than this node's.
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
    /// tier. A block skipping blocks before it is fatal: the LEZ channel's checkpoint ran ahead
    /// of the final tier, which only a rebuild mends. So is the registry's `Initialize` naming
    /// another Zone channel than this node's (`AnotherZoneChannel`).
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
                Ok(())
            }
            Finalized::AlreadyApplied => Ok(()),
            Finalized::Gap { expected } => bail!(
                "finalized LEZ block {} skips LEZ blocks {expected}..{}: the LEZ channel \
                 checkpoint is ahead of the final tier; start once with REBUILD_TREE=true",
                block.block_id(),
                block.block_id() - 1
            ),
        }
    }

    /// The applied batches whose root is not what the tree mirrored from LEZ says at their
    /// `to_lez_block_id`: statements LEZ has since contradicted, not corrected yet (a parked or
    /// superseded batch is decided already). An indexer parks on them once LEZ finality reaches
    /// them; the sequencer answers with a correction.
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
        final_batches
            .chain(view_batches)
            .filter(|(msg, _)| !superseded.contains(msg))
            .filter_map(|(msg, batch)| {
                let stated = Statement::from(&batch).root;
                let derived = self.head().root_at(batch.to_lez_block_id)?;
                (derived != stated).then_some(Contradicted {
                    msg,
                    from_lez_block_id: batch.from_lez_block_id,
                    to_lez_block_id: batch.to_lez_block_id,
                    stated,
                    derived,
                })
            })
            .collect()
    }

    /// The correction the channel needs, if any: the head statement's root is not the tree's
    /// root at its block (a Bedrock reorg replaced a LEZ block a batch covered, or a key
    /// published a wrong batch), so a batch from the first contradicted batch's block restates
    /// the tree from there up to the head: its changes take the tree the channel states before
    /// that batch to the head's tree. `None` while the channel's statements hold.
    pub fn correction_batch(&self) -> Option<Batch> {
        let statement = self.zone.head_statement()?;
        if self.head().root_at(statement.to_lez_block_id)? == statement.root {
            return None;
        }
        let from = self.contradicted().first()?.from_lez_block_id;
        let before = self.zone.state_before(from, false)?;
        let head = self.head();
        let target: BTreeMap<u64, [u8; 32]> = head.leaves();
        Some(Batch {
            from_lez_block_id: from,
            to_lez_block_id: head.lez_block_id,
            changes: before.changes_to(&target),
            root_after: head.root().to_vec(),
        })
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
        let mut batch = Batch {
            from_lez_block_id: covered_to + 1,
            to_lez_block_id: head.lez_block_id,
            changes: vec![],
            root_after: head.root().to_vec(),
        };
        for block in self.pending_changes.chunk_by(|(a, _), (b, _)| a == b) {
            let block_id = block[0].0;
            let mut longer = batch.clone();
            longer
                .changes
                .extend(block.iter().map(|(_, change)| change.clone()));
            if longer.encoded_len() > max_bytes && !batch.changes.is_empty() {
                // Stop before this block: the batch covers up to the block before it.
                batch.to_lez_block_id = block_id - 1;
                batch.root_after = head.root_at(block_id - 1).unwrap_or(*EMPTY_ROOT).to_vec();
                return Some(batch);
            }
            batch = longer;
        }
        Some(batch)
    }

    /// Whether `batch` would apply on the head of the channel: checked before publishing, so
    /// a batch this node would park never reaches Bedrock.
    pub fn would_apply(&self, batch: &Batch) -> Result<(), BatchIngestError> {
        let derivation = self.indexer.then_some(&self.lez as &dyn Derivation);
        self.zone.would_apply(batch, derivation)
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
            root: statement.map_or(*EMPTY_ROOT, |s| s.root),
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
                root: *EMPTY_ROOT,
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
                REGISTRATION, ZONE_CHANNEL, config_account, initialize, initialize_on, tree_id,
            },
        },
        registry::AnotherZoneChannel,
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
        open_on(dir, ZONE_CHANNEL, rebuild, indexer)
    }

    /// The same data dir opened by a node on the Zone channel `zone_channel_id`.
    fn open_on(
        dir: &Path,
        zone_channel_id: [u8; 32],
        rebuild: bool,
        indexer: bool,
    ) -> Result<NodeState> {
        NodeState::open(
            dir,
            REGISTRATION,
            config_account(),
            zone_channel_id,
            rebuild,
            indexer,
        )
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
        assert_eq!(batch.changes.len(), 1);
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
        assert!(heartbeat.changes.is_empty());
        state.record_publish(msg(2), msg(1), &heartbeat);
        assert_eq!(state.lineage().len(), 2);
        // Nothing LEZ contradicts; a batch stating another root at its block does not even
        // apply (its changes replay to the statement's root): parked in the view, decided, so
        // not among the contradicted (an applied batch LEZ contradicts is the correction's
        // case).
        assert!(state.contradicted().is_empty());
        let mut liar = heartbeat.clone();
        liar.root_after = vec![9; 32];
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
        let root_1 = state.head().root();
        let changes: Vec<Change> = state
            .pending_changes
            .iter()
            .map(|(_, c)| c.clone())
            .collect();
        let honest = Batch {
            from_lez_block_id: 1,
            to_lez_block_id: 1,
            changes: changes.clone(),
            root_after: root_1.to_vec(),
        };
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
        let early = Batch {
            from_lez_block_id: 2,
            to_lez_block_id: 3,
            changes: vec![],
            root_after: root_1.to_vec(),
        };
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
        let root_3 = state.head().root();
        let changes_3: Vec<Change> = state
            .pending_changes
            .iter()
            .map(|(_, c)| c.clone())
            .collect();
        let honest_3 = Batch {
            from_lez_block_id: 2,
            to_lez_block_id: 3,
            changes: changes_3,
            root_after: root_3.to_vec(),
        };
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
        assert_eq!(next.changes.len(), 1);
        state.would_apply(&next).unwrap();
        // Its changes are the finalized block's: the leaf is the third commitment's.
        assert_eq!(state.head().membership_at(0).map(|(id, _)| id[0]), Some(3));
    }

    #[test]
    fn test_a_store_of_another_registry_is_refused() {
        let dir = std::env::temp_dir().join(format!("zone-state-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut state = open(&dir, false, false).unwrap();
            state.save().unwrap();
        }
        let other = AccountId::new([9; 32]);
        assert!(NodeState::open(&dir, REGISTRATION, other, ZONE_CHANNEL, false, false).is_err());
        assert!(open(&dir, false, false).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The registry must belong to this node's Zone channel, in both modes and on both tiers.
    /// Its `Initialize` naming another channel stops the block where it is read, adopted or
    /// finalized, with nothing applied; on the node's own channel the same block applies. A
    /// restart on the same channel continues from the files, the new fields with them; a restart
    /// on another channel is refused, from `registry.json` or from the adopted blocks of
    /// `lez.json`.
    #[test]
    fn test_a_registry_of_another_zone_channel_stops_the_node() {
        let other_channel = [0x77; 32];
        let foreign = |messages: Vec<RegistryMessage>| {
            let mut all: Vec<RegistryMessage> = vec![initialize_on(other_channel).into()];
            all.extend(messages);
            Block {
                messages: all,
                ..block(2, vec![])
            }
        };
        let is_refusal = |outcome: Result<()>| {
            let error = outcome.expect_err("a registry of another Zone channel");
            let refused = error.downcast_ref::<AnotherZoneChannel>().unwrap();
            (refused.registry_channel, refused.node_channel) == (other_channel, ZONE_CHANNEL)
        };
        for indexer in [false, true] {
            let mut state = NodeState::open_temporary(indexer).unwrap();
            assert!(is_refusal(
                state.apply_lez_adopted(&foreign(vec![registered(1)]))
            ));
            assert!(is_refusal(
                state.apply_lez_finalized(&foreign(vec![registered(1)]))
            ));
            assert!(state.head().config().is_none());
            assert!(state.lez.final_registry().config().is_none());
            assert_eq!(state.head().lez_block_id, 0);
            assert!(state.lez.view().is_empty());
            assert!(state.pending_changes.is_empty());
            state
                .apply_lez_adopted(&block(1, vec![registered(1)]))
                .unwrap();
            assert_eq!(state.head().config().unwrap().zone_channel_id, ZONE_CHANNEL);
        }

        for indexer in [false, true] {
            let dir = dir(&format!("zone-channel-{indexer}"));
            {
                let mut state = open(&dir, false, indexer).unwrap();
                state
                    .apply_lez_finalized(&block(1, vec![registered(1)]))
                    .unwrap();
                state.save().unwrap();
            }
            {
                let state = open(&dir, false, indexer).unwrap();
                let config = state.head().config().unwrap();
                assert_eq!(config.zone_channel_id, ZONE_CHANNEL);
                assert_eq!(config.total_registrations, 1);
                let (_, membership) = state.head().membership_at(0).unwrap();
                assert_eq!(membership.state.holder, [4; 32]);
            }
            let error = open_on(&dir, other_channel, false, indexer)
                .err()
                .expect("a registry of another Zone channel");
            let refused = error.downcast_ref::<AnotherZoneChannel>().unwrap();
            assert_eq!(refused.registry_channel, ZONE_CHANNEL);
            assert_eq!(refused.node_channel, other_channel);
            assert!(open(&dir, false, indexer).is_ok());
            let _ = fs::remove_dir_all(&dir);
        }

        // The `Initialize` still among the adopted blocks: `lez.json` carries it, and a restart
        // on another channel is refused when the view is restored.
        let dir = dir("zone-channel-view");
        {
            let mut state = open(&dir, false, false).unwrap();
            state
                .apply_lez_adopted(&block(1, vec![registered(1)]))
                .unwrap();
            state.save().unwrap();
        }
        assert_eq!(open(&dir, false, false).unwrap().head().lez_block_id, 1);
        let error = open_on(&dir, other_channel, false, false)
            .err()
            .expect("a registry of another Zone channel");
        assert!(error.is::<AnotherZoneChannel>());
        let _ = fs::remove_dir_all(&dir);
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
            assert!(state.next_batch(MAX).unwrap().changes.is_empty());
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
        assert_eq!(contradicted[0].stated, Statement::from(&batch).root);
        assert_eq!(contradicted[0].derived, state.head().root());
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
        let leaf = |index: u64| state.head().membership_at(index).unwrap().1.rate_commitment;
        assert_eq!(
            correction.changes,
            vec![
                Change::insert(1, leaf(1).to_vec()),
                Change::insert(2, leaf(2).to_vec()),
            ]
        );
        assert_eq!(correction.root_after, state.head().root().to_vec());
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
        assert!(instead.changes.is_empty());
        assert!(matches!(
            state.would_apply(&instead),
            Err(BatchIngestError::HashMismatch { .. })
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
        assert_eq!(next.changes.len(), 1);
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
            let heartbeat = Batch {
                from_lez_block_id: 2,
                to_lez_block_id: 3,
                changes: vec![],
                root_after: state.head().root().to_vec(),
            };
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
            let leaf_0 = state.head().membership_at(0).unwrap().1.rate_commitment;
            let honest = Batch {
                from_lez_block_id: 1,
                to_lez_block_id: 1,
                changes: vec![Change::insert(0, leaf_0.to_vec())],
                root_after: state.head().root_at(1).unwrap().to_vec(),
            };
            assert!(matches!(
                state.apply_zone_finalized(entry(1, None, &honest), 10),
                Some(AcceptOutcome::Applied(_))
            ));
            // A batch stating another leaf 1 than LEZ gave: parked; the heartbeat after it too.
            let mut wrong_tree = ReplayTree::empty();
            wrong_tree.apply(&honest.changes).unwrap();
            wrong_tree.apply(&[Change::insert(1, vec![9; 32])]).unwrap();
            let wrong = Batch {
                from_lez_block_id: 2,
                to_lez_block_id: 2,
                changes: vec![Change::insert(1, vec![9; 32])],
                root_after: wrong_tree.root().to_vec(),
            };
            assert!(matches!(
                state.apply_zone_finalized(entry(2, Some(1), &wrong), 20),
                Some(AcceptOutcome::Parked(
                    BatchIngestError::DerivationMismatch { .. }
                ))
            ));
            let heartbeat = Batch {
                from_lez_block_id: 3,
                to_lez_block_id: 3,
                changes: vec![],
                root_after: wrong_tree.root().to_vec(),
            };
            assert!(matches!(
                state.apply_zone_finalized(entry(3, Some(2), &heartbeat), 30),
                Some(AcceptOutcome::Parked(_))
            ));
            state.save().unwrap();
            let truth = state.head().root();
            let correction = Batch {
                from_lez_block_id: 1,
                to_lez_block_id: 2,
                changes: state
                    .head()
                    .leaves()
                    .iter()
                    .map(|(index, leaf)| Change::insert(*index, leaf.to_vec()))
                    .collect(),
                root_after: truth.to_vec(),
            };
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
            assert_eq!(crate::http::roots_of(&state, 5).len(), 1);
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
        assert_eq!(state.zone.final_statement().unwrap().root, truth);
        assert_eq!(state.zone.superseded(), HashSet::from([[1; 32]]));
        let roots = crate::http::roots_of(&state, 5);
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
            state.head().root()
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
        assert_eq!(state.head().root(), root_before);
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
        assert_eq!(
            (seeded.slot, seeded.to_lez_block_id, seeded.root),
            (100, 0, *EMPTY_ROOT)
        );
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(msg(1), MsgId::root(), &first);
        state.apply_zone_finalized(entry(1, None, &first), 150);
        let moved = state.scan_cursor().unwrap();
        assert_eq!((moved.slot, moved.to_lez_block_id), (150, 1));
        assert_eq!(moved.root, Statement::from(&first).root);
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
        let two_changes = Batch {
            from_lez_block_id: 2,
            to_lez_block_id: 3,
            changes: vec![
                Change::insert(1, vec![0; 32]),
                Change::insert(2, vec![0; 32]),
            ],
            root_after: vec![0; 32],
        }
        .encoded_len();
        let cut = state.next_batch(two_changes).unwrap();
        assert_eq!((cut.from_lez_block_id, cut.to_lez_block_id), (2, 2));
        assert_eq!(cut.changes.len(), 3);
        assert_eq!(cut.root_after, state.head().root_at(2).unwrap().to_vec());
        assert!(state.would_apply(&cut).is_ok());
        let whole = state.next_batch(MAX).unwrap();
        assert_eq!((whole.from_lez_block_id, whole.to_lez_block_id), (2, 3));
        assert_eq!(whole.changes.len(), 4);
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
}
