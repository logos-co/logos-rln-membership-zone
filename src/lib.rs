//! The RLN Membership Zone node (the RLN Membership Zone RFC in logos-lips), on the Logos
//! testnet: one library, one binary (`zone`, `main.rs`), two modes (`node.rs`).
//!
//! Both follow two channels on Bedrock through the Zone SDK and nothing else, each kept as a
//! final tier plus a view: the LEZ channel (`lez.rs`), whose inscriptions are the LEZ blocks the
//! registry is mirrored from (`registry.rs`), and the zone channel (`channel.rs`, fed by
//! `publish.rs`), whose inscriptions are the batches (`batch.rs`) it replays on trees that
//! share their nodes (`tree.rs`). The sequencer publishes one
//! batch per change or heartbeat over the LEZ blocks adopted on Bedrock; the indexer publishes
//! nothing and decides every batch against the tree of the LEZ blocks finalized on Bedrock.
//! Both serve the registry over HTTP (`http.rs`).
//!
//! Everything a node must keep lives in `--data-dir` (`state.rs`): `key.hex` (the sequencer's
//! accredited key; an indexer has none, it signs nothing) and the small state files, each
//! written when it changed: `registry.json`, `zone.json`, `final.jsonl`, `lez.json`.

pub mod batch;
pub mod channel;
pub mod http;
pub mod lez;
pub mod node;
pub mod publish;
pub mod registry;
pub mod state;
pub mod tree;
