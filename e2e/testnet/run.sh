#!/usr/bin/env bash
# e2e/testnet/run.sh: the whole testnet flow, in order, with a PASS/FAIL table.
#
#   bash e2e/testnet/run.sh [all|payer|fund|register|proof|parity]
#
# Steps (each is its own script; `all` runs them in this order and stops at the first failure):
#   payer     provision.sh payer     mint the LEZ payer (no chain)
#   fund      provision.sh fund      deposit DEPOSIT_AMOUNT from the node wallet, wait for the credit
#                                    (hours: the deposit must be final on Bedrock)
#   register  scenarios/register.sh  one registration, seen at the zone and in a batch on /roots
#   proof     scenarios/proof.sh     an RLN proof over the zone's path, verified against /roots,
#                                    and a tampered one refused
#   parity    parity.sh              the zone's registry against the program's on-chain tree
#
# Builds nothing: the lez-rln bins (LEZ_RLN_CHECKOUT, main at ef874a4: mint_payer,
# register_member, account_balance) and the zone bins (target/release: generate_proof,
# verify_proof) must exist; README.md says how. Reads testnet.env; state under e2e/testnet/state.

set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=/dev/null
. "$ROOT/testnet.env"
# shellcheck source=/dev/null
. "$ROOT/../lib.sh"

STEP="${1:-all}"
case "$STEP" in
    all) STEPS="payer fund register proof parity" ;;
    payer|fund|register|proof|parity) STEPS="$STEP" ;;
    *) die "unknown step $STEP (all|payer|fund|register|proof|parity)" ;;
esac

# The tools every step may need, found before anything runs.
for tool in curl jq python3; do
    command -v "$tool" >/dev/null || die "$tool is needed"
done
for name in mint_payer register_member account_balance; do
    lez_rln_bin "$name" >/dev/null
done
for name in generate_proof verify_proof; do
    zone_bin "$name" >/dev/null
done
say "lez-rln bins under $LEZ_RLN_CHECKOUT/lez-rln/target, zone bins under $REPO_DIR/target"

run_step() {
    case "$1" in
        payer) bash "$ROOT/provision.sh" payer ;;
        fund) bash "$ROOT/provision.sh" fund ;;
        register) bash "$ROOT/../scenarios/register.sh" "$ROOT/testnet.env" ;;
        proof) bash "$ROOT/../scenarios/proof.sh" "$ROOT/testnet.env" ;;
        parity) bash "$ROOT/parity.sh" "$ROOT/testnet.env" ;;
    esac
}

results=()
failed=0
for step in $STEPS; do
    say ""
    say "==== $step ($(date -u +%FT%TZ)) ===="
    started=$(date +%s)
    rc=0
    output=$(run_step "$step") || rc=$?
    spent=$(( $(date +%s) - started ))
    if [ "$rc" = 0 ]; then
        results+=("PASS  $step  ${spent}s  ${output//$'\n'/ | }")
    else
        results+=("FAIL  $step  ${spent}s  exit $rc")
        failed=1
        break
    fi
done

say ""
say "==== result ===="
for line in "${results[@]}"; do
    printf '%s\n' "$line"
done
if [ "$failed" = 1 ]; then
    say "stopped at the first failure; fix it and re-run that step (every step resumes)"
    exit 1
fi
say "all steps passed"
