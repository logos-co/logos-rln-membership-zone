#!/usr/bin/env bash
# e2e/lib.sh: shared by the e2e scripts (bash only). Source it after reading a network env file.
#
# Needs: curl, jq, python3. State and secrets live under E2E_STATE (default
# e2e/<NETWORK>/state, gitignored): the payer wallet, state.json.

set -euo pipefail

say() { printf '%s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

# This directory and the repository root.
E2E_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)"
REPO_DIR="$(cd "$E2E_DIR/.." && pwd)"

E2E_STATE="${E2E_STATE:-$E2E_DIR/${NETWORK:?NETWORK unset}/state}"
STATE_JSON="$E2E_STATE/state.json"
PAYER_WALLET="$E2E_STATE/payer-wallet"
mkdir -p "$E2E_STATE"
chmod 700 "$E2E_STATE"
[ -f "$STATE_JSON" ] || echo '{}' > "$STATE_JSON"

# state.json key/value: state_get <k>, state_set <k> <v>, state_del <k>.
state_get() { jq -r --arg k "$1" '.[$k] // empty' "$STATE_JSON"; }
state_set() {
    jq --arg k "$1" --arg v "$2" '.[$k] = $v' "$STATE_JSON" > "$STATE_JSON.tmp" \
        && mv "$STATE_JSON.tmp" "$STATE_JSON"
}
state_del() {
    jq --arg k "$1" 'del(.[$k])' "$STATE_JSON" > "$STATE_JSON.tmp" && mv "$STATE_JSON.tmp" "$STATE_JSON"
}

# ---- memberships -----------------------------------------------------------------------------
# Every registration this harness made, per registry and by leaf index:
# `registries.<TREE_ID>.memberships.<leaf>` = {leaf_index, identity_secret, id_commitment}.
# Every registry numbers its leaves from 0, so the env's TREE_ID is part of the key. The secret
# is born in `register_member` and cannot be read back from anywhere, so it lives here; the
# id_commitment is what the zone serves for that leaf (cross-checked against
# `register_member`'s `ID_COMMITMENT=`). A state.json of before the registries were told apart
# keeps its records at the top-level `memberships`, which names no registry: they stay there
# and are not read (README.md of the testnet target says how to move one).

membership_set() {
    jq --arg tree "${TREE_ID:?TREE_ID unset}" --arg leaf "$1" --arg id "$2" --arg secret "$3" \
        '.registries[$tree].memberships[$leaf] = {leaf_index: ($leaf | tonumber), identity_secret: $secret, id_commitment: $id}' \
        "$STATE_JSON" > "$STATE_JSON.tmp" && mv "$STATE_JSON.tmp" "$STATE_JSON"
}
# "<leaf> <id_commitment> <identity_secret>" of the leaf given, or of the newest one on record,
# in the env's registry.
membership_pick() {
    if [ -n "${1:-}" ]; then
        jq -r --arg tree "${TREE_ID:?TREE_ID unset}" --arg leaf "$1" \
            '.registries[$tree].memberships[$leaf] | select(. != null) | "\($leaf) \(.id_commitment) \(.identity_secret)"' "$STATE_JSON"
    else
        jq -r --arg tree "${TREE_ID:?TREE_ID unset}" \
            '.registries[$tree].memberships // {} | to_entries | sort_by(.key | tonumber) | last | select(. != null) | "\(.key) \(.value.id_commitment) \(.value.identity_secret)"' "$STATE_JSON"
    fi
}

# register_submit: one registration from the payer (lez-rln `register_member`, rate limit 100,
# its `USER_MESSAGE_LIMIT`). The tool prints `CONFIG_ACCOUNT=`, `LEAF_INDEX=`,
# `IDENTITY_SECRET_HASH=` (the identity secret, 32 bytes little-endian in hex) and
# `ID_COMMITMENT=`. Cross-checks with the zone once it serves `/merkle_proof/<leaf>`. Records
# {leaf_index, identity_secret, id_commitment}; prints "<leaf> <id_commitment>". Needs lez_rln_env.
register_submit() {
    local register_member out config_account leaf_index identity_secret printed_id before after answer id_commitment
    register_member=$(lez_rln_bin register_member)
    before=$(lez_balance "$LEZ_RLN_PAYER")
    [ -n "$before" ] || die "cannot read the payer's balance from $LEZ_SEQUENCER_URL"
    ge "$before" "$PAYER_MIN" || die "payer $LEZ_RLN_PAYER holds $before, less than PAYER_MIN $PAYER_MIN (price + fee reserve)"
    say "registering from $LEZ_RLN_PAYER (balance $before, gas limit $LEZ_RLN_GAS_LIMIT)"
    out=$("$register_member") || die "register_member failed"
    after=$(lez_balance "$LEZ_RLN_PAYER")
    say "payer balance $before -> $after: the registration cost $(python3 -c "print(int('$before') - int('${after:-0}'))") atomic (price + fee)"
    printf '%s\n' "$out" | grep -v '^IDENTITY_SECRET_HASH=' >&2 || true
    config_account=$(printf '%s\n' "$out" | sed -n 's/^CONFIG_ACCOUNT=//p')
    leaf_index=$(printf '%s\n' "$out" | sed -n 's/^LEAF_INDEX=//p')
    identity_secret=$(printf '%s\n' "$out" | sed -n 's/^IDENTITY_SECRET_HASH=//p')
    printed_id=$(printf '%s\n' "$out" | sed -n 's/^ID_COMMITMENT=//p')
    [ -n "$leaf_index" ] && [ -n "$identity_secret" ] || die "register_member printed no LEAF_INDEX / IDENTITY_SECRET_HASH"
    [ "$config_account" = "$CONFIG_PDA" ] \
        || say "warning: register_member's CONFIG_ACCOUNT $config_account is not CONFIG_PDA $CONFIG_PDA of the env"
    # The secret is on record before anything else can fail.
    membership_set "$leaf_index" "$printed_id" "$identity_secret"

    say "waiting for the zone to serve leaf $leaf_index: the LEZ block must be adopted on Bedrock first"
    answer=$(membership_wait_known "$leaf_index" 1200)
    id_commitment=$(printf '%s' "$answer" | jq -r '.id_commitment')
    [ -n "$id_commitment" ] && [ "$id_commitment" != "null" ] || die "the zone serves leaf $leaf_index without an id_commitment"
    [ -z "$printed_id" ] || [ "$printed_id" = "$id_commitment" ] \
        || die "the zone serves id_commitment $id_commitment for leaf $leaf_index, register_member printed $printed_id"
    membership_set "$leaf_index" "$id_commitment" "$identity_secret"
    say "leaf $leaf_index: $(membership_status "$answer")"
    echo "$leaf_index $id_commitment"
}

# membership_wait_known <leaf_index or id_commitment> [seconds]: polls the zone at ZONE_HTTP
# until it serves the membership (HTTP 200: `id_commitment`, `rate_commitment`, `status`,
# `in_tree`); prints that answer.
membership_wait_known() {
    local key="$1" limit="${2:-1200}" i answer
    for i in $(seq 1 $((limit / 10))); do
        if answer=$(zone_try "/merkle_proof/$key" 2>/dev/null) \
            && [ "$(printf '%s' "$answer" | jq -r '.id_commitment != null' 2>/dev/null)" = "true" ]; then
            printf '%s' "$answer"
            return 0
        fi
        [ $((i % 6)) -eq 0 ] && say "  $((i / 6)) min: not seen by the zone; LEZ last inscribed $(lez_l1_lag) Bedrock slots ago"
        sleep 10
    done
    die "the zone at $ZONE_HTTP does not serve $key within $limit s"
}

# membership_wait_active <leaf_index or id_commitment> [seconds]: until the zone shows the
# leaf `in_tree` with `status` `active`; prints that answer.
membership_wait_active() {
    local key="$1" limit="${2:-1200}" i answer
    for i in $(seq 1 $((limit / 10))); do
        answer=$(zone_try "/merkle_proof/$key" 2>/dev/null) || answer=""
        if [ "$(printf '%s' "$answer" | jq -r '.in_tree == true and .status == "active"' 2>/dev/null)" = "true" ]; then
            printf '%s' "$answer"
            return 0
        fi
        [ $((i % 6)) -eq 0 ] && say "  $((i / 6)) min: $(membership_status "$answer")"
        sleep 10
    done
    die "the zone at $ZONE_HTTP does not show $key in the tree and active within $limit s: $(membership_status "$answer")"
}

# membership_wait_batched <leaf_index or id_commitment> [seconds]: until the membership's leaf
# is in the tree with a proof (a batch carries its root); prints that answer.
membership_wait_batched() {
    local key="$1" limit="${2:-1200}" i answer
    for i in $(seq 1 $((limit / 10))); do
        answer=$(zone_try "/merkle_proof/$key" 2>/dev/null) || answer=""
        if [ "$(printf '%s' "$answer" | jq -r '.in_tree == true and .proof != null' 2>/dev/null)" = "true" ]; then
            printf '%s' "$answer"
            return 0
        fi
        [ $((i % 6)) -eq 0 ] && say "  $((i / 6)) min: $(membership_status "$answer")"
        sleep 10
    done
    die "the zone at $ZONE_HTTP did not apply and batch $key within $limit s: $(membership_status "$answer")"
}

# ---- chain reads ---------------------------------------------------------------------------
# The LEZ JSON-RPC, the Bedrock node's HTTP API, the zone's HTTP API.

lez_rpc() {
    curl -sS -m 30 -X POST -H 'content-type: application/json' \
        -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-[]}}" "$LEZ_SEQUENCER_URL"
}
# The native balance of a LEZ account (base58 or 64 hex), from the public sequencer RPC
# (`getAccountBalance`); empty when the RPC does not answer.
lez_balance() { lez_rpc getAccountBalance "[\"$1\"]" | jq -r '.result // empty'; }
# The same through the payer's wallet (lez-rln `account_balance --of`, the tool's own view);
# needs lez_rln_env. The tool answers {"account":"<64 hex>","balance":"<decimal>"}.
lez_balance_tool() { "$(lez_rln_bin account_balance)" --of "$1" | jq -r '.balance'; }
bedrock() { curl -sS -m 60 "$@"; }
bedrock_info() { bedrock "http://$BEDROCK_HTTP/cryptarchia/info" | jq '.cryptarchia_info'; }
bedrock_wallet() { bedrock "http://$BEDROCK_HTTP/wallet/$1/balance"; }
# A Zone carries one or more registries and every answer the scripts read is about one: the
# env file's REGISTRY_ID, named on every request (`?registry=`; a zone of one registry takes it
# too).
registry_query() {
    [ -z "${REGISTRY_ID:-}" ] || printf '?registry=%s' "$REGISTRY_ID"
}
# zone: the body whatever the status (a 404 is JSON too); zone_try: fails on a non-2xx answer.
zone() { curl -sS -m 30 "http://$ZONE_HTTP$1$(registry_query)"; }
zone_try() { curl -sS -f -m 30 "http://$ZONE_HTTP$1$(registry_query)"; }

# Bedrock slots since the LEZ channel's newest inscription (its tip on the node): under ~200
# LEZ inscribes as usual; thousands means LEZ produces blocks the zone cannot see on Bedrock yet.
lez_l1_lag() {
    local now tip
    now=$(bedrock_info | jq -r '.slot')
    tip=$(bedrock "http://$BEDROCK_HTTP/channel/$LEZ_CHANNEL_ID" | jq -r '.tip_slot // 0')
    echo $((now - tip))
}

# One line on where a membership stands, from the zone's /merkle_proof answer (the
# leaf `in_tree` or not, `status` active / grace_period / expired / ended, `ended` slash /
# erase), or
# unknown; always with how long LEZ has not inscribed.
membership_status() {
    local answer="$1" lag
    lag=$(lez_l1_lag)
    printf '%s' "$answer" | jq -r --argjson lag "$lag" '
        if .in_tree == true and .proof != null then "on Bedrock: \(.status), registered in LEZ block \(.registered.lez_block_id) (tx \(.registered.lez_tx_hash[0:8])..), in a batch (root \(.proof.root[0:8])..)"
        elif .in_tree == true then "on Bedrock: \(.status), registered in LEZ block \(.registered.lez_block_id) (tx \(.registered.lez_tx_hash[0:8])..), no batch carries it yet"
        elif .ended != null then "on Bedrock: ended (\(.ended)) in LEZ block \(.ended_at.lez_block_id)"
        elif .status == "expired" then "on Bedrock: expired at \(.expires_at_ms) ms, leaf removed, not erased yet"
        else "not seen by the zone; LEZ last inscribed \($lag) Bedrock slots ago" end' 2>/dev/null \
        || echo "not seen by the zone; LEZ last inscribed $lag Bedrock slots ago"
}

# ---- a root on Bedrock ---------------------------------------------------------------------
# A root the zone computes is at `head.root` until a batch carries it; `/roots/{n}` lists the
# n newest roots batches carry, each batch with its `channel_status` (the Zone SDK's word):
# `pending` (published, no Bedrock block yet; `/` names it `in_flight`), `adopted` (in a
# block) or `finalized` (hours later), and its `changes` (`kind` insert / remove, `leaf_index`,
# `rate_commitment`). `verify_proof` trusts every root a batch carries, `--finalized-only` the
# finalized ones.
#
# root_wait_published <jq filter over a root entry> [jq --arg ...]: polls `/roots/5` for the
# entry the filter selects until a batch carries it, says the minutes spent, and prints the
# producing batch's `channel_status`. Fails after 30 minutes.
root_wait_published() {
    local filter="$1"; shift
    local status="" i
    for i in $(seq 1 180); do
        status=$(zone /roots/5 | jq -r "$@" \
            ".roots[] | select((.batches | length) > 0 and ($filter)) | .batches[0].channel_status" | head -1)
        case "$status" in
            finalized) say "  a batch carries it, finalized on Bedrock"; echo "$status"; return 0 ;;
            adopted|pending) say "  a batch carries it ($status on Bedrock, finality hours away)"; echo "$status"; return 0 ;;
        esac
        [ $((i % 6)) -eq 0 ] && say "  no batch yet after $((i / 6)) min: the sequencer publishes on its own schedule"
        sleep 10
    done
    return 1
}

# root_wait_insert <leaf_index>: polls `/roots/20` until a batch carries the `insert` change
# of that leaf; prints "<root> <channel_status>" of the root that batch produced. Fails after
# 30 minutes.
root_wait_insert() {
    local leaf="$1" found="" i
    for i in $(seq 1 180); do
        found=$(zone /roots/20 | jq -r --argjson leaf "$leaf" \
            '.roots[] | . as $r | .batches[] | select(any(.changes[]; .kind == "insert" and .leaf_index == $leaf)) | "\($r.root) \(.channel_status)"' | head -1)
        if [ -n "$found" ]; then
            say "  a batch inserting leaf $leaf carries root ${found%% *} (${found##* } on Bedrock)"
            echo "$found"
            return 0
        fi
        [ $((i % 6)) -eq 0 ] && say "  no batch inserting leaf $leaf after $((i / 6)) min: the sequencer publishes on its own schedule"
        sleep 10
    done
    return 1
}

# ---- the LEZ payer -------------------------------------------------------------------------
# The wallet config the LEZ v0.4.1 `wallet` crate reads (`WalletConfig` in
# lez/wallet/src/config.rs): `sequencer.sequencer_addr`, the four polling keys, and the
# optional `gas_limit` (the most execution gas a public transaction declares; the lez-rln
# tools declare their own, `LEZ_RLN_GAS_LIMIT`, so this one serves the simulation budget).
# The file lives at `<LEE_WALLET_HOME_DIR>/wallet_config.json` (wallet `utils.rs`
# `fetch_config_path`), the storage at `storage.json` beside it.
write_wallet_config() {
    jq -n --arg s "$LEZ_SEQUENCER_URL/" '{sequencer:{sequencer_addr:$s}, seq_poll_timeout:"30s",
        seq_tx_poll_max_blocks:15, seq_poll_max_retries:10, seq_block_poll_max_amount:100,
        gas_limit:10000000}' > "$PAYER_WALLET/wallet_config.json"
}

# The LEZ payer: minted once into PAYER_WALLET (lez-rln `mint_payer`) and recorded as `payer`
# (its account id, base58) and `payer_public_key` (its initial key, 66 hex: the key type byte,
# then the key commitment; what a LEZ 0.4 deposit names); an existing one is kept, its wallet
# config refreshed. `mint_payer` prints the id on line 1 and the key on line 2
# (`--public-key`: the key alone). The storage is unencrypted (`LEE_WALLET_PASSWORD` empty).
payer_mint() {
    local mint_payer out payer key
    mint_payer=$(lez_rln_bin mint_payer)
    if [ -n "$(state_get payer)" ] && [ -f "$PAYER_WALLET/storage.json" ]; then
        write_wallet_config
        [ -n "$(state_get payer_public_key)" ] || state_set payer_public_key "$(payer_public_key)"
        say "payer $(state_get payer) (key $(state_get payer_public_key); wallet $PAYER_WALLET)"
        return 0
    fi
    mkdir -p "$PAYER_WALLET"
    write_wallet_config
    out=$(LEE_WALLET_HOME_DIR="$PAYER_WALLET" LEE_WALLET_PASSWORD="" "$mint_payer") || die "mint_payer failed"
    chmod 600 "$PAYER_WALLET/storage.json"
    payer=$(printf '%s\n' "$out" | sed -n 1p)
    key=$(printf '%s\n' "$out" | sed -n 2p)
    [ -n "$payer" ] && [ -n "$key" ] || die "mint_payer printed no id and key: $out"
    state_set payer "$payer"
    state_set payer_public_key "$key"
    say "minted payer $payer, initial key $key (wallet $PAYER_WALLET; back it up once it holds funds)"
}

# The payer's initial key (66 hex), recorded by payer_mint or read from the wallet
# (`mint_payer --public-key` works on the wallet file, no chain).
payer_public_key() {
    local key
    key=$(state_get payer_public_key)
    [ -n "$key" ] && { echo "$key"; return 0; }
    [ -f "$PAYER_WALLET/storage.json" ] || die "no payer wallet under $PAYER_WALLET: run the payer step"
    key=$(LEE_WALLET_HOME_DIR="$PAYER_WALLET" LEE_WALLET_PASSWORD="" "$(lez_rln_bin mint_payer)" --public-key) \
        || die "mint_payer --public-key failed"
    echo "$key" | tail -1
}

# The LEZ 0.4 deposit metadata as the JSON array of its bytes, for the node's /channel/deposit
# (`DepositOp.metadata` is a bounded `Vec<u8>`, serde-read as an array of numbers):
# borsh(DepositMetadata { recipient: DepositRecipient::Identified(PublicAccountEvidence::Key(
# <initial key>)) }) = 0x01 (Identified) || 0x00 (Key) || the 33-byte initial key, so hex
# `0100` followed by the payer's 66-hex initial key (`payer_public_key`). LEZ 0.3 took the raw
# 32-byte account id instead; a deposit with that metadata is not credited on 0.4.
deposit_metadata_json() {
    python3 -I - "$1" <<'EOF'
import json, sys
key = sys.argv[1].strip().lower().removeprefix("0x")
if len(key) != 66:
    sys.exit("the payer's initial key must be 66 hex (key type byte + 32-byte commitment), got %d" % len(key))
print(json.dumps(list(bytes.fromhex("0100" + key))))
EOF
}

# Integer compare beyond what bash carries (balances are u128).
ge() { python3 -c 'import sys; sys.exit(0 if int(sys.argv[1]) >= int(sys.argv[2]) else 1)' "$1" "$2"; }

# A lez-rln binary, release build first, debug second.
lez_rln_bin() {
    local name="$1" candidate
    for candidate in "$LEZ_RLN_CHECKOUT/lez-rln/target/release/$name" \
                     "$LEZ_RLN_CHECKOUT/lez-rln/target/debug/$name"; do
        [ -x "$candidate" ] && { echo "$candidate"; return 0; }
    done
    die "no $name under $LEZ_RLN_CHECKOUT/lez-rln/target: cargo build --release --bin $name there (LEZ_RLN_CHECKOUT)"
}

# A zone binary (`generate_proof`, `verify_proof`), release build first, debug second.
zone_bin() {
    local name="$1" candidate
    for candidate in "$REPO_DIR/target/release/$name" "$REPO_DIR/target/debug/$name"; do
        [ -x "$candidate" ] && { echo "$candidate"; return 0; }
    done
    die "no $name under $REPO_DIR/target: cargo build --release --bins"
}

# A base58 account id as 64 hex (the form the lez-rln tools take program ids in).
base58_to_hex() {
    python3 -I - "$1" <<'EOF'
import sys
alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
n = 0
for c in sys.argv[1].strip():
    n = n * 58 + alphabet.index(c)
print(n.to_bytes(32, "big").hex())
EOF
}

# A 64-hex account id as base58 (the form the zone, parity.sh and the env files take ids in;
# the local target needs it because lez-rln `run_setup` prints the program ids in hex).
hex_to_base58() {
    python3 -I - "$1" <<'EOF'
import sys
alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
raw = bytes.fromhex(sys.argv[1].strip().removeprefix("0x"))
n = int.from_bytes(raw, "big")
out = ""
while n:
    n, r = divmod(n, 58)
    out = alphabet[r] + out
print("1" * (len(raw) - len(raw.lstrip(b"\0"))) + out)
EOF
}

# The environment the lez-rln 0.5 binaries read (lez-rln/src/rln/client.rs,
# program_ids.rs; the LEZ v0.4.1 wallet crate), and the wallet config beside the storage:
#   LEE_WALLET_HOME_DIR              the wallet dir (wallet_config.json, storage.json)
#   LEE_WALLET_PASSWORD              the storage password; empty = unencrypted, never prompts
#   LEZ_RLN_PAYER                    the account that signs and pays (base58 or 64 hex)
#   LEZ_RLN_TREE_ID_HEX              the registry's tree id, 64 hex
#   LEZ_RLN_REGISTRATION_PROGRAM_ID  the registration program's account id, 64 hex
#   LEZ_RLN_GAS_LIMIT                the execution gas cap a transaction declares (2,000,000 for 0.5)
lez_rln_env() {
    [ -d "$PAYER_WALLET" ] || die "no payer wallet under $PAYER_WALLET: run the payer step"
    export LEE_WALLET_HOME_DIR="$PAYER_WALLET"
    export LEE_WALLET_PASSWORD=""
    write_wallet_config
    LEZ_RLN_PAYER="$(state_get payer)"
    export LEZ_RLN_PAYER
    [ -n "$LEZ_RLN_PAYER" ] || die "no payer on record: run the payer step"
    export LEZ_RLN_TREE_ID_HEX="$TREE_ID"
    LEZ_RLN_REGISTRATION_PROGRAM_ID="$(base58_to_hex "$REGISTRATION_PROGRAM")"
    export LEZ_RLN_REGISTRATION_PROGRAM_ID
    export LEZ_RLN_GAS_LIMIT="${LEZ_RLN_GAS_LIMIT:-2000000}"
}
