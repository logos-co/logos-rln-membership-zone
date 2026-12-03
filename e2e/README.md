<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# End-to-end checks

Scripts that check the Zone against a running chain: on the Logos testnet 0.4, a funded LEZ
payer and the parity check of the zone's registry against the program's on-chain tree. Bash +
curl + jq + python3, one env file per target.

```text
e2e/
  lib.sh                 shared: state.json, the LEZ payer (mint, initial key, 0.4 deposit metadata), the lez-rln bins, the Zone API
  testnet/               the Logos testnet 0.4: testnet.env, provision.sh (payer, funding), parity.sh (zone vs on-chain tree), README.md
  scenarios/             the flow scenarios register.sh, proof.sh, slash.sh: v0.3, NOT PORTED to 0.4 (below)
  local/                 the whole stack on one machine: v0.3, NOT PORTED to 0.4 (its README says what is missing)
```

| Target | Bedrock | LEZ | Program | Zone | Use |
| --- | --- | --- | --- | --- | --- |
| `testnet/` | the node 0.4.0 on the box (synced, `Online`) | LEZ v0.4.1, read from its Bedrock channel; `https://testnet.lez.logos.co` for the scripts only | deployed (lez-rln `ef874a4`) | the sequencer on the box, an indexer beside it | the 0.4 verification: replay from the LEZ channel genesis, then `parity.sh`; a funded payer for registrations by hand |
| `local/` | a dev node in docker | LEZ v0.3.2 built from source | deployed by `stack.sh` | own, fresh, plus an indexer | v0.3 only, not ported |

Everything that holds funds or state lives under `E2E_STATE` (default `e2e/<target>/state`,
gitignored): the testnet payer wallet holds real funds, back it up.

## The testnet target (`testnet/`)

`testnet.env` names the deployment (the LEZ channel `0404...04` and its first slot, the
registration program, the relay registry with its config PDA, tree id, merkle program and tree
main account); `provision.sh` gives it a funded LEZ payer (a Bedrock deposit whose metadata
names the payer's initial key, the LEZ 0.4 form); `parity.sh` compares the zone with the chain.
See `testnet/README.md`.

## Parity (`testnet/parity.sh`)

The zone's tree is the program's tree with the expired leaves removed, so the check is leaf by
leaf, not by root: (i) every non-empty leaf of the on-chain tree main account equals the zone's
leaf at that index among `live` plus `expired` memberships and the zone holds no other leaf,
(ii) the on-chain `next_index` is the zone's `tree.next_index`, (iii) the on-chain `ConfigState`
counters are the zone's `config`. It prints a PASS/FAIL table and exits nonzero on a FAIL.

## The flow scenarios (`scenarios/`): v0.3, not ported

`register.sh`, `proof.sh` and `slash.sh` drove a registration, a proof against `/roots` and a
slash through the lez-rln bins of the v0.3 program. They are kept as they were and do not run
against 0.4 as they stand: they assert the 0.3 HTTP keys (`active`, `removed`, `bedrock_status`,
a 20-element path; 0.4 serves `in_tree`, `status`, `ended`, `channel_status`, 9 elements), and
the lez-rln bins at the deployed revision `ef874a4` print `CONFIG_ACCOUNT`, `LEAF_INDEX` and
`IDENTITY_SECRET_HASH` (no `ID_COMMITMENT`) and ship no `slash_member`. `lib.sh` already speaks
the 0.4 keys (`membership_wait_batched`, `membership_status`, `root_wait_published`) and the 0.4
lez-rln env (`lez_rln_env`: tree id hex, program ids in 64 hex), so porting the three scripts is
a matter of their own asserts once lez-rln has the bins for it. The Zone bins `generate_proof`
and `verify_proof` (`cargo build --release --bins`) are current: they read the 0.4 answers of
`/merkle_proof` and `/roots` and lift the depth-9 proof to the circuit's depth.
