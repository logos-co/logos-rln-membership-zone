#!/usr/bin/env bash
# e2e/testnet/provision.sh: give the testnet target a funded LEZ payer.
#
#   bash e2e/testnet/provision.sh [all|payer|fund|status] [network.env]
#
# The env file defaults to testnet.env; the payer is one for every registry of the deployment,
# so another env file (testnet-mix.env) only changes the zone `status` reads.
#
# The testnet has no LEZ faucet. Native balance reaches a LEZ account one way only: notes
# the Bedrock node's wallet holds (mined PoW rewards on the PoWClaim key) are deposited into
# the LEZ channel with the recipient as metadata, and LEZ credits the sum once the deposit is
# final on Bedrock (hours on the testnet). Every step checks before it acts, so a re-run
# resumes: the payer is minted once, a pending deposit is waited for, not repeated.
#
# Deposit metadata on LEZ 0.4 (v0.4.1): borsh of
#   DepositMetadata { recipient: DepositRecipient::Identified(PublicAccountEvidence::Key(key)) }
# where `key` is the payer's INITIAL KEY (33 bytes: the key type byte, then the 32-byte key
# commitment; `mint_payer` prints it as 66 hex on its second line, `--public-key` alone), so
# the bytes are hex `0100` followed by the 66 hex of the key (lib.sh `deposit_metadata_json`,
# sent as the JSON array of bytes the node's serde reads). A deposit names a key, not an
# account id, because it may credit an account that has never existed on LEZ. LEZ 0.3 took the
# raw 32-byte account id (`DepositMetadata { recipient_id }`); that form is not credited on 0.4.
#
# A deposit spends whole notes: `inputs` lists the note ids, their sum is the amount. The
# ledger type allows 255 inputs (`MAX_TRANSACTION_INPUTS`, core/src/mantle/ledger.rs) but the
# deposit's signature is a ZkSign over one key per input note, at most 32 keys
# (`MAX_ZK_SIGNING_KEYS`, kms/keys/src/keys/zk/public.rs), so a deposit spends at most 32
# notes. No note is made first: a self-transfer meets the same 32-input bound ("Item count 33
# exceeds maximum of 32") and the wallet does not always pick the note it just made.
#
# Steps:
#   payer   mint the LEZ payer (a wallet under E2E_STATE); needs no chain
#   fund    deposit the fewest largest notes worth >= DEPOSIT_AMOUNT, wait for the credit
#   status  the payer and its key, balances on both sides, the pending deposit, the zone

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENV_FILE="${2:-$ROOT/testnet.env}"
[ -f "$ENV_FILE" ] || { printf 'error: no env file %s\n' "$ENV_FILE" >&2; exit 1; }
# shellcheck source=/dev/null
. "$ENV_FILE"
# shellcheck source=/dev/null
. "$ROOT/../lib.sh"

STEP="${1:-all}"

# The most notes one deposit spends (one ZkSign key per note).
MAX_DEPOSIT_INPUTS=32
# What the node wallet must keep outside the deposit to fund the deposit transaction's fee.
FEE_ROOM=1000000

# The node wallet key that holds the mined rewards, from the node keystore.
funding_key() {
    local key
    key=$(state_get funding_key)
    [ -n "$key" ] && { echo "$key"; return 0; }
    command -v yq >/dev/null || die "yq is needed to read ~/keystore.yaml (or set funding_key in $STATE_JSON)"
    key=$(yq .public_keys.PoWClaim ~/keystore.yaml) || die "cannot read PoWClaim from ~/keystore.yaml"
    state_set funding_key "$key"
    echo "$key"
}

step_payer() {
    payer_mint
}

# Whether the node knows a transaction: mined (`/cryptarchia/transaction/:hash`) or waiting in
# its mempool.
deposit_known() {
    local hash="$1"
    bedrock "http://$BEDROCK_HTTP/cryptarchia/transaction/$hash" | jq -e '.code != 404' >/dev/null 2>&1 \
        && return 0
    bedrock "http://$BEDROCK_HTTP/mempool/view" | jq -e --arg h "$hash" 'index($h) != null' >/dev/null 2>&1
}

# select_notes <wallet balance JSON> <amount>: the fewest largest notes whose sum is at least
# the amount, at most MAX_DEPOSIT_INPUTS of them, leaving FEE_ROOM in the other notes for the
# transaction's fee. Prints {"inputs": [<note ids>], "amount": "<sum>"}; fails with what is
# missing when the wallet cannot meet it.
select_notes() {
    python3 -I - "$2" "$MAX_DEPOSIT_INPUTS" "$FEE_ROOM" "$1" <<'EOF'
import json, sys
amount, max_inputs, fee_room = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
wallet = json.loads(sys.argv[4])
notes = sorted(((int(v), k) for k, v in (wallet.get("notes") or {}).items()), reverse=True)
total = sum(v for v, _ in notes)
chosen, acc = [], 0
for value, note_id in notes:
    if acc >= amount or len(chosen) == max_inputs:
        break
    chosen.append(note_id)
    acc += value
if acc < amount:
    largest = sum(v for v, _ in notes[:max_inputs])
    sys.exit(f"the node wallet holds {total} in {len(notes)} notes; the {min(len(notes), max_inputs)} "
             f"largest sum to {largest}, below the {amount} to deposit (a deposit spends at most "
             f"{max_inputs} notes): wait for more rewards or lower DEPOSIT_AMOUNT")
if total - acc < fee_room:
    sys.exit(f"the deposit would spend {acc} of the wallet's {total}, leaving {total - acc} for its fee "
             f"(needs {fee_room}): wait for more rewards or lower DEPOSIT_AMOUNT")
print(json.dumps({"inputs": chosen, "amount": str(acc)}))
EOF
}

step_fund() {
    local payer key bal state
    payer=$(state_get payer)
    [ -n "$payer" ] || die "no payer yet: run the payer step"
    key=$(funding_key)

    state=$(bedrock_info | jq -r .state)
    [ "$state" = "Online" ] || die "the node is $state, not Online: wait for it to sync"

    bal=$(lez_balance "$payer")
    [ -n "$bal" ] || die "cannot read the payer's balance from $LEZ_SEQUENCER_URL"
    if ge "$bal" "$PAYER_MIN"; then
        say "payer holds $bal (>= $PAYER_MIN): funded"
        return 0
    fi

    # A pending deposit the node does not know: `/cryptarchia/transaction/:id` answers 404 for
    # a mined tx too once it left the node's index, so this alone does not mean dropped. The
    # notes it spent tell: gone from the wallet, it was mined (keep waiting); still there, the
    # node dropped the tx. Depositing again is the operator's call (DEPOSIT_RESEND=1).
    local pending
    pending=$(state_get pending_deposit)
    if [ -n "$pending" ] && ! deposit_known "$pending"; then
        if [ "${DEPOSIT_RESEND:-0}" = "1" ]; then
            say "deposit $pending forgotten on request (DEPOSIT_RESEND=1): depositing again"
            state_del pending_deposit
            state_del pending_from_balance
            state_del pending_amount
        else
            say "deposit $pending: not in the node's tx index nor in its mempool. If the wallet still" \
                "holds the notes it spent ($(state_get pending_inputs)) the node dropped it: re-run with" \
                "DEPOSIT_RESEND=1. If they are gone it was mined: keep waiting for the credit."
        fi
    fi

    if [ -z "$(state_get pending_deposit)" ]; then
        local wallet selection inputs amount body resp
        wallet=$(bedrock_wallet "$key") || die "cannot read the node wallet of $key"
        selection=$(select_notes "$wallet" "$DEPOSIT_AMOUNT") || die "cannot fund $DEPOSIT_AMOUNT"
        inputs=$(printf '%s' "$selection" | jq -c '.inputs')
        amount=$(printf '%s' "$selection" | jq -r '.amount')
        say "depositing $amount from $(printf '%s' "$inputs" | jq 'length') note(s) (asked $DEPOSIT_AMOUNT)"
        # The recipient is the payer's initial key, not its id (the header comment).
        body=$(jq -cn --arg ch "$LEZ_CHANNEL_ID" --argjson inputs "$inputs" --arg key "$key" \
            --argjson meta "$(deposit_metadata_json "$(payer_public_key)")" \
            '{tip:null, deposit:{channel_id:$ch, inputs:$inputs, metadata:$meta},
              change_public_key:$key, funding_public_keys:[$key], max_tx_fee:100000}')
        resp=$(bedrock -X POST -H 'content-type: application/json' "http://$BEDROCK_HTTP/channel/deposit" \
            -d "$body") || die "channel deposit failed"
        if ! printf '%s' "$resp" | jq -e 'type == "object" and has("hash")' >/dev/null 2>&1; then
            die "channel deposit refused: $(printf '%s' "$resp" | jq -r '.message // .' 2>/dev/null || printf '%s' "$resp")"
        fi
        state_set pending_deposit "$(printf '%s' "$resp" | jq -r '.hash')"
        state_set pending_from_balance "$bal"
        state_set pending_amount "$amount"
        state_set pending_inputs "$(printf '%s' "$inputs" | jq -r 'join(",")')"
        say "deposited $amount for $payer (bedrock tx $(state_get pending_deposit)); credited once final"
    else
        say "deposit $(state_get pending_deposit) of $(state_get pending_amount) already pending"
    fi

    local from amount budget
    from=$(state_get pending_from_balance)
    amount=$(state_get pending_amount)
    budget="${DEPOSIT_WAIT_S:-43200}"
    say "waiting up to ${budget}s for the credit (Ctrl-C and re-run to keep waiting)"
    for _ in $(seq 1 $((budget / 60))); do
        bal=$(lez_balance "$payer")
        if [ -n "$bal" ] && ge "$bal" "$(python3 -c "print(${from:-0} + ${amount:-$DEPOSIT_AMOUNT} // 2)")"; then
            state_del pending_deposit
            state_del pending_from_balance
            state_del pending_amount
            state_del pending_inputs
            say "credited: payer holds $bal"
            return 0
        fi
        sleep 60
    done
    die "deposit not credited after ${budget}s (payer holds ${bal:-?}); re-run to keep waiting"
}

step_status() {
    local payer key tool_balance
    payer=$(state_get payer)
    key=$(funding_key)
    say "node:     $(bedrock_info | jq -c '{slot, height, lib_slot, state}')"
    say "L1 $key: $(bedrock_wallet "$key" | jq -c '{balance, notes: (.notes | length)}')"
    if [ -n "$payer" ]; then
        say "payer:    $payer"
        say "key:      $(payer_public_key)"
        say "LEZ:      $(lez_balance "$payer") atomic ($LEZ_SEQUENCER_URL getAccountBalance)"
        if [ -x "$LEZ_RLN_CHECKOUT/lez-rln/target/release/account_balance" ] \
            || [ -x "$LEZ_RLN_CHECKOUT/lez-rln/target/debug/account_balance" ]; then
            lez_rln_env
            tool_balance=$(lez_balance_tool "$payer" 2>/dev/null) || tool_balance="unreadable"
            say "LEZ:      $tool_balance atomic (account_balance --of, the wallet's view)"
        fi
    else
        say "payer:    none yet (run the payer step)"
    fi
    [ -n "$(state_get pending_deposit)" ] \
        && say "pending:  deposit $(state_get pending_deposit) of $(state_get pending_amount)"
    say "zone:     $(zone / | jq -c '{head, inconsistency_count, stall} + (.registries[0] | {tree, newest_published, newest_finalized})' 2>/dev/null || echo 'not running')"
}

case "$STEP" in
    all) step_payer; step_fund; step_status ;;
    payer) step_payer ;;
    fund) step_fund ;;
    status) step_status ;;
    *) die "unknown step $STEP (all|payer|fund|status)" ;;
esac
