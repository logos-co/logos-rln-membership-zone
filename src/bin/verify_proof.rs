//! Verify an RLN proof (`generate_proof`'s file) against the valid-root window the zone
//! node serves: its `GET /roots/{window_size}` answer, the newest roots (at the membership
//! tree's depth) with the batches that carried them to Bedrock, handed in as JSON (`--roots`,
//! `ZONE_ROOTS`) or fetched from `--zone-url`. This is the validator side of a Module: the proof
//! is valid when the zkSNARK verifies and its root is one of the window (the tree is at the
//! depth of Zerokit's circuit, so the zone's roots are the proofs' roots). A root counts once a
//! batch carries it; with `--finalized-only`, once that batch is finalized on Bedrock.
//!
//! ```bash
//! ZONE_ROOTS=$(curl -s localhost:3000/roots/5) \
//!     cargo run --bin verify_proof -- --proof proof.json [--finalized-only]
//! ```
//!
//! Exit code 0 when the proof verifies, 1 when it does not, 2 on an error.

use std::{fs, path::PathBuf, process::ExitCode};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::Parser;
use rln::prelude::{
    CanonicalDeserialize, CanonicalSerialize, DEFAULT_TREE_DEPTH, Fr, Hasher, PoseidonHash, Proof,
    RLNBuilder, RLNProofValues, default_graph_single, default_zkey_single, hash_to_field_le,
};
use serde::Deserialize;

#[derive(Parser)]
#[command(about = "Verify an RLN proof against the roots a zone node serves")]
struct Args {
    /// The zone's `/roots/{window_size}` answer, as JSON; fetched from `zone_url` when absent.
    #[arg(long, env = "ZONE_ROOTS", hide_env_values = true)]
    roots: Option<String>,
    /// A zone node's HTTP API (sequencer or indexer), asked when no `roots` are given.
    #[arg(long, default_value = "http://127.0.0.1:3000", env = "ZONE_URL")]
    zone_url: String,
    /// The registry whose roots are asked for, as the zone names it (its registry id, its
    /// config PDA in hex or its `tree_id` in hex): needed when the zone carries several.
    #[arg(long, env = "ZONE_REGISTRY")]
    registry: Option<String>,
    /// The proof file `generate_proof` wrote.
    #[arg(long, default_value = "proof.json")]
    proof: PathBuf,
    /// How many of the newest roots count as valid, when they are fetched.
    #[arg(long, default_value_t = 5)]
    window_size: usize,
    /// Count only the roots whose batch is finalized on Bedrock (hours behind); otherwise every
    /// root a batch carries counts, finalized or not. The LEZ head's root (in no batch yet) never
    /// counts.
    #[arg(long)]
    finalized_only: bool,
}

/// The fields of `generate_proof`'s file the verifier reads.
#[derive(Deserialize)]
struct ProofFile {
    signal: String,
    epoch: String,
    rln_identifier: String,
    zone_root: String,
    proof: String,
    proof_values: String,
}

/// The zone's `/roots/{window_size}` answer, the fields read.
#[derive(Deserialize)]
struct Roots {
    /// The membership tree's depth, the roots' depth.
    depth: usize,
    head: Head,
    roots: Vec<RootEntry>,
    /// The memberships slashed since the oldest root served.
    #[serde(default)]
    slashed: Vec<Slashed>,
}

#[derive(Deserialize)]
struct Slashed {
    /// The identity secret the `Slash` revealed, hex little-endian.
    identity_secret: String,
}

#[derive(Deserialize)]
struct Head {
    lez_block_id: u64,
    root: String,
}

#[derive(Deserialize)]
struct RootEntry {
    root: String,
    to_lez_block_id: u64,
    /// The batches that carried the root, the producing one first.
    batches: Vec<BatchEntry>,
}

#[derive(Deserialize)]
struct BatchEntry {
    /// The Zone SDK's word for where the batch stands on Bedrock: `pending`, `adopted` or
    /// `finalized`.
    channel_status: String,
}

impl BatchEntry {
    fn is_finalized(&self) -> bool {
        self.channel_status == "finalized"
    }
}

impl RootEntry {
    /// Whether the root counts: a batch carries it, finalized when asked.
    fn counts(&self, finalized_only: bool) -> bool {
        self.batches
            .first()
            .is_some_and(|b| b.is_finalized() || !finalized_only)
    }

    fn describe(&self) -> String {
        match self.batches.first() {
            Some(b) if b.is_finalized() => "finalized on Bedrock".into(),
            Some(b) => format!("in a batch, {} on Bedrock", b.channel_status),
            None => "in no batch".into(),
        }
    }
}

fn fr_from_hex(hex: &str, what: &str) -> Result<Fr> {
    let bytes =
        hex::decode(hex.trim_start_matches("0x")).with_context(|| format!("{what}: not hex"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("{what}: not 32 bytes"))?;
    Fr::deserialize_compressed(&bytes[..]).with_context(|| format!("{what}: not a field element"))
}

fn fr_to_hex(fr: &Fr) -> String {
    let mut out = [0u8; 32];
    fr.serialize_compressed(&mut out[..])
        .expect("an Fr is 32 bytes");
    hex::encode(out)
}

async fn run(args: &Args) -> Result<bool> {
    let file: ProofFile = serde_json::from_slice(
        &fs::read(&args.proof).with_context(|| format!("read {}", args.proof.display()))?,
    )
    .context("proof file")?;
    let proof = Proof::deserialize_compressed(
        hex::decode(&file.proof)
            .context("proof: not hex")?
            .as_slice(),
    )
    .context("proof")?;
    let values = RLNProofValues::deserialize_compressed(
        hex::decode(&file.proof_values)
            .context("proof values: not hex")?
            .as_slice(),
    )
    .context("proof values")?;

    // What the verifier recomputes itself from the public inputs it was given.
    let x = hash_to_field_le(file.signal.as_bytes());
    let external_nullifier = Hasher::<PoseidonHash>::hash_pair(
        hash_to_field_le(file.epoch.as_bytes()),
        hash_to_field_le(file.rln_identifier.as_bytes()),
    );
    if values.external_nullifier() != external_nullifier {
        println!("the proof's external nullifier is not the one of this epoch and identifier");
        return Ok(false);
    }

    let window: Roots = match &args.roots {
        Some(json) => serde_json::from_str(json).context("roots JSON")?,
        None => {
            let url = format!(
                "{}/roots/{}{}",
                args.zone_url.trim_end_matches('/'),
                args.window_size,
                args.registry
                    .as_deref()
                    .map(|registry| format!("?registry={registry}"))
                    .unwrap_or_default()
            );
            let response = reqwest::get(&url)
                .await
                .with_context(|| format!("GET {url}"))?;
            if !response.status().is_success() {
                bail!(
                    "{url}: {} {}",
                    response.status(),
                    response.text().await.unwrap_or_default()
                );
            }
            response
                .json()
                .await
                .with_context(|| format!("{url}: unexpected answer"))?
        }
    };
    if window.depth != DEFAULT_TREE_DEPTH {
        bail!(
            "the zone's tree is of depth {}, the circuit's of depth {DEFAULT_TREE_DEPTH}",
            window.depth
        );
    }
    let valid_roots = window
        .roots
        .iter()
        .filter(|e| e.counts(args.finalized_only))
        .map(|e| fr_from_hex(&e.root, "root"))
        .collect::<Result<Vec<_>>>()?;
    println!(
        "zone at LEZ block {}: {} root(s) in the window, {} carried by a batch{}",
        window.head.lez_block_id,
        window.roots.len(),
        valid_roots.len(),
        if args.finalized_only {
            " finalized on Bedrock"
        } else {
            ""
        }
    );
    // Where the proof's root stands, said before the outcome so a refusal reads with its cause.
    let root = fr_to_hex(&values.root());
    match window.roots.iter().find(|e| e.root == root) {
        Some(entry) => {
            println!(
                "proof root {root} = the zone's root to LEZ block {} ({})",
                entry.to_lez_block_id,
                entry.describe()
            );
            if !entry.counts(args.finalized_only) {
                println!(
                    "that root is not offered to the verifier{}, so the proof is refused until \
                     its batch gets there",
                    if args.finalized_only {
                        " (--finalized-only)"
                    } else {
                        ""
                    }
                );
            }
        }
        None if window.head.root == root => {
            println!(
                "proof root {root} is the zone's root at its LEZ head, in no batch yet: the proof \
             is refused until a batch carries it"
            )
        }
        None => println!(
            "proof root {root} is not in the window (taken at the zone's root {})",
            file.zone_root
        ),
    }

    if !root_is_accepted(&valid_roots, &values.root()) {
        if valid_roots.is_empty() {
            println!("no root in the window counts: the proof is refused");
        } else {
            println!(
                "the proof's root is none of the {} root(s) the verifier accepts: the proof is \
                 refused",
                valid_roots.len()
            );
        }
        println!("VERIFIED=false");
        return Ok(false);
    }

    // RFC "Slashed before removed": a root from before a `Slash` still holds the slashed leaf.
    // `y = identity_secret + x * a_1` and the nullifier is `poseidon(a_1)`, so one hash per
    // revealed secret tells whether the proof was made with it.
    let shares: Vec<(Fr, Fr)> = match (values.y(), values.nullifier()) {
        (Some(y), Some(nullifier)) => vec![(y, nullifier)],
        _ => values
            .ys()
            .unwrap_or_default()
            .iter()
            .copied()
            .zip(values.nullifiers().unwrap_or_default().iter().copied())
            .collect(),
    };
    if x == Fr::from(0u64) {
        println!("the signal hashes to zero: no share can be checked");
        return Ok(false);
    }
    for slashed in &window.slashed {
        let identity_secret = fr_from_hex(&slashed.identity_secret, "identity secret")?;
        for (y, nullifier) in &shares {
            if Hasher::<PoseidonHash>::hash_single((*y - identity_secret) / x) == *nullifier {
                println!("the proof was made with the identity secret of a slashed membership");
                return Ok(false);
            }
        }
    }

    let rln = RLNBuilder::stateless()
        .graph(default_graph_single().clone())
        .zkey(default_zkey_single().clone())
        .build();
    // `Ok(false)` is the zkSNARK's outcome; `Err` is a public input that does not match the
    // proof (the signal, the roots), a refusal for a validator all the same.
    let verified = match rln.verify_with_roots(&proof, &values, &x, &valid_roots) {
        Ok(verified) => verified,
        Err(e) => {
            println!("the proof does not match its public inputs: {e}");
            false
        }
    };
    println!("VERIFIED={verified}");
    Ok(verified)
}

/// Whether `root` is one of the roots the verifier accepts. Asked here and not left to
/// Zerokit: `verify_with_roots` checks no root at all when the list it is given is empty, so
/// a window with no root that counts (a node with no applied batch, `--finalized-only` before
/// a batch is final, `--window-size 0`) would let a proof over any tree through. A validator
/// must refuse on an empty window.
fn root_is_accepted(valid_roots: &[Fr], root: &Fr) -> bool {
    valid_roots.contains(root)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// No root that counts accepts no proof: the empty list is a refusal, never "do not
    /// check" (what Zerokit's `verify_with_roots` makes of it).
    #[test]
    fn test_an_empty_window_accepts_no_root() {
        let root = Fr::from(7u64);
        assert!(!root_is_accepted(&[], &root));
        assert!(!root_is_accepted(&[Fr::from(8u64)], &root));
        assert!(root_is_accepted(&[Fr::from(8u64), root], &root));
    }

    /// The zone's `/roots` answer as read here: extra keys are ignored, a root counts once a
    /// batch carries it, finalized when asked.
    #[test]
    fn test_root_entries_count_by_channel_status() {
        let window: Roots = serde_json::from_str(
            r#"{"depth": 20, "head": {"lez_block_id": 9, "root": "aa", "lez_timestamp_ms": 1},
                "roots": [
                  {"root": "r1", "from_lez_block_id": 3, "to_lez_block_id": 4,
                   "batches": [{"channel_status": "pending", "msg_id": "m1"}]},
                  {"root": "r2", "to_lez_block_id": 2,
                   "batches": [{"channel_status": "finalized", "l1_slot": 7}]},
                  {"root": "r3", "to_lez_block_id": 1, "batches": []}
                ]}"#,
        )
        .unwrap();
        assert_eq!((window.depth, window.head.lez_block_id), (20, 9));
        assert_eq!(
            window
                .roots
                .iter()
                .map(|e| e.counts(false))
                .collect::<Vec<_>>(),
            vec![true, true, false]
        );
        assert_eq!(
            window
                .roots
                .iter()
                .map(|e| e.counts(true))
                .collect::<Vec<_>>(),
            vec![false, true, false]
        );
        assert_eq!(window.roots[0].describe(), "in a batch, pending on Bedrock");
        assert_eq!(window.roots[1].describe(), "finalized on Bedrock");
        assert_eq!(window.roots[2].describe(), "in no batch");
    }

    /// Field elements in hex: `0x` allowed, wrong length and a value past the modulus refused,
    /// and the round trip exact.
    #[test]
    fn test_fr_hex_round_trips_and_refuses_bad_input() {
        let one = fr_from_hex(&format!("0x01{}", "00".repeat(31)), "x").unwrap();
        assert_eq!(one, Fr::from(1u64));
        assert_eq!(fr_to_hex(&one), format!("01{}", "00".repeat(31)));
        assert!(fr_from_hex(&"00".repeat(31), "x").is_err());
        assert!(fr_from_hex(&"ff".repeat(32), "x").is_err());
        assert!(fr_from_hex("zz", "x").is_err());
    }
}
