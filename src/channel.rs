//! The zone channel as a consumer keeps it: a final tier (irreversible, from the finalized
//! inscriptions) and a head that is always the final state replayed over the view, the
//! unfinalized message lineage the Zone SDK reports. Every node holding the same view derives
//! the same head, and the parent of the next inscription is the view's last entry.
//!
//! A replay applies one batch the way LEZ applies one block: the batch must chain on the
//! statement (`from_lez_block_id` continues it), its changes must replay to its `root_after`,
//! and the derivation (the indexer's own tree mirrored from LEZ) must agree with that root. A
//! batch that fails parks: the statement freezes and every later entry parks after it.
//!
//! A correction (RFC "Failure Handling") is a batch that starts inside the span the channel
//! already covers: the sequencer says the channel's statements from that block on were wrong
//! (a Bedrock reorg replaced a LEZ block it had batched, or a key published a wrong batch) and
//! restates the tree from there. It must start right after a batch the channel still stands
//! by (one that ends at `from - 1` in the effective lineage, or the registry's first block,
//! where the tree is empty), its changes replay on that batch's tree, and it may not end
//! before the statement. It applies under the same checks (replay, derivation), moves a frozen
//! statement too, and supersedes every applied batch whose span it re-covers: their roots are
//! not valid any more. Its size is the changes since the first wrong batch, not the whole tree.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context as _, Result, anyhow, bail};
use borsh::{BorshDeserialize, BorshSerialize};
use lb_core::mantle::ops::channel::MsgId;
use prost::Message as _;
use rln::prelude::{PoseidonHash, RLNMerkleProof};
use serde::{Deserialize, Serialize};
use tracing::warn;
use zerokit_utils::merkle_tree::{OptimalMerkleTree, ZerokitMerkleTree};

use crate::{
    batch::{Batch, Change, Kind},
    registry::{empty_tree, fr_from_bytes_le, fr_to_bytes_le, proof_at, short},
};

/// One inscription on the channel's message lineage.
#[derive(Debug, Clone)]
pub struct ChannelEntry {
    pub msg: MsgId,
    pub parent: MsgId,
    /// `None` for an entry that carries no batch: an empty or undecodable payload.
    pub batch: Option<Batch>,
}

impl ChannelEntry {
    /// An entry from an inscription's payload; an empty or undecodable one carries no batch.
    pub fn new(msg: MsgId, parent: MsgId, payload: &[u8]) -> Self {
        Self {
            msg,
            parent,
            batch: (!payload.is_empty())
                .then(|| Batch::decode(payload).ok())
                .flatten(),
        }
    }
}

/// What the channel states so far: the LEZ block its newest applied batch covers to and the
/// root it states there; the next batch must chain on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Statement {
    pub to_lez_block_id: u64,
    #[serde(with = "hex::serde")]
    pub root: [u8; 32],
}

impl From<&Batch> for Statement {
    fn from(batch: &Batch) -> Self {
        let mut root = [0u8; 32];
        if batch.root_after.len() == 32 {
            root.copy_from_slice(&batch.root_after);
        }
        Self {
            to_lez_block_id: batch.to_lez_block_id,
            root,
        }
    }
}

/// What recording one of our own publishes did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PublishRecord {
    /// The entry is in the view and its batch entered the head.
    Extended,
    /// The entry is in the view but the head did not gain its batch.
    Skipped,
    /// The view already holds the entry.
    AlreadyInView,
    /// The view moved past the entry's parent since the batch was built.
    Stale,
}

/// Why a batch does not apply on a statement: the batch's own checks, then the derivation's
/// (the two last variants).
#[derive(Debug, Clone, PartialEq, thiserror::Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum BatchIngestError {
    /// No batch, or a change that is not one (a leaf that is not 32 bytes, a change without a
    /// kind).
    #[error("Failed to deserialize the batch: {0}")]
    Deserialize(String),
    #[error("Unexpected block id: expected {expected}, got {got}")]
    UnexpectedBlockId { expected: u64, got: u64 },
    /// The changes replay to `computed`, the batch states `stated`.
    #[error("Hash mismatch: computed {computed}, stated {stated}")]
    HashMismatch { computed: String, stated: String },
    /// The tree mirrored from LEZ says `derived` at `to_lez_block_id`.
    #[error("Derivation mismatch: derived {derived}, stated {stated}")]
    DerivationMismatch { derived: String, stated: String },
    #[error("LEZ not read up to block {to} yet")]
    LezNotRead { to: u64 },
}

impl BatchIngestError {
    /// Whether the failure may pass later: the derivation has not read LEZ that far yet.
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::LezNotRead { .. })
    }
}

/// Outcome of feeding a batch to a statement.
#[derive(Debug, PartialEq)]
pub enum AcceptOutcome {
    /// Chained and applied; the statement advances.
    Applied(Vec<Change>),
    /// A duplicate re-delivery of an already-applied batch. No state change.
    AlreadyApplied,
    /// Did not chain or failed to apply; the statement stays frozen.
    Parked(BatchIngestError),
    /// Chained but failed to apply, possibly transiently ([`BatchIngestError::is_retryable`]);
    /// nothing recorded, statement and state untouched. The caller retries later.
    RetryableFailure(BatchIngestError),
}

/// Diagnostic record of the first batch that broke the final tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StallReason {
    #[serde(with = "hex::serde")]
    pub msg: [u8; 32],
    pub l1_slot: u64,
    pub error: BatchIngestError,
    /// Later finalized batches that could not apply since (parked after it, the statement
    /// being frozen).
    pub orphans_since: u64,
}

/// What the tree mirrored from LEZ is at a block: the indexer's own derivation (RFC
/// "Derivation Rules"). The sequencer has none (`None`): its batches are its own tree's roots.
pub trait Derivation {
    /// The tree's root at `to_lez_block_id`; `None` while LEZ is not read that far.
    fn derived_root_at(&self, to_lez_block_id: u64) -> Option<[u8; 32]>;
}

/// Whether `batch` corrects a channel whose statement is `statement`: it starts inside the
/// covered span.
pub fn is_correction(statement: Option<&Statement>, batch: &Batch) -> bool {
    statement.is_some_and(|s| batch.from_lez_block_id <= s.to_lez_block_id)
}

/// `base` after `batch`, and the derivation, if any, agrees. `base` is the tree the batch
/// replays on: the tree at `statement` for a batch that chains on it (the empty tree for the
/// first batch, on `first_lez_block_id`), the tree the channel states at `from - 1` for a
/// correction (`None` when no applied batch ends there: the correction does not chain). A
/// batch may not end before it starts or before the statement.
fn apply_batch(
    first_lez_block_id: u64,
    statement: Option<&Statement>,
    batch: &Batch,
    base: Option<&ReplayTree>,
    derivation: Option<&dyn Derivation>,
) -> Result<ReplayTree, BatchIngestError> {
    let expected = statement.map_or(first_lez_block_id, |s| s.to_lez_block_id + 1);
    let (from, to) = (batch.from_lez_block_id, batch.to_lez_block_id);
    let correction = is_correction(statement, batch);
    // A gap, a correction after no batch the channel stands by, a span that ends before it
    // starts or before the statement.
    let Some(base) = base.filter(|_| from == expected || correction) else {
        return Err(BatchIngestError::UnexpectedBlockId {
            expected,
            got: from,
        });
    };
    if to < from || to + 1 < expected {
        return Err(BatchIngestError::UnexpectedBlockId {
            expected,
            got: from,
        });
    }
    if batch.root_after.len() != 32 {
        return Err(BatchIngestError::Deserialize(format!(
            "root_after is {} bytes, not 32",
            batch.root_after.len()
        )));
    }
    let stated = Statement::from(batch).root;
    let mut next = base.clone();
    next.apply(&batch.changes)
        .map_err(|e| BatchIngestError::Deserialize(format!("{e:#}")))?;
    let computed = next.root();
    if computed != stated {
        return Err(BatchIngestError::HashMismatch {
            computed: hex::encode(computed),
            stated: hex::encode(stated),
        });
    }
    if let Some(derivation) = derivation {
        match derivation.derived_root_at(batch.to_lez_block_id) {
            None => {
                return Err(BatchIngestError::LezNotRead {
                    to: batch.to_lez_block_id,
                });
            }
            Some(derived) if derived != stated => {
                return Err(BatchIngestError::DerivationMismatch {
                    derived: hex::encode(derived),
                    stated: hex::encode(stated),
                });
            }
            Some(_) => {}
        }
    }
    Ok(next)
}

/// The tree the batches replay to: in memory, replayed from the final tier on start. The tree
/// at the newest applied batch is the one a Module proves against (its root is a valid root).
/// The leaves set are kept by index, so a correction can state the difference between two
/// trees.
#[derive(Clone)]
pub struct ReplayTree {
    tree: OptimalMerkleTree<PoseidonHash>,
    leaves: BTreeMap<u64, [u8; 32]>,
}

impl ReplayTree {
    /// The empty tree, what every registry starts from.
    pub fn empty() -> Self {
        Self {
            tree: empty_tree(),
            leaves: BTreeMap::new(),
        }
    }

    pub fn root(&self) -> [u8; 32] {
        fr_to_bytes_le(&self.tree.root())
    }

    /// Apply a batch's changes: an insert sets the leaf, a removal empties it.
    pub fn apply(&mut self, changes: &[Change]) -> Result<()> {
        for change in changes {
            match &change.kind {
                Some(Kind::Insert(insert)) => {
                    let bytes: [u8; 32] = insert
                        .rate_commitment
                        .as_slice()
                        .try_into()
                        .context("a leaf that is not 32 bytes")?;
                    let leaf = fr_from_bytes_le(&bytes)?;
                    self.tree
                        .set(insert.leaf_index as usize, leaf)
                        .with_context(|| format!("insert leaf {}", insert.leaf_index))?;
                    self.leaves.insert(insert.leaf_index, bytes);
                }
                Some(Kind::Remove(remove)) => {
                    self.tree
                        .delete(remove.leaf_index as usize)
                        .with_context(|| format!("remove leaf {}", remove.leaf_index))?;
                    self.leaves.remove(&remove.leaf_index);
                }
                None => bail!("a change has no kind"),
            }
        }
        Ok(())
    }

    /// The changes that take this tree to one whose leaves are `target`: removals of the
    /// leaves `target` lacks, then insertions of the leaves it sets differently, by index.
    pub fn changes_to(&self, target: &BTreeMap<u64, [u8; 32]>) -> Vec<Change> {
        let mut changes: Vec<Change> = self
            .leaves
            .keys()
            .filter(|index| !target.contains_key(index))
            .map(|index| Change::remove(*index))
            .collect();
        changes.extend(
            target
                .iter()
                .filter(|(index, leaf)| self.leaves.get(index) != Some(leaf))
                .map(|(index, leaf)| Change::insert(*index, leaf.to_vec())),
        );
        changes
    }

    /// The Merkle proof of the leaf at `leaf_index` at this tree's root, if the leaf is set:
    /// the leaf and the path from it up.
    pub fn proof(&self, leaf_index: u64) -> Option<([u8; 32], RLNMerkleProof)> {
        proof_at(&self.tree, leaf_index)
    }
}

/// The head after replaying one view entry.
struct Replayed {
    state: ReplayTree,
    statement: Option<Statement>,
    /// The batch's changes, when the replay applied it; the error when it did not.
    outcome: Result<Vec<Change>, BatchIngestError>,
}

/// A finalized entry as the final tier keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalEntry {
    #[serde(with = "hex::serde")]
    pub msg: [u8; 32],
    #[serde(with = "hex::serde")]
    pub parent: [u8; 32],
    pub l1_slot: u64,
    /// The batch, prost bytes in hex; `None` for an entry that carried none.
    pub batch: Option<String>,
    /// The final tier's outcome: `None` applied, `Some` the error it parked on.
    pub error: Option<BatchIngestError>,
}

impl FinalEntry {
    pub fn batch(&self) -> Option<Batch> {
        let hex = self.batch.as_ref()?;
        Batch::decode(hex::decode(hex).ok()?.as_slice()).ok()
    }

    /// Whether the derivation has still to decide it (LEZ not read that far yet).
    pub fn is_waiting(&self) -> bool {
        self.error
            .as_ref()
            .is_some_and(BatchIngestError::is_retryable)
    }
}

/// The persisted form of the view.
#[derive(BorshSerialize, BorshDeserialize)]
struct StoredView {
    final_msg: [u8; 32],
    entries: Vec<StoredEntry>,
}

#[derive(BorshSerialize, BorshDeserialize)]
struct StoredEntry {
    msg: [u8; 32],
    parent: [u8; 32],
    batch: Option<Vec<u8>>,
}

/// The final tier (irreversible, from `finalized`) and the head, which is always the final
/// state replayed over `view`.
pub struct ZoneChain {
    /// The LEZ block the first batch starts at.
    first_lez_block_id: u64,
    final_state: ReplayTree,
    final_statement: Option<Statement>,
    /// The newest finalized entry on the message lineage, batch or not.
    final_msg: MsgId,
    /// Every finalized entry, in lineage order.
    final_entries: Vec<FinalEntry>,
    /// The first finalized batch that could not apply, if any: the final statement is frozen
    /// there.
    stall: Option<StallReason>,
    /// The unfinalized message lineage, oldest first, chained on `final_msg`.
    view: Vec<ChannelEntry>,
    /// `replayed[i]` is the head after replaying `view[..=i]`.
    replayed: Vec<Replayed>,
}

impl ZoneChain {
    /// Fresh state: the empty tree, no entry; the first batch must start at `first_lez_block_id`.
    pub fn new(first_lez_block_id: u64) -> Self {
        Self {
            first_lez_block_id,
            final_state: ReplayTree::empty(),
            final_statement: None,
            final_msg: MsgId::root(),
            final_entries: vec![],
            stall: None,
            view: vec![],
            replayed: vec![],
        }
    }

    /// State restored from a persisted final tier (the entries replay in order with the outcome
    /// they were decided with: an applied batch moves the statement, the first parked one
    /// freezes it as the stall, the ones parked after it count, a later applied one, a
    /// correction, ends the stall) and the persisted view.
    pub fn restore(
        first_lez_block_id: u64,
        final_entries: Vec<FinalEntry>,
        view: &[u8],
        derivation: Option<&dyn Derivation>,
    ) -> Result<Self> {
        let mut chain = Self::new(first_lez_block_id);
        for entry in final_entries {
            if let Some(batch) = entry.batch() {
                match &entry.error {
                    None => {
                        let base = chain.base_for(&batch, true);
                        chain.final_state = apply_batch(
                            first_lez_block_id,
                            chain.final_statement.as_ref(),
                            &batch,
                            base.as_ref(),
                            None,
                        )
                        .map_err(|e| anyhow!("final batch msg {}: {e}", short(&entry.msg)))?;
                        chain.final_statement = Some(Statement::from(&batch));
                        chain.stall = None;
                    }
                    Some(error) if error.is_retryable() => {}
                    Some(error) => match &mut chain.stall {
                        Some(stall) => stall.orphans_since += 1,
                        None => {
                            chain.stall = Some(StallReason {
                                msg: entry.msg,
                                l1_slot: entry.l1_slot,
                                error: error.clone(),
                                orphans_since: 0,
                            });
                        }
                    },
                }
            }
            chain.final_msg = MsgId::from(entry.msg);
            chain.final_entries.push(entry);
        }
        if !view.is_empty() {
            chain.restore_view(view, derivation)?;
        }
        Ok(chain)
    }

    pub fn final_statement(&self) -> Option<&Statement> {
        self.final_statement.as_ref()
    }

    pub fn final_msg(&self) -> MsgId {
        self.final_msg
    }

    pub fn final_entries(&self) -> &[FinalEntry] {
        &self.final_entries
    }

    pub fn stall(&self) -> Option<&StallReason> {
        self.stall.as_ref()
    }

    pub fn view(&self) -> &[ChannelEntry] {
        &self.view
    }

    /// The outcome of every view entry, in view order.
    pub fn view_outcomes(
        &self,
    ) -> impl Iterator<Item = (&ChannelEntry, &Result<Vec<Change>, BatchIngestError>)> {
        self.view
            .iter()
            .zip(self.replayed.iter().map(|r| &r.outcome))
    }

    /// What the head states: what the next batch must chain on.
    pub fn head_statement(&self) -> Option<&Statement> {
        self.replayed
            .last()
            .map_or(self.final_statement.as_ref(), |r| r.statement.as_ref())
    }

    /// The tree at the head statement: the final state replayed over the view, the tree of the
    /// newest applied batch, whose root is the newest valid root.
    pub fn head_state(&self) -> &ReplayTree {
        self.replayed.last().map_or(&self.final_state, |r| &r.state)
    }

    /// The root the head's replay is at.
    #[cfg(test)]
    pub fn head_root(&self) -> [u8; 32] {
        self.head_state().root()
    }

    /// The batches this node parked, decided wrong and standing: in the final tier (the stall
    /// and the ones parked after it, and the ones a correction since answered) and in the view.
    /// A node that applied the same batch without a derivation counts it superseded instead,
    /// once a correction re-covers it; both leave its root out.
    pub fn parked(&self) -> usize {
        let final_parked = self
            .final_entries
            .iter()
            .filter(|f| f.error.as_ref().is_some_and(|e| !e.is_retryable()))
            .count();
        let view_parked = self
            .replayed
            .iter()
            .filter(|r| r.outcome.as_ref().is_err_and(|e| !e.is_retryable()))
            .count();
        final_parked + view_parked
    }

    /// The entries whose batch a later correction re-covered: applied once, their roots are not
    /// valid any more (final tier first, then the view, lineage order).
    pub fn superseded(&self) -> HashSet<[u8; 32]> {
        let final_batches = self
            .final_entries
            .iter()
            .filter(|f| f.error.is_none())
            .filter_map(|f| Some((f.msg, f.batch()?)));
        let view_batches = self
            .view_outcomes()
            .filter(|(_, outcome)| outcome.is_ok())
            .filter_map(|(e, _)| Some((e.msg.into(), e.batch.clone()?)));
        let mut applied: Vec<([u8; 32], Batch)> = vec![];
        let mut superseded = HashSet::new();
        for (msg, batch) in final_batches.chain(view_batches) {
            for (held, earlier) in &applied {
                if earlier.to_lez_block_id >= batch.from_lez_block_id {
                    superseded.insert(*held);
                }
            }
            applied.push((msg, batch));
        }
        superseded
    }

    /// The tree the channel states at LEZ block `from - 1`, for a batch starting at `from`:
    /// the empty tree for the registry's first block, else the tree after the applied batch
    /// ending at `from - 1` in the effective lineage (the applied batches less the ones a
    /// later correction re-covered); `None` when no batch ends there. Over the final tier
    /// and the replays so far, or the final tier alone (`final_only`, for a batch finalizing).
    /// A boundary inside the final tier replays the tier from the empty tree: a correction
    /// that far back is rare (a batch finalized hours ago), the view holds its tree otherwise.
    pub fn state_before(&self, from: u64, final_only: bool) -> Option<ReplayTree> {
        if from == self.first_lez_block_id {
            return Some(ReplayTree::empty());
        }
        enum Held {
            Final,
            View(usize),
        }
        let final_batches = self
            .final_entries
            .iter()
            .filter(|f| f.error.is_none())
            .filter_map(|f| Some((Held::Final, f.batch()?)));
        let view_batches = self
            .view
            .iter()
            .zip(&self.replayed)
            .enumerate()
            .filter(|(_, (_, r))| r.outcome.is_ok())
            .filter_map(|(i, (e, _))| Some((Held::View(i), e.batch.clone()?)));
        let mut effective: Vec<(Held, Batch)> = vec![];
        let applied: Vec<(Held, Batch)> = if final_only {
            final_batches.collect()
        } else {
            final_batches.chain(view_batches).collect()
        };
        for (held, batch) in applied {
            while effective
                .last()
                .is_some_and(|(_, e)| e.to_lez_block_id >= batch.from_lez_block_id)
            {
                effective.pop();
            }
            effective.push((held, batch));
        }
        while effective
            .last()
            .is_some_and(|(_, e)| e.to_lez_block_id >= from)
        {
            effective.pop();
        }
        let (held, last) = effective.last()?;
        if last.to_lez_block_id + 1 != from {
            return None;
        }
        match held {
            Held::View(i) => Some(self.replayed[*i].state.clone()),
            Held::Final if effective.len() == self.final_effective_len() => {
                Some(self.final_state.clone())
            }
            Held::Final => {
                let mut tree = ReplayTree::empty();
                for (_, batch) in &effective {
                    tree.apply(&batch.changes).ok()?;
                }
                Some(tree)
            }
        }
    }

    /// How many applied final batches the effective lineage of the final tier holds.
    fn final_effective_len(&self) -> usize {
        let mut effective: Vec<Batch> = vec![];
        for batch in self
            .final_entries
            .iter()
            .filter(|f| f.error.is_none())
            .filter_map(FinalEntry::batch)
        {
            while effective
                .last()
                .is_some_and(|e| e.to_lez_block_id >= batch.from_lez_block_id)
            {
                effective.pop();
            }
            effective.push(batch);
        }
        effective.len()
    }

    /// The tree `batch` replays on when it reaches the statement: the statement's tree for a
    /// batch that chains on it, the tree the channel states at `from - 1` for a correction.
    fn base_for(&self, batch: &Batch, final_only: bool) -> Option<ReplayTree> {
        let (state, statement) = if final_only {
            (&self.final_state, self.final_statement.as_ref())
        } else {
            self.replayed
                .last()
                .map_or((&self.final_state, self.final_statement.as_ref()), |r| {
                    (&r.state, r.statement.as_ref())
                })
        };
        if is_correction(statement, batch) {
            self.state_before(batch.from_lez_block_id, final_only)
        } else {
            Some(state.clone())
        }
    }

    /// Parent the next inscription must chain on: the view's last entry.
    pub fn parent(&self) -> MsgId {
        self.view.last().map_or(self.final_msg, |entry| entry.msg)
    }

    /// The first view entry not chained on the one before it, or on `final_msg` for the first.
    pub fn check_for_gaps_in_lineage(&self) -> Option<&ChannelEntry> {
        let mut parent = self.final_msg;
        self.view.iter().find(|entry| {
            let gap = entry.parent != parent;
            parent = entry.msg;
            gap
        })
    }

    /// The view and `final_msg` in their persisted form, every entry with its batch, so the
    /// restored view replays to the same outcomes (a parked entry keeps its cause, a
    /// contradicted one is still seen).
    pub fn encode_view(&self) -> Vec<u8> {
        let stored = StoredView {
            final_msg: self.final_msg.into(),
            entries: self
                .view
                .iter()
                .map(|entry| StoredEntry {
                    msg: entry.msg.into(),
                    parent: entry.parent.into(),
                    batch: entry.batch.as_ref().map(Batch::encode_to_vec),
                })
                .collect(),
        };
        borsh::to_vec(&stored).expect("view serializes")
    }

    /// Installs a persisted view on the restored final tier and replays it. The final tier is
    /// the authority on what is final: a persisted view written before the final tier moved
    /// (the files are written in that order) keeps its `final_msg` only while the tier holds
    /// no entry, and loses the entries the tier holds.
    pub fn restore_view(
        &mut self,
        bytes: &[u8],
        derivation: Option<&dyn Derivation>,
    ) -> Result<()> {
        let stored = StoredView::try_from_slice(bytes).context("the persisted channel view")?;
        if self.final_entries.is_empty() {
            self.final_msg = MsgId::from(stored.final_msg);
        }
        let final_msgs: HashSet<[u8; 32]> = self.final_entries.iter().map(|f| f.msg).collect();
        self.view = stored
            .entries
            .into_iter()
            .filter(|entry| !final_msgs.contains(&entry.msg))
            .map(|entry| ChannelEntry {
                msg: MsgId::from(entry.msg),
                parent: MsgId::from(entry.parent),
                batch: entry.batch.and_then(|b| Batch::decode(b.as_slice()).ok()),
            })
            .collect();
        self.replay_from(0, derivation);
        Ok(())
    }

    /// Entries that entered the view, on a channel update that dropped nothing.
    pub fn apply_extension(
        &mut self,
        adopted: Vec<ChannelEntry>,
        derivation: Option<&dyn Derivation>,
    ) {
        for entry in adopted {
            // The Zone SDK re-reports held entries after a restart.
            if self.view.iter().any(|held| held.msg == entry.msg) {
                continue;
            }
            if entry.parent != self.parent() {
                warn!(
                    "adopted channel entry {} chains on {}, not on the parent {}",
                    short(&entry.msg.into()),
                    short(&entry.parent.into()),
                    short(&self.parent().into())
                );
            }
            self.push(entry, derivation);
        }
    }

    /// The whole view at the new tip, on a channel update that dropped entries. Returns the
    /// entries that left the view (ours to publish again).
    pub fn apply_conflict(
        &mut self,
        canonical: Vec<ChannelEntry>,
        derivation: Option<&dyn Derivation>,
    ) -> Vec<ChannelEntry> {
        let mut seen = HashSet::new();
        let canonical: Vec<ChannelEntry> = canonical
            .into_iter()
            .filter(|entry| seen.insert(entry.msg))
            .collect();
        let dropped: Vec<ChannelEntry> = self
            .view
            .iter()
            .filter(|held| !seen.contains(&held.msg))
            .cloned()
            .collect();
        // The entries both views hold (the SDK's `common_prefix`) keep their replays: a `MsgId`
        // commits to its payload, so the same id carries the same batch.
        let common_prefix = self
            .view
            .iter()
            .zip(&canonical)
            .take_while(|(held, entry)| held.msg == entry.msg)
            .count();
        self.view = canonical;
        self.replay_from(common_prefix, derivation);
        dropped
    }

    /// Whether a batch of ours would apply on the head, before it is published: the replay's
    /// error otherwise.
    pub fn would_apply(
        &self,
        batch: &Batch,
        derivation: Option<&dyn Derivation>,
    ) -> Result<(), BatchIngestError> {
        let statement = self.head_statement();
        let base = self.base_for(batch, false);
        apply_batch(
            self.first_lez_block_id,
            statement,
            batch,
            base.as_ref(),
            derivation,
        )
        .map(|_| ())
    }

    /// Records an inscription of ours, which chains on the parent it was built on.
    pub fn record_publish(
        &mut self,
        entry: ChannelEntry,
        derivation: Option<&dyn Derivation>,
    ) -> PublishRecord {
        if self.view.iter().any(|held| held.msg == entry.msg) {
            return PublishRecord::AlreadyInView;
        }
        if entry.parent != self.parent() {
            return PublishRecord::Stale;
        }
        self.push(entry, derivation);
        match &self.replayed.last().expect("just pushed").outcome {
            Ok(_) => PublishRecord::Extended,
            Err(_) => PublishRecord::Skipped,
        }
    }

    /// A finalized entry chained on `parent`. Returns the final tier's outcome for its
    /// batch, `None` when it carries none. `final_msg` moves only to an entry chained on it;
    /// anything else leaves the view if held, and its batch still applies to the final tier.
    pub fn apply_finalized(
        &mut self,
        entry: ChannelEntry,
        l1_slot: u64,
        derivation: Option<&dyn Derivation>,
    ) -> Option<AcceptOutcome> {
        if self
            .final_entries
            .iter()
            .any(|f| f.msg == <[u8; 32]>::from(entry.msg))
        {
            return entry.batch.as_ref().map(|_| AcceptOutcome::AlreadyApplied);
        }
        // Finality is prefix-monotone: the held entries this one chains on finalize first (the
        // SDK reports each with its own slot; one it skipped gets this slot, at or after its
        // own).
        if let Some(ancestor) = self
            .view
            .iter()
            .find(|held| held.msg == entry.parent)
            .cloned()
        {
            self.apply_finalized(ancestor, l1_slot, derivation);
        }
        if entry.parent != self.final_msg {
            warn!(
                "finalized entry {} chains on {}, not on the final entry {}",
                short(&entry.msg.into()),
                short(&entry.parent.into()),
                short(&self.final_msg.into())
            );
        }
        let outcome = entry
            .batch
            .as_ref()
            .map(|batch| self.apply_final_batch(batch, &entry, l1_slot, derivation));
        self.final_entries.push(FinalEntry {
            msg: entry.msg.into(),
            parent: entry.parent.into(),
            l1_slot,
            batch: entry.batch.as_ref().map(|b| hex::encode(b.encode_to_vec())),
            error: match &outcome {
                Some(AcceptOutcome::Parked(e) | AcceptOutcome::RetryableFailure(e)) => {
                    Some(e.clone())
                }
                _ => None,
            },
        });
        self.advance_final_msg(entry.msg, derivation);
        outcome
    }

    /// Makes `msg` the final entry and keeps only the view entries chained on it.
    fn advance_final_msg(&mut self, msg: MsgId, derivation: Option<&dyn Derivation>) {
        self.final_msg = msg;
        let mut lineage = HashSet::from([msg]);
        self.view
            .retain(|entry| lineage.contains(&entry.parent) && lineage.insert(entry.msg));
        // The replays sit on the final tier, so none survives it moving.
        self.replay_from(0, derivation);
    }

    /// Applies a finalized batch straight to the final tier: a failure parks it and every
    /// later one (the statement is frozen); a retryable failure (the derivation has not read
    /// LEZ that far) leaves it and every later one waiting for `retry_replays`.
    fn apply_final_batch(
        &mut self,
        batch: &Batch,
        entry: &ChannelEntry,
        l1_slot: u64,
        derivation: Option<&dyn Derivation>,
    ) -> AcceptOutcome {
        if self.final_entries.iter().any(FinalEntry::is_waiting) {
            return AcceptOutcome::RetryableFailure(BatchIngestError::LezNotRead {
                to: batch.to_lez_block_id,
            });
        }
        match self.apply_to_final(batch, entry.msg.into(), l1_slot, derivation) {
            Ok(changes) => AcceptOutcome::Applied(changes),
            Err(error) if error.is_retryable() => AcceptOutcome::RetryableFailure(error),
            Err(error) => AcceptOutcome::Parked(error),
        }
    }

    /// One batch onto the final tier. A failure that is not the derivation's wait freezes the
    /// statement (the stall, or one more batch parked after it); a batch that applies on a
    /// frozen statement is a correction, and the stall is over.
    fn apply_to_final(
        &mut self,
        batch: &Batch,
        msg: [u8; 32],
        l1_slot: u64,
        derivation: Option<&dyn Derivation>,
    ) -> Result<Vec<Change>, BatchIngestError> {
        let base = self.base_for(batch, true);
        match apply_batch(
            self.first_lez_block_id,
            self.final_statement.as_ref(),
            batch,
            base.as_ref(),
            derivation,
        ) {
            Ok(state) => {
                self.final_state = state;
                self.final_statement = Some(Statement::from(batch));
                self.stall = None;
                Ok(batch.changes.clone())
            }
            Err(error) if error.is_retryable() => Err(error),
            Err(error) => {
                match &mut self.stall {
                    Some(stall) => stall.orphans_since += 1,
                    None => {
                        self.stall = Some(StallReason {
                            msg,
                            l1_slot,
                            error: error.clone(),
                            orphans_since: 0,
                        });
                    }
                }
                Err(error)
            }
        }
    }

    /// The final tier's batches still waiting for the derivation, in order; the first still
    /// undecided keeps the ones after it waiting. Returns how many got an outcome.
    fn retry_final(&mut self, derivation: Option<&dyn Derivation>) -> usize {
        let mut decided = 0;
        for i in 0..self.final_entries.len() {
            if !self.final_entries[i].is_waiting() {
                continue;
            }
            let Some(batch) = self.final_entries[i].batch() else {
                continue;
            };
            let (msg, l1_slot) = (self.final_entries[i].msg, self.final_entries[i].l1_slot);
            match self.apply_to_final(&batch, msg, l1_slot, derivation) {
                Ok(_) => {
                    self.final_entries[i].error = None;
                    decided += 1;
                }
                Err(error) if error.is_retryable() => break,
                Err(error) => {
                    self.final_entries[i].error = Some(error);
                    decided += 1;
                    break;
                }
            }
        }
        decided
    }

    /// Appends `entry` to the view and replays it onto the head.
    fn push(&mut self, entry: ChannelEntry, derivation: Option<&dyn Derivation>) {
        let idx = self.view.len();
        self.view.push(entry);
        self.replay_from(idx, derivation);
    }

    /// Replays the view from `idx` on, after it changed there.
    fn replay_from(&mut self, idx: usize, derivation: Option<&dyn Derivation>) {
        self.replayed.truncate(idx);
        while let Some(entry) = self.view.get(self.replayed.len()) {
            let replayed = self.replay_next(entry, derivation);
            self.replayed.push(replayed);
        }
    }

    /// Decides again what the derivation could not decide yet, once LEZ is read further: the
    /// final tier's waiting batches first, then the view from its first undecided replay.
    /// Returns how many entries got an outcome.
    pub fn retry_replays(&mut self, derivation: Option<&dyn Derivation>) -> usize {
        let final_decided = self.retry_final(derivation);
        let first = if final_decided > 0 {
            Some(0)
        } else {
            self.replayed.iter().position(|r| {
                r.outcome
                    .as_ref()
                    .is_err_and(BatchIngestError::is_retryable)
            })
        };
        let Some(first) = first else {
            return final_decided;
        };
        let undecided_before = self.undecided();
        self.replay_from(first, derivation);
        final_decided + undecided_before.saturating_sub(self.undecided())
    }

    fn undecided(&self) -> usize {
        self.replayed
            .iter()
            .filter(|r| {
                r.outcome
                    .as_ref()
                    .is_err_and(BatchIngestError::is_retryable)
            })
            .count()
    }

    /// The head after replaying `entry` onto the current one.
    fn replay_next(&self, entry: &ChannelEntry, derivation: Option<&dyn Derivation>) -> Replayed {
        let (state, statement) = self
            .replayed
            .last()
            .map_or((&self.final_state, self.final_statement.as_ref()), |r| {
                (&r.state, r.statement.as_ref())
            });
        // Behind an entry the derivation has still to decide nothing can be decided: the
        // statement it would chain on is not confirmed yet (a waiting final entry, as in
        // `apply_final_batch`, or a waiting replay before it).
        let waiting = self.final_entries.iter().any(FinalEntry::is_waiting)
            || self.replayed.last().is_some_and(|r| {
                r.outcome
                    .as_ref()
                    .is_err_and(BatchIngestError::is_retryable)
            });
        let outcome = match &entry.batch {
            Some(batch) if waiting => Err(BatchIngestError::LezNotRead {
                to: batch.to_lez_block_id,
            }),
            Some(batch) => {
                let base = self.base_for(batch, false);
                apply_batch(
                    self.first_lez_block_id,
                    statement,
                    batch,
                    base.as_ref(),
                    derivation,
                )
                .map(|next| (next, Statement::from(batch), batch.changes.clone()))
            }
            None => Err(BatchIngestError::Deserialize(
                "the inscription is not a batch".into(),
            )),
        };
        match outcome {
            Ok((next, statement, changes)) => Replayed {
                state: next,
                statement: Some(statement),
                outcome: Ok(changes),
            },
            Err(error) => Replayed {
                state: state.clone(),
                statement: statement.cloned(),
                outcome: Err(error),
            },
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::registry::EMPTY_ROOT;

    fn msg(n: u8) -> MsgId {
        MsgId::from([n; 32])
    }

    fn leaf(n: u8) -> Vec<u8> {
        let mut bytes = [0u8; 32];
        bytes[0] = n;
        bytes.to_vec()
    }

    /// A batch of `changes` over LEZ blocks `from..=to`, its root the replay of `before`.
    fn batch(from: u64, to: u64, changes: Vec<Change>, before: &ReplayTree) -> Batch {
        let mut tree = before.clone();
        tree.apply(&changes).unwrap();
        Batch {
            from_lez_block_id: from,
            to_lez_block_id: to,
            changes,
            root_after: tree.root().to_vec(),
        }
    }

    fn entry(n: u8, parent: u8, batch: Option<Batch>) -> ChannelEntry {
        ChannelEntry {
            msg: msg(n),
            parent: if parent == 0 {
                MsgId::root()
            } else {
                msg(parent)
            },
            batch,
        }
    }

    /// A derivation whose tree is the replay of the batches it was told, up to `read_to`.
    struct Oracle {
        roots: Vec<(u64, [u8; 32])>,
        read_to: u64,
    }

    impl Derivation for Oracle {
        fn derived_root_at(&self, to: u64) -> Option<[u8; 32]> {
            if to > self.read_to {
                return None;
            }
            Some(
                self.roots
                    .iter()
                    .rev()
                    .find(|(block, _)| *block <= to)
                    .map_or(*EMPTY_ROOT, |(_, root)| *root),
            )
        }
    }

    #[test]
    fn test_view_replays_record_publish_and_finality_move_the_tiers() {
        let mut chain = ZoneChain::new(1);
        let empty = ReplayTree::empty();
        let b1 = batch(1, 3, vec![Change::insert(0, leaf(1))], &empty);
        let one = {
            let mut t = empty.clone();
            t.apply(&b1.changes).unwrap();
            t
        };
        let b2 = batch(4, 5, vec![Change::insert(1, leaf(2))], &one);

        // Our publish chains on the parent (root) and extends the head.
        assert_eq!(
            chain.record_publish(entry(1, 0, Some(b1.clone())), None),
            PublishRecord::Extended
        );
        assert_eq!(chain.parent(), msg(1));
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 3);
        assert_eq!(
            chain.record_publish(entry(1, 0, Some(b1.clone())), None),
            PublishRecord::AlreadyInView
        );
        // A publish built on an old parent is stale.
        assert_eq!(
            chain.record_publish(entry(9, 0, Some(b2.clone())), None),
            PublishRecord::Stale
        );
        // The SDK reports the next one adopted.
        chain.apply_extension(vec![entry(2, 1, Some(b2.clone()))], None);
        assert_eq!(chain.view().len(), 2);
        assert_eq!(chain.head_root(), Statement::from(&b2).root);
        assert!(chain.check_for_gaps_in_lineage().is_none());

        // Persist and restore the view.
        let bytes = chain.encode_view();
        let mut restored = ZoneChain::new(1);
        restored.restore_view(&bytes, None).unwrap();
        assert_eq!(restored.parent(), msg(2));
        assert_eq!(restored.head_root(), chain.head_root());

        // Finality reaches entry 2: entry 1 finalizes first (prefix-monotone), the view empties,
        // the final tier holds both.
        let outcome = chain.apply_finalized(entry(2, 1, Some(b2.clone())), 500, None);
        assert!(matches!(outcome, Some(AcceptOutcome::Applied(_))));
        assert_eq!(chain.final_msg(), msg(2));
        assert_eq!(chain.final_entries().len(), 2);
        assert!(chain.view().is_empty());
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 5);
        assert_eq!(chain.head_root(), Statement::from(&b2).root);
        // Re-delivered: already applied.
        assert_eq!(
            chain.apply_finalized(entry(2, 1, Some(b2)), 500, None),
            Some(AcceptOutcome::AlreadyApplied)
        );

        // Restore from the final tier alone.
        let again = ZoneChain::restore(1, chain.final_entries().to_vec(), &[], None).unwrap();
        assert_eq!(again.final_statement(), chain.final_statement());
        assert_eq!(again.head_root(), chain.head_root());
    }

    #[test]
    fn test_conflict_rebuilds_the_view_and_returns_what_left_it() {
        let mut chain = ZoneChain::new(1);
        let empty = ReplayTree::empty();
        let b1 = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        let b1_again = Batch {
            to_lez_block_id: 2,
            ..b1.clone()
        };
        chain.record_publish(entry(1, 0, Some(b1.clone())), None);
        // A reorg: our entry left the view, a competing one took its place.
        let dropped = chain.apply_conflict(vec![entry(7, 0, Some(b1_again.clone()))], None);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].msg, msg(1));
        assert_eq!(chain.parent(), msg(7));
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 2);
        // The dropped entry goes out again on the new parent.
        let republished = ChannelEntry {
            msg: msg(8),
            parent: msg(7),
            batch: Some(Batch {
                from_lez_block_id: 3,
                to_lez_block_id: 3,
                changes: vec![],
                root_after: b1.root_after.clone(),
            }),
        };
        assert_eq!(
            chain.record_publish(republished, None),
            PublishRecord::Extended
        );
    }

    #[test]
    fn test_the_indexer_decides_parks_the_final_tier_and_retries_the_view() {
        let empty = ReplayTree::empty();
        let b1 = batch(1, 2, vec![Change::insert(0, leaf(1))], &empty);
        let root_1 = Statement::from(&b1).root;
        let one = {
            let mut t = empty.clone();
            t.apply(&b1.changes).unwrap();
            t
        };
        let b2 = batch(3, 4, vec![Change::insert(1, leaf(2))], &one);
        let root_2 = Statement::from(&b2).root;
        let mut oracle = Oracle {
            roots: vec![(2, root_1), (4, root_2)],
            read_to: 0,
        };
        let mut chain = ZoneChain::new(1);

        // LEZ not read at all: both entries wait, the second behind the first (it cannot park
        // on a statement the derivation has not confirmed), the head stays empty.
        chain.apply_extension(
            vec![entry(1, 0, Some(b1.clone())), entry(2, 1, Some(b2.clone()))],
            Some(&oracle),
        );
        let outcomes: Vec<_> = chain.view_outcomes().map(|(_, o)| o.clone()).collect();
        assert_eq!(outcomes[0], Err(BatchIngestError::LezNotRead { to: 2 }));
        assert_eq!(outcomes[1], Err(BatchIngestError::LezNotRead { to: 4 }));
        assert_eq!(chain.head_statement(), None);
        // LEZ read to 2: entry 1 applied. Entry 2 needs block 4: undecided, retried.
        oracle.read_to = 2;
        assert_eq!(chain.retry_replays(Some(&oracle)), 1);
        let outcomes: Vec<_> = chain.view_outcomes().map(|(_, o)| o.clone()).collect();
        assert!(outcomes[0].is_ok());
        assert_eq!(outcomes[1], Err(BatchIngestError::LezNotRead { to: 4 }));
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 2);
        oracle.read_to = 4;
        assert_eq!(chain.retry_replays(Some(&oracle)), 1);
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 4);
        // A persisted view keeps an undecided entry's batch (it will be decided), not a parked
        // one's.
        let bytes = chain.encode_view();
        let mut restored = ZoneChain::new(1);
        restored.restore_view(&bytes, Some(&oracle)).unwrap();
        assert_eq!(restored.head_root(), root_2);

        // A batch that states a root LEZ does not give: parked in the view, and a gap after it.
        let mut wrong = batch(5, 5, vec![], &one);
        wrong.root_after = vec![9; 32];
        oracle.read_to = 6;
        chain.apply_extension(vec![entry(3, 2, Some(wrong.clone()))], Some(&oracle));
        let outcomes: Vec<_> = chain.view_outcomes().map(|(_, o)| o.clone()).collect();
        assert!(matches!(
            outcomes[2],
            Err(BatchIngestError::HashMismatch { .. })
        ));
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 4);

        // Finality reaches entry 2 before the finalized LEZ blocks do: it waits (so does
        // anything after it), then the derivation decides it once LEZ is read.
        oracle.read_to = 2;
        let waiting = chain.apply_finalized(entry(2, 1, Some(b2.clone())), 100, Some(&oracle));
        assert_eq!(
            waiting,
            Some(AcceptOutcome::RetryableFailure(
                BatchIngestError::LezNotRead { to: 4 }
            ))
        );
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 2);
        assert!(chain.final_entries()[1].is_waiting());
        assert!(chain.stall().is_none());
        // Behind a waiting final entry the view waits too: its statement is not confirmed.
        assert!(matches!(
            chain.view_outcomes().next().unwrap().1,
            Err(BatchIngestError::LezNotRead { .. })
        ));
        oracle.read_to = 6;
        // The derivation decides the final entry and, replaying the view again, the wrong one.
        assert_eq!(chain.retry_replays(Some(&oracle)), 2);
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 4);
        assert!(!chain.final_entries()[1].is_waiting());
        assert!(matches!(
            chain.view_outcomes().next().unwrap().1,
            Err(BatchIngestError::HashMismatch { .. })
        ));
        // Entry 3 parks the final tier, 4 parks after it.
        let parked = chain.apply_finalized(entry(3, 2, Some(wrong)), 200, Some(&oracle));
        assert!(matches!(
            parked,
            Some(AcceptOutcome::Parked(BatchIngestError::HashMismatch { .. }))
        ));
        let stall = chain.stall().unwrap();
        assert_eq!(stall.msg, [3; 32]);
        assert_eq!(stall.l1_slot, 200);
        let b4 = Batch {
            from_lez_block_id: 6,
            to_lez_block_id: 6,
            changes: vec![],
            root_after: root_2.to_vec(),
        };
        let later = chain.apply_finalized(entry(4, 3, Some(b4)), 300, Some(&oracle));
        assert!(matches!(later, Some(AcceptOutcome::Parked(_))));
        assert_eq!(chain.stall().unwrap().orphans_since, 1);
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 4);
        assert_eq!(chain.final_entries().len(), 4);
        assert!(chain.final_entries()[2].error.is_some());

        // A derivation mismatch: the batch replays fine but LEZ says otherwise.
        let mut fresh = ZoneChain::new(1);
        let liar = Oracle {
            roots: vec![(2, [5; 32])],
            read_to: 2,
        };
        let outcome = fresh.apply_finalized(entry(1, 0, Some(b1)), 100, Some(&liar));
        assert!(matches!(
            outcome,
            Some(AcceptOutcome::Parked(
                BatchIngestError::DerivationMismatch { .. }
            ))
        ));
    }

    #[test]
    fn test_an_undecodable_inscription_and_a_gap_are_held_not_fatal() {
        let mut chain = ZoneChain::new(1);
        let empty = ReplayTree::empty();
        let b1 = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        // Garbage on the channel: an entry without a batch, skipped, the lineage goes on.
        chain.apply_extension(
            vec![ChannelEntry::new(msg(1), MsgId::root(), &[0xff, 0xff])],
            None,
        );
        assert!(chain.view()[0].batch.is_none());
        assert_eq!(chain.head_statement(), None);
        // The next batch chains on the garbage entry's msg and applies on the empty statement.
        chain.apply_extension(vec![entry(2, 1, Some(b1.clone()))], None);
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 1);
        // An entry the SDK reports before its parent: a gap in the lineage, visible, held.
        chain.apply_extension(vec![entry(4, 3, None)], None);
        assert_eq!(chain.check_for_gaps_in_lineage().unwrap().msg, msg(4));
        // A short leaf does not apply: the replay says so, nothing breaks.
        let bad = Batch {
            from_lez_block_id: 2,
            to_lez_block_id: 2,
            changes: vec![Change::insert(1, vec![1, 2, 3])],
            root_after: b1.root_after,
        };
        chain.apply_extension(vec![entry(5, 4, Some(bad))], None);
        let last = chain.view_outcomes().last().unwrap().1.clone();
        assert!(matches!(last, Err(BatchIngestError::Deserialize(_))));
        // Finalizing the garbage entry alone: no batch, no outcome, the final msg moves.
        let mut chain = ZoneChain::new(1);
        assert_eq!(
            chain.apply_finalized(ChannelEntry::new(msg(1), MsgId::root(), &[]), 10, None),
            None
        );
        assert_eq!(chain.final_msg(), msg(1));
    }

    /// A correction (a batch starting inside the covered span) restates the tree from the
    /// first wrong batch on, replayed on the tree the channel states before it: on the final
    /// tier of an indexer, whose statement the wrong batch never moved, it is the next batch
    /// (the derivation decides it as any batch); in the sequencer's view it supersedes the
    /// applied batches whose span it re-covers, replaying on the tree before them wherever that
    /// tree is: a replay, the final state, or inside the final tier.
    #[test]
    fn test_a_correction_moves_a_frozen_statement_and_supersedes_the_batches_it_re_covers() {
        let empty = ReplayTree::empty();
        let b1 = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        let mut one = empty.clone();
        one.apply(&b1.changes).unwrap();
        // The sequencer batched leaf 1 = leaf(2) from a LEZ block a Bedrock reorg replaced;
        // the canonical block 2 registered leaf(3) there.
        let wrong = batch(2, 2, vec![Change::insert(1, leaf(2))], &one);
        let mut truth = one.clone();
        truth.apply(&[Change::insert(1, leaf(3))]).unwrap();
        let oracle = Oracle {
            roots: vec![(1, one.root()), (2, truth.root())],
            read_to: 10,
        };
        // The indexer's final tier: the wrong batch parks, the heartbeat after it orphans.
        let mut chain = ZoneChain::new(1);
        assert!(matches!(
            chain.apply_finalized(entry(1, 0, Some(b1.clone())), 10, Some(&oracle)),
            Some(AcceptOutcome::Applied(_))
        ));
        assert!(matches!(
            chain.apply_finalized(entry(2, 1, Some(wrong.clone())), 20, Some(&oracle)),
            Some(AcceptOutcome::Parked(
                BatchIngestError::DerivationMismatch { .. }
            ))
        ));
        let heartbeat = batch(3, 3, vec![], &truth);
        assert!(matches!(
            chain.apply_finalized(entry(3, 2, Some(heartbeat)), 30, Some(&oracle)),
            Some(AcceptOutcome::Parked(_))
        ));
        assert_eq!(chain.stall().unwrap().orphans_since, 1);
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 1);
        // The correction: from the wrong batch's block to 3, on the tree the first batch
        // left. For the indexer it is the next batch: its statement never moved past the first.
        let correction = batch(2, 3, vec![Change::insert(1, leaf(3))], &one);
        assert_eq!(correction.root_after, truth.root().to_vec());
        assert!(!is_correction(chain.final_statement(), &correction));
        assert!(matches!(
            chain.apply_finalized(entry(4, 3, Some(correction.clone())), 40, Some(&oracle)),
            Some(AcceptOutcome::Applied(_))
        ));
        assert!(chain.stall().is_none());
        assert_eq!(chain.final_statement().unwrap().to_lez_block_id, 3);
        assert_eq!(chain.final_statement().unwrap().root, truth.root());
        // The parked ones stay parked (never valid), the first batch stands; the tier
        // continues after the correction.
        assert!(chain.final_entries()[1].error.is_some());
        assert!(chain.final_entries()[2].error.is_some());
        assert_eq!(chain.superseded(), HashSet::new());
        let b4 = batch(4, 4, vec![Change::insert(2, leaf(4))], &truth);
        let mut oracle = oracle;
        oracle.roots.push((4, Statement::from(&b4).root));
        assert!(matches!(
            chain.apply_finalized(entry(5, 4, Some(b4)), 50, Some(&oracle)),
            Some(AcceptOutcome::Applied(_))
        ));
        // A correction that lies parks like any batch.
        let mut liar = correction.clone();
        liar.root_after = vec![7; 32];
        let mut decided = ZoneChain::new(1);
        decided.apply_finalized(entry(1, 0, Some(b1.clone())), 10, Some(&oracle));
        assert!(matches!(
            decided.apply_finalized(entry(2, 1, Some(liar)), 20, Some(&oracle)),
            Some(AcceptOutcome::Parked(BatchIngestError::HashMismatch { .. }))
        ));
        // The sequencer's own view (no derivation): the wrong batch applied; the correction
        // starts inside the covered span, replays on the tree after the first batch and
        // supersedes the wrong one; the head is the restated tree. A correction may not end
        // before the statement.
        let mut view = ZoneChain::new(1);
        view.record_publish(entry(1, 0, Some(b1.clone())), None);
        assert_eq!(
            view.record_publish(entry(2, 1, Some(wrong.clone())), None),
            PublishRecord::Extended
        );
        assert_eq!(view.head_root(), wrong_root(&one));
        let short = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        assert_eq!(
            view.record_publish(entry(3, 2, Some(short)), None),
            PublishRecord::Skipped
        );
        assert!(is_correction(view.head_statement(), &correction));
        assert_eq!(
            view.record_publish(entry(4, 3, Some(correction)), None),
            PublishRecord::Extended
        );
        assert_eq!(view.head_root(), truth.root());
        assert_eq!(view.head_statement().unwrap().to_lez_block_id, 3);
        assert_eq!(view.superseded(), HashSet::from([[2; 32]]));
        // A correction after no batch the channel stands by parks: the correction covers
        // block 2 now, so no applied batch ends there.
        let unchained = batch(3, 4, vec![], &truth);
        assert_eq!(
            view.record_publish(entry(5, 4, Some(unchained)), None),
            PublishRecord::Skipped
        );
        // A batch starting inside the covered span whose changes do not reach its root parks.
        let inside = batch(2, 4, vec![], &truth);
        assert_eq!(
            view.record_publish(entry(6, 5, Some(inside)), None),
            PublishRecord::Skipped
        );
        // One from the registry's first block replays on the empty tree and supersedes every
        // batch before it.
        let whole = batch(
            1,
            4,
            vec![Change::insert(0, leaf(1)), Change::insert(1, leaf(3))],
            &empty,
        );
        assert_eq!(
            view.record_publish(entry(7, 6, Some(whole)), None),
            PublishRecord::Extended
        );
        assert_eq!(view.head_root(), truth.root());
        assert_eq!(
            view.superseded(),
            HashSet::from([[1; 32], [2; 32], [4; 32]])
        );
        // A correction whose boundary lies in the final tier (the sequencer's own view: the
        // wrong batch finalized before the contradiction showed) replays on the tier's tree
        // before that batch; one whose boundary is the final statement replays on the final
        // state.
        let mut two = one.clone();
        two.apply(&wrong.changes).unwrap();
        let b3 = batch(3, 3, vec![Change::insert(2, leaf(4))], &two);
        let mut tier = ZoneChain::new(1);
        for (n, b) in [(1, &b1), (2, &wrong), (3, &b3)] {
            assert!(matches!(
                tier.apply_finalized(entry(n, n - 1, Some(b.clone())), 10 * n as u64, None),
                Some(AcceptOutcome::Applied(_))
            ));
        }
        assert_eq!(tier.final_statement().unwrap().to_lez_block_id, 3);
        // Block 2 came back with leaf(3): the correction from 2 replays on the tree after the
        // first batch, inside the tier, and supersedes the second and third.
        let mut restated = one.clone();
        restated
            .apply(&[Change::insert(1, leaf(3)), Change::insert(2, leaf(4))])
            .unwrap();
        let correction = batch(
            2,
            4,
            vec![Change::insert(1, leaf(3)), Change::insert(2, leaf(4))],
            &one,
        );
        assert_eq!(
            tier.record_publish(entry(4, 3, Some(correction)), None),
            PublishRecord::Extended
        );
        assert_eq!(tier.head_root(), restated.root());
        assert_eq!(tier.superseded(), HashSet::from([[2; 32], [3; 32]]));
        // One from the final statement's block replays on the final state.
        let mut other = ZoneChain::new(1);
        for (n, b) in [(1, &b1), (2, &wrong)] {
            other.apply_finalized(entry(n, n - 1, Some(b.clone())), 10 * n as u64, None);
        }
        let again = batch(2, 2, vec![Change::insert(1, leaf(3))], &one);
        assert_eq!(
            other.record_publish(entry(3, 2, Some(again.clone())), None),
            PublishRecord::Extended
        );
        assert_eq!(other.superseded(), HashSet::from([[2; 32]]));
        let from_statement = batch(
            3,
            3,
            vec![Change::insert(2, leaf(4))],
            &other.head_state().clone(),
        );
        assert_eq!(
            other.record_publish(entry(4, 3, Some(from_statement)), None),
            PublishRecord::Extended
        );
        let back = batch(3, 3, vec![], &other.head_state().clone());
        // A correction from 3 replays on the tree after `again`: an empty one restates the
        // same root as `again`, so it does not reach the statement's root and parks.
        assert_eq!(
            other.record_publish(entry(5, 4, Some(back)), None),
            PublishRecord::Skipped
        );
    }

    /// The root the wrong batch of the test above states.
    fn wrong_root(one: &ReplayTree) -> [u8; 32] {
        let mut tree = one.clone();
        tree.apply(&[Change::insert(1, leaf(2))]).unwrap();
        tree.root()
    }

    /// Corners of the view: a parked entry keeps its batch in the persisted view, so a restart
    /// replays it to the same cause; a short `root_after` is a deserialization failure; an
    /// entry the SDK reports again is held once; finalizing the third of three held entries
    /// finalizes all three with that slot; a correction needs a statement.
    #[test]
    fn test_view_corners() {
        let empty = ReplayTree::empty();
        let b1 = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        let mut one = empty.clone();
        one.apply(&b1.changes).unwrap();
        let mut wrong = batch(2, 2, vec![], &one);
        wrong.root_after = vec![9; 32];
        let late = batch(3, 3, vec![], &one);
        let mut chain = ZoneChain::new(1);
        chain.apply_extension(
            vec![
                entry(1, 0, Some(b1.clone())),
                entry(2, 1, Some(wrong)),
                entry(3, 2, Some(late)),
            ],
            None,
        );
        let outcomes = |chain: &ZoneChain| -> Vec<Option<String>> {
            chain
                .view_outcomes()
                .map(|(_, o)| o.as_ref().err().map(ToString::to_string))
                .collect()
        };
        let before = outcomes(&chain);
        assert!(before[0].is_none());
        assert!(before[1].as_deref().unwrap().starts_with("Hash mismatch"));
        assert!(
            before[2]
                .as_deref()
                .unwrap()
                .starts_with("Unexpected block id: expected 2")
        );
        let mut restored = ZoneChain::new(1);
        restored.restore_view(&chain.encode_view(), None).unwrap();
        assert_eq!(outcomes(&restored), before);
        assert!(restored.view()[1].batch.is_some());
        assert_eq!(restored.head_statement(), chain.head_statement());
        // A short root is a deserialization failure, not a hash mismatch.
        let mut short_root = batch(2, 2, vec![], &one);
        short_root.root_after = vec![1, 2, 3];
        let mut fresh = ZoneChain::new(1);
        fresh.record_publish(entry(1, 0, Some(b1.clone())), None);
        assert_eq!(
            fresh.record_publish(entry(2, 1, Some(short_root)), None),
            PublishRecord::Skipped
        );
        assert!(matches!(
            fresh.view_outcomes().nth(1).unwrap().1,
            Err(BatchIngestError::Deserialize(_))
        ));
        // Held entries reported again are held once.
        fresh.apply_extension(vec![entry(1, 0, Some(b1.clone()))], None);
        assert_eq!(fresh.view().len(), 2);
        // Three held entries, the third finalized: all three are final, at that slot.
        let mut held = ZoneChain::new(1);
        let b2 = batch(2, 2, vec![], &one);
        let b3 = batch(3, 3, vec![], &one);
        held.apply_extension(
            vec![
                entry(1, 0, Some(b1.clone())),
                entry(2, 1, Some(b2)),
                entry(3, 2, Some(b3.clone())),
            ],
            None,
        );
        assert!(matches!(
            held.apply_finalized(entry(3, 2, Some(b3)), 50, None),
            Some(AcceptOutcome::Applied(_))
        ));
        assert_eq!(held.final_entries().len(), 3);
        assert!(held.final_entries().iter().all(|f| f.l1_slot == 50));
        assert!(held.view().is_empty());
        assert_eq!(held.final_statement().unwrap().to_lez_block_id, 3);
        // No statement, no correction: the first batch is a first batch.
        assert!(!is_correction(None, &b1));
    }

    /// A correction in the view behind a final tier the derivation has still to decide waits
    /// with it, and applies once the derivation decides (counted with the final decision).
    #[test]
    fn test_a_correction_waits_behind_a_waiting_final_tier() {
        let empty = ReplayTree::empty();
        let b1 = batch(1, 1, vec![Change::insert(0, leaf(1))], &empty);
        let mut oracle = Oracle {
            roots: vec![(1, Statement::from(&b1).root)],
            read_to: 0,
        };
        let mut chain = ZoneChain::new(1);
        assert!(matches!(
            chain.apply_finalized(entry(1, 0, Some(b1.clone())), 10, Some(&oracle)),
            Some(AcceptOutcome::RetryableFailure(_))
        ));
        chain.apply_extension(vec![entry(2, 1, Some(b1.clone()))], Some(&oracle));
        assert!(matches!(
            chain.view_outcomes().next().unwrap().1,
            Err(BatchIngestError::LezNotRead { to: 1 })
        ));
        oracle.read_to = 1;
        assert_eq!(chain.retry_replays(Some(&oracle)), 2);
        assert!(chain.final_entries()[0].error.is_none());
        assert!(chain.view_outcomes().next().unwrap().1.is_ok());
        assert_eq!(chain.superseded(), HashSet::from([[1; 32]]));
    }

    /// The first batch starts at the registry's first LEZ block; one starting anywhere else
    /// parks.
    #[test]
    fn test_the_first_batch_starts_at_the_first_lez_block() {
        let mut chain = ZoneChain::new(49_431);
        let empty = ReplayTree::empty();
        let b1 = batch(49_431, 49_500, vec![Change::insert(0, leaf(1))], &empty);
        assert_eq!(
            chain.record_publish(entry(1, 0, Some(b1.clone())), None),
            PublishRecord::Extended
        );
        assert_eq!(chain.head_statement().unwrap().to_lez_block_id, 49_500);
        // The same batch again, chained on the first: a correction restating the same tree; it
        // applies and supersedes the first.
        assert_eq!(
            chain.record_publish(entry(2, 1, Some(b1.clone())), None),
            PublishRecord::Extended
        );
        assert_eq!(chain.superseded(), HashSet::from([[1; 32]]));
        // A batch skipping a block parks.
        let b3 = batch(49_502, 49_502, vec![], &empty);
        assert_eq!(
            chain.record_publish(entry(3, 2, Some(b3)), None),
            PublishRecord::Skipped
        );
        assert!(matches!(
            chain.view_outcomes().nth(2).unwrap().1,
            Err(BatchIngestError::UnexpectedBlockId {
                expected: 49_501,
                got: 49_502
            })
        ));
        // A chain that expects block 1 parks that first batch.
        let mut from_one = ZoneChain::new(1);
        assert_eq!(
            from_one.record_publish(entry(1, 0, Some(b1)), None),
            PublishRecord::Skipped
        );
    }
}
