<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# The testnet target

The zone against the Logos testnet 0.4. Real LGO, Bedrock finality in hours. `testnet.env`
names the deployment and works on its `relay` registry, `testnet-mix.env` on the `mix` registry
of the same deployment; `run.sh` runs the whole flow with a PASS/FAIL table; `provision.sh`
gives the target a funded LEZ payer; `parity.sh` checks the zone's registry against the program's on-chain
`ConfigState`; the scenarios in `../scenarios/` register and prove. State lives under
`e2e/testnet/state/` (gitignored): the payer wallet holds real funds and `state.json` the
identity secrets of the registered memberships, back both up.

## The deployment and its registries

One program (lez-rln `testnet-v04-2`, deployed 2026-12-10), two registries, both carried by ONE
zone node on ONE Zone channel (`rln-membership-zone:testnet:v0.4-3`; the node's `REGISTRY_ID`
names both). Every script takes the env file of the registry it works on and names that
registry on every request to the zone (`?registry=<REGISTRY_ID>`, `lib.sh`); the zone, the
payer and `state.json` are shared, the memberships on record are kept per registry
(`registries.<TREE_ID>.memberships.<leaf>`).

| Registry | Env file | `TREE_ID` |
| --- | --- | --- |
| `relay` (rate limit 100 to 600) | `testnet.env` (the default) | `b5ae3c94...11c1fe2b` |
| `mix` (rate limit 20 to 100) | `testnet-mix.env` | `caaa455b...843cea8c` |

`ZONE_HTTP` in the environment wins over the files, for a zone on another port:
`ZONE_HTTP=127.0.0.1:3010 bash e2e/testnet/run.sh parity e2e/testnet/testnet-mix.env`.

Both registries hold one membership each (leaf 0, registered 2026-12-10, when each registry
still had a Zone channel of its own: `v0.4-2` and `mix:v0.4-2`, abandoned since).

A `state.json` written before the memberships were kept per registry has them at the top-level
`memberships`, which names no registry; the scripts leave them there and do not read them. One
record is moved by hand, from the file that holds it to the registry it belongs to (`TREE_ID`
of the env file):

```bash
S=e2e/testnet/state/state.json; T=<TREE_ID>; L=<leaf index>
jq --arg t "$T" --arg l "$L" '.registries[$t].memberships[$l] = .memberships[$l]' "$S" > "$S.new" && mv "$S.new" "$S"
```

## Prepare the box

1. The zone running on the box (the repository README, "Run it" and "As a service"): the
   sequencer, or an indexer for `parity.sh` alone. Its configuration names the same program as
   the env file and carries the env file's registry among its own; the scripts read its API
   (`ZONE_HTTP`).
   Build its bins beside it:

   ```bash
   cd ~/logos-rln-membership-zone && cargo build --release --bins   # zone, generate_proof, verify_proof
   ```

2. The Bedrock node 0.4.0 on the box, synced and `Online` (`BEDROCK_HTTP`): its wallet pays the
   deposit that funds the payer. `curl`, `jq`, `python3`; `yq` for `provision.sh` (it reads the
   node keystore).
3. A `logos-lez-rln` checkout at the commit the zone pins for the program's layouts (the
   `rln-layouts` line of `Cargo.toml`) with the host bins built. A checkout built at another
   revision is cleaned once:

   ```bash
   cd ~/logos-lez-rln && git fetch && git checkout 195def0
   git log -1 --format=%h          # 195def0, the commit Cargo.toml pins for rln-layouts
   cargo clean
   cd lez-rln && cargo build --release --bin mint_payer --bin register_member --bin account_balance
   ```

   The host crate does not depend on the RISC0 guest, so this needs no docker. `LEZ_RLN_CHECKOUT`
   in `testnet.env` points to the checkout, default `~/logos-lez-rln`; a release build is found
   first, a debug one second.

4. The env: `testnet.env` names the deployment (a new deployment replaces `REGISTRATION_PROGRAM`,
   `REGISTRY_ID`, `CONFIG_PDA` and `TREE_ID` with the values of its lez-rln
   `deployment.json`). `LEZ_RLN_GAS_LIMIT` is 2,000,000
   (a Register runs about 48K gas); `DEPOSIT_AMOUNT` 50e6 covers the price 1e6 plus the fee
   reserve the lez-rln client declares at that limit (about 38e6 at the floor base fee, refunded
   down to the ~329K really paid), `PAYER_MIN` 50e6 is what `register.sh` wants the payer to
   hold. `lib.sh` `lez_rln_env` exports what the lez-rln tools read (`LEE_WALLET_HOME_DIR`,
   `LEE_WALLET_PASSWORD`, `LEZ_RLN_PAYER`, `LEZ_RLN_TREE_ID_HEX`,
   `LEZ_RLN_REGISTRATION_PROGRAM_ID`, `LEZ_RLN_GAS_LIMIT`) and writes the payer's
   `wallet_config.json` for the LEZ v0.4.1 wallet crate, pointing at `LEZ_SEQUENCER_URL`.

## Run the flow

```bash
bash e2e/testnet/run.sh all          # payer, fund, register, proof, parity; stops at the first failure
bash e2e/testnet/run.sh fund         # one step; every step resumes where it left off
bash e2e/testnet/run.sh all e2e/testnet/testnet-mix.env    # the same flow on the mix registry
```

`run.sh` builds nothing: it checks that the lez-rln bins (`mint_payer`, `register_member`,
`account_balance`) and the zone bins (`generate_proof`, `verify_proof`) exist, runs the steps in
order and prints one PASS/FAIL row per step with the time it took and the scenario's result
line. The steps:

| Step | Script | What it does and waits for |
| --- | --- | --- |
| `payer` | `provision.sh payer` | mints the LEZ payer into `state/payer-wallet` (lez-rln `mint_payer`), records its id and initial key; no chain |
| `fund` | `provision.sh fund` | deposits the fewest largest node-wallet notes worth at least `DEPOSIT_AMOUNT` into the LEZ channel for the payer's key, then waits for the credit: a deposit is credited on LEZ once its L1 block is final, hours on the testnet (`DEPOSIT_WAIT_S`, default 12 h; Ctrl-C and re-run to keep waiting) |
| `register` | `scenarios/register.sh` | one `register_member`; waits for the zone to serve the leaf (its LEZ block adopted on Bedrock, minutes), `in_tree` and `active` with the payer as its `holder`, a proof path (a batch carries it), and the inserting batch on `/roots`; prints `LEAF_INDEX ID_COMMITMENT ROOT BATCH` |
| `proof` | `scenarios/proof.sh` | `generate_proof` over the zone's path with the recorded secret, `verify_proof` against `/roots/5`, the same proof over another signal refused |
| `parity` | `parity.sh` | the zone's tree depth and capacity, `next_index`, config counters and immutable config fields against the on-chain `ConfigState` |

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

## Parity with on-chain `ConfigState`

```bash
bash e2e/testnet/parity.sh                              # e2e/testnet/testnet.env, the relay registry
bash e2e/testnet/parity.sh e2e/testnet/testnet-mix.env  # the mix registry, on the same zone
bash e2e/testnet/parity.sh path/to/other.env            # another registry or zone node (CONFIG_PDA, ZONE_HTTP)
```

It reads the config PDA (`CONFIG_PDA`, under `REGISTRATION_PROGRAM`) with `getAccountView` on the
public LEZ sequencer JSON-RPC (`LEZ_SEQUENCER_URL`; the zone itself never calls it), decodes the
136-byte borsh `ConfigState` (with `next_index`; a state of another size is a program of other
layouts and stops the script), then reads the zone's `/` and `/memberships` and prints one line
per check:

```text
PASS (i)   tree.depth                        expected 20, zone 20
PASS       tree.capacity                     expected 1048576, zone 1048576
PASS (ii)  tree.next_index                   on chain 18, zone 18
PASS (iii) config.total_registrations        on chain 17, zone 17
PASS (iii) config.current_total_rate_limit   on chain 8300, zone 8300
PASS (iii) config.next_index                 on chain 18, zone 18
PASS       config (immutable fields)         all equal
INFO       memberships                       17 live, 0 expired, 1 ended; head root d79f0ebb..
INFO       head                              zone at LEZ block 2978, LEZ sequencer at block 2978; ...
```

Exit 0 when every row is `PASS`, 1 on a `FAIL`, 2 when a side could not be read. A transient
mismatch while the zone's head trails the LEZ tip (the `head` row) clears within minutes; a
lasting one is an inconsistency (the zone's ERROR log names the block and the transaction, `/`
counts it) or a derivation bug.

Run it after a fresh replay from `LEZ_FIRST_SLOT`, after a program or decoder change, and
whenever `inconsistencies` moves.

## Out of scope

Slashing (lez-rln `main` ships no `slash_member`) and extend and erase: see `../README.md`. The
failure cases (restarts, a wrong batch, LEZ or Bedrock down) run on the one-machine stack,
`e2e/local/`, not on the testnet.
