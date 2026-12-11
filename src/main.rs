//! The RLN Membership Zone node (the RLN Membership Zone RFC in logos-lips), on the Logos
//! testnet: one binary, two modes.
//!
//! Both follow two channels on Bedrock through the Zone SDK and nothing else, each kept as a
//! final tier plus a view: the LEZ channel (`lez.rs`), whose inscriptions are the LEZ blocks the
//! registry is mirrored from (`registry.rs`), and the zone channel (`channel.rs`, fed by
//! `publish.rs`), whose inscriptions are the batches (`batch.rs`). The sequencer publishes one
//! batch per change or heartbeat over the LEZ blocks adopted on Bedrock; the indexer publishes
//! nothing and decides every batch against the tree of the LEZ blocks finalized on Bedrock.
//! Both serve the registry over HTTP (`http.rs`).
//!
//! Everything a node must keep lives in `--data-dir` (`state.rs`): `key.hex` (the sequencer's
//! accredited key; an indexer has none, it signs nothing) and the small state files, each
//! written when it changed: `registry.json`, `zone.json`, `final.jsonl`, `lez.json`.

mod batch;
mod channel;
mod http;
mod lez;
mod publish;
mod registry;
mod state;

use std::{
    fs,
    path::PathBuf,
    str::FromStr as _,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use lb_core::mantle::{gas::GasCost, ops::channel::ChannelId};
use lb_key_management_system_service::keys::{ED25519_SECRET_KEY_SIZE, Ed25519Key, ZkPublicKey};
use lb_zone_sdk::{
    CommonHttpClient,
    adapter::NodeHttpClient,
    sequencer::{
        Event as SdkNotice, FundingConfig, SequencerCheckpoint, SequencerConfig, ZoneSequencer,
    },
};
use lee::AccountId;
use rand::{RngCore, thread_rng};
use reqwest::Url;
use rln_layouts::MEMBERSHIP_TREE_DEPTH;
use sha2::{Digest as _, Sha256};
use tracing::{error, info, warn};

use crate::{
    http::{AppState, Shared},
    lez::on_lez_blocks_processed,
    publish::{
        FINALITY_SCAN_SEC, TickCounters, ZoneBlocks, ZoneChannel, channel_on_chain,
        check_channel_on_chain, check_sequencer_key, checkpoint_at_lib, checkpoint_at_slot,
        now_unix, on_blocks_processed, on_tick, reconcile_finality, wait_for_following, watch_l1,
    },
    registry::{Mirror, RegistryId, parse_32, short},
    state::NodeState,
};

/// The registration program on the testnet LEZ (deployment `testnet-v04-2`): its account id,
/// base58.
const DEFAULT_REGISTRATION_PROGRAM: &str = "8Yfj5KAZDD9N8Q1rd4wguencJfuKbtNNBWndvJSLFgCc";
/// The registries of that deployment, `relay` then `mix`, each `logos:<reference>:<config PDA
/// hex>`: the testnet Zone channel carries both.
const DEFAULT_REGISTRY_ID: &str = "logos:testnet:b6dce6eab0e4ead882f588a25770c29f4c8d1887568efc80f5b1fc76e662660a,\
     logos:testnet:c8a324073119e850d05f91d6fe1b611b03c60e302e504a641ed5d28ee43f27b8";
/// The LEZ channel on Bedrock (one inscription per LEZ block) on the testnet 0.4.
const LEZ_CHANNEL_ID_HEX: &str = "0404040404040404040404040404040404040404040404040404040404040404";

/// What this binary is: the one sequencer of the zone, or an indexer that trusts nobody.
#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum Mode {
    /// Publish batches over the LEZ blocks adopted on Bedrock, serve the API.
    Sequencer,
    /// Decide every batch of the channel against the tree of the LEZ blocks finalized on
    /// Bedrock, serve the API. No accredited key, no funds, no publishing.
    Indexer,
}

#[derive(Parser, Debug)]
#[command(about = "RLN Membership Zone node: sequencer or indexer, with an HTTP registry API")]
struct Args {
    /// `sequencer` publishes the batches, `indexer` reads and decides them.
    #[arg(long, value_enum, default_value_t = Mode::Sequencer, env = "MODE")]
    mode: Mode,
    /// Logos Blockchain node HTTP API (no auth, local).
    #[arg(long, default_value = "http://127.0.0.1:8080", env = "BEDROCK_URL")]
    bedrock_url: String,
    /// Node wallet key paying the Mantle transaction fees (64 hex); the sequencer needs it.
    #[arg(long, env = "FUNDING_PK")]
    funding_pk: Option<String>,
    /// Hard cap per publish, in atomic units.
    #[arg(long, default_value_t = 1_000_000, env = "MAX_TX_FEE")]
    max_tx_fee: u64,
    /// Reserve over the mandatory fee, in percent; the excess becomes the tip that ranks the
    /// transaction in a congested mempool. The Zone SDK default is 12.
    #[arg(long, default_value_t = 12, env = "PRIORITY_FEE_PERCENT")]
    priority_fee_percent: u64,
    /// Key and state files live here.
    #[arg(long, default_value = "data", env = "DATA_DIR")]
    data_dir: PathBuf,
    /// HTTP API bind address.
    #[arg(long, default_value = "127.0.0.1:3000", env = "HTTP_ADDR")]
    http_addr: String,
    /// Name of the zone channel: its id is `sha256(name)`.
    #[arg(
        long,
        default_value = "rln-membership-zone:testnet:v0.4-3",
        env = "ZONE_CHANNEL_NAME"
    )]
    zone_channel_name: String,
    /// Zone channel id (64 hex), overriding `--zone-channel-name`.
    #[arg(long, env = "ZONE_CHANNEL_ID")]
    zone_channel_id: Option<String>,
    /// The LEZ channel on Bedrock (64 hex): the LEZ blocks come from its inscriptions, through
    /// the Zone SDK.
    #[arg(long, default_value = LEZ_CHANNEL_ID_HEX, env = "LEZ_CHANNEL_ID")]
    lez_channel_id: String,
    /// The Bedrock slot of the LEZ channel's genesis: a fresh store reads the LEZ channel from
    /// there (the registry's `Initialize` must be after it).
    #[arg(long, env = "LEZ_FIRST_SLOT")]
    lez_first_slot: u64,
    /// The Bedrock slot a node with no Zone SDK checkpoint reads a Zone channel that is already
    /// on chain from (an indexer on a fresh data dir): before the channel's first message.
    /// `LEZ_FIRST_SLOT` when not set.
    #[arg(long, env = "ZONE_FIRST_SLOT")]
    zone_first_slot: Option<u64>,
    /// The sequencer's channel key (64 hex, the Zone channel's accredited key), for an
    /// indexer: it refuses a channel another key holds. The sequencer logs its own at start
    /// and serves it at `/`.
    #[arg(long, env = "ZONE_SEQUENCER_KEY")]
    zone_sequencer_key: Option<String>,
    /// The registration program's account id (base58, as LEZ prints it).
    #[arg(long, default_value = DEFAULT_REGISTRATION_PROGRAM, env = "REGISTRATION_PROGRAM")]
    registration_program: String,
    /// The registries the Zone channel carries, `logos:<reference>:<64 hex of its config PDA>`
    /// each, separated by commas: every node of the channel is given the same set.
    #[arg(
        long,
        default_value = DEFAULT_REGISTRY_ID,
        env = "REGISTRY_ID",
        value_delimiter = ','
    )]
    registry_id: Vec<String>,
    /// Drop the mirrored registry and read it again from the LEZ channel, keeping the zone
    /// channel state and its Zone SDK checkpoint: after a decoder change.
    #[arg(long, env = "REBUILD_TREE")]
    rebuild_tree: bool,
    /// Seconds between publish checks (the sequencer) or decisions (the indexer).
    #[arg(long, default_value_t = 10, env = "POLL_SEC")]
    poll_sec: u64,
    /// Publish an empty batch after this long without one.
    #[arg(long, default_value_t = 3_600, env = "HEARTBEAT_SEC")]
    heartbeat_sec: u64,
    /// LIB slots a published transaction may stay unmined before the Zone SDK re-funds it
    /// under a new transaction hash (same message id); 0 disables. 300 like the LEZ sequencer:
    /// Bedrock re-prices storage gas at every epoch rotation and a transaction pays the price
    /// of the epoch that mines it, so a batch pending across a rotation is dropped for good
    /// and only a re-funded one lands; a slow one re-funded by mistake is harmless (both take
    /// the same lineage slot, the first to land wins). The mempool is FIFO with a 9 h TTL, so
    /// the window costs a re-funded batch its place in the queue, nothing else.
    #[arg(long, default_value_t = 300, env = "STALE_REFUND_SLOTS")]
    stale_refund_slots: u64,
}

fn parse_funding_pk(hex_str: &str) -> Result<ZkPublicKey> {
    let trimmed = hex_str.trim().trim_start_matches("0x");
    for candidate in [trimmed.to_owned(), format!("0x{trimmed}")] {
        if let Ok(pk) = serde_json::from_value::<ZkPublicKey>(serde_json::Value::String(candidate))
        {
            return Ok(pk);
        }
    }
    Err(anyhow!(
        "FUNDING_PK is not a valid field-element hex string"
    ))
}

/// The funding of a reader of a channel it is not accredited on: it never publishes, so it
/// never pays; the funding key is a name to the SDK.
fn unfunded() -> Result<FundingConfig> {
    Ok(FundingConfig {
        funding_pk: parse_funding_pk(&"00".repeat(32))?,
        change_pk: None,
        max_tx_fee: GasCost::new(0),
        priority_fee_percent: 0,
    })
}

/// A key that signs nothing: the Zone SDK wants one per instance, a reader of a channel it is
/// not accredited on never uses it. Fresh on every start, never written.
fn reader_key() -> Ed25519Key {
    let mut key_bytes = [0u8; ED25519_SECRET_KEY_SIZE];
    thread_rng().fill_bytes(&mut key_bytes);
    Ed25519Key::from_bytes(&key_bytes)
}

/// The sequencer's accredited key: created on first start (readable by its owner only), read
/// back after.
fn load_or_create_key(path: &PathBuf) -> Result<Ed25519Key> {
    let mut key_bytes = [0u8; ED25519_SECRET_KEY_SIZE];
    if path.exists() {
        let text = fs::read_to_string(path)?;
        key_bytes = parse_32(&text, "key.hex")?;
    } else {
        thread_rng().fill_bytes(&mut key_bytes);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(path)
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, hex::encode(key_bytes).as_bytes())
            })
            .with_context(|| format!("write {}", path.display()))?;
        info!("new key written to {}", path.display());
    }
    Ok(Ed25519Key::from_bytes(&key_bytes))
}

/// A Zone SDK checkpoint kept as JSON in the state, read back.
fn stored_checkpoint(value: Option<&serde_json::Value>) -> Result<Option<SequencerCheckpoint>> {
    value
        .map(|c| serde_json::from_value(c.clone()))
        .transpose()
        .context("a Zone SDK checkpoint in the state")
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,zone=info,logos_blockchain=error".into()),
        )
        .init();
    let args = Args::parse();
    fs::create_dir_all(&args.data_dir)?;
    let indexer = args.mode == Mode::Indexer;

    // The registries mirrored: the program and the config PDAs named on the command line.
    let registration = AccountId::from_str(args.registration_program.trim())
        .map_err(|e| anyhow!("REGISTRATION_PROGRAM is not a base58 account id: {e}"))?;
    let registry_ids = RegistryId::parse_set(&args.registry_id)?;
    let configs: Vec<AccountId> = registry_ids.iter().map(RegistryId::config).collect();
    let lez_channel_id = ChannelId::from(parse_32(&args.lez_channel_id, "LEZ_CHANNEL_ID")?);

    // The state under the data dir, with the zone channel and both checkpoints.
    let state: Shared = Arc::new(RwLock::new(NodeState::open(
        &args.data_dir,
        registration,
        &configs,
        args.rebuild_tree,
        indexer,
    )?));

    // The channel id is any 32 bytes nobody has written to yet: the key signing the first
    // inscription becomes its accredited key. A name hashes to a stable, readable choice.
    let channel_id = ChannelId::from(match &args.zone_channel_id {
        Some(id) => parse_32(id, "ZONE_CHANNEL_ID")?,
        None => Sha256::digest(args.zone_channel_name.as_bytes()).into(),
    });
    let node_url: Url = args.bedrock_url.parse().context("invalid BEDROCK_URL")?;
    let node = NodeHttpClient::new(CommonHttpClient::new(None), node_url.clone());
    wait_for_following(&node).await?;
    // A wrong LEZ channel would be silent (an empty channel reads as a registry with no
    // Initialize), so the LEZ channel must be on chain before anything starts.
    if channel_on_chain(&node_url, lez_channel_id).await?.is_none() {
        bail!(
            "LEZ channel {} is not on chain at {node_url}: is LEZ_CHANNEL_ID the LEZ channel of \
             this network?",
            hex::encode(lez_channel_id.as_ref())
        );
    }

    // HTTP API, the same in both modes.
    // The Zone SDK on the node: the sequencer with its accredited key and the wallet key that
    // pays; the indexer with a throwaway key, since it only reads (it never funds a
    // transaction either, the funding key is a name to the SDK).
    let signing_key = if indexer {
        reader_key()
    } else {
        load_or_create_key(&args.data_dir.join("key.hex"))?
    };
    // The key the channel must be held by: the sequencer's own, the one an indexer was given.
    let sequencer_key: Option<[u8; 32]> = if indexer {
        args.zone_sequencer_key
            .as_deref()
            .map(|key| parse_32(key, "ZONE_SEQUENCER_KEY"))
            .transpose()?
    } else {
        Some(signing_key.public_key().to_bytes())
    };
    let app = AppState {
        state: state.clone(),
        registries: registry_ids.clone(),
        registration_program: registration.to_string(),
        zone_channel_id: hex::encode(channel_id.as_ref()),
        lez_channel_id: hex::encode(lez_channel_id.as_ref()),
        sequencer_key: sequencer_key.map(hex::encode),
        mode: format!("{:?}", args.mode).to_lowercase(),
    };
    let listener = tokio::net::TcpListener::bind(&args.http_addr)
        .await
        .with_context(|| format!("bind {}", args.http_addr))?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, http::router(app)).await {
            error!("http server stopped: {e}");
        }
    });

    let funding_pk = match (&args.funding_pk, indexer) {
        (Some(pk), _) => parse_funding_pk(pk)?,
        (None, true) => unfunded()?.funding_pk,
        (None, false) => bail!("FUNDING_PK is required to run the sequencer"),
    };
    let funding = FundingConfig {
        funding_pk,
        change_pk: None,
        max_tx_fee: GasCost::new(args.max_tx_fee),
        priority_fee_percent: args.priority_fee_percent,
    };
    let checkpoint = stored_checkpoint(state.read().expect("state lock").checkpoint())?;
    let resumed = checkpoint.is_some();
    let channel = channel_on_chain(&node_url, channel_id).await?;
    let checkpoint = match &channel {
        Some(channel) => {
            if indexer {
                if let Some(expected) = &sequencer_key {
                    check_sequencer_key(channel, expected)?;
                }
                match checkpoint {
                    Some(checkpoint) => Some(checkpoint),
                    // A fresh data dir on a channel that has messages: without a checkpoint
                    // the SDK walks the channel's finalized history from the chain's genesis,
                    // 100 slots a page (tens of minutes on the testnet, more every day). It
                    // starts at the slot configured instead; the first finalized entry read
                    // must then be the channel's first (`check_channel_read_from_its_root`).
                    None => {
                        let first_slot = args.zone_first_slot.unwrap_or(args.lez_first_slot);
                        let checkpoint =
                            checkpoint_at_slot(&node, first_slot, "ZONE_FIRST_SLOT").await?;
                        let slot = u64::from(checkpoint.lib_slot);
                        info!(
                            "chain: channel on chain (tip {}..), fresh data dir: read from \
                             Bedrock slot {slot} on",
                            &channel.tip_message[..channel.tip_message.len().min(8)]
                        );
                        // The finality scan starts where the SDK does.
                        state.write().expect("state lock").seed_scan_cursor(slot);
                        Some(checkpoint)
                    }
                }
            } else {
                let after = check_channel_on_chain(
                    channel,
                    &signing_key.public_key().to_bytes(),
                    &state,
                    resumed,
                )?;
                if after == 0 {
                    // The chain's tip is the parent of the next publish; the SDK takes it from
                    // the checkpoint alone, so the checkpoint says what the chain says.
                    let tip = parse_32(&channel.tip_message, "channel tip")?;
                    let mut state = state.write().expect("state lock");
                    let dropped = state.drop_pending_not_in_view();
                    if dropped > 0 {
                        warn!(
                            "{dropped} publish(es) of ours recorded in flight never chained on \
                             the channel (stale, from an earlier run): dropped"
                        );
                    }
                    let (aligned, pending_dropped) = state.align_checkpoint_tip(tip);
                    if aligned {
                        warn!(
                            "the Zone SDK checkpoint's tip was not the channel's tip {} on chain: \
                             corrected, the next batch chains on the tip",
                            short(&tip)
                        );
                    }
                    if pending_dropped > 0 {
                        // Every restart with batches on the channel that are not final yet:
                        // the SDK still tracks them, the channel's tip on chain is past them.
                        info!(
                            "{pending_dropped} publish(es) the Zone SDK checkpoint still \
                             tracked while nothing of ours is in flight (in a Bedrock block \
                             and not final yet, or left by an earlier run): untracked, the \
                             next batch chains on the channel's tip"
                        );
                    }
                    if dropped > 0 || aligned || pending_dropped > 0 {
                        state.save()?;
                    }
                    stored_checkpoint(state.checkpoint())?
                } else {
                    // Entries of ours the chain does not hold any more: orphaned, published
                    // again by the tick; the SDK checkpoint moves back to the tip.
                    let tip = parse_32(&channel.tip_message, "channel tip")?;
                    let mut state = state.write().expect("state lock");
                    let orphaned = state.reconcile_with_chain(tip);
                    state.save()?;
                    warn!(
                        "{orphaned} batch(es) of ours after the channel tip {} are not on \
                         chain: orphaned, published again at the next tick, the Zone SDK \
                         checkpoint moved back to the tip",
                        short(&tip)
                    );
                    stored_checkpoint(state.checkpoint())?
                }
            }
        }
        // No message of the channel on chain: nothing to walk, start at the LIB. A batch of
        // ours still in flight is the one thing a stored checkpoint knows better.
        None if state.read().expect("state lock").in_flight().is_none() => {
            info!("chain: channel not on chain yet; the first batch creates it");
            let checkpoint = checkpoint_at_lib(&node).await?;
            // The finality scan starts where the SDK does.
            state
                .write()
                .expect("state lock")
                .seed_scan_cursor(u64::from(checkpoint.lib_slot));
            Some(checkpoint)
        }
        None => checkpoint,
    };
    let sdk_config = SequencerConfig {
        stale_refund_slots: args.stale_refund_slots,
        ..SequencerConfig::new(funding)
    };
    let mut zone_sdk = ZoneSequencer::init_with_config(
        channel_id,
        signing_key,
        node.clone(),
        sdk_config,
        checkpoint,
    );

    // The Zone SDK on the LEZ channel, read-only: a throwaway key, nothing to fund, and the
    // checkpoint the last run saved with the registry (the SDK backfills the LEZ channel from
    // its LIB); a fresh store starts at `LEZ_FIRST_SLOT`.
    let stored = stored_checkpoint(state.read().expect("state lock").lez_checkpoint())?;
    let lez_checkpoint = match stored {
        Some(checkpoint) => checkpoint,
        None => {
            let checkpoint =
                checkpoint_at_slot(&node, args.lez_first_slot, "LEZ_FIRST_SLOT").await?;
            info!(
                "lez: fresh store, the LEZ channel is read from Bedrock slot {} on",
                u64::from(checkpoint.lib_slot)
            );
            checkpoint
        }
    };
    let mut lez_sdk = ZoneSequencer::init_with_config(
        lez_channel_id,
        reader_key(),
        node.clone(),
        SequencerConfig::new(unfunded()?),
        Some(lez_checkpoint),
    );

    {
        let state = state.read().expect("state lock");
        info!(
            "RLN Membership Zone {}",
            if indexer { "indexer" } else { "sequencer" }
        );
        info!("node: {node_url}");
        info!(
            "channel: {} ({})",
            hex::encode(channel_id.as_ref()),
            args.zone_channel_id.as_deref().map_or_else(
                || format!("sha256 of {:?}", args.zone_channel_name),
                |_| "given".into()
            )
        );
        info!(
            "program: {registration}, {} registr{} on this channel, depth {MEMBERSHIP_TREE_DEPTH}",
            registry_ids.len(),
            if registry_ids.len() == 1 { "y" } else { "ies" }
        );
        for registry_id in &registry_ids {
            info!(
                "registry: {}, tree_id {}",
                registry_id.canonical(),
                state
                    .head()
                    .mirror(&registry_id.config())
                    .and_then(Mirror::tree_id)
                    .map_or("not read yet".into(), hex::encode)
            );
        }
        info!(
            "lez: channel {} on Bedrock through the Zone SDK (adopted blocks at the head, \
             finalized ones decided on); final tier at LEZ block {}, head at {}",
            hex::encode(lez_channel_id.as_ref()),
            state.lez.final_registry().lez_block_id,
            state.head().lez_block_id
        );
        info!("http: http://{}", args.http_addr);
        info!(
            "data: {} ({})",
            args.data_dir.display(),
            state
                .state_sizes()
                .iter()
                .map(|(name, size)| format!("{name} {} KB", size / 1024))
                .collect::<Vec<_>>()
                .join(", ")
        );
        info!(
            "channel: {} final (final msg {}), {} in view, covered to LEZ block {}{}",
            state.zone.final_entries().len(),
            short(&state.zone.final_msg().into()),
            state.zone.view().len(),
            state.covered_to(),
            if resumed { " (checkpoint resumed)" } else { "" }
        );
        if let Some(stall) = state.zone.stall() {
            warn!(
                "the final tier is frozen at batch msg {} (Bedrock slot {}): {}; {} \
                 batch(es) parked after it",
                short(&stall.msg),
                stall.l1_slot,
                stall.error,
                stall.orphans_since
            );
        }
    }
    if let Some(msg) = state.read().expect("state lock").in_flight() {
        info!(
            "batch msg {} still in flight from the previous run; no new batch until it lands",
            short(&msg)
        );
    }
    match (&sequencer_key, indexer) {
        (Some(key), false) => info!(
            "channel key: {} (give it to the indexers as ZONE_SEQUENCER_KEY)",
            hex::encode(key)
        ),
        (Some(key), true) => info!(
            "channel key: {} expected (ZONE_SEQUENCER_KEY): a channel another key holds is \
             refused",
            hex::encode(key)
        ),
        (None, _) => warn!(
            "no ZONE_SEQUENCER_KEY: this indexer reads the channel whoever holds it (the first \
             inscription on a channel name owns it); set it to the sequencer's channel key"
        ),
    }
    // An indexer that started before the channel existed checks its holder once it does.
    let mut key_checked = !indexer || sequencer_key.is_none() || channel.is_some();
    info!("waiting for the Zone SDK to be ready...");

    let zone_channel = ZoneChannel {
        node_url: node_url.clone(),
        id: channel_id,
    };
    let mut ready = false;
    let mut lez_ready = false;
    let mut counters = TickCounters {
        zone_block_unix: now_unix(),
        lez_block_unix: now_unix(),
        ..TickCounters::default()
    };
    let channel_view = zone_sdk.subscribe_channel_view();
    let mut last_publish_unix = now_unix();
    let mut tick = tokio::time::interval(Duration::from_secs(args.poll_sec.max(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut finality_tick = tokio::time::interval(Duration::from_secs(FINALITY_SCAN_SEC));
    finality_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The L1 watchdog runs from the start, before the SDK is ready: a node that produces no
    // block never makes it ready.
    let mut watchdog_tick = tokio::time::interval(Duration::from_secs(args.poll_sec.max(1)));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // The state is saved whatever ends the loop: Ctrl-C, or an error out of an arm.
    let outcome: Result<()> = async {
        loop {
            // rustfmt does not reach into `select!`: every arm is one call, the work is in
            // `publish::on_*` and `lez::on_*`.
            tokio::select! {
                notice = zone_sdk.next_event() => match notice {
                    SdkNotice::Ready => {
                        if !ready {
                            info!("ready");
                        }
                        ready = true;
                    }
                    SdkNotice::BlocksProcessed { checkpoint, channel_update, finalized, .. } => {
                        counters.zone_block_unix = now_unix();
                        if !key_checked
                            && let Some(expected) = &sequencer_key
                            && let Some(on_chain) = channel_on_chain(&node_url, channel_id).await?
                        {
                            check_sequencer_key(&on_chain, expected)?;
                            key_checked = true;
                        }
                        let tip: [u8; 32] = channel_view.borrow().tip_message.into();
                        on_blocks_processed(
                            &mut zone_sdk,
                            &state,
                            &zone_channel,
                            ZoneBlocks { tip, checkpoint: &checkpoint, channel_update: &channel_update, finalized: &finalized },
                            &mut counters.lineage_gap,
                        )
                        .await?;
                    }
                    _ => {}
                },
                notice = lez_sdk.next_event() => match notice {
                    SdkNotice::Ready => {
                        if !lez_ready {
                            info!("LEZ channel ready");
                        }
                        lez_ready = true;
                    }
                    SdkNotice::BlocksProcessed { checkpoint, channel_update, finalized, .. } => {
                        counters.lez_block_unix = now_unix();
                        on_lez_blocks_processed(
                            &state,
                            lez_channel_id,
                            &registration,
                            &configs,
                            &checkpoint,
                            &channel_update,
                            &finalized,
                        )?;
                    }
                    _ => {}
                },
                _ = tick.tick(), if ready && lez_ready => {
                    on_tick(
                        &mut zone_sdk,
                        &state,
                        args.heartbeat_sec,
                        &mut counters,
                        &mut last_publish_unix,
                    )
                    .await?;
                }
                _ = watchdog_tick.tick() => watch_l1(&node, &mut counters).await,
                _ = finality_tick.tick(), if ready => {
                    match reconcile_finality(&node, channel_id, &state).await {
                        Ok(0) => {}
                        Ok(n) => info!("finality scan: {n} entry(ies) the stream had missed"),
                        Err(e) => warn!("finality scan failed: {e}"),
                    }
                }
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        Ok(())
    }
    .await;
    let saved = state.write().expect("state lock").save();
    outcome.and(saved)?;
    info!("stopped; state in {}", args.data_dir.display());
    Ok(())
}
