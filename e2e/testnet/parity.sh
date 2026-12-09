#!/usr/bin/env bash
# e2e/testnet/parity.sh: the zone's mirrored registry against the on-chain ConfigState.
#
#   bash e2e/testnet/parity.sh [network.env]      # default e2e/testnet/testnet.env
#
# The registration program keeps no Merkle tree: it keeps the registry's ConfigState (with
# `next_index`), and the zone derives the depth-20 membership tree from the program's messages
# in the LEZ blocks. This script compares:
#   (i)   the zone's tree.depth (20) and tree.capacity (2^20 = 1,048,576);
#   (ii)  the on-chain ConfigState's next_index against the zone's tree.next_index and
#         config.next_index;
#   (iii) the on-chain ConfigState's total_registrations, current_total_rate_limit and immutable
#         fields (zone_channel_id among them) against the zone's `config` view (read from
#         Initialize), and its zone_channel_id against the channel the zone publishes on.
# The on-chain state comes from the public LEZ sequencer JSON-RPC (getAccountView on CONFIG_PDA
# under REGISTRATION_PROGRAM); the zone's from `/` and `/memberships`. The zone never uses that
# RPC; this script is the one place it is called. Needs curl, jq, python3.
#
# Layout (lez-rln rln-layouts, the commit Cargo.toml pins):
#   config actor state = borsh ConfigState, 168 bytes: tree_id 32 (@0), price_per_unit u128le
#     (@32), treasury_account_id 32 (@48), total_registrations u64le (@80),
#     max_total_rate_limit u64le (@88), current_total_rate_limit u64le (@96),
#     active_duration_for_new_memberships_sec u32le (@104),
#     grace_period_duration_for_new_memberships_sec u32le (@108), min_rate_limit u64le (@112),
#     max_rate_limit u64le (@120), next_index u64le (@128), zone_channel_id 32 (@136).
# Exit 0 when every row is PASS, 1 otherwise, 2 when something could not be read.

set -euo pipefail

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 2; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENV_FILE="${1:-$ROOT/testnet.env}"
# shellcheck source=/dev/null
. "$ENV_FILE"
for v in LEZ_SEQUENCER_URL ZONE_HTTP REGISTRATION_PROGRAM CONFIG_PDA; do
    [ -n "${!v:-}" ] || die "$v is not set in $ENV_FILE"
done
for tool in curl jq python3; do
    command -v "$tool" >/dev/null || die "$tool is needed"
done

rpc() {
    curl -sS -m 60 -X POST -H 'content-type: application/json' \
        -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-[]}}" "$LEZ_SEQUENCER_URL"
}
# getAccountView takes one Actor {account_id, program_account_id} (base58 ids) and answers
# {nonce, data: {actor_states: {<program>: <bytes>}}}, or null for an account never written.
account_view() {
    rpc getAccountView "[{\"account_id\":\"$1\",\"program_account_id\":\"$2\"}]"
}
zone() { curl -sS -m 30 "http://$ZONE_HTTP$1"; }

work=$(mktemp -d "${TMPDIR:-/tmp}/zone-parity.XXXXXX")
trap 'rm -rf "$work"' EXIT

say "on-chain: config $CONFIG_PDA under $REGISTRATION_PROGRAM ($LEZ_SEQUENCER_URL)"
account_view "$CONFIG_PDA" "$REGISTRATION_PROGRAM" > "$work/config.json" || die "getAccountView (config) failed"
rpc getLastBlockId > "$work/last.json" || die "getLastBlockId failed"
for f in config last; do
    if jq -e '.error' "$work/$f.json" >/dev/null 2>&1; then
        die "$f: $(jq -c '.error' "$work/$f.json")"
    fi
done
say "zone: http://$ZONE_HTTP"
zone / > "$work/summary.json" || die "the zone at $ZONE_HTTP does not answer /"
zone /memberships > "$work/memberships.json" || die "the zone at $ZONE_HTTP does not answer /memberships"

# The decode and the comparison (-I: no site, no env, nothing from the cwd).
python3 -I - "$work" "$REGISTRATION_PROGRAM" <<'EOF'
import base64, json, struct, sys

work, registration_program = sys.argv[1], sys.argv[2]

def load(name):
    with open(f"{work}/{name}.json") as f:
        return json.load(f)

def as_bytes(value):
    """An actor state as the RPC serializes it: a JSON array of bytes (serde Vec<u8>), or a
    hex / base64 string from another encoder."""
    if value is None:
        return b""
    if isinstance(value, list):
        return bytes(value)
    if isinstance(value, str):
        s = value.strip().removeprefix("0x")
        try:
            return bytes.fromhex(s)
        except ValueError:
            return base64.b64decode(s)
    sys.exit(f"cannot read an actor state of type {type(value).__name__}")

def actor_state(view, program, what):
    result = view.get("result")
    if result is None:
        sys.exit(f"{what}: the account was never written (getAccountView answered null)")
    states = result.get("data", {}).get("actor_states", {})
    if program not in states:
        sys.exit(f"{what}: no actor state under program {program} (present: {list(states)})")
    return as_bytes(states[program])

config = actor_state(load("config"), registration_program, "config")
summary = load("summary")
memberships = load("memberships")
last_block = load("last").get("result")

# ---- on chain: ConfigState (borsh, 168 bytes, rln-layouts CONFIG_STATE_SIZE) -----------------
EXPECTED_DEPTH = 20
EXPECTED_CAPACITY = 1 << EXPECTED_DEPTH
CONFIG_STATE_SIZE = 168
if len(config) != CONFIG_STATE_SIZE:
    sys.exit(f"config actor state is {len(config)} bytes, not the {CONFIG_STATE_SIZE} of ConfigState: "
             "a program of another layout")
chain_config = {
    "tree_id": config[0:32].hex(),
    "price_per_unit": str(int.from_bytes(config[32:48], "little")),
    "treasury_account_id": config[48:80].hex(),
    "total_registrations": struct.unpack_from("<Q", config, 80)[0],
    "max_total_rate_limit": struct.unpack_from("<Q", config, 88)[0],
    "current_total_rate_limit": struct.unpack_from("<Q", config, 96)[0],
    "active_duration_for_new_memberships_sec": struct.unpack_from("<I", config, 104)[0],
    "grace_period_duration_for_new_memberships_sec": struct.unpack_from("<I", config, 108)[0],
    "min_rate_limit": struct.unpack_from("<Q", config, 112)[0],
    "max_rate_limit": struct.unpack_from("<Q", config, 120)[0],
    "next_index": struct.unpack_from("<Q", config, 128)[0],
    "zone_channel_id": config[136:168].hex(),
}

# ---- the zone -------------------------------------------------------------------------------
zone_config = summary.get("config")
zone_tree = summary.get("tree") or {}
zone_head = summary.get("head") or {}
live = memberships.get("live") or []
expired = memberships.get("expired") or []
ended = memberships.get("ended") or []

rows = []
def row(check, ok, detail):
    rows.append(("PASS" if ok else "FAIL", check, detail))

# (i) depth and capacity
row("(i)   tree.depth", zone_tree.get("depth") == EXPECTED_DEPTH,
    f"expected {EXPECTED_DEPTH}, zone {zone_tree.get('depth')}")
row("      tree.capacity", zone_tree.get("capacity") == EXPECTED_CAPACITY,
    f"expected {EXPECTED_CAPACITY}, zone {zone_tree.get('capacity')}")

# (ii) next_index
chain_next = chain_config["next_index"]
row("(ii)  tree.next_index", zone_tree.get("next_index") == chain_next,
    f"on chain {chain_next}, zone {zone_tree.get('next_index')}")

# (iii) config: counters, next_index, and immutable fields
if zone_config is None:
    row("(iii) config", False, "the zone has not read the registry's Initialize yet (config is null)")
else:
    for key in ("total_registrations", "current_total_rate_limit", "next_index"):
        row(f"(iii) config.{key}", zone_config.get(key) == chain_config[key],
            f"on chain {chain_config[key]}, zone {zone_config.get(key)}")
    counters = ("total_registrations", "current_total_rate_limit", "next_index")
    bad = [k for k in chain_config if k not in counters
           and str(zone_config.get(k)).lower() != str(chain_config[k]).lower()]
    row("      config (immutable fields)", not bad, "all equal" if not bad else f"differ: {bad}")
# The registry belongs to the Zone channel the zone publishes on (`zone_channel_id` in `/`).
row("      zone_channel_id", summary.get("zone_channel_id") == chain_config["zone_channel_id"],
    f"on chain {chain_config['zone_channel_id'][:16]}.., "
    f"zone publishes on {str(summary.get('zone_channel_id'))[:16]}..")

zone_root = (zone_head.get("root") or "").lower()
rows.append(("INFO", "      memberships",
             f"{len(live)} live, {len(expired)} expired, {len(ended)} ended; head root {zone_root[:16]}.."))
rows.append(("INFO", "      head", f"zone at LEZ block {zone_head.get('lez_block_id')}, LEZ sequencer at "
             f"block {last_block}; a lag explains a transient mismatch, inconsistencies={summary.get('inconsistencies')}"))

width = max(len(r[1]) for r in rows)
for status, check, detail in rows:
    print(f"{status:4} {check.ljust(width)}  {detail}")
sys.exit(0 if all(r[0] != "FAIL" for r in rows) else 1)
EOF
