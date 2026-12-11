//! The zone channel as the node follows it through the Zone SDK: the checkpoint and the
//! start-up checks, the SDK's `BlocksProcessed` blocks replayed into `ZoneChain` (extension,
//! conflict, finality), the finality scan that reads what the stream missed, and the
//! sequencer's tick (one batch in flight, heartbeat, publish and republish).

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use lb_core::mantle::ops::channel::{ChannelId, MsgId, inscribe::Inscription};
use lb_zone_sdk::{
    Slot,
    adapter::{Node as _, NodeHttpClient},
    sequencer::{
        ChannelUpdate, ChannelUpdateTx, Error as SeqError, FinalizedOp, FinalizedTx,
        InscriptionInfo, SequencerCheckpoint, ZoneSequencer, channel_inscriptions,
    },
};
use prost::Message as _;
use reqwest::Url;
use tracing::{info, warn};

use crate::{
    batch::Batch,
    channel::{AcceptOutcome, ChannelEntry, PublishRecord},
    http::Shared,
    registry::short,
    state::{ChannelStatus, NodeState},
};

/// Seconds between two finality scans (`reconcile_finality`).
pub const FINALITY_SCAN_SEC: u64 = 300;
/// Bedrock slots per `immutable_blocks` page (the finality scan, the LEZ channel start).
pub const FINALITY_SCAN_PAGE: u64 = 100;
/// Seconds without a Bedrock block from a Zone SDK stream before the L1 watchdog warns (a
/// Bedrock block comes every half minute or so).
pub const L1_SILENCE_WARN_SEC: u64 = 600;
/// Seconds the L1 watchdog gives the node's height to move before it calls the chain still.
pub const L1_SILENCE_DECIDE_SEC: u64 = 180;

/// Seconds since the Unix epoch, for the heartbeat.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A channel entry from an inscription the SDK reports.
pub fn entry_of(info: &InscriptionInfo) -> ChannelEntry {
    ChannelEntry::new(info.this_msg, info.parent_msg, &info.payload)
}

/// The inscriptions on `channel_id` one channel update entry carries: its own for an
/// inscription-bearing one, the ones found in the ops of a config or custom transaction (a
/// channel's genesis bundles its config with its first message).
pub fn inscriptions_of(tx: &ChannelUpdateTx, channel_id: ChannelId) -> Vec<InscriptionInfo> {
    match tx {
        ChannelUpdateTx::Config(ops) | ChannelUpdateTx::Custom(ops) => {
            channel_inscriptions(ops, channel_id)
        }
        other => other.inscription().cloned().into_iter().collect(),
    }
}

/// The Zone SDK checkpoint on the zone channel, kept with the state: set here, written by the
/// caller's `save()` together with the state the checkpoint stands for, so a restart never
/// finds a checkpoint ahead of the state (the SDK does not report again what the checkpoint
/// already passed).
pub fn set_checkpoint(state: &Shared, checkpoint: &SequencerCheckpoint) -> Result<()> {
    state
        .write()
        .expect("state lock")
        .set_checkpoint(serde_json::to_value(checkpoint)?);
    Ok(())
}

/// The zone channel and the node to ask about it.
pub struct ZoneChannel {
    pub node_url: Url,
    pub id: ChannelId,
}

/// One `BlocksProcessed` block of the Zone SDK on the zone channel, with the channel tip the
/// SDK's view holds at that point.
pub struct ZoneBlocks<'a> {
    pub tip: [u8; 32],
    pub checkpoint: &'a SequencerCheckpoint,
    pub channel_update: &'a ChannelUpdate,
    pub finalized: &'a [FinalizedTx],
}

/// What the node holds for a channel (`GET /channel/:id`), the fields this check reads.
#[derive(serde::Deserialize)]
pub struct ChannelOnChain {
    pub accredited_keys: Vec<String>,
    pub tip_message: String,
}

/// The channel as the node knows it (`GET /channel/:id`): `None` while no message of it is on
/// chain (the first inscription creates it).
pub async fn channel_on_chain(
    node_url: &Url,
    channel_id: ChannelId,
) -> Result<Option<ChannelOnChain>> {
    let url = node_url.join(&format!("channel/{}", hex::encode(channel_id.as_ref())))?;
    let response = reqwest::get(url.clone())
        .await
        .with_context(|| format!("GET {url}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    response
        .error_for_status()
        .with_context(|| format!("GET {url}"))?
        .json()
        .await
        .map(Some)
        .with_context(|| format!("GET {url}: unexpected body"))
}

/// The Zone SDK checkpoint for a channel with no message on chain yet: nothing to backfill, so
/// the SDK starts at the node's LIB instead of walking finalized history from genesis (30 to
/// 60 minutes on the testnet, hours when the node is slow). Every field is what a cold start
/// computes for an empty channel: root tip, no pending transaction, no channel note, root
/// config lineage.
pub async fn checkpoint_at_lib(node: &NodeHttpClient) -> Result<SequencerCheckpoint> {
    let info = node
        .consensus_info()
        .await
        .map_err(|e| anyhow!("consensus info: {e}"))?
        .cryptarchia_info;
    Ok(SequencerCheckpoint {
        last_msg_id: MsgId::root(),
        pending_txs: vec![],
        lib: info.lib,
        lib_slot: info.lib_slot,
        channel_notes: vec![],
        finalized_config: MsgId::root(),
        funding: vec![],
    })
}

/// The Zone SDK checkpoint a reader starts a channel from on a fresh store: at the first
/// finalized Bedrock block at or after `first_slot`, so the SDK backfills the channel from
/// there and nothing before. `first_slot` is before the first message the reader needs
/// (`setting` names it in the errors: `LEZ_FIRST_SLOT` for the LEZ channel; `ZONE_FIRST_SLOT`
/// for a Zone channel an indexer joins, `LEZ_FIRST_SLOT` when that is not set, since a
/// channel's first batch comes after the LEZ blocks it is about). Read-only, so the rest is
/// what a cold start computes: root tip, nothing pending, no channel note.
pub async fn checkpoint_at_slot(
    node: &NodeHttpClient,
    first_slot: u64,
    setting: &str,
) -> Result<SequencerCheckpoint> {
    let lib = u64::from(
        node.consensus_info()
            .await
            .map_err(|e| anyhow!("consensus info: {e}"))?
            .cryptarchia_info
            .lib_slot,
    );
    if first_slot > lib {
        bail!("{setting} {first_slot} is past the node's LIB (slot {lib})");
    }
    let mut page_from = first_slot;
    while page_from <= lib {
        let page_to = lib.min(page_from + FINALITY_SCAN_PAGE - 1);
        let blocks = node
            .immutable_blocks(Slot::from(page_from), Slot::from(page_to))
            .await
            .map_err(|e| anyhow!("immutable blocks {page_from}..{page_to}: {e}"))?;
        if let Some(block) = blocks.first() {
            return Ok(SequencerCheckpoint {
                last_msg_id: MsgId::root(),
                pending_txs: vec![],
                lib: block.header.id,
                lib_slot: block.header.slot,
                channel_notes: vec![],
                finalized_config: MsgId::root(),
                funding: vec![],
            });
        }
        page_from = page_to + 1;
    }
    bail!("no finalized Bedrock block between {setting} {first_slot} and the LIB {lib}")
}

/// Refuse a channel whose accredited key is not the sequencer's (`ZONE_SEQUENCER_KEY`, given
/// to an indexer). A channel id is the hash of a public name and the first inscription on an
/// unused id makes its signer the channel's only key, so whoever inscribes first on a name
/// owns it: a reader that knows the name alone follows whoever that is.
pub fn check_sequencer_key(channel: &ChannelOnChain, expected: &[u8; 32]) -> Result<()> {
    let expected = hex::encode(expected);
    if channel
        .accredited_keys
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&expected))
    {
        return Ok(());
    }
    bail!(
        "channel is on chain with accredited keys {:?}, not the sequencer's ({expected}, \
         ZONE_SEQUENCER_KEY): another key holds this channel, nothing it carries is read",
        channel.accredited_keys
    )
}

/// Refuse to start a sequencer on a channel this data dir cannot continue. The Zone SDK learns
/// a channel's tip from finalized history only, so without a checkpoint it chains the next
/// batch on the root; on a channel that already has messages that batch is invalid
/// (`InvalidParent`) and vanishes without a trace. Likewise another key cannot write at all.
/// The tip on chain must be one of our entries. Returns how many entries of ours the data dir
/// holds after that tip: publishes still in flight, or batches a reorg orphaned while this
/// node was down; the caller reconciles them (`NodeState::reconcile_with_chain`).
pub fn check_channel_on_chain(
    channel: &ChannelOnChain,
    our_key: &[u8; 32],
    state: &Shared,
    resumed: bool,
) -> Result<usize> {
    let ours = hex::encode(our_key);
    if !channel
        .accredited_keys
        .iter()
        .any(|k| k.eq_ignore_ascii_case(&ours))
    {
        bail!(
            "channel is on chain with accredited keys {:?}, not ours ({ours}): this key cannot \
             write to it; restore the original key.hex or pick another ZONE_CHANNEL_NAME",
            channel.accredited_keys
        );
    }
    let entries = state.read().expect("state lock").lineage();
    let tip = channel.tip_message.to_ascii_lowercase();
    let Some(at) = entries.iter().position(|(msg, _)| hex::encode(msg) == tip) else {
        match entries.last() {
            Some((newest, _)) => bail!(
                "channel tip on chain is {}.., our newest batch is {}: the zone channel state \
                 does not match the channel (data from another run was lost); restore it or pick \
                 another ZONE_CHANNEL_NAME",
                &tip[..8],
                short(newest)
            ),
            None => bail!(
                "channel is on chain (tip {}..) but this data dir holds no batch: data from \
                 another run was lost; restore it or pick another ZONE_CHANNEL_NAME",
                &tip[..8]
            ),
        }
    };
    if !resumed {
        bail!(
            "channel tip {}.. is our batch but the data dir holds no Zone SDK checkpoint: the SDK \
             would chain on the root and every batch would be invalid; restore the data dir or \
             pick another ZONE_CHANNEL_NAME",
            &tip[..8]
        );
    }
    let after = &entries[at + 1..];
    let adopted_here = after
        .iter()
        .filter(|(_, status)| *status != ChannelStatus::Pending)
        .count();
    info!(
        "chain: channel tip {}.. is our {} batch{}",
        &tip[..8],
        if after.is_empty() {
            "newest"
        } else {
            "last landed"
        },
        match (after.len(), adopted_here) {
            (0, _) => String::new(),
            (n, 0) => format!("; {n} batch(es) of ours still in flight"),
            (n, a) => format!(
                "; {n} batch(es) of ours after it, {a} of them in a Bedrock block here: a \
                 reorg while this node was down"
            ),
        }
    );
    Ok(after.len())
}

/// Say what the final tier made of a finalized entry.
pub fn report_finalized(entry: &ChannelEntry, l1_slot: u64, outcome: Option<&AcceptOutcome>) {
    let msg: [u8; 32] = entry.msg.into();
    let range = entry.batch.as_ref().map_or("no batch".to_string(), |b| {
        format!("[{}..{}]", b.from_lez_block_id, b.to_lez_block_id)
    });
    match outcome {
        Some(AcceptOutcome::Applied(_)) => info!(
            "batch {range} msg {} finalized on Bedrock (slot {l1_slot}): applied, {}",
            short(&msg),
            entry
                .batch
                .as_ref()
                .map(Batch::describe_roots)
                .unwrap_or_default()
        ),
        Some(AcceptOutcome::Parked(e)) => warn!(
            "batch {range} msg {} finalized on Bedrock (slot {l1_slot}): parked, {e}; the final \
             tier is frozen here",
            short(&msg)
        ),
        Some(AcceptOutcome::RetryableFailure(e)) => info!(
            "batch {range} msg {} finalized on Bedrock (slot {l1_slot}): {e}",
            short(&msg)
        ),
        Some(AcceptOutcome::AlreadyApplied) => {}
        None => info!(
            "entry msg {} finalized on Bedrock (slot {l1_slot}): {range}",
            short(&msg)
        ),
    }
}

/// The finality the SDK stream may have missed (a restart between the block and the save):
/// read the finalized L1 blocks from the cursor up to the LIB and apply every inscription of
/// the channel found there. Idempotent with the stream path. Returns how many were new.
pub async fn reconcile_finality(
    node: &NodeHttpClient,
    channel_id: ChannelId,
    state: &Shared,
) -> Result<usize> {
    let Some(cursor) = state.read().expect("state lock").scan_cursor() else {
        return Ok(0);
    };
    let lib = u64::from(
        node.consensus_info()
            .await
            .map_err(|e| anyhow!("consensus info: {e}"))?
            .cryptarchia_info
            .lib_slot,
    );
    let mut applied = 0;
    let mut page_from = cursor.slot + 1;
    while page_from <= lib {
        let page_to = lib.min(page_from + FINALITY_SCAN_PAGE - 1);
        let blocks = node
            .immutable_blocks(Slot::from(page_from), Slot::from(page_to))
            .await
            .map_err(|e| anyhow!("immutable blocks {page_from}..{page_to}: {e}"))?;
        let mut state = state.write().expect("state lock");
        for block in &blocks {
            let l1_slot = u64::from(block.header.slot);
            for tx in &block.transactions {
                for info in channel_inscriptions(tx, channel_id) {
                    let entry = entry_of(&info);
                    state.check_channel_read_from_its_root(&entry)?;
                    let outcome = state.apply_zone_finalized(entry.clone(), l1_slot);
                    if !matches!(outcome, Some(AcceptOutcome::AlreadyApplied)) {
                        report_finalized(&entry, l1_slot, outcome.as_ref());
                        applied += 1;
                    }
                }
            }
        }
        state.save()?;
        page_from = page_to + 1;
    }
    // Everything up to the LIB is read: the next scan starts after it.
    let mut state = state.write().expect("state lock");
    state.scanned_to(lib);
    state.save()?;
    Ok(applied)
}

/// One `BlocksProcessed` block of the Zone SDK on the zone channel: the channel tip holds our
/// batches up to `tip`, the view moved (`channel_update`: an extension, or a conflict whose
/// orphaned batches of ours are published again) and Bedrock finality reached the `finalized`
/// entries, which go into the final tier. A conflict the node does not confirm (its channel
/// tip is still our newest entry) is ignored: the SDK also reports a pending entry it could not
/// see mined as orphaned, and publishing it again would fork our own channel.
pub async fn on_blocks_processed(
    zone_sdk: &mut ZoneSequencer<NodeHttpClient>,
    state: &Shared,
    channel: &ZoneChannel,
    processed: ZoneBlocks<'_>,
    lineage_gap: &mut Option<[u8; 32]>,
) -> Result<()> {
    let ZoneBlocks {
        tip,
        checkpoint,
        channel_update,
        finalized,
    } = processed;
    set_checkpoint(state, checkpoint)?;
    // The channel tip is one of our batches: it and every pending publish before it are in a
    // Bedrock block (an inscription we published is not echoed in `adopted` on a plain chain
    // extension).
    for msg in state.write().expect("state lock").mark_adopted_up_to(tip) {
        info!("batch msg {} adopted on Bedrock (channel tip)", short(&msg));
    }
    match channel_update {
        ChannelUpdate::Extension { adopted } => {
            let entries: Vec<ChannelEntry> = adopted
                .iter()
                .flat_map(|tx| inscriptions_of(tx, channel.id))
                .map(|info| entry_of(&info))
                .collect();
            for entry in &entries {
                info!(
                    "channel entry msg {} adopted on Bedrock",
                    short(&entry.msg.into())
                );
            }
            state
                .write()
                .expect("state lock")
                .apply_zone_extension(entries);
            warn_lineage_gap(state, lineage_gap);
        }
        ChannelUpdate::Conflict { .. } => {
            let newest_held: Option<String> = state
                .read()
                .expect("state lock")
                .zone
                .view()
                .last()
                .map(|entry| hex::encode(<[u8; 32]>::from(entry.msg)));
            if let Some(on_chain) = channel_on_chain(&channel.node_url, channel.id).await?
                && newest_held.is_some_and(|m| m.eq_ignore_ascii_case(&on_chain.tip_message))
            {
                warn!(
                    "the SDK reports a conflict on the channel, but the node's channel tip is \
                     still our newest entry {}..: nothing was dropped, ignored",
                    &on_chain.tip_message[..8]
                );
            } else {
                let canonical: Vec<ChannelEntry> = channel_update
                    .canonical_chain()
                    .into_iter()
                    .flatten()
                    .flat_map(|tx| inscriptions_of(tx, channel.id))
                    .map(|info| entry_of(&info))
                    .collect();
                let (orphaned, publishes) = {
                    let mut state = state.write().expect("state lock");
                    let orphaned = state.apply_zone_conflict(canonical);
                    (orphaned, !state.is_indexer())
                };
                warn_lineage_gap(state, lineage_gap);
                // A reorg orphaned the sequencer's batches: it publishes the same payloads
                // again, in order (a message id commits to the payload, the parent and the
                // signer, so the message is the same one when its parent is unchanged, a new
                // one otherwise). An indexer publishes nothing. The node's inscription bound is
                // read once for them all; unread, they wait in the queue for the tick.
                let max_bytes = if publishes && orphaned.iter().any(|e| e.batch.is_some()) {
                    inscription_bound(zone_sdk).await.ok()
                } else {
                    None
                };
                for entry in orphaned {
                    let Some(batch) = entry.batch else { continue };
                    if publishes {
                        republish(zone_sdk, state, entry.msg.into(), &batch, max_bytes).await?;
                    } else {
                        info!(
                            "batch [{}..{}] msg {} orphaned by a reorg; the sequencer publishes \
                             it again",
                            batch.from_lez_block_id,
                            batch.to_lez_block_id,
                            short(&entry.msg.into())
                        );
                    }
                }
            }
        }
    }
    // Bedrock finality reached entries of the channel: into the final tier.
    for tx in finalized {
        let l1_slot = u64::from(tx.l1_slot);
        for op in &tx.ops {
            let FinalizedOp::Inscription(info) = op else {
                continue;
            };
            let entry = entry_of(info);
            state
                .read()
                .expect("state lock")
                .check_channel_read_from_its_root(&entry)?;
            let outcome = state
                .write()
                .expect("state lock")
                .apply_zone_finalized(entry.clone(), l1_slot);
            report_finalized(&entry, l1_slot, outcome.as_ref());
        }
    }
    state.write().expect("state lock").save()
}

/// Said once per gap in the view's lineage (`last_said` remembers the entry warned about), and
/// once more when the gap is gone.
pub fn warn_lineage_gap(state: &Shared, last_said: &mut Option<[u8; 32]>) {
    let gap = state
        .read()
        .expect("state lock")
        .zone
        .check_for_gaps_in_lineage()
        .map(|gap| (gap.msg.into(), gap.parent.into()));
    match (gap, *last_said) {
        (Some((msg, parent)), said) if said != Some(msg) => {
            warn!(
                "channel entry msg {} chains on {}, which the view does not hold: the lineage \
                 has a gap",
                short(&msg),
                short(&parent)
            );
            *last_said = Some(msg);
        }
        (None, Some(msg)) => {
            info!(
                "the lineage gap before channel entry msg {} is gone",
                short(&msg)
            );
            *last_said = None;
        }
        _ => {}
    }
}

/// Records a publish the SDK accepted and keeps the checkpoint it handed back. A stale one,
/// chained on a parent the view moved past (the SDK's tip fell behind the channel's: it takes
/// the tip from its checkpoint and its own publishes, never from the node), can never land: it
/// is left out of `own_pending`, dropped from the checkpoint's pending publishes, and the
/// checkpoint's tip is set to our parent, so the restart the caller forces (`stale_publish`)
/// starts clean; the SDK itself keeps the stale publish in memory until then.
fn record_published(
    state: &Shared,
    info: &InscriptionInfo,
    mut checkpoint: SequencerCheckpoint,
    batch: &Batch,
) -> Result<PublishRecord> {
    let mut state = state.write().expect("state lock");
    let record = state.record_publish(info.this_msg, info.parent_msg, batch);
    if record == PublishRecord::Stale {
        checkpoint
            .pending_txs
            .retain(|(hash, _)| *hash != info.tx_hash);
        checkpoint.last_msg_id = state.zone.parent();
    }
    state.set_checkpoint(serde_json::to_value(&checkpoint)?);
    state.save()?;
    Ok(record)
}

/// The error that stops the process after a stale publish (`record_published`).
fn stale_publish(state: &NodeState, info: &InscriptionInfo) -> anyhow::Error {
    anyhow!(
        "the Zone SDK published msg {} on parent {} but the channel's tip is {}: the SDK's tip \
         is stale and it keeps that publish in memory; the checkpoint is corrected, a restart \
         publishes on the tip",
        short(&info.this_msg.into()),
        short(&info.parent_msg.into()),
        short(&state.zone.parent().into())
    )
}

/// The node's bound on an inscription for the current era (`max_inscription_size`): read once
/// per publish, it moves with the era.
async fn inscription_bound(zone_sdk: &ZoneSequencer<NodeHttpClient>) -> Result<u32> {
    zone_sdk
        .max_inscription_size()
        .await
        .map_err(|e| anyhow!("the node's inscription bound was not read: {e}"))
}

/// The inscription carrying `batch`, within `max_bytes` (the node's bound for the era).
fn inscription_of(batch: &Batch, max_bytes: u32) -> Result<Inscription> {
    Inscription::try_new(batch.encode_to_vec(), max_bytes).map_err(|e| {
        anyhow!(
            "batch [{}..{}] does not fit one inscription of {max_bytes} bytes: {e:?}",
            batch.from_lez_block_id,
            batch.to_lez_block_id
        )
    })
}

/// Publish `batch` again after a reorg orphaned its message `orphaned` (the same message when
/// its parent is unchanged, a new one otherwise), within `max_bytes` (`None`: the node's bound
/// was not read). A refusal by the SDK is logged and the batch queued: the tick publishes it
/// before any new batch, since its changes left `pending_changes` when it was first published
/// and no new batch carries them.
pub async fn republish(
    zone_sdk: &mut ZoneSequencer<NodeHttpClient>,
    state: &Shared,
    orphaned: [u8; 32],
    batch: &Batch,
    max_bytes: Option<u32>,
) -> Result<()> {
    let inscription = max_bytes
        .ok_or_else(|| anyhow!("the node's inscription bound was not read"))
        .and_then(|max_bytes| inscription_of(batch, max_bytes));
    let published = match inscription {
        Ok(inscription) => zone_sdk
            .handle()
            .publish(inscription)
            .await
            .map_err(|e| anyhow!("{e}")),
        Err(e) => Err(e),
    };
    match published {
        Ok((result, checkpoint)) => {
            let info = result.tx.inscription();
            let record = record_published(state, info, checkpoint, batch)?;
            info!(
                "batch [{}..{}] msg {} orphaned by a reorg, published again as msg {}{}",
                batch.from_lez_block_id,
                batch.to_lez_block_id,
                short(&orphaned),
                short(&info.this_msg.into()),
                describe_record(record)
            );
            if record == PublishRecord::Stale {
                let mut state = state.write().expect("state lock");
                state.queue_republish(batch.clone());
                state.save()?;
                return Err(stale_publish(&state, info));
            }
        }
        Err(e) => {
            warn!(
                "batch [{}..{}] msg {} orphaned by a reorg, publishing it again failed: {e}; \
                 queued, the tick publishes it before any new batch",
                batch.from_lez_block_id,
                batch.to_lez_block_id,
                short(&orphaned)
            );
            let mut state = state.write().expect("state lock");
            state.queue_republish(batch.clone());
            state.save()?;
        }
    }
    Ok(())
}

/// What the loop remembers between blocks, to say things once: how many batches LEZ
/// contradicted at the last warning, whether the last publish failed (the batch did not fit,
/// or the SDK refused it), the lineage gap warned about.
#[derive(Default)]
pub struct TickCounters {
    pub contradicted: usize,
    pub publish_failed: bool,
    pub lineage_gap: Option<[u8; 32]>,
    /// When the Zone SDK last reported a Bedrock block on the zone channel, and on the LEZ
    /// channel (Unix seconds).
    pub zone_block_unix: u64,
    pub lez_block_unix: u64,
    /// The L1 watchdog's state: `None` while blocks flow (`watch_l1`).
    pub l1_silence: Option<L1Silence>,
}

/// Where the L1 watchdog stands in a silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum L1Silence {
    /// Warned at `unix`, the node's height then; the verdict waits for the height to move or
    /// for `L1_SILENCE_DECIDE_SEC`.
    Warned { unix: u64, height: Option<u64> },
    /// The verdict is said; quiet until blocks flow again.
    Decided,
}

/// Waits until the node follows the chain in real time (`phase` Following): a node in its
/// initial block download serves a tip and a LIB that move by hundreds of slots a minute, and
/// the start-up scans and the Zone SDK checkpoints would be taken on them. Says once per phase
/// what the node is doing; polls every 10 seconds.
pub async fn wait_for_following(node: &NodeHttpClient) -> Result<()> {
    let mut said = String::new();
    loop {
        let info = node
            .consensus_info()
            .await
            .map_err(|e| anyhow!("consensus info: {e}"))?;
        let phase = format!("{:?}", info.phase);
        if phase == "Following" {
            return Ok(());
        }
        if phase != said {
            info!(
                "the node is in {phase} (tip height {}, slot {}, LIB slot {}); waiting until it \
                 follows the chain",
                info.cryptarchia_info.height,
                u64::from(info.cryptarchia_info.slot),
                u64::from(info.cryptarchia_info.lib_slot)
            );
            said = phase;
        }
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    }
}

/// The L1 watchdog, every tick. A Zone SDK stream that reports no Bedrock block for
/// `L1_SILENCE_WARN_SEC` while the other does is dead (the SDK reconnects only when the node
/// closes the stream, never on a stalled one): said once, restart the process. Both silent: warns
/// once with the node's slot, height and LIB, then says once whether the node's height moves
/// (Bedrock runs, both streams are dead: restart) or stands for `L1_SILENCE_DECIDE_SEC` (the
/// node, or Bedrock, produces no block: the zone waits). Quiet again once blocks flow.
pub async fn watch_l1(node: &NodeHttpClient, counters: &mut TickCounters) {
    let now = now_unix();
    let zone = now.saturating_sub(counters.zone_block_unix);
    let lez = now.saturating_sub(counters.lez_block_unix);
    if zone.max(lez) < L1_SILENCE_WARN_SEC {
        if counters.l1_silence.take().is_some() {
            info!("Bedrock blocks reach both Zone SDK streams again");
        }
        return;
    }
    if counters.l1_silence == Some(L1Silence::Decided) {
        return;
    }
    if zone.min(lez) < L1_SILENCE_WARN_SEC {
        let (dead, alive) = if zone > lez {
            ("zone", "LEZ")
        } else {
            ("LEZ", "zone")
        };
        warn!(
            "the Zone SDK stream on the {dead} channel reported no Bedrock block for {} min while \
             the {alive} channel's did: that stream is dead, restart this process; said once \
             until blocks flow again",
            zone.max(lez) / 60
        );
        counters.l1_silence = Some(L1Silence::Decided);
        return;
    }
    let info = node.consensus_info().await.ok().map(|i| {
        (
            u64::from(i.cryptarchia_info.slot),
            i.cryptarchia_info.height,
            u64::from(i.cryptarchia_info.lib_slot),
            format!("{:?}", i.phase),
        )
    });
    match counters.l1_silence {
        None => {
            match &info {
                Some((slot, height, lib, phase)) => warn!(
                    "no Bedrock block from the Zone SDK for {} min on both channels; the node's \
                     tip is at slot {slot}, height {height}, LIB slot {lib}, phase {phase}; \
                     whether its height moves is said within {} min",
                    zone.min(lez) / 60,
                    L1_SILENCE_DECIDE_SEC / 60
                ),
                None => warn!(
                    "no Bedrock block from the Zone SDK for {} min on both channels, and the node \
                     does not answer",
                    zone.min(lez) / 60
                ),
            }
            counters.l1_silence = Some(L1Silence::Warned {
                unix: now,
                height: info.map(|i| i.1),
            });
        }
        Some(L1Silence::Warned { unix, height }) => {
            let decided = match (height, info.as_ref()) {
                (Some(first), Some((_, now_height, _, _))) if *now_height > first => {
                    warn!(
                        "the node's height moved {first} -> {now_height} and the Zone SDK still \
                         reports no block: Bedrock runs, both streams are dead, restart this \
                         process; said once until blocks flow again"
                    );
                    true
                }
                _ if now.saturating_sub(unix) >= L1_SILENCE_DECIDE_SEC => {
                    match &info {
                        Some((slot, now_height, _, phase)) => warn!(
                            "the node's height stands at {now_height} (tip slot {slot}, phase \
                             {phase}) for {} min: the node, or Bedrock, produces no block and the \
                             zone waits; said once until blocks flow again",
                            L1_SILENCE_DECIDE_SEC / 60
                        ),
                        None => warn!(
                            "the node does not answer; the zone waits; said once until blocks \
                             flow again"
                        ),
                    }
                    true
                }
                _ => false,
            };
            if decided {
                counters.l1_silence = Some(L1Silence::Decided);
            }
        }
        Some(L1Silence::Decided) => {}
    }
}

/// `PublishRecord` for a log line: nothing for the usual `Extended`, the record otherwise.
fn describe_record(record: PublishRecord) -> String {
    match record {
        PublishRecord::Extended => String::new(),
        PublishRecord::Skipped => " (skipped: it does not apply on our head)".into(),
        PublishRecord::AlreadyInView => " (already in the view)".into(),
        PublishRecord::Stale => " (stale: the parent moved)".into(),
    }
}

/// One tick. The indexer decides what it could not decide before (the final tier moved). The
/// sequencer checks its own statements against the tree, then publishes one batch, with at
/// most one in flight: an orphaned batch whose publish again failed first, else a correction
/// when LEZ contradicts the channel, else a new batch covering the adopted LEZ blocks not
/// covered yet when changes wait or the heartbeat is due. The batch is cut to the node's
/// inscription bound for the current era. `Err` for the state, and for a batch that would not
/// apply on our own head (fatal before anything reaches Bedrock).
pub async fn on_tick(
    zone_sdk: &mut ZoneSequencer<NodeHttpClient>,
    state: &Shared,
    heartbeat_sec: u64,
    counters: &mut TickCounters,
    last_publish_unix: &mut u64,
) -> Result<()> {
    if state.read().expect("state lock").is_indexer() {
        let decided = state.write().expect("state lock").retry_replays();
        if decided > 0 {
            info!("{decided} batch(es) decided now that LEZ finality reached them");
            state.write().expect("state lock").save()?;
        }
        return Ok(());
    }
    warn_contradicted(
        &state.read().expect("state lock"),
        &mut counters.contradicted,
    );
    if state.read().expect("state lock").in_flight().is_some() {
        return Ok(());
    }
    // What to publish, decided before the node is asked anything: a queued batch or a
    // correction as they are, a new batch (`Some(None)`) once the node's bound is known, or
    // nothing (`None`).
    let (queued, planned) = {
        let state = state.read().expect("state lock");
        if let Some(batch) = state.next_republish() {
            (true, Some(Some(batch)))
        } else if let Some(batch) = state.correction_batch() {
            // LEZ contradicts the channel (a Bedrock reorg replaced a LEZ block a batch of
            // ours covered, or a key published a wrong batch): the correction restates the
            // tree from the first wrong batch on.
            let statement = state.zone.head_statement().expect("a statement to correct");
            warn!(
                "the channel's trees at LEZ block {} are not LEZ's: correction batch [{}..{}] \
                 restates them from there ({} changes over {} tree(s)), every root it re-covers \
                 is superseded",
                statement.to_lez_block_id,
                batch.from_lez_block_id,
                batch.to_lez_block_id,
                batch.change_count(),
                batch.entries.len()
            );
            (false, Some(Some(batch)))
        } else {
            let due = state.lineage().is_empty()
                || !state.pending_changes.is_empty()
                || now_unix().saturating_sub(*last_publish_unix) >= heartbeat_sec;
            (false, due.then_some(None))
        }
    };
    let Some(planned) = planned else {
        return Ok(());
    };
    // One node round trip per publish: the era's inscription bound, which also cuts a new batch.
    let max_bytes = match inscription_bound(zone_sdk).await {
        Ok(max_bytes) => max_bytes,
        Err(e) => {
            if !counters.publish_failed {
                warn!("{e}; said once, tried again every poll");
            }
            counters.publish_failed = true;
            return Ok(());
        }
    };
    let batch = match planned {
        Some(batch) => batch,
        None => match state
            .read()
            .expect("state lock")
            .next_batch(max_bytes as usize)
        {
            Some(batch) => batch,
            None => return Ok(()),
        },
    };
    let published = publish_batch(
        zone_sdk,
        state,
        &batch,
        max_bytes,
        last_publish_unix,
        &mut counters.publish_failed,
    )
    .await?;
    if queued && published {
        let mut state = state.write().expect("state lock");
        state.republished();
        state.save()?;
    }
    Ok(())
}

/// The sequencer's own batches that LEZ now contradicts (the tree at `to_lez_block_id` has
/// another root than the batch states), warned once per change of the set.
pub fn warn_contradicted(state: &NodeState, contradicted_count: &mut usize) {
    let contradicted = state.contradicted();
    if contradicted.len() == *contradicted_count {
        return;
    }
    *contradicted_count = contradicted.len();
    for e in contradicted {
        warn!(
            "batch msg {} leaves tree {} at root {} at LEZ block {}, LEZ now gives {}: an \
             indexer parks on it and every later batch",
            short(&e.msg),
            short(&e.tree_id),
            short(&e.stated),
            e.to_lez_block_id,
            short(&e.derived)
        );
    }
}

/// Publish the next batch within `max_bytes` (the node's bound for the era): recorded as in
/// flight and saved with the checkpoint on success, so a restart knows it; `last_publish_unix`
/// restarts the heartbeat. A batch too large for one inscription or a refusal by the SDK is
/// tried again next poll (`Ok(false)`), said once (`failed`) until a publish goes through. A
/// batch that would not apply on our own head is a bug: fatal before anything reaches Bedrock.
pub async fn publish_batch(
    zone_sdk: &mut ZoneSequencer<NodeHttpClient>,
    state: &Shared,
    batch: &Batch,
    max_bytes: u32,
    last_publish_unix: &mut u64,
    failed: &mut bool,
) -> Result<bool> {
    if let Err(e) = state.read().expect("state lock").would_apply(batch) {
        bail!(
            "batch [{}..{}] would not apply on our own head ({e}); stopping before publishing \
             it",
            batch.from_lez_block_id,
            batch.to_lez_block_id
        );
    }
    let inscription = match inscription_of(batch, max_bytes) {
        Ok(inscription) => inscription,
        Err(e) => {
            if !*failed {
                warn!("{e}; said once, tried again every poll");
            }
            *failed = true;
            return Ok(false);
        }
    };
    match zone_sdk.handle().publish(inscription).await {
        Ok((result, checkpoint)) => {
            let info = result.tx.inscription();
            let record = record_published(state, info, checkpoint, batch)?;
            *last_publish_unix = now_unix();
            *failed = false;
            info!(
                "batch [{}..{}] published as msg {} on {}: {}{}",
                batch.from_lez_block_id,
                batch.to_lez_block_id,
                short(&info.this_msg.into()),
                short(&info.parent_msg.into()),
                batch.describe_changes(),
                describe_record(record)
            );
            if record == PublishRecord::Stale {
                return Err(stale_publish(&state.read().expect("state lock"), info));
            }
            // Checked above; a disagreement here means the head moved under the publish.
            if record == PublishRecord::Skipped {
                let error = state
                    .read()
                    .expect("state lock")
                    .zone
                    .view_outcomes()
                    .last()
                    .and_then(|(_, outcome)| outcome.as_ref().err().map(ToString::to_string))
                    .unwrap_or_default();
                bail!(
                    "batch msg {} does not apply on our own head ({error}); stopping instead of \
                     publishing it again",
                    short(&info.this_msg.into())
                );
            }
            Ok(true)
        }
        Err(SeqError::Unavailable { reason }) => {
            if !*failed {
                info!("not ready to publish ({reason}); said once, tried again every poll");
            }
            *failed = true;
            Ok(false)
        }
        Err(e) => {
            if !*failed {
                warn!("publish failed: {e}; said once, tried again every poll");
            }
            *failed = true;
            Ok(false)
        }
    }
}

#[cfg(test)]
mod test {
    use std::sync::{Arc, RwLock};

    use common::{HashType, block::BlockHeader};

    use super::*;
    use crate::lez::Block;

    fn block(block_id: u64) -> Block {
        Block {
            header: BlockHeader {
                block_id,
                prev_block_hash: HashType([block_id as u8 - 1; 32]),
                hash: HashType([block_id as u8; 32]),
                timestamp: 1_000,
            },
            messages: vec![],
            inconsistencies: 0,
            reverted: 0,
        }
    }

    /// A sequencer store with two batches published: msg 1 landed (the tip the node reports),
    /// msg 2 still in flight.
    fn store(mark_adopted: &[[u8; 32]]) -> Shared {
        let mut state = NodeState::open_temporary(false).unwrap();
        state.apply_lez_adopted(&block(1)).unwrap();
        let first = state.next_batch(usize::MAX).unwrap();
        state.record_publish(MsgId::from([1; 32]), MsgId::root(), &first);
        state.apply_lez_adopted(&block(2)).unwrap();
        let second = state.next_batch(usize::MAX).unwrap();
        state.record_publish(MsgId::from([2; 32]), MsgId::from([1; 32]), &second);
        for msg in mark_adopted {
            state.mark_adopted_up_to(*msg);
        }
        Arc::new(RwLock::new(state))
    }

    fn on_chain(tip: [u8; 32]) -> ChannelOnChain {
        ChannelOnChain {
            accredited_keys: vec![hex::encode([7; 32])],
            tip_message: hex::encode(tip),
        }
    }

    #[test]
    fn test_a_sequencer_restarts_with_a_batch_in_flight() {
        // The node's tip is our first batch, the second is in flight: start, one after the tip.
        assert_eq!(
            check_channel_on_chain(&on_chain([1; 32]), &[7; 32], &store(&[[1; 32]]), true).unwrap(),
            1
        );
        // The node's tip is our newest batch: start, nothing after it.
        assert_eq!(
            check_channel_on_chain(&on_chain([2; 32]), &[7; 32], &store(&[[2; 32]]), true).unwrap(),
            0
        );
        // Our second batch counts as adopted here but the node's tip is still the first: a
        // reorg while we were down; the caller reconciles the one entry after the tip.
        let reorged = store(&[[2; 32]]);
        assert_eq!(
            check_channel_on_chain(&on_chain([1; 32]), &[7; 32], &reorged, true).unwrap(),
            1
        );
        {
            let mut state = reorged.write().unwrap();
            state.set_checkpoint(serde_json::json!({
                "last_msg_id": serde_json::to_value(MsgId::from([2; 32])).unwrap(),
                "pending_txs": [{"tx": "x"}],
                "lib": 7
            }));
            assert_eq!(state.reconcile_with_chain([1; 32]), 1);
            assert_eq!(state.zone.view().len(), 1);
            assert_eq!(state.orphaned_count(), 1);
            assert!(state.in_flight().is_none());
            assert_eq!(state.covered_to(), 1);
            let second = state.next_republish().unwrap();
            assert_eq!(second.from_lez_block_id, 2);
            assert!(state.would_apply(&second).is_ok());
            let checkpoint = state.checkpoint().unwrap();
            assert_eq!(
                checkpoint["last_msg_id"],
                serde_json::to_value(MsgId::from([1; 32])).unwrap()
            );
            assert_eq!(checkpoint["pending_txs"], serde_json::json!([]));
            assert_eq!(checkpoint["lib"], 7);
        }
        assert_eq!(
            check_channel_on_chain(&on_chain([1; 32]), &[7; 32], &reorged, true).unwrap(),
            0
        );
        // No checkpoint: the SDK would chain on the root.
        assert!(
            check_channel_on_chain(&on_chain([1; 32]), &[7; 32], &store(&[[1; 32]]), false)
                .is_err()
        );
        // A tip that is not ours, another key.
        assert!(
            check_channel_on_chain(&on_chain([9; 32]), &[7; 32], &store(&[[1; 32]]), true).is_err()
        );
        assert!(
            check_channel_on_chain(&on_chain([1; 32]), &[8; 32], &store(&[[1; 32]]), true).is_err()
        );
        // A channel on chain while the data dir holds no batch; uppercase hex is accepted.
        let empty: Shared = Arc::new(RwLock::new(NodeState::open_temporary(false).unwrap()));
        let refused = check_channel_on_chain(&on_chain([1; 32]), &[7; 32], &empty, true)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("holds no batch"));
        let upper = ChannelOnChain {
            accredited_keys: vec![hex::encode_upper([7; 32])],
            tip_message: hex::encode_upper([2; 32]),
        };
        check_channel_on_chain(&upper, &[7; 32], &store(&[[2; 32]]), true).unwrap();
    }

    /// The lineage gap is said once per gap (the entry remembered), and once more when it is
    /// gone.
    #[test]
    fn test_the_lineage_gap_is_said_once() {
        let state = store(&[[1; 32]]);
        let mut said = None;
        warn_lineage_gap(&state, &mut said);
        assert_eq!(said, None);
        // An entry chained on something the view does not hold.
        let batch = state.read().unwrap().zone.view()[1].batch.clone();
        state
            .write()
            .unwrap()
            .apply_zone_extension(vec![ChannelEntry {
                msg: MsgId::from([5; 32]),
                parent: MsgId::from([4; 32]),
                batch,
            }]);
        warn_lineage_gap(&state, &mut said);
        assert_eq!(said, Some([5; 32]));
        warn_lineage_gap(&state, &mut said);
        assert_eq!(said, Some([5; 32]));
        state.write().unwrap().apply_zone_conflict(vec![]);
        warn_lineage_gap(&state, &mut said);
        assert_eq!(said, None);
    }

    /// An indexer given the sequencer's key reads a channel that key holds (hex in either
    /// case) and refuses one another key holds.
    #[test]
    fn test_an_indexer_refuses_a_channel_another_key_holds() {
        let held_by = |key: String| ChannelOnChain {
            accredited_keys: vec![key],
            tip_message: "00".repeat(32),
        };
        assert!(check_sequencer_key(&held_by(hex::encode([7; 32])), &[7; 32]).is_ok());
        assert!(check_sequencer_key(&held_by(hex::encode_upper([0xab; 32])), &[0xab; 32]).is_ok());
        let refused = check_sequencer_key(&held_by(hex::encode([8; 32])), &[7; 32])
            .unwrap_err()
            .to_string();
        assert!(refused.contains("ZONE_SEQUENCER_KEY"), "{refused}");
        assert!(refused.contains(&hex::encode([8; 32])), "{refused}");
    }
}
