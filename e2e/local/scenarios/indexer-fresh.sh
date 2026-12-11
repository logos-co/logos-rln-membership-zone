#!/usr/bin/env bash
# e2e/local/scenarios/indexer-fresh.sh: an indexer on an empty data dir joins a Zone channel
# that already has messages.
#
#   bash e2e/local/scenarios/indexer-fresh.sh e2e/local/local.env
#
# A node with no Zone SDK checkpoint on a channel that is on chain reads the channel from
# ZONE_FIRST_SLOT (LEZ_FIRST_SLOT when it is not set), not from the chain's genesis. Three
# starts on an emptied data dir:
#   1. ZONE_FIRST_SLOT at the node's LIB, past the channel's first message: the indexer starts,
#      and stops at the first finalized entry it reads, which rests on a message it never read
#      (the log names ZONE_FIRST_SLOT). A registration makes that entry come.
#   2. ZONE_SEQUENCER_KEY another key than the sequencer's: refused at start (the channel is
#      held by the sequencer's key).
#   3. No ZONE_FIRST_SLOT, the sequencer's key (ctl.sh gives it): the channel is read from
#      LEZ_FIRST_SLOT, every batch is decided again against the tree of the finalized LEZ
#      blocks, and the indexer ends where the sequencer is, carrying every root it carried
#      before.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_FILE="${1:?usage: indexer-fresh.sh <local.env>}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"
# shellcheck source=/dev/null
. "$ROOT/local/ctl.sh"
[ "$NETWORK" = local ] || die "the local stack only"

lez_rln_env
zone_wait_http sequencer 30
zone_wait_http indexer 30
[ "$(zone_field sequencer .batch_count)" -ge 1 ] || die "the sequencer published no batch yet: run register.sh first"
zone_wait_agree 300
sig_before=$(roots_signature indexer)
data=$(zone_role_data indexer)
log=$(zone_role_log indexer)

# ---- 1. read from after the channel's first message: refused ---------------------------------
zone_stop indexer
rm -rf "$data"
late=$(bedrock_lib_slot)
[ -n "$late" ] || die "cannot read the node's LIB slot"
mark=$(log_mark "$log")
zone_start indexer ZONE_FIRST_SLOT="$late"
line=$(zone_wait_log indexer "$mark" 'fresh data dir: read from Bedrock slot' 60)
say "indexer, ZONE_FIRST_SLOT=$late: $line"
# The next batch, once final, is the first finalized entry this indexer reads.
read -r leaf_index id_commitment <<< "$(register_submit)"
membership_wait_batched "$id_commitment" 600 > /dev/null
line=$(zone_wait_log indexer "$mark" 'rests on msg .* which this node never read' 600)
say "indexer: $line"
printf '%s' "$line" | grep -q 'ZONE_FIRST_SLOT' || die "the refusal does not name ZONE_FIRST_SLOT"
for i in $(seq 1 30); do
    [ -z "$(zone_role_pid indexer)" ] && break
    sleep 1
done
[ -z "$(zone_role_pid indexer)" ] || die "the indexer still runs after refusing the channel"
say "indexer: stopped on the refusal"

# ---- 2. given another key than the sequencer's: refused at start ------------------------------
rm -rf "$data"
mark=$(log_mark "$log")
zone_start indexer ZONE_SEQUENCER_KEY="$(printf '%064d' 1)"
line=$(zone_wait_log indexer "$mark" "not the sequencer's" 60)
say "indexer, another ZONE_SEQUENCER_KEY: $line"
for i in $(seq 1 30); do
    [ -z "$(zone_role_pid indexer)" ] && break
    sleep 1
done
[ -z "$(zone_role_pid indexer)" ] || die "the indexer still runs on a channel another key holds"

# ---- 3. read from LEZ_FIRST_SLOT, the sequencer's key: agrees with the sequencer --------------
rm -rf "$data"
mark=$(log_mark "$log")
zone_start indexer
zone_wait_http indexer 120
line=$(zone_wait_log indexer "$mark" 'fresh data dir: read from Bedrock slot' 60)
say "indexer, no ZONE_FIRST_SLOT: $line"
zone_wait_log indexer "$mark" 'channel key: [0-9a-f]{64} expected' 120 > /dev/null \
    || die "the indexer was not given the sequencer's channel key"
zone_wait_log indexer "$mark" ' ready$' 300 > /dev/null
zone_log_has indexer "$mark" 'never read' && die "the indexer refused a channel read from LEZ_FIRST_SLOT"
zone_wait_agree 600
sig_after=$(roots_signature indexer)
while IFS= read -r line; do
    [ -z "$line" ] && continue
    printf '%s\n' "$sig_after" | grep -q -F -x -- "$line" || die "root entry '$line' is gone on the fresh indexer"
done <<< "$sig_before"
after=$(zone_at indexer / | jq -c '{batch_count, root: .registries[0].newest_published.root, live: .registries[0].tree.live_leaf_count}')
say "fresh indexer: $after, every root it had is still there"
echo "INDEXER_FRESH leaf=$leaf_index refused_at=$late $after"
