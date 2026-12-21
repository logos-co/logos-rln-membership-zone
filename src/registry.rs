//! The registries as the zone mirrors them (RFC "Derivation Rules"). A `Mirror` is one registry:
//! one `tree_id` of the registration program, its `ConfigState` as the program keeps it, its
//! memberships and the depth-20 membership tree (`rln_layouts::MEMBERSHIP_TREE_DEPTH`, the leaf
//! `poseidon(id_commitment, rate_limit)` at the index the program's `next_index` gave it). A
//! `Registry` is the set a Zone channel carries, one mirror each, all at the same LEZ block. The
//! Zone sequencer mirrors them; so does every Zone indexer, which is why they hold the same
//! roots. The trees are in memory and are persisted with the rest of the mirrors in one
//! `registry.json`, written when it changed, so a restart reads it back and continues.
//!
//! Rules, per LEZ block, over the registry's messages of its successful transactions:
//! - `Initialize` sets the `ConfigState` (counters and `next_index` at zero); a second one is an
//!   inconsistency.
//! - `Register` inserts `poseidon(id_commitment, rate_limit)` at `next_index` (the count of
//!   successful registrations so far, matching `ConfigState::next_index`) with the membership the
//!   program writes: the grace period starts `active_duration` after the submitter's `now_ms`,
//!   and the `payer` is its holder.
//! - `Extend` moves the grace period start by `grace + active`; the tree does not change, unless
//!   the zone had already expired the leaf (the program accepts a `now_ms` a little behind the
//!   block's clock), in which case the leaf goes back where it was. The program accepts an
//!   `Extend` from the holder alone, so one whose `payer` is not the holder is an inconsistency.
//! - `Slash` and `Erase` end the membership and remove its leaf if it is still in the tree.
//! - After a block's messages, every leaf whose grace period ended at the block's timestamp is
//!   removed, in leaf order; the membership stays `expired` until an `Erase` ends it.
//!
//! An inconsistency (a successful message the rules cannot apply) is never fatal: it is said
//! with the block and the transaction, counted, and skipped.
//!
//! The LEZ chain is kept as two tiers (`LezChain`): the final tier (the LEZ blocks whose
//! inscription Bedrock finalized, persisted) and the head (the final tier replayed over the
//! adopted blocks, the view), so the zone never commits on Bedrock to a LEZ block that is not
//! on Bedrock and the indexer decides on finalized LEZ only.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{Context as _, Result, anyhow, bail};
use common::HashType;
use lee::AccountId;
use rln::prelude::{
    CanonicalDeserialize, CanonicalSerialize, Fr, Hasher, PoseidonHash, RLNMerkleProof,
};
use rln_layouts::{
    ConfigState, MEMBERSHIP_TREE_DEPTH, MembershipState, Message, is_expired, owner_tree_id,
    secs_to_millis,
};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};
use zerokit_utils::merkle_tree::{OptimalMerkleConfig, OptimalMerkleTree, ZerokitMerkleTree};

use crate::{
    batch::{Change, TreeChange},
    lez::{Block, RegistryMessage},
};

/// Why a span of LEZ blocks does not continue the chain this mirror follows.
#[derive(Debug, thiserror::Error)]
pub enum BlockIngestError {
    /// A block id out of sequence: a gap, or a block out of order.
    #[error("Unexpected block id: expected {expected}, got {got}")]
    UnexpectedBlockId { expected: u64, got: u64 },
    /// The block does not chain on the block applied before it: another lineage.
    #[error(
        "Broken chain link at LEZ block {block_id}: expected prev {}, got prev {}",
        short(expected_prev),
        short(got_prev)
    )]
    BrokenChainLink {
        block_id: u64,
        expected_prev: [u8; 32],
        got_prev: [u8; 32],
    },
}

/// Why [`Mirror::root_timestamp_at`] could not resolve the LEZ timestamp for a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootTimestampError {
    /// `block_id` is ahead of the LEZ block this mirror has applied so far.
    HeadBehind,
    /// The mirror loaded a pre-upgrade `registry.json` lacking `root_timestamps_by_block`.
    TimestampsUnindexed,
}

/// The first four bytes of a hash in hex with `..`, for logs: `ab12cd34..`.
pub fn short(bytes: &[u8; 32]) -> String {
    format!("{}..", hex::encode(&bytes[..4]))
}

/// 32 bytes from hex (`0x` allowed); `what` names the value in the error.
pub fn parse_32(hex_str: &str, what: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(hex_str.trim().trim_start_matches("0x"))
        .with_context(|| format!("{what} is not hex"))?;
    <[u8; 32]>::try_from(bytes).map_err(|_| anyhow!("{what} must be 32 bytes"))
}

/// 32-byte little-endian representation of a field element (RLN-API Appendix B form).
pub fn fr_to_bytes_le(fr: &Fr) -> [u8; 32] {
    let mut out = [0u8; 32];
    fr.serialize_compressed(&mut out[..])
        .expect("an Fr is 32 bytes");
    out
}

/// The field element 32 little-endian bytes encode, if they are below the modulus.
pub fn fr_from_bytes_le(bytes: &[u8; 32]) -> Result<Fr> {
    Fr::deserialize_compressed(&bytes[..]).context("not a field element")
}

/// The membership tree, empty (depth `MEMBERSHIP_TREE_DEPTH`).
pub fn empty_tree() -> OptimalMerkleTree<PoseidonHash> {
    OptimalMerkleTree::<PoseidonHash>::new(
        MEMBERSHIP_TREE_DEPTH,
        Fr::default(),
        OptimalMerkleConfig::default(),
    )
    .expect("an in-memory tree of the program's depth")
}

/// The root of the empty tree, what every registry starts from.
pub static EMPTY_ROOT: LazyLock<[u8; 32]> = LazyLock::new(|| fr_to_bytes_le(&empty_tree().root()));

/// The Merkle proof of the leaf at `leaf_index` in `tree`, if the leaf is set: the leaf and
/// the path from it up.
pub fn proof_at(
    tree: &OptimalMerkleTree<PoseidonHash>,
    leaf_index: u64,
) -> Option<([u8; 32], RLNMerkleProof)> {
    let index = usize::try_from(leaf_index).ok()?;
    let leaf = tree.get(index).ok()?;
    if leaf == Fr::default() {
        return None;
    }
    let proof = tree.proof(index).ok()?;
    Some((fr_to_bytes_le(&leaf), RLNMerkleProof::from(&proof)))
}

/// `poseidon(id_commitment, rate_limit)`, the leaf of a membership (the RLN `rate_commitment`).
pub fn rate_commitment(id_commitment: &[u8; 32], rate_limit: u64) -> Result<Fr> {
    let id_commitment = fr_from_bytes_le(id_commitment).context("id_commitment")?;
    Ok(Hasher::<PoseidonHash>::hash_pair(
        id_commitment,
        Fr::from(rate_limit),
    ))
}

/// The registry named on the command line: `registry_id` (CAIP-10, `logos:<reference>:<64 hex
/// of the config PDA>`) and the registration program the config belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryId {
    reference: String,
    config: AccountId,
}

impl RegistryId {
    /// Parse `logos:<reference>:<64 hex>` (`0x` allowed, the reference lower-cased).
    pub fn parse(text: &str) -> Result<Self> {
        let mut parts = text.trim().splitn(3, ':');
        let (namespace, reference, account) = (parts.next(), parts.next(), parts.next());
        let (Some(namespace), Some(reference), Some(account)) = (namespace, reference, account)
        else {
            bail!("REGISTRY_ID must be logos:<reference>:<64 hex>");
        };
        if namespace != "logos" {
            bail!("REGISTRY_ID namespace must be logos, not {namespace}");
        }
        if reference.is_empty()
            || reference.len() > 32
            || !reference
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("REGISTRY_ID reference must be 1 to 32 of [-_a-zA-Z0-9]");
        }
        Ok(Self {
            reference: reference.to_ascii_lowercase(),
            config: AccountId::new(parse_32(account, "REGISTRY_ID account")?),
        })
    }

    /// The registries a Zone channel carries, as `REGISTRY_ID` names them: one or more ids
    /// (blank ones are skipped), no registry twice. The order given is kept; it changes
    /// nothing a node derives.
    pub fn parse_set<S: AsRef<str>>(texts: &[S]) -> Result<Vec<Self>> {
        let mut set: Vec<Self> = vec![];
        for text in texts
            .iter()
            .map(|t| t.as_ref().trim())
            .filter(|t| !t.is_empty())
        {
            let id = Self::parse(text)?;
            if set.iter().any(|held| held.config == id.config) {
                bail!("REGISTRY_ID names the registry {} twice", id.canonical());
            }
            set.push(id);
        }
        if set.is_empty() {
            bail!("REGISTRY_ID names no registry");
        }
        Ok(set)
    }

    /// The config PDA of the registry.
    pub fn config(&self) -> AccountId {
        self.config
    }

    /// The canonical `logos:<reference>:<hex>`.
    pub fn canonical(&self) -> String {
        format!(
            "logos:{}:{}",
            self.reference,
            hex::encode(self.config.value())
        )
    }
}

/// The LEZ block and transaction a membership's registration or end came from.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    pub lez_block_id: u64,
    pub lez_tx_hash: HashType,
}

/// What ended a membership for good: a later `Register` of the same commitment is a new one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Slash,
    Erase,
}

/// Where a membership stands: on the LEZ clock while the program holds it, `Ended` once a
/// `Slash` or an `Erase` cleared it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Before its grace period starts.
    Active,
    /// In its grace period: still in the tree, extendable.
    GracePeriod,
    /// Its grace period is over: out of the tree, erasable.
    Expired,
    /// Slashed or erased: the program holds it no more, whatever the clock says.
    Ended,
}

/// A membership as the zone tracks it: the program's own `MembershipState` (which carries its
/// `leaf_index` and its `holder`, the payer of its `Register`), its leaf value, whether the leaf
/// is in the tree, and where it came from and ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Membership {
    pub state: MembershipState,
    /// The leaf value, `poseidon(id_commitment, rate_limit)`.
    #[serde(with = "hex::serde")]
    pub rate_commitment: [u8; 32],
    /// Whether its leaf is in the tree (it proves while it is).
    pub in_tree: bool,
    /// The `Register` that made it.
    pub registered: Provenance,
    /// The `Slash` or `Erase` that ended it, once one did.
    pub ended: Option<(Ended, Provenance)>,
    /// The identity secret its `Slash` revealed, once one did: public from then on.
    #[serde(default)]
    pub identity_secret: Option<[u8; 32]>,
}

impl Membership {
    /// The membership's leaf index in the tree, as recorded in `MembershipState`.
    pub fn leaf_index(&self) -> u64 {
        self.state.leaf_index
    }

    /// When the grace period ends: the membership is expired from then on.
    pub fn expires_at_ms(&self) -> u64 {
        self.state.expiry_timestamp_ms()
    }

    /// Where the membership stands at `now_ms` (the LEZ clock the tree is at): `Ended` once a
    /// `Slash` or an `Erase` ended it, by the clock before that.
    pub fn status(&self, now_ms: u64) -> Status {
        if self.is_ended() {
            Status::Ended
        } else if is_expired(
            self.state.grace_period_start_timestamp_ms,
            secs_to_millis(self.state.grace_period_duration_sec),
            now_ms,
        ) {
            Status::Expired
        } else if now_ms >= self.state.grace_period_start_timestamp_ms {
            Status::GracePeriod
        } else {
            Status::Active
        }
    }

    /// Slashed or erased: over for good.
    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }
}

/// The registry's messages applied, by variant, the inconsistencies met (the decoder's and the
/// rules'), the transactions to the registration program its receipts say were reverted, and
/// the LEZ blocks whose timestamp was before the previous block's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    pub register: u64,
    pub extend: u64,
    pub slash: u64,
    pub erase: u64,
    pub inconsistencies: u64,
    pub reverted: u64,
    pub clock_regressions: u64,
}

/// One registry's mirror as `registry.json` keeps it: the registry, where it is, its config,
/// every membership, the leaves, the root after every block that changed the tree. Small (bytes
/// per membership and per block that changed the tree).
#[derive(Debug, Serialize, Deserialize)]
struct MirrorState {
    /// The config PDA, base58.
    config_account: String,
    /// The `ConfigState`, borsh in hex; `None` until the `Initialize` was read.
    config: Option<String>,
    lez_block_id: u64,
    /// Hash of the last LEZ block applied, hex; the next block must chain on it.
    last_block_hash: Option<String>,
    lez_timestamp_ms: u64,
    counts: Counts,
    /// By `id_commitment`, hex.
    memberships: HashMap<String, Membership>,
    /// The leaves in the tree, by index (as a string, JSON keys), hex.
    leaves: BTreeMap<String, String>,
    /// The root after every LEZ block that changed the tree, by block id (as a string, JSON
    /// keys), root hex.
    roots_by_block: BTreeMap<String, String>,
    /// The LEZ block `timestamp_ms` of every block in `roots_by_block`, by block id (as a
    /// string, JSON keys).
    #[serde(default)]
    root_timestamps_by_block: BTreeMap<String, u64>,
}

/// The mirrors' state as `registry.json` keeps it: every registry of the Zone in one file,
/// written whole when a block was applied, so the mirrors are never at different LEZ blocks.
#[derive(Debug, Serialize, Deserialize)]
struct RegistryState {
    /// The registration program, base58.
    registration: String,
    /// Depth of the Merkle trees whose leaves and roots this file holds; a mismatch (or a
    /// legacy file without one) is refused on start.
    #[serde(default)]
    tree_depth: Option<usize>,
    /// What is counted per LEZ block, whatever registry it is about.
    #[serde(default)]
    counts: Counts,
    /// One mirror per registry of the Zone.
    #[serde(default)]
    registries: Vec<MirrorState>,
}

/// The mirrors' state file under a data dir.
pub const REGISTRY_FILE: &str = "registry.json";

/// One registry as one tier mirrors it.
#[derive(Clone)]
pub struct Mirror {
    config_account: AccountId,
    /// The program's config, from its `Initialize`; counters and `next_index` kept in step with
    /// the program.
    config: Option<ConfigState>,
    tree: OptimalMerkleTree<PoseidonHash>,
    /// Memberships by identity commitment, the latest per commitment.
    memberships: HashMap<[u8; 32], Membership>,
    /// The commitment of the membership at each leaf index (a leaf index is given once; a
    /// commitment registered again after its end keeps only its newest membership).
    by_leaf: HashMap<u64, [u8; 32]>,
    pub counts: Counts,
    /// Last LEZ `block_id` applied.
    pub lez_block_id: u64,
    /// Hash of the last block applied: the next block must chain on it. `None` before any.
    last_block_hash: Option<[u8; 32]>,
    /// `timestamp_ms` of the last LEZ block applied: the clock this mirror's tree is at.
    pub lez_timestamp_ms: u64,
    /// The root after every LEZ block that changed the tree: what the tree was at any block
    /// (`root_at`), to check a batch's root against.
    roots_by_block: BTreeMap<u64, [u8; 32]>,
    /// The LEZ block `timestamp_ms` of every block in `roots_by_block`: when each root became
    /// active (`root_timestamp_at`), for historical root queries.
    root_timestamps_by_block: BTreeMap<u64, u64>,
}

impl Mirror {
    /// A fresh mirror of the registry whose config PDA is `config_account`, in memory.
    pub fn new(config_account: AccountId) -> Self {
        Self {
            config_account,
            config: None,
            tree: empty_tree(),
            memberships: HashMap::new(),
            by_leaf: HashMap::new(),
            counts: Counts::default(),
            lez_block_id: 0,
            last_block_hash: None,
            lez_timestamp_ms: 0,
            roots_by_block: BTreeMap::new(),
            root_timestamps_by_block: BTreeMap::new(),
        }
    }

    /// The state `state` holds, read back into a fresh mirror.
    fn restore(&mut self, state: MirrorState) -> Result<()> {
        self.config = state
            .config
            .as_deref()
            .map(|config| -> Result<ConfigState> {
                let bytes = hex::decode(config).context("config is not hex")?;
                borsh::from_slice(&bytes).context("config")
            })
            .transpose()?;
        for (id, membership) in state.memberships {
            let id = parse_32(&id, "membership id_commitment")?;
            self.by_leaf.insert(membership.leaf_index(), id);
            self.memberships.insert(id, membership);
        }
        for (index, leaf) in &state.leaves {
            let index: usize = index.parse().context("leaf index")?;
            let leaf = fr_from_bytes_le(&parse_32(leaf, "leaf")?)?;
            self.tree
                .set(index, leaf)
                .with_context(|| format!("set leaf {index}"))?;
        }
        self.counts = state.counts;
        self.lez_block_id = state.lez_block_id;
        self.last_block_hash = state
            .last_block_hash
            .as_deref()
            .map(|hash| parse_32(hash, "last_block_hash"))
            .transpose()?;
        self.lez_timestamp_ms = state.lez_timestamp_ms;
        for (block_id, root) in &state.roots_by_block {
            let block_id: u64 = block_id.parse().context("root history block id")?;
            self.roots_by_block
                .insert(block_id, parse_32(root, "root history root")?);
        }
        for (block_id, timestamp_ms) in &state.root_timestamps_by_block {
            let block_id: u64 = block_id
                .parse()
                .context("root timestamp history block id")?;
            self.root_timestamps_by_block
                .insert(block_id, *timestamp_ms);
        }
        Ok(())
    }

    /// The mirror's state as `registry.json` keeps it.
    fn state(&self) -> MirrorState {
        MirrorState {
            config_account: self.config_account.to_string(),
            config: self
                .config
                .as_ref()
                .map(|config| hex::encode(borsh::to_vec(config).expect("a config serializes"))),
            lez_block_id: self.lez_block_id,
            last_block_hash: self.last_block_hash.map(hex::encode),
            lez_timestamp_ms: self.lez_timestamp_ms,
            counts: self.counts,
            memberships: self
                .memberships
                .iter()
                .map(|(id, m)| (hex::encode(id), m.clone()))
                .collect(),
            leaves: self
                .leaves()
                .into_iter()
                .map(|(index, leaf)| (index.to_string(), hex::encode(leaf)))
                .collect(),
            roots_by_block: self
                .roots_by_block
                .iter()
                .map(|(block_id, root)| (block_id.to_string(), hex::encode(root)))
                .collect(),
            root_timestamps_by_block: self
                .root_timestamps_by_block
                .iter()
                .map(|(block_id, timestamp_ms)| (block_id.to_string(), *timestamp_ms))
                .collect(),
        }
    }

    pub fn config_account(&self) -> AccountId {
        self.config_account
    }

    /// The program's config as mirrored; `None` until its `Initialize` was read.
    pub fn config(&self) -> Option<&ConfigState> {
        self.config.as_ref()
    }

    /// The registry's `tree_id`, once its `Initialize` was read.
    pub fn tree_id(&self) -> Option<[u8; 32]> {
        self.config.as_ref().map(|c| c.tree_id)
    }

    /// The program's `next_index`: successful registrations so far, the next leaf index.
    #[cfg(test)]
    pub fn next_index(&self) -> u64 {
        self.config.as_ref().map_or(0, |c| c.next_index)
    }

    pub fn root(&self) -> [u8; 32] {
        fr_to_bytes_le(&self.tree.root())
    }

    /// The leaves in the tree, by index.
    pub fn leaves(&self) -> BTreeMap<u64, [u8; 32]> {
        self.memberships
            .values()
            .filter(|m| m.in_tree)
            .map(|m| (m.leaf_index(), m.rate_commitment))
            .collect()
    }

    /// Memberships whose leaf is in the tree, by `leaf_index`: `(id_commitment, membership)`.
    pub fn live(&self) -> Vec<([u8; 32], &Membership)> {
        self.select(|m| m.in_tree)
    }

    /// Memberships whose leaf the expiry step removed and no `Erase` ended yet, by `leaf_index`.
    pub fn expired(&self) -> Vec<([u8; 32], &Membership)> {
        self.select(|m| !m.in_tree && !m.is_ended())
    }

    /// Memberships a `Slash` or an `Erase` ended, by `leaf_index`.
    pub fn ended(&self) -> Vec<([u8; 32], &Membership)> {
        self.select(|m| m.is_ended())
    }

    /// Memberships a `Slash` ended in a LEZ block after `lez_block_id`, by `leaf_index`: a root
    /// up to that block can still hold their leaf, and their identity secret is public.
    pub fn slashed_after(&self, lez_block_id: u64) -> Vec<([u8; 32], &Membership)> {
        self.select(|m| {
            m.identity_secret.is_some()
                && m.ended
                    .is_some_and(|(_, at)| at.lez_block_id > lez_block_id)
        })
    }

    fn select(&self, keep: impl Fn(&Membership) -> bool) -> Vec<([u8; 32], &Membership)> {
        let mut selected: Vec<_> = self
            .memberships
            .iter()
            .filter(|(_, m)| keep(m))
            .map(|(id, m)| (*id, m))
            .collect();
        selected.sort_by_key(|(_, m)| m.leaf_index());
        selected
    }

    /// Check that `blocks` continue this mirror's chain: ids consecutive from the last block
    /// applied and each `prev_block_hash` the hash of the block before. A fresh mirror takes its
    /// first block on its id alone (the LEZ channel is read from `LEZ_FIRST_SLOT`, whatever LEZ
    /// block that slot carries). A gap, a block out of order or another lineage fails here,
    /// before anything is applied.
    pub fn check_chain(&self, blocks: &[Block]) -> Result<(), BlockIngestError> {
        let mut expected_prev = self.last_block_hash;
        let mut expected = self.lez_block_id + 1;
        for block in blocks {
            if expected_prev.is_none() && block.block_id() > expected {
                expected = block.block_id();
            }
            if block.block_id() != expected {
                return Err(BlockIngestError::UnexpectedBlockId {
                    expected,
                    got: block.block_id(),
                });
            }
            if let Some(prev) = expected_prev
                && block.prev_block_hash() != prev
            {
                return Err(BlockIngestError::BrokenChainLink {
                    block_id: block.block_id(),
                    expected_prev: prev,
                    got_prev: block.prev_block_hash(),
                });
            }
            expected_prev = Some(block.hash());
            expected += 1;
        }
        Ok(())
    }

    /// The hash of the last block applied, `None` before any.
    pub fn last_block_hash(&self) -> Option<[u8; 32]> {
        self.last_block_hash
    }

    /// An inconsistency: said with the block and the transaction, counted, the message skipped.
    fn inconsistent(&mut self, block_id: u64, tx_hash: &HashType, what: &str) {
        self.counts.inconsistencies += 1;
        error!("LEZ block {block_id} tx {tx_hash}: {what}; skipped");
    }

    /// Apply the derivation rules to this registry's messages of one LEZ block (the block's
    /// messages of the Zone's other registries are theirs) and return the changes, in order.
    pub fn apply_block(&mut self, block: &Block) -> Result<Vec<Change>> {
        let mut changes = vec![];
        let block_id = block.block_id();
        let own = self.config_account;
        for RegistryMessage {
            tx_hash,
            to,
            message,
            ..
        } in block.messages.iter().filter(|m| m.registry == own)
        {
            match message {
                Message::Initialize {
                    tree_label,
                    price_per_unit,
                    treasury_account_id,
                    max_total_rate_limit,
                    active_duration_for_new_memberships_sec,
                    grace_period_duration_for_new_memberships_sec,
                    min_rate_limit,
                    max_rate_limit,
                } => {
                    if self.config.is_some() {
                        self.inconsistent(block_id, tx_hash, "a second Initialize of the registry");
                        continue;
                    }
                    // What the program asserts: a block LEZ accepts never carries another.
                    if *max_total_rate_limit == 0
                        || *active_duration_for_new_memberships_sec == 0
                        || *min_rate_limit == 0
                        || min_rate_limit > max_rate_limit
                    {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            "Initialize with parameters the program refuses (a zero total, active \
                             duration or minimum rate, or a minimum rate above the maximum)",
                        );
                        continue;
                    }
                    // `Initialize` reaches the owner's own account: the tree id is the owner's
                    // under the label, as the program computes it.
                    self.config = Some(ConfigState {
                        tree_id: owner_tree_id(to.account_id.value(), tree_label),
                        price_per_unit: *price_per_unit,
                        treasury_account_id: *treasury_account_id,
                        total_registrations: 0,
                        max_total_rate_limit: *max_total_rate_limit,
                        current_total_rate_limit: 0,
                        active_duration_for_new_memberships_sec:
                            *active_duration_for_new_memberships_sec,
                        grace_period_duration_for_new_memberships_sec:
                            *grace_period_duration_for_new_memberships_sec,
                        min_rate_limit: *min_rate_limit,
                        max_rate_limit: *max_rate_limit,
                        next_index: 0,
                    });
                }
                Message::Register {
                    id_commitment,
                    rate_limit,
                    payer,
                    now_ms,
                    ..
                } => {
                    let Some(config) = &self.config else {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            "Register before the registry's Initialize was read (start from an \
                             earlier LEZ_FIRST_SLOT)",
                        );
                        continue;
                    };
                    if self
                        .memberships
                        .get(id_commitment)
                        .is_some_and(|m| !m.is_ended())
                    {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Register of {} while its membership is not over",
                                short(id_commitment)
                            ),
                        );
                        continue;
                    }
                    if !config.has_leaf_left() {
                        self.inconsistent(block_id, tx_hash, "Register with the tree full");
                        continue;
                    }
                    // The program's own bounds, which a `Register` LEZ accepted always meets:
                    // a block LEZ skips may state anything, the mirror takes no more than the
                    // program would.
                    if *id_commitment == [0; 32] {
                        self.inconsistent(block_id, tx_hash, "Register of the zero id_commitment");
                        continue;
                    }
                    if !config.accepts_rate(*rate_limit) {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Register with rate limit {rate_limit}, outside the registry's \
                                 {}..={}",
                                config.min_rate_limit, config.max_rate_limit
                            ),
                        );
                        continue;
                    }
                    if !config.can_register(*rate_limit) {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Register of {rate_limit} units over the registry's total ({} of \
                                 {} taken)",
                                config.current_total_rate_limit, config.max_total_rate_limit
                            ),
                        );
                        continue;
                    }
                    let leaf = match rate_commitment(id_commitment, *rate_limit) {
                        Ok(leaf) => leaf,
                        Err(e) => {
                            self.inconsistent(block_id, tx_hash, &format!("Register: {e:#}"));
                            continue;
                        }
                    };
                    let leaf_index = config.next_index;
                    let state = MembershipState {
                        rate_limit: *rate_limit,
                        id_commitment: *id_commitment,
                        grace_period_start_timestamp_ms: now_ms.saturating_add(secs_to_millis(
                            config.active_duration_for_new_memberships_sec,
                        )),
                        active_duration_sec: config.active_duration_for_new_memberships_sec,
                        grace_period_duration_sec: config
                            .grace_period_duration_for_new_memberships_sec,
                        leaf_index,
                        holder: *payer,
                    };
                    self.counts.register += 1;
                    let config = self.config.as_mut().expect("checked above");
                    config.total_registrations = config.total_registrations.saturating_add(1);
                    config.current_total_rate_limit =
                        config.current_total_rate_limit.saturating_add(*rate_limit);
                    config.next_index += 1;
                    self.tree
                        .set(leaf_index as usize, leaf)
                        .with_context(|| format!("set leaf {leaf_index}"))?;
                    if let Some(over) = self.memberships.get(id_commitment) {
                        self.by_leaf.remove(&over.leaf_index());
                    }
                    self.by_leaf.insert(leaf_index, *id_commitment);
                    self.memberships.insert(
                        *id_commitment,
                        Membership {
                            state,
                            rate_commitment: fr_to_bytes_le(&leaf),
                            in_tree: true,
                            registered: Provenance {
                                lez_block_id: block_id,
                                lez_tx_hash: *tx_hash,
                            },
                            ended: None,
                            identity_secret: None,
                        },
                    );
                    changes.push(Change::insert(leaf_index, fr_to_bytes_le(&leaf).to_vec()));
                }
                Message::Extend {
                    id_commitment,
                    payer,
                    ..
                } => {
                    let Some(holder) = self
                        .memberships
                        .get(id_commitment)
                        .filter(|m| !m.is_ended())
                        .map(|m| m.state.holder)
                    else {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Extend of {} without a live membership",
                                short(id_commitment)
                            ),
                        );
                        continue;
                    };
                    if holder != *payer {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Extend of {} paid by {}, not by its holder {}",
                                short(id_commitment),
                                AccountId::new(*payer),
                                AccountId::new(holder)
                            ),
                        );
                        continue;
                    }
                    let membership = self
                        .memberships
                        .get_mut(id_commitment)
                        .expect("found above");
                    self.counts.extend += 1;
                    membership.state.grace_period_start_timestamp_ms = membership
                        .state
                        .grace_period_start_timestamp_ms
                        .saturating_add(secs_to_millis(membership.state.grace_period_duration_sec))
                        .saturating_add(secs_to_millis(membership.state.active_duration_sec));
                    if !membership.in_tree {
                        // Expired by this mirror, extended on chain: back where it was.
                        let leaf =
                            fr_from_bytes_le(&membership.rate_commitment).context("stored leaf")?;
                        let leaf_index = membership.leaf_index();
                        let rate_commitment = membership.rate_commitment;
                        membership.in_tree = true;
                        self.tree
                            .set(leaf_index as usize, leaf)
                            .with_context(|| format!("set leaf {leaf_index} again"))?;
                        changes.push(Change::insert(leaf_index, rate_commitment.to_vec()));
                    }
                }
                Message::Slash {
                    id_commitment,
                    identity_secret,
                    ..
                } => {
                    let derived = fr_from_bytes_le(identity_secret)
                        .ok()
                        .map(|secret| fr_to_bytes_le(&Hasher::<PoseidonHash>::hash_single(secret)));
                    if derived != Some(*id_commitment) {
                        self.inconsistent(
                            block_id,
                            tx_hash,
                            &format!(
                                "Slash: poseidon(identity_secret) is not the id_commitment {}",
                                short(id_commitment)
                            ),
                        );
                        continue;
                    }
                    if let Some(change) =
                        self.end(id_commitment, Ended::Slash, block_id, tx_hash)?
                    {
                        self.counts.slash += 1;
                        changes.extend(change);
                        if let Some(membership) = self.memberships.get_mut(id_commitment) {
                            membership.identity_secret = Some(*identity_secret);
                        }
                    }
                }
                Message::Erase { id_commitment, .. } => {
                    if let Some(change) =
                        self.end(id_commitment, Ended::Erase, block_id, tx_hash)?
                    {
                        self.counts.erase += 1;
                        changes.extend(change);
                    }
                }
                Message::InitMembership { .. }
                | Message::Release { .. }
                | Message::ChargeRenewal { .. } => {
                    self.inconsistent(
                        block_id,
                        tx_hash,
                        "an internal message of the program submitted by a transaction",
                    );
                }
            }
        }
        // The expiry step: every leaf whose grace period ended at the block's timestamp, in
        // leaf order.
        let mut expired: Vec<_> = self
            .memberships
            .iter()
            .filter(|(_, m)| m.in_tree && m.status(block.timestamp_ms()) == Status::Expired)
            .map(|(id, m)| (m.leaf_index(), *id))
            .collect();
        expired.sort();
        for (leaf_index, id) in expired {
            let membership = self.memberships.get_mut(&id).expect("listed above");
            membership.in_tree = false;
            self.tree
                .delete(leaf_index as usize)
                .with_context(|| format!("delete leaf {leaf_index}"))?;
            changes.push(Change::remove(leaf_index));
        }
        self.lez_block_id = block_id;
        self.last_block_hash = Some(block.hash());
        self.lez_timestamp_ms = block.timestamp_ms();
        if !changes.is_empty() {
            self.roots_by_block.insert(block_id, self.root());
            self.root_timestamps_by_block
                .insert(block_id, block.timestamp_ms());
        }
        Ok(changes)
    }

    /// Slashed or erased: the membership is over; its leaf leaves the tree if still there.
    /// `None` when the message was skipped (no live membership), else the tree change it made, if
    /// any.
    fn end(
        &mut self,
        id_commitment: &[u8; 32],
        cause: Ended,
        block_id: u64,
        tx_hash: &HashType,
    ) -> Result<Option<Option<Change>>> {
        let Some(membership) = self
            .memberships
            .get(id_commitment)
            .filter(|m| !m.is_ended())
            .cloned()
        else {
            self.inconsistent(
                block_id,
                tx_hash,
                &format!(
                    "{cause:?} of {} without a live membership",
                    short(id_commitment)
                ),
            );
            return Ok(None);
        };
        if let Some(config) = self.config.as_mut() {
            config.current_total_rate_limit = config
                .current_total_rate_limit
                .saturating_sub(membership.state.rate_limit);
            config.total_registrations = config.total_registrations.saturating_sub(1);
        }
        let membership = self
            .memberships
            .get_mut(id_commitment)
            .expect("found above");
        let was_in_tree = membership.in_tree;
        membership.in_tree = false;
        membership.ended = Some((
            cause,
            Provenance {
                lez_block_id: block_id,
                lez_tx_hash: *tx_hash,
            },
        ));
        if !was_in_tree {
            return Ok(Some(None));
        }
        let leaf_index = membership.leaf_index();
        self.tree
            .delete(leaf_index as usize)
            .with_context(|| format!("delete leaf {leaf_index}"))?;
        Ok(Some(Some(Change::remove(leaf_index))))
    }

    /// The tree's root right after LEZ block `block_id`: the root after the last block up to it
    /// that changed the tree, the empty tree's before any. `None` past the block applied last.
    pub fn root_at(&self, block_id: u64) -> Option<[u8; 32]> {
        if block_id > self.lez_block_id {
            return None;
        }
        Some(
            self.roots_by_block
                .range(..=block_id)
                .next_back()
                .map_or(*EMPTY_ROOT, |(_, root)| *root),
        )
    }

    /// The LEZ `timestamp_ms` of the last block up to `block_id` that changed the tree, or `0`
    /// before any change (the empty tree). Returns [`RootTimestampError::HeadBehind`] past the
    /// block applied last, or [`RootTimestampError::TimestampsUnindexed`] when a pre-upgrade
    /// `registry.json` has not been rebuilt with `REBUILD_TREE=true` yet.
    pub fn root_timestamp_at(&self, block_id: u64) -> std::result::Result<u64, RootTimestampError> {
        if block_id > self.lez_block_id {
            return Err(RootTimestampError::HeadBehind);
        }
        let Some((&change_block_id, _)) = self.roots_by_block.range(..=block_id).next_back() else {
            return Ok(0);
        };
        self.root_timestamps_by_block
            .get(&change_block_id)
            .copied()
            .ok_or(RootTimestampError::TimestampsUnindexed)
    }

    #[cfg(test)]
    pub fn clear_root_timestamps(&mut self) {
        self.root_timestamps_by_block.clear();
    }

    /// The Merkle proof of the leaf at `leaf_index` at this mirror's root, if the leaf is set.
    /// The API serves proofs at the newest valid root instead (`ReplayTree::proof`).
    #[cfg(test)]
    pub fn proof(&self, leaf_index: u64) -> Option<([u8; 32], RLNMerkleProof)> {
        proof_at(&self.tree, leaf_index)
    }

    /// The membership of an identity commitment, live or not.
    pub fn membership(&self, id_commitment: &[u8; 32]) -> Option<&Membership> {
        self.memberships.get(id_commitment)
    }

    /// The membership at a leaf index, live or not: `(id_commitment, membership)`.
    pub fn membership_at(&self, leaf_index: u64) -> Option<([u8; 32], &Membership)> {
        let id = self.by_leaf.get(&leaf_index)?;
        self.memberships.get(id).map(|m| (*id, m))
    }
}

/// The registries of the Zone as one tier mirrors them: one `Mirror` per registry, all at the
/// same LEZ block, persisted together in `registry.json`.
#[derive(Clone)]
pub struct Registry {
    registration: AccountId,
    /// One per registry, in the order configured; never empty.
    mirrors: Vec<Mirror>,
    /// What is counted per LEZ block whatever registry it is about: the decoder's
    /// inconsistencies, the reverted transactions, the clock regressions.
    pub counts: Counts,
    /// Last LEZ `block_id` applied.
    pub lez_block_id: u64,
    /// `timestamp_ms` of the last LEZ block applied: the clock the trees are at.
    pub lez_timestamp_ms: u64,
    /// `registry.json`; `None` for a tier that persists nothing (the head, tests).
    state_path: Option<PathBuf>,
    /// The bytes `persist` wrote last, so an unchanged state is not written again.
    written: Vec<u8>,
}

impl Registry {
    /// Fresh mirrors of the registries whose config PDAs are `configs`, in memory.
    pub fn new(registration: AccountId, configs: &[AccountId]) -> Self {
        assert!(!configs.is_empty(), "a Zone carries at least one registry");
        Self {
            registration,
            mirrors: configs.iter().map(|config| Mirror::new(*config)).collect(),
            counts: Counts::default(),
            lez_block_id: 0,
            lez_timestamp_ms: 0,
            state_path: None,
            written: vec![],
        }
    }

    /// Open the mirrors' state `data_dir/registry.json` (fresh when missing). A file of another
    /// program or of another set of registries is refused.
    pub fn open(data_dir: &Path, registration: AccountId, configs: &[AccountId]) -> Result<Self> {
        let state_path = data_dir.join(REGISTRY_FILE);
        let mut registry = Self::new(registration, configs);
        if state_path.exists() {
            let bytes =
                fs::read(&state_path).with_context(|| format!("read {}", state_path.display()))?;
            registry.restore(&bytes, &state_path)?;
            registry.written = bytes;
        }
        registry.state_path = Some(state_path);
        Ok(registry)
    }

    /// The state `persist` wrote, read back.
    fn restore(&mut self, bytes: &[u8], path: &Path) -> Result<()> {
        let state: RegistryState =
            serde_json::from_slice(bytes).with_context(|| format!("{}", path.display()))?;
        let mut stored: Vec<&str> = state
            .registries
            .iter()
            .map(|mirror| mirror.config_account.as_str())
            .collect();
        stored.sort_unstable();
        let mut configured: Vec<String> = self
            .mirrors
            .iter()
            .map(|mirror| mirror.config_account.to_string())
            .collect();
        configured.sort_unstable();
        if stored != configured || state.registration != self.registration.to_string() {
            bail!(
                "{} mirrors the registries [{}] of program {}, not [{}] of {}: another set of \
                 registries is another Zone channel and a fresh DATA_DIR",
                path.display(),
                stored.join(", "),
                state.registration,
                configured.join(", "),
                self.registration
            );
        }
        if state.tree_depth != Some(MEMBERSHIP_TREE_DEPTH) {
            bail!(
                "{} holds trees of depth {} (expected {MEMBERSHIP_TREE_DEPTH}): start once with \
                 REBUILD_TREE=true, or use a fresh DATA_DIR",
                path.display(),
                state
                    .tree_depth
                    .map_or_else(|| "unknown (legacy)".into(), |d| d.to_string())
            );
        }
        self.counts = state.counts;
        for stored in state.registries {
            let mirror = self
                .mirrors
                .iter_mut()
                .find(|mirror| mirror.config_account.to_string() == stored.config_account)
                .expect("the stored set is the configured one");
            mirror.restore(stored)?;
        }
        let first = &self.mirrors[0];
        self.lez_block_id = first.lez_block_id;
        self.lez_timestamp_ms = first.lez_timestamp_ms;
        Ok(())
    }

    /// Write the mirrors' state to their file, when it changed since the last write. A tier
    /// without a file writes nothing.
    pub fn persist(&mut self) -> Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let state = RegistryState {
            registration: self.registration.to_string(),
            tree_depth: Some(MEMBERSHIP_TREE_DEPTH),
            counts: self.counts,
            registries: self.mirrors.iter().map(Mirror::state).collect(),
        };
        let bytes = serde_json::to_vec(&state)?;
        if bytes != self.written {
            write_atomic(path, &bytes)?;
            self.written = bytes;
        }
        Ok(())
    }

    /// The mirrors, in the order configured.
    pub fn mirrors(&self) -> &[Mirror] {
        &self.mirrors
    }

    /// The mirror of the registry whose config PDA is `config`.
    pub fn mirror(&self, config: &AccountId) -> Option<&Mirror> {
        self.mirrors
            .iter()
            .find(|mirror| mirror.config_account == *config)
    }

    /// The mirror of the registry `tree_id`, once its `Initialize` was read.
    pub fn mirror_of_tree(&self, tree_id: &[u8; 32]) -> Option<&Mirror> {
        self.mirrors
            .iter()
            .find(|mirror| mirror.tree_id().as_ref() == Some(tree_id))
    }

    /// The mirror of the tests' one registry.
    #[cfg(test)]
    pub fn only(&self) -> &Mirror {
        &self.mirrors[0]
    }

    #[cfg(test)]
    pub fn only_mut(&mut self) -> &mut Mirror {
        &mut self.mirrors[0]
    }

    /// Check that `blocks` continue the chain the mirrors follow (`Mirror::check_chain`: they
    /// are all at the same block).
    pub fn check_chain(&self, blocks: &[Block]) -> Result<(), BlockIngestError> {
        self.mirrors[0].check_chain(blocks)
    }

    /// The hash of the last block applied, `None` before any.
    pub fn last_block_hash(&self) -> Option<[u8; 32]> {
        self.mirrors[0].last_block_hash()
    }

    /// Apply one LEZ block to every mirror and return the changes, each with its registry's
    /// `tree_id`: per registry in the order configured, in derivation-rule order within one.
    pub fn apply_block(&mut self, block: &Block) -> Result<Vec<TreeChange>> {
        let block_id = block.block_id();
        self.counts.inconsistencies += block.inconsistencies;
        self.counts.reverted += block.reverted;
        // The registries take the LEZ clock as given (RFC "Assumptions"): a block dated before
        // the previous one is applied like any other, and counted.
        if block.timestamp_ms() < self.lez_timestamp_ms {
            self.counts.clock_regressions += 1;
            warn!(
                "LEZ block {block_id}: timestamp {} is before the previous block's {}",
                block.timestamp_ms(),
                self.lez_timestamp_ms
            );
        }
        let mut changes = vec![];
        for mirror in &mut self.mirrors {
            let made = mirror.apply_block(block)?;
            if made.is_empty() {
                continue;
            }
            let tree_id = mirror
                .tree_id()
                .ok_or_else(|| anyhow!("a registry changed its tree before its Initialize"))?;
            changes.extend(
                made.into_iter()
                    .map(|change| TreeChange { tree_id, change }),
            );
        }
        self.lez_block_id = block_id;
        self.lez_timestamp_ms = block.timestamp_ms();
        Ok(changes)
    }

    /// The root of every initialized registry's tree right after LEZ block `block_id`, by
    /// `tree_id` (`Mirror::root_at`); `None` past the block applied last.
    pub fn roots_at(&self, block_id: u64) -> Option<BTreeMap<[u8; 32], [u8; 32]>> {
        if block_id > self.lez_block_id {
            return None;
        }
        self.mirrors
            .iter()
            .filter_map(|mirror| Some((mirror.tree_id()?, mirror.root_at(block_id))))
            .map(|(tree_id, root)| root.map(|root| (tree_id, root)))
            .collect()
    }

    /// The leaves of every initialized registry's tree, by `tree_id` then by index.
    pub fn leaves(&self) -> BTreeMap<[u8; 32], BTreeMap<u64, [u8; 32]>> {
        self.mirrors
            .iter()
            .filter_map(|mirror| Some((mirror.tree_id()?, mirror.leaves())))
            .collect()
    }
}

/// Write `bytes` to `path` through a temporary file renamed over it, so a crash leaves either
/// the old file or the new one, never a torn one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} over {}", tmp.display(), path.display()))
}

/// What an adopted block did to the head.
#[derive(Debug)]
pub enum Adopted {
    /// Chained on the head and applied; its changes, in derivation-rule order.
    Applied(Vec<TreeChange>),
    /// The head already holds it (a re-delivery).
    AlreadyApplied,
    /// Did not chain on the head: a block the SDK reports out of order, or a lineage this head
    /// does not follow (a `Conflict` is due).
    DoesNotChain(BlockIngestError),
}

/// What a finalized block did to the final tier.
#[derive(Debug)]
pub enum Finalized {
    /// Chained on the final block and applied; `new_to_head` when the head had not seen it as
    /// an adopted block (the stream ran ahead of the view, or a restart), with its changes;
    /// `view_dropped` when the view held another block at its id: the adopted blocks are gone
    /// from the head, with everything derived from them.
    Applied {
        changes: Vec<TreeChange>,
        new_to_head: bool,
        view_dropped: bool,
    },
    /// The final tier already holds it.
    AlreadyApplied,
    /// It does not extend the final tier, so the tier stays where it is: LEZ's own nodes fold
    /// the channel the same way, applying a block that extends their tip and skipping the
    /// rest (a faulty sequencer of the LEZ committee is a tolerated fault there).
    Skipped(SkipReason),
}

/// Why a finalized LEZ block does not extend the final tier.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SkipReason {
    /// Blocks are missing before it.
    #[error("it skips LEZ blocks {expected}..{}", .got - 1)]
    Gap { expected: u64, got: u64 },
    /// Its parent is not the final block.
    #[error("it chains on {}, not on the final block {}", short(.got_prev), short(.expected_prev))]
    OtherParent {
        expected_prev: [u8; 32],
        got_prev: [u8; 32],
    },
    /// The final tier applied another block at its id (the one hash the tier keeps is the
    /// final block's): one of the two is a block LEZ skipped, and this tier cannot tell
    /// which, since it executes nothing.
    #[error("the final tier applied another block of that id, {}", short(.applied))]
    OtherBlockApplied { applied: [u8; 32] },
}

/// The LEZ chain as the zone keeps it: a final tier (the LEZ blocks whose inscription Bedrock
/// finalized, persisted) and a view (the adopted ones, chained on the final block), the head
/// being the final tier replayed over the view.
pub struct LezChain {
    /// Finalized LEZ blocks only; the mirror on disk.
    final_registry: Registry,
    /// Adopted blocks not finalized yet, chained on the final block, lineage order.
    view: Vec<Block>,
    /// The final tier replayed over the view: a copy of the final mirror, taken on start and on
    /// every `Conflict`, the view applied over it.
    head: Registry,
    /// The Bedrock slot through which the finalized LEZ channel has been read: every LEZ block
    /// inscribed up to it is in the final tier (or was skipped). 0 while unknown.
    final_read_to_slot: u64,
}

impl LezChain {
    pub fn new(final_registry: Registry) -> Self {
        let head = final_registry.clone();
        Self {
            final_registry,
            view: vec![],
            head,
            final_read_to_slot: 0,
        }
    }

    /// The finalized LEZ channel was read through Bedrock slot `slot` (the Zone SDK's LIB slot
    /// on the LEZ channel, once the finalized blocks it reported are applied).
    pub fn read_through(&mut self, slot: u64) {
        self.final_read_to_slot = self.final_read_to_slot.max(slot);
    }

    pub fn final_read_to_slot(&self) -> u64 {
        self.final_read_to_slot
    }

    pub fn final_registry(&self) -> &Registry {
        &self.final_registry
    }

    pub fn head(&self) -> &Registry {
        &self.head
    }

    #[cfg(test)]
    pub fn head_mut(&mut self) -> &mut Registry {
        &mut self.head
    }

    pub fn view(&self) -> &[Block] {
        &self.view
    }

    pub fn persist(&mut self) -> Result<()> {
        self.final_registry.persist()
    }

    /// An adopted LEZ block (the SDK's `Extension`): onto the head and into the view.
    pub fn apply_adopted(&mut self, block: &Block) -> Result<Adopted> {
        if block.block_id() <= self.head.lez_block_id {
            let known = self
                .view
                .iter()
                .any(|held| held.block_id() == block.block_id() && held.hash() == block.hash())
                || (block.block_id() <= self.final_registry.lez_block_id
                    && self.final_registry.last_block_hash().is_some_and(|h| {
                        block.block_id() != self.final_registry.lez_block_id || h == block.hash()
                    }));
            return Ok(if known {
                Adopted::AlreadyApplied
            } else {
                Adopted::DoesNotChain(BlockIngestError::UnexpectedBlockId {
                    expected: self.head.lez_block_id + 1,
                    got: block.block_id(),
                })
            });
        }
        if let Err(e) = self.head.check_chain(std::slice::from_ref(block)) {
            return Ok(Adopted::DoesNotChain(e));
        }
        let changes = self.head.apply_block(block)?;
        self.view.push(block.clone());
        Ok(Adopted::Applied(changes))
    }

    /// Back to the final tier: the head is the final mirror again and the view is empty (a
    /// Bedrock reorg, the SDK's `Conflict`; the caller adopts the canonical lineage again).
    pub fn reset_to_final(&mut self) {
        self.head = self.final_registry.clone();
        self.view.clear();
    }

    /// The view persisted by the last run, adopted again onto a head at the final tier; the
    /// changes of every block applied, in order. Stops at the first block that does not chain
    /// (the SDK reports the rest again).
    pub fn restore_view(&mut self, blocks: &[Block]) -> Result<Vec<(u64, Vec<TreeChange>)>> {
        let mut restored = vec![];
        for block in blocks {
            match self.apply_adopted(block)? {
                Adopted::Applied(changes) => restored.push((block.block_id(), changes)),
                Adopted::AlreadyApplied => {}
                Adopted::DoesNotChain(e) => {
                    warn!(
                        "persisted LEZ block {} does not chain on the final tier: {e}; the view \
                         restarts there",
                        block.block_id()
                    );
                    break;
                }
            }
        }
        Ok(restored)
    }

    /// A LEZ block Bedrock finalized (the SDK's `finalized`): onto the final mirror, out of
    /// the view.
    pub fn apply_finalized(&mut self, block: &Block) -> Result<Finalized> {
        if block.block_id() <= self.final_registry.lez_block_id {
            return Ok(
                match self
                    .final_registry
                    .last_block_hash()
                    .filter(|_| block.block_id() == self.final_registry.lez_block_id)
                {
                    Some(applied) if applied != block.hash() => {
                        Finalized::Skipped(SkipReason::OtherBlockApplied { applied })
                    }
                    _ => Finalized::AlreadyApplied,
                },
            );
        }
        match self.final_registry.check_chain(std::slice::from_ref(block)) {
            Ok(()) => {}
            Err(BlockIngestError::UnexpectedBlockId { expected, got }) => {
                return Ok(Finalized::Skipped(SkipReason::Gap { expected, got }));
            }
            Err(BlockIngestError::BrokenChainLink {
                expected_prev,
                got_prev,
                ..
            }) => {
                return Ok(Finalized::Skipped(SkipReason::OtherParent {
                    expected_prev,
                    got_prev,
                }));
            }
        }
        let changes = self.final_registry.apply_block(block)?;
        let (new_to_head, view_dropped) = match self.view.first() {
            Some(held) if held.hash() == block.hash() => {
                self.view.remove(0);
                (false, false)
            }
            Some(held) => {
                // The view sits on a branch Bedrock did not finalize and no `Conflict` said
                // so: the head follows the final tier again, the SDK reports the view again.
                warn!(
                    "LEZ block {} finalized with hash {}, the view held {}: {} adopted block(s) \
                     dropped, the head is the final tier again",
                    block.block_id(),
                    short(&block.hash()),
                    short(&held.hash()),
                    self.view.len()
                );
                self.view.clear();
                self.head = self.final_registry.clone();
                (true, true)
            }
            None => {
                // Nothing adopted ahead of the final tier: the head is at the final block and
                // takes this one too.
                self.head.apply_block(block)?;
                (true, false)
            }
        };
        Ok(Finalized::Applied {
            changes,
            new_to_head,
            view_dropped,
        })
    }
}

#[cfg(test)]
mod test {
    use rln::prelude::{
        IdentityKeys, RLNBuilder, RLNWitnessInput, default_graph_single, default_zkey_single,
        hash_to_field_le,
    };
    use rln_layouts::LEAF_CAPACITY;

    use super::*;
    use crate::lez::test_blocks::{
        REGISTRATION, config_account, initialize, mix_config_account, mix_initialize, mix_register,
        mix_tree_id, of_mix, tree_id,
    };

    /// The payer of every registration here, and so the holder of every membership.
    const PAYER: [u8; 32] = [4; 32];
    /// An account that holds none of them.
    const OTHER: [u8; 32] = [5; 32];

    fn id(n: u8) -> [u8; 32] {
        let mut id_commitment = [0u8; 32];
        id_commitment[0] = n;
        id_commitment
    }

    /// A `Register` of commitment `n` dated `now_ms` (active 2 s, grace 1 s from the config).
    fn register(n: u8, now_ms: u64) -> RegistryMessage {
        Message::Register {
            tree_id: tree_id(),
            id_commitment: id(n),
            rate_limit: 100,
            payer: PAYER,
            now_ms,
        }
        .into()
    }

    /// A `Register` of `id_commitment` at rate 100 dated 2_000 ms.
    fn register_of(id_commitment: [u8; 32]) -> RegistryMessage {
        Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: PAYER,
            now_ms: 2_000,
        }
        .into()
    }

    fn block(block_id: u64, timestamp_ms: u64, messages: Vec<RegistryMessage>) -> Block {
        Block {
            header: common::block::BlockHeader {
                block_id,
                prev_block_hash: HashType([0; 32]),
                hash: HashType([0; 32]),
                timestamp: timestamp_ms,
            },
            messages,
            inconsistencies: 0,
            reverted: 0,
        }
    }

    /// A mirror whose `Initialize` was read in block 1 at 1_000 ms.
    fn registry() -> Mirror {
        let mut registry = Mirror::new(config_account());
        registry
            .apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        registry
    }

    #[test]
    fn test_check_chain_refuses_gaps_disorder_and_a_changed_history() {
        let mut registry = Mirror::new(config_account());
        let chained = |id: u64, prev: u8, hash: u8| {
            let mut b = block(id, 1_000, vec![]);
            b.header.prev_block_hash = HashType([prev; 32]);
            b.header.hash = HashType([hash; 32]);
            b
        };
        // Nothing applied yet: the first block is taken on its id alone, the next must chain.
        let good = [chained(1, 0, 1), chained(2, 1, 2)];
        registry.check_chain(&good).unwrap();
        registry
            .check_chain(&[chained(5, 4, 5), chained(6, 5, 6)])
            .unwrap();
        assert!(
            registry
                .check_chain(&[chained(2, 1, 2), chained(1, 0, 1)])
                .is_err()
        );
        assert!(
            registry
                .check_chain(&[chained(1, 0, 1), chained(3, 1, 3)])
                .is_err()
        );
        assert!(
            registry
                .check_chain(&[chained(1, 0, 1), chained(2, 9, 2)])
                .is_err()
        );
        for b in &good {
            registry.apply_block(b).unwrap();
        }
        // After block 2 (hash 2): block 3 must say so.
        registry.check_chain(&[chained(3, 2, 3)]).unwrap();
        assert!(matches!(
            registry.check_chain(&[chained(3, 1, 3)]),
            Err(BlockIngestError::BrokenChainLink { block_id: 3, .. })
        ));
        assert!(matches!(
            registry.check_chain(&[chained(2, 1, 2)]),
            Err(BlockIngestError::UnexpectedBlockId { got: 2, .. })
        ));
        assert!(matches!(
            registry.check_chain(&[chained(4, 2, 4)]),
            Err(BlockIngestError::UnexpectedBlockId {
                expected: 3,
                got: 4
            })
        ));
        assert_eq!(registry.last_block_hash(), Some([2; 32]));
    }

    /// A cloned mirror is the same tree, memberships and history; applying to it leaves the
    /// original alone.
    #[test]
    fn test_clone_matches_the_original() {
        let mut registry = registry();
        registry
            .apply_block(&block(
                2,
                2_000,
                vec![register(1, 2_000), register(2, 2_000)],
            ))
            .unwrap();
        let mut clone = registry.clone();
        assert_eq!(clone.root(), registry.root());
        assert_eq!(clone.lez_block_id, 2);
        assert_eq!(clone.live().len(), 2);
        assert_eq!(clone.root_at(2), registry.root_at(2));
        assert_eq!(clone.last_block_hash(), registry.last_block_hash());
        assert_eq!(clone.config(), registry.config());
        // Block 5 expires both leaves on the clone only (2_000 + 2 s active + 1 s grace).
        clone.apply_block(&block(5, 5_000, vec![])).unwrap();
        assert_eq!(clone.live().len(), 0);
        assert_eq!(registry.live().len(), 2);
        assert_ne!(clone.root(), registry.root());
        assert!(registry.proof(1).is_some());
    }

    /// `Register` inserts at the program's next index, with the membership the program writes;
    /// the leaf expires at the block whose timestamp reaches the end of the grace period; the
    /// config's counters follow the program.
    #[test]
    fn test_register_expire_and_proof() {
        let mut registry = registry();
        let empty = registry.root();
        assert_eq!(empty, *EMPTY_ROOT);
        let changes = registry
            .apply_block(&block(2, 2_000, vec![register(1, 2_000)]))
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_ne!(registry.root(), empty);
        let membership = registry.membership(&id(1)).unwrap().clone();
        assert_eq!(membership.leaf_index(), 0);
        assert_eq!(membership.state.holder, PAYER);
        assert_eq!(membership.state.grace_period_start_timestamp_ms, 4_000);
        assert_eq!(membership.expires_at_ms(), 5_000);
        assert_eq!(membership.status(3_999), Status::Active);
        assert_eq!(membership.status(4_000), Status::GracePeriod);
        assert_eq!(membership.status(5_000), Status::Expired);
        assert_eq!(registry.next_index(), 1);
        assert_eq!(registry.config().unwrap().total_registrations, 1);
        assert_eq!(registry.config().unwrap().current_total_rate_limit, 100);
        let (leaf, proof) = registry.proof(0).unwrap();
        assert_eq!(leaf, membership.rate_commitment);
        assert_eq!(proof.path_elements().len(), MEMBERSHIP_TREE_DEPTH);
        assert_eq!(proof.identity_path_index().len(), MEMBERSHIP_TREE_DEPTH);
        assert!(registry.proof(1).is_none());
        // Expired at the block whose timestamp reaches the end of the grace period: removed,
        // root back to empty, the membership is not over.
        let changes = registry.apply_block(&block(3, 5_000, vec![])).unwrap();
        assert_eq!(changes, vec![Change::remove(0)]);
        assert_eq!(registry.root(), empty);
        assert!(registry.proof(0).is_none());
        let membership = registry.membership(&id(1)).unwrap();
        assert!(!membership.in_tree && !membership.is_ended());
        assert_eq!(registry.expired().len(), 1);
        assert_eq!(registry.counts.register, 1);
    }

    /// An `Extend` the program accepted after the zone expired the leaf puts it back and moves
    /// the grace period start by `grace + active`; `Slash` ends the membership for good and
    /// uncounts it, a later `Extend` is an inconsistency.
    #[test]
    fn test_extend_after_expiry_puts_the_leaf_back_and_slash_ends_it() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        let register: RegistryMessage = Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: PAYER,
            now_ms: 2_000,
        }
        .into();
        let extend: RegistryMessage = Message::Extend {
            tree_id: tree_id(),
            id_commitment,
            payer: PAYER,
            now_ms: 4_500,
        }
        .into();
        let mut registry = registry();
        registry
            .apply_block(&block(2, 2_000, vec![register]))
            .unwrap();
        let with_leaf = registry.root();
        registry.apply_block(&block(3, 5_000, vec![])).unwrap();
        // The extension dated inside the grace period lands late: the leaf comes back.
        let changes = registry
            .apply_block(&block(4, 5_500, vec![extend.clone()]))
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(registry.root(), with_leaf);
        let membership = registry.membership(&id_commitment).unwrap();
        assert_eq!(membership.state.grace_period_start_timestamp_ms, 7_000);
        assert_eq!(registry.counts.extend, 1);
        // Slashed: removed for good; a later Extend changes nothing and is an inconsistency.
        let slash = RegistryMessage {
            tx_hash: HashType([7; 32]),
            ..RegistryMessage::from(Message::Slash {
                tree_id: tree_id(),
                id_commitment,
                identity_secret: fr_to_bytes_le(&keys.identity_secret()),
            })
        };
        let changes = registry
            .apply_block(&block(5, 6_000, vec![slash, extend]))
            .unwrap();
        assert_eq!(changes, vec![Change::remove(0)]);
        let membership = registry.membership(&id_commitment).unwrap();
        assert_eq!(
            membership.ended,
            Some((
                Ended::Slash,
                Provenance {
                    lez_block_id: 5,
                    lez_tx_hash: HashType([7; 32]),
                }
            ))
        );
        assert_eq!(registry.live().len(), 0);
        assert_eq!(registry.ended().len(), 1);
        assert_eq!(registry.counts.inconsistencies, 1);
        assert_eq!(registry.config().unwrap().total_registrations, 0);
        assert_eq!(registry.config().unwrap().current_total_rate_limit, 0);
        // The commitment registers again as a new membership at the next index.
        let again: RegistryMessage = Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: PAYER,
            now_ms: 7_000,
        }
        .into();
        registry.apply_block(&block(6, 7_000, vec![again])).unwrap();
        assert_eq!(registry.membership(&id_commitment).unwrap().leaf_index(), 1);
        assert_eq!(registry.next_index(), 2);
    }

    #[test]
    fn test_reopen_continues_from_the_file() {
        let dir = std::env::temp_dir().join(format!("zone-registry-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = {
            let mut registry = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
            registry
                .apply_block(&block(
                    1,
                    1_000,
                    vec![initialize().into(), register(1, 1_000), register(2, 5_000)],
                ))
                .unwrap();
            registry.apply_block(&block(2, 4_000, vec![])).unwrap();
            registry.persist().unwrap();
            registry.only().root()
        };
        {
            let registry = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
            assert_eq!(registry.only().root(), root);
            assert_eq!(registry.lez_block_id, 2);
            assert_eq!(registry.only().live().len(), 1);
            assert_eq!(registry.only().expired().len(), 1);
            assert_eq!(registry.only().next_index(), 2);
            assert!(registry.only().proof(1).is_some());
            assert_eq!(registry.only().tree_id(), Some(tree_id()));
            assert_eq!(registry.only().config().unwrap().total_registrations, 2);
        }
        // Another registry's mirror refuses the file.
        assert!(Registry::open(&dir, REGISTRATION, &[AccountId::new([9; 32])]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The proof the mirror serves proves under Zerokit at the program's depth: the path, its
    /// order and the little-endian form fit `RLNMerkleProof`, and the proof's root is the
    /// mirror's.
    #[test]
    fn test_the_proof_proves_under_zerokit() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        let mut registry = registry();
        registry
            .apply_block(&block(
                2,
                2_000,
                vec![
                    Message::Register {
                        tree_id: tree_id(),
                        id_commitment,
                        rate_limit: 100,
                        payer: PAYER,
                        now_ms: 2_000,
                    }
                    .into(),
                ],
            ))
            .unwrap();
        let (_, merkle_proof) = registry.proof(0).unwrap();
        let x = hash_to_field_le(b"signal");
        // The membership tree is at Zerokit's circuit depth (20): the proof proves against the
        // mirror's root as it is.
        assert_eq!(MEMBERSHIP_TREE_DEPTH, rln::prelude::DEFAULT_TREE_DEPTH);
        let witness = RLNWitnessInput::new_single()
            .identity_secret(keys.identity_secret())
            .user_message_limit(Fr::from(100u64))
            .merkle_proof(merkle_proof)
            .x(x)
            .external_nullifier(hash_to_field_le(b"epoch"))
            .message_id(Fr::from(0u64))
            .build()
            .unwrap();
        let rln = RLNBuilder::stateless()
            .graph(default_graph_single().clone())
            .zkey(default_zkey_single().clone())
            .build();
        let (proof, values) = rln.generate_proof(&witness).unwrap();
        assert_eq!(values.root(), fr_from_bytes_le(&registry.root()).unwrap());
        assert!(
            rln.verify_with_roots(&proof, &values, &x, &[values.root()])
                .unwrap()
        );
    }

    /// Corners of the rules: a `Register` before the `Initialize`, a second `Initialize`, a
    /// `Register` of a live commitment, and messages for an unknown commitment are
    /// inconsistencies, counted and skipped; `Erase` on an expired leaf records the cause without
    /// a change; two leaves expiring in one block go in leaf order; `root_at` past the last block
    /// is `None`.
    #[test]
    fn test_registry_corners() {
        let mut registry = Mirror::new(config_account());
        assert!(
            registry
                .apply_block(&block(1, 1_000, vec![register(1, 1_000)]))
                .unwrap()
                .is_empty()
        );
        assert_eq!(registry.counts.inconsistencies, 1);
        assert!(registry.config().is_none());
        registry
            .apply_block(&block(
                2,
                1_000,
                vec![initialize().into(), initialize().into()],
            ))
            .unwrap();
        assert_eq!(registry.counts.inconsistencies, 2);
        let changes = registry
            .apply_block(&block(
                3,
                2_000,
                vec![register(1, 2_000), register(2, 2_000), register(1, 2_000)],
            ))
            .unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(registry.counts.inconsistencies, 3);
        assert_eq!(registry.next_index(), 2);
        let expired = registry.apply_block(&block(4, 5_000, vec![])).unwrap();
        assert_eq!(expired, vec![Change::remove(0), Change::remove(1)]);
        // Erase of already-expired leaf 0: ends the membership without a tree change.
        let erase = RegistryMessage {
            tx_hash: HashType([7; 32]),
            ..RegistryMessage::from(Message::Erase {
                tree_id: tree_id(),
                id_commitment: id(1),
                now_ms: 5_000,
            })
        };
        let none = registry.apply_block(&block(5, 6_000, vec![erase])).unwrap();
        assert!(none.is_empty());
        let membership = registry.membership(&id(1)).unwrap();
        assert_eq!(membership.ended.map(|(e, _)| e), Some(Ended::Erase));
        assert_eq!(
            membership.ended.map(|(_, p)| p.lez_tx_hash),
            Some(HashType([7; 32]))
        );
        assert_eq!(registry.counts.inconsistencies, 3);
        assert_eq!(registry.counts.erase, 1);
        let unknown = vec![
            Message::Extend {
                tree_id: tree_id(),
                id_commitment: id(9),
                payer: PAYER,
                now_ms: 6_000,
            }
            .into(),
            Message::Erase {
                tree_id: tree_id(),
                id_commitment: id(9),
                now_ms: 6_000,
            }
            .into(),
        ];
        assert!(
            registry
                .apply_block(&block(6, 7_000, unknown))
                .unwrap()
                .is_empty()
        );
        assert_eq!(registry.counts.inconsistencies, 5);
        assert!(registry.membership(&id(9)).is_none());
        assert_eq!(registry.root_at(6), Some(*EMPTY_ROOT));
        assert_eq!(
            registry.root_at(3),
            registry.roots_by_block.get(&3).copied()
        );
        assert!(registry.root_at(7).is_none());
        // The config counters: two registered, one erased.
        assert_eq!(registry.config().unwrap().total_registrations, 1);
        assert_eq!(registry.config().unwrap().current_total_rate_limit, 100);
    }

    /// `Register` records its `payer` as the membership's holder, as the program does, and only
    /// the holder's `Extend` is applied: one paid by another account cannot have succeeded under
    /// the program's rules, so it is an inconsistency and the membership stands as it was, its
    /// expired leaf out of the tree.
    #[test]
    fn test_the_payer_is_the_holder_and_an_extend_by_another_is_an_inconsistency() {
        let mut registry = registry();
        let by_other: RegistryMessage = Message::Register {
            tree_id: tree_id(),
            id_commitment: id(2),
            rate_limit: 100,
            payer: OTHER,
            now_ms: 2_000,
        }
        .into();
        registry
            .apply_block(&block(2, 2_000, vec![register(1, 2_000), by_other]))
            .unwrap();
        assert_eq!(registry.membership(&id(1)).unwrap().state.holder, PAYER);
        assert_eq!(registry.membership(&id(2)).unwrap().state.holder, OTHER);
        // Both leaves expire at 5_000; both extensions are dated inside the grace period.
        registry.apply_block(&block(3, 5_000, vec![])).unwrap();
        let unextended = registry.membership(&id(1)).unwrap().clone();
        let extend = |n: u8| -> RegistryMessage {
            Message::Extend {
                tree_id: tree_id(),
                id_commitment: id(n),
                payer: OTHER,
                now_ms: 4_500,
            }
            .into()
        };
        let changes = registry
            .apply_block(&block(4, 5_500, vec![extend(1), extend(2)]))
            .unwrap();
        // `OTHER` holds leaf 1 alone: its leaf goes back, leaf 0 stays out.
        assert_eq!(
            changes,
            vec![Change::insert(
                1,
                registry
                    .membership(&id(2))
                    .unwrap()
                    .rate_commitment
                    .to_vec()
            )]
        );
        assert_eq!(registry.counts.inconsistencies, 1);
        assert_eq!(registry.counts.extend, 1);
        assert_eq!(registry.membership(&id(1)).unwrap(), &unextended);
        assert!(!unextended.in_tree);
        let extended = registry.membership(&id(2)).unwrap();
        assert!(extended.in_tree);
        assert_eq!(extended.state.grace_period_start_timestamp_ms, 7_000);
    }

    /// Block `block_id` with hash `hash` chaining on hash `prev`.
    fn chained(block_id: u64, prev: u8, hash: u8, messages: Vec<RegistryMessage>) -> Block {
        let mut b = block(block_id, 1_000 * block_id, messages);
        b.header.prev_block_hash = HashType([prev; 32]);
        b.header.hash = HashType([hash; 32]);
        b
    }

    /// A `Register` that never expires within the tests' clock.
    fn registered(n: u8) -> RegistryMessage {
        register(n, u64::MAX / 2)
    }

    fn chain() -> LezChain {
        let mut registry = Registry::new(REGISTRATION, &[config_account()]);
        registry
            .apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        LezChain::new(registry)
    }

    #[test]
    fn test_adopted_blocks_replay_on_the_head_and_finality_moves_them_to_the_final_tier() {
        let mut chain = chain();
        let b2 = chained(2, 0, 2, vec![registered(1)]);
        let b3 = chained(3, 2, 3, vec![]);
        assert!(matches!(chain.apply_adopted(&b2).unwrap(), Adopted::Applied(c) if c.len() == 1));
        assert!(matches!(chain.apply_adopted(&b3).unwrap(), Adopted::Applied(c) if c.is_empty()));
        assert!(matches!(
            chain.apply_adopted(&b2).unwrap(),
            Adopted::AlreadyApplied
        ));
        assert_eq!(chain.head().lez_block_id, 3);
        assert_eq!(chain.final_registry().lez_block_id, 1);
        assert_eq!(chain.view().len(), 2);
        assert_eq!(chain.head().only().live().len(), 1);
        // A block that does not chain is refused, the head untouched.
        assert!(matches!(
            chain.apply_adopted(&chained(4, 9, 4, vec![])).unwrap(),
            Adopted::DoesNotChain(BlockIngestError::BrokenChainLink { block_id: 4, .. })
        ));
        // Finality reaches block 2: into the final tier, out of the view, nothing new to the
        // head.
        assert!(matches!(
            chain.apply_finalized(&b2).unwrap(),
            Finalized::Applied {
                new_to_head: false,
                ..
            }
        ));
        assert_eq!(chain.final_registry().lez_block_id, 2);
        assert_eq!(chain.view().len(), 1);
        assert_eq!(
            chain.final_registry().only().root(),
            chain.head().only().root()
        );
        assert!(matches!(
            chain.apply_finalized(&b2).unwrap(),
            Finalized::AlreadyApplied
        ));
        // A gap: block 5 before block 3 and 4 are final. Skipped, as LEZ skips it; the tier
        // stays, and block 3 still applies afterwards.
        assert!(matches!(
            chain.apply_finalized(&chained(5, 4, 5, vec![])).unwrap(),
            Finalized::Skipped(SkipReason::Gap {
                expected: 3,
                got: 5
            })
        ));
        assert_eq!(chain.final_registry().lez_block_id, 2);
    }

    #[test]
    fn test_a_conflict_rebuilds_the_head_from_the_final_tier() {
        let mut chain = chain();
        let b2 = chained(2, 0, 2, vec![registered(1)]);
        chain.apply_adopted(&b2).unwrap();
        chain.apply_finalized(&b2).unwrap();
        let root_2 = chain.head().only().root();
        // Adopted: block 3 registers leaf 1. A reorg replaces it by a block 3 without messages.
        chain
            .apply_adopted(&chained(3, 2, 3, vec![registered(2)]))
            .unwrap();
        assert_eq!(chain.head().only().live().len(), 2);
        let other_3 = chained(3, 2, 7, vec![]);
        let other_4 = chained(4, 7, 8, vec![registered(3)]);
        chain.reset_to_final();
        assert_eq!(chain.head().lez_block_id, 2);
        assert_eq!(
            chain
                .restore_view(&[b2.clone(), other_3, other_4])
                .unwrap()
                .len(),
            2
        );
        assert_eq!(chain.view().len(), 2);
        assert_eq!(chain.head().lez_block_id, 4);
        assert_eq!(chain.head().only().live().len(), 2);
        assert_ne!(chain.head().only().root(), root_2);
        assert_eq!(chain.head().only().root_at(2), Some(root_2));
        // Finality on another hash than the view's first: the view is dropped, the head is
        // the final tier again, and the block counts as new to the head.
        let finalized_3 = chained(3, 2, 9, vec![]);
        assert!(matches!(
            chain.apply_finalized(&finalized_3).unwrap(),
            Finalized::Applied {
                new_to_head: true,
                ..
            }
        ));
        assert!(chain.view().is_empty());
        assert_eq!(chain.head().lez_block_id, 3);
        assert_eq!(chain.head().only().root(), root_2);
        // A finalized block on another parent is skipped, never fatal: the tier stays.
        assert!(matches!(
            chain.apply_finalized(&chained(4, 5, 6, vec![])).unwrap(),
            Finalized::Skipped(SkipReason::OtherParent { .. })
        ));
        assert_eq!(chain.final_registry().lez_block_id, 3);
        // Another block at the final block's id: said, not taken for the one applied. The
        // same block again is known.
        let applied = chain.final_registry().last_block_hash().unwrap();
        assert!(matches!(
            chain.apply_finalized(&chained(3, 2, 5, vec![])).unwrap(),
            Finalized::Skipped(SkipReason::OtherBlockApplied { applied: held }) if held == applied
        ));
        assert!(matches!(
            chain.apply_finalized(&finalized_3).unwrap(),
            Finalized::AlreadyApplied
        ));
    }

    /// The outcome says when the view was dropped by finality, so the owner can drop what it
    /// derived from the adopted blocks.
    #[test]
    fn test_finality_on_another_hash_reports_the_view_dropped() {
        let mut chain = chain();
        let b2 = chained(2, 0, 2, vec![]);
        chain.apply_adopted(&b2).unwrap();
        assert!(matches!(
            chain.apply_finalized(&b2).unwrap(),
            Finalized::Applied {
                new_to_head: false,
                view_dropped: false,
                ..
            }
        ));
        chain
            .apply_adopted(&chained(3, 2, 3, vec![registered(2)]))
            .unwrap();
        assert!(matches!(
            chain.apply_finalized(&chained(3, 2, 9, vec![])).unwrap(),
            Finalized::Applied {
                new_to_head: true,
                view_dropped: true,
                ..
            }
        ));
        assert!(matches!(
            chain.apply_finalized(&chained(4, 9, 4, vec![])).unwrap(),
            Finalized::Applied {
                new_to_head: true,
                view_dropped: false,
                ..
            }
        ));
    }

    /// A persisted view whose first block does not chain on the final tier (another lineage,
    /// or a view older than the tier) restarts empty; one that chains partly stops at the first
    /// block that does not.
    #[test]
    fn test_a_persisted_view_that_does_not_chain_restarts_where_it_breaks() {
        let mut chain = chain();
        chain.apply_finalized(&chained(2, 0, 2, vec![])).unwrap();
        let foreign = chain
            .restore_view(&[chained(3, 7, 8, vec![]), chained(4, 8, 9, vec![])])
            .unwrap();
        assert!(foreign.is_empty());
        assert!(chain.view().is_empty());
        assert_eq!(chain.head().lez_block_id, 2);
        let partly = chain
            .restore_view(&[
                chained(3, 2, 3, vec![registered(1)]),
                chained(4, 9, 4, vec![]),
            ])
            .unwrap();
        assert_eq!(partly.len(), 1);
        assert_eq!((partly[0].0, partly[0].1.len()), (3, 1));
        assert_eq!(chain.view().len(), 1);
        assert_eq!(chain.head().lez_block_id, 3);
    }

    /// An adopted block at or below the final block is known through its hash: the final
    /// block itself must match, an older id is taken on its word, and a fresh chain (no block
    /// yet) takes its first block whatever its id, then refuses an id below it.
    #[test]
    fn test_an_adopted_block_below_the_final_tier_is_known_by_its_hash() {
        let mut fresh = LezChain::new(Registry::new(REGISTRATION, &[config_account()]));
        assert!(matches!(
            fresh.apply_adopted(&chained(11, 0, 11, vec![])).unwrap(),
            Adopted::Applied(_)
        ));
        assert!(matches!(
            fresh.apply_adopted(&chained(5, 4, 5, vec![])).unwrap(),
            Adopted::DoesNotChain(BlockIngestError::UnexpectedBlockId {
                expected: 12,
                got: 5
            })
        ));
        fresh.apply_finalized(&chained(11, 0, 11, vec![])).unwrap();
        assert!(matches!(
            fresh.apply_adopted(&chained(5, 4, 5, vec![])).unwrap(),
            Adopted::AlreadyApplied
        ));
        assert!(matches!(
            fresh.apply_adopted(&chained(11, 0, 11, vec![])).unwrap(),
            Adopted::AlreadyApplied
        ));
        assert!(matches!(
            fresh.apply_adopted(&chained(11, 0, 99, vec![])).unwrap(),
            Adopted::DoesNotChain(_)
        ));
    }

    /// The config's counters follow the program: `Register` adds one and the rate limit,
    /// `Extend` changes neither, `Slash` and `Erase` take both back (the program's `Release`).
    #[test]
    fn test_the_config_counters_follow_register_extend_slash_and_erase() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let slashed = fr_to_bytes_le(&keys.id_commitment());
        let erased = id(2);
        let mut registry = registry();
        let counters = |registry: &Mirror| {
            let c = registry.config().unwrap();
            (c.total_registrations, c.current_total_rate_limit)
        };
        assert_eq!(counters(&registry), (0, 0));
        let register = |id_commitment: [u8; 32], rate_limit: u64| -> RegistryMessage {
            Message::Register {
                tree_id: tree_id(),
                id_commitment,
                rate_limit,
                payer: PAYER,
                now_ms: 2_000,
            }
            .into()
        };
        registry
            .apply_block(&block(
                2,
                2_000,
                vec![register(slashed, 100), register(erased, 200)],
            ))
            .unwrap();
        assert_eq!(counters(&registry), (2, 300));
        let extend: RegistryMessage = Message::Extend {
            tree_id: tree_id(),
            id_commitment: slashed,
            payer: PAYER,
            now_ms: 4_500,
        }
        .into();
        registry
            .apply_block(&block(3, 4_500, vec![extend]))
            .unwrap();
        assert_eq!(counters(&registry), (2, 300));
        let slash: RegistryMessage = Message::Slash {
            tree_id: tree_id(),
            id_commitment: slashed,
            identity_secret: fr_to_bytes_le(&keys.identity_secret()),
        }
        .into();
        registry.apply_block(&block(4, 4_600, vec![slash])).unwrap();
        assert_eq!(counters(&registry), (1, 200));
        // The secret the `Slash` revealed is kept, for the roots from before block 4.
        assert_eq!(
            registry.membership(&slashed).unwrap().identity_secret,
            Some(fr_to_bytes_le(&keys.identity_secret()))
        );
        assert_eq!(registry.slashed_after(3).len(), 1);
        assert!(registry.slashed_after(4).is_empty());
        assert_eq!(registry.membership(&erased).unwrap().state.holder, PAYER);
        // Leaf 1 expires at 5_000; the Erase lands after.
        let erase: RegistryMessage = Message::Erase {
            tree_id: tree_id(),
            id_commitment: erased,
            now_ms: 5_000,
        }
        .into();
        let changes = registry.apply_block(&block(5, 5_500, vec![erase])).unwrap();
        assert_eq!(changes, vec![Change::remove(1)]);
        assert_eq!(counters(&registry), (0, 0));
        assert_eq!(registry.config().unwrap().next_index, 2);
        assert_eq!(registry.counts.inconsistencies, 0);
    }

    /// A block dated before the previous one is applied all the same, and counted once for
    /// the Zone, whatever registries it carries.
    #[test]
    fn test_a_clock_regression_is_applied_and_counted() {
        let mut registry = Registry::new(REGISTRATION, &[config_account()]);
        registry
            .apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        registry.apply_block(&block(2, 5_500, vec![])).unwrap();
        assert_eq!(registry.counts.clock_regressions, 0);
        registry.apply_block(&block(3, 5_400, vec![])).unwrap();
        assert_eq!(registry.counts.clock_regressions, 1);
        assert_eq!(registry.lez_timestamp_ms, 5_400);
        assert_eq!(registry.lez_block_id, 3);
    }

    /// A `Slash` removes the commitment's own leaf and leaves other live memberships untouched.
    #[test]
    fn test_slash_removes_the_commitments_leaf_and_keeps_others() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        let mut registry = registry();
        registry
            .apply_block(&block(
                2,
                2_000,
                vec![registered(1), register_of(id_commitment)],
            ))
            .unwrap();
        let slash: RegistryMessage = Message::Slash {
            tree_id: tree_id(),
            id_commitment,
            identity_secret: fr_to_bytes_le(&keys.identity_secret()),
        }
        .into();
        let changes = registry.apply_block(&block(3, 3_000, vec![slash])).unwrap();
        assert_eq!(changes, vec![Change::remove(1)]);
        assert_eq!(registry.counts.inconsistencies, 0);
        assert_eq!(registry.counts.slash, 1);
        let membership = registry.membership(&id_commitment).unwrap();
        assert_eq!(membership.ended.map(|(e, _)| e), Some(Ended::Slash));
        assert!(!membership.in_tree);
        // Slashed inside its active period: ended, not active.
        assert_eq!(membership.status(3_000), Status::Ended);
        assert_eq!(
            registry.membership(&id(1)).unwrap().status(3_000),
            Status::Active
        );
        assert!(registry.membership(&id(1)).unwrap().in_tree);
    }

    /// The expiry step removes a leaf at the first block whose timestamp reaches
    /// `grace_period_start + grace_period`, not before, and in leaf order when several expire
    /// at once; the membership is expired, not over, and the config counters stand.
    #[test]
    fn test_the_expiry_step_removes_the_leaf_at_the_first_block_reaching_the_grace_end() {
        let mut registry = registry();
        // Dated 2_000 and 2_500: grace starts at 4_000 / 4_500, ends at 5_000 / 5_500.
        registry
            .apply_block(&block(
                2,
                2_500,
                vec![register(1, 2_000), register(2, 2_500)],
            ))
            .unwrap();
        let both = registry.root();
        assert!(
            registry
                .apply_block(&block(3, 4_999, vec![]))
                .unwrap()
                .is_empty()
        );
        assert_eq!(registry.root(), both);
        assert_eq!(
            registry.membership(&id(1)).unwrap().status(4_999),
            Status::GracePeriod
        );
        let changes = registry.apply_block(&block(4, 5_000, vec![])).unwrap();
        assert_eq!(changes, vec![Change::remove(0)]);
        assert_eq!(registry.root_at(4), Some(registry.root()));
        let first = registry.membership(&id(1)).unwrap();
        assert!(!first.in_tree && !first.is_ended());
        assert_eq!(first.status(5_000), Status::Expired);
        assert!(registry.membership(&id(2)).unwrap().in_tree);
        assert_eq!(registry.expired().len(), 1);
        assert_eq!(registry.live().len(), 1);
        // The second follows at its own grace end; the root is the empty tree again.
        let changes = registry.apply_block(&block(5, 5_500, vec![])).unwrap();
        assert_eq!(changes, vec![Change::remove(1)]);
        assert_eq!(registry.root(), *EMPTY_ROOT);
        assert_eq!(registry.expired().len(), 2);
        assert_eq!(registry.config().unwrap().total_registrations, 2);
        assert_eq!(registry.config().unwrap().current_total_rate_limit, 200);
        assert_eq!(registry.counts.inconsistencies, 0);
    }

    /// `registry.json` round-trips the mirror: opened after `persist`, it has the same root,
    /// `next_index`, memberships (live, expired and ended) and `ConfigState` counters.
    #[test]
    fn test_registry_json_round_trips_the_mirror() {
        let dir =
            std::env::temp_dir().join(format!("zone-registry-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let slashed = fr_to_bytes_le(&keys.id_commitment());
        let (root, memberships, config, counts) = {
            let mut registry = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
            registry
                .apply_block(&block(
                    1,
                    1_000,
                    vec![
                        initialize().into(),
                        register(1, 1_000),
                        register(2, 9_000),
                        register_of(slashed),
                    ],
                ))
                .unwrap();
            let slash: RegistryMessage = Message::Slash {
                tree_id: tree_id(),
                id_commitment: slashed,
                identity_secret: fr_to_bytes_le(&keys.identity_secret()),
            }
            .into();
            // Block 2 at 4_000 expires leaf 0 and slashes leaf 2; leaf 1 stays live.
            registry.apply_block(&block(2, 4_000, vec![slash])).unwrap();
            registry.persist().unwrap();
            let memberships: Vec<_> = [id(1), id(2), slashed]
                .iter()
                .map(|id| registry.only().membership(id).cloned())
                .collect();
            (
                registry.only().root(),
                memberships,
                registry.only().config().cloned(),
                registry.only().counts,
            )
        };
        let registry = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
        assert_eq!(registry.only().root(), root);
        assert_eq!(registry.only().next_index(), 3);
        assert_eq!(registry.lez_block_id, 2);
        assert_eq!(registry.lez_timestamp_ms, 4_000);
        assert_eq!(
            [id(1), id(2), slashed]
                .iter()
                .map(|id| registry.only().membership(id).cloned())
                .collect::<Vec<_>>(),
            memberships
        );
        assert_eq!(registry.only().config().cloned(), config);
        assert_eq!(registry.only().counts, counts);
        assert_eq!(registry.only().live().len(), 1);
        assert_eq!(registry.only().expired().len(), 1);
        assert_eq!(registry.only().ended().len(), 1);
        assert_eq!(
            registry.only().leaves().keys().copied().collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            registry.only().root_at(1),
            registry.only().roots_by_block.get(&1).copied()
        );
        assert!(registry.only().proof(1).is_some());
        // Every holder comes back with the rest.
        assert!([id(1), id(2), slashed].iter().all(|id| {
            registry
                .only()
                .membership(id)
                .is_some_and(|m| m.state.holder == PAYER)
        }));
        // `registry.json` records `tree_depth` and refuses a mismatched or missing (legacy) depth.
        let path = dir.join(REGISTRY_FILE);
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["tree_depth"], MEMBERSHIP_TREE_DEPTH);
        raw["tree_depth"] = serde_json::json!(MEMBERSHIP_TREE_DEPTH - 1);
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(Registry::open(&dir, REGISTRATION, &[config_account()]).is_err());
        raw.as_object_mut().unwrap().remove("tree_depth");
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(Registry::open(&dir, REGISTRATION, &[config_account()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `Slash` whose identity secret does not hash to the commitment is an inconsistency:
    /// nothing changes, the leaf stays, the membership is not over.
    #[test]
    fn test_a_slash_with_a_wrong_identity_secret_is_an_inconsistency() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        let mut registry = registry();
        registry
            .apply_block(&block(2, 2_000, vec![register_of(id_commitment)]))
            .unwrap();
        let root = registry.root();
        let wrong: RegistryMessage = Message::Slash {
            tree_id: tree_id(),
            id_commitment,
            identity_secret: fr_to_bytes_le(&Fr::from(3u64)),
        }
        .into();
        let changes = registry.apply_block(&block(3, 3_000, vec![wrong])).unwrap();
        assert!(changes.is_empty());
        assert_eq!(registry.root(), root);
        assert_eq!(registry.counts.inconsistencies, 1);
        assert_eq!(registry.counts.slash, 0);
        let membership = registry.membership(&id_commitment).unwrap();
        assert!(membership.in_tree && !membership.is_ended());
        assert_eq!(registry.config().unwrap().total_registrations, 1);
    }

    /// `REGISTRY_ID` is CAIP-10 `logos:<reference>:<64 hex>`: the reference is lower-cased,
    /// `0x` is accepted, the canonical form re-emits lowercase hex; another namespace, a
    /// missing part or a bad reference is refused.
    #[test]
    fn test_registry_id_parses_its_canonical_form() {
        let hex_id = "E72240617CDEFC92C4F7EC302BBC0127E74EA426EC5680FCEA4BA3058071C834";
        let parsed = RegistryId::parse(&format!(" logos:Testnet:0x{hex_id} ")).unwrap();
        assert_eq!(
            parsed.canonical(),
            format!("logos:testnet:{}", hex_id.to_ascii_lowercase())
        );
        assert_eq!(
            parsed.config(),
            AccountId::new(parse_32(hex_id, "x").unwrap())
        );
        assert_eq!(
            RegistryId::parse(&parsed.canonical()).unwrap().config(),
            parsed.config()
        );
        assert!(RegistryId::parse(&format!("eip155:testnet:{hex_id}")).is_err());
        assert!(RegistryId::parse("logos:testnet").is_err());
        assert!(RegistryId::parse(&format!("logos::{hex_id}")).is_err());
        assert!(RegistryId::parse(&format!("logos:a.b:{hex_id}")).is_err());
        assert!(RegistryId::parse(&format!("logos:testnet:{}", &hex_id[..62])).is_err());
    }

    /// The membership tree holds `LEAF_CAPACITY` (`2^20`) lifetime registrations: the final slot
    /// (`LEAF_CAPACITY - 1`) registers and proves, and the one past that is an inconsistency (the
    /// program refuses it), leaving the leaf set and `next_index` unchanged.
    #[test]
    fn test_a_register_past_the_trees_capacity_is_an_inconsistency() {
        let mut registry = registry();
        registry.config.as_mut().unwrap().next_index = LEAF_CAPACITY - 1;
        let last = register_of(fr_to_bytes_le(&Fr::from(LEAF_CAPACITY)));
        let changes = registry.apply_block(&block(2, 2_000, vec![last])).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(registry.next_index(), LEAF_CAPACITY);
        assert_eq!(registry.config().unwrap().total_registrations, 1);
        let (_, proof) = registry.proof(LEAF_CAPACITY - 1).unwrap();
        assert_eq!(proof.path_elements().len(), MEMBERSHIP_TREE_DEPTH);
        let root = registry.root();
        let one_more = register_of(fr_to_bytes_le(&Fr::from(LEAF_CAPACITY + 1)));
        let changes = registry
            .apply_block(&block(3, 2_500, vec![one_more]))
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(registry.root(), root);
        assert_eq!(registry.next_index(), LEAF_CAPACITY);
        assert_eq!(registry.counts.inconsistencies, 1);
        assert_eq!(registry.config().unwrap().total_registrations, 1);
    }
    /// Mirrors of the tests' two registries, both initialized in block 1.
    fn two() -> Registry {
        let mut registry = Registry::new(REGISTRATION, &[config_account(), mix_config_account()]);
        registry
            .apply_block(&block(
                1,
                1_000,
                vec![initialize().into(), of_mix(mix_initialize())],
            ))
            .unwrap();
        registry
    }

    /// One LEZ block, two registries: each mirror applies its own messages and no other, every
    /// change names its registry's tree, and each tree has its own root at every block.
    #[test]
    fn test_each_mirror_applies_its_own_messages_and_a_change_names_its_tree() {
        let mut registry = two();
        let empty = BTreeMap::from([(tree_id(), *EMPTY_ROOT), (mix_tree_id(), *EMPTY_ROOT)]);
        assert_eq!(registry.roots_at(1).unwrap(), empty);
        let changes = registry
            .apply_block(&block(
                2,
                1_500,
                vec![registered(1), of_mix(mix_register(7)), registered(2)],
            ))
            .unwrap();
        // Per registry in the order configured, in derivation-rule order within one.
        assert_eq!(
            changes.iter().map(|c| c.tree_id).collect::<Vec<_>>(),
            vec![tree_id(), tree_id(), mix_tree_id()]
        );
        let relay = registry.mirror(&config_account()).unwrap();
        let mix = registry.mirror_of_tree(&mix_tree_id()).unwrap();
        assert_eq!((relay.next_index(), mix.next_index()), (2, 1));
        assert_eq!((relay.counts.register, mix.counts.register), (2, 1));
        assert_ne!(relay.root(), mix.root());
        // Leaf 0 is another membership in each registry.
        assert_eq!(relay.membership_at(0).unwrap().0, id(1));
        assert_eq!(mix.membership_at(0).unwrap().0, id(7));
        assert!(relay.membership(&id(7)).is_none());
        assert!(mix.membership(&id(1)).is_none());
        assert_eq!(mix.membership(&id(7)).unwrap().state.rate_limit, 50);
        let at_2 = registry.roots_at(2).unwrap();
        assert_eq!(at_2[&tree_id()], relay.root());
        assert_eq!(at_2[&mix_tree_id()], mix.root());
        assert_eq!(registry.roots_at(1).unwrap(), empty);
        assert!(registry.roots_at(3).is_none());
        let leaves = registry.leaves();
        assert_eq!(
            (leaves[&tree_id()].len(), leaves[&mix_tree_id()].len()),
            (2, 1)
        );
        // A block that touches one registry leaves the other's root where it was.
        let changes = registry
            .apply_block(&block(3, 1_600, vec![of_mix(mix_register(8))]))
            .unwrap();
        assert_eq!(
            changes,
            vec![TreeChange {
                tree_id: mix_tree_id(),
                change: Change::insert(
                    1,
                    fr_to_bytes_le(&rate_commitment(&id(8), 50).unwrap()).to_vec()
                ),
            }]
        );
        let at_3 = registry.roots_at(3).unwrap();
        assert_eq!(at_3[&tree_id()], at_2[&tree_id()]);
        assert_ne!(at_3[&mix_tree_id()], at_2[&mix_tree_id()]);
        assert_eq!(registry.lez_block_id, 3);
        assert_eq!(registry.lez_timestamp_ms, 1_600);
        // Every mirror is at the same block, changed or not.
        assert!(registry.mirrors().iter().all(|m| m.lez_block_id == 3));
    }

    /// What a block counts whatever registry it is about (the decoder's inconsistencies, the
    /// reverted transactions) is counted once for the Zone; what a registry's rules refuse is
    /// counted by that registry.
    #[test]
    fn test_what_a_block_counts_is_counted_once_for_the_zone() {
        let mut registry = two();
        let mut counted = block(2, 1_500, vec![registered(1)]);
        counted.inconsistencies = 2;
        counted.reverted = 3;
        registry.apply_block(&counted).unwrap();
        assert_eq!(
            (registry.counts.inconsistencies, registry.counts.reverted),
            (2, 3)
        );
        assert!(
            registry
                .mirrors()
                .iter()
                .all(|m| m.counts.inconsistencies == 0 && m.counts.reverted == 0)
        );
        // A second `Initialize` of one registry is that registry's inconsistency.
        registry
            .apply_block(&block(3, 1_600, vec![of_mix(mix_initialize())]))
            .unwrap();
        assert_eq!(
            registry
                .mirror(&mix_config_account())
                .unwrap()
                .counts
                .inconsistencies,
            1
        );
        assert_eq!(
            registry
                .mirror(&config_account())
                .unwrap()
                .counts
                .inconsistencies,
            0
        );
        assert_eq!(registry.counts.inconsistencies, 2);
    }

    /// A registry of the Zone whose `Initialize` was not read yet has no tree: it is in no
    /// root map, a message for it is its inconsistency, and it joins once initialized.
    #[test]
    fn test_a_registry_not_initialized_yet_has_no_tree() {
        let mut registry = Registry::new(REGISTRATION, &[config_account(), mix_config_account()]);
        registry
            .apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        assert_eq!(
            registry
                .roots_at(1)
                .unwrap()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![tree_id()]
        );
        assert!(registry.mirror_of_tree(&mix_tree_id()).is_none());
        assert!(registry.mirror(&mix_config_account()).is_some());
        assert!(registry.mirror(&AccountId::new([9; 32])).is_none());
        let changes = registry
            .apply_block(&block(2, 1_100, vec![of_mix(mix_register(7))]))
            .unwrap();
        assert!(changes.is_empty());
        assert_eq!(
            registry
                .mirror(&mix_config_account())
                .unwrap()
                .counts
                .inconsistencies,
            1
        );
        registry
            .apply_block(&block(3, 1_200, vec![of_mix(mix_initialize())]))
            .unwrap();
        assert_eq!(registry.roots_at(3).unwrap().len(), 2);
        // The registry's tree was empty at every block before its `Initialize` too.
        assert_eq!(registry.roots_at(2).unwrap()[&mix_tree_id()], *EMPTY_ROOT);
        assert!(registry.mirror_of_tree(&mix_tree_id()).is_some());
    }

    /// `registry.json` holds every mirror of the Zone and comes back whatever order the set is
    /// given in; a subset, a superset or another program is another Zone and is refused.
    #[test]
    fn test_registry_json_holds_every_mirror_and_refuses_another_set() {
        let dir = std::env::temp_dir().join(format!("zone-registry-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let both = [config_account(), mix_config_account()];
        let (roots, counts) = {
            let mut registry = Registry::open(&dir, REGISTRATION, &both).unwrap();
            let mut first = block(
                1,
                1_000,
                vec![
                    initialize().into(),
                    of_mix(mix_initialize()),
                    registered(1),
                    of_mix(mix_register(7)),
                ],
            );
            first.reverted = 4;
            registry.apply_block(&first).unwrap();
            registry.persist().unwrap();
            (registry.roots_at(1).unwrap(), registry.counts)
        };
        assert_eq!(roots.len(), 2);
        let registry = Registry::open(&dir, REGISTRATION, &[both[1], both[0]]).unwrap();
        assert_eq!(registry.roots_at(1).unwrap(), roots);
        assert_eq!(registry.counts, counts);
        assert_eq!(registry.counts.reverted, 4);
        assert_eq!(
            (registry.lez_block_id, registry.lez_timestamp_ms),
            (1, 1_000)
        );
        let mix = registry.mirror(&mix_config_account()).unwrap();
        assert_eq!((mix.next_index(), mix.tree_id()), (1, Some(mix_tree_id())));
        assert_eq!(mix.membership(&id(7)).unwrap().state.holder, [4; 32]);
        assert_eq!(registry.mirror(&config_account()).unwrap().live().len(), 1);
        // One file, every registry in it.
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(REGISTRY_FILE)).unwrap()).unwrap();
        assert_eq!(raw["registries"].as_array().unwrap().len(), 2);
        assert_eq!(raw["tree_depth"], MEMBERSHIP_TREE_DEPTH);
        assert!(Registry::open(&dir, REGISTRATION, &[config_account()]).is_err());
        assert!(Registry::open(&dir, REGISTRATION, &[mix_config_account()]).is_err());
        assert!(
            Registry::open(
                &dir,
                REGISTRATION,
                &[both[0], both[1], AccountId::new([9; 32])]
            )
            .is_err()
        );
        assert!(Registry::open(&dir, AccountId::new([2; 32]), &both).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The two tiers follow both registries: an adopted block changes the head's trees, a
    /// reorg takes them back to the final ones, and finality moves both mirrors together.
    #[test]
    fn test_the_two_tiers_follow_every_registry() {
        let mut chain = LezChain::new(two());
        let adopted = chained(2, 0, 2, vec![registered(1), of_mix(mix_register(7))]);
        let Adopted::Applied(changes) = chain.apply_adopted(&adopted).unwrap() else {
            panic!("the block chains on the head");
        };
        assert_eq!(
            changes.iter().map(|c| c.tree_id).collect::<Vec<_>>(),
            vec![tree_id(), mix_tree_id()]
        );
        assert_eq!(chain.head().roots_at(2).unwrap().len(), 2);
        assert!(chain.final_registry().roots_at(2).is_none());
        chain.reset_to_final();
        assert_eq!(chain.head().lez_block_id, 1);
        assert_eq!(chain.head().leaves()[&mix_tree_id()].len(), 0);
        let Finalized::Applied { changes, .. } = chain.apply_finalized(&adopted).unwrap() else {
            panic!("the block chains on the final tier");
        };
        assert_eq!(changes.len(), 2);
        assert_eq!(chain.final_registry().roots_at(2), chain.head().roots_at(2));
        assert_eq!(chain.final_registry().leaves()[&mix_tree_id()].len(), 1);
    }

    /// `REGISTRY_ID` names the registries of the channel: one or several, blanks skipped, the
    /// order kept, no registry twice (whatever the case or the reference it is written with),
    /// at least one.
    #[test]
    fn test_registry_id_names_one_or_several_registries() {
        let id = |byte: u8| format!("logos:testnet:{}", hex::encode([byte; 32]));
        let one = RegistryId::parse_set(&[id(1)]).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].config(), AccountId::new([1; 32]));
        assert_eq!(one[0].canonical(), id(1));
        let two = RegistryId::parse_set(&[format!(" {} ", id(2)), String::new(), id(1)]).unwrap();
        assert_eq!(
            two.iter().map(RegistryId::config).collect::<Vec<_>>(),
            vec![AccountId::new([2; 32]), AccountId::new([1; 32])]
        );
        assert!(RegistryId::parse_set(&[id(1), id(1)]).is_err());
        assert!(
            RegistryId::parse_set(&[id(1), id(1).to_uppercase().replace("LOGOS", "logos")])
                .is_err()
        );
        assert!(
            RegistryId::parse_set(&[id(1), format!("logos:other:{}", hex::encode([1; 32]))])
                .is_err()
        );
        assert!(RegistryId::parse_set::<String>(&[]).is_err());
        assert!(RegistryId::parse_set(&["", "  "]).is_err());
        assert!(RegistryId::parse_set(&[id(1), "logos:testnet:abcd".into()]).is_err());
        assert!(
            RegistryId::parse_set(&["eip155:testnet:".to_string() + &"01".repeat(32)]).is_err()
        );
    }

    /// The mirror takes no more than the program would: a `Register` outside the registry's
    /// rate bounds, over its total, or of the zero commitment, and an `Initialize` the program
    /// asserts against, are inconsistencies. A block LEZ accepted never carries one; a block
    /// LEZ skips (which the zone cannot tell apart) may state anything.
    #[test]
    fn test_the_mirror_applies_the_programs_bounds() {
        let rated = |n: u8, rate_limit: u64| -> RegistryMessage {
            Message::Register {
                tree_id: tree_id(),
                id_commitment: id(n),
                rate_limit,
                payer: PAYER,
                now_ms: 2_000,
            }
            .into()
        };
        // The tests' registry takes rates 1..=1000 under a total of 1_000_000.
        let mut registry = registry();
        let root = registry.root();
        let refused = vec![rated(1, 0), rated(2, 1_001), rated(0, 100)];
        assert!(
            registry
                .apply_block(&block(2, 2_000, refused))
                .unwrap()
                .is_empty()
        );
        assert_eq!(registry.counts.inconsistencies, 3);
        assert_eq!((registry.root(), registry.next_index()), (root, 0));
        // The bounds themselves are taken.
        let taken = vec![rated(1, 1), rated(2, 1_000)];
        assert_eq!(
            registry.apply_block(&block(3, 2_000, taken)).unwrap().len(),
            2
        );
        assert_eq!(registry.config().unwrap().current_total_rate_limit, 1_001);
        // The total: 100 more units do not fit under it, 99 do.
        registry.config.as_mut().unwrap().current_total_rate_limit = 1_000_000 - 99;
        assert!(
            registry
                .apply_block(&block(4, 2_000, vec![rated(3, 100)]))
                .unwrap()
                .is_empty()
        );
        assert_eq!(registry.counts.inconsistencies, 4);
        assert_eq!(
            registry
                .apply_block(&block(5, 2_000, vec![rated(3, 99)]))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            registry.config().unwrap().current_total_rate_limit,
            1_000_000
        );

        // An `Initialize` the program asserts against leaves the registry without a config.
        let with = |change: fn(&mut Message)| -> RegistryMessage {
            let mut message = initialize();
            change(&mut message);
            message.into()
        };
        let refused: Vec<RegistryMessage> = vec![
            with(|m| {
                if let Message::Initialize { min_rate_limit, .. } = m {
                    *min_rate_limit = 0;
                }
            }),
            with(|m| {
                if let Message::Initialize { max_rate_limit, .. } = m {
                    *max_rate_limit = 0;
                }
            }),
            with(|m| {
                if let Message::Initialize {
                    max_total_rate_limit,
                    ..
                } = m
                {
                    *max_total_rate_limit = 0;
                }
            }),
            with(|m| {
                if let Message::Initialize {
                    active_duration_for_new_memberships_sec,
                    ..
                } = m
                {
                    *active_duration_for_new_memberships_sec = 0;
                }
            }),
        ];
        let mut fresh = Mirror::new(config_account());
        fresh.apply_block(&block(1, 1_000, refused)).unwrap();
        assert_eq!(fresh.counts.inconsistencies, 4);
        assert!(fresh.config().is_none());
        fresh
            .apply_block(&block(2, 1_000, vec![initialize().into()]))
            .unwrap();
        assert!(fresh.config().is_some());
    }

    /// The membership at a leaf index is found by the index (not by a scan): a commitment
    /// registered again after its end holds its newest membership only, at the new leaf.
    #[test]
    fn test_the_membership_at_a_leaf_follows_a_registration_after_an_end() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id_commitment = fr_to_bytes_le(&keys.id_commitment());
        let slash: RegistryMessage = Message::Slash {
            tree_id: tree_id(),
            id_commitment,
            identity_secret: fr_to_bytes_le(&keys.identity_secret()),
        }
        .into();
        let mut registry = registry();
        registry
            .apply_block(&block(
                2,
                2_000,
                vec![registered(1), register_of(id_commitment)],
            ))
            .unwrap();
        assert_eq!(registry.membership_at(0).map(|(id, _)| id), Some(id(1)));
        assert_eq!(
            registry.membership_at(1).map(|(id, _)| id),
            Some(id_commitment)
        );
        assert!(registry.membership_at(2).is_none());
        registry
            .apply_block(&block(3, 2_000, vec![slash, register_of(id_commitment)]))
            .unwrap();
        // The slashed membership's record is the new one's now: leaf 1 names nobody.
        assert!(registry.membership_at(1).is_none());
        let (found, membership) = registry.membership_at(2).unwrap();
        assert_eq!((found, membership.leaf_index()), (id_commitment, 2));
        assert!(!membership.is_ended());
        // The same after a reopen from the stored state.
        let mut reopened = Mirror::new(config_account());
        reopened.restore(registry.state()).unwrap();
        assert!(reopened.membership_at(1).is_none());
        assert_eq!(
            reopened.membership_at(2).map(|(id, _)| id),
            Some(id_commitment)
        );
        assert_eq!(reopened.membership_at(0).map(|(id, _)| id), Some(id(1)));
    }

    /// `root_timestamps_by_block` records only blocks that changed the tree, persists across
    /// `registry.json` save/open, loads pre-upgrade files without the field cleanly, and
    /// records regressed timestamps faithfully.
    #[test]
    fn test_root_timestamps_persist_load_legacy_and_handle_clock_regression() {
        let dir = std::env::temp_dir().join(format!(
            "rln-zone-root-ts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut reg = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
        // Block 1: Initialize (no tree change).
        reg.apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        assert_eq!(reg.only().root_timestamp_at(1), Ok(0));
        assert_eq!(
            reg.only().root_timestamp_at(2),
            Err(RootTimestampError::HeadBehind)
        );
        assert!(reg.only().root_timestamps_by_block.is_empty());

        // Block 2: Register -> tree changes at t=2_000.
        reg.apply_block(&block(2, 2_000, vec![registered(1)]))
            .unwrap();
        // Block 3: empty block at t=3_000 -> not added to root_timestamps_by_block.
        reg.apply_block(&block(3, 3_000, vec![])).unwrap();
        // Block 4: clock regression (t=2_500 < 3_000) with Register -> recorded at 2_500.
        reg.apply_block(&block(4, 2_500, vec![registered(2)]))
            .unwrap();
        assert_eq!(reg.counts.clock_regressions, 1);
        assert_eq!(reg.only().root_timestamps_by_block.len(), 2);
        assert_eq!(reg.only().root_timestamp_at(1), Ok(0));
        assert_eq!(reg.only().root_timestamp_at(2), Ok(2_000));
        assert_eq!(reg.only().root_timestamp_at(3), Ok(2_000));
        assert_eq!(reg.only().root_timestamp_at(4), Ok(2_500));
        assert_eq!(
            reg.only().root_timestamp_at(5),
            Err(RootTimestampError::HeadBehind)
        );

        // Persist and reopen: timestamps survive intact.
        reg.persist().unwrap();
        let reopened = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
        assert_eq!(reopened.only().root_timestamp_at(1), Ok(0));
        assert_eq!(reopened.only().root_timestamp_at(2), Ok(2_000));
        assert_eq!(reopened.only().root_timestamp_at(3), Ok(2_000));
        assert_eq!(reopened.only().root_timestamp_at(4), Ok(2_500));

        // Simulate a pre-upgrade `registry.json` lacking `root_timestamps_by_block`.
        let path = dir.join(REGISTRY_FILE);
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        json["registries"][0]
            .as_object_mut()
            .unwrap()
            .remove("root_timestamps_by_block");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();

        let legacy = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
        assert_eq!(legacy.only().root_timestamp_at(1), Ok(0));
        assert_eq!(
            legacy.only().root_timestamp_at(2),
            Err(RootTimestampError::TimestampsUnindexed)
        );
        assert_eq!(
            legacy.only().root_timestamp_at(4),
            Err(RootTimestampError::TimestampsUnindexed)
        );

        // Dropping `registry.json` (as `REBUILD_TREE=true` does) and replaying backfills them.
        fs::remove_file(&path).unwrap();
        let mut rebuilt = Registry::open(&dir, REGISTRATION, &[config_account()]).unwrap();
        rebuilt
            .apply_block(&block(1, 1_000, vec![initialize().into()]))
            .unwrap();
        rebuilt
            .apply_block(&block(2, 2_000, vec![registered(1)]))
            .unwrap();
        rebuilt.apply_block(&block(3, 3_000, vec![])).unwrap();
        rebuilt
            .apply_block(&block(4, 2_500, vec![registered(2)]))
            .unwrap();
        assert_eq!(rebuilt.only().root_timestamp_at(2), Ok(2_000));
        assert_eq!(rebuilt.only().root_timestamp_at(4), Ok(2_500));

        let _ = fs::remove_dir_all(&dir);
    }
}
