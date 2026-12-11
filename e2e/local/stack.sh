#!/usr/bin/env bash
# e2e/local/stack.sh: the whole stack on one machine, the `local` e2e target.
#
#   bash e2e/local/stack.sh [check|bedrock|payer|lez|program|zone-env|all|status|down [-v]]
#
# The stack: a Bedrock dev node in docker (the LEZ v0.4.1 checkout's bedrock/: one validator,
# 4 s slots, finality in seconds with security_param 3, the API on 18080, a funded wallet key),
# a LEZ v0.4.1 sequencer in bedrock mode (`sequencer_service`, built from the checkout) that
# creates and inscribes into the channel 0101..01 on that node (the local network config with
# the payer funded at genesis by its INITIAL KEY and a short block time, RISC0_DEV_MODE=1: no
# proving), the lez-rln 0.5 registration program deployed on it with one registry
# (lez-rln `run_setup`), and the zone node reading all of it from the LEZ channel on Bedrock.
# Every step checks before it acts, so a re-run resumes; the scenarios (register.sh, proof.sh,
# parity.sh and e2e/local/scenarios/) then take e2e/local/local.env like any target.
#
# Steps, in order (`all` runs the first six):
#   check     the tools, the LEZ checkout (v0.4.1: bedrock/, the local network config), the
#             lez-rln bins and the guest binary run_setup deploys, the zone bins
#   bedrock   the dev node: resolve its binary, `docker compose up`, wait for `Following`
#   payer     mint the LEZ payer wallet (it is funded at the LEZ genesis by `lez`)
#   lez       the LEZ sequencer in the background (log under the state dir): `setup` the home
#             from the patched config once, then `start`; records the Bedrock slot the channel
#             is created at (LEZ_FIRST_SLOT). Builds sequencer_service if run.sh has not.
#   program   deploy the registration program and initialize the registry from the payer
#             (run_setup); records the program, registry id, config PDA and tree id in state.json
#   program-mix  initialize a second registry (`mix`, rate limit 20 to 100) on the same program;
#             the zone carries both on its one channel (zone.env names both in REGISTRY_ID)
#   zone-env  write zone.env for the zone node and print how to run it
#   status    what runs where
#   down      stop the LEZ sequencer and the dev node; `down -v` also wipes the chain, the
#             sequencer home, the payer wallet and state.json: a fresh stack next time

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
. "$ROOT/local.env"
# shellcheck source=/dev/null
. "$ROOT/../lib.sh"

STEP="${1:-all}"
shift || true

LEZ_HOME="$E2E_STATE/lez-home"                  # the sequencer's home: RocksDB, keys, its config
LEZ_CONFIG="$E2E_STATE/sequencer_config.json"   # the local network config, patched (setup copies it)
LEZ_LOG="$E2E_STATE/lez-stack.log"
LEZ_BIN="${LEZ_BIN:-$LEZ_CHECKOUT/target/release/sequencer_service}"
LEZ_RPC="${LEZ_SEQUENCER_URL#http://}"          # host:port the RPC listens on
LEZ_METRICS_ADDR="${LEZ_METRICS_ADDR:-127.0.0.1:9040}"
ZONE_ENV="$E2E_STATE/zone.env"
LEZ_BLOCK_TIME="${LEZ_BLOCK_TIME:-2s}"           # must stay under posting_timeout (25 s)
# LIB slots an unmined LEZ inscription waits before LEZ orphans it and rewinds (sequencer_core
# `stale_refund_slots`, default 300 = 20 min at 4 s slots; 50 is the smallest nonzero value).
LEZ_STALE_REFUND_SLOTS="${LEZ_STALE_REFUND_SLOTS:-50}"
LEZ_GENESIS_BALANCE="${LEZ_GENESIS_BALANCE:-10000000000000}"
LEZ_RLN_TREE_LABEL="${LEZ_RLN_TREE_LABEL:-relay}"
LEZ_RLN_MIX_LABEL="${LEZ_RLN_MIX_LABEL:-mix}"
# The dev node's funded wallet key (bedrock/node-config.yaml `funding_pk`, the LEZ Justfile's
# BEDROCK_FUNDING_PUBLIC_KEY; 48 notes of 1e6 at genesis): pays the LEZ channel and its
# inscriptions AND the zone's batches. Two spenders on one key sometimes pick the same note:
# seen once on 2026-12-04 (the correction scenario published two batches within a second), LEZ's
# inscriptions chained on the taken note stayed unmined for its stale wait and it rewound its
# head; the stack sets that wait short (write_lez_config), so such a stall lasts minutes.
# The node's OTHER funded key, the SDP wallet key ed26.. (one note of 1e12), must NOT be
# spent: that note is the single validator's leader stake. Tried on 2026-12-04: with the zone
# paying from it, the next epoch rotation found a stake distribution of 1 (`new_total_stake=1`
# in the node log) and the dev node produced no block ever again.
NODE_WALLET_PK=2e03b2eff5a45478e7e79668d2a146cf2c5c7925bce927f2b1c67f2ab4fc0d26
ZONE_FUNDING_PK="${ZONE_FUNDING_PK:-$NODE_WALLET_PK}"
GUEST_DIR="$LEZ_RLN_CHECKOUT/lez-rln/methods/guest/target/riscv32im-risc0-zkvm-elf/docker"

lez_tag() {
    git -C "$LEZ_CHECKOUT" describe --tags --exact-match 2>/dev/null \
        || git -C "$LEZ_CHECKOUT" rev-parse --short HEAD
}
# Empty while the node does not answer (a starting node refuses or drops the connection).
node_phase() { bedrock "http://$BEDROCK_HTTP/cryptarchia/info" 2>/dev/null | jq -r '.phase // empty' 2>/dev/null || true; }
lez_last_block() { lez_rpc getLastBlockId 2>/dev/null | jq -r '.result // empty'; }
lez_channel_tip() { bedrock "http://$BEDROCK_HTTP/channel/$LEZ_CHANNEL_ID" 2>/dev/null | jq -r '.tip_slot // empty'; }
lez_seq_pids() { pgrep -f "sequencer_service start $LEZ_HOME" || true; }

step_check() {
    local tool name
    for tool in docker cargo jq python3 curl lsof; do
        command -v "$tool" >/dev/null || die "$tool is needed"
    done
    docker info >/dev/null 2>&1 || die "docker is not running"
    [ -f "$LEZ_CHECKOUT/bedrock/docker-compose.yml" ] && [ -f "$LEZ_CHECKOUT/lez/sequencer/service/networks/local.json" ] \
        || die "no LEZ checkout at $LEZ_CHECKOUT: git clone --branch v0.4.1 https://github.com/logos-blockchain/logos-execution-zone $LEZ_CHECKOUT (LEZ_CHECKOUT), or run.sh prepare"
    [ "$(lez_tag)" = v0.4.1 ] || say "warning: the LEZ checkout is at $(lez_tag), the zone pins v0.4.1"
    for name in mint_payer run_setup register_member account_balance; do
        lez_rln_bin "$name" >/dev/null
    done
    [ -f "$GUEST_DIR/rln_registration.bin" ] \
        || die "no guest binary $GUEST_DIR/rln_registration.bin: run.sh build makes it (cargo risczero build in docker, then the strip)"
    [ -x "$LEZ_BIN" ] || say "check: no $LEZ_BIN yet; the lez step builds it (cargo build --release -p sequencer_service, long)"
    zone_bin generate_proof >/dev/null
    zone_bin verify_proof >/dev/null
    [ -x "$REPO_DIR/target/release/zone" ] || die "no $REPO_DIR/target/release/zone: cargo build --release --bins"
    say "check: ok (LEZ $(lez_tag), lez-rln $(git -C "$LEZ_RLN_CHECKOUT" rev-parse --short HEAD 2>/dev/null || echo '?') bins, guest binary, zone bins)"
}

step_bedrock() {
    if [ -n "$(node_phase)" ]; then
        say "bedrock: the dev node answers on $BEDROCK_HTTP"
    else
        say "bedrock: resolving the node binary and starting the dev node (docker)"
        (cd "$LEZ_CHECKOUT" && bash bedrock/tools/resolve_bedrock_node_in_docker.sh)
        (cd "$LEZ_CHECKOUT/bedrock" && docker compose up --build -d)
    fi
    local i phase
    for i in $(seq 1 120); do
        phase=$(node_phase)
        [ "$phase" = Following ] && break
        [ $((i % 12)) -eq 0 ] && say "  waiting for the dev node ($i x 5 s): phase ${phase:-no answer}"
        sleep 5
    done
    [ "$(node_phase)" = Following ] || die "the dev node is not Following after 10 minutes"
    say "bedrock: $(bedrock_info | jq -c '{slot, height, lib_slot, state}')"
}

step_payer() {
    payer_mint
}

# The local network config with the payer funded at genesis by its INITIAL KEY (genesis credits
# a key, not an account id: `supply_account.recipient.identified.key`, 66 hex), blocks every
# LEZ_BLOCK_TIME, the dev node as the Bedrock node. `setup` copies it into the home and draws a
# fresh genesis salt, so a chain recreated after `down -v` is a new zone.
write_lez_config() {
    python3 -I - "$LEZ_CHECKOUT/lez/sequencer/service/networks/local.json" "$LEZ_CONFIG" \
        "$(payer_public_key)" "$LEZ_GENESIS_BALANCE" "$LEZ_BLOCK_TIME" "http://$BEDROCK_HTTP" "$LEZ_CHANNEL_ID" \
        "$LEZ_STALE_REFUND_SLOTS" <<'PY'
import json, re, sys
src, dst, key, balance, block_time, node_url, channel, stale = sys.argv[1:9]
if not re.fullmatch(r"00[0-9a-f]{64}", key):
    sys.exit(f"the payer's initial key must be 66 hex starting 00, got {key!r}")
cfg = json.load(open(src))
actions = cfg["genesis"]["actions"]
actions[:] = [a for a in actions
              if a.get("supply_account", {}).get("recipient", {}).get("identified", {}).get("key") != key]
actions.append({"supply_account": {"recipient": {"identified": {"key": key}}, "balance": int(balance)}})
cfg["block_create_timeout"] = block_time
cfg["bedrock_config"]["node_url"] = node_url
cfg["bedrock_config"]["channel_id"] = channel
cfg["bedrock_config"]["stale_refund_slots"] = int(stale)
json.dump(cfg, open(dst, "w"), indent=2)
PY
}

step_lez() {
    local payer i
    payer=$(state_get payer)
    [ -n "$payer" ] || die "no payer: run the payer step first, the LEZ genesis funds it"
    if [ -n "$(lez_last_block)" ]; then
        say "lez: a LEZ sequencer answers on $LEZ_SEQUENCER_URL (block $(lez_last_block))"
    elif [ -n "$(lez_seq_pids)" ]; then
        say "lez: a LEZ sequencer is starting (pids $(lez_seq_pids | tr '\n' ' ')); waiting for its RPC"
    else
        [ "$(node_phase)" = Following ] || die "the dev node is not Following: run the bedrock step"
        if [ ! -x "$LEZ_BIN" ]; then
            say "lez: building sequencer_service (cargo build --release -p sequencer_service in $LEZ_CHECKOUT, long; log $E2E_STATE/build-lez.log)"
            (cd "$LEZ_CHECKOUT" && cargo build --release -p sequencer_service > "$E2E_STATE/build-lez.log" 2>&1) \
                || die "sequencer_service build failed: see $E2E_STATE/build-lez.log"
        fi
        if [ ! -f "$LEZ_HOME/sequencer_config.json" ]; then
            say "lez: writing the config (payer $payer funded at genesis by key $(payer_public_key), blocks every $LEZ_BLOCK_TIME)"
            write_lez_config
            # The slot the zone reads the LEZ channel from: the node's LIB now, before the
            # channel exists, so the channel's genesis is after it.
            [ -n "$(state_get lez_first_slot)" ] || state_set lez_first_slot "$(bedrock_info | jq -r '.lib_slot // 0')"
            say "lez: setting up the home $LEZ_HOME (channel created at start; LEZ_FIRST_SLOT $(state_get lez_first_slot))"
            "$LEZ_BIN" setup "$LEZ_HOME" --config "$LEZ_CONFIG" --funding-public-key "$NODE_WALLET_PK" --create-channel \
                >> "$LEZ_LOG" 2>&1 || die "sequencer_service setup failed: see $LEZ_LOG"
        fi
        say "lez: starting the sequencer (home $LEZ_HOME, RPC $LEZ_RPC, log $LEZ_LOG)"
        # Default features (rpc), as the LEZ Justfile: `prove` would pull the risc0 Metal kernels
        # on macOS; RISC0_DEV_MODE=1 skips proving anyway. `;` not `&&` before nohup: `cd && cmd &`
        # backgrounds the whole list and that shell would hold this script's pipes.
        (
            cd "$LEZ_CHECKOUT" || exit 1
            RISC0_DEV_MODE="${RISC0_DEV_MODE:-1}" RUST_LOG="${LEZ_RUST_LOG:-info,risc0_zkvm=warn,kameo=warn}" \
                nohup "$LEZ_BIN" start "$LEZ_HOME" --rpc-listen-address "$LEZ_RPC" \
                --metrics-listen-address "$LEZ_METRICS_ADDR" >> "$LEZ_LOG" 2>&1 < /dev/null &
        )
    fi
    for i in $(seq 1 120); do
        [ -n "$(lez_last_block)" ] && break
        [ -n "$(lez_seq_pids)" ] || die "the LEZ sequencer exited: see $LEZ_LOG"
        [ $((i % 6)) -eq 0 ] && say "  waiting for the sequencer RPC ($i x 10 s): $(tail -n 1 "$LEZ_LOG" 2>/dev/null | cut -c1-120)"
        sleep 10
    done
    [ -n "$(lez_last_block)" ] || die "the LEZ sequencer does not answer after 20 minutes: see $LEZ_LOG"
    for i in $(seq 1 60); do
        [ -n "$(lez_channel_tip)" ] && break
        [ $((i % 6)) -eq 0 ] && say "  waiting for the LEZ channel on the dev node ($i x 5 s)"
        sleep 5
    done
    [ -n "$(lez_channel_tip)" ] || die "the LEZ channel $LEZ_CHANNEL_ID is not on the dev node: see $LEZ_LOG"
    say "lez: block $(lez_last_block), channel tip at slot $(lez_channel_tip)"
}

# run_setup deploys the registration program (the guest .bin file, read by a path relative to
# lez-rln/) and initializes the registry the payer owns under LEZ_RLN_TREE_LABEL; it records the
# program id under $HOME/.logos-lez-rln, so HOME is the payer wallet dir here. It prints the ids
# in hex (program) and base58 (the accounts); state.json keeps both forms.
step_program() {
    local payer run_setup out program tree owner config_pda config_hex
    if [ -n "$(state_get registry_id)" ]; then
        say "program: $(state_get registration_program) (registry $(state_get registry_id), tree $(state_get tree_id))"
        return 0
    fi
    payer=$(state_get payer)
    [ -n "$payer" ] || die "no payer: run the payer step first"
    [ -n "$(lez_last_block)" ] || die "no LEZ sequencer on $LEZ_SEQUENCER_URL: run the lez step"
    ge "$(lez_balance "$payer")" "$PAYER_MIN" || die "payer $payer holds $(lez_balance "$payer"): not in this chain's genesis (down -v, then all)"
    run_setup=$(lez_rln_bin run_setup)
    write_wallet_config
    say "program: deploying the registration program and initializing the registry '$LEZ_RLN_TREE_LABEL' from $payer"
    out=$(cd "$LEZ_RLN_CHECKOUT/lez-rln" \
        && HOME="$PAYER_WALLET" LEE_WALLET_HOME_DIR="$PAYER_WALLET" LEE_WALLET_PASSWORD="" \
           LEZ_RLN_PAYER="$payer" LEZ_RLN_TREE_LABEL="$LEZ_RLN_TREE_LABEL" LEZ_RLN_GAS_LIMIT="$LEZ_RLN_GAS_LIMIT" \
           LEZ_RLN_ACTIVE_DURATION_SECS="${LEZ_RLN_ACTIVE_DURATION_SECS:-3600}" \
           LEZ_RLN_GRACE_PERIOD_DURATION_SECS="${LEZ_RLN_GRACE_PERIOD_DURATION_SECS:-600}" \
           "$run_setup" 2>&1) || { printf '%s\n' "$out" > "$E2E_STATE/run_setup.log"; die "run_setup failed: see $E2E_STATE/run_setup.log"; }
    # The whole output (it dumps every transaction, megabytes) goes to a file; the summary here.
    printf '%s\n' "$out" > "$E2E_STATE/run_setup.log"
    printf '%s\n' "$out" | grep -E '^(Setup Step|  [A-Z][A-Za-z ]*:|Payer public key|Registry owner|Tree id|Registration program|Config account):?' \
        | grep -v -E 'tx hash' >&2 || true
    field() { printf '%s\n' "$out" | sed -n "s/^$1: *//p" | tail -n 1; }
    program=$(field 'Registration program'); tree=$(field 'Tree id')
    owner=$(field 'Registry owner'); config_pda=$(field 'Config account')
    [ -n "$program" ] && [ -n "$tree" ] && [ -n "$config_pda" ] \
        || die "run_setup did not print the program, tree id and config lines"
    config_hex=$(base58_to_hex "$config_pda")
    state_set registration_program_hex "$program"
    state_set registration_program "$(hex_to_base58 "$program")"
    state_set tree_id "$tree"
    state_set registry_owner "$owner"
    state_set config_pda "$config_pda"
    state_set registry_id "logos:local:$config_hex"
    say "program: registration $(state_get registration_program), tree $tree"
    say "program: registry $(state_get registry_id) (config PDA $config_pda, owner $owner)"
}

# The second registry of the Zone, `mix`: the same owner under another label, on the program
# just deployed (LEZ_RLN_REGISTRATION_PROGRAM_ID names it, so run_setup deploys nothing), with
# its own rate-limit range. state.json keeps it under the `mix_` keys; local-mix.env reads them.
step_program_mix() {
    local payer run_setup out program tree config_pda
    if [ -n "$(state_get mix_registry_id)" ]; then
        say "program: second registry $(state_get mix_registry_id) (tree $(state_get mix_tree_id))"
        return 0
    fi
    payer=$(state_get payer); program=$(state_get registration_program_hex)
    [ -n "$payer" ] && [ -n "$program" ] || die "no program on record: run the program step first"
    run_setup=$(lez_rln_bin run_setup)
    write_wallet_config
    say "program: initializing the second registry '$LEZ_RLN_MIX_LABEL' on the same program"
    out=$(cd "$LEZ_RLN_CHECKOUT/lez-rln" \
        && HOME="$PAYER_WALLET" LEE_WALLET_HOME_DIR="$PAYER_WALLET" LEE_WALLET_PASSWORD="" \
           LEZ_RLN_PAYER="$payer" LEZ_RLN_TREE_LABEL="$LEZ_RLN_MIX_LABEL" LEZ_RLN_GAS_LIMIT="$LEZ_RLN_GAS_LIMIT" \
           LEZ_RLN_REGISTRATION_PROGRAM_ID="$program" \
           LEZ_RLN_MIN_RATE_LIMIT=20 LEZ_RLN_MAX_RATE_LIMIT=100 \
           LEZ_RLN_ACTIVE_DURATION_SECS="${LEZ_RLN_ACTIVE_DURATION_SECS:-3600}" \
           LEZ_RLN_GRACE_PERIOD_DURATION_SECS="${LEZ_RLN_GRACE_PERIOD_DURATION_SECS:-600}" \
           "$run_setup" 2>&1) || { printf '%s\n' "$out" > "$E2E_STATE/run_setup_mix.log"; die "run_setup failed: see $E2E_STATE/run_setup_mix.log"; }
    printf '%s\n' "$out" > "$E2E_STATE/run_setup_mix.log"
    field() { printf '%s\n' "$out" | sed -n "s/^$1: *//p" | tail -n 1; }
    tree=$(field 'Tree id'); config_pda=$(field 'Config account')
    [ -n "$tree" ] && [ -n "$config_pda" ] || die "run_setup did not print the tree id and config lines"
    [ "$(field 'Registration program')" = "$program" ] \
        || die "run_setup worked on program $(field 'Registration program'), not on $program"
    [ "$tree" != "$(state_get tree_id)" ] || die "the second registry has the first one's tree id"
    state_set mix_tree_id "$tree"
    state_set mix_config_pda "$config_pda"
    state_set mix_registry_id "logos:local:$(base58_to_hex "$config_pda")"
    say "program: second registry $(state_get mix_registry_id) (config PDA $config_pda, tree $tree)"
}

step_zone_env() {
    local program registry first
    program=$(state_get registration_program); registry=$(state_get registry_id); first=$(state_get lez_first_slot)
    [ -n "$program" ] && [ -n "$registry" ] && [ -n "$first" ] || die "no registry on record: run the program step"
    # One Zone channel for every registry of the stack.
    [ -z "$(state_get mix_registry_id)" ] || registry="$registry,$(state_get mix_registry_id)"
    cat > "$ZONE_ENV" <<EOF
# The zone node on the local stack, written by e2e/local/stack.sh zone-env (the keys of
# .env.example). STALE_REFUND_SLOTS is short here: the dev node's epoch rotates often enough that
# a batch pending across one is re-funded within minutes, not the testnet's 300 slots.
MODE=sequencer
BEDROCK_URL=http://$BEDROCK_HTTP
FUNDING_PK=$ZONE_FUNDING_PK
MAX_TX_FEE=1000000
PRIORITY_FEE_PERCENT=12
STALE_REFUND_SLOTS=30
ZONE_CHANNEL_NAME=rln-membership-zone:local
LEZ_CHANNEL_ID=$LEZ_CHANNEL_ID
LEZ_FIRST_SLOT=$first
REGISTRATION_PROGRAM=$program
REGISTRY_ID=$registry
POLL_SEC=5
HEARTBEAT_SEC=300
DATA_DIR=$E2E_STATE/zone-sequencer
HTTP_ADDR=127.0.0.1:3000
EOF
    say "zone-env: $ZONE_ENV"
    say "run the Zone sequencer:  set -a; . $ZONE_ENV; set +a; cargo run"
    say "and an indexer beside it: MODE=indexer DATA_DIR=$E2E_STATE/zone-indexer HTTP_ADDR=127.0.0.1:3001 cargo run"
    say "then the scenarios:       bash e2e/scenarios/register.sh e2e/local/local.env (or bash e2e/local/run.sh scenarios)"
}

step_status() {
    say "bedrock $BEDROCK_HTTP: $(bedrock_info 2>/dev/null | jq -c '{slot, height, lib_slot, state}' || echo down)"
    say "LEZ channel tip slot: $(lez_channel_tip || true)"
    say "LEZ sequencer $LEZ_SEQUENCER_URL: block $(lez_last_block || echo down) (pids $(lez_seq_pids | tr '\n' ' '))"
    say "payer: $(state_get payer) balance $(lez_balance "$(state_get payer)" 2>/dev/null || echo ?)"
    say "program: $(state_get registration_program) registry $(state_get registry_id) tree $(state_get tree_id) first slot $(state_get lez_first_slot)"
    say "zone $ZONE_HTTP: $(zone / 2>/dev/null | jq -c '{mode, batch_count, in_flight, stall, head: .head.lez_block_id, lez_final: .lez.finalized_block_id}' || echo down)"
}

step_down() {
    local pids
    pids="$(lez_seq_pids) $(lsof -ti tcp:"${LEZ_RPC##*:}" -sTCP:LISTEN 2>/dev/null || true)"
    pids="${pids## }"; pids="${pids%% }"
    if [ -n "${pids// /}" ]; then
        say "down: stopping the LEZ sequencer (pids $pids)"
        # shellcheck disable=SC2086
        kill $pids 2>/dev/null || true
    fi
    [ -d "$LEZ_CHECKOUT/bedrock" ] || { say "down: no LEZ checkout at $LEZ_CHECKOUT, no dev node to stop"; return 0; }
    if [ "${1:-}" = "-v" ]; then
        (cd "$LEZ_CHECKOUT/bedrock" && docker compose down -v) || say "down: docker compose down -v failed (docker down?); the chain volume may remain"
        rm -rf "$LEZ_HOME" "$LEZ_CONFIG" "$PAYER_WALLET" "$STATE_JSON" "$ZONE_ENV"
        say "down: the chain, the sequencer home, the payer wallet and state.json are gone"
    else
        (cd "$LEZ_CHECKOUT/bedrock" && docker compose down) || say "down: docker compose down failed (docker down?)"
        say "down: stopped; the chain and the state stay (down -v wipes them)"
    fi
}

case "$STEP" in
    check) step_check ;;
    bedrock) step_bedrock ;;
    payer) step_payer ;;
    lez) step_lez ;;
    program) step_program ;;
    zone-env) step_zone_env ;;
    program-mix) step_program_mix ;;
    all) step_check; step_bedrock; step_payer; step_lez; step_program; step_program_mix; step_zone_env ;;
    status) step_status ;;
    down) step_down "$@" ;;
    *) die "unknown step $STEP (check|bedrock|payer|lez|program|zone-env|all|status|down [-v])" ;;
esac
