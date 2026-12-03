#!/usr/bin/env bash
# e2e/testnet/parity.sh: the zone's registry against the program's on-chain tree and config.
#
#   bash e2e/testnet/parity.sh [network.env]      # default e2e/testnet/testnet.env
#
# The zone mirrors the program's tree (depth 9, the same leaf at the same index) and removes a
# leaf when its membership expires, which the program does only at the Erase. So the two trees
# are compared leaf by leaf, not by root:
#   (i)   every non-empty on-chain leaf (index, value) is the zone's leaf at that index among
#         its `live` + `expired` memberships, and the zone holds no other leaf;
#   (ii)  the on-chain tree's next_index is the zone's tree.next_index;
#   (iii) the on-chain ConfigState's total_registrations and current_total_rate_limit are the
#         zone's `config` view (the immutable fields too, which the zone read from Initialize).
# The roots are printed, and compared only while the zone has no expired leaf (then they must
# be equal). The on-chain state comes from the public LEZ sequencer JSON-RPC (getAccountView:
# the tree main account's actor state under the merkle program, the config PDA's under the
# registration program); the zone's from `/` and `/memberships` (each membership view carries
# its `rate_commitment`, the leaf value; `/roots` is read as a fallback for a view without it).
# The zone never uses that RPC; this script is the one place it is called. Needs curl, jq,
# python3.
#
# Layouts (lez-rln rln-layouts at ef874a4):
#   tree main actor state = TreeMainLayout (169 bytes: depth u8 @0, next_index u64le @1,
#     current_root @9, 4 history roots @41) || cached default hashes ((depth + 1) x 32 bytes)
#     || sparse node map [count u16le, (offset u16le, hash 32)...] sorted by offset, where the
#     node (level, i) sits at offset (1 << level) - 1 + i: a leaf i at (1 << depth) - 1 + i,
#     absent when zero.
#   config actor state = borsh ConfigState, 160 bytes: merkle_program_id 32, tree_id 32,
#     price_per_unit u128le, treasury_account_id 32, total_registrations u64le,
#     max_total_rate_limit u64le, current_total_rate_limit u64le,
#     active_duration_for_new_memberships_sec u32le,
#     grace_period_duration_for_new_memberships_sec u32le, min_rate_limit u64le,
#     max_rate_limit u64le.
# Exit 0 when every row is PASS, 1 otherwise, 2 when something could not be read.

set -euo pipefail

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 2; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENV_FILE="${1:-$ROOT/testnet.env}"
# shellcheck source=/dev/null
. "$ENV_FILE"
for v in LEZ_SEQUENCER_URL ZONE_HTTP REGISTRATION_PROGRAM CONFIG_PDA MERKLE_PROGRAM TREE_MAIN; do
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

say "on-chain: tree main $TREE_MAIN under $MERKLE_PROGRAM, config $CONFIG_PDA under $REGISTRATION_PROGRAM ($LEZ_SEQUENCER_URL)"
account_view "$TREE_MAIN" "$MERKLE_PROGRAM" > "$work/tree.json" || die "getAccountView (tree main) failed"
account_view "$CONFIG_PDA" "$REGISTRATION_PROGRAM" > "$work/config.json" || die "getAccountView (config) failed"
rpc getLastBlockId > "$work/last.json" || die "getLastBlockId failed"
for f in tree config last; do
    if jq -e '.error' "$work/$f.json" >/dev/null 2>&1; then
        die "$f: $(jq -c '.error' "$work/$f.json")"
    fi
done
say "zone: http://$ZONE_HTTP"
zone / > "$work/summary.json" || die "the zone at $ZONE_HTTP does not answer /"
zone /memberships > "$work/memberships.json" || die "the zone at $ZONE_HTTP does not answer /memberships"
zone /roots/1000000 > "$work/roots.json" || die "the zone at $ZONE_HTTP does not answer /roots"

# The decode and the comparison (-I: no site, no env, nothing from the cwd).
python3 -I - "$work" "$MERKLE_PROGRAM" "$REGISTRATION_PROGRAM" <<'EOF'
import base64, json, struct, sys

work, merkle_program, registration_program = sys.argv[1], sys.argv[2], sys.argv[3]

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

tree = actor_state(load("tree"), merkle_program, "tree main")
config = actor_state(load("config"), registration_program, "config")
summary = load("summary")
memberships = load("memberships")
roots = load("roots")
last_block = load("last").get("result")

# ---- on chain: TreeMainLayout, cached defaults, sparse node map ---------------------------
HEADER = 169
if len(tree) < HEADER:
    sys.exit(f"tree main actor state is {len(tree)} bytes, below the {HEADER}-byte header")
depth = tree[0]
next_index = struct.unpack_from("<Q", tree, 1)[0]
chain_root = tree[9:41].hex()
sparse_at = HEADER + (depth + 1) * 32
chain_leaves = {}
if len(tree) >= sparse_at + 2:
    count = struct.unpack_from("<H", tree, sparse_at)[0]
    first_leaf = (1 << depth) - 1
    for k in range(count):
        at = sparse_at + 2 + 34 * k
        offset = struct.unpack_from("<H", tree, at)[0]
        node = tree[at + 2: at + 34].hex()
        if first_leaf <= offset < first_leaf + (1 << depth):
            chain_leaves[offset - first_leaf] = node

# ---- on chain: ConfigState (borsh, 160 bytes) ---------------------------------------------
if len(config) != 160:
    sys.exit(f"config actor state is {len(config)} bytes, not the 160 of ConfigState")
chain_config = {
    "merkle_program_id": config[0:32].hex(),
    "tree_id": config[32:64].hex(),
    "price_per_unit": str(int.from_bytes(config[64:80], "little")),
    "treasury_account_id": config[80:112].hex(),
    "total_registrations": struct.unpack_from("<Q", config, 112)[0],
    "max_total_rate_limit": struct.unpack_from("<Q", config, 120)[0],
    "current_total_rate_limit": struct.unpack_from("<Q", config, 128)[0],
    "active_duration_for_new_memberships_sec": struct.unpack_from("<I", config, 136)[0],
    "grace_period_duration_for_new_memberships_sec": struct.unpack_from("<I", config, 140)[0],
    "min_rate_limit": struct.unpack_from("<Q", config, 144)[0],
    "max_rate_limit": struct.unpack_from("<Q", config, 152)[0],
}

# ---- the zone -----------------------------------------------------------------------------
zone_config = summary.get("config")
zone_tree = summary.get("tree") or {}
zone_head = summary.get("head") or {}
live = memberships.get("live") or []
expired = memberships.get("expired") or []
# The on-chain tree holds a leaf until the Erase: the zone's live and expired leaves together.
# A leaf's value is poseidon(id_commitment, rate_limit), served as the membership's
# `rate_commitment`; the insert change of the batch that carried the leaf is the fallback (a
# leaf index is never reused, a reinsert after expiry has the same value).
zone_leaves = {
    int(m["leaf_index"]): (m.get("rate_commitment") or "").lower() or None for m in live + expired
}
for root in roots.get("roots") or []:
    for batch in root.get("batches") or []:
        for change in batch.get("changes") or []:
            if change.get("kind") == "insert" and change.get("rate_commitment"):
                index = int(change["leaf_index"])
                if index in zone_leaves and zone_leaves[index] is None:
                    zone_leaves[index] = change["rate_commitment"].lower()

rows = []
def row(check, ok, detail):
    rows.append(("PASS" if ok else "FAIL", check, detail))

# (i) leaves: the same index set, the same value where the zone's batches say it.
only_chain = sorted(set(chain_leaves) - set(zone_leaves))
only_zone = sorted(set(zone_leaves) - set(chain_leaves))
both = set(chain_leaves) & set(zone_leaves)
differ = sorted(i for i in both if zone_leaves[i] is not None and zone_leaves[i] != chain_leaves[i])
unknown = sorted(i for i in both if zone_leaves[i] is None)
detail = f"{len(chain_leaves)} on chain, {len(zone_leaves)} at the zone ({len(live)} live + {len(expired)} expired)"
if only_chain:
    detail += f"; only on chain: {only_chain}"
if only_zone:
    detail += f"; only at the zone: {only_zone}"
if differ:
    detail += f"; value differs at: {differ}"
if unknown:
    detail += f"; index only, no batch carries them yet: {unknown}"
row("(i)   leaves (index, value)", not (only_chain or only_zone or differ), detail)

# (ii) next_index, and the depth
row("(ii)  tree.next_index", zone_tree.get("next_index") == next_index,
    f"on chain {next_index}, zone {zone_tree.get('next_index')}")
row("      tree.depth", zone_tree.get("depth") == depth, f"on chain {depth}, zone {zone_tree.get('depth')}")

# (iii) config: the counters, then the immutable fields
if zone_config is None:
    row("(iii) config", False, "the zone has not read the registry's Initialize yet (config is null)")
else:
    for key in ("total_registrations", "current_total_rate_limit"):
        row(f"(iii) config.{key}", zone_config.get(key) == chain_config[key],
            f"on chain {chain_config[key]}, zone {zone_config.get(key)}")
    counters = ("total_registrations", "current_total_rate_limit")
    bad = [k for k in chain_config if k not in counters
           and str(zone_config.get(k)).lower() != str(chain_config[k]).lower()]
    row("      config (immutable fields)", not bad, "all equal" if not bad else f"differ: {bad}")

# The roots: equal only while the zone holds no expired leaf; otherwise said, not decided.
zone_root = (zone_head.get("root") or "").lower()
if not expired:
    row("      root (no expired leaf at the zone)", zone_root == chain_root,
        f"on chain {chain_root[:16]}.., zone {zone_root[:16]}..")
else:
    rows.append(("INFO", "      root", f"on chain {chain_root[:16]}.., zone {zone_root[:16]}..: differ by "
                 f"design, {len(expired)} expired leaf(ves) removed at the zone and not erased on chain"))
rows.append(("INFO", "      head", f"zone at LEZ block {zone_head.get('lez_block_id')}, LEZ sequencer at "
             f"block {last_block}; a lag explains a transient mismatch, inconsistencies={summary.get('inconsistencies')}"))

width = max(len(r[1]) for r in rows)
for status, check, detail in rows:
    print(f"{status:4} {check.ljust(width)}  {detail}")
sys.exit(0 if all(r[0] != "FAIL" for r in rows) else 1)
EOF
