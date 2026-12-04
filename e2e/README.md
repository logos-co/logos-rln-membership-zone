<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# End-to-end checks

Scripts that check the zone against a running chain: on the Logos testnet 0.4, a funded LEZ
payer, one registration seen end to end, an RLN proof over the zone's answer, and the parity
check of the zone's registry against the program's on-chain tree. Bash + curl + jq + python3,
one env file per target.

```text
e2e/
  lib.sh                 shared: state.json, the LEZ payer (mint, initial key, 0.4 deposit metadata), the lez-rln env and bins, the zone API waits
  testnet/               the Logos testnet 0.4: testnet.env, run.sh (the whole flow), provision.sh (payer, funding), parity.sh (zone vs on-chain tree), README.md
  scenarios/             the flow scenarios register.sh and proof.sh, run by testnet/run.sh against testnet.env
  local/                 the whole stack on one machine: run.sh (clones, builds, runs, every scenario), stack.sh, ctl.sh, local.env, scenarios/ (the failure cases), README.md
```

| Target | Bedrock | LEZ | Program | Zone | Use |
| --- | --- | --- | --- | --- | --- |
| `testnet/` | the node 0.4.0 on the box (synced, `Online`) | LEZ v0.4.1, read from its Bedrock channel; `https://testnet.lez.logos.co` for the scripts and the lez-rln tools | deployed (lez-rln `main`, `ef874a4`) | the sequencer on the box, an indexer beside it | the 0.4 verification: `run.sh all` = payer, funding, one registration, one proof, parity |
| `local/` | a dev node in docker (the LEZ checkout's compose) | LEZ v0.4.1 built from source, bedrock mode, no proving | deployed by `stack.sh` (lez-rln `ef874a4` `run_setup`, one registry) | own, fresh, plus an indexer (and a rogue for one scenario) | the same flow plus parity and the failure cases (`local/scenarios/`), minutes, no LGO |

Everything that holds funds or state lives under `E2E_STATE` (default `e2e/<target>/state`,
gitignored): the testnet payer wallet holds real funds, and `state.json` holds the identity
secrets of the memberships the harness registered. Back both up.

## The testnet target (`testnet/`)

`testnet.env` names the deployment (the LEZ channel `0404...04` and its first slot, the
registration program, the relay registry with its config PDA, tree id, merkle program and tree
main account) and the funding numbers; `run.sh` runs the flow; `provision.sh` gives it a funded
LEZ payer (a Bedrock deposit whose metadata names the payer's initial key, the LEZ 0.4 form);
`parity.sh` compares the zone with the chain. See `testnet/README.md` for the box preparation
and the commands.

## What each scenario proves

- `scenarios/register.sh`: a registration made with the deployed program's own tool (lez-rln
  `register_member`, rate limit 100, paid by the payer) is read by the zone from the LEZ channel
  alone: `/merkle_proof/<leaf_index>` serves the leaf with its `id_commitment` and
  `rate_commitment`, `in_tree` and `status` `active`, then a proof path once a batch carries its
  root, and `/roots` lists a batch whose `changes` insert that leaf. The leaf index is the one
  the program gave, the path has 9 elements (the program's depth).
- `scenarios/proof.sh`: the zone's answer is enough to prove and to verify, as a Module would:
  `generate_proof` (the zone bin) takes the identity secret `register_member` printed and the
  zone's path and makes a zerokit proof whose root is the zone's root lifted to the circuit's
  depth; `verify_proof` accepts it against the roots of `/roots/5` (every root a batch carries)
  and refuses the same proof over another signal.
- `testnet/parity.sh`: the zone's leaf set, `next_index` and `ConfigState` counters equal the
  program's on-chain tree and config, read with `getAccountView` on the public LEZ RPC (the
  zone itself never calls it), and so do the roots while the zone holds no expired leaf. The
  local target runs it too, against its own LEZ sequencer.
- `local/scenarios/`: the failure cases (sequencer restart and kill, indexer rebuild, an
  unfunded publisher, LEZ stopped, Bedrock paused, a wrong batch corrected), each ending with
  the indexer agreeing with the sequencer; `local/README.md` has the table.

## Out of scope

- Slashing: lez-rln `main` at `ef874a4` ships no `slash_member`, so no scenario slashes; the
  zone's `ended` = `slash` path is covered by its unit tests only.
- Extend and erase: no scenario yet; the zone reads both from the channel like a register.
- A Bedrock reorg: not reproducible with the local stack's one validator; unit-tested only.
