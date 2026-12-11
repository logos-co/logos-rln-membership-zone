#!/usr/bin/env bash
# e2e/local/scenarios/api-bounds.sh: the HTTP answers are bounded, state each fact once, and
# name what an operator and a reader need.
#
#   bash e2e/local/scenarios/api-bounds.sh e2e/local/local.env
#
# Read-only, on both roles:
#   - `/` serves the version of the answers' shape (`api_version`), the channel key (the same
#     on the sequencer and on the indexer given it) and the finalized LEZ blocks that did not
#     extend the final tier (none on an honest LEZ);
#   - `/roots/{window}` serves 100 roots at most whatever the window asked, each with the batch
#     that made it first and 10 batches at most (`batch_count` says how many carry it); a batch
#     states no root and no `superseded` of its own; a window of 0 is empty;
#   - `/memberships` serves one page per kind (`limit`, `offset`) with the size of every list;
#     a limit above the bound is the bound;
#   - a fact is stated once: the registry's `tree_id` and `next_index` are its config's, the
#     adopted LEZ block is the head's, the newest published root of a proof is the proof's;
#     `/` has one shape, the registries in `registries` (the one named alone); a count ends in
#     `_count`.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENV_FILE="${1:?usage: api-bounds.sh <local.env>}"
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/lib.sh"
# shellcheck source=/dev/null
. "$ROOT/local/ctl.sh"
[ "$NETWORK" = local ] || die "the local stack only"

zone_wait_http sequencer 30
zone_wait_http indexer 30
zone_wait_agree 300
# is <role> <path> <jq filter that must be true> <what>
is() {
    [ "$(zone_at "$1" "$2" | jq -r "$3")" = true ] || die "$1 $2: $4 ($(zone_at "$1" "$2" | jq -c "$5"))"
}
# A request for one registry with more query keys than the registry.
paged() {
    local q
    q=$(registry_query)
    if [ -n "$q" ]; then q="$q&$3"; else q="?$3"; fi
    curl -sS -m 30 "http://$(zone_role_http "$1")$2$q"
}

key=$(zone_field sequencer .sequencer_key)
printf '%s' "$key" | grep -Eq '^[0-9a-f]{64}$' || die "the sequencer serves no channel key: '$key'"
[ "$(zone_field indexer .sequencer_key)" = "$key" ] || die "the indexer was not given the sequencer's channel key"
for role in sequencer indexer; do
    is "$role" / '.api_version == 1' "the answers' shape is of another version than this scenario reads" '.api_version'
    is "$role" / '.lez.skipped_count == 0 and .lez.skipped_since_final_count == 0 and .lez.last_skipped == null' \
        "a finalized LEZ block was skipped on an honest LEZ" '.lez'
    is "$role" / '(.registries | length) == 1 and (has("config") or has("tree") or has("tree_id") | not) and (.lez | has("adopted_block_id") | not) and (.head | has("root") | not)' \
        "the answer has another shape than the registries in their list" '{registries: (.registries | length), lez, head}'
    is "$role" / '.registries[0] | (has("tree_id") | not) and (.tree | has("next_index") | not) and .config.tree_id != null and .config.next_index >= 2 and .tree.root != null' \
        "the registry states a fact twice or lacks its own keys" '.registries[0] | {config, tree}'
    is "$role" / '[paths(numbers) | map(tostring) | join(".")] | map(select(test("(^|\\.)(inconsistencies|reverted|clock_regressions|register|extend|slash|erase|skipped_since_final|orphans_since)$"))) == []' \
        "a count is named without _count" '[paths(numbers) | map(tostring) | join(".")]'
    is "$role" /roots/1000000 '(.roots | length) >= 1 and (.roots | length) <= 100' \
        "the window is not bounded" '.roots | length'
    is "$role" /roots/1000000 'all(.roots[]; (.batches | length) >= 1 and (.batches | length) <= 10 and .batch_count >= (.batches | length))' \
        "a root lists more batches than its bound" '[.roots[] | {batch_count, listed: (.batches | length)}]'
    is "$role" /roots/1000000 'all(.roots[].batches[]; (has("root") | not) and (has("superseded") | not) and has("changes") and has("channel_status"))' \
        "a batch states its run's root again" '.roots[0].batches[0]'
    is "$role" /roots/0 '.roots == []' "a window of 0 is not empty" '.roots | length'
    is "$role" /merkle_proof/0 '(has("newest_published") | not) and .proof.root != null and has("newest_finalized")' \
        "the proof's root is stated twice" '{newest_finalized, proof: .proof.root}'
done

all=$(zone_at sequencer /memberships)
live=$(printf '%s' "$all" | jq -r '.live_count')
[ "$live" -ge 2 ] || die "the registry holds $live live membership(s): run after the registrations"
[ "$(printf '%s' "$all" | jq -r '.limit == 1000 and .offset == 0 and (.live | length) == .live_count and (.expired | length) == .expired_count and (.ended | length) == .ended_count')" = true ] \
    || die "the whole list is not one page with its counts: $(printf '%s' "$all" | jq -c '{limit, offset, live_count, expired_count, ended_count}')"
[ "$live" = "$(zone_field sequencer '.registries[0].tree.live_leaf_count')" ] || die "live_count $live is not the tree's live leaf count"
page=$(paged sequencer /memberships 'limit=1&offset=1')
[ "$(printf '%s' "$page" | jq -r --argjson live "$live" '.limit == 1 and .offset == 1 and .live_count == $live and (.live | length) == 1')" = true ] \
    || die "limit=1&offset=1 does not serve one membership: $(printf '%s' "$page" | jq -c '{limit, offset, live_count, served: (.live | length)}')"
[ "$(printf '%s' "$page" | jq -r '.live[0].leaf_index')" = "$(printf '%s' "$all" | jq -r '.live[1].leaf_index')" ] \
    || die "the page at offset 1 does not start at the second membership"
[ "$(paged sequencer /memberships 'limit=999999999' | jq -r '.limit')" = 1000 ] || die "a limit above the bound is not the bound"
[ "$(paged sequencer /memberships "offset=$((live + 5))" | jq -r '.live | length')" = 0 ] || die "an offset past the end serves memberships"

roots=$(zone_at sequencer /roots/1000000 | jq -r '.roots | length')
echo "API_BOUNDS roots=$roots live=$live sequencer_key=${key:0:8}.."
