//! The HTTP API a Module's node reads (its registry access): the valid roots with the batches
//! that carry them, the Merkle proof of a leaf at the newest valid root (the tree of the newest
//! applied batch, so a validator holds the root the proof is made against), a membership's
//! state as the LEZ head knows it. A Zone carries one or more registries: `/` lists them, and
//! every other endpoint is about one, named by `?registry=` (its registry id, its config PDA in
//! hex or its `tree_id` in hex; optional while the Zone carries one registry). 32-byte field elements are hex, little-endian (RLN-API
//! Appendix B); LEZ hashes, channel ids and the 32-byte fields of the program's states (the
//! `tree_id`, the treasury, a membership's `holder`) are hex; the registration program's account
//! id is base58, as LEZ prints it. Every answer
//! carries `head`: `lez_block_id` and `lez_timestamp_ms`, the LEZ block the tree is at, and the
//! tree's `root` there (ahead of the batches while changes wait). Where a batch stands on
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
    registry::{EMPTY_ROOT, Membership, Mirror, Registry, RegistryId},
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
    pub root: Option<String>,
    /// The changes the batch made to the registry's tree: none when it has no entry for it.
    pub changes: Vec<ChangeRecord>,
    pub channel_status: ChannelStatus,
    /// The L1 slot of the block that finalized it; `null` before.
    pub l1_slot: Option<u64>,
    /// A later correction re-covered its span: its root is not valid any more.
    pub superseded: bool,
    /// Why its batch did not apply, when it did not (retryable: not decided yet).
    #[serde(skip)]
    pub error: Option<BatchIngestError>,
}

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
            changes: entry.map_or_else(Vec::new, |entry| {
                entry
                    .changes
                    .iter()
                    .filter_map(|change| ChangeRecord::from_change(change, head))
                    .collect()
            }),
            channel_status,
            l1_slot,
            superseded,
            error,
        }
    }

    /// Whether the entry carries a batch the replay applied that no correction superseded: its
    /// root is valid.
    pub fn applied(&self) -> bool {
        self.root.is_some() && self.error.is_none() && !self.superseded
    }
}

/// Every entry of the channel, final tier first then the view, as the API shows them for the
/// registry `head` mirrors.
pub fn entries(state: &NodeState, head: &Mirror) -> Vec<EntryView> {
    let superseded = state.zone.superseded();
    // The root the channel stands by for this registry: the empty tree's until a batch names it.
    let mut carried = *EMPTY_ROOT;
    let mut out: Vec<EntryView> = state
        .zone
        .final_entries()
        .iter()
        .map(|f| {
            EntryView::new(
                f.msg,
                f.parent,
                f.batch().as_ref(),
                ChannelStatus::Finalized,
                Some(f.l1_slot),
                f.error.as_ref(),
                superseded.contains(&f.msg),
                head,
                &mut carried,
            )
        })
        .collect();
    for (entry, outcome) in state.zone.view_outcomes() {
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
        ));
    }
    out
}

/// The batches carrying one root, the one that produced it first (its changes made the root).
pub struct RootEntry {
    pub entries: Vec<EntryView>,
}

impl RootEntry {
    pub fn produced_by(&self) -> &EntryView {
        &self.entries[0]
    }

    pub fn carried_to_lez_block_id(&self) -> u64 {
        self.entries
            .iter()
            .filter_map(|e| e.to_lez_block_id)
            .max()
            .unwrap_or_default()
    }
}

/// The roots of one registry newest first, at most `window_size`: one entry per run of applied
/// batches carrying the same root, the batch that produced it first and every batch of the run
/// after it (heartbeats and the batches of the Zone's other registries, as a rule). A root the
/// tree comes back to later is a new run.
pub fn roots_of(state: &NodeState, head: &Mirror, window_size: usize) -> Vec<RootEntry> {
    let mut runs: Vec<RootEntry> = vec![];
    for entry in entries(state, head).into_iter().filter(EntryView::applied) {
        match runs.last_mut() {
            Some(run) if run.produced_by().root == entry.root => run.entries.push(entry),
            _ => runs.push(RootEntry {
                entries: vec![entry],
            }),
        }
    }
    runs.reverse();
    runs.truncate(window_size);
    runs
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

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(summary))
        .route("/health", get(|| async { "ok" }))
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
    batches: Vec<EntryView>,
}

impl RootWindowEntry {
    fn new(run: RootEntry) -> Self {
        let produced_by = run.produced_by();
        Self {
            root: produced_by.root.clone().unwrap_or_default(),
            from_lez_block_id: produced_by.from_lez_block_id.unwrap_or_default(),
            to_lez_block_id: run.carried_to_lez_block_id(),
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

/// One registry of the Zone as `/` shows it: its ids, its mirrored config, its tree's counters
/// and root at the LEZ head, the messages applied to it, the inconsistencies its rules met and
/// its newest roots on the channel.
fn registry_view(app: &AppState, state: &NodeState, mirror: &Mirror) -> Value {
    let registry_id = app
        .registries
        .iter()
        .find(|id| id.config() == mirror.config_account())
        .map(RegistryId::canonical);
    json!({
        "registry_id": registry_id,
        "tree_id": mirror.tree_id().map(hex::encode),
        "config": config_view(mirror),
        "tree": {
            "depth": MEMBERSHIP_TREE_DEPTH,
            "next_index": mirror.next_index(),
            "capacity": LEAF_CAPACITY,
            "live_leaf_count": mirror.live().len(),
            "expired_leaf_count": mirror.expired().len(),
            "root": hex::encode(mirror.root()),
        },
        "messages": {
            "register": mirror.counts.register,
            "extend": mirror.counts.extend,
            "slash": mirror.counts.slash,
            "erase": mirror.counts.erase,
        },
        "inconsistencies": mirror.counts.inconsistencies,
        "newest_published": root_ref(newest(state, mirror, false)),
        "newest_finalized": root_ref(newest(state, mirror, true)),
    })
}

/// The Zone: its channels, where the LEZ chain and the zone channel stand, and `registries`,
/// one object per registry it carries (`registry_view`). The keys of one registry are also at
/// the top level, with `head`, when the request names it (`?registry=`) or the Zone carries
/// that one alone. `inconsistencies` counts the decoder's and every registry's.
async fn summary(
    State(app): State<AppState>,
    Query(query): Query<RegistryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let head = state.head();
    let one = named(head, &query)?;
    let first = &head.mirrors()[0];
    let applied = entries(&state, first)
        .iter()
        .filter(|e| e.applied())
        .count();
    let registries: Vec<Value> = head
        .mirrors()
        .iter()
        .map(|mirror| registry_view(&app, &state, mirror))
        .collect();
    let inconsistencies = head.counts.inconsistencies
        + head
            .mirrors()
            .iter()
            .map(|mirror| mirror.counts.inconsistencies)
            .sum::<u64>();
    let mut body = json!({
        "registration_program": app.registration_program,
        "lez_channel_id": app.lez_channel_id,
        "zone_channel_id": app.zone_channel_id,
        "mode": app.mode,
        "registries": registries,
        "inconsistencies": inconsistencies,
        "reverted": head.counts.reverted,
        "clock_regressions": head.counts.clock_regressions,
        "pending_change_count": state.pending_changes.len(),
        "batch_count": applied,
        "stall": state.zone.stall(),
        "in_flight": state.in_flight().map(hex::encode),
        "lez": {
            "adopted_block_id": head.lez_block_id,
            "finalized_block_id": state.lez.final_registry().lez_block_id,
        },
        "orphaned_count": state.orphaned_count(),
        "superseded_count": state.zone.superseded().len(),
        "parked_count": state.zone.parked(),
        "endpoints": [
            "/?registry={registry}",
            "/roots/{window_size}?registry={registry}",
            "/merkle_proof/{leaf_index or id_commitment}?registry={registry}",
            "/memberships?registry={registry}",
            "/health"
        ],
    });
    let Some(mirror) = one else {
        body["head"] = json!({
            "lez_block_id": head.lez_block_id,
            "lez_timestamp_ms": head.lez_timestamp_ms,
        });
        return Ok(Json(body));
    };
    if let (Some(flat), Value::Object(of_one)) =
        (body.as_object_mut(), registry_view(&app, &state, mirror))
    {
        for (key, value) in of_one {
            // `inconsistencies` stays the Zone's total at the top level.
            if key != "inconsistencies" {
                flat.insert(key, value);
            }
        }
    }
    Ok(with_head(&state, mirror, body))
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
    body["newest_published"] = root_ref(newest(&state, mirror, false));
    body["newest_finalized"] = root_ref(newest(&state, mirror, true));
    body["proof"] = proof.unwrap_or(Value::Null);
    Ok(with_head(&state, mirror, body))
}

/// Every membership of one registry at the LEZ head: `live` (the leaf is in the tree),
/// `expired` (the expiry step removed the leaf, no `Erase` yet: with `live`, the memberships the
/// program still holds) and `ended` (a `Slash` or an `Erase`), the same keys per membership, by
/// leaf index.
async fn memberships(
    State(app): State<AppState>,
    Query(query): Query<RegistryQuery>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let state = app.state.read().expect("state lock");
    let mirror = selected(state.head(), &query)?;
    let now_ms = state.head().lez_timestamp_ms;
    let views = |selected: Vec<([u8; 32], &Membership)>| -> Vec<Value> {
        selected
            .into_iter()
            .map(|(id, m)| membership_view(id, m, now_ms))
            .collect()
    };
    Ok(with_head(
        &state,
        mirror,
        json!({
            "tree_id": mirror.tree_id().map(hex::encode),
            "live": views(mirror.live()),
            "expired": views(mirror.expired()),
            "ended": views(mirror.ended()),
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
        let Json(all) = memberships(State(app.clone()), any()).await.unwrap();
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
        assert_eq!(overview["stall"]["orphans_since"], 1);
        assert_eq!(overview["stall"]["l1_slot"], 20);
        assert_eq!(overview["batch_count"], 1);
        assert_eq!(overview["superseded_count"], 0);
        assert_eq!(overview["tree_id"], json!(hex::encode(tree_id())));
        assert_eq!(overview["config"]["total_registrations"], 1);
        assert_eq!(overview["config"]["current_total_rate_limit"], 100);
        assert_eq!(overview["config"]["next_index"], 1);
        assert_eq!(overview["config"]["price_per_unit"], json!("10000"));
        assert_eq!(overview["tree"]["depth"], MEMBERSHIP_TREE_DEPTH);
        assert_eq!(overview["tree"]["next_index"], 1);
        assert_eq!(overview["messages"]["register"], 1);
        assert_eq!(overview["inconsistencies"], 0);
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
            after["newest_finalized"]["root"],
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
        assert_eq!(all[0].changes.len(), 1);
        assert_eq!(all[0].changes[0].kind, ChangeKind::Insert);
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
        assert_eq!(overview["lez"]["adopted_block_id"], 3);
        assert_eq!(overview["lez"]["finalized_block_id"], 0);
        assert_eq!(overview["tree"]["live_leaf_count"], 1);
        assert_eq!(overview["tree"]["capacity"], LEAF_CAPACITY);
        assert!(overview["stall"].is_null());
        assert_eq!(overview["head"]["lez_block_id"], 3);
        assert_eq!(overview["newest_finalized"]["to_lez_block_id"], 1);
        assert_eq!(overview["registry_id"], json!(registry_id().canonical()));

        let Json(roots) = roots(State(app.clone()), Path(5), any()).await.unwrap();
        assert_eq!(roots["roots"].as_array().unwrap().len(), 1);
        assert_eq!(roots["roots"][0]["from_lez_block_id"], 1);
        assert_eq!(roots["roots"][0]["to_lez_block_id"], 3);
        assert_eq!(roots["roots"][0]["root"], overview["head"]["root"]);
        assert_eq!(roots["slashed"], json!([]));
        assert_eq!(overview["reverted"], 0);
        assert_eq!(overview["clock_regressions"], 0);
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

        let Json(all) = memberships(State(app.clone()), any()).await.unwrap();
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
        let Json(all) = memberships(State(app.clone()), any()).await.unwrap();
        assert_eq!(all["expired"].as_array().unwrap().len(), 1);
        let Json(overview) = summary(State(app), any()).await.unwrap();
        assert_eq!(overview["tree"]["expired_leaf_count"], 1);
        assert_eq!(overview["tree"]["next_index"], 2);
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
        assert_eq!(registries[0]["tree_id"], json!(relay_tree));
        assert_eq!(registries[0]["tree"]["next_index"], json!(1));
        assert_eq!(registries[0]["tree"]["root"], json!(relay_root));
        assert_eq!(
            registries[1]["registry_id"],
            json!(mix_registry_id.canonical())
        );
        assert_eq!(registries[1]["tree"]["next_index"], json!(2));
        assert_eq!(registries[1]["config"]["max_rate_limit"], json!(100));
        assert_eq!(registries[1]["messages"]["register"], json!(2));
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
        assert_eq!(overview["inconsistencies"], json!(0));

        // Named three ways, the same registry answers, with its keys at the top level.
        for name in [
            mix_registry_id.canonical(),
            hex::encode(mix_config_account().value()),
            format!("0x{}", mix_tree.to_uppercase()),
        ] {
            let Json(one) = summary(State(app.clone()), of(&name)).await.unwrap();
            assert_eq!(one["tree_id"], json!(mix_tree));
            assert_eq!(one["registry_id"], json!(mix_registry_id.canonical()));
            assert_eq!(one["head"]["root"], json!(mix_root));
            assert_eq!(one["tree"]["live_leaf_count"], json!(2));
            assert_eq!(one["registries"].as_array().unwrap().len(), 2);
        }

        // The other endpoints need the name, and know the registries of the Zone alone.
        let (code, _) = roots(State(app.clone()), Path(5), any()).await.unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        let (code, _) = memberships(State(app.clone()), any()).await.unwrap_err();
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
        assert_eq!(carriers[1]["root"], json!(relay_root));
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

        let Json(of_mix_registry) = memberships(State(app.clone()), of(&mix_tree))
            .await
            .unwrap();
        assert_eq!(of_mix_registry["live"].as_array().unwrap().len(), 2);
        assert_eq!(of_mix_registry["tree_id"], json!(mix_tree));
        let Json(of_relay) = memberships(State(app), of(&relay_tree)).await.unwrap();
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
        assert_eq!(overview["tree_id"], json!(hex::encode(tree_id())));
        let (code, _) = roots(State(app), Path(5), of(&"ab".repeat(32)))
            .await
            .unwrap_err();
        assert_eq!(code, StatusCode::NOT_FOUND);
    }
}
