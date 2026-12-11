//! Generate an RLN proof for a membership a zone node serves: the Merkle proof path is
//! the zone's `GET /merkle_proof/{id_commitment}` answer, handed in as JSON (`--merkle-proof`,
//! `ZONE_MERKLE_PROOF`) or fetched from `--zone-url`; the identity secret comes from the caller
//! (`register_member` prints it as `IDENTITY_SECRET_HASH`); the proof goes to a JSON file for
//! `verify_proof`. This is what a Module does with the zone's answer, minus the libp2p hop.
//!
//! ```bash
//! ZONE_MERKLE_PROOF=$(curl -s localhost:3000/merkle_proof/<id_commitment>) \
//! RLN_ID_COMMITMENT=<64 hex> \
//!     cargo run --bin generate_proof -- --identity-secret - --out proof.json < secret.txt
//! ```
//!
//! The identity secret is read from the first line of stdin with `--identity-secret -`, which
//! keeps it out of the process table (a command-line argument is readable by every local
//! user); `RLN_IDENTITY_SECRET` is readable by the same user and root only.

use std::{fs, path::PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::Parser;
use rln::prelude::{
    CanonicalDeserialize, CanonicalSerialize, DEFAULT_TREE_DEPTH, Fr, Hasher, PoseidonHash,
    RLNBuilder, RLNMerkleProof, RLNWitnessInput, SecretFr, default_graph_single,
    default_zkey_single, hash_to_field_le,
};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(about = "RLN proof for a membership a zone node serves")]
struct Args {
    /// The zone's `/merkle_proof/{id_commitment}` answer, as JSON; fetched from `zone_url`
    /// when absent.
    #[arg(long, env = "ZONE_MERKLE_PROOF", hide_env_values = true)]
    merkle_proof: Option<String>,
    /// A zone node's HTTP API (sequencer or indexer), asked when no `merkle_proof` is given.
    #[arg(long, default_value = "http://127.0.0.1:3000", env = "ZONE_URL")]
    zone_url: String,
    /// The registry the membership is in, as the zone names it (its registry id, its config PDA
    /// in hex or its `tree_id` in hex): needed when the zone carries several and is asked.
    #[arg(long, env = "ZONE_REGISTRY")]
    registry: Option<String>,
    /// The identity secret, 32 bytes little-endian in hex (`IDENTITY_SECRET_HASH` of
    /// `register_member`), or `-` to read it from the first line of stdin.
    #[arg(long, env = "RLN_IDENTITY_SECRET", hide_env_values = true)]
    identity_secret: String,
    /// The identity commitment, 32 bytes little-endian in hex; must be `poseidon(secret)`.
    #[arg(long, env = "RLN_ID_COMMITMENT")]
    id_commitment: String,
    /// The membership's rate limit; the zone's `rate_commitment` must be
    /// `poseidon(id_commitment, user_message_limit)`.
    #[arg(long, default_value_t = 100)]
    user_message_limit: u64,
    /// The signal the proof binds, hashed to the field (`x`).
    #[arg(long, default_value = "Hello, RLN Membership Zone!")]
    signal: String,
    /// The epoch, hashed to the field and combined with the identifier into the external
    /// nullifier.
    #[arg(long, default_value = "1231028105")]
    epoch: String,
    #[arg(long, default_value = "rln/logos-rln-relay/v2.0.0")]
    rln_identifier: String,
    /// The message id within the epoch, below the rate limit.
    #[arg(long, default_value_t = 0)]
    message_id: u64,
    /// Where the proof goes, for `verify_proof`.
    #[arg(long, default_value = "proof.json")]
    out: PathBuf,
}

/// The zone's `/merkle_proof/{id}` answer, the fields the proof needs.
#[derive(Deserialize)]
struct Membership {
    leaf_index: u64,
    /// Whether the leaf is in the tree at the LEZ head (it proves while it is).
    in_tree: bool,
    proof: Option<MerkleProof>,
}

/// The proof at the newest valid root: the root of the newest applied batch and its LEZ block,
/// at the membership tree's depth.
#[derive(Deserialize)]
struct MerkleProof {
    depth: usize,
    rate_commitment: String,
    path_elements: Vec<String>,
    identity_path_index: Vec<u8>,
    root: String,
    to_lez_block_id: u64,
}

/// What `generate_proof` writes and `verify_proof` reads: the proof, its public values and the
/// inputs that produced them, every field element 32 bytes little-endian in hex.
#[derive(Serialize)]
struct ProofFile {
    signal: String,
    epoch: String,
    rln_identifier: String,
    message_id: u64,
    user_message_limit: u64,
    id_commitment: String,
    leaf_index: u64,
    /// The zone's root the proof was taken at, the tree's depth, and the LEZ block.
    zone_root: String,
    zone_depth: usize,
    zone_lez_block_id: u64,
    proof: String,
    proof_values: String,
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

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let mut identity_secret = fr_from_hex(
        &secret_argument(&args.identity_secret, std::io::stdin().lock())?,
        "identity secret",
    )?;
    let id_commitment = fr_from_hex(&args.id_commitment, "id_commitment")?;
    if Hasher::<PoseidonHash>::hash_single(identity_secret) != id_commitment {
        bail!("the identity secret does not hash to the id_commitment");
    }

    let membership: Membership = match &args.merkle_proof {
        Some(json) => serde_json::from_str(json).context("merkle proof JSON")?,
        None => {
            let url = format!(
                "{}/merkle_proof/{}{}",
                args.zone_url.trim_end_matches('/'),
                args.id_commitment,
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
    let leaf_index = membership.leaf_index;
    if !membership.in_tree {
        bail!("leaf {leaf_index} is not in the tree, nothing to prove");
    }
    let path = membership.proof.ok_or_else(|| {
        anyhow!("leaf {leaf_index} is in the tree but no batch carries it yet: no valid root to prove against, try again in a minute")
    })?;

    let user_message_limit = Fr::from(args.user_message_limit);
    let rate_commitment = Hasher::<PoseidonHash>::hash_pair(id_commitment, user_message_limit);
    if fr_to_hex(&rate_commitment) != path.rate_commitment {
        bail!(
            "the zone's rate_commitment is not poseidon(id_commitment, {}): another rate limit",
            args.user_message_limit
        );
    }
    // The membership tree is at the depth of Zerokit's default circuit: the zone's path is the
    // circuit's path and the zone's root the proof's root.
    if path.depth != DEFAULT_TREE_DEPTH {
        bail!(
            "the zone's tree is of depth {}, the circuit's of depth {DEFAULT_TREE_DEPTH}",
            path.depth
        );
    }
    let path_elements = path
        .path_elements
        .iter()
        .map(|e| fr_from_hex(e, "path element"))
        .collect::<Result<Vec<_>>>()?;
    if path_elements.len() != path.depth || path.identity_path_index.len() != path.depth {
        bail!(
            "the zone's proof has {} elements for depth {}",
            path_elements.len(),
            path.depth
        );
    }
    let merkle_proof = RLNMerkleProof::new(path_elements, path.identity_path_index);

    let x = hash_to_field_le(args.signal.as_bytes());
    let external_nullifier = Hasher::<PoseidonHash>::hash_pair(
        hash_to_field_le(args.epoch.as_bytes()),
        hash_to_field_le(args.rln_identifier.as_bytes()),
    );
    let witness = RLNWitnessInput::new_single()
        .identity_secret(SecretFr::from(&mut identity_secret))
        .user_message_limit(user_message_limit)
        .merkle_proof(merkle_proof)
        .x(x)
        .external_nullifier(external_nullifier)
        .message_id(Fr::from(args.message_id))
        .build()
        .context("witness")?;

    let rln = RLNBuilder::stateless()
        .graph(default_graph_single().clone())
        .zkey(default_zkey_single().clone())
        .build();
    let (proof, values) = rln.generate_proof(&witness).context("generate the proof")?;
    if values.root() != fr_from_hex(&path.root, "root")? {
        bail!(
            "the proof's root {} is not the zone's root {}: the path does not match the tree",
            fr_to_hex(&values.root()),
            path.root
        );
    }

    let mut proof_bytes = vec![];
    proof
        .serialize_compressed(&mut proof_bytes)
        .context("serialize the proof")?;
    let mut values_bytes = vec![];
    values
        .serialize_compressed(&mut values_bytes)
        .context("serialize the proof values")?;
    let file = ProofFile {
        signal: args.signal,
        epoch: args.epoch,
        rln_identifier: args.rln_identifier,
        message_id: args.message_id,
        user_message_limit: args.user_message_limit,
        id_commitment: args.id_commitment,
        leaf_index,
        zone_root: path.root,
        zone_depth: path.depth,
        zone_lez_block_id: path.to_lez_block_id,
        proof: hex::encode(proof_bytes),
        proof_values: hex::encode(values_bytes),
    };
    fs::write(&args.out, serde_json::to_vec_pretty(&file)?)
        .with_context(|| format!("write {}", args.out.display()))?;

    println!("LEAF_INDEX={}", file.leaf_index);
    println!("ROOT={}", file.zone_root);
    println!(
        "NULLIFIER={}",
        fr_to_hex(
            &values
                .nullifier()
                .expect("a single message-id proof has one nullifier")
        )
    );
    println!("PROOF_FILE={}", args.out.display());
    Ok(())
}

/// The identity secret as given: the argument itself, or the first line of `input` for `-`.
fn secret_argument(argument: &str, mut input: impl std::io::BufRead) -> Result<String> {
    if argument != "-" {
        return Ok(argument.to_owned());
    }
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("--identity-secret -: stdin")?;
    let line = line.trim();
    if line.is_empty() {
        bail!("--identity-secret -: stdin holds no secret");
    }
    Ok(line.to_owned())
}

#[cfg(test)]
mod test {
    use super::*;

    /// The secret is the argument itself, or the first line of stdin for `-`, never empty.
    #[test]
    fn test_the_secret_comes_from_the_argument_or_stdin() {
        assert_eq!(secret_argument("ab", "cd\n".as_bytes()).unwrap(), "ab");
        assert_eq!(secret_argument("-", " cd \nef\n".as_bytes()).unwrap(), "cd");
        assert!(secret_argument("-", "\n".as_bytes()).is_err());
        assert!(secret_argument("-", "".as_bytes()).is_err());
    }

    /// The zone's `/merkle_proof` answers as read here: a membership a batch carries, with its
    /// proof at the newest valid root, and one in the tree no batch carries yet (no proof).
    #[test]
    fn test_membership_parses_every_answer() {
        let carried: Membership = serde_json::from_str(
            r#"{"id_commitment": "aa", "leaf_index": 3, "rate_limit": 100, "in_tree": true,
                "status": "active", "ended": null, "expires_at_ms": 5, "head": {"lez_block_id": 9},
                "proof": {"depth": 2, "rate_commitment": "bb", "path_elements": ["cc", "dd"],
                          "identity_path_index": [0, 1], "root": "ee", "to_lez_block_id": 8}}"#,
        )
        .unwrap();
        assert_eq!(carried.leaf_index, 3);
        assert!(carried.in_tree);
        let path = carried.proof.unwrap();
        assert_eq!((path.root.as_str(), path.to_lez_block_id), ("ee", 8));
        assert_eq!((path.depth, path.identity_path_index), (2, vec![0, 1]));
        let waiting: Membership =
            serde_json::from_str(r#"{"leaf_index": 4, "in_tree": true, "proof": null}"#).unwrap();
        assert!(waiting.in_tree && waiting.proof.is_none());
    }
}
