#!/usr/bin/env bash
# e2e/local/scenarios/lez-stop.sh: the LEZ sequencer stops (no new LEZ blocks, nothing
# inscribed); the zone waits, then catches up when LEZ is back.
#
#   bash e2e/local/scenarios/lez-stop.sh e2e/local/local.env
#
# The Wait response of the RFC: nothing to apply, nothing to publish. The zone reads LEZ from
# its Bedrock channel alone, so a stopped LEZ sequencer is just a channel that stops growing:
# the Zone sequencer keeps answering, its adopted LEZ block and its head stand still, and it
# logs no error (no ERROR line, no panic). The LEZ sequencer is started again (stack.sh lez
# resumes its home); the zone's adopted LEZ block moves again and a new registration goes
# through end to end, with the indexer agreeing.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_FILE="${1:?usage: lez-stop.sh <local.env>}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"
# shellcheck source=/dev/null
. "$ROOT/local/ctl.sh"
[ "$NETWORK" = local ] || die "the local stack only"
STOP_SEC="${LEZ_STOP_SEC:-45}"

lez_rln_env
zone_wait_http sequencer 30
zone_wait_http indexer 30
zone_wait_agree 300

mark=$(log_mark "$(zone_role_log sequencer)")
lez_seq_stop
# The blocks LEZ inscribed before the stop still land on Bedrock for a few slots.
sleep 20
seen=$(zone_field sequencer .lez.adopted_block_id)
head=$(zone_field sequencer .head.lez_block_id)
say "zone: LEZ down, adopted LEZ block $seen, head at LEZ block $head; watching for $STOP_SEC s"
sleep "$STOP_SEC"
[ "$(zone_field sequencer .mode)" = sequencer ] || die "the Zone sequencer does not answer with LEZ down"
[ "$(zone_field indexer .mode)" = indexer ] || die "the Zone indexer does not answer with LEZ down"
[ "$(zone_field sequencer .lez.adopted_block_id)" = "$seen" ] || die "the zone's adopted LEZ block moved while LEZ was down"
[ "$(zone_field sequencer .head.lez_block_id)" = "$head" ] || die "the zone's head moved while LEZ was down"
if zone_log_has sequencer "$mark" 'ERROR|panicked'; then
    die "the zone logged an error with LEZ down: $(log_since "$(zone_role_log sequencer)" "$mark" | grep -E -m1 'ERROR|panicked')"
fi
say "zone: up, adopted LEZ block stays at $seen, head at $head, no error logged"

lez_seq_start
lez_wait_moving 300 "$seen"

read -r leaf_index id_commitment <<< "$(register_submit)"
membership_wait_batched "$id_commitment" 600 > /dev/null
zone_wait_agree 300
echo "LEZ_STOP stopped_at=$seen leaf=$leaf_index registered_after_restart=true"
