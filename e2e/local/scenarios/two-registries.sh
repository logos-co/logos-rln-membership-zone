#!/usr/bin/env bash
# e2e/local/scenarios/two-registries.sh: two registries of one program on one Zone channel.
#
#   bash e2e/local/scenarios/two-registries.sh e2e/local/local.env
#
# The stack initializes a second registry on the program (`stack.sh program-mix`: the label
# `mix`, rate limit 20 to 100) and the zone carries both on its one channel (REGISTRY_ID names
# both). Checked here, on the sequencer and on the indexer:
#   - `/` lists both registries, and an endpoint about one registry refuses a request that
#     names none;
#   - a registration in the second registry (register.sh with local-mix.env) takes ITS leaf 0,
#     is batched and proved against ITS root (proof.sh), and its parity with the on-chain
#     ConfigState holds, while the first registry's tree, root and parity do not move;
#   - a registration in the first registry then leaves the second one's root where it was;
#   - the indexer decides every batch the same for both registries.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_FILE="${1:?usage: two-registries.sh <local.env>}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"
# shellcheck source=/dev/null
. "$ROOT/local/ctl.sh"
[ "$NETWORK" = local ] || die "the local stack only"
MIX_ENV="$ROOT/local/local-mix.env"

relay_registry="$REGISTRY_ID"
relay_tree="$TREE_ID"
mix_registry=$(local_state mix_registry_id)
mix_tree=$(local_state mix_tree_id)
[ -n "$mix_registry" ] && [ -n "$mix_tree" ] || die "the stack has no second registry: stack.sh program-mix"
[ "$mix_tree" != "$relay_tree" ] || die "both registries have the tree id $relay_tree"

# One registry's view of a role: where its tree is and what the channel carries of it.
view_of() { # <role> <registry id>
    curl -sS -m 30 "http://$(zone_role_http "$1")/?registry=$2" \
        | jq -c '.registries[0] | {tree_id: .config.tree_id, next: .config.next_index, live: .tree.live_leaf_count, root: .tree.root, published: .newest_published.root}'
}

lez_rln_env
zone_wait_http sequencer 30
zone_wait_http indexer 30

# Asked without a name, the zone lists its registries and answers for none.
expected=$(jq -cn --arg a "$relay_tree" --arg b "$mix_tree" '[$a, $b] | sort')
for role in sequencer indexer; do
    listed=$(curl -sS -m 30 "http://$(zone_role_http "$role")/" | jq -c '[.registries[].config.tree_id] | sort')
    [ "$listed" = "$expected" ] || die "the $role lists the trees $listed, the stack has $expected"
    code=$(curl -s -o /dev/null -w '%{http_code}' -m 30 "http://$(zone_role_http "$role")/roots/5")
    [ "$code" = 400 ] || die "the $role answers /roots/5 without a registry with HTTP $code, not 400"
done
say "both readers list the registries $relay_tree (relay) and $mix_tree (mix)"

relay_before=$(view_of sequencer "$relay_registry")
mix_before=$(view_of sequencer "$mix_registry")
say "before: relay $relay_before"
say "before: mix   $mix_before"

# A registration in the second registry: its own leaf, batch, root and proof.
mix_line=$(bash "$ROOT/scenarios/register.sh" "$MIX_ENV" | tail -n 1)
say "mix: $mix_line"
mix_leaf=$(sed -n 's/^LEAF_INDEX=\([0-9]*\) .*/\1/p' <<< "$mix_line")
[ -n "$mix_leaf" ] || die "register.sh printed no LEAF_INDEX for the second registry"
[ "$mix_leaf" = "$(jq -r '.next' <<< "$mix_before")" ] \
    || die "the second registry gave leaf $mix_leaf, its next index was $(jq -r '.next' <<< "$mix_before")"
bash "$ROOT/scenarios/proof.sh" "$MIX_ENV" "$mix_leaf" > /dev/null || die "the proof of the second registry's leaf $mix_leaf failed"
say "mix: leaf $mix_leaf proved against the second registry's root"
bash "$ROOT/testnet/parity.sh" "$MIX_ENV" > /dev/null || die "the second registry is not at parity with its on-chain config"

# The first registry did not move, on LEZ or on the channel.
relay_after=$(view_of sequencer "$relay_registry")
[ "$relay_after" = "$relay_before" ] || die "a registration in the second registry moved the first: $relay_before -> $relay_after"
bash "$ROOT/testnet/parity.sh" "$ENV_FILE" > /dev/null || die "the first registry is not at parity with its on-chain config"
say "relay: untouched by the second registry's registration, parity holds"

# A registration in the first registry leaves the second one's root where it was.
mix_mid=$(view_of sequencer "$mix_registry")
[ "$(jq -r '.live' <<< "$mix_mid")" = "$(( $(jq -r '.live' <<< "$mix_before") + 1 ))" ] \
    || die "the second registry's live leaves did not grow by one: $mix_before -> $mix_mid"
read -r relay_leaf relay_id <<< "$(register_submit)"
membership_wait_batched "$relay_id" 1200 > /dev/null
mix_after=$(view_of sequencer "$mix_registry")
[ "$mix_after" = "$mix_mid" ] || die "a registration in the first registry moved the second: $mix_mid -> $mix_after"
say "mix: untouched by the first registry's leaf $relay_leaf"

# The indexer decides the same for both registries.
zone_wait_agree 300
(REGISTRY_ID="$mix_registry"; zone_wait_agree 300)
for registry in "$relay_registry" "$mix_registry"; do
    [ "$(view_of sequencer "$registry")" = "$(view_of indexer "$registry")" ] \
        || die "the readers differ on $registry: $(view_of sequencer "$registry") / $(view_of indexer "$registry")"
done
[ "$(zone_field indexer .stall)" = "null" ] || die "the indexer is stalled: $(zone_field indexer .stall)"
echo "TWO_REGISTRIES relay_leaf=$relay_leaf mix_leaf=$mix_leaf relay_root=$(view_of sequencer "$relay_registry" | jq -r '.root[0:16]').. mix_root=$(view_of sequencer "$mix_registry" | jq -r '.root[0:16]').."
