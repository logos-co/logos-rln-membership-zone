<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# The testnet target

The zone against the Logos testnet 0.4. Real LGO, Bedrock finality in hours. `testnet.env`
names the deployment; `run.sh` runs the whole flow with a PASS/FAIL table; `provision.sh` gives
the target a funded LEZ payer; `parity.sh` checks the zone's registry against the program's
on-chain tree and config; the scenarios in `../scenarios/` register and prove. State lives
under `e2e/testnet/state/` (gitignored): the payer wallet holds real funds and `state.json` the
identity secrets of the registered memberships, back both up.

## Prepare the box

1. The zone running on the box (the repository README, "Run it"): the sequencer, or an indexer
   for `parity.sh` alone. Its `.env` names the same channel, program and registry as
   `testnet.env`; the scripts read its API (`ZONE_HTTP`). Build its bins beside it:

   ```bash
   cd ~/logos-rln-membership-zone && cargo build --release --bins   # zone, generate_proof, verify_proof
   ```

2. The Bedrock node 0.4.0 on the box, synced and `Online` (`BEDROCK_HTTP`): its wallet pays the
   deposit that funds the payer. `curl`, `jq`, `python3`; `yq` for `provision.sh` (it reads the
   node keystore).
3. A `logos-lez-rln` checkout at the deployed revision, `main` at `ef874a4`, with the host bins
   built. A checkout built at another revision is cleaned once:

   ```bash
   cd ~/logos-lez-rln && git fetch && git checkout main && git pull
   git log -1 --format=%h          # ef874a4
   cargo clean
   cd lez-rln && cargo build --release --bin mint_payer --bin register_member --bin account_balance
   ```

   The host crate does not depend on the RISC0 guest, so this needs no docker. `LEZ_RLN_CHECKOUT`
   in `testnet.env` points to the checkout, default `~/logos-lez-rln`; a release build is found
   first, a debug one second.

4. The env: `testnet.env` already holds the testnet 0.4 values. `LEZ_RLN_GAS_LIMIT` stays at the
   10,000,000 ceiling (a Register runs about 9.1M gas; less reverts with the fee charged);
   `DEPOSIT_AMOUNT` 190e6 funds one registration at the floor base fee (the price 1e6 plus the
   fee reserve of about 182e6, refunded down to the ~73e6 really paid), `PAYER_MIN` 183e6 is
   what `register.sh` wants the payer to hold. `lib.sh` `lez_rln_env` exports what the lez-rln
   tools read (`LEE_WALLET_HOME_DIR`, `LEE_WALLET_PASSWORD`, `LEZ_RLN_PAYER`,
   `LEZ_RLN_TREE_ID_HEX`, `LEZ_RLN_REGISTRATION_PROGRAM_ID`, `LEZ_RLN_MERKLE_PROGRAM_ID`,
   `LEZ_RLN_GAS_LIMIT`) and writes the payer's `wallet_config.json` for the LEZ v0.4.1 wallet
   crate, pointing at `LEZ_SEQUENCER_URL`.

## Run the flow

```bash
bash e2e/testnet/run.sh all          # payer, fund, register, proof, parity; stops at the first failure
bash e2e/testnet/run.sh fund         # one step; every step resumes where it left off
```

`run.sh` builds nothing: it checks that the lez-rln bins (`mint_payer`, `register_member`,
`account_balance`) and the zone bins (`generate_proof`, `verify_proof`) exist, runs the steps in
order and prints one PASS/FAIL row per step with the time it took and the scenario's result
line. The steps:

| Step | Script | What it does and waits for |
| --- | --- | --- |
| `payer` | `provision.sh payer` | mints the LEZ payer into `state/payer-wallet` (lez-rln `mint_payer`), records its id and initial key; no chain |
| `fund` | `provision.sh fund` | deposits the fewest largest node-wallet notes worth at least `DEPOSIT_AMOUNT` into the LEZ channel for the payer's key, then waits for the credit: a deposit is credited on LEZ once its L1 block is final, hours on the testnet (`DEPOSIT_WAIT_S`, default 12 h; Ctrl-C and re-run to keep waiting) |
| `register` | `scenarios/register.sh` | one `register_member`; waits for the zone to serve the leaf (its LEZ block adopted on Bedrock, minutes), `in_tree` and `active`, a proof path (a batch carries it), and the inserting batch on `/roots`; prints `LEAF_INDEX ID_COMMITMENT ROOT BATCH` |
| `proof` | `scenarios/proof.sh` | `generate_proof` over the zone's path with the recorded secret, `verify_proof` against `/roots/5`, the same proof over another signal refused |
| `parity` | `parity.sh` | the zone's leaves, `next_index` and config counters against the on-chain tree and `ConfigState` |

The funding wait is the long part: run `run.sh all` (or `fund`), leave it, come back once the
credit landed; `provision.sh status` shows both sides meanwhile.

## A funded payer, by hand

```bash
bash e2e/testnet/provision.sh payer     # mint the LEZ payer, no chain needed; prints its id and initial key
bash e2e/testnet/provision.sh fund      # deposit DEPOSIT_AMOUNT from the node wallet, wait for the credit
bash e2e/testnet/provision.sh status    # payer, key, L1 wallet, LEZ balance (RPC and account_balance), pending deposit, zone
```

`fund` needs the node `Online` and notes worth `DEPOSIT_AMOUNT` plus fee room in its wallet. A
deposit spends whole notes and at most 32 of them (its signature is one ZkSign key per input
note), so `fund` picks the fewest largest notes whose sum reaches `DEPOSIT_AMOUNT` and deposits
that sum; when the 32 largest do not reach it, it fails and says so (wait for more rewards or
lower `DEPOSIT_AMOUNT`). No note is made first: a self-transfer meets the same 32-input bound
and the wallet does not always spend the note it just made. The deposit's metadata is the LEZ
0.4 form, borsh `DepositMetadata { recipient: Identified(Key(<initial key>)) }`: hex `0100`
followed by the payer's 66-hex initial key (`mint_payer` prints it; recorded as
`payer_public_key`). A pending deposit the node no longer finds (its tx index answers 404 for a
mined tx too) is reported, not re-sent: `DEPOSIT_RESEND=1` deposits again, only when the wallet
still holds the notes it spent.

## Parity with the on-chain tree

```bash
bash e2e/testnet/parity.sh                      # e2e/testnet/testnet.env
bash e2e/testnet/parity.sh path/to/other.env    # another registry or zone node (CONFIG_PDA, TREE_MAIN, ZONE_HTTP)
```

It reads the tree main account (`TREE_MAIN`, under `MERKLE_PROGRAM`) and the config PDA
(`CONFIG_PDA`, under `REGISTRATION_PROGRAM`) with `getAccountView` on the public LEZ sequencer
JSON-RPC (`LEZ_SEQUENCER_URL`; the zone itself never calls it), decodes `TreeMainLayout` (depth,
`next_index`, root) and the sparse leaves after it, and the 160-byte borsh `ConfigState`; then
reads the zone's `/`, `/memberships` and `/roots` and prints one line per check:

```text
PASS (i)   leaves (index, value)                    17 on chain, 17 at the zone (17 live + 0 expired)
PASS (ii)  tree.next_index                          on chain 18, zone 18
PASS       tree.depth                               on chain 9, zone 9
PASS (iii) config.total_registrations               on chain 17, zone 17
PASS (iii) config.current_total_rate_limit          on chain 8300, zone 8300
PASS       config (immutable fields)                all equal
PASS       root (no expired leaf at the zone)       on chain d79f0ebb.., zone d79f0ebb..
INFO       head                                     zone at LEZ block 2978, LEZ sequencer at block 2978; ...
```

(i) compares the leaf set by index and by value (the membership's `rate_commitment` in
`/memberships`, the leaf itself; the insert change in `/roots` is the fallback for an answer
without it). The zone's `live` plus `expired` leaves are the on-chain set: the zone removes an
expired leaf at once, the program at the `Erase`, so with an expired leaf the roots differ by
design and the root row is `INFO`. Exit 0 when every row is `PASS`, 1 on a `FAIL`, 2 when a
side could not be read. A transient mismatch while the zone's head trails the LEZ tip (the
`head` row) clears within minutes; a lasting one is an inconsistency (the zone's ERROR log names
the block and the transaction, `/` counts it) or a derivation bug.

Run it after a fresh replay from `LEZ_FIRST_SLOT`, after a program or decoder change, and
whenever `inconsistencies` moves.

## Out of scope

Slashing (lez-rln `main` ships no `slash_member`) and extend and erase: see `../README.md`. The
failure cases (restarts, a wrong batch, LEZ or Bedrock down) run on the one-machine stack,
`e2e/local/`, not on the testnet.
