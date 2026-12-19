//! The HTTP API a Module's node reads (its registry access): the valid roots with the batches
//! that carry them, the Merkle proof of a leaf at the newest valid root (the tree of the newest
//! applied batch, so a validator holds the root the proof is made against), a membership's
//! state as the LEZ head knows it. A Zone carries one or more registries: `/` lists them (the
//! one a request names alone), and every other endpoint is about one, named by `?registry=`
//! (its registry id, its config PDA in hex or its `tree_id` in hex; optional while the Zone
//! carries one registry). An answer states a fact once, and a count ends in `_count` (the
//! mirrored `ConfigState` keeps the program's own field names). 32-byte field elements are
//! hex, little-endian (RLN-API Appendix B); LEZ hashes, channel ids and the 32-byte fields of
//! the program's states (the `tree_id`, the treasury, a membership's `holder`) are hex; the
//! registration program's account id is base58, as LEZ prints it. Every answer carries `head`:
//! `lez_block_id` and `lez_timestamp_ms`, the LEZ block the trees are at, and, on the endpoints
//! about one registry, its tree's `root` there (ahead of the batches while changes wait; at `/`
//! that root is the registry's `tree.root`). Where a batch stands on
//! Bedrock is its `channel_status`, the Zone SDK's word: `pending` (published, no Bedrock block
//! yet), `adopted` (in a block on the current branch), `finalized` (with the `l1_slot`). Only the
//! batches that applied and no correction superseded are served as roots; the first that did
//! not apply is the `stall` in `/`. Every key is always present: a value that does not apply is
//! `null`, never absent. Every root and proof comes with the tree's `depth`, the program's.

use std::sync::{Arc, RwLock};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use rln_layouts::{LEAF_CAPACITY, MEMBERSHIP_TREE_DEPTH};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    batch::{Batch, Change, Kind, TreeEntry},
    channel::BatchIngestError,
    registry::{EMPTY_ROOT, Membership, Mirror, Registry, RegistryId, RootTimestampError},
    state::{ChannelStatus, NodeState},
};

/// The node's state behind the API and the SDK loops, one writer at a time.
pub type Shared = Arc<RwLock<NodeState>>;

/// One tree change a batch carried, as the API shows it, with the LEZ transaction behind it
/// as the tree knows it (a batch carries no transaction hash; a leaf index is never reused, so
/// the membership at that leaf is the one the change is about).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeRecord {
    pub kind: ChangeKind,
    pub leaf_index: u64,
    /// The leaf inserted, 32 bytes little-endian in hex; `None` for a removal.
    pub rate_commitment: Option<String>,
    /// The LEZ transaction that made the change: the `Register` of an insert, the `Slash` or
    /// `Erase` of a removal; `None` for a removal by expiry (no transaction) or a leaf this
    /// node's tree does not hold.
    pub lez_tx_hash: Option<String>,
}

/// The two tree operations, as the API names them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Insert,
    Remove,
}

impl ChangeRecord {
    fn from_change(change: &Change, head: &Mirror) -> Option<Self> {
        Some(match change.kind.as_ref()? {
            Kind::Insert(insert) => Self {
                kind: ChangeKind::Insert,
                leaf_index: insert.leaf_index,
                rate_commitment: Some(hex::encode(&insert.rate_commitment)),
                lez_tx_hash: head
                    .membership_at(insert.leaf_index)
                    .map(|(_, m)| m.registered.lez_tx_hash.to_string()),
            },
            Kind::Remove(remove) => Self {
                kind: ChangeKind::Remove,
                leaf_index: remove.leaf_index,
                rate_commitment: None,
                lez_tx_hash: head
                    .membership_at(remove.leaf_index)
                    .and_then(|(_, m)| m.ended.map(|(_, p)| p.lez_tx_hash.to_string())),
            },
        })
    }
}

/// A channel entry as the API shows it for one registry: its span, the registry's root after
/// it and the changes it made to the registry's tree when it carries a batch, its
/// `channel_status` and, finalized, the L1 slot of the block that finalized it. The replay's
/// error stays internal: the API serves the applied entries and the `stall`.
#[derive(Debug, Clone, Serialize)]
pub struct EntryView {
    pub msg_id: String,
    pub parent_msg: String,
    /// `None` for an entry that carries no batch.
    pub from_lez_block_id: Option<u64>,
    pub to_lez_block_id: Option<u64>,
    /// The root of the registry's tree after the batch: the one its entry for the tree states,
    /// or, when the batch did not change the tree, the root the channel stood by before it.
    /// Served once per run of batches (`RootWindowEntry::root`), not per batch.
    #[serde(skip)]
    pub root: Option<String>,
    /// The changes the batch made to the registry's tree: none when it has no entry for it.
    pub changes: Vec<ChangeRecord>,
    pub channel_status: ChannelStatus,
    /// The L1 slot of the block that finalized it; `null` before.
    pub l1_slot: Option<u64>,
    /// A later correction re-covered its span: its root is not valid any more. Never served:
    /// `/roots` lists the batches the channel stands by.
    #[serde(skip)]
    pub superseded: bool,
    /// Why its batch did not apply, when it did not (retryable: not decided yet).
    #[serde(skip)]
    pub error: Option<BatchIngestError>,
    /// Where the entry is in the channel state, to read its changes when they are served.
    #[serde(skip)]
    at: EntryAt,
}

/// An entry of the final tier or of the view, by its position.
#[derive(Debug, Clone, Copy)]
enum EntryAt {
    Final(usize),
    View(usize),
}

/// The version of the answers' shape, served at `/` as `api_version`: it moves when a key is
/// removed or renamed, or when a value changes type or meaning; a key added to an answer does
/// not move it. A reader checks it once and refuses a version it was not written for, instead
/// of failing on a missing key.
pub const API_VERSION: u32 = 1;

/// The most roots `/roots/{window_size}` serves, whatever the window asked.
pub const MAX_ROOTS_WINDOW: usize = 100;

/// The default leading root window active at `from_ms` for `/roots/history`.
pub const DEFAULT_HISTORY_WINDOW: usize = 5;

/// The most roots `/roots/history` serves in one answer.
pub const MAX_HISTORY_ROOTS: usize = 500;

/// The most batches listed for one root: the one that produced it and the newest ones that
/// carry it (a root may stand for months of heartbeats; `batch_count` says how many there are).
pub const MAX_ROOT_BATCHES: usize = 10;

/// The most memberships `/memberships` lists per kind in one answer (`limit`, `offset`).
pub const MAX_MEMBERSHIPS_PAGE: usize = 1_000;

impl EntryView {
    #[expect(clippy::too_many_arguments, reason = "one field each")]
    fn new(
        msg: [u8; 32],
        parent: [u8; 32],
        batch: Option<&Batch>,
        channel_status: ChannelStatus,
        l1_slot: Option<u64>,
        error: Option<&BatchIngestError>,
        superseded: bool,
        head: &Mirror,
        carried: &mut [u8; 32],
        at: EntryAt,
    ) -> Self {
        let entry = batch.and_then(|b| head.tree_id().and_then(|tree_id| b.entry(&tree_id)));
        // An entry without a batch has nothing to apply and nothing to park on.
        let error = error.filter(|_| batch.is_some()).cloned();
        let root = batch.map(|_| entry.and_then(TreeEntry::root).unwrap_or(*carried));
        // The channel stands by the root of a batch that applied and no correction re-covered:
        // the next batch that leaves the tree alone carries it further.
        if let Some(root) = root
            && error.is_none()
            && !superseded
        {
            *carried = root;
        }
        Self {
            msg_id: hex::encode(msg),
            parent_msg: hex::encode(parent),
            from_lez_block_id: batch.map(|b| b.from_lez_block_id),
            to_lez_block_id: batch.map(|b| b.to_lez_block_id),
            root: root.map(hex::encode),
            changes: vec![],
            channel_status,
            l1_slot,
            superseded,
            error,
            at,
        }
    }

    /// The entry with the changes its batch made to the registry's tree, each with the LEZ
    /// transaction behind it: read for the entries a request serves, never for the whole
    /// history.
    pub fn with_changes(mut self, state: &NodeState, head: &Mirror) -> Self {
        let batch = match self.at {
            EntryAt::Final(i) => state
                .zone
                .final_entries()
                .get(i)
                .and_then(|entry| entry.batch_ref()),
            EntryAt::View(i) => state
                .zone
                .view()
                .get(i)
                .and_then(|entry| entry.batch.as_ref()),
        };
        let entry = batch.and_then(|b| head.tree_id().and_then(|tree_id| b.entry(&tree_id)));
        self.changes = entry.map_or_else(Vec::new, |entry| {
            entry
                .changes
                .iter()
                .filter_map(|change| ChangeRecord::from_change(change, head))
                .collect()
        });
        self
    }

    /// Whether the entry carries a batch the replay applied that no correction superseded: its
    /// root is valid.
    pub fn applied(&self) -> bool {
        self.root.is_some() && self.error.is_none() && !self.superseded
    }

    /// Whether the entry's batch removes at least one leaf from the registry's tree.
    fn has_removal(&self, state: &NodeState, head: &Mirror) -> bool {
        let batch = match self.at {
            EntryAt::Final(i) => state
                .zone
                .final_entries()
                .get(i)
                .and_then(|entry| entry.batch_ref()),
            EntryAt::View(i) => state
                .zone
                .view()
                .get(i)
                .and_then(|entry| entry.batch.as_ref()),
        };
        batch
            .and_then(|b| head.tree_id().and_then(|tree_id| b.entry(&tree_id)))
            .is_some_and(|entry| {
                entry
                    .changes
                    .iter()
                    .any(|change| matches!(change.kind, Some(Kind::Remove(_))))
            })
    }
}

/// Every entry of the channel, final tier first then the view, as the API shows them for the
/// registry `head` mirrors, without their changes (`EntryView::with_changes`): one pass over
/// the channel, nothing decoded and no membership looked up.
pub fn entries(state: &NodeState, head: &Mirror) -> Vec<EntryView> {
    let superseded = state.zone.superseded();
    // The root the channel stands by for this registry: the empty tree's until a batch names it.
    let mut carried = *EMPTY_ROOT;
    let mut out: Vec<EntryView> = state
        .zone
        .final_entries()
        .iter()
        .enumerate()
        .map(|(i, f)| {
            EntryView::new(
                f.msg,
                f.parent,
                f.batch_ref(),
                ChannelStatus::Finalized,
                Some(f.l1_slot),
                f.error.as_ref(),
                superseded.contains(&f.msg),
                head,
                &mut carried,
                EntryAt::Final(i),
            )
        })
        .collect();
    for (i, (entry, outcome)) in state.zone.view_outcomes().enumerate() {
        let msg: [u8; 32] = entry.msg.into();
        let status = if state.is_pending(&msg) {
            ChannelStatus::Pending
        } else {
            ChannelStatus::Adopted
        };
        out.push(EntryView::new(
            msg,
            entry.parent.into(),
            entry.batch.as_ref(),
            status,
            None,
            outcome.as_ref().err(),
            superseded.contains(&msg),
            head,
            &mut carried,
            EntryAt::View(i),
        ));
    }
    out
}

/// The batches carrying one root, the one that produced it first (its changes made the root),
/// then the newest that carry it, `MAX_ROOT_BATCHES` at most; `batch_count` is how many batches
/// the run holds and `carried_to` the LEZ block the newest of them ends at.
pub struct RootEntry {
    pub entries: Vec<EntryView>,
    pub batch_count: usize,
    carried_to: u64,
}

impl RootEntry {
    pub fn produced_by(&self) -> &EntryView {
        &self.entries[0]
    }

    pub fn carried_to_lez_block_id(&self) -> u64 {
        self.carried_to
    }
}

/// The roots of one registry newest first, at most `window_size`: one entry per run of applied
/// batches carrying the same root, the batch that produced it first and every batch of the run
/// after it (heartbeats and the batches of the Zone's other registries, as a rule). A root the
/// tree comes back to later is a new run.
pub fn roots_of(state: &NodeState, head: &Mirror, window_size: usize) -> Vec<RootEntry> {
    let mut runs: Vec<Vec<EntryView>> = vec![];
    for entry in entries(state, head).into_iter().filter(EntryView::applied) {
        match runs.last_mut() {
            Some(run) if run[0].root == entry.root => run.push(entry),
            _ => runs.push(vec![entry]),
        }
    }
    runs.reverse();
    runs.truncate(window_size.min(MAX_ROOTS_WINDOW));
    runs.into_iter()
        .map(|mut run| {
            let batch_count = run.len();
            let carried_to = run
                .iter()
                .filter_map(|e| e.to_lez_block_id)
                .max()
                .unwrap_or_default();
            // The producing batch, then the newest that carry the root.
            if batch_count > MAX_ROOT_BATCHES {
                run.drain(1..=batch_count - MAX_ROOT_BATCHES);
            }
            RootEntry {
                entries: run
                    .into_iter()
                    .map(|entry| entry.with_changes(state, head))
                    .collect(),
                batch_count,
                carried_to,
            }
        })
        .collect()
}

/// One canonical, non-superseded root as `/roots/history` shows it: its LEZ block span, the
/// LEZ timestamp interval `[from_timestamp_ms, to_timestamp_ms]` during which it was the active
/// root, whether its producing batch removed a leaf, its Bedrock settlement status and, when
/// finalized, its `l1_slot`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoricalRootEntry {
    pub root: String,
    pub from_lez_block_id: u64,
    pub to_lez_block_id: u64,
    pub from_timestamp_ms: u64,
    pub to_timestamp_ms: u64,
    pub has_removal: bool,
    pub channel_status: ChannelStatus,
    pub l1_slot: Option<u64>,
}

/// Canonical, non-superseded `adopted`/`finalized` roots valid over `[from_ms, to_ms]`, plus
/// the leading `window` prior valid roots active at `from_ms` (truncated at any removal active
/// before `from_ms`, while preserving earlier roots on removals inside `[from_ms, to_ms]` and
/// ignoring removals after `to_ms`). Returned newest first, capped at `limit` (`truncated` is
/// `true` when more roots matched).
pub fn roots_history_of(
    state: &NodeState,
    head: &Mirror,
    from_ms: u64,
    to_ms: u64,
    window: usize,
    limit: usize,
) -> Result<(Vec<HistoricalRootEntry>, bool), &'static str> {
    let mut runs: Vec<Vec<EntryView>> = vec![];
    for entry in entries(state, head)
        .into_iter()
        .filter(|e| e.applied() && e.channel_status != ChannelStatus::Pending)
    {
        match runs.last_mut() {
            Some(run) if run[0].root == entry.root => run.push(entry),
            _ => runs.push(vec![entry]),
        }
    }
    if runs.is_empty() {
        return Ok((vec![], false));
    }
    let mut all: Vec<HistoricalRootEntry> = Vec::with_capacity(runs.len());
    for run in &runs {
        let produced_by = &run[0];
        let produced_to = produced_by.to_lez_block_id.unwrap_or_default();
        let from_timestamp_ms = head.root_timestamp_at(produced_to).map_err(|err| match err {
            RootTimestampError::HeadBehind => "zone LEZ mirror is catching up; retry shortly",
            RootTimestampError::TimestampsUnindexed => {
                "historical root timestamps are not indexed yet: restart once with REBUILD_TREE=true"
            }
        })?;
        let carried_to = run
            .iter()
            .filter_map(|e| e.to_lez_block_id)
            .max()
            .unwrap_or_default();
        all.push(HistoricalRootEntry {
            root: produced_by.root.clone().unwrap_or_default(),
            from_lez_block_id: produced_by.from_lez_block_id.unwrap_or_default(),
            to_lez_block_id: carried_to,
            from_timestamp_ms,
            to_timestamp_ms: from_timestamp_ms,
            has_removal: produced_by.has_removal(state, head),
            channel_status: produced_by.channel_status,
            l1_slot: produced_by.l1_slot,
        });
    }
    let n = all.len();
    for i in 0..n {
        let next_ts = if i + 1 < n {
            all[i + 1].from_timestamp_ms
        } else {
            state.head().lez_timestamp_ms
        };
        all[i].to_timestamp_ms = all[i].from_timestamp_ms.max(next_ts);
    }

    let in_range: Vec<usize> = match (0..n)
        .find(|&i| all[i].to_timestamp_ms >= from_ms && all[i].from_timestamp_ms <= to_ms)
    {
        Some(first) => {
            let last = (first..n)
                .rfind(|&i| all[i].to_timestamp_ms >= from_ms && all[i].from_timestamp_ms <= to_ms)
                .unwrap_or(first);
            (first..=last).collect()
        }
        None => vec![],
    };

    let mut leading: Vec<usize> = vec![];
    if let Some(&first) = in_range.first() {
        let active_before_from = all[first].from_timestamp_ms < from_ms;
        if !(active_before_from && all[first].has_removal) {
            let need = if active_before_from {
                window.saturating_sub(1)
            } else {
                window
            };
            for p in (0..first).rev() {
                if leading.len() >= need {
                    break;
                }
                leading.push(p);
                if all[p].has_removal {
                    break;
                }
            }
        }
    } else if let Some(last_before) = (0..n).rfind(|&i| all[i].to_timestamp_ms < from_ms) {
        for p in (0..=last_before).rev() {
            if leading.len() >= window {
                break;
            }
            leading.push(p);
            if all[p].has_removal {
                break;
            }
        }
    }
    leading.reverse();

    let mut selected: Vec<HistoricalRootEntry> = leading
        .into_iter()
        .chain(in_range)
        .map(|i| all[i].clone())
        .collect();
    selected.reverse();
    if let Some(cut) = selected
        .iter()
        .position(|e| e.has_removal && e.from_timestamp_ms < from_ms)
    {
        selected.truncate(cut + 1);
    }
    let truncated = selected.len() > limit;
    selected.truncate(limit);
    Ok((selected, truncated))
}

/// The newest applied entry, a finalized one only when `finalized_only`.
pub fn newest(state: &NodeState, head: &Mirror, finalized_only: bool) -> Option<EntryView> {
    entries(state, head)
        .into_iter()
        .rev()
        .find(|e| e.applied() && (e.channel_status == ChannelStatus::Finalized || !finalized_only))
}

#[derive(Clone)]
pub struct AppState {
    pub state: Shared,
    /// The registries of the Zone: `logos:<reference>:<config PDA hex>` each.
    pub registries: Vec<RegistryId>,
    /// The registration program, base58.
    pub registration_program: String,
    pub zone_channel_id: String,
    pub lez_channel_id: String,
    /// The key the Zone channel is held by, hex: the sequencer's own, the one an indexer was
    /// given (`ZONE_SEQUENCER_KEY`); `None` on an indexer given none.
    pub sequencer_key: Option<String>,
    /// `sequencer` or `indexer`.
    pub mode: String,
}

/// Which registry a request is about: `?registry=` its registry id
/// (`logos:<reference>:<config PDA hex>`), its config PDA in hex or its `tree_id` in hex. A Zone
/// that carries one registry needs none.
#[derive(Debug, Default, Deserialize)]
pub struct RegistryQuery {
    registry: Option<String>,
}

/// The part of a list a request asks for: `?limit=` (`MAX_MEMBERSHIPS_PAGE` at most, and by
/// default) and `?offset=`.
#[derive(Debug, Default, Deserialize)]
pub struct PageQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

/// Query parameters for `/roots/history`: `?registry=`, `?from_ms=`, `?to_ms=`, optional
/// `?window=` (`DEFAULT_HISTORY_WINDOW` by default, `MAX_ROOTS_WINDOW` at most) and `?limit=`
/// (`MAX_HISTORY_ROOTS` by default and at most).
#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    registry: Option<String>,
    from_ms: u64,
    to_ms: u64,
    window: Option<usize>,
    limit: Option<usize>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(summary))
        .route("/health", get(|| async { "ok" }))
        .route("/roots/history", get(roots_history))
        .route("/roots/{window_size}", get(roots))
        .route("/merkle_proof/{leaf}", get(merkle_proof))
        .route("/memberships", get(memberships))
        .with_state(state)
}

/// The mirror a request names; the only one when the Zone carries one registry and the request
/// names none. `Ok(None)` when it names none and the Zone carries several.
fn named<'a>(
    head: &'a Registry,
    query: &RegistryQuery,
) -> Result<Option<&'a Mirror>, (StatusCode, Json<Value>)> {
    let wanted = query.registry.as_deref().map(str::trim).unwrap_or_default();
    if wanted.is_empty() {
        return Ok(match head.mirrors() {
            [only] => Some(only),
            _ => None,
        });
    }
    // The hex after the last `:` of a registry id, or the hex given alone.
    let hex_part = wanted
        .rsplit(':')
        .next()
        .unwrap_or(wanted)
        .trim_start_matches("0x")
        .to_lowercase();
    head.mirrors()
        .iter()
        .find(|mirror| {
            hex::encode(mirror.config_account().value()) == hex_part
                || mirror
                    .tree_id()
                    .is_some_and(|tree_id| hex::encode(tree_id) == hex_part)
        })
        .map(Some)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "this Zone carries no such registry"))
}

/// The mirror a request about one registry names (`named`); a request that names none on a Zone
/// of several registries is refused.
fn selected<'a>(
    head: &'a Registry,
    query: &RegistryQuery,
) -> Result<&'a Mirror, (StatusCode, Json<Value>)> {
    named(head, query)?.ok_or_else(|| {
        error(
            StatusCode::BAD_REQUEST,
            "this Zone carries several registries: name one with ?registry=<registry id, config \
             PDA hex or tree_id hex> (GET / lists them)",
        )
    })
}

/// A root of the valid-root window as the API shows it: the LEZ blocks it stood for
/// (`from_lez_block_id` of the batch that produced it to `to_lez_block_id` of the newest batch
/// carrying it), and `batches`, every batch of the run, the producing one first (its `changes`
/// made the root; the ones after it carry it further with none), each with its own span.
#[derive(Serialize)]
struct RootWindowEntry {
    root: String,
    from_lez_block_id: u64,
    to_lez_block_id: u64,
    /// How many batches carry the root; `batches` lists `MAX_ROOT_BATCHES` of them at most.
    batch_count: usize,
    batches: Vec<EntryView>,
}

impl RootWindowEntry {
    fn new(run: RootEntry) -> Self {
        let produced_by = run.produced_by();
        Self {
            root: produced_by.root.clone().unwrap_or_default(),
            from_lez_block_id: produced_by.from_lez_block_id.unwrap_or_default(),
            to_lez_block_id: run.carried_to_lez_block_id(),
            batch_count: run.batch_count,
            batches: run.entries,
        }
    }
}

/// `body` plus `head`, where the registry's tree is: `lez_block_id` (the LEZ block applied
/// last), `lez_timestamp_ms` and the `root` there.
fn with_head(state: &NodeState, mirror: &Mirror, mut body: Value) -> Json<Value> {
    body["head"] = json!({
        "lez_block_id": state.head().lez_block_id,
        "lez_timestamp_ms": state.head().lez_timestamp_ms,
        "root": hex::encode(mirror.root()),
    });
    Json(body)
}

fn root_ref(entry: Option<EntryView>) -> Value {
    match entry {
        Some(e) => json!({ "root": e.root, "to_lez_block_id": e.to_lez_block_id }),
        None => Value::Null,
    }
}

/// The mirrored `ConfigState` as the API shows it: the program's fields, 32-byte ids in hex,
/// the price as a decimal string.
fn config_view(head: &Mirror) -> Value {
    match head.config() {
        Some(c) => json!({
            "tree_id": hex::encode(c.tree_id),
            "price_per_unit": c.price_per_unit.to_string(),
            "treasury_account_id": hex::encode(c.treasury_account_id),
            "total_registrations": c.total_registrations,
            "max_total_rate_limit": c.max_total_rate_limit,
            "current_total_rate_limit": c.current_total_rate_limit,
            "active_duration_for_new_memberships_sec": c.active_duration_for_new_memberships_sec,
            "grace_period_duration_for_new_memberships_sec":
                c.grace_period_duration_for_new_memberships_sec,
            "min_rate_limit": c.min_rate_limit,
            "max_rate_limit": c.max_rate_limit,
            "next_index": c.next_index,
        }),
        None => Value::Null,
    }
}

/// One registry of the Zone as `/` shows it: its id, its mirrored config (which carries its
/// `tree_id` and its `next_index`), its tree's counters and root at the LEZ head, the messages
/// applied to it, the inconsistencies its rules met and its newest roots on the channel.
fn registry_view(app: &AppState, state: &NodeState, mirror: &Mirror) -> Value {
    let registry_id = app
        .registries
        .iter()
        .find(|id| id.config() == mirror.config_account())
        .map(RegistryId::canonical);
    json!({
        "registry_id": registry_id,
        "config": config_view(mirror),
        "tree": {
            "depth": MEMBERSHIP_TREE_DEPTH,
            "capacity": LEAF_CAPACITY,
            "live_leaf_count": mirror.live().len(),
            "expired_leaf_count": mirror.expired().len(),
            "root": hex::encode(mirror.root()),
        },
        "messages": {
            "register_count": mirror.counts.register,
            "extend_count": mirror.counts.extend,
            "slash_count": mirror.counts.slash,
            "erase_count": mirror.counts.erase,
        },
        "inconsistency_count": mirror.counts.inconsistencies,
        "newest_published": root_ref(newest(state, mirror, false)),
        "newest_finalized": root_ref(newest(state, mirror, true)),
    })
}

/// The Zone: its channels, where the LEZ chain and the zone channel stand, and `registries`,
/// one object per registry it carries (`registry_view`), the one the request names alone when
/// it names one (`?registry=`). One shape whatever the request: a registry's keys are in its
/// object, never at the top level. `inconsistency_count` counts the decoder's and every
/// registry's.
async fn summary(
    State(app): State<AppState>,
    Query(query): Query<RegistryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let head = state.head();
    // The registry the request names, when it names one: the answer lists that one alone.
    let one = match query.registry.as_deref().map(str::trim) {
        Some(wanted) if !wanted.is_empty() => named(head, &query)?,
        _ => None,
    };
    let first = &head.mirrors()[0];
    let applied = entries(&state, first)
        .iter()
        .filter(|e| e.applied())
        .count();
    let registries: Vec<Value> = head
        .mirrors()
        .iter()
        .filter(|mirror| one.is_none_or(|one| one.config_account() == mirror.config_account()))
        .map(|mirror| registry_view(&app, &state, mirror))
        .collect();
    let inconsistencies = head.counts.inconsistencies
        + head
            .mirrors()
            .iter()
            .map(|mirror| mirror.counts.inconsistencies)
            .sum::<u64>();
    let mut body = json!({
        "api_version": API_VERSION,
        "registration_program": app.registration_program,
        "lez_channel_id": app.lez_channel_id,
        "zone_channel_id": app.zone_channel_id,
        "sequencer_key": app.sequencer_key,
        "mode": app.mode,
        "registries": registries,
        "inconsistency_count": inconsistencies,
        "reverted_count": head.counts.reverted,
        "clock_regression_count": head.counts.clock_regressions,
        "pending_change_count": state.pending_changes.len(),
        "batch_count": applied,
        "stall": state.zone.stall(),
        "in_flight": state.in_flight().map(hex::encode),
        "lez": {
            "finalized_block_id": state.lez.final_registry().lez_block_id,
            "skipped_count": state.lez_skipped().count,
            "skipped_since_final_count": state.lez_skipped().since_final,
            "last_skipped": state.lez_skipped().last,
        },
        "orphaned_count": state.orphaned_count(),
        "superseded_count": state.zone.superseded().len(),
        "parked_count": state.zone.parked(),
        "endpoints": [
            "/?registry={registry}",
            "/roots/{window_size}?registry={registry}",
            "/roots/history?registry={registry}&from_ms={from_ms}&to_ms={to_ms}",
            "/merkle_proof/{leaf_index or id_commitment}?registry={registry}",
            "/memberships?registry={registry}",
            "/health"
        ],
    });
    // Where the LEZ chain is adopted to; a registry's root there is its `tree.root`.
    body["head"] = json!({
        "lez_block_id": head.lez_block_id,
        "lez_timestamp_ms": head.lez_timestamp_ms,
    });
    Ok(Json(body))
}

/// The newest `window_size` roots of one registry a batch carries, newest first, each with
/// every batch of its run (the head's own root, ahead of the batches while changes wait, is
/// `head.root`), and `slashed`: the memberships a `Slash` ended in a LEZ block after the oldest
/// root served, with the identity secret it revealed. A root from before a `Slash` still holds
/// the slashed leaf, so a validator refuses the proofs made with one of these secrets (RFC
/// "Slashed before removed").
async fn roots(
    State(app): State<AppState>,
    Path(window_size): Path<usize>,
    Query(query): Query<RegistryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let mirror = selected(state.head(), &query)?;
    let roots: Vec<_> = roots_of(&state, mirror, window_size)
        .into_iter()
        .map(RootWindowEntry::new)
        .collect();
    let oldest_to_lez_block_id = roots.last().map_or(0, |root| root.to_lez_block_id);
    let slashed: Vec<_> = mirror
        .slashed_after(oldest_to_lez_block_id)
        .into_iter()
        .map(|(id_commitment, m)| {
            json!({
                "id_commitment": hex::encode(id_commitment),
                "identity_secret": m.identity_secret.map(hex::encode),
                "leaf_index": m.leaf_index(),
                "lez_block_id": m.ended.map(|(_, at)| at.lez_block_id),
                "lez_tx_hash": m.ended.map(|(_, at)| at.lez_tx_hash.to_string()),
            })
        })
        .collect();
    Ok(with_head(
        &state,
        mirror,
        json!({
            "tree_id": mirror.tree_id().map(hex::encode),
            "depth": MEMBERSHIP_TREE_DEPTH,
            "roots": roots,
            "slashed": slashed,
        }),
    ))
}

/// Canonical, non-superseded `adopted`/`finalized` roots covering `[from_ms, to_ms]` plus the
/// leading `window` prior valid roots active at `from_ms`, newest first.
async fn roots_history(
    State(app): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if query.from_ms > query.to_ms {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "from_ms must be less than or equal to to_ms",
        ));
    }
    let window = query
        .window
        .unwrap_or(DEFAULT_HISTORY_WINDOW)
        .min(MAX_ROOTS_WINDOW);
    let limit = query
        .limit
        .unwrap_or(MAX_HISTORY_ROOTS)
        .min(MAX_HISTORY_ROOTS);
    let state = app.state.read().expect("state lock");
    let mirror = selected(
        state.head(),
        &RegistryQuery {
            registry: query.registry,
        },
    )?;
    let (roots, truncated) =
        roots_history_of(&state, mirror, query.from_ms, query.to_ms, window, limit)
            .map_err(|msg| error(StatusCode::SERVICE_UNAVAILABLE, msg))?;
    let slashed: Vec<_> = roots
        .last()
        .map(|oldest| mirror.slashed_after(oldest.to_lez_block_id))
        .unwrap_or_default()
        .into_iter()
        .map(|(id_commitment, m)| {
            json!({
                "id_commitment": hex::encode(id_commitment),
                "identity_secret": m.identity_secret.map(hex::encode),
                "leaf_index": m.leaf_index(),
                "lez_block_id": m.ended.map(|(_, at)| at.lez_block_id),
                "lez_tx_hash": m.ended.map(|(_, at)| at.lez_tx_hash.to_string()),
            })
        })
        .collect();
    Ok(with_head(
        &state,
        mirror,
        json!({
            "tree_id": mirror.tree_id().map(hex::encode),
            "depth": MEMBERSHIP_TREE_DEPTH,
            "from_ms": query.from_ms,
            "to_ms": query.to_ms,
            "window": window,
            "truncated": truncated,
            "roots": roots,
            "slashed": slashed,
        }),
    ))
}

/// A membership as the API shows it: the program's `MembershipState` fields (its `holder`, the
/// payer of its `Register`, in hex like the other 32-byte fields of the program's states), its
/// leaf value (`rate_commitment`, so a reader compares leaves without `/roots`), where it stands
/// on the LEZ clock the tree is at, whether its leaf is in the tree, what ended it, and where
/// it came from.
fn membership_view(id_commitment: [u8; 32], m: &Membership, now_ms: u64) -> Value {
    json!({
        "id_commitment": hex::encode(id_commitment),
        "leaf_index": m.leaf_index(),
        "holder": hex::encode(m.state.holder),
        "rate_limit": m.state.rate_limit,
        "rate_commitment": hex::encode(m.rate_commitment),
        "grace_period_start_timestamp_ms": m.state.grace_period_start_timestamp_ms,
        "active_duration_sec": m.state.active_duration_sec,
        "grace_period_duration_sec": m.state.grace_period_duration_sec,
        "expires_at_ms": m.expires_at_ms(),
        "status": m.status(now_ms),
        "in_tree": m.in_tree,
        "ended": m.ended.map(|(e, _)| e),
        "registered": {
            "lez_block_id": m.registered.lez_block_id,
            "lez_tx_hash": m.registered.lez_tx_hash.to_string(),
        },
        "ended_at": m.ended.map(|(_, p)| json!({
            "lez_block_id": p.lez_block_id,
            "lez_tx_hash": p.lez_tx_hash.to_string(),
        })),
    })
}

/// A membership of one registry by its leaf index (decimal) or its identity commitment (64
/// hex): its state as the LEZ head knows it, and the Merkle proof at the registry's newest
/// valid root (`proof.root`, the tree's root after the newest applied batch, with its
/// `to_lez_block_id`) while that tree holds the leaf: a proof made from it verifies against
/// `/roots` at once. A membership in the tree that no batch carries yet has no `proof`.
async fn merkle_proof(
    State(app): State<AppState>,
    Path(leaf): Path<String>,
    Query(query): Query<RegistryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let mirror = selected(state.head(), &query)?;
    let found = if let Ok(leaf_index) = leaf.parse::<u64>() {
        mirror.membership_at(leaf_index)
    } else {
        let bytes = hex::decode(leaf.trim_start_matches("0x"))
            .ok()
            .and_then(|v| <[u8; 32]>::try_from(v).ok());
        let Some(id_commitment) = bytes else {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "give a leaf index or an id_commitment of 32 bytes in hex",
            ));
        };
        mirror
            .membership(&id_commitment)
            .map(|m| (id_commitment, m))
    };
    let Some((id_commitment, membership)) = found else {
        return Err(error(StatusCode::NOT_FOUND, "no such membership"));
    };
    // The proof at the newest valid root: the registry's tree after the newest applied batch,
    // while it holds this leaf and the LEZ head says the leaf is in the tree (a removal no batch
    // carries yet takes the proof away at once).
    let proof = mirror.tree_id().and_then(|tree_id| {
        let trees = state.zone.head_state();
        trees
            .proof(&tree_id, membership.leaf_index())
            .filter(|(leaf, _)| membership.in_tree && *leaf == membership.rate_commitment)
            .map(|(leaf, proof)| {
                json!({
                    "depth": MEMBERSHIP_TREE_DEPTH,
                    "rate_commitment": hex::encode(leaf),
                    "path_elements": proof
                        .path_elements()
                        .iter()
                        .map(crate::registry::fr_to_bytes_le)
                        .map(hex::encode)
                        .collect::<Vec<_>>(),
                    "identity_path_index": proof.identity_path_index(),
                    "root": hex::encode(trees.root_of(&tree_id)),
                    "to_lez_block_id": state.covered_to(),
                })
            })
    });
    let mut body = membership_view(id_commitment, membership, state.head().lez_timestamp_ms);
    body["tree_id"] = json!(mirror.tree_id().map(hex::encode));
    // The newest published root is the proof's own (`proof.root`, `proof.to_lez_block_id`).
    body["newest_finalized"] = root_ref(newest(&state, mirror, true));
    body["proof"] = proof.unwrap_or(Value::Null);
    Ok(with_head(&state, mirror, body))
}

/// The memberships of one registry at the LEZ head: `live` (the leaf is in the tree),
/// `expired` (the expiry step removed the leaf, no `Erase` yet: with `live`, the memberships the
/// program still holds) and `ended` (a `Slash` or an `Erase`), the same keys per membership, by
/// leaf index. Each list holds `limit` memberships at most from `offset` on
/// (`MAX_MEMBERSHIPS_PAGE` at most, and by default); `live_count`, `expired_count` and
/// `ended_count` are the whole lists' sizes.
async fn memberships(
    State(app): State<AppState>,
    Query(query): Query<RegistryQuery>,
    Query(page): Query<PageQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let mirror = selected(state.head(), &query)?;
    let now_ms = state.head().lez_timestamp_ms;
    let limit = page
        .limit
        .unwrap_or(MAX_MEMBERSHIPS_PAGE)
        .min(MAX_MEMBERSHIPS_PAGE);
    let offset = page.offset.unwrap_or(0);
    let views = |selected: &[([u8; 32], &Membership)]| -> Vec<Value> {
        selected
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(id, m)| membership_view(*id, m, now_ms))
            .collect()
    };
    let (live, expired, ended) = (mirror.live(), mirror.expired(), mirror.ended());
    Ok(with_head(
        &state,
        mirror,
        json!({
            "tree_id": mirror.tree_id().map(hex::encode),
            "limit": limit,
            "offset": offset,
            "live_count": live.len(),
            "expired_count": expired.len(),
            "ended_count": ended.len(),
            "live": views(&live),
            "expired": views(&expired),
            "ended": views(&ended),
        }),
    ))
}

fn error(code: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (code, Json(json!({ "error": message })))
}

#[cfg(test)]
mod test {
    use common::{HashType, block::BlockHeader};
    use lb_core::mantle::ops::channel::MsgId;
    use rln::prelude::{Fr, IdentityKeys, PoseidonHash};
    use rln_layouts::Message;

    use super::*;
    use crate::{
        channel::ChannelEntry,
        lez::{
            Block, RegistryMessage,
            test_blocks::{config_account, initialize, tree_id},
        },
        registry::fr_to_bytes_le,
    };

    /// The first page of a list, the default.
    fn whole() -> Query<PageQuery> {
        Query(PageQuery::default())
    }

    /// No inscription bound in the tests: every batch fits.
    const MAX: usize = usize::MAX;
    /// The payer of every registration here, and so the holder of every membership.
    const PAYER: [u8; 32] = [4; 32];

    /// Block `block_id` at `1_000 * block_id` ms; block 1 carries the registry's `Initialize`
    /// first.
    fn block(block_id: u64, messages: Vec<RegistryMessage>) -> Block {
        let mut all = vec![];
        if block_id == 1 {
            all.push(initialize().into());
        }
        all.extend(messages);
        Block {
            header: BlockHeader {
                block_id,
                prev_block_hash: HashType([block_id as u8 - 1; 32]),
                hash: HashType([block_id as u8; 32]),
                timestamp: 1_000 * block_id,
            },
            messages: all,
            inconsistencies: 0,
            reverted: 0,
        }
    }

    fn id(n: u8) -> [u8; 32] {
        let mut id_commitment = [0u8; 32];
        id_commitment[0] = n;
        id_commitment
    }

    /// A `Register` of `id_commitment` that never expires within the tests' clock.
    fn register(id_commitment: [u8; 32]) -> RegistryMessage {
        Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: PAYER,
            now_ms: u64::MAX / 2,
        }
        .into()
    }

    fn registered(n: u8) -> RegistryMessage {
        register(id(n))
    }

    /// A `Slash` of `keys` carried by transaction `tx`.
    fn slash(keys: &IdentityKeys, tx: u8) -> RegistryMessage {
        let message = Message::Slash {
            tree_id: tree_id(),
            id_commitment: fr_to_bytes_le(&keys.id_commitment()),
            identity_secret: fr_to_bytes_le(&keys.identity_secret()),
        };
        RegistryMessage {
            tx_hash: HashType([tx; 32]),
            ..RegistryMessage::from(message)
        }
    }

    fn keys() -> IdentityKeys {
        IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng())
    }

    /// The registry id of the tests' one registry.
    fn registry_id() -> RegistryId {
        RegistryId::parse(&format!(
            "logos:test:{}",
            hex::encode(config_account().value())
        ))
        .unwrap()
    }

    /// A request that names no registry.
    fn any() -> Query<RegistryQuery> {
        Query(RegistryQuery::default())
    }

    /// A request that names the registry `registry`.
    fn of(registry: &str) -> Query<RegistryQuery> {
        Query(RegistryQuery {
            registry: Some(registry.into()),
        })
    }

    fn app(state: NodeState, mode: &str) -> AppState {
        AppState {
            state: Arc::new(RwLock::new(state)),
            registries: vec![registry_id()],
            registration_program: "test".into(),
            zone_channel_id: "aa".repeat(32),
            lez_channel_id: "01".repeat(32),
            sequencer_key: Some("0c".repeat(32)),
            mode: mode.into(),
        }
    }

    /// A sequencer that registered leaf 0 in LEZ block 1, published it (finalized on Bedrock
    /// at slot 500), then a heartbeat over block 2 (adopted) and one over block 3 (in flight).
    fn state() -> AppState {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(MsgId::from([1; 32]), MsgId::root(), &first);
        state.mark_adopted_up_to([1; 32]);
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([1; 32]),
                parent: MsgId::root(),
                batch: Some(first),
            },
            500,
        );
        state.apply_lez_adopted(&block(2, vec![])).unwrap();
        let second = state.next_batch(MAX).unwrap();
        state.record_publish(MsgId::from([2; 32]), MsgId::from([1; 32]), &second);
        state.mark_adopted_up_to([2; 32]);
        state.apply_lez_adopted(&block(3, vec![])).unwrap();
        let third = state.next_batch(MAX).unwrap();
        state.record_publish(MsgId::from([3; 32]), MsgId::from([2; 32]), &third);
        app(state, "sequencer")
    }

    /// A LEZ reorg contradicts the in-flight heartbeat over block 3 (the canonical block 3
    /// registers a leaf); the correction, from block 3 on the tree before it, supersedes that
    /// heartbeat alone: the API drops its root from `/roots` and marks the entry.
    #[test]
    fn test_a_superseded_batch_leaves_the_roots() {
        let app = state();
        let mut state = app.state.write().unwrap();
        state.apply_lez_conflict();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        state.apply_lez_adopted(&block(2, vec![])).unwrap();
        state
            .apply_lez_adopted(&block(3, vec![registered(9)]))
            .unwrap();
        let contradicted = state.contradicted();
        assert_eq!(contradicted.len(), 1);
        assert_eq!(contradicted[0].msg, [3; 32]);
        let correction = state.correction_batch().unwrap();
        assert_eq!(
            (correction.from_lez_block_id, correction.to_lez_block_id),
            (3, 3)
        );
        assert_eq!(correction.changes().len(), 1);
        state.record_publish(MsgId::from([4; 32]), MsgId::from([3; 32]), &correction);
        // The batch the correction re-covers is superseded, the ones before it stand.
        let all = entries(&state, state.head().only());
        assert_eq!(all.len(), 4);
        assert_eq!(
            all.iter().map(|e| e.superseded).collect::<Vec<_>>(),
            vec![false, false, true, false]
        );
        assert!(all[0].applied());
        assert!(!all[2].applied());
        let roots = roots_of(&state, state.head().only(), 5);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].produced_by().msg_id, hex::encode([4; 32]));
        assert_eq!(
            roots[0].produced_by().root,
            Some(hex::encode(state.head().only().root()))
        );
        assert_eq!(
            newest(&state, state.head().only(), false).unwrap().msg_id,
            hex::encode([4; 32])
        );
        assert!(state.contradicted().is_empty());
    }

    /// The proof is at the newest valid root: a membership a batch carries has one (with that
    /// batch's root and block, at the program's depth), one the LEZ head knows but no batch
    /// carries yet has none until the next batch, and a slashed one has none but names what
    /// ended it.
    #[tokio::test]
    async fn test_the_proof_is_at_the_newest_valid_root() {
        let app = state();
        let Json(carried) = merkle_proof(State(app.clone()), Path("0".into()), any())
            .await
            .unwrap();
        let first_root = {
            let state = app.state.read().unwrap();
            hex::encode(state.head().only().root_at(1).unwrap())
        };
        assert_eq!(carried["proof"]["root"], json!(first_root));
        assert_eq!(carried["proof"]["to_lez_block_id"], 3);
        assert_eq!(carried["proof"]["depth"], MEMBERSHIP_TREE_DEPTH);
        assert_eq!(carried["rate_limit"], 100);
        assert_eq!(carried["status"], json!("active"));
        assert_eq!(carried["in_tree"], true);
        // Leaf 1 registered in block 4, adopted on Bedrock, no batch yet.
        let keys = keys();
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        app.state
            .write()
            .unwrap()
            .apply_lez_adopted(&block(4, vec![register(id_commitment)]))
            .unwrap();
        let Json(waiting) = merkle_proof(State(app.clone()), Path("1".into()), any())
            .await
            .unwrap();
        assert_eq!(waiting["in_tree"], true);
        assert!(waiting["proof"].is_null());
        assert_eq!(waiting["head"]["lez_block_id"], 4);
        {
            let mut state = app.state.write().unwrap();
            state.mark_adopted_up_to([3; 32]);
            let batch = state.next_batch(MAX).unwrap();
            state.record_publish(MsgId::from([4; 32]), MsgId::from([3; 32]), &batch);
        }
        let Json(batched) = merkle_proof(State(app.clone()), Path("1".into()), any())
            .await
            .unwrap();
        let head_root = {
            let state = app.state.read().unwrap();
            hex::encode(state.head().only().root())
        };
        assert_eq!(batched["proof"]["root"], json!(head_root));
        assert_eq!(batched["proof"]["to_lez_block_id"], 4);
        assert_eq!(
            batched["proof"]["path_elements"].as_array().unwrap().len(),
            MEMBERSHIP_TREE_DEPTH
        );
        // Slashed in block 5: out of the tree, no proof, the transaction named; /memberships
        // agrees.
        app.state
            .write()
            .unwrap()
            .apply_lez_adopted(&block(5, vec![slash(&keys, 7)]))
            .unwrap();
        let Json(ended) = merkle_proof(State(app.clone()), Path("1".into()), any())
            .await
            .unwrap();
        assert_eq!(ended["in_tree"], false);
        // Not `active`, whatever the clock says: the program holds it no more.
        assert_eq!(ended["status"], json!("ended"));
        assert_eq!(ended["ended"], json!("slash"));
        assert_eq!(ended["ended_at"]["lez_tx_hash"], json!("07".repeat(32)));
        assert_eq!(ended["ended_at"]["lez_block_id"], 5);
        assert!(ended["proof"].is_null());
        let Json(all) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap();
        assert_eq!(all["live"].as_array().unwrap().len(), 1);
        assert_eq!(all["expired"].as_array().unwrap().len(), 0);
        assert_eq!(
            all["ended"][0]["ended_at"]["lez_tx_hash"],
            json!("07".repeat(32))
        );
        assert!(all["live"][0]["ended_at"].is_null());
        assert_eq!(all["live"][0]["rate_limit"], 100);
    }

    /// The roots window: newest first, truncated, a root the tree comes back to is a new run
    /// (not merged with the run that first made it), and the producing batch's changes show
    /// the removal a validator reads its policy off.
    #[test]
    fn test_roots_window_truncates_and_a_returning_root_is_a_new_run() {
        let mut state = NodeState::open_temporary(false).unwrap();
        let publish = |state: &mut NodeState, n: u8| {
            let batch = state.next_batch(MAX).unwrap();
            let parent = if n == 1 {
                MsgId::root()
            } else {
                MsgId::from([n - 1; 32])
            };
            state.record_publish(MsgId::from([n; 32]), parent, &batch);
        };
        let keys = keys();
        state
            .apply_lez_adopted(&block(1, vec![registered(1)]))
            .unwrap();
        publish(&mut state, 1);
        let root_a = hex::encode(state.head().only().root());
        state
            .apply_lez_adopted(&block(
                2,
                vec![register(fr_to_bytes_le(&keys.id_commitment()))],
            ))
            .unwrap();
        publish(&mut state, 2);
        // Leaf 1 slashed: the tree is back at root A (leaf 0 alone), a new run.
        state
            .apply_lez_adopted(&block(3, vec![slash(&keys, 7)]))
            .unwrap();
        publish(&mut state, 3);
        assert_eq!(hex::encode(state.head().only().root()), root_a);
        let all = roots_of(&state, state.head().only(), 5);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].produced_by().msg_id, hex::encode([3; 32]));
        assert_eq!(all[0].entries.len(), 1);
        assert_eq!(all[0].produced_by().changes[0].kind, ChangeKind::Remove);
        // The removal names the slash, the inserts name their registrations.
        assert_eq!(
            all[0].produced_by().changes[0].lez_tx_hash,
            Some("07".repeat(32))
        );
        assert_eq!(all[1].produced_by().changes[0].kind, ChangeKind::Insert);
        assert_eq!(
            all[2].produced_by().changes[0].lez_tx_hash,
            Some("00".repeat(32))
        );
        assert_eq!(all[2].produced_by().msg_id, hex::encode([1; 32]));
        let two = roots_of(&state, state.head().only(), 2);
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].produced_by().root, Some(root_a));
    }

    /// `/` serves the indexer's stall with its cause and counts, the mirrored config and the
    /// batches a correction superseded.
    #[tokio::test]
    async fn test_summary_serves_the_stall_and_the_config() {
        let mut state = NodeState::open_temporary(true).unwrap();
        state
            .apply_lez_finalized(&block(1, vec![registered(1)]))
            .unwrap();
        let honest = state.next_batch(MAX).unwrap();
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([1; 32]),
                parent: MsgId::root(),
                batch: Some(honest.clone()),
            },
            10,
        );
        let mut wrong = honest.clone();
        wrong.from_lez_block_id = 2;
        wrong.to_lez_block_id = 2;
        let wrong_changes = vec![Change::insert(1, vec![9; 32])];
        let mut wrong_tree = crate::channel::ReplayTree::empty();
        wrong_tree.apply_changes(&honest.changes()).unwrap();
        wrong_tree.apply_changes(&wrong_changes).unwrap();
        wrong.set_entry(wrong_changes, wrong_tree.root().to_vec());
        state.apply_lez_finalized(&block(2, vec![])).unwrap();
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([2; 32]),
                parent: MsgId::from([1; 32]),
                batch: Some(wrong.clone()),
            },
            20,
        );
        let mut heartbeat = wrong.clone();
        heartbeat.from_lez_block_id = 3;
        heartbeat.to_lez_block_id = 3;
        heartbeat.entries = vec![];
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([3; 32]),
                parent: MsgId::from([2; 32]),
                batch: Some(heartbeat),
            },
            30,
        );
        let app = app(state, "indexer");
        let Json(overview) = summary(State(app.clone()), any()).await.unwrap();
        assert_eq!(overview["mode"], json!("indexer"));
        assert_eq!(
            overview["stall"]["error"]["kind"],
            json!("derivation_mismatch")
        );
        assert_eq!(overview["stall"]["parked_after_count"], 1);
        assert_eq!(overview["stall"]["l1_slot"], 20);
        assert_eq!(overview["batch_count"], 1);
        assert_eq!(overview["superseded_count"], 0);
        assert_eq!(
            overview["registries"][0]["config"]["tree_id"],
            json!(hex::encode(tree_id()))
        );
        assert_eq!(
            overview["registries"][0]["config"]["total_registrations"],
            1
        );
        assert_eq!(
            overview["registries"][0]["config"]["current_total_rate_limit"],
            100
        );
        assert_eq!(overview["registries"][0]["config"]["next_index"], 1);
        assert_eq!(
            overview["registries"][0]["config"]["price_per_unit"],
            json!("10000")
        );
        assert_eq!(
            overview["registries"][0]["tree"]["depth"],
            MEMBERSHIP_TREE_DEPTH
        );
        // Each fact once: the next index is the config's, the tree id too.
        assert!(
            overview["registries"][0]["tree"]
                .get("next_index")
                .is_none()
        );
        assert!(overview.get("tree_id").is_none());
        assert_eq!(overview["registries"][0]["messages"]["register_count"], 1);
        assert_eq!(overview["inconsistency_count"], 0);
        let Json(roots) = roots(State(app.clone()), Path(5), any()).await.unwrap();
        assert_eq!(roots["roots"].as_array().unwrap().len(), 1);
        assert_eq!(roots["depth"], MEMBERSHIP_TREE_DEPTH);
        let (code, _) = merkle_proof(State(app.clone()), Path(hex::encode([9; 32])), any())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
        // The correction ends the stall and supersedes the first batch.
        let correction = {
            let state = app.state.read().unwrap();
            Batch::of(
                1,
                2,
                state
                    .head()
                    .only()
                    .leaves()
                    .iter()
                    .map(|(index, leaf)| Change::insert(*index, leaf.to_vec()))
                    .collect(),
                state.head().only().root().to_vec(),
            )
        };
        app.state.write().unwrap().apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([4; 32]),
                parent: MsgId::from([3; 32]),
                batch: Some(correction),
            },
            40,
        );
        let Json(after) = summary(State(app.clone()), any()).await.unwrap();
        assert!(after["stall"].is_null());
        assert_eq!(after["superseded_count"], 1);
        assert_eq!(after["batch_count"], 1);
        assert_eq!(
            after["registries"][0]["newest_finalized"]["root"],
            json!(hex::encode(app.state.read().unwrap().head().only().root()))
        );
    }

    #[test]
    fn test_entries_roots_and_newest_follow_the_lineage() {
        let app = state();
        let state = app.state.read().unwrap();
        let all = entries(&state, state.head().only());
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().map(|e| e.channel_status).collect::<Vec<_>>(),
            vec![
                ChannelStatus::Finalized,
                ChannelStatus::Adopted,
                ChannelStatus::Pending
            ]
        );
        assert_eq!(all[0].l1_slot, Some(500));
        // The changes are read for the entries a request serves, not for every entry.
        assert!(all.iter().all(|e| e.changes.is_empty()));
        let first = all[0].clone().with_changes(&state, state.head().only());
        assert_eq!(first.changes.len(), 1);
        assert_eq!(first.changes[0].kind, ChangeKind::Insert);
        assert!(all.iter().all(EntryView::applied));
        // One root, carried by three batches to block 3.
        let roots = roots_of(&state, state.head().only(), 5);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].entries.len(), 3);
        assert_eq!(roots[0].produced_by().from_lez_block_id, Some(1));
        assert_eq!(roots[0].carried_to_lez_block_id(), 3);
        assert_eq!(
            newest(&state, state.head().only(), false).unwrap().msg_id,
            hex::encode([3; 32])
        );
        assert_eq!(
            newest(&state, state.head().only(), true).unwrap().msg_id,
            hex::encode([1; 32])
        );
    }

    /// The handlers answer from the head: the summary, the roots (with the status the bins
    /// read), a membership by index and by commitment (the expired one listed as such), the
    /// refusals.
    #[tokio::test]
    async fn test_the_handlers_answer_from_the_head() {
        let app = state();
        let Json(overview) = summary(State(app.clone()), any()).await.unwrap();
        assert_eq!(overview["batch_count"], 3);
        assert_eq!(overview["in_flight"], json!(hex::encode([3; 32])));
        // The adopted LEZ block is the head's.
        assert!(overview["lez"].get("adopted_block_id").is_none());
        assert_eq!(overview["lez"]["finalized_block_id"], 0);
        assert_eq!(overview["registries"][0]["tree"]["live_leaf_count"], 1);
        assert_eq!(overview["registries"][0]["tree"]["capacity"], LEAF_CAPACITY);
        assert!(overview["stall"].is_null());
        assert_eq!(overview["head"]["lez_block_id"], 3);
        assert_eq!(
            overview["registries"][0]["newest_finalized"]["to_lez_block_id"],
            1
        );
        assert_eq!(
            overview["registries"][0]["registry_id"],
            json!(registry_id().canonical())
        );

        let Json(roots) = roots(State(app.clone()), Path(5), any()).await.unwrap();
        assert_eq!(roots["roots"].as_array().unwrap().len(), 1);
        assert_eq!(roots["roots"][0]["from_lez_block_id"], 1);
        assert_eq!(roots["roots"][0]["to_lez_block_id"], 3);
        assert_eq!(
            roots["roots"][0]["root"],
            overview["registries"][0]["tree"]["root"]
        );
        assert_eq!(roots["slashed"], json!([]));
        assert_eq!(overview["reverted_count"], 0);
        assert_eq!(overview["clock_regression_count"], 0);
        assert_eq!(
            roots["roots"][0]["batches"][0]["channel_status"],
            "finalized"
        );
        assert!(roots["roots"][0]["batches"][0].get("error").is_none());

        let id = hex::encode(id(1));
        let Json(by_index) = merkle_proof(State(app.clone()), Path("0".into()), any())
            .await
            .unwrap();
        assert_eq!(by_index["id_commitment"], id);
        assert_eq!(by_index["in_tree"], true);
        assert_eq!(
            by_index["rate_commitment"],
            by_index["proof"]["rate_commitment"]
        );
        assert_eq!(
            by_index["proof"]["path_elements"].as_array().unwrap().len(),
            MEMBERSHIP_TREE_DEPTH
        );
        let Json(by_id) = merkle_proof(State(app.clone()), Path(id), any())
            .await
            .unwrap();
        assert_eq!(by_id["leaf_index"], 0);
        assert!(by_id["ended"].is_null());
        assert_eq!(by_id["registered"]["lez_tx_hash"], json!("00".repeat(32)));
        assert_eq!(by_id["registered"]["lez_block_id"], 1);
        // The holder is the payer of the `Register`, in hex; `/memberships` serves it too.
        assert_eq!(by_id["holder"], json!(hex::encode(PAYER)));
        assert!(by_id["registered"].get("payer").is_none());
        let (code, _) = merkle_proof(State(app.clone()), Path("7".into()), any())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _) = merkle_proof(State(app.clone()), Path("zz".into()), any())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);

        let Json(all) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap();
        assert_eq!(all["live"].as_array().unwrap().len(), 1);
        assert_eq!(all["live"][0]["holder"], json!(hex::encode(PAYER)));
        assert_eq!(all["expired"].as_array().unwrap().len(), 0);
        assert_eq!(all["ended"].as_array().unwrap().len(), 0);

        // A registration dated at the clock expires at block 4 (2 s active + 1 s grace after
        // 1_000 ms): expired, out of the tree, not over, no proof.
        let early: RegistryMessage = Message::Register {
            tree_id: tree_id(),
            id_commitment: fr_to_bytes_le(&Fr::from(5u64)),
            rate_limit: 100,
            payer: PAYER,
            now_ms: 1_000,
        }
        .into();
        app.state
            .write()
            .unwrap()
            .apply_lez_adopted(&block(4, vec![early]))
            .unwrap();
        let Json(expired) = merkle_proof(State(app.clone()), Path("1".into()), any())
            .await
            .unwrap();
        assert_eq!(expired["status"], json!("expired"));
        assert_eq!(expired["in_tree"], false);
        assert!(expired["ended"].is_null());
        assert!(expired["proof"].is_null());
        assert_eq!(expired["expires_at_ms"], 4_000);
        let Json(all) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap();
        assert_eq!(all["expired"].as_array().unwrap().len(), 1);
        let Json(overview) = summary(State(app), any()).await.unwrap();
        assert_eq!(overview["registries"][0]["tree"]["expired_leaf_count"], 1);
        assert_eq!(overview["registries"][0]["config"]["next_index"], 2);
    }
    /// A Zone of two registries: `/` lists both and takes no side; every other endpoint
    /// answers for the registry named, by its registry id, its config PDA or its tree id, and
    /// refuses a request that names none; each registry has its own roots, a root of one
    /// being carried by the batches that change the other alone; leaf 0 is another membership
    /// in each, proved against its own root.
    #[tokio::test]
    async fn test_a_zone_of_two_registries_answers_for_the_one_named() {
        use crate::lez::test_blocks::{
            mix_config_account, mix_initialize, mix_register, mix_tree_id, of_mix,
        };
        let mix_registry_id = RegistryId::parse(&format!(
            "logos:test:{}",
            hex::encode(mix_config_account().value())
        ))
        .unwrap();
        let mut state =
            NodeState::open_temporary_of(&[config_account(), mix_config_account()], false).unwrap();
        state
            .apply_lez_adopted(&block(
                1,
                vec![
                    of_mix(mix_initialize()),
                    register(id(1)),
                    of_mix(mix_register(7)),
                ],
            ))
            .unwrap();
        let first = state.next_batch(MAX).unwrap();
        state.record_publish(MsgId::from([1; 32]), MsgId::root(), &first);
        // Block 2 changes the mix registry alone.
        state
            .apply_lez_adopted(&block(2, vec![of_mix(mix_register(8))]))
            .unwrap();
        let second = state.next_batch(MAX).unwrap();
        assert_eq!(second.entries.len(), 1);
        state.record_publish(MsgId::from([2; 32]), MsgId::from([1; 32]), &second);
        let relay_root = hex::encode(state.head().mirror(&config_account()).unwrap().root());
        let mix_mirror = state.head().mirror(&mix_config_account()).unwrap();
        let mix_root = hex::encode(mix_mirror.root());
        let mix_root_at_1 = hex::encode(mix_mirror.root_at(1).unwrap());
        let mut app = app(state, "sequencer");
        app.registries = vec![registry_id(), mix_registry_id.clone()];
        let relay_tree = hex::encode(tree_id());
        let mix_tree = hex::encode(mix_tree_id());

        let Json(overview) = summary(State(app.clone()), any()).await.unwrap();
        let registries = overview["registries"].as_array().unwrap();
        assert_eq!(registries.len(), 2);
        assert_eq!(
            registries[0]["registry_id"],
            json!(registry_id().canonical())
        );
        assert_eq!(registries[0]["config"]["tree_id"], json!(relay_tree));
        assert_eq!(registries[0]["config"]["next_index"], json!(1));
        assert_eq!(registries[0]["tree"]["root"], json!(relay_root));
        assert_eq!(
            registries[1]["registry_id"],
            json!(mix_registry_id.canonical())
        );
        assert_eq!(registries[1]["config"]["next_index"], json!(2));
        assert_eq!(registries[1]["config"]["max_rate_limit"], json!(100));
        assert_eq!(registries[1]["messages"]["register_count"], json!(2));
        assert_eq!(registries[1]["newest_published"]["root"], json!(mix_root));
        assert_eq!(
            registries[0]["newest_published"]["to_lez_block_id"],
            json!(2)
        );
        assert!(overview.get("config").is_none());
        assert!(overview.get("tree_id").is_none());
        assert!(overview["head"].get("root").is_none());
        assert_eq!(overview["head"]["lez_block_id"], json!(2));
        assert_eq!(overview["batch_count"], json!(2));
        assert_eq!(overview["inconsistency_count"], json!(0));

        // Named three ways, the same registry answers, alone in `registries`: one shape, its
        // keys in its object and never at the top level.
        for name in [
            mix_registry_id.canonical(),
            hex::encode(mix_config_account().value()),
            format!("0x{}", mix_tree.to_uppercase()),
        ] {
            let Json(one) = summary(State(app.clone()), of(&name)).await.unwrap();
            assert_eq!(one["registries"][0]["config"]["tree_id"], json!(mix_tree));
            assert_eq!(
                one["registries"][0]["registry_id"],
                json!(mix_registry_id.canonical())
            );
            assert_eq!(one["registries"][0]["tree"]["root"], json!(mix_root));
            assert!(one["head"].get("root").is_none());
            assert_eq!(one["registries"][0]["tree"]["live_leaf_count"], json!(2));
            assert_eq!(one["registries"].as_array().unwrap().len(), 1);
            assert!(one.get("config").is_none() && one.get("tree").is_none());
            assert_eq!(one["batch_count"], overview["batch_count"]);
        }

        // The other endpoints need the name, and know the registries of the Zone alone.
        let (code, _) = roots(State(app.clone()), Path(5), any()).await.unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, _) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, _) = merkle_proof(State(app.clone()), Path("0".into()), any())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let unknown = "ab".repeat(32);
        let (code, _) = roots(State(app.clone()), Path(5), of(&unknown))
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _) = summary(State(app.clone()), of(&unknown)).await.unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);

        // The relay registry made one root; the batch that changed the mix registry alone
        // carries it further with no change.
        let Json(relay) = roots(State(app.clone()), Path(5), of(&relay_tree))
            .await
            .unwrap();
        assert_eq!(relay["tree_id"], json!(relay_tree));
        let relay_roots = relay["roots"].as_array().unwrap();
        assert_eq!(relay_roots.len(), 1);
        assert_eq!(relay_roots[0]["root"], json!(relay_root));
        assert_eq!(
            (
                &relay_roots[0]["from_lez_block_id"],
                &relay_roots[0]["to_lez_block_id"]
            ),
            (&json!(1), &json!(2))
        );
        let carriers = relay_roots[0]["batches"].as_array().unwrap();
        assert_eq!(carriers.len(), 2);
        assert_eq!(carriers[0]["changes"].as_array().unwrap().len(), 1);
        assert_eq!(carriers[1]["changes"], json!([]));
        // A batch of the run carries the run's root: said once, on the run.
        assert!(carriers[1].get("root").is_none());
        assert!(carriers[1].get("superseded").is_none());
        assert_eq!(relay["head"]["root"], json!(relay_root));
        // The mix registry made two, newest first.
        let Json(mix) = roots(State(app.clone()), Path(5), of(&mix_tree))
            .await
            .unwrap();
        let mix_roots = mix["roots"].as_array().unwrap();
        assert_eq!(mix_roots.len(), 2);
        assert_eq!(mix_roots[0]["root"], json!(mix_root));
        assert_eq!(mix_roots[1]["root"], json!(mix_root_at_1));
        assert_eq!(
            mix_roots[0]["batches"][0]["changes"][0]["leaf_index"],
            json!(1)
        );
        let Json(newest) = roots(State(app.clone()), Path(1), of(&mix_tree))
            .await
            .unwrap();
        assert_eq!(newest["roots"].as_array().unwrap().len(), 1);

        // Leaf 0 of each registry.
        let Json(relay_leaf) = merkle_proof(State(app.clone()), Path("0".into()), of(&relay_tree))
            .await
            .unwrap();
        let Json(mix_leaf) = merkle_proof(State(app.clone()), Path("0".into()), of(&mix_tree))
            .await
            .unwrap();
        assert_eq!(relay_leaf["id_commitment"], json!(hex::encode(id(1))));
        assert_eq!(mix_leaf["id_commitment"], json!(hex::encode(id(7))));
        assert_eq!(
            (&relay_leaf["rate_limit"], &mix_leaf["rate_limit"]),
            (&json!(100), &json!(50))
        );
        assert_eq!(relay_leaf["proof"]["root"], json!(relay_root));
        assert_eq!(mix_leaf["proof"]["root"], json!(mix_root));
        assert_eq!(mix_leaf["tree_id"], json!(mix_tree));
        assert_eq!(mix_leaf["proof"]["to_lez_block_id"], json!(2));
        // A commitment of one registry is no membership of the other.
        let (code, _) = merkle_proof(
            State(app.clone()),
            Path(hex::encode(id(7))),
            of(&relay_tree),
        )
        .await
        .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _) = merkle_proof(State(app.clone()), Path("1".into()), of(&relay_tree))
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);

        let Json(of_mix_registry) = memberships(State(app.clone()), of(&mix_tree), whole())
            .await
            .unwrap();
        assert_eq!(of_mix_registry["live"].as_array().unwrap().len(), 2);
        assert_eq!(of_mix_registry["tree_id"], json!(mix_tree));
        let Json(of_relay) = memberships(State(app), of(&relay_tree), whole())
            .await
            .unwrap();
        assert_eq!(of_relay["live"].as_array().unwrap().len(), 1);
    }

    /// A Zone of one registry needs no name, and takes the registry's own.
    #[tokio::test]
    async fn test_a_zone_of_one_registry_needs_no_name() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![register(id(1))]))
            .unwrap();
        let batch = state.next_batch(MAX).unwrap();
        state.record_publish(MsgId::from([1; 32]), MsgId::root(), &batch);
        let app = app(state, "sequencer");
        let Json(unnamed) = roots(State(app.clone()), Path(5), any()).await.unwrap();
        let Json(named) = roots(State(app.clone()), Path(5), of(&registry_id().canonical()))
            .await
            .unwrap();
        assert_eq!(unnamed, named);
        assert_eq!(unnamed["roots"].as_array().unwrap().len(), 1);
        let Json(overview) = summary(State(app.clone()), any()).await.unwrap();
        assert_eq!(overview["registries"].as_array().unwrap().len(), 1);
        assert_eq!(
            overview["registries"][0]["config"]["tree_id"],
            json!(hex::encode(tree_id()))
        );
        let (code, _) = roots(State(app), Path(5), of(&"ab".repeat(32)))
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    /// The answers are bounded whatever the history holds: a root lists the batch that made
    /// it and the newest that carry it (`MAX_ROOT_BATCHES`, with `batch_count` for the rest),
    /// and a window is `MAX_ROOTS_WINDOW` roots at most, whatever the request asks.
    #[test]
    fn test_a_root_lists_its_newest_batches_and_the_window_is_bounded() {
        let mut state = NodeState::open_temporary(false).unwrap();
        // Twelve batches carry the first root: the one that made it, then a heartbeat per block.
        for n in 1..=12u8 {
            let messages = if n == 1 { vec![registered(1)] } else { vec![] };
            state
                .apply_lez_adopted(&block(u64::from(n), messages))
                .unwrap();
            let batch = state.next_batch(MAX).unwrap();
            let parent = if n == 1 {
                MsgId::root()
            } else {
                MsgId::from([n - 1; 32])
            };
            state.record_publish(MsgId::from([n; 32]), parent, &batch);
        }
        let roots = roots_of(&state, state.head().only(), usize::MAX);
        assert_eq!(roots.len(), 1);
        let root = &roots[0];
        assert_eq!(root.batch_count, 12);
        assert_eq!(root.entries.len(), MAX_ROOT_BATCHES);
        assert_eq!(root.produced_by().msg_id, hex::encode([1; 32]));
        assert_eq!(root.produced_by().changes.len(), 1);
        assert_eq!(root.entries[1].msg_id, hex::encode([4; 32]));
        assert_eq!(root.entries.last().unwrap().msg_id, hex::encode([12; 32]));
        assert_eq!(root.carried_to_lez_block_id(), 12);
    }

    /// `/memberships` serves one page per kind (`limit`, `offset`; a bounded default) with the
    /// size of every list, so a reader counts without reading them all.
    #[tokio::test]
    async fn test_memberships_are_served_by_page_with_their_counts() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block(1, vec![registered(1), registered(2), registered(3)]))
            .unwrap();
        let app = app(state, "sequencer");
        let Json(all) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap();
        assert_eq!(all["limit"], MAX_MEMBERSHIPS_PAGE);
        assert_eq!(all["offset"], 0);
        assert_eq!(all["live_count"], 3);
        assert_eq!(all["expired_count"], 0);
        assert_eq!(all["ended_count"], 0);
        assert_eq!(all["live"].as_array().unwrap().len(), 3);
        let page = Query(PageQuery {
            limit: Some(2),
            offset: Some(1),
        });
        let Json(part) = memberships(State(app.clone()), any(), page).await.unwrap();
        assert_eq!(part["live_count"], 3);
        let live = part["live"].as_array().unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(
            (&live[0]["leaf_index"], &live[1]["leaf_index"]),
            (&json!(1), &json!(2))
        );
        // A limit above the bound is the bound; an offset past the end is an empty page.
        let page = Query(PageQuery {
            limit: Some(usize::MAX),
            offset: Some(7),
        });
        let Json(past) = memberships(State(app), any(), page).await.unwrap();
        assert_eq!(past["limit"], MAX_MEMBERSHIPS_PAGE);
        assert!(past["live"].as_array().unwrap().is_empty());
    }

    /// `/` serves what an operator watches after the audit: the finalized LEZ blocks that did
    /// not extend the final tier (how many, how many since the tier last moved, the newest
    /// with its reason) and the key the Zone channel is held by.
    #[tokio::test]
    async fn test_summary_serves_the_skipped_lez_blocks_and_the_channel_key() {
        let mut state = NodeState::open_temporary(true).unwrap();
        state
            .apply_lez_finalized(&block(1, vec![registered(1)]))
            .unwrap();
        let app_before = app(NodeState::open_temporary(true).unwrap(), "indexer");
        let Json(quiet) = summary(State(app_before), any()).await.unwrap();
        assert_eq!(quiet["lez"]["skipped_count"], 0);
        assert!(quiet["lez"]["last_skipped"].is_null());
        // Block 3 before block 2: skipped, the tier stays at block 1.
        state.apply_lez_finalized(&block(3, vec![])).unwrap();
        let app = app(state, "indexer");
        let Json(overview) = summary(State(app), any()).await.unwrap();
        assert_eq!(overview["sequencer_key"], json!("0c".repeat(32)));
        assert_eq!(overview["lez"]["finalized_block_id"], 1);
        assert_eq!(overview["lez"]["skipped_count"], 1);
        assert_eq!(overview["lez"]["skipped_since_final_count"], 1);
        assert_eq!(overview["lez"]["last_skipped"]["lez_block_id"], 3);
        let reason = overview["lez"]["last_skipped"]["reason"].as_str().unwrap();
        assert!(reason.contains("skips LEZ blocks 2..2"), "{reason}");
        // The mirror is where it was: one membership, no inconsistency.
        assert_eq!(overview["registries"][0]["tree"]["live_leaf_count"], 1);
        assert_eq!(overview["inconsistency_count"], 0);
    }

    /// The keys of an object of `value`, sorted.
    fn keys_of(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    /// Every answer states a fact once and names it by the conventions: these are the keys
    /// each answer has, no more. A count ends in `_count`; a registry's `tree_id` and
    /// `next_index` are its config's; the adopted LEZ block is the head's; a registry's root at
    /// the head is its `tree.root` at `/` and `head.root` on the endpoints about one registry;
    /// a batch states neither its run's root nor `superseded`; a proof's root is not repeated
    /// as the newest published one; `/` has one shape, a registry's keys in its object.
    #[tokio::test]
    async fn test_every_answer_states_a_fact_once() {
        let app = state();
        let Json(zone) = summary(State(app.clone()), any()).await.unwrap();
        assert_eq!(
            keys_of(&zone),
            [
                "api_version",
                "batch_count",
                "clock_regression_count",
                "endpoints",
                "head",
                "in_flight",
                "inconsistency_count",
                "lez",
                "lez_channel_id",
                "mode",
                "orphaned_count",
                "parked_count",
                "pending_change_count",
                "registration_program",
                "registries",
                "reverted_count",
                "sequencer_key",
                "stall",
                "superseded_count",
                "zone_channel_id",
            ]
        );
        assert_eq!(zone["api_version"], json!(API_VERSION));
        assert_eq!(keys_of(&zone["head"]), ["lez_block_id", "lez_timestamp_ms"]);
        assert_eq!(
            keys_of(&zone["lez"]),
            [
                "finalized_block_id",
                "last_skipped",
                "skipped_count",
                "skipped_since_final_count"
            ]
        );
        let registry = &zone["registries"][0];
        assert_eq!(
            keys_of(registry),
            [
                "config",
                "inconsistency_count",
                "messages",
                "newest_finalized",
                "newest_published",
                "registry_id",
                "tree",
            ]
        );
        assert_eq!(
            keys_of(&registry["tree"]),
            [
                "capacity",
                "depth",
                "expired_leaf_count",
                "live_leaf_count",
                "root"
            ]
        );
        assert_eq!(
            keys_of(&registry["messages"]),
            [
                "erase_count",
                "extend_count",
                "register_count",
                "slash_count"
            ]
        );
        assert_eq!(
            keys_of(&registry["newest_published"]),
            ["root", "to_lez_block_id"]
        );
        // The mirrored `ConfigState` keeps the program's own field names.
        assert!(registry["config"].get("tree_id").is_some());
        assert!(registry["config"].get("next_index").is_some());

        let Json(window) = roots(State(app.clone()), Path(5), any()).await.unwrap();
        assert_eq!(
            keys_of(&window),
            ["depth", "head", "roots", "slashed", "tree_id"]
        );
        assert_eq!(
            keys_of(&window["head"]),
            ["lez_block_id", "lez_timestamp_ms", "root"]
        );
        let root = &window["roots"][0];
        assert_eq!(
            keys_of(root),
            [
                "batch_count",
                "batches",
                "from_lez_block_id",
                "root",
                "to_lez_block_id"
            ]
        );
        assert_eq!(
            keys_of(&root["batches"][0]),
            [
                "changes",
                "channel_status",
                "from_lez_block_id",
                "l1_slot",
                "msg_id",
                "parent_msg",
                "to_lez_block_id",
            ]
        );
        assert_eq!(
            keys_of(&root["batches"][0]["changes"][0]),
            ["kind", "leaf_index", "lez_tx_hash", "rate_commitment"]
        );

        let Json(member) = merkle_proof(State(app.clone()), Path("0".into()), any())
            .await
            .unwrap();
        assert_eq!(
            keys_of(&member),
            [
                "active_duration_sec",
                "ended",
                "ended_at",
                "expires_at_ms",
                "grace_period_duration_sec",
                "grace_period_start_timestamp_ms",
                "head",
                "holder",
                "id_commitment",
                "in_tree",
                "leaf_index",
                "newest_finalized",
                "proof",
                "rate_commitment",
                "rate_limit",
                "registered",
                "status",
                "tree_id",
            ]
        );
        // The proof stands on its own: its leaf is the membership's, repeated on purpose.
        assert_eq!(
            keys_of(&member["proof"]),
            [
                "depth",
                "identity_path_index",
                "path_elements",
                "rate_commitment",
                "root",
                "to_lez_block_id",
            ]
        );
        assert_eq!(
            member["proof"]["rate_commitment"],
            member["rate_commitment"]
        );

        let Json(list) = memberships(State(app), any(), whole()).await.unwrap();
        assert_eq!(
            keys_of(&list),
            [
                "ended",
                "ended_count",
                "expired",
                "expired_count",
                "head",
                "limit",
                "live",
                "live_count",
                "offset",
                "tree_id",
            ]
        );
        // A listed membership has the keys `/merkle_proof` serves for it, less the answer's own.
        let mut listed = keys_of(&list["live"][0]);
        listed.extend(["head", "newest_finalized", "proof", "tree_id"]);
        listed.sort_unstable();
        assert_eq!(listed, keys_of(&member));
    }

    /// A commitment registered again after its slash is one membership, the new one, at its
    /// new leaf: by commitment the new leaf answers, the old leaf index names nobody, the
    /// lists hold it once, and the slash is no longer listed with its secret (the commitment
    /// is a paying member again; the roots that held the old leaf prove nothing the new
    /// membership does not).
    #[tokio::test]
    async fn test_a_commitment_registered_again_after_a_slash_is_served_at_its_new_leaf() {
        let mut state = NodeState::open_temporary(false).unwrap();
        let mut published = 0u8;
        let mut publish = |state: &mut NodeState| {
            published += 1;
            let batch = state.next_batch(MAX).unwrap();
            let parent = if published == 1 {
                MsgId::root()
            } else {
                MsgId::from([published - 1; 32])
            };
            state.record_publish(MsgId::from([published; 32]), parent, &batch);
        };
        let keys = keys();
        let commitment = fr_to_bytes_le(&keys.id_commitment());
        state
            .apply_lez_adopted(&block(1, vec![registered(1), register(commitment)]))
            .unwrap();
        publish(&mut state);
        state
            .apply_lez_adopted(&block(2, vec![slash(&keys, 7)]))
            .unwrap();
        publish(&mut state);
        let app_slashed = app(state, "sequencer");
        let Json(slashed) = roots(State(app_slashed.clone()), Path(5), any())
            .await
            .unwrap();
        assert_eq!(slashed["slashed"].as_array().unwrap().len(), 1);
        assert_eq!(slashed["slashed"][0]["leaf_index"], 1);

        // Registered again: leaf 2.
        {
            let mut state = app_slashed.state.write().unwrap();
            state
                .apply_lez_adopted(&block(3, vec![register(commitment)]))
                .unwrap();
            publish(&mut state);
        }
        let app = app_slashed;
        let by_commitment = hex::encode(commitment);
        let Json(member) = merkle_proof(State(app.clone()), Path(by_commitment), any())
            .await
            .unwrap();
        assert_eq!(member["leaf_index"], 2);
        assert_eq!(member["status"], json!("active"));
        assert!(member["ended"].is_null());
        assert_eq!(member["in_tree"], true);
        assert!(!member["proof"].is_null());
        let Json(at_new_leaf) = merkle_proof(State(app.clone()), Path("2".into()), any())
            .await
            .unwrap();
        assert_eq!(at_new_leaf["id_commitment"], member["id_commitment"]);
        let (code, _) = merkle_proof(State(app.clone()), Path("1".into()), any())
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
        let Json(list) = memberships(State(app.clone()), any(), whole())
            .await
            .unwrap();
        assert_eq!(
            (&list["live_count"], &list["ended_count"]),
            (&json!(2), &json!(0))
        );
        let Json(window) = roots(State(app), Path(5), any()).await.unwrap();
        assert!(window["slashed"].as_array().unwrap().is_empty());
        // Three roots: both leaves, leaf 0 alone after the slash, then leaf 0 and leaf 2.
        assert_eq!(window["roots"].as_array().unwrap().len(), 3);
        assert_eq!(
            window["roots"][0]["batches"][0]["changes"][0]["leaf_index"],
            2
        );
    }

    /// An indexer serves a batch that ends ahead of LEZ as its stall, with the cause under its
    /// own name and the Bedrock slot once (the stall's), counts it parked and leaves it out of
    /// the roots. Before, such a batch waited for good: no stall, nothing parked, a node that
    /// looked healthy.
    #[tokio::test]
    async fn test_an_indexer_serves_a_batch_ahead_of_lez_as_its_stall() {
        let mut state = NodeState::open_temporary(true).unwrap();
        state
            .apply_lez_finalized(&block(1, vec![registered(1)]))
            .unwrap();
        let honest = state.next_batch(MAX).unwrap();
        let mut far = honest.clone();
        far.from_lez_block_id = 2;
        far.to_lez_block_id = u64::MAX - 1;
        far.entries = vec![];
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([1; 32]),
                parent: MsgId::root(),
                batch: Some(honest),
            },
            10,
        );
        state.apply_zone_finalized(
            ChannelEntry {
                msg: MsgId::from([2; 32]),
                parent: MsgId::from([1; 32]),
                batch: Some(far),
            },
            20,
        );
        // Waiting: the LEZ channel is not read past the batch's slot and the margin yet.
        let app = app(state, "indexer");
        let Json(waiting) = summary(State(app.clone()), any()).await.unwrap();
        assert!(waiting["stall"].is_null());
        assert_eq!(waiting["parked_count"], 0);
        {
            let mut state = app.state.write().unwrap();
            let past = 20 + crate::channel::LEZ_AHEAD_MARGIN_SLOTS;
            state.set_lez_checkpoint(json!({"lib": 9, "lib_slot": past}));
            assert_eq!(state.retry_replays(), 1);
        }
        let Json(stalled) = summary(State(app.clone()), any()).await.unwrap();
        let stall = &stalled["stall"];
        assert_eq!(stall["msg"], json!(hex::encode([2; 32])));
        assert_eq!(stall["l1_slot"], 20);
        assert_eq!(stall["parked_after_count"], 0);
        assert_eq!(stall["error"]["kind"], json!("ahead_of_lez"));
        assert_eq!(stall["error"]["lez_block_id"], 1);
        assert!(stall["error"].get("l1_slot").is_none());
        assert_eq!(stalled["parked_count"], 1);
        assert_eq!(stalled["batch_count"], 1);
        // The roots are the honest batch's alone.
        let Json(window) = roots(State(app), Path(5), any()).await.unwrap();
        assert_eq!(window["roots"].as_array().unwrap().len(), 1);
        assert_eq!(window["roots"][0]["batch_count"], 1);
        assert_eq!(window["roots"][0]["to_lez_block_id"], 1);
    }

    fn history_query(
        registry: Option<&str>,
        from_ms: u64,
        to_ms: u64,
        window: Option<usize>,
        limit: Option<usize>,
    ) -> Query<HistoryQuery> {
        Query(HistoryQuery {
            registry: registry.map(str::to_owned),
            from_ms,
            to_ms,
            window,
            limit,
        })
    }

    fn block_at(block_id: u64, timestamp: u64, messages: Vec<RegistryMessage>) -> Block {
        let mut b = block(block_id, messages);
        b.header.timestamp = timestamp;
        b
    }

    fn adopt_batch(state: &mut NodeState, n: u8, finalized_slot: Option<u64>) {
        let batch = state.next_batch(MAX).unwrap();
        let parent = state.zone.parent();
        let msg = MsgId::from([n; 32]);
        state.record_publish(msg, parent, &batch);
        state.mark_adopted_up_to([n; 32]);
        if let Some(slot) = finalized_slot {
            state.apply_zone_finalized(
                ChannelEntry {
                    msg,
                    parent,
                    batch: Some(batch),
                },
                slot,
            );
        }
    }

    /// `/roots/history` returns canonical `adopted`/`finalized` roots overlapping `[from_ms, to_ms]`
    /// plus the leading `window` prior valid roots active at `from_ms`, newest first, with the
    /// exact response shape and key set; `pending`, superseded, and parked batches are excluded.
    #[tokio::test]
    async fn test_roots_history_range_leading_window_and_exclusions() {
        let mut state = NodeState::open_temporary(false).unwrap();
        // 7 inserts at blocks 1..=7 (timestamps 1000..=7000): 1..=4 finalized, 5..=6 adopted, 7 pending.
        for i in 1..=7u64 {
            state
                .apply_lez_adopted(&block(i, vec![registered(i as u8)]))
                .unwrap();
            if i <= 4 {
                adopt_batch(&mut state, i as u8, Some(100 + i));
            } else if i <= 6 {
                adopt_batch(&mut state, i as u8, None);
            } else {
                // Pending batch: published, never adopted.
                let batch = state.next_batch(MAX).unwrap();
                let parent = state.zone.parent();
                state.record_publish(MsgId::from([7; 32]), parent, &batch);
            }
        }
        let app = app(state, "sequencer");

        // Query [5500, 6500] with window=5:
        // In-range: block 5 ([5000, 6000]) and block 6 ([6000, 7000]). Block 7 is pending -> excluded.
        // Leading window before 5500: block 5 is already active before 5500 -> adds 4 prior (4, 3, 2, 1).
        let Json(resp) = roots_history(
            State(app.clone()),
            history_query(None, 5_500, 6_500, Some(5), None),
        )
        .await
        .unwrap();
        assert_eq!(
            keys_of(&resp),
            [
                "depth",
                "from_ms",
                "head",
                "roots",
                "slashed",
                "to_ms",
                "tree_id",
                "truncated",
                "window",
            ]
        );
        assert_eq!(resp["truncated"], false);
        assert_eq!(resp["window"], 5);
        let list = resp["roots"].as_array().unwrap();
        let blocks: Vec<u64> = list
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![6, 5, 4, 3, 2, 1]);
        assert_eq!(
            keys_of(&list[0]),
            [
                "channel_status",
                "from_lez_block_id",
                "from_timestamp_ms",
                "has_removal",
                "l1_slot",
                "root",
                "to_lez_block_id",
                "to_timestamp_ms",
            ]
        );
        assert_eq!(list[0]["channel_status"], json!("adopted"));
        assert!(list[0]["l1_slot"].is_null());
        assert_eq!(list[0]["from_timestamp_ms"], 6_000);
        assert_eq!(list[0]["to_timestamp_ms"], 7_000);
        assert_eq!(list[2]["channel_status"], json!("finalized"));
        assert_eq!(list[2]["l1_slot"], 104);

        // `limit` caps the response and sets `truncated: true`.
        let Json(capped) = roots_history(
            State(app.clone()),
            history_query(None, 5_500, 6_500, Some(5), Some(3)),
        )
        .await
        .unwrap();
        assert_eq!(capped["truncated"], true);
        let capped_blocks: Vec<u64> = capped["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(capped_blocks, vec![6, 5, 4]);

        // `from_ms > to_ms` is rejected with 400 Bad Request.
        let (code, _) = roots_history(
            State(app.clone()),
            history_query(None, 6_000, 5_000, None, None),
        )
        .await
        .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);

        // Range strictly before the first root returns empty.
        let Json(before) = roots_history(State(app), history_query(None, 0, 500, Some(5), None))
            .await
            .unwrap();
        assert!(before["roots"].as_array().unwrap().is_empty());
        assert_eq!(before["truncated"], false);
    }

    /// Removals before `from_ms` truncate earlier roots; removals inside `[from_ms, to_ms]`
    /// preserve earlier roots in the range and leading window; removals after `to_ms` are
    /// ignored.
    #[tokio::test]
    async fn test_roots_history_removal_cutoff_semantics() {
        let k1 = keys();
        let k2 = keys();
        let k3 = keys();
        let mut state = NodeState::open_temporary(false).unwrap();
        // Block 1 (t=1000): register k1, k2, k3
        state
            .apply_lez_adopted(&block(
                1,
                vec![
                    register(fr_to_bytes_le(&k1.id_commitment())),
                    register(fr_to_bytes_le(&k2.id_commitment())),
                    register(fr_to_bytes_le(&k3.id_commitment())),
                ],
            ))
            .unwrap();
        adopt_batch(&mut state, 1, Some(10));
        // Block 2 (t=2000): insert id(10)
        state
            .apply_lez_adopted(&block(2, vec![registered(10)]))
            .unwrap();
        adopt_batch(&mut state, 2, Some(20));
        // Block 3 (t=3000): REMOVE k1 (slash)
        state
            .apply_lez_adopted(&block(3, vec![slash(&k1, 3)]))
            .unwrap();
        adopt_batch(&mut state, 3, Some(30));
        // Block 4 (t=4000): insert id(11)
        state
            .apply_lez_adopted(&block(4, vec![registered(11)]))
            .unwrap();
        adopt_batch(&mut state, 4, Some(40));
        // Block 5 (t=5000): REMOVE k2 (slash)
        state
            .apply_lez_adopted(&block(5, vec![slash(&k2, 5)]))
            .unwrap();
        adopt_batch(&mut state, 5, Some(50));
        // Block 6 (t=6000): insert id(12)
        state
            .apply_lez_adopted(&block(6, vec![registered(12)]))
            .unwrap();
        adopt_batch(&mut state, 6, Some(60));
        // Block 7 (t=7000): REMOVE k3 (slash)
        state
            .apply_lez_adopted(&block(7, vec![slash(&k3, 7)]))
            .unwrap();
        adopt_batch(&mut state, 7, Some(70));
        let app = app(state, "sequencer");

        // 1. Query [4200, 4800] (between removal at 3000 and removal at 5000):
        //    In-range: block 4 ([4000, 5000]).
        //    Leading: block 3 (removal at 3000) included, stops there -> blocks 1, 2 excluded.
        //    Removal at 5000 and 7000 (after to_ms) ignored.
        let Json(r1) = roots_history(
            State(app.clone()),
            history_query(None, 4_200, 4_800, Some(5), None),
        )
        .await
        .unwrap();
        let b1: Vec<u64> = r1["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(b1, vec![4, 3]);
        assert_eq!(r1["roots"][0]["has_removal"], false);
        assert_eq!(r1["roots"][1]["has_removal"], true);
        // `slashed` includes members slashed strictly after the oldest returned root block (3)
        // with their hex identity_secrets (k2 at block 5, k3 at block 7), and excludes k1 (block 3).
        let slashed1 = r1["slashed"].as_array().unwrap();
        assert_eq!(slashed1.len(), 2);
        assert_eq!(
            slashed1[0]["id_commitment"],
            hex::encode(fr_to_bytes_le(&k2.id_commitment()))
        );
        assert_eq!(
            slashed1[0]["identity_secret"],
            hex::encode(fr_to_bytes_le(&k2.identity_secret()))
        );
        assert_eq!(slashed1[0]["lez_block_id"], 5);
        assert_eq!(
            slashed1[1]["id_commitment"],
            hex::encode(fr_to_bytes_le(&k3.id_commitment()))
        );
        assert_eq!(
            slashed1[1]["identity_secret"],
            hex::encode(fr_to_bytes_le(&k3.identity_secret()))
        );
        assert_eq!(slashed1[1]["lez_block_id"], 7);
        let k1_hex = hex::encode(fr_to_bytes_le(&k1.id_commitment()));
        assert!(
            slashed1
                .iter()
                .all(|s| s["id_commitment"].as_str() != Some(k1_hex.as_str()))
        );

        // 2. Query [3200, 3800] where the oldest in-range root (block 3, t=3000) itself has
        //    has_removal=true and was active BEFORE from_ms=3200 -> stops at block 3 alone.
        let Json(r2) = roots_history(
            State(app.clone()),
            history_query(None, 3_200, 3_800, Some(5), None),
        )
        .await
        .unwrap();
        let b2: Vec<u64> = r2["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(b2, vec![3]);

        // 3. Query [4500, 5500] where removal at 5000 is INSIDE [from_ms, to_ms]:
        //    In-range: blocks 4 and 5; leading: block 3 (stops at removal at 3000).
        //    Removal at 7000 (after to_ms) is ignored.
        let Json(r3) = roots_history(
            State(app.clone()),
            history_query(None, 4_500, 5_500, Some(5), None),
        )
        .await
        .unwrap();
        let b3: Vec<u64> = r3["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(b3, vec![5, 4, 3]);

        // 4. Query [5000, 5500] where removal at 5000 is at the boundary (from_timestamp_ms == from_ms):
        //    Block 4 ([4000, 5000]) also overlaps from_ms=5000, so blocks 5, 4, 3 are returned.
        let Json(r4) = roots_history(State(app), history_query(None, 5_000, 5_500, Some(5), None))
            .await
            .unwrap();
        let b4: Vec<u64> = r4["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(b4, vec![5, 4, 3]);
    }

    /// LEZ clock regressions never produce inverted `[from_timestamp_ms, to_timestamp_ms]`
    /// intervals or drop overlapping roots; pre-upgrade stores without indexed timestamps
    /// return `503 Service Unavailable`.
    #[tokio::test]
    async fn test_roots_history_clock_regression_and_missing_timestamps() {
        let mut state = NodeState::open_temporary(false).unwrap();
        state
            .apply_lez_adopted(&block_at(1, 5_000, vec![registered(1)]))
            .unwrap();
        adopt_batch(&mut state, 1, Some(10));
        // Clock regresses from 5000 to 4500 at block 2, then advances to 6000 at block 3.
        state
            .apply_lez_adopted(&block_at(2, 4_500, vec![registered(2)]))
            .unwrap();
        adopt_batch(&mut state, 2, Some(20));
        state
            .apply_lez_adopted(&block_at(3, 6_000, vec![registered(3)]))
            .unwrap();
        adopt_batch(&mut state, 3, Some(30));
        let app = app(state, "sequencer");

        let Json(resp) = roots_history(
            State(app.clone()),
            history_query(None, 4_600, 5_500, Some(5), None),
        )
        .await
        .unwrap();
        let list = resp["roots"].as_array().unwrap();
        for entry in list {
            assert!(
                entry["from_timestamp_ms"].as_u64().unwrap()
                    <= entry["to_timestamp_ms"].as_u64().unwrap()
            );
        }
        let blocks: Vec<u64> = list
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![2, 1]);

        // Pre-upgrade store missing `root_timestamps_by_block` -> 503 Service Unavailable.
        {
            let mut st = app.state.write().unwrap();
            st.lez.head_mut().only_mut().clear_root_timestamps();
        }
        let (code, Json(err)) = roots_history(
            State(app.clone()),
            history_query(None, 4_600, 5_500, Some(5), None),
        )
        .await
        .unwrap_err();
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert!(err["error"].as_str().unwrap().contains("REBUILD_TREE=true"));

        // Mirror head behind an adopted batch -> transient 503 catch-up message.
        {
            let mut st = app.state.write().unwrap();
            st.apply_lez_conflict();
        }
        let (code, Json(err)) =
            roots_history(State(app), history_query(None, 4_600, 5_500, Some(5), None))
                .await
                .unwrap_err();
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err["error"],
            "zone LEZ mirror is catching up; retry shortly"
        );
    }

    /// Assert the exact invariants enforced by `rln-zone-query`'s `check_roots_in_range`.
    fn assert_check_roots_in_range_invariants(roots: &[Value], from_ms: u64) {
        assert!(roots.len() <= MAX_HISTORY_ROOTS);
        let zero = hex::encode([0u8; 32]);
        for (i, r) in roots.iter().enumerate() {
            assert_ne!(r["root"].as_str().unwrap(), zero);
            let r_from = r["from_timestamp_ms"].as_u64().unwrap();
            let r_to = r["to_timestamp_ms"].as_u64().unwrap();
            assert!(
                r_from <= r_to,
                "inverted timestamps at {i}: {r_from} > {r_to}"
            );
            let r_root = r["root"].as_str().unwrap();
            let r_block = r["to_lez_block_id"].as_u64().unwrap();
            assert!(
                !roots[..i].iter().any(|o| {
                    o["root"].as_str().unwrap() == r_root
                        && o["to_lez_block_id"].as_u64().unwrap() == r_block
                }),
                "duplicate root at {i}"
            );
            let has_removal = r["has_removal"].as_bool().unwrap();
            assert!(
                !(has_removal && r_from < from_ms && i + 1 < roots.len()),
                "roots listed past index {i} which removes a leaf before from_ms={from_ms}"
            );
        }
    }

    /// Clock regression combined with a `slash` never emits entries after a removal whose
    /// `from_timestamp_ms < from_ms`, and never skips a removal inside a non-contiguous overlap.
    #[tokio::test]
    async fn test_roots_history_clock_regression_with_removal_cutoff() {
        let k1 = keys();
        let mut state = NodeState::open_temporary(false).unwrap();
        // Block 1 (t=5000): insert k1 -> [5000, 5000]
        state
            .apply_lez_adopted(&block_at(
                1,
                5_000,
                vec![register(fr_to_bytes_le(&k1.id_commitment()))],
            ))
            .unwrap();
        adopt_batch(&mut state, 1, Some(10));
        // Block 2 (t=4500, clock regression): slash k1 -> [4500, 6000], has_removal=true
        state
            .apply_lez_adopted(&block_at(2, 4_500, vec![slash(&k1, 2)]))
            .unwrap();
        adopt_batch(&mut state, 2, Some(20));
        // Block 3 (t=6000): insert id(3) -> [6000, 6000]
        state
            .apply_lez_adopted(&block_at(3, 6_000, vec![registered(3)]))
            .unwrap();
        adopt_batch(&mut state, 3, Some(30));
        let app1 = app(state, "sequencer");

        // Query [4900, 5500]: both block 1 and block 2 overlap, but block 2 removes a leaf with
        // from_timestamp_ms=4500 < 4900, so block 1 must be cut off.
        let Json(resp) = roots_history(
            State(app1),
            history_query(None, 4_900, 5_500, Some(5), None),
        )
        .await
        .unwrap();
        let list = resp["roots"].as_array().unwrap();
        assert_check_roots_in_range_invariants(list, 4_900);
        let blocks: Vec<u64> = list
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks, vec![2]);
        assert_eq!(list[0]["has_removal"], true);

        // Non-contiguous overlap case: block 1 (t=5000, insert), block 2 (t=4000, slash,
        // [4000, 4200]), block 3 (t=4200, insert, [4200, 5500]), block 4 (t=5500, insert).
        // Query [4900, 5200]: blocks 1 and 3 match pointwise while block 2 does not; contiguous
        // in_range includes block 2, and removal cutoff at block 2 drops block 1 -> [3, 2].
        let k2 = keys();
        let mut state2 = NodeState::open_temporary(false).unwrap();
        state2
            .apply_lez_adopted(&block_at(
                1,
                5_000,
                vec![register(fr_to_bytes_le(&k2.id_commitment()))],
            ))
            .unwrap();
        adopt_batch(&mut state2, 1, Some(10));
        state2
            .apply_lez_adopted(&block_at(2, 4_000, vec![slash(&k2, 2)]))
            .unwrap();
        adopt_batch(&mut state2, 2, Some(20));
        state2
            .apply_lez_adopted(&block_at(3, 4_200, vec![registered(3)]))
            .unwrap();
        adopt_batch(&mut state2, 3, Some(30));
        state2
            .apply_lez_adopted(&block_at(4, 5_500, vec![registered(4)]))
            .unwrap();
        adopt_batch(&mut state2, 4, Some(40));
        let app2 = app(state2, "sequencer");

        let Json(resp2) = roots_history(
            State(app2),
            history_query(None, 4_900, 5_200, Some(5), None),
        )
        .await
        .unwrap();
        let list2 = resp2["roots"].as_array().unwrap();
        assert_check_roots_in_range_invariants(list2, 4_900);
        let blocks2: Vec<u64> = list2
            .iter()
            .map(|r| r["to_lez_block_id"].as_u64().unwrap())
            .collect();
        assert_eq!(blocks2, vec![3, 2]);
    }

    /// Multi-registry `?registry=` selection works on `/roots/history`, and superseded batches
    /// are excluded.
    #[tokio::test]
    async fn test_roots_history_multi_registry_and_superseded() {
        use crate::lez::test_blocks::{mix_config_account, mix_initialize, mix_register, of_mix};
        let mut state =
            NodeState::open_temporary_of(&[config_account(), mix_config_account()], false).unwrap();
        state
            .apply_lez_adopted(&block(
                1,
                vec![
                    registered(1),
                    of_mix(mix_initialize()),
                    of_mix(mix_register(1)),
                ],
            ))
            .unwrap();
        adopt_batch(&mut state, 1, Some(10));
        // Block 2 changes only mix.
        state
            .apply_lez_adopted(&block(2, vec![of_mix(mix_register(2))]))
            .unwrap();
        adopt_batch(&mut state, 2, Some(20));

        let relay_id = registry_id();
        let mix_id = RegistryId::parse(&format!(
            "logos:test:{}",
            hex::encode(mix_config_account().value())
        ))
        .unwrap();
        let app = AppState {
            state: Arc::new(RwLock::new(state)),
            registries: vec![relay_id.clone(), mix_id.clone()],
            registration_program: "test".into(),
            zone_channel_id: "aa".repeat(32),
            lez_channel_id: "01".repeat(32),
            sequencer_key: Some("0c".repeat(32)),
            mode: "sequencer".into(),
        };

        // Missing `?registry=` on a multi-registry zone -> 400 Bad Request.
        let (code, _) = roots_history(
            State(app.clone()),
            history_query(None, 1_000, 2_000, None, None),
        )
        .await
        .unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);

        // Relay has 1 root (produced at block 1, carried to block 2).
        let Json(relay) = roots_history(
            State(app.clone()),
            history_query(Some(&relay_id.canonical()), 1_000, 2_000, Some(5), None),
        )
        .await
        .unwrap();
        assert_eq!(relay["roots"].as_array().unwrap().len(), 1);
        assert_eq!(relay["roots"][0]["from_lez_block_id"], 1);
        assert_eq!(relay["roots"][0]["to_lez_block_id"], 2);

        // Mix has 2 roots (block 2 and block 1).
        let Json(mix) = roots_history(
            State(app.clone()),
            history_query(Some(&mix_id.canonical()), 1_000, 2_000, Some(5), None),
        )
        .await
        .unwrap();
        assert_eq!(mix["roots"].as_array().unwrap().len(), 2);
        assert_eq!(mix["roots"][0]["to_lez_block_id"], 2);
        assert_eq!(mix["roots"][1]["to_lez_block_id"], 1);
        let superseded_mix_root = mix["roots"][0]["root"].as_str().unwrap().to_owned();

        // Simulate a LEZ reorg at block 2: a correction batch supersedes the old block 2 batch
        // and `/roots/history` excludes the superseded root.
        {
            let mut st = app.state.write().unwrap();
            st.apply_lez_conflict();
            st.apply_lez_adopted(&block(
                1,
                vec![
                    registered(1),
                    of_mix(mix_initialize()),
                    of_mix(mix_register(1)),
                ],
            ))
            .unwrap();
            st.apply_lez_adopted(&block(2, vec![of_mix(mix_register(9))]))
                .unwrap();
            let correction = st.correction_batch().unwrap();
            let parent = st.zone.parent();
            st.record_publish(MsgId::from([3; 32]), parent, &correction);
            st.mark_adopted_up_to([3; 32]);
        }
        let Json(mix_after) = roots_history(
            State(app),
            history_query(Some(&mix_id.canonical()), 1_000, 2_000, Some(5), None),
        )
        .await
        .unwrap();
        let after_roots = mix_after["roots"].as_array().unwrap();
        assert_eq!(after_roots.len(), 2);
        assert_eq!(after_roots[0]["to_lez_block_id"], 2);
        assert_ne!(
            after_roots[0]["root"].as_str().unwrap(),
            superseded_mix_root
        );
        assert_eq!(after_roots[1]["to_lez_block_id"], 1);
    }
}
