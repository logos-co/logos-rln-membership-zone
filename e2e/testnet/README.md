<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# The testnet target

The Zone against the Logos testnet 0.4, by hand. Real LGO, Bedrock finality in hours.
`testnet.env` names the deployment; `parity.sh` checks the zone's registry against the program's
on-chain tree and config; `provision.sh` gives the target a funded LEZ payer for registrations
by hand. State lives under `e2e/testnet/state/` (gitignored): the payer wallet holds real funds,
back it up.

## Prerequisites

- The zone running on the box (the repository README, "Run it"): the sequencer, or an indexer
  for `parity.sh`. Its `.env` names the same channel, program and registry as `testnet.env`;
  the scripts read its API (`ZONE_HTTP`).
- The Bedrock node 0.4.0 on the box, synced and `Online` (`BEDROCK_HTTP`): its wallet pays the
  deposit that funds the payer.
- `curl`, `jq`, `python3`; `yq` for `provision.sh` (it reads the node keystore).
- For `provision.sh`: a `logos-lez-rln` checkout at the deployed revision (`main`, `ef874a4`)
  with `mint_payer` built (`cargo build --release --bin mint_payer` in its `lez-rln/`; a release
  build is found first, a debug one second). `LEZ_RLN_CHECKOUT` points to it, default
  `~/logos-lez-rln`.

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

(i) compares the leaf set by index and, where a batch of the zone carried the leaf, by value
(the insert change's `rate_commitment`; a leaf no batch carries yet is compared by index only
and listed). The zone's `live` plus `expired` leaves are the on-chain set: the zone removes an
expired leaf at once, the program at the `Erase`, so with an expired leaf the roots differ by
design and the root row is `INFO`. Exit 0 when every row is `PASS`, 1 on a `FAIL`, 2 when a
side could not be read. A transient mismatch while the zone's head trails the LEZ tip (the
`head` row) clears within minutes; a lasting one is an inconsistency (the zone's ERROR log names
the block and the transaction, `/` counts it) or a derivation bug.

Run it after a fresh replay from `LEZ_FIRST_SLOT`, after a program or decoder change, and
whenever `inconsistencies` moves.

## A funded payer

```bash
bash e2e/testnet/provision.sh payer     # mint the LEZ payer, no chain needed; prints its id and initial key
bash e2e/testnet/provision.sh fund      # deposit DEPOSIT_AMOUNT from the node wallet, wait for the credit
bash e2e/testnet/provision.sh status    # node, L1 wallet, L2 payer, pending deposit, zone head and tree
```

`fund` needs the node `Online` and a note worth `DEPOSIT_AMOUNT` plus fee in its wallet; the
credit lands once the deposit is final on Bedrock, 8 to 10 hours on the testnet, so run it,
leave it, and re-run later (it resumes). The deposit's metadata is the LEZ 0.4 form, borsh
`DepositMetadata { recipient: Identified(Key(<initial key>)) }`: hex `0100` followed by the
payer's 66-hex initial key (`mint_payer` prints it; `provision.sh` records it as
`payer_public_key`). A pending deposit the node no longer finds (its tx index answers 404 for a
mined tx too) is reported, not re-sent: `DEPOSIT_RESEND=1` deposits again, only when the wallet
still holds the note.

The flow scenarios (`e2e/scenarios/`: register, proof, slash) are v0.3 and not ported; a
registration by hand goes through lez-rln's `register_member` with the env `lib.sh`
`lez_rln_env` exports, then `parity.sh` and the zone's `/merkle_proof/<leaf_index>` show it.
