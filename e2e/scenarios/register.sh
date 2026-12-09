#!/usr/bin/env bash
# e2e/scenarios/register.sh: one registration, seen end to end.
#
#   bash e2e/scenarios/register.sh <network.env>
#
# Registers one membership from the payer wallet (lez-rln `register_member`, rate limit 100),
# then watches the zone: the membership appears at `/merkle_proof/<leaf_index>` once its LEZ
# block is adopted on Bedrock (`in_tree` true, `status` active, with the leaf's `id_commitment`
# and `rate_commitment`, the payer as its `holder`), gets a proof path once a batch carries its
# root, and `/roots` lists a batch whose `changes` insert that leaf. The membership (leaf,
# identity secret, id_commitment) goes on record for proof.sh. Prints `LEAF_INDEX ID_COMMITMENT
# ROOT BATCH`.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="${1:?usage: register.sh <network.env>}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"

lez_rln_env
read -r leaf_index id_commitment <<< "$(register_submit)"

say "waiting for leaf $leaf_index to be in the tree and active"
membership=$(membership_wait_active "$leaf_index" 1200)
[ "$(printf '%s' "$membership" | jq -r '.id_commitment')" = "$id_commitment" ] \
    || die "the zone's id_commitment for leaf $leaf_index changed: $(printf '%s' "$membership" | jq -r '.id_commitment')"
[ "$(printf '%s' "$membership" | jq -r '.rate_limit')" = "100" ] \
    || die "rate_limit is $(printf '%s' "$membership" | jq -r '.rate_limit'), not the 100 register_member registers"
# The payer of the Register is the membership's holder (hex at the zone, base58 on record).
[ "$(printf '%s' "$membership" | jq -r '.holder')" = "$(base58_to_hex "$LEZ_RLN_PAYER")" ] \
    || die "the zone serves holder $(printf '%s' "$membership" | jq -r '.holder') for leaf $leaf_index, the payer is $LEZ_RLN_PAYER"
say "leaf $leaf_index active, registered in LEZ block $(printf '%s' "$membership" | jq -r '.registered.lez_block_id') (tx $(printf '%s' "$membership" | jq -r '.registered.lez_tx_hash'))"

say "waiting for a batch to carry leaf $leaf_index (a proof path appears)"
membership=$(membership_wait_batched "$leaf_index" 1200)
[ "$(printf '%s' "$membership" | jq -r '.proof.path_elements | length')" = "20" ] \
    || die "the proof path does not have 20 elements (the membership tree's depth)"
say "leaf $leaf_index in a batch to LEZ block $(printf '%s' "$membership" | jq -r '.proof.to_lez_block_id'), path at root $(printf '%s' "$membership" | jq -r '.proof.root')"

say "the batch inserting leaf $leaf_index on /roots"
read -r root status <<< "$(root_wait_insert "$leaf_index")" \
    || die "the zone's /roots lists no batch inserting leaf $leaf_index within 30 minutes"
say "registration done: leaf $leaf_index is inserted in a root a batch carries, proof.sh can verify against /roots"
echo "LEAF_INDEX=$leaf_index ID_COMMITMENT=$id_commitment ROOT=$root BATCH=$status"
