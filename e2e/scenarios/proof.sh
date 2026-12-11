#!/usr/bin/env bash
# e2e/scenarios/proof.sh: an RLN proof from the zone's answer, verified against its roots.
#
#   bash e2e/scenarios/proof.sh <network.env> [leaf_index]
#
# The consumer side of the zone, without the Module: the zone's answers are fetched here
# (`/merkle_proof/<leaf_index>` for the leaf given, else the newest registration on record;
# `/roots/5`) and handed to the zone bins, which only compute: `generate_proof` proves
# membership with zerokit over that path (the identity secret from the state, the
# id_commitment as the zone serves it), `verify_proof` checks the proof against those roots
# (every root a batch carries; exit 0 verified, 1 refused, 2 error). A proof over another
# message must then be refused: same roots, wrong signal.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${1:?usage: proof.sh <network.env> [leaf_index]}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"

read -r leaf_index recorded_id identity_secret <<< "$(membership_pick "${2:-}")"
[ -n "${identity_secret:-}" ] || die "no registration to prove on record${2:+ at leaf $2} in the registry of tree $TREE_ID: run register.sh first"

generate_proof=$(zone_bin generate_proof)
verify_proof=$(zone_bin verify_proof)
# Named after the registry too: every registry has a leaf 0.
proof_file="$E2E_STATE/proof-${TREE_ID:0:8}-$leaf_index.json"
signal="e2e $(date -u +%FT%TZ)"

say "fetching the zone's membership and path for leaf $leaf_index"
ZONE_MERKLE_PROOF=$(zone_try "/merkle_proof/$leaf_index") || die "the zone does not know leaf $leaf_index"
export ZONE_MERKLE_PROOF
id_commitment=$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.id_commitment')
rate_limit=$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.rate_limit')
[ -z "$recorded_id" ] || [ "$recorded_id" = "$id_commitment" ] \
    || die "the zone serves id_commitment $id_commitment for leaf $leaf_index, the record says $recorded_id"
[ "$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.in_tree')" = "true" ] || die "leaf $leaf_index is not in the tree: $(membership_status "$ZONE_MERKLE_PROOF")"
[ "$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.status')" = "active" ] || die "leaf $leaf_index is $(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.status'), not active"
[ "$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.proof != null')" = "true" ] \
    || die "no batch carries leaf $leaf_index yet (no proof path): $(membership_status "$ZONE_MERKLE_PROOF")"
root=$(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.proof.root')

# The path is made at the newest valid root, the root of the newest batch that applied, so
# the verifier below (which trusts a root once a batch carries it) holds it already.
say "the path is over root $root, carried by a batch to LEZ block $(printf '%s' "$ZONE_MERKLE_PROOF" | jq -r '.proof.to_lez_block_id')"
root_wait_published '.root == $r' --arg r "$root" > /dev/null \
    || die "the zone's /roots does not list root $root; the proof would be refused"

say "proving membership of leaf $leaf_index (rate limit $rate_limit)"
# The secret goes in on stdin: a command-line argument is readable by every local user.
printf '%s\n' "$identity_secret" | RLN_ID_COMMITMENT="$id_commitment" \
    "$generate_proof" --identity-secret - --user-message-limit "$rate_limit" --signal "$signal" \
    --out "$proof_file" >&2 \
    || die "generate_proof failed"

say "fetching the zone's roots and verifying"
ZONE_ROOTS=$(zone_try /roots/5) || die "cannot read the zone's roots"
export ZONE_ROOTS
"$verify_proof" --proof "$proof_file" >&2 \
    || die "verify_proof refused a proof over the zone's own path (its output is above)"

say "verifying a tampered proof (another message, same proof) must be refused"
tampered="${proof_file%.json}-tampered.json"
jq '.signal = "not the signal the proof binds"' "$proof_file" > "$tampered"
set +e
"$verify_proof" --proof "$tampered" >&2
rc=$?
set -e
case "$rc" in
    0) die "verify_proof accepted a proof over another message" ;;
    1) ;;
    *) die "verify_proof failed on the tampered proof with exit $rc (an error, not a refusal)" ;;
esac

# must_refuse <what> <roots JSON>: the valid proof against another window is refused (exit 1).
must_refuse() {
    local rc
    set +e
    ZONE_ROOTS="$2" "$verify_proof" --proof "$proof_file" >&2
    rc=$?
    set -e
    case "$rc" in
        0) die "verify_proof accepted the proof against $1" ;;
        1) ;;
        *) die "verify_proof failed against $1 with exit $rc (an error, not a refusal)" ;;
    esac
}
# Zerokit checks no root when it is given none: a window with no root that counts (a node with
# no applied batch yet, --finalized-only before a batch is final) must refuse, not skip the check.
say "verifying against a window with no root must be refused"
must_refuse "a window with no root" "$(printf '%s' "$ZONE_ROOTS" | jq -c '.roots = []')"
say "verifying against a window of other roots must be refused"
must_refuse "a window of other roots" \
    "$(printf '%s' "$ZONE_ROOTS" | jq -c '.roots |= map(.root = "01" + ("00" * 31))')"

echo "LEAF_INDEX=$leaf_index ID_COMMITMENT=$id_commitment PROOF_FILE=$proof_file VERIFIED=true TAMPERED_REFUSED=true EMPTY_WINDOW_REFUSED=true OTHER_ROOTS_REFUSED=true"
