//! The LEZ channel adapter: the zone reads LEZ blocks from LEZ's own channel on Bedrock through
//! the Zone SDK and nothing else. An inscription's payload is LEZ's borsh `Block` (its `common`
//! crate), checked against its header hash. The registration program's messages are read from
//! two places of every successful transaction: the root call (`LeeTransaction::public_call` for
//! a public one, `ProvenExecution.public_root` for a private one) and every
//! `BoundaryStep::PrivateToPublic` delivery of a private one. A reverted transaction
//! (`BlockBody::is_reverted`, receipt `success == false`) changed nothing and is skipped. The
//! registries of the Zone are told apart by their config PDA: a message is ours when the config
//! PDA of its `tree_id` is one of the configured ones, and it carries that PDA from then on.

use anyhow::{Context as _, Result, bail};
use common::{
    HashType,
    block::{Block as LezBlock, BlockHeader},
    transaction::LeeTransaction,
};
use lb_core::mantle::ops::channel::ChannelId;
use lb_zone_sdk::sequencer::{
    ChannelUpdate, FinalizedOp, FinalizedTx, InscriptionInfo, SequencerCheckpoint,
};
use lee::{AccountId, Actor, BoundaryStep};
use lee_core::program::PdaSeed;
use rln_layouts::{Message, config_seed, membership_seed, owner_tree_id};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use crate::{http::Shared, publish::inscriptions_of, registry::short};

/// One message of the registration program with the LEZ transaction that carried it, the
/// registry it is for (its config PDA, one of the Zone's) and the actor it was sent to
/// (`RootCall.to`, `MessageEnvelope.to`: the registry owner's account for an `Initialize`,
/// whose tree id is the owner's under the label; the config or a membership PDA otherwise).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryMessage {
    pub tx_hash: HashType,
    pub registry: AccountId,
    pub to: Actor,
    pub message: Message,
}

impl RegistryMessage {
    /// For logs: `Register(id ab12cd34.., tx 0123abcd..)`.
    pub fn describe(&self) -> String {
        format!(
            "{}({}tx {})",
            variant_name(&self.message),
            id_commitment_of(&self.message)
                .map(|id| format!("id {}, ", short(id)))
                .unwrap_or_default(),
            short(&self.tx_hash.0)
        )
    }
}

/// A message of the tests' registry without its transaction: the hash is zero, the receiver
/// the actor the program expects.
#[cfg(test)]
impl From<Message> for RegistryMessage {
    fn from(message: Message) -> Self {
        Self {
            tx_hash: HashType([0; 32]),
            registry: test_blocks::config_account(),
            to: test_blocks::receiver(&message),
            message,
        }
    }
}

/// The program's own name of a message.
pub fn variant_name(message: &Message) -> &'static str {
    match message {
        Message::Initialize { .. } => "Initialize",
        Message::Register { .. } => "Register",
        Message::Slash { .. } => "Slash",
        Message::Extend { .. } => "Extend",
        Message::Erase { .. } => "Erase",
        Message::InitMembership { .. } => "InitMembership",
        Message::Release { .. } => "Release",
        Message::ChargeRenewal { .. } => "ChargeRenewal",
    }
}

/// The identity commitment a message is about, when it is about one.
pub fn id_commitment_of(message: &Message) -> Option<&[u8; 32]> {
    match message {
        Message::Register { id_commitment, .. }
        | Message::Slash { id_commitment, .. }
        | Message::Extend { id_commitment, .. }
        | Message::Erase { id_commitment, .. }
        | Message::Release { id_commitment, .. }
        | Message::ChargeRenewal { id_commitment, .. } => Some(id_commitment),
        Message::InitMembership { state, .. } => Some(&state.id_commitment),
        Message::Initialize { .. } => None,
    }
}

/// The messages of a block for one log line.
pub fn describe_messages(messages: &[RegistryMessage]) -> String {
    messages
        .iter()
        .map(RegistryMessage::describe)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A LEZ block as the zone keeps it: LEZ's own header (id, hashes, the LEZ clock in ms), the
/// messages of the Zone's registries in its successful transactions, in transaction order, how many
/// inconsistencies the decoder met in it (counted, never fatal) and how many transactions to
/// the registration program its receipts say were reverted.
#[derive(Debug, Clone)]
pub struct Block {
    pub header: BlockHeader,
    pub messages: Vec<RegistryMessage>,
    pub inconsistencies: u64,
    pub reverted: u64,
}

impl Block {
    pub fn block_id(&self) -> u64 {
        self.header.block_id
    }

    pub fn prev_block_hash(&self) -> [u8; 32] {
        self.header.prev_block_hash.0
    }

    pub fn hash(&self) -> [u8; 32] {
        self.header.hash.0
    }

    pub fn timestamp_ms(&self) -> u64 {
        self.header.timestamp
    }

    pub fn to_stored(&self) -> StoredBlock {
        StoredBlock {
            block_id: self.block_id(),
            prev_block_hash: self.header.prev_block_hash,
            hash: self.header.hash,
            timestamp: self.timestamp_ms(),
            messages: self.messages.clone(),
            inconsistencies: self.inconsistencies,
            reverted: self.reverted,
        }
    }

    pub fn from_stored(stored: &StoredBlock) -> Self {
        Self {
            header: BlockHeader {
                block_id: stored.block_id,
                prev_block_hash: stored.prev_block_hash,
                hash: stored.hash,
                timestamp: stored.timestamp,
            },
            messages: stored.messages.clone(),
            inconsistencies: stored.inconsistencies,
            reverted: stored.reverted,
        }
    }
}

/// A block as `lez.json` keeps the adopted ones: the header fields and the registry's messages
/// in the program's own layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredBlock {
    block_id: u64,
    prev_block_hash: HashType,
    hash: HashType,
    timestamp: u64,
    messages: Vec<RegistryMessage>,
    #[serde(default)]
    inconsistencies: u64,
    #[serde(default)]
    reverted: u64,
}

/// The account id of a public PDA of `program` under `seed`.
pub fn pda(program: &AccountId, seed: [u8; 32]) -> AccountId {
    AccountId::for_public_pda(program, &PdaSeed::new(seed))
}

/// LEZ's borsh `Block`, its header hash checked against its contents (the receipts included).
pub fn decode_block(payload: &[u8]) -> Result<LezBlock> {
    let block: LezBlock = borsh::from_slice(payload).context("not a LEZ block")?;
    if block.recompute_hash() != block.header.hash {
        bail!(
            "LEZ block {}: the header hash is not the hash of its contents",
            block.header.block_id
        );
    }
    Ok(block)
}

/// The root call and the private-to-public deliveries of a transaction: every message a
/// transaction submits to a public actor.
fn calls(tx: &LeeTransaction) -> Vec<(Actor, &[u8])> {
    match tx {
        LeeTransaction::Public(_) => tx.public_call().into_iter().collect(),
        LeeTransaction::PrivacyPreserving(tx) => {
            let execution = &tx.message().execution;
            execution
                .public_root
                .iter()
                .map(|root| (root.to, root.message.as_slice()))
                .chain(execution.boundary.iter().filter_map(|step| match step {
                    BoundaryStep::PrivateToPublic(delivery) => {
                        Some((delivery.envelope.to, delivery.envelope.message.as_slice()))
                    }
                    _ => None,
                }))
                .collect()
        }
    }
}

/// Whether the transaction declares an actor of `program`.
fn names_program(tx: &LeeTransaction, program: &AccountId) -> bool {
    let actors = match tx {
        LeeTransaction::Public(tx) => &tx.message().public_context.actors,
        LeeTransaction::PrivacyPreserving(tx) => &tx.message().public_context.actors,
    };
    actors
        .keys()
        .any(|actor| actor.program_account_id == *program)
}

/// What one call to the registration program is.
enum Call {
    /// A message of the mirrored registry whose config PDA this is.
    Ours(AccountId, Message),
    /// A message of a registry the program serves and the Zone does not carry.
    Other,
    /// A successful call the program could not have accepted as it reads here.
    Inconsistent(String),
}

/// Classify a call to `registration`: decode the message, find the registry it is for by the
/// config PDA of its `tree_id` (the owner and the label for an `Initialize`) among `configs`,
/// and check the receiver is the actor the program expects for it.
fn classify(to: &Actor, bytes: &[u8], registration: &AccountId, configs: &[AccountId]) -> Call {
    let message: Message = match borsh::from_slice(bytes) {
        Ok(message) => message,
        Err(e) => {
            return Call::Inconsistent(format!(
                "not a message of the registration program ({} bytes): {e}",
                bytes.len()
            ));
        }
    };
    // The config PDA of a `tree_id`, when the Zone carries that registry.
    let ours = |tree_id: &[u8; 32]| {
        let config = pda(registration, config_seed(tree_id));
        configs.contains(&config).then_some(config)
    };
    match &message {
        Message::Initialize { tree_label, .. } => {
            let tree_id = owner_tree_id(to.account_id.value(), tree_label);
            match ours(&tree_id) {
                Some(config) => Call::Ours(config, message),
                None => Call::Other,
            }
        }
        Message::Register { tree_id, .. } => {
            match (ours(tree_id), configs.contains(&to.account_id)) {
                (Some(config), _) if to.account_id == config => Call::Ours(config, message),
                (None, false) => Call::Other,
                (Some(config), _) => Call::Inconsistent(format!(
                    "{} for the registry sent to {}, not to its config {config}",
                    variant_name(&message),
                    to.account_id
                )),
                (None, true) => Call::Inconsistent(format!(
                    "{} to the config carries another tree_id {}",
                    variant_name(&message),
                    hex::encode(tree_id)
                )),
            }
        }
        Message::Slash {
            tree_id,
            id_commitment,
            ..
        }
        | Message::Extend {
            tree_id,
            id_commitment,
            ..
        }
        | Message::Erase {
            tree_id,
            id_commitment,
            ..
        } => {
            let Some(config) = ours(tree_id) else {
                return Call::Other;
            };
            let expected = pda(registration, membership_seed(tree_id, id_commitment));
            if to.account_id == expected {
                Call::Ours(config, message)
            } else {
                Call::Inconsistent(format!(
                    "{} for id {} sent to {}, not to its membership {expected}",
                    variant_name(&message),
                    short(id_commitment),
                    to.account_id
                ))
            }
        }
        Message::InitMembership { tree_id, .. }
        | Message::Release { tree_id, .. }
        | Message::ChargeRenewal { tree_id, .. } => {
            if ours(tree_id).is_some() {
                Call::Inconsistent(format!(
                    "internal message {} submitted by a transaction",
                    variant_name(&message)
                ))
            } else {
                Call::Other
            }
        }
    }
}

/// The messages of the Zone's registries in a block's successful transactions, in transaction
/// order, and how many inconsistencies the block holds: a successful call the program could not have accepted
/// (`error!`, counted, skipped) or a successful transaction naming an actor of the program that
/// yields no decodable message. A reverted transaction is skipped and said with its gas.
pub fn registry_messages(
    block: &LezBlock,
    registration: &AccountId,
    configs: &[AccountId],
) -> (Vec<RegistryMessage>, u64, u64) {
    let block_id = block.header.block_id;
    let mut messages = vec![];
    let mut inconsistencies = 0;
    let mut reverted = 0;
    for (position, tx) in block.body.transactions.iter().enumerate() {
        let calls: Vec<_> = calls(tx)
            .into_iter()
            .filter(|(to, _)| to.program_account_id == *registration)
            .collect();
        let names = names_program(tx, registration);
        if calls.is_empty() && !names {
            continue;
        }
        let tx_hash = tx.hash();
        if block.body.is_reverted(position) {
            let gas_exec = block
                .body
                .receipts
                .get(position)
                .map_or(0, |receipt| receipt.fee.gas_exec);
            info!(
                "LEZ block {block_id} tx {tx_hash}: reverted by the program (gas_exec \
                 {gas_exec}); nothing applied"
            );
            reverted += 1;
            continue;
        }
        let mut decoded = 0;
        let mut inconsistent_here = false;
        for (to, bytes) in calls {
            match classify(&to, bytes, registration, configs) {
                Call::Ours(registry, message) => {
                    decoded += 1;
                    messages.push(RegistryMessage {
                        tx_hash,
                        registry,
                        to,
                        message,
                    });
                }
                Call::Other => decoded += 1,
                Call::Inconsistent(why) => {
                    inconsistencies += 1;
                    inconsistent_here = true;
                    error!("LEZ block {block_id} tx {tx_hash}: {why}; skipped");
                }
            }
        }
        if decoded == 0 && names && !inconsistent_here {
            inconsistencies += 1;
            error!(
                "LEZ block {block_id} tx {tx_hash}: names an actor of the registration program \
                 but carries no message to it; skipped"
            );
        }
    }
    (messages, inconsistencies, reverted)
}

/// A LEZ channel payload as the zone keeps it: decoded, hash-checked, the messages of the
/// Zone's registries read.
pub fn read_block(
    payload: &[u8],
    registration: &AccountId,
    configs: &[AccountId],
) -> Result<Block> {
    let block = decode_block(payload)?;
    let (messages, inconsistencies, reverted) = registry_messages(&block, registration, configs);
    Ok(Block {
        header: block.header,
        messages,
        inconsistencies,
        reverted,
    })
}

/// One `BlocksProcessed` block of the Zone SDK on the LEZ channel, in the order the SDK itself
/// installs them: the finalized LEZ blocks onto the final tier FIRST (one block may carry both
/// the finality of blocks N..M and the adoption of M+1.. on top of them, as the first live
/// block after the backfill does), then the channel update (adopted LEZ blocks onto the head;
/// a Bedrock reorg replays the head over the canonical lineage), then the adopted blocks
/// deferred earlier for a gap, then the SDK checkpoint is kept and the state saved. The
/// checkpoint is taken last, so a block the final tier refuses (fatal) never leaves a
/// checkpoint ahead of the tier on disk. The messages of an adopted block are logged whenever
/// the SDK reports it, those of a finalized block when the final tier first sees it. Every entry
/// of the channel update is read, a LEZ block bundled in a config or custom transaction (LEZ's
/// genesis) included.
pub fn on_lez_blocks_processed(
    state: &Shared,
    lez_channel_id: ChannelId,
    registration: &AccountId,
    configs: &[AccountId],
    checkpoint: &SequencerCheckpoint,
    channel_update: &ChannelUpdate,
    finalized: &[FinalizedTx],
) -> Result<()> {
    let decode = |info: &InscriptionInfo| match read_block(&info.payload, registration, configs) {
        Ok(block) => Some(block),
        Err(e) => {
            warn!(
                "LEZ channel entry msg {} is not a LEZ block: {e}",
                short(&info.this_msg.into())
            );
            None
        }
    };
    let mut state = state.write().expect("state lock");
    for tx in finalized {
        for op in &tx.ops {
            let FinalizedOp::Inscription(info) = op else {
                continue;
            };
            let Some(block) = decode(info) else { continue };
            if !block.messages.is_empty()
                && state.lez.final_registry().lez_block_id < block.block_id()
            {
                info!(
                    "LEZ block {} finalized on Bedrock: {}",
                    block.block_id(),
                    describe_messages(&block.messages)
                );
            }
            state.apply_lez_finalized(&block)?;
        }
    }
    match channel_update {
        ChannelUpdate::Extension { adopted } => {
            for block in adopted
                .iter()
                .flat_map(|tx| inscriptions_of(tx, lez_channel_id))
                .filter_map(|info| decode(&info))
            {
                if !block.messages.is_empty() {
                    info!(
                        "LEZ block {} adopted on Bedrock: {}",
                        block.block_id(),
                        describe_messages(&block.messages)
                    );
                }
                if let Err(e) = state.apply_lez_adopted(&block) {
                    warn!("{e}");
                }
            }
        }
        ChannelUpdate::Conflict { .. } => {
            let canonical: Vec<Block> = channel_update
                .canonical_chain()
                .into_iter()
                .flatten()
                .flat_map(|tx| inscriptions_of(tx, lez_channel_id))
                .filter_map(|info| decode(&info))
                .collect();
            state.apply_lez_conflict();
            for block in &canonical {
                if let Err(e) = state.apply_lez_adopted(block) {
                    warn!("{e}");
                    break;
                }
            }
            info!(
                "LEZ channel reorg on Bedrock: the head is the final tier replayed over the \
                 canonical lineage again, at LEZ block {}",
                state.head().lez_block_id
            );
        }
    }
    let deferred = state.retry_deferred_adopted()?;
    if deferred > 0 {
        info!(
            "{deferred} deferred LEZ block(s) applied onto the head, now at LEZ block {}",
            state.head().lez_block_id
        );
    }
    state.set_lez_checkpoint(serde_json::to_value(checkpoint)?);
    state.save()
}

/// LEZ blocks for the tests of other modules, built with LEZ's own types.
#[cfg(test)]
pub(crate) mod test_blocks {
    use std::collections::BTreeMap;

    use common::{
        HashType,
        block::{Block as LezBlock, HashableBlockData, TransactionReceipt},
        transaction::LeeTransaction,
    };
    use lee::{AccountId, Actor, Authority, PublicTransaction, public_transaction::WitnessSet};
    use rln_layouts::{Message, label_seed, owner_tree_id};

    use super::pda;

    /// The registration program of the tests, and the owner of the registry.
    pub(crate) const REGISTRATION: AccountId = AccountId::new([1; 32]);
    pub(crate) const OWNER: AccountId = AccountId::new([6; 32]);

    pub(crate) fn tree_id() -> [u8; 32] {
        owner_tree_id(OWNER.value(), &label_seed("relay"))
    }

    pub(crate) fn config_account() -> AccountId {
        pda(&REGISTRATION, rln_layouts::config_seed(&tree_id()))
    }

    /// The `Initialize` of the registry: 2 s active, 1 s grace, rates 1..=1000.
    pub(crate) fn initialize() -> Message {
        Message::Initialize {
            tree_label: label_seed("relay"),
            price_per_unit: 10_000,
            treasury_account_id: [3; 32],
            max_total_rate_limit: 1_000_000,
            active_duration_for_new_memberships_sec: 2,
            grace_period_duration_for_new_memberships_sec: 1,
            min_rate_limit: 1,
            max_rate_limit: 1_000,
        }
    }

    /// The actor a message of the registry is sent to, as the program expects it.
    pub(crate) fn receiver(message: &Message) -> Actor {
        receiver_in(&tree_id(), message)
    }

    /// The actor a message of the registry `tree_id` is sent to, as the program expects it.
    fn receiver_in(tree_id: &[u8; 32], message: &Message) -> Actor {
        let account = match message {
            Message::Initialize { .. } => OWNER,
            Message::Slash { id_commitment, .. }
            | Message::Extend { id_commitment, .. }
            | Message::Erase { id_commitment, .. } => pda(
                &REGISTRATION,
                rln_layouts::membership_seed(tree_id, id_commitment),
            ),
            _ => pda(&REGISTRATION, rln_layouts::config_seed(tree_id)),
        };
        Actor::new(account, REGISTRATION)
    }

    /// The Zone's second registry in the tests: the same owner under the label `mix`.
    pub(crate) fn mix_tree_id() -> [u8; 32] {
        owner_tree_id(OWNER.value(), &label_seed("mix"))
    }

    pub(crate) fn mix_config_account() -> AccountId {
        pda(&REGISTRATION, rln_layouts::config_seed(&mix_tree_id()))
    }

    /// The `Initialize` of the second registry: 2 s active, 1 s grace, rates 1..=100.
    pub(crate) fn mix_initialize() -> Message {
        Message::Initialize {
            tree_label: label_seed("mix"),
            price_per_unit: 10_000,
            treasury_account_id: [3; 32],
            max_total_rate_limit: 1_000_000,
            active_duration_for_new_memberships_sec: 2,
            grace_period_duration_for_new_memberships_sec: 1,
            min_rate_limit: 1,
            max_rate_limit: 100,
        }
    }

    /// A `Register` of the commitment `[n, 0, ..]` in the second registry, at rate 50, that
    /// never expires within the tests' clock.
    pub(crate) fn mix_register(n: u8) -> Message {
        let mut id_commitment = [0u8; 32];
        id_commitment[0] = n;
        Message::Register {
            tree_id: mix_tree_id(),
            id_commitment,
            rate_limit: 50,
            payer: [4; 32],
            now_ms: u64::MAX / 2,
        }
    }

    /// A message of the second registry as the adapter reads it, without its transaction.
    pub(crate) fn of_mix(message: Message) -> super::RegistryMessage {
        super::RegistryMessage {
            tx_hash: HashType([0; 32]),
            registry: mix_config_account(),
            to: receiver_in(&mix_tree_id(), &message),
            message,
        }
    }

    /// A public transaction of the second registry: `message` to the actor the program
    /// expects.
    pub(crate) fn mix_tx(message: &Message) -> LeeTransaction {
        public_tx(
            receiver_in(&mix_tree_id(), message),
            &borsh::to_vec(message).unwrap(),
        )
    }

    /// A public transaction submitting `message` to `to` (an empty witness set: the decoder
    /// reads receipts, not signatures).
    pub(crate) fn public_tx(to: Actor, message: &[u8]) -> LeeTransaction {
        let tx_message = lee::public_transaction::Message::new_preserialized(
            to,
            message.to_vec(),
            [(to, Authority::None)],
            BTreeMap::new(),
            None,
        );
        LeeTransaction::Public(PublicTransaction::new(
            tx_message,
            WitnessSet::from_raw_parts(vec![]),
        ))
    }

    /// A public transaction of the registry: `message` to the actor the program expects.
    pub(crate) fn registry_tx(message: &Message) -> LeeTransaction {
        public_tx(receiver(message), &borsh::to_vec(message).unwrap())
    }

    /// A receipt: applied, or reverted and charged.
    pub(crate) fn receipt(success: bool) -> TransactionReceipt {
        TransactionReceipt {
            success,
            ..TransactionReceipt::EXEMPT
        }
    }

    /// A LEZ block in LEZ's own types, its hash computed as LEZ does, chaining on `prev`.
    pub(crate) fn lez_block(
        block_id: u64,
        prev: HashType,
        timestamp: u64,
        transactions: Vec<LeeTransaction>,
        receipts: Vec<TransactionReceipt>,
    ) -> LezBlock {
        HashableBlockData {
            block_id,
            prev_block_hash: prev,
            timestamp,
            transactions,
            receipts,
        }
        .into_pending_block()
    }
}

#[cfg(test)]
mod test {
    use std::collections::{BTreeMap, BTreeSet};

    use common::{HashType, block::TransactionReceipt};
    use lee::{
        Actor, Authority, Delivery, MessageEnvelope, PrivacyPreservingTransaction, RootCall,
        privacy_preserving_transaction::{WitnessSet, circuit::Proof},
    };
    use lee_core::{ProvenExecution, execution_state::PublicExecutionContext};
    use rln::prelude::{Fr, IdentityKeys, PoseidonHash};

    use super::{
        test_blocks::{
            REGISTRATION, config_account, initialize, lez_block, public_tx, receipt, receiver,
            registry_tx, tree_id,
        },
        *,
    };
    use crate::registry::{Mirror, Registry, fr_to_bytes_le};

    fn register(id_commitment: [u8; 32]) -> Message {
        Message::Register {
            tree_id: tree_id(),
            id_commitment,
            rate_limit: 100,
            payer: [4; 32],
            now_ms: 5_000,
        }
    }

    /// A privacy-preserving transaction delivering `message` to `to` from a private actor, with
    /// `public_root` as its root call when given.
    fn private_tx(
        to: Actor,
        message: &[u8],
        public_root: Option<(Actor, Vec<u8>)>,
    ) -> LeeTransaction {
        let delivery = Delivery {
            envelope: MessageEnvelope {
                from: Actor::new(AccountId::new([9; 32]), AccountId::new([8; 32])),
                to,
                message: message.to_vec(),
            },
            grants: BTreeSet::new(),
            pda_seeds: BTreeSet::new(),
        };
        LeeTransaction::PrivacyPreserving(PrivacyPreservingTransaction {
            message: lee::privacy_preserving_transaction::Message {
                public_context: PublicExecutionContext::new([(to, Authority::None)], []),
                execution: ProvenExecution {
                    boundary: vec![
                        BoundaryStep::PrivateToPublic(delivery),
                        BoundaryStep::EndPublicSubtree,
                    ],
                    async_messages: vec![],
                    recovery_bindings: vec![],
                    public_root: public_root.map(|(to, message)| RootCall { to, message }),
                    private_actions: vec![],
                    validity: lee_core::program::ValidityWindows::new_unbounded(),
                    program_image_claims: vec![],
                    proven_fee: None,
                },
                nonces: BTreeMap::new(),
                fee: None,
                admission_evidence: vec![],
            },
            witness_set: WitnessSet::from_raw_parts(vec![], Proof::from_inner(vec![])),
        })
    }

    /// Every entry variant of the registry decodes and is checked against its receiver; a
    /// message of another registry of the same program is dropped silently; a `Slash` for our
    /// registry sent to a wrong membership account, an internal variant and an undecodable
    /// message to the program are inconsistencies; a transaction naming an actor of the program
    /// without a message to it is one too.
    #[test]
    fn test_registry_messages_read_every_variant_and_tell_the_registries_apart() {
        let keys =
            IdentityKeys::generate::<PoseidonHash, rand::rngs::ThreadRng>(&mut rand::thread_rng());
        let id = fr_to_bytes_le(&keys.id_commitment());
        let ours = vec![
            initialize(),
            register(id),
            Message::Extend {
                tree_id: tree_id(),
                id_commitment: id,
                payer: [4; 32],
                now_ms: 6_000,
            },
            Message::Slash {
                tree_id: tree_id(),
                id_commitment: id,
                identity_secret: fr_to_bytes_le(&keys.identity_secret()),
            },
            Message::Erase {
                tree_id: tree_id(),
                id_commitment: id,
                now_ms: 7_000,
            },
        ];
        let other_tree = [9; 32];
        let other = Message::Register {
            tree_id: other_tree,
            id_commitment: id,
            rate_limit: 20,
            payer: [4; 32],
            now_ms: 5_000,
        };
        let other_config = pda(&REGISTRATION, config_seed(&other_tree));
        let wrong_receiver = Message::Slash {
            tree_id: tree_id(),
            id_commitment: id,
            identity_secret: [0; 32],
        };
        let internal = Message::Release {
            tree_id: tree_id(),
            id_commitment: id,
            rate_limit: 100,
        };
        let mut transactions: Vec<LeeTransaction> = ours.iter().map(registry_tx).collect();
        transactions.push(public_tx(
            Actor::new(other_config, REGISTRATION),
            &borsh::to_vec(&other).unwrap(),
        ));
        transactions.push(public_tx(
            Actor::new(config_account(), REGISTRATION),
            &borsh::to_vec(&wrong_receiver).unwrap(),
        ));
        transactions.push(registry_tx(&internal));
        transactions.push(public_tx(
            Actor::new(config_account(), REGISTRATION),
            &[9, 9, 9],
        ));
        transactions.push(public_tx(
            Actor::new(AccountId::new([5; 32]), AccountId::new([7; 32])),
            b"another program",
        ));
        let receipts = transactions.iter().map(|_| receipt(true)).collect();
        let block = lez_block(3, HashType([0; 32]), 2_345, transactions, receipts);
        let (messages, inconsistencies, reverted) =
            registry_messages(&block, &REGISTRATION, &[config_account()]);
        assert_eq!(reverted, 0);
        assert_eq!(
            messages
                .iter()
                .map(|m| m.message.clone())
                .collect::<Vec<_>>(),
            ours
        );
        assert!(messages.iter().all(|m| m.tx_hash != HashType([0; 32])));
        assert_eq!(inconsistencies, 3);
        // An actor of the program named by a transaction that sends it nothing.
        let names_only = {
            let config = Actor::new(config_account(), REGISTRATION);
            let message = lee::public_transaction::Message::new_preserialized(
                Actor::new(AccountId::new([5; 32]), AccountId::new([7; 32])),
                vec![1],
                [(config, Authority::None)],
                BTreeMap::new(),
                None,
            );
            LeeTransaction::Public(lee::PublicTransaction::new(
                message,
                lee::public_transaction::WitnessSet::from_raw_parts(vec![]),
            ))
        };
        let block = lez_block(
            4,
            HashType([0; 32]),
            2_345,
            vec![names_only],
            vec![receipt(true)],
        );
        assert_eq!(
            registry_messages(&block, &REGISTRATION, &[config_account()]),
            (vec![], 1, 0)
        );
    }

    /// A block with a reverted `Register` (skipped, no inconsistency), a `Register` delivered by
    /// a private transaction, one as a private transaction's public root and a public one; the
    /// trailing transactions without a receipt count as applied; a block whose header hash is
    /// not its contents' is refused.
    #[test]
    fn test_read_block_reads_receipts_private_deliveries_and_checks_the_hash() {
        let config = receiver(&register([1; 32]));
        let reverted = registry_tx(&register(fr_to_bytes_le(&Fr::from(5u64))));
        let delivered = private_tx(
            config,
            &borsh::to_vec(&register(fr_to_bytes_le(&Fr::from(6u64)))).unwrap(),
            None,
        );
        let rooted = private_tx(
            Actor::new(AccountId::new([5; 32]), AccountId::new([7; 32])),
            b"another program",
            Some((
                config,
                borsh::to_vec(&register(fr_to_bytes_le(&Fr::from(7u64)))).unwrap(),
            )),
        );
        let public = registry_tx(&register(fr_to_bytes_le(&Fr::from(8u64))));
        let transactions = vec![reverted, delivered, rooted, public];
        // Receipts for the first three only: the last stands as a trailing system transaction.
        let receipts = vec![receipt(false), receipt(true), receipt(true)];
        let block = lez_block(43, HashType([0; 32]), 2_345, transactions, receipts);
        let payload = borsh::to_vec(&block).unwrap();
        let block = read_block(&payload, &REGISTRATION, &[config_account()]).unwrap();
        assert_eq!(block.block_id(), 43);
        assert_eq!(block.timestamp_ms(), 2_345);
        assert_eq!(block.inconsistencies, 0);
        let ids: Vec<u64> = block
            .messages
            .iter()
            .map(|m| match &m.message {
                Message::Register { id_commitment, .. } => u64::from(id_commitment[0]),
                _ => panic!("a Register"),
            })
            .collect();
        assert_eq!(ids, vec![6, 7, 8]);
        // A block whose header hash is not its contents' is refused.
        let mut forged = payload.clone();
        forged[8 + 32] ^= 1;
        assert!(decode_block(&forged).is_err());
        // The receipts are hash-covered: flipping one is a forgery too.
        let mut listed: common::block::Block = borsh::from_slice(&payload).unwrap();
        listed.body.receipts[0] = TransactionReceipt::EXEMPT;
        assert!(decode_block(&borsh::to_vec(&listed).unwrap()).is_err());
    }

    /// `lez.json` keeps the adopted blocks with their messages in the program's own layout: a
    /// block round-trips with every message and its transaction hash.
    #[test]
    fn test_a_stored_block_round_trips_every_message() {
        let with_hash = |n: u8, message: Message| RegistryMessage {
            registry: config_account(),
            tx_hash: HashType([n; 32]),
            ..RegistryMessage::from(message)
        };
        let messages = vec![
            with_hash(1, initialize()),
            with_hash(2, register([5; 32])),
            with_hash(
                3,
                Message::Slash {
                    tree_id: tree_id(),
                    id_commitment: [5; 32],
                    identity_secret: [6; 32],
                },
            ),
        ];
        let block = Block {
            header: BlockHeader {
                block_id: 42,
                prev_block_hash: HashType([8; 32]),
                hash: HashType([9; 32]),
                timestamp: 123_456,
            },
            messages: messages.clone(),
            inconsistencies: 2,
            reverted: 1,
        };
        let json = serde_json::to_vec(&block.to_stored()).unwrap();
        let stored: StoredBlock = serde_json::from_slice(&json).unwrap();
        let back = Block::from_stored(&stored);
        assert_eq!(back.block_id(), 42);
        assert_eq!(back.prev_block_hash(), [8; 32]);
        assert_eq!(back.hash(), [9; 32]);
        assert_eq!(back.timestamp_ms(), 123_456);
        assert_eq!(back.messages, messages);
        assert_eq!(back.inconsistencies, 2);
        assert_eq!(
            messages[1].describe(),
            "Register(id 05050505.., tx 02020202..)"
        );
    }

    /// The read path end to end: a hand-built LEZ v0.4.1 block carries the registry's
    /// `Initialize`, a `Register` the program reverted (`receipts[i].success == false`) and a
    /// `Register` it applied; the decoder skips the reverted one without an inconsistency and
    /// the mirror gives the next leaf index to the successful one alone.
    #[test]
    fn test_a_reverted_register_is_skipped_and_the_successful_one_takes_the_next_index() {
        let reverted_id = fr_to_bytes_le(&Fr::from(5u64));
        let applied_id = fr_to_bytes_le(&Fr::from(6u64));
        let transactions = vec![
            registry_tx(&initialize()),
            registry_tx(&register(reverted_id)),
            registry_tx(&register(applied_id)),
        ];
        let receipts = vec![receipt(true), receipt(false), receipt(true)];
        let block = lez_block(7, HashType([0; 32]), 6_000, transactions, receipts);
        let block = read_block(
            &borsh::to_vec(&block).unwrap(),
            &REGISTRATION,
            &[config_account()],
        )
        .unwrap();
        assert_eq!(block.inconsistencies, 0);
        assert_eq!(block.reverted, 1);
        assert_eq!(block.messages.len(), 2);
        assert!(matches!(
            block.messages[0].message,
            Message::Initialize { .. }
        ));
        assert!(matches!(
            block.messages[1].message,
            Message::Register { id_commitment, .. } if id_commitment == applied_id
        ));
        let mut registry = Registry::new(REGISTRATION, &[config_account()]);
        let changes = registry.apply_block(&block).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(registry.only().next_index(), 1);
        assert_eq!(registry.only().counts.register, 1);
        assert_eq!(registry.counts.inconsistencies, 0);
        assert_eq!(registry.counts.reverted, 1);
        assert!(registry.only().membership(&reverted_id).is_none());
        assert_eq!(
            registry
                .only()
                .membership(&applied_id)
                .unwrap()
                .leaf_index(),
            0
        );
        assert_eq!(registry.only().config().unwrap().total_registrations, 1);
    }

    /// A privacy-preserving transaction whose `PrivateToPublic` delivery carries a `Register`
    /// to the config is read like a public one: the mirror applies it, and the delivery's
    /// blinded sender is nowhere in what the zone keeps (`lez.json` holds the receiver only).
    #[test]
    fn test_a_register_delivered_by_a_private_transaction_is_applied_and_its_sender_not_kept() {
        let id = fr_to_bytes_le(&Fr::from(6u64));
        let config = receiver(&register(id));
        let transactions = vec![
            registry_tx(&initialize()),
            private_tx(config, &borsh::to_vec(&register(id)).unwrap(), None),
        ];
        let receipts = vec![receipt(true), receipt(true)];
        let block = lez_block(2, HashType([0; 32]), 6_000, transactions, receipts);
        let block = read_block(
            &borsh::to_vec(&block).unwrap(),
            &REGISTRATION,
            &[config_account()],
        )
        .unwrap();
        assert_eq!(block.messages.len(), 2);
        assert_eq!(block.messages[1].to, config);
        let mut registry = Mirror::new(config_account());
        let changes = registry.apply_block(&block).unwrap();
        assert_eq!(changes.len(), 1);
        let membership = registry.membership(&id).unwrap();
        assert_eq!((membership.leaf_index(), membership.in_tree), (0, true));
        assert_eq!(membership.registered.lez_block_id, 2);
        assert_eq!(membership.registered.lez_tx_hash, block.messages[1].tx_hash);
        // The sender of the delivery (a private actor) is not part of the stored block.
        let stored = serde_json::to_string(&block.to_stored()).unwrap();
        assert!(!stored.contains(&AccountId::new([9; 32]).to_string()));
        assert!(!stored.contains("from"));
        assert!(stored.contains(&config.account_id.to_string()));
    }

    /// A successful transaction that names an actor of the registration program in its
    /// `public_context.actors` but sends it no decodable message is an inconsistency: counted
    /// by the decoder and the mirror, nothing else changes.
    #[test]
    fn test_a_transaction_naming_a_registry_actor_without_a_message_is_an_inconsistency() {
        let config = Actor::new(config_account(), REGISTRATION);
        let names_only = {
            let message = lee::public_transaction::Message::new_preserialized(
                Actor::new(AccountId::new([5; 32]), AccountId::new([7; 32])),
                vec![1],
                [(config, Authority::None)],
                BTreeMap::new(),
                None,
            );
            LeeTransaction::Public(lee::PublicTransaction::new(
                message,
                lee::public_transaction::WitnessSet::from_raw_parts(vec![]),
            ))
        };
        let block = lez_block(
            4,
            HashType([0; 32]),
            2_345,
            vec![registry_tx(&initialize()), names_only],
            vec![receipt(true), receipt(true)],
        );
        let block = read_block(
            &borsh::to_vec(&block).unwrap(),
            &REGISTRATION,
            &[config_account()],
        )
        .unwrap();
        assert_eq!(block.messages.len(), 1);
        assert_eq!(block.inconsistencies, 1);
        let mut registry = Registry::new(REGISTRATION, &[config_account()]);
        let changes = registry.apply_block(&block).unwrap();
        assert!(changes.is_empty());
        assert_eq!(registry.counts.inconsistencies, 1);
        assert_eq!(registry.only().next_index(), 0);
        assert_eq!(registry.only().root(), crate::registry::EMPTY_ROOT.clone());
        assert_eq!(registry.only().config().unwrap().total_registrations, 0);
    }

    /// A `Register` for another registry's `tree_id` under the same program (sent to that
    /// registry's config) is not ours: dropped without an inconsistency, nothing applied.
    #[test]
    fn test_a_register_of_another_registry_under_the_same_program_is_ignored() {
        let other_tree = [9; 32];
        let other_config = pda(&REGISTRATION, config_seed(&other_tree));
        let other = Message::Register {
            tree_id: other_tree,
            id_commitment: fr_to_bytes_le(&Fr::from(6u64)),
            rate_limit: 20,
            payer: [4; 32],
            now_ms: 5_000,
        };
        let block = lez_block(
            5,
            HashType([0; 32]),
            6_000,
            vec![
                registry_tx(&initialize()),
                public_tx(
                    Actor::new(other_config, REGISTRATION),
                    &borsh::to_vec(&other).unwrap(),
                ),
            ],
            vec![receipt(true), receipt(true)],
        );
        let block = read_block(
            &borsh::to_vec(&block).unwrap(),
            &REGISTRATION,
            &[config_account()],
        )
        .unwrap();
        assert_eq!(block.messages.len(), 1);
        assert!(matches!(
            block.messages[0].message,
            Message::Initialize { .. }
        ));
        assert_eq!(block.inconsistencies, 0);
        let mut registry = Mirror::new(config_account());
        assert!(registry.apply_block(&block).unwrap().is_empty());
        assert_eq!(registry.next_index(), 0);
        assert_eq!(registry.live().len(), 0);
        assert_eq!(registry.counts.register, 0);
        assert_eq!(registry.counts.inconsistencies, 0);
    }
    /// A Zone of two registries: every message carries the config PDA of its registry, a
    /// registry the Zone does not carry is skipped without a word, and a `Register` of one
    /// registry sent to the config of the other is an inconsistency.
    #[test]
    fn test_the_messages_of_every_registry_of_the_zone_are_read_and_tagged() {
        use rln_layouts::label_seed;

        use super::test_blocks::{
            OWNER, mix_config_account, mix_initialize, mix_register, mix_tree_id, mix_tx,
        };
        let both = [config_account(), mix_config_account()];
        let third_tree = owner_tree_id(OWNER.value(), &label_seed("third"));
        let third_config = pda(&REGISTRATION, config_seed(&third_tree));
        let third = Message::Register {
            tree_id: third_tree,
            id_commitment: [5; 32],
            rate_limit: 100,
            payer: [4; 32],
            now_ms: 1,
        };
        // A mix `Register` sent to the relay registry's config.
        let crossed = public_tx(
            Actor::new(config_account(), REGISTRATION),
            &borsh::to_vec(&mix_register(9)).unwrap(),
        );
        let transactions = vec![
            registry_tx(&initialize()),
            mix_tx(&mix_initialize()),
            mix_tx(&mix_register(7)),
            registry_tx(&register([1; 32])),
            public_tx(
                Actor::new(third_config, REGISTRATION),
                &borsh::to_vec(&third).unwrap(),
            ),
            crossed,
        ];
        let receipts = vec![receipt(true); 6];
        let block = lez_block(3, HashType([0; 32]), 1_000, transactions, receipts);
        let payload = borsh::to_vec(&block).unwrap();
        let read = read_block(&payload, &REGISTRATION, &both).unwrap();
        assert_eq!(
            read.messages
                .iter()
                .map(|m| (m.registry, variant_name(&m.message)))
                .collect::<Vec<_>>(),
            vec![
                (config_account(), "Initialize"),
                (mix_config_account(), "Initialize"),
                (mix_config_account(), "Register"),
                (config_account(), "Register"),
            ]
        );
        assert_eq!(read.inconsistencies, 1);
        // Both mirrors take their own: one leaf each.
        let mut registry = Registry::new(REGISTRATION, &both);
        let changes = registry.apply_block(&read).unwrap();
        assert_eq!(
            changes.iter().map(|c| c.tree_id).collect::<Vec<_>>(),
            vec![tree_id(), mix_tree_id()]
        );
        assert_eq!(registry.counts.inconsistencies, 1);
        // The relay registry alone: the mix messages are another registry's, and the crossed
        // `Register` still reaches the relay config with another tree id.
        let relay_only = read_block(&payload, &REGISTRATION, &[config_account()]).unwrap();
        assert_eq!(relay_only.messages.len(), 2);
        assert!(
            relay_only
                .messages
                .iter()
                .all(|m| m.registry == config_account())
        );
        assert_eq!(relay_only.inconsistencies, 1);
        // The mix registry alone: the crossed `Register` names it but went to another account.
        let mix_only = read_block(&payload, &REGISTRATION, &[mix_config_account()]).unwrap();
        assert_eq!(mix_only.messages.len(), 2);
        assert_eq!(mix_only.inconsistencies, 1);
    }
}
