<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# The local target: the whole stack on one machine

`run.sh` builds and runs everything the zone needs, under this folder, and drives every
scenario against it: a Bedrock dev node in docker, a LEZ v0.4.1 sequencer built from source and
inscribing into that node (bedrock mode, no proving), the lez-rln registration program deployed
with two registries (`relay`, `mix`), a Zone sequencer and a Zone indexer reading the LEZ channel
and carrying both registries on one Zone channel. Nothing costs LGO,
Bedrock finalizes in seconds, a LEZ block closes every 2 s. One command, a coffee, and a folder
of logs: the way to check a change before it meets the testnet.

```text
e2e/local/
  run.sh            one command for all of it; each step on its own too
  stack.sh          the stack: check, bedrock, payer, lez, program, program-mix, zone-env, status, down [-v]
  ctl.sh            start, stop and watch the processes from a scenario (zone roles, LEZ sequencer, Bedrock)
  local.env         the target: ports, payer limits, the program and the first registry as deployed (from state/state.json)
  local-mix.env     the same target, the scripts working on the second registry (`mix`)
  scenarios/        the failure cases, each on its own
  lez/ lez-rln/     the clones run.sh builds from        (gitignored)
  state/            payer wallet, state.json, the LEZ sequencer home, zone.env, the zone data per role (gitignored)
  logs/             every component's log, every scenario's log (gitignored)
```

## Prerequisites

- git, docker (running), a Rust toolchain with cargo, `cargo risczero` 3.x (RISC Zero's cargo
  plugin, for the program's guest: `rzup install cargo-risczero`,
  <https://dev.risczero.com/api/zkvm/install>; the strip step needs the risc0 rust toolchain
  `rzup` installs beside it), `jq`, `python3`, `curl`, `lsof`.
- Access to the two source repositories: `logos-blockchain/logos-execution-zone` (tag `v0.4.1`,
  the one the zone pins) and `logos-co/logos-lez-rln` (the commit the zone pins for the program's
  layouts). `LEZ_SRC` and `LEZ_RLN_SRC` point elsewhere, a URL or a local checkout; `LEZ_REF`
  and `LEZ_RLN_REV` pick another revision.
- Both repositories pin `rustc 1.98.1`; rustup downloads it on the first build unless
  `RUSTUP_TOOLCHAIN` names an installed toolchain to use instead.
- Disk: about 2 GB each for the LEZ and the lez-rln clones with their builds, 3 GB of docker
  images, up to 4 GB for the LEZ sequencer home after a long run, plus the zone's own `target/`
  (10 GB).
- macOS or Linux; `bash` 3.2 is enough.

## Run

```bash
bash e2e/local/run.sh all              # everything below in order, the stack stays up
bash e2e/local/run.sh status           # where everything stands
bash e2e/local/run.sh down             # stop, wipe the chain and the state; logs stay
bash e2e/local/run.sh purge            # down, then remove the clones and their builds too
```

`all` is `clean-logs` (empties `logs/`; the zone logs append across runs otherwise), `prepare`
(tools, clones), `build` (the guest in docker and its strip, the lez-rln bins,
`sequencer_service`, the zone bins), `bedrock` (the dev node), `up` (payer, LEZ sequencer,
program and registry, `zone.env`), `zone` (the sequencer on `:3000`, the indexer on `:3001`),
`scenarios`, `logs`; its own output goes to `logs/run-all.log` too. Each step resumes on its own:
a clone, a built binary, a running node or a deployed registry is kept; a clone at another
revision than the one wanted is replaced. The first run builds for a long time (the guest in
docker, the LEZ sequencer: half an hour or more on a laptop); the second starts in a minute.
`bedrock` after a `down` builds the node's docker image again (`down` wipes it with the chain).

`scenarios` runs, in order and each to its own log, the flow (`register`, `proof` from
`e2e/scenarios/`, `parity` from `e2e/testnet/`), then `two-registries` and the failure cases
(`scenarios/` here),
continues past a failure and exits nonzero if one failed; `bash e2e/local/run.sh scenarios
register sequencer-kill` runs the ones named. The failure cases each register once more (the
payer holds its genesis balance, so registrations are free of worry) and end with the indexer
agreeing with the sequencer.

By hand, without `run.sh`: `bash e2e/local/stack.sh all` brings the stack up from the two
checkouts (`LEZ_CHECKOUT`, `LEZ_RLN_CHECKOUT`, default `lez/` and `lez-rln/` here; lez-rln's
`run_setup` built and the guest `rln_registration.bin` staged under
`lez-rln/methods/guest/target/riscv32im-risc0-zkvm-elf/docker/`, see `build_guest` in
`run.sh`), `set -a; . e2e/local/state/zone.env; set +a; cargo run` starts the Zone sequencer,
`MODE=indexer DATA_DIR=... HTTP_ADDR=127.0.0.1:3001` an indexer, then `bash
e2e/scenarios/register.sh e2e/local/local.env` and the others. `stack.sh down -v` wipes the
chain, the sequencer home, the payer and `state.json`. Every step resumes.

## What the stack is

| Piece | How | Where it shows |
| --- | --- | --- |
| Bedrock dev node | the LEZ checkout's `bedrock/docker-compose.yml`: one validator, 4 s slots, `security_param` 3, the node binary resolved by `bedrock/tools/resolve_bedrock_node_in_docker.sh`; the epoch lengthened by `run.sh prepare` (below) | `http://127.0.0.1:18080/cryptarchia/info`, `logs/bedrock-node.log` |
| LEZ sequencer | `sequencer_service` built from the checkout (`cargo build --release -p sequencer_service`, the default `rpc` feature only), `setup` once from the local network config patched by `stack.sh lez` (the payer's INITIAL KEY funded at genesis with 1e13, `block_create_timeout` 2 s, `stale_refund_slots` 50, the dev node as `node_url`, channel `0101..01`, `--create-channel`), then `start` with `RISC0_DEV_MODE=1`; the home under `state/lez-home` | RPC `http://127.0.0.1:3040`, `logs/lez-sequencer.log` |
| Program and registry | lez-rln `run_setup` from the payer: registration program deployed, one registry (`LEZ_RLN_TREE_LABEL`, default `relay`; active 3600 s, grace 600 s; rate limits 100 to 600) initialized, then a second one on the same program (`stack.sh program-mix`: `LEZ_RLN_MIX_LABEL`, default `mix`, rate limits 20 to 100; its ids under the `mix_` keys of `state.json`, read by `local-mix.env`); `zone.env` names both in `REGISTRY_ID`; the ids go to `state/state.json` (`registration_program`, `registry_id` = `logos:local:<config PDA hex>`, `config_pda`, `tree_id`), which `local.env` reads back | `state/state.json`, `logs/stack.log` |
| Zone | `state/zone.env` with the 0.4 keys: `BEDROCK_URL`, `FUNDING_PK` (the dev node's wallet key `2e03..`, the one the LEZ sequencer spends too; the node's other funded key `ed26..` holds the validator's leader stake and must never be spent, see Troubleshooting), `ZONE_CHANNEL_NAME` `rln-membership-zone:local`, `LEZ_CHANNEL_ID`, `LEZ_FIRST_SLOT` (the node's LIB slot before the LEZ channel was created), `REGISTRATION_PROGRAM`, `REGISTRY_ID`, `POLL_SEC` 5, `HEARTBEAT_SEC` 300, `STALE_REFUND_SLOTS` 30 | `:3000` sequencer, `:3001` indexer, `:3002` rogue; `logs/zone-<role>.log` |

## The failure cases (`scenarios/`)

Each takes `e2e/local/local.env` and drives the processes itself through `ctl.sh`: the Zone
sequencer, the indexer and, for one scenario, a `rogue` second sequencer (`ZONE_BIN`, default
the release build; data under `state/zone-<role>`, logs appended to `logs/zone-<role>.log`
across restarts, a `==== start` line per start), the LEZ sequencer (`stack.sh lez` resumes it)
and the Bedrock dev node (`docker compose pause`). Each ends with the indexer agreeing with the
sequencer: same batch count, newest root and roots, no stall (a stall on its way out, a wrong
batch whose correction lands a tick later, is waited for and said). Run them after
`register.sh`, one at a time; each registers once more.

| Script | Case | Checks |
| --- | --- | --- |
| `two-registries.sh` | two registries of one program on one Zone channel | `/` lists both and an endpoint about one registry refuses a request that names none (400); a registration in the second registry takes its own leaf index, is batched and proved against its own root, at parity with its on-chain config, while the first registry's tree and root do not move; a registration in the first then leaves the second's root where it was; the indexer agrees on both |
| `indexer-agrees.sh` | the optimistic flow, decided | a second reader applied every batch: same count, roots, membership view (`in_tree`, `status`) and path for the newest membership |
| `sequencer-restart.sh` | the sequencer is down while LEZ and Bedrock move | the indexer sees the registration `in_tree` and `active` with no batch; on restart the sequencer reconciles (`chain: channel tip .. is our newest batch`) and the catch-up batch starts right after the old tip |
| `sequencer-kill.sh` | SIGKILL right after a registration | the restart recovers, drops a publish that never chained if any, inserts the leaf in exactly one applied batch, never hits `would not apply` |
| `indexer-rebuild.sh` | `REBUILD_TREE=true` on the indexer | `the mirrored registry is dropped` in the log; the registry derived again from the LEZ channel brings the indexer back to what the sequencer says now, every root it had still listed; no stall at the end (a parked batch no correction answered yet is decided again; one a correction answered stays parked) |
| `indexer-fresh.sh` | an indexer on an empty data dir joins the channel, which has messages | started with `ZONE_FIRST_SLOT` at the node's LIB (past the channel's first message) it reads the channel from there and stops at the first finalized entry, which `rests on` a message it `never read` (the log names `ZONE_FIRST_SLOT`); started with another `ZONE_SEQUENCER_KEY` than the sequencer's it is refused at once; started without either, it reads the channel from `LEZ_FIRST_SLOT`, decides every batch again and agrees with the sequencer, every root it had still listed |
| `api-bounds.sh` | the HTTP answers, read-only, on both roles | `/` serves the channel key (the indexer's is the sequencer's) and no skipped LEZ block; `/roots` serves 100 roots at most, each with 10 batches at most and its `batch_count`; `/memberships` serves one page per kind with the lists' sizes, a limit above the bound being the bound; each fact is stated once (`tree_id` and `next_index` in the config, the adopted LEZ block in `head`, a batch without its run's root) |
| `publish-retry.sh` | the sequencer cannot pay (`FUNDING_PK` unfunded) | the membership is `in_tree` and `active`, no batch, `in_flight` null, the log says once why; funded again, the batch goes out |
| `lez-stop.sh` | the LEZ sequencer stops | the zone answers, its adopted LEZ block and head stand still, no ERROR line; LEZ back: the adopted block moves again, a registration goes through |
| `bedrock-pause.sh` | the Bedrock node paused `BEDROCK_PAUSE_SEC` (default 90) | both readers answer meanwhile, the LIB slot moves again, a registration goes through; above 780 s the silence warning and its recovery line too |
| `wrong-batch-correction.sh` | a wrong batch under the sequencer's key: a `rogue` sequencer on a copy of its data dir, rebuilt with a `REGISTRY_ID` nothing on LEZ addresses, publishes a batch with no entry from the first batch's block: every tree back to empty | the sequencer takes the entry into its view and publishes a correction from the wrong batch's `from` (`correction batch [`), the roots it re-covers superseded; the indexer parks the wrong batch when Bedrock finalizes it (`parked_count` moves; at once, or at a later tick when LEZ finality trails Bedrock's), then applies the correction, `stall` null; a registration after it is batched on both. A sequencer that stops on a stale SDK tip instead is restarted once; the output says `restarts=` |

After a correction the two readers count differently and agree anyway: the wrong batch stays
parked on the indexer that decided it (its error, the evidence; `parked_count`) and is superseded
on the sequencer that applied it undecided (`superseded_count`); neither lists its root, and
`superseded_count + parked_count` is the same on both, which `ctl.sh` checks.

Not here: slashing (lez-rln `main` ships no `slash_member`), extend and erase (no scenario yet),
a Bedrock reorg (not reproducible with one validator: Rebuild, the covered-reorg Correction, a
batch orphaned and republished stay unit-tested).

## The dev node's epoch

As shipped the dev node rotates its epoch every 60 slots (four minutes). Bedrock re-prices storage
gas at every rotation and a transaction must pay the price of the epoch that mines it, so every
inscription pending across a rotation is dropped and re-funded only after the stale refund wait (the
LEZ sequencer's is 300 slots as shipped, twenty minutes with 4 s slots; `stack.sh lez` sets it to
50). `run.sh prepare` sets `epoch_config` in `lez/bedrock/deployment-settings.yaml` to `108 / 108 /
144`, one epoch every 2160 slots (2.4 hours), finality unchanged. The zone's own
`STALE_REFUND_SLOTS` is 30 here (`zone.env`), so a batch caught by a rotation lands within two
minutes.

## Troubleshooting

- `run.sh build` fails in the guest step: the docker daemon must run; the image is
  `r0.1.88.0` (`LEZ_RLN_RISC0_IMAGE`), the one lez-rln pins (a newer rustc cannot compile its
  Poseidon crate). The strip step (`methods/build.rs`) needs `llvm-strip` from the risc0 rust
  toolchain under `~/.risc0/toolchains/`.
- `stack.sh lez` dies with `is already set up`: the home exists from a previous chain; `down -v`
  wipes it with the chain.
- The LEZ sequencer's `prove` feature needs Metal and Xcode on macOS; the stack runs it with
  `RISC0_DEV_MODE=1` and the default `rpc` feature only.
- A scenario `FAIL` names its log; the zone logs in `logs/zone-<role>.log` carry the
  timestamps to line up with it. `run.sh status` says what is up.
- Port in use (`3000`, `3001`, `3002`, `3040`, `9040`, `18080`): a previous stack is still up,
  `down` it.
- `docker compose pause` left the node paused (a killed `bedrock-pause` run):
  `(cd e2e/local/lez/bedrock && docker compose unpause)`.
- `register.sh` says `LEZ last inscribed N Bedrock slots ago` with N growing for minutes while
  the LEZ sequencer log shows `Channel update adopted=none` and later `Pending tx .. expired
  unmined` and `Head rewound`: LEZ's inscriptions are stuck behind a transaction that spent the
  same note (the zone and LEZ pay from the same node wallet key; seen once when two batches went
  out within a second). LEZ recovers by itself after its stale wait, which `stack.sh lez` sets to
  the shortest the LEZ config allows (`stale_refund_slots` in the patched config).
- The node stops producing blocks for good (`cryptarchia/info` height stands, its log repeats
  `epoch transition .. new_total_stake=1`): the validator's leader stake is gone. It is the
  untouched 1e12 genesis note of the key `ed26..` in the node wallet; a stack that spends from
  that key (a zone with `FUNDING_PK=ed26..`) kills the chain at the next epoch rotation. Only a
  fresh chain (`run.sh down`, then `all`) recovers.
