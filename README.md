<!-- markdownlint-configure-file {
  "MD013": { "line_length": 100, "tables": false, "code_blocks": false }
} -->
# RLN Membership Zone

A Logos Zone for RLN (Rate-Limiting Nullifiers) memberships, paid for in an LEZ registration
program.

A registry's membership set, the Merkle tree of rate commitments, is derived from that registry
of the registration program on the Logos Execution Zone (LEZ) by fixed rules over the program's
messages: anyone who reads the LEZ blocks computes the same tree. This zone computes it, for
every registry its channel carries, and publishes the roots as batches on Bedrock; Zone
indexers compute it too, check every batch, and serve the registries to the RLN Modules
([RLN-API](https://lip.logos.co/anoncomms/raw/rln-api.html)).
Payments, the holder of each membership and slashing stay in the registration program, which
keeps no tree; the Module holds none either. The zone derives the depth-20 membership tree
(`MEMBERSHIP_TREE_DEPTH = 20`, 2^20 = 1,048,576 leaves) from the registration program's LEZ
transactions, with each leaf at the `next_index` the program assigned; on top of it the zone
removes a leaf when its membership expires, so no valid root ever holds an expired member.

## Status

The specification is the RLN Membership Zone RFC, under review as
[logos-lips PR 548](https://github.com/logos-co/logos-lips/pull/548): the file
`docs/anoncomms/raw/rln-membership-zone.md` on the branch `docs/rln-membership-zone`, served at
<https://lip.logos.co/anoncomms/raw/rln-membership-zone.html> once merged.

This code implements the zone node in both roles, sequencer and indexer, for one or more
registries of the lez-rln registration program on LEZ v0.4.1: the registries mirrored from the
LEZ channel on Bedrock alone, the derivation rules below (the holder of a membership among
them), one depth-20 tree per registry, the batches published and checked on the one Zone channel
with their corrections (the RFC's format, one entry per tree a batch changes), the HTTP registry
API and the two proof tools.

It does not implement yet:

- the link from a registry to its Zone channel: the registry does not name its Zone channel, so
  the node's configuration alone says which registries a channel carries (`REGISTRY_ID`, the
  same list on every node of the channel; another list is another channel);
- a second tree of a registry: the program gives a registry 2^20 leaf indices, so every entry
  is of tree number 0 and a batch that names another is refused;
- the valid-root window counted in batches: `/roots/{window_size}` counts roots, and the window
  size is the reader's;
- the Module side: no RLN Module reads this node yet, `generate_proof` and `verify_proof` stand
  in for one;
- the program's escrow: the registration program moves the price of a membership to the
  registry's treasury and holds no deposit to give back.

It trusts the LEZ channel. A LEZ node executes every block of the LEZ channel and skips the ones
that fail; this node executes nothing and asks no LEZ node, so it applies any LEZ block that
decodes, hashes to its header and chains on the block before, and skips the ones that do not
chain. The keys of the LEZ committee are the trusted source of what LEZ holds: a block one of
them inscribes that LEZ itself skips for its content would be mirrored as if LEZ had applied it,
and the mirror would stand there while LEZ moves on (`lez.skipped_since_final_count` at `/`
grows, an `ERROR` says so).

## How it works

```text
Module --Register / Extend / Slash / Erase--> LEZ registration program  (payment, config, membership PDAs)
                                                   |
                                                   v  LEZ blocks, from the LEZ channel on Bedrock (adopted / finalized)
                          Zone sequencer --batch--> Bedrock             (per tree changed: changes + root_after, on the zone channel)
                                |                  |
                                |                  v  batches: applied or parked (hours later, at the finalized LEZ blocks)
                                |                Zone indexer           (the watchdog; registry access for a node that trusts nobody)
                                v
   Module (no tree) <--roots, proof, membership-- (registry access: the sequencer's API as a rule, or Bedrock, or an own indexer)
```

1. The Module sends `Register` to the registration program on LEZ; the program takes the price
   from the payer, writes the membership PDA with the payer as its holder and gives it the
   registry's `next_index` as its leaf index.
2. Every node (the sequencer, every indexer) reads the same LEZ blocks from the LEZ channel and
   applies the same derivation rules to each registry's messages: `Insert` for a `Register`,
   `Remove` for a `Slash` or an `Erase`, and the expiry step by the LEZ clock.
3. The sequencer publishes `Batch{from_lez_block_id, to_lez_block_id, entries}` as one
   inscription: one `TreeEntry{tree_id, tree_number, changes, root_after}` per tree the span
   changes, in increasing `tree_id`; a registry nothing happened to has no entry, a heartbeat
   has none. Every indexer recomputes each batch from LEZ and parks any that omits, invents or
   misorders a change in any tree; a parked batch stalls every registry of the channel until a
   correction, and none of its roots is a valid root.
4. The Module reads its registry access (a node's API, the zone channel through its own node,
   or its own indexer): the valid roots, its Merkle proof at the newest one, its membership and
   the LEZ clock. It proves against the newest valid root and accepts proofs against any root in
   the window, as RLN-API specifies. The tree is at the depth of the Zerokit circuit (20): the
   zone's path and root are the proof's.

The zone holds no funds. A sequencer can omit a change, which is provable censorship, but that
only pauses the registry at the indexers until a correct batch arrives.

### What is read from a LEZ block

A LEZ 0.4 block carries its transactions and their receipts, all under the header hash the zone
checks. A transaction reaches the registration program through its root call (the public call
of a public transaction, the `public_root` of a privacy-preserving one) and through every
private-to-public boundary delivery of a privacy-preserving one; every such call addressed to the
program is borsh-decoded as the program's own `Message`. A message belongs to a mirrored
registry when the config PDA of its `tree_id` is one of the configured ones, and it must be sent
to the account the program expects for it (the registry owner's for `Initialize`, the config PDA for
`Register`, the membership PDA for `Slash`, `Extend` and `Erase`). A transaction the program
reverted (receipt `success == false`) changed nothing and is skipped. The zone does not use LEZ
program events, nor the LEZ sequencer's JSON-RPC: the channel is the only source. That is
enough because the program accepts `Register`, `Extend`, `Slash` and `Erase` as the root call
of a transaction only: a message another program sends while a transaction executes is in no
block, and the program refuses it, so no registry changes outside what the blocks carry. The
program as it stands refuses a boundary delivery of one of the four too, so a delivery of one
cannot succeed today; the zone still reads the deliveries.

### Derivation rules

The registry's parameters come from the channel too: the registry's `Initialize` (sent to the
owner, whose tree id is the owner's under the label) sets the mirrored `ConfigState` with its
counters at zero. Then, per LEZ block, in transaction order over the messages of its successful
transactions:

- `Register`: the leaf `poseidon(id_commitment, rate_limit)` is inserted at `next_index`, which
  counts the successful registrations so far (never reused); the membership is the program's
  `MembershipState` (the grace period starts `active_duration` after the submitter's `now_ms`,
  the `payer` is the `holder`); `total_registrations` and `current_total_rate_limit` move as in
  the program.
- `Extend`: the grace period start moves by `grace + active`; the tree does not change, unless
  the zone had already removed the leaf at expiry (the program accepts a `now_ms` a little behind
  the block's clock), in which case the leaf goes back where it was. The program accepts it
  from the membership's holder alone (the `payer` of the `Extend` must be the holder, and sign).
- `Slash` (its `identity_secret` must hash to the `id_commitment`) and `Erase` end the
  membership for good, uncount it, and remove its leaf if it is still in the tree. Anyone who
  knows the secret may `Slash`; the program accepts an `Erase` signed by the holder alone, which
  the message does not show, so the zone has nothing to check there.
- The expiry step: after the block's messages, every leaf whose grace period ended at the
  block's timestamp is removed, in leaf order; the membership stays `expired` until an `Erase`
  ends it.

An **inconsistency** is a successful message the rules cannot apply, because the program could
not have accepted it as it reads: a second `Initialize`, a `Register` of a commitment whose
membership is not over, a `Register` with the tree full, an `Extend`, `Slash` or `Erase`
without a live membership, an `Extend` whose `payer` is not the membership's holder, a `Slash`
whose secret does not match, an internal message (`InitMembership`, `Release`, `ChargeRenewal`)
submitted by a transaction, a message for the registry sent to the wrong account, an
undecodable message to the program, or a successful transaction naming an actor of the program
without a message to it. It is never fatal: logged at ERROR with the LEZ block and the
transaction hash, counted (`inconsistency_count` in `/`), and skipped.

## Repository layout

```text
src/                              the node: sequencer and indexer (MODE), HTTP registry API; src/bin/ the proof tools
  src/lib.rs                      the library (`zone`): the modules below, for a host that embeds the node
  src/main.rs                     the `zone` binary: the logger, the command line, Ctrl-C
  src/node.rs                     a node: its configuration (`Config`), the two Zone SDK readers (LEZ channel, zone channel), the loop (`run`)
  src/lez.rs                      the LEZ channel adapter: LEZ's borsh Block hash-checked, the registry's messages of its successful transactions (root call, deliveries, receipts)
  src/registry.rs                 the registry as the zone mirrors it: ConfigState, memberships, the depth-20 tree, the derivation rules; the LEZ chain as two tiers (final + head)
  src/batch.rs                    batch wire format (protobuf)
  src/channel.rs                  the zone channel as a consumer keeps it: final tier, view, replay, corrections, supersession
  src/tree.rs                     the tree the channel replays batches on: copies share their nodes, a changed leaf costs its path
  src/publish.rs                  the zone channel through the Zone SDK: start-up checks, extension, conflict, finality, the finality scan, the sequencer's tick, publish, the L1 watchdog
  src/state.rs                    one node's state: LEZ chain, zone channel, pending changes, own publishes, both Zone SDK checkpoints, the state files and their write order
  src/http.rs                     HTTP API: summary, roots, membership with its Merkle proof, memberships
  src/bin/generate_proof.rs       an RLN proof over the zone's /merkle_proof answer (the Module's prover side)
  src/bin/verify_proof.rs         the proof against the zone's /roots window (the validator side)
e2e/                              end to end: lib.sh, the flow scenarios register.sh and proof.sh, the testnet target (run.sh)
  e2e/testnet/                    the Logos testnet: testnet.env (relay), testnet-mix.env (mix), provision.sh (a funded LEZ payer), parity.sh (the zone against the on-chain ConfigState)
  e2e/local/                      the whole stack on one machine: run.sh, stack.sh, ctl.sh, local.env, the fault scenarios
systemd/                          user units to run the sequencer and an indexer as services; zone@.service for several nodes on one machine
.env.example                      the node's configuration, every env var with the testnet values
```

Pins, all in `Cargo.toml`: the `logos-blockchain` crates at the node tag `0.4.0`; the Zone SDK
(`logos-blockchain-zone-sdk`, its own repository) at `v0.2.1`, the pair LEZ v0.4.1 uses; LEZ's
`common`, `lee` and `lee_core` at the LEZ tag `v0.4.1`; the program's layouts (`rln-layouts`) at
a `logos-lez-rln` commit (one program that keeps no tree, depth 20, a holder per membership);
Zerokit (`rln`, `zerokit_utils`) `3.1.0` from crates.io.

## Run it

Written for one Linux box (WSL2 works) that runs a synced Logos Blockchain testnet node 0.4.0.

| Process | Port | Role |
| --- | --- | --- |
| Logos Blockchain node (Bedrock) | 8080 | HTTP API: wallet, mempool, blocks. The Zone SDK reads both channels through it, publishes batches through it and pays fees from its wallet. Never expose it: no auth, reaches the wallet. |
| Zone sequencer, `zone` | 3000 | Reads the LEZ blocks from the LEZ channel on Bedrock, mirrors the registry, publishes one batch per change or heartbeat, serves the API. |
| Zone indexer, `zone` with `MODE=indexer` | 3001 | Optional, beside the sequencer: mirrors the same registry, decides every batch of the channel against it, serves the same API, a parked batch as `stall`. |

### Prerequisites

```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libssl-dev clang cmake protobuf-compiler unzip git curl jq python3
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source ~/.cargo/env
```

`rust-toolchain.toml` installs the toolchain on the first `cargo` run. `unzip` is needed by
`rust-rapidsnark`, a build dependency of the node crates; `jq` and `python3` by the e2e scripts.

The node must be synced: `curl -s localhost:8080/cryptarchia/info | jq` with `state` `Online`
and `phase` `Following` (the zone waits for `Following` before it starts). `slot` minus
`lib_slot` is the finality gap, 8 to 10 hours on the testnet (a block every ~30 s,
`security_param` 1000).

The node wallet key that pays the batches: mined PoW rewards land on the `PoWClaim` key of the
node keystore, `yq .public_keys.PoWClaim ~/keystore.yaml`; the balance is at
`curl -s localhost:8080/wallet/<pk>/balance`. A batch costs one `CHANNEL_INSCRIBE` plus the fee
transfer and the bytes, capped by `MAX_TX_FEE` (0.001 LGO by default, the real fee is far lower).

The Zone SDK must match the node release: a newer node answers the backfill with blocks the
older SDK cannot parse (`Failed to fetch immutable blocks ... Failed to parse response`,
repeating); bump the `logos-blockchain` tag, the Zone SDK tag and `rust-toolchain.toml` then.

### Configure

```bash
git clone https://github.com/logos-co/logos-rln-membership-zone && cd logos-rln-membership-zone
cp .env.example .env
sed -i "s/^FUNDING_PK=.*/FUNDING_PK=$(yq .public_keys.PoWClaim ~/keystore.yaml)/" .env
```

Every key is also a flag (`cargo run -- --help`). The defaults are the binary's; `.env.example`
sets the testnet 0.4 values where they differ.

| Key | Default | Meaning |
| --- | --- | --- |
| `MODE` | `sequencer` | `sequencer` publishes the batches, `indexer` reads and decides them |
| `BEDROCK_URL` | `http://127.0.0.1:8080` | Logos Blockchain node HTTP API |
| `FUNDING_PK` | | Node wallet key paying the batches (`PoWClaim`); the sequencer needs it, an indexer ignores it |
| `MAX_TX_FEE` | 1000000 | Fee cap per publish, atomic units |
| `PRIORITY_FEE_PERCENT` | 12 | Reserve over the mandatory fee, the excess is a tip; block builders take the mempool FIFO, so it buys nothing on the testnet |
| `ZONE_CHANNEL_NAME` | `rln-membership-zone:testnet:v0.4-3` | Zone channel id = `sha256(ZONE_CHANNEL_NAME)`; the default is the testnet 0.4 channel. The last number is the channel's generation: a new batch format or another list of registries is a new channel |
| `ZONE_CHANNEL_ID` | | Zone channel id (64 hex), overriding the name |
| `LEZ_CHANNEL_ID` | `0404...04` | The LEZ channel on Bedrock: the LEZ blocks come from its inscriptions, through the Zone SDK; the default is the channel LEZ v0.4.1 inscribes on the testnet. The node must have it on chain or the zone refuses to start |
| `LEZ_FIRST_SLOT` | required | The Bedrock slot a fresh store reads the LEZ channel from: the first finalized Bedrock block at or after it. It must be at or below the node's LIB and before the registry's `Initialize`. The LEZ channel's genesis always is (`4500000`; LEZ block 2 is at about slot 4,518,100, 2026-11-30 21:31 UTC); a later slot reads less: `5280000` for the testnet registries below |
| `ZONE_FIRST_SLOT` | `LEZ_FIRST_SLOT` | The Bedrock slot an indexer on an empty `DATA_DIR` reads the Zone channel from when the channel is already on chain: before the channel's first message (a channel's first batch comes after the LEZ blocks it is about, hence the default). `0` reads it from the chain's first block: every slot since, 100 a page. A node with a stored checkpoint, and the sequencer, ignore it |
| `ZONE_SEQUENCER_KEY` | | The sequencer's channel key (64 hex), for an indexer: it refuses a channel another key holds. A channel id is the hash of a public name and the first inscription on an unused id owns it, so a reader that knows the name alone follows whoever inscribed first. The sequencer logs its key at start (`channel key: ...`) and serves it as `sequencer_key` at `/`. Not set, an indexer warns and reads the channel whoever holds it |
| `REGISTRATION_PROGRAM` | `8Yfj5KAZDD9N8Q1rd4wguencJfuKbtNNBWndvJSLFgCc` | The registration program's account id (base58, as LEZ prints it), the testnet deployment `testnet-v04-2` |
| `REGISTRY_ID` | the testnet `relay` and `mix` registries | The registries the Zone channel carries, each `logos:<reference>:<64 hex of its config PDA>` (CAIP-10 shape), separated by commas; no registry twice, the order changes nothing. Every node of the channel is given the same list: a node with another list derives other batches and parks, or is parked. The default is `logos:testnet:b6dce6eab0e4ead8...e662660a,logos:testnet:c8a324073119e850...e43f27b8` |
| `REBUILD_TREE` | false | Drop the mirrored registries (`registry.json`, `lez.json`) and read it again from the LEZ channel, keeping the zone channel state and its checkpoint (after a decoder change); one start |
| `POLL_SEC` | 10 | Seconds between publish checks (the sequencer) or decisions (the indexer) |
| `HEARTBEAT_SEC` | 3600 | Publish an empty batch over the LEZ blocks adopted since after this long without one |
| `STALE_REFUND_SLOTS` | 300 | LIB slots an unmined batch waits before the Zone SDK re-funds it under a new transaction (same message id): Bedrock re-prices storage gas at every epoch rotation and drops the transactions that paid the old price, so a batch pending across a rotation lands only re-funded; 0 disables |
| `DATA_DIR` | `data` | `key.hex` (the channel key, the sequencer only) and the four state files. Gitignored: copy `key.hex` outside the checkout after the first start |
| `HTTP_ADDR` | `127.0.0.1:3000` | HTTP API bind address |
| `RUST_LOG` | `warn,zone=info,logos_blockchain=error` | The `tracing` filter; `logos_blockchain=info` shows the Zone SDK at work |

The testnet deployment, for reference (lez-rln `testnet-v04-2`, 2026-12-10, one program and two
registries; `Initialize` in LEZ block 11801 for `relay`, 11809 for `mix`):

| Registry | `REGISTRY_ID` | Config PDA | `tree_id` | Rate limit |
| --- | --- | --- | --- | --- |
| `relay` | `logos:testnet:b6dce6eab0e4ead882f588a25770c29f4c8d1887568efc80f5b1fc76e662660a` | `DJpZwGqe4bWNbqQzAvt8LnEK9PMqVJxqfn4WcjnF81TF` | `b5ae3c947bd0a2bba9bb36e63911f529903a1f39f1460231a477ba2811c1fe2b` | 100 to 600 |
| `mix` | `logos:testnet:c8a324073119e850d05f91d6fe1b611b03c60e302e504a641ed5d28ee43f27b8` | `EWCpgMroDgMG9o4fqT4aCnMTyB6Cuit4eQ89XsWt6Mrw` | `caaa455b55ba98ae329300e3cc4624d857da3b6d6cbb8a94ec6076f5843cea8c` | 20 to 100 |

Both: price 10,000 atomic per unit of rate limit, active 2,592,000 s (30 days), grace 604,800 s
(7 days). `/` serves the whole mirrored `config` of each. The binary's defaults and
`.env.example` name both, on the one Zone channel `rln-membership-zone:testnet:v0.4-3`;
`e2e/testnet/testnet.env` works on the `relay` registry, `e2e/testnet/testnet-mix.env` on `mix`.
The earlier testnet deployment (program `C9RfpF5iMKB9i3CuLTJiw4SxQjZgnUZjLo4wx2nbKjMD`) has
other layouts and is not read by this code.

### Run

```bash
set -a; . ./.env; set +a      # clap reads process env vars, not the .env file
cargo run                      # or cargo build --release --bins && target/release/zone
```

The log goes to stdout through `tracing`. What happens:

1. The node's `phase` is checked; the zone waits until it is `Following`.
2. `REGISTRATION_PROGRAM` and `REGISTRY_ID` are parsed; the state under `DATA_DIR` is opened
   (a store of another list of registries is refused). First start writes the accredited key to
   `data/key.hex`. Keep it: only this key can write the channel. There is no create step, the
   first inscription to an unused id creates the channel with this key as its only accredited
   key.
3. The sequencer checks `GET /channel/:id` on the node: the channel on chain must be the one in
   the data dir (same key, a tip it knows); batches of ours after the tip on chain, orphaned by
   a reorg while the node was down, are published again; the Zone SDK checkpoint takes the
   channel's tip from the chain. A channel with no message on chain yet starts at the node's
   LIB.
4. Two Zone SDK readers follow Bedrock from the node. One follows the LEZ channel: from the
   LIB of the checkpoint saved in `lez.json` (its tip is kept at the root id, so the SDK
   reports the whole non-finalized lineage again on its first live block and the zone skips
   the blocks its restored view holds), or, on a fresh store, from the first finalized Bedrock
   block at or after `LEZ_FIRST_SLOT` (the SDK backfills the channel from there, every LEZ
   block in order: the registry's `Initialize` first, then every message since). Per Bedrock
   block, the finalized LEZ blocks move into the final tier (`registry.json`) first, then the
   LEZ blocks adopted on Bedrock are replayed over it into the head (the first live block after
   the backfill carries both); an adopted block that skips blocks is deferred and applied once
   the head reaches it. The other follows the zone channel: from the LIB when it has no message
   on chain yet (seconds), from `ZONE_FIRST_SLOT` when an indexer on an empty `DATA_DIR` joins
   a channel that has messages (`LEZ_FIRST_SLOT` when it is not set), from the checkpoint in
   `zone.json` after that. Then `ready` and `LEZ channel ready`; the tick starts when both are.
5. Every `POLL_SEC` the sequencer publishes when due (changes from adopted LEZ blocks not yet
   covered, `HEARTBEAT_SEC` passed, or nothing published yet), at most one batch in flight, each
   batch checked against its own head first so nothing it would park reaches Bedrock, and cut to
   the node's inscription bound for the current era (`max_inscription_size`, read per batch). A
   reorg that orphans a batch has it published again; LEZ contradicting a batch already on
   Bedrock gets a correction batch (from the first wrong batch's block, the changes since the
   tree before it) that every node applies and that supersedes every root it re-covers. A
   finality scan every 5 minutes applies what the stream may have missed; an L1 watchdog says
   once when no Bedrock block has come for 10 minutes and whether the node stands still or the
   streams are dead.

Ctrl-C stops it; the next start continues from the state. Messages that happened while the
sequencer was down are picked up by the next batch, which spans the whole gap.

### Data files

| File | Content | Lose it and |
| --- | --- | --- |
| `data/key.hex` | the accredited key (sequencer only) | the channel is lost: start a new channel (below) |
| `data/registry.json` | every mirrored registry at the finalized LEZ blocks, in one file so they are never at different blocks: per registry its config, memberships, leaves, the root after every block that changed its tree and its counters; the last block applied | rebuilt from the LEZ channel on a fresh start (`REBUILD_TREE=true` drops it on purpose) |
| `data/zone.json`, `data/final.jsonl` | the zone channel: view, finality-scan cursor, in-flight publishes, pending changes, batches to publish again, the Zone SDK checkpoint on the zone channel; one line per finalized entry | the start-up check refuses to run; restore the files or start a new channel (below) |
| `data/lez.json` | the Zone SDK checkpoint on the LEZ channel (its LIB and finalized config only: the tip at the root id, nothing pending) and the adopted LEZ blocks over the final tier | dropped with `registry.json` by `REBUILD_TREE`; alone, the SDK reads the LEZ channel again from `LEZ_FIRST_SLOT` |

Every file is small (bytes per membership, per batch, per adopted block; a file past 1 MB is
warned about) and written only when it changed, through a temporary file renamed over it. The
order is one a crash between two writes cannot break: `final.jsonl` first (appended; what the
Zone SDK never reports again), then `zone.json`, then `registry.json`, then `lez.json` (a LEZ
checkpoint behind the registry makes the SDK report blocks the final tier already holds, which
it ignores; `zone.json` keeps the pending changes of a finalized block the registry has not
saved yet). A torn last line of `final.jsonl` is dropped and the file written whole at the next
save.

Never delete the state on a channel that has batches: the Zone SDK learns a channel's tip from
finalized history only (hours behind), so without the checkpoint it chains the next batch on a
stale parent, which the chain refuses silently. The start-up check catches a data dir that does
not continue the channel on chain; the fix is to restore it or to start a new channel.

### Start a new channel

A new channel is a new `ZONE_CHANNEL_NAME` and a data dir without the old state files:

```bash
sed -i 's/^ZONE_CHANNEL_NAME=.*/ZONE_CHANNEL_NAME=rln-membership-zone:testnet:v0.4-x/' .env
rm -f data/*.json data/*.jsonl    # key.hex stays; the old channel costs nothing abandoned
```

A new LEZ chain, a new deployment of the program (new program ids, new `REGISTRY_ID`) or another
list of registries on the same deployment (one added, one dropped) needs a new channel and a
fresh data dir: there is no state-file migration, and state files written for
other layouts of the program are not read.

### Indexer

The same binary in `MODE=indexer` trusts nobody about the batches: it follows both channels with
a throwaway key that is not accredited (it only reads, it never funds a transaction), mirrors
the registry exactly like the sequencer, and decides every batch against the tree of the LEZ
blocks **finalized** on Bedrock, which can never be rewritten under it. A batch must continue the
tip (`from_lez_block_id`), every entry's `changes` must replay on its tree to its `root_after`,
no tree may be left out or invented, and every tree's root must be
the indexer's own tree at `to_lez_block_id`. The outcome is `applied`; `parked` with the `error`
(`kind` `unexpected_block_id`, `hash_mismatch`, `deserialize`, `derivation_mismatch` or
`ahead_of_lez`), after which the tip is frozen and every later batch parks too, the first one
recorded as the `stall`, until a correction applies on the frozen tip; or a retryable failure
(`lez_not_read`: the finalized LEZ blocks have not reached the batch yet; every batch behind it
waits), decided again at every poll. A wait has an end: a batch final in a Bedrock block covers
LEZ blocks inscribed before it, so once the finalized LEZ channel is read 1,800 slots past that
block and still does not hold the batch's last LEZ block, the batch is `ahead_of_lez` and
parked (a batch ending at a block LEZ will not reach for years would otherwise keep every
later batch waiting, with no stall to show). No funds, no publishing.

```bash
set -a; . ./.env; set +a
MODE=indexer DATA_DIR=data-indexer HTTP_ADDR=127.0.0.1:3001 cargo run
```

`/roots` serves the batches that applied and no correction superseded, so an indexer's `/roots`
trails the sequencer's by LEZ finality; `/` serves `stall`. An indexer can run on and off: a
batch it could not decide yet is decided when LEZ finality reaches it; after `REBUILD_TREE=true`
it decides again what its old tree parked (a parked batch a later correction already answered
stays parked).

An indexer started on an empty `DATA_DIR` while the channel is already on chain reads the
channel from `ZONE_FIRST_SLOT` (`LEZ_FIRST_SLOT` when it is not set) and logs `chain: channel
on chain (tip ..), fresh data dir: read from Bedrock slot N on`; without it the Zone SDK would
walk the channel's finalized history from the chain's genesis, tens of minutes on the testnet
and more every day. The first finalized entry it reads must then be the channel's first: one
that rests on a message the indexer never read stops it (Troubleshooting).

### As a service

`systemd/` holds user units (`systemctl --user`, no root) for the sequencer and an indexer. They
run the release binary from `~/logos-rln-membership-zone`, read `.env` (the indexer then
`systemd/indexer.env`, which overrides `MODE`, `DATA_DIR` and `HTTP_ADDR`), log to the journal,
stop the node with SIGINT so it saves its state, and restart it 30 s after a failure.

```bash
cargo build --release --bins
mkdir -p ~/.config/systemd/user
cp systemd/zone-sequencer.service systemd/zone-indexer.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now zone-sequencer zone-indexer
loginctl enable-linger "$USER"        # once: keep them running after logout

systemctl --user status zone-sequencer zone-indexer
journalctl --user -u zone-sequencer -f            # live log; -u zone-indexer for the other
journalctl --user -u zone-sequencer --since -2h -o cat --no-pager
git pull && cargo build --release --bins && systemctl --user restart zone-sequencer zone-indexer
```

On WSL2, `systemctl --user` needs a user manager: `loginctl enable-linger $USER` once, and a
login session. In a shell that is not a login session (a plain `wsl` prompt, a `ssh` command),
`systemctl --user` answers `Failed to connect to bus` until
`export XDG_RUNTIME_DIR=/run/user/$(id -u)` is set in it.

A one-off start with another setting (`REBUILD_TREE=true target/release/zone` under
`set -a; . ./.env; set +a`) runs with the service stopped.

One node carries every registry of its channel, so the two units above are all a machine needs.
The template unit `systemd/zone@.service` is for several nodes on one machine (another channel,
a second indexer): `zone@<instance>` reads `~/zone-data/<instance>.conf`, a whole configuration
of its own (a copy of `.env.example`) whose `ZONE_CHANNEL_NAME`, `DATA_DIR` and `HTTP_ADDR`
differ from every other instance's, with `DATA_DIR` outside the checkout (it holds `key.hex`):

```bash
mkdir -p ~/zone-data && cp systemd/zone@.service ~/.config/systemd/user/
sed -e "s|^FUNDING_PK=.*|FUNDING_PK=$(yq .public_keys.PoWClaim ~/keystore.yaml)|" \
    -e "s|^DATA_DIR=.*|DATA_DIR=$HOME/zone-data/testnet|" .env.example > ~/zone-data/testnet.conf
systemctl --user daemon-reload
systemctl --user enable --now zone@testnet
journalctl --user -u 'zone@*' -f
```

## HTTP API

```bash
R='registry=logos:testnet:b6dce6eab0e4ead882f588a25770c29f4c8d1887568efc80f5b1fc76e662660a'
curl -s localhost:3000/ | jq                       # the Zone: channels, counters, stall, and every registry it carries
curl -s "localhost:3000/?$R" | jq                  # the same, `registries` holding that registry alone
curl -s "localhost:3000/roots/5?$R" | jq           # the registry's newest 5 roots: the changes that made each, its batches on Bedrock
curl -s "localhost:3000/merkle_proof/0?$R" | jq    # its membership at leaf 0 and the proof at its newest valid root
curl -s "localhost:3000/merkle_proof/<id_commitment hex>?$R" | jq   # the same, by identity commitment
curl -s "localhost:3000/memberships?$R" | jq       # its live, expired and ended memberships at the LEZ head
curl -s localhost:3000/health
```

A Zone carries one or more registries. `/` is about the Zone and lists its registries (the one
a request names alone); every other endpoint is about one registry, named by `?registry=`: its
registry id (`logos:<reference>:<hex>`), its config PDA in hex or its `tree_id` in hex. On those
a request that names none is refused with 400 on a Zone of several registries and answered for
the only one on a Zone of one; a name the Zone does not carry is 404 everywhere.

Every answer states a fact once. Words used the same way in every answer: `head` is where the
LEZ chain is adopted to (`lez_block_id`, `lez_timestamp_ms`, the clock expiry runs on) with, on
the endpoints about one registry, that registry's `root` there (at `/` it is the registry's
`tree.root`); a batch's
`channel_status` is the Zone SDK's word for where it stands on Bedrock, `pending` (published, no
Bedrock block yet), `adopted` (in a block on the current branch) or `finalized` (`l1_slot` the
slot that finalized it). 32-byte field elements and LEZ hashes are hex (field elements
little-endian, RLN-API Appendix B), and so are the channel ids, the `registry_id` and the 32-byte
fields of the program's states (`tree_id`, `treasury_account_id`, `holder`); the
`registration_program` is base58, as LEZ prints it; counts end in `_count`; a value that does
not apply is `null`, never absent. Every root and proof comes with the tree's `depth` (20).

- `/` serves the Zone: `api_version` (the version of the answers' shape, 1 today: it moves
  when a key is removed or renamed or a value changes type or meaning, not when a key is
  added; a reader checks it once and refuses a version it was not written for),
  `registration_program`, `lez_channel_id`, `zone_channel_id`,
  `sequencer_key` (the key the Zone channel is held by: the sequencer's own, the one an
  indexer was given, `null` on an indexer given none), `mode`,
  `inconsistency_count` (the decoder's and every registry's), `reverted_count` (transactions
  to the registration program their receipts say the program reverted: nothing applied),
  `clock_regression_count` (LEZ blocks dated before the previous one: applied all the same),
  `pending_change_count`, `batch_count` (applied and not superseded), `stall` (`msg`,
  `l1_slot`, `error` with its `kind` and, for a root, the `tree_id` it is about,
  `parked_after_count`, the batches parked after it; or `null`), `in_flight` (our batch no
  Bedrock block holds yet), `lez`
  (`finalized_block_id`, the adopted one being `head.lez_block_id`, and the finalized LEZ
  blocks that did not
  extend the final tier since this start: `skipped_count`, `skipped_since_final_count` since
  the tier last moved, `last_skipped` with its `lez_block_id`, `hash` and `reason`; a tier
  that stands while `skipped_since_final_count` grows holds a block LEZ skipped),
  `orphaned_count` (publishes of ours a reorg
  orphaned, published again; cumulative), `superseded_count` (batches a correction superseded),
  `parked_count` (batches this node decided wrong and keeps parked; a wrong batch is parked on
  the indexer that decided it and superseded on the sequencer that applied it undecided, so
  `superseded_count + parked_count` is what the two nodes share), `endpoints`, `head`
  (`lez_block_id`, `lez_timestamp_ms`), and `registries`, one object per registry carried:
  `registry_id`, `config` (the
  mirrored `ConfigState`: `tree_id`, `price_per_unit` as a decimal string,
  `treasury_account_id`, `total_registrations`, `max_total_rate_limit`,
  `current_total_rate_limit`, `active_duration_for_new_memberships_sec`,
  `grace_period_duration_for_new_memberships_sec`, `min_rate_limit`, `max_rate_limit`,
  `next_index`; `null` until the `Initialize` was read), `tree` (`depth`,
  `capacity`, `live_leaf_count`, `expired_leaf_count`, `root`), `messages` (`register_count`,
  `extend_count`, `slash_count`, `erase_count`: the registry's messages applied),
  `inconsistency_count` (the messages its rules refused), `newest_published`,
  `newest_finalized` (each `root` and `to_lez_block_id`, or `null`). With `?registry=` the list
  holds that registry alone; the answer has one shape either way, a registry's keys in its
  object and never at the top level.
- `/roots/{window_size}` lists the registry's `tree_id`, `depth` and the `roots` batches carry
  for its tree, newest first (100 at most, whatever the window asked), one entry per run of
  batches carrying the same root: `root`, `from_lez_block_id`, `to_lez_block_id`,
  `batch_count` (how many batches carry it) and `batches` (the producing one first, then the
  newest that carry it, 10 at most), each with
  `msg_id`, `parent_msg`, the range, `changes` (`kind` `insert` with the
  `rate_commitment` or `remove`, `leaf_index`, `lez_tx_hash`: the `Register`, `Slash` or `Erase`
  behind it, `null` for an expiry), `channel_status`, `l1_slot` (a batch carries its run's
  `root`, and only the batches the channel stands by are listed). A batch that
  leaves the registry's tree alone (a heartbeat, a batch of the Zone's other registries)
  carries the root on with no `changes`. A root the tree comes back to is a new entry.
  `slashed` lists the memberships a `Slash` ended in a LEZ block after the oldest root served:
  `id_commitment`, `identity_secret` (the secret the `Slash` revealed), `leaf_index`,
  `lez_block_id`, `lez_tx_hash`. A root from before a `Slash` still holds the slashed leaf, so a
  validator refuses a proof made with one of these secrets: with the proof's `x`, `y` and
  nullifier, `poseidon((y - identity_secret) / x)` equals the nullifier (`verify_proof` does).
- `/roots/history?from_ms=&to_ms=` lists the registry's roots of a time range, for a reader that
  checks an earlier message against the roots valid when it was sent: the roots of the
  `adopted` and `finalized` batches whose interval meets `[from_ms, to_ms]`, then the `window`
  roots before them (5 by default, 100 at most), newest first, `limit` at most (500 by default
  and at most; `truncated` says that older ones were left out). Each has `root`,
  `from_lez_block_id`, `to_lez_block_id`, `from_timestamp_ms`, `to_timestamp_ms`,
  `has_removal`, `channel_status`, `l1_slot`. The times are LEZ block times: a root counts from
  the block that made it, before its batch reached the channel, to the block that made the next
  root (the head's, for the newest). `has_removal` says the producing batch removed a leaf; the
  roots from before a removal are listed like any other, as in `/roots/{window_size}`, and
  `slashed` is the same list, from the oldest root served. Answers 400 when `from_ms` is after
  `to_ms` and 503 while the root times are not known: a `registry.json` written before this
  endpoint has none, start once with `REBUILD_TREE=true`.
- `/merkle_proof/{leaf_index or id_commitment}` answers 404 for a leaf or commitment the
  registry does not know, 400 for a path that is neither a decimal leaf index nor 32 hex bytes.
  It carries the registry's `tree_id` and the membership as the LEZ head knows it:
  `id_commitment`, `leaf_index`, `holder`
  (the account that paid the `Register`, the only one the program lets `Extend` or `Erase` the
  membership; hex), `rate_commitment` (the leaf, `poseidon(id_commitment, rate_limit)`),
  `rate_limit`, `grace_period_start_timestamp_ms`, `active_duration_sec`,
  `grace_period_duration_sec` (the program's `MembershipState`), `expires_at_ms` (the end of the
  grace period), `status` (`active`, `grace_period` or `expired` on the head's clock, `ended`
  once a `Slash` or an `Erase` ended it, whatever the clock says),
  `in_tree`, `ended` (`slash`, `erase` or `null`), `registered` and `ended_at` (each
  `lez_block_id` and `lez_tx_hash`; `ended_at` `null` while not ended),
  `newest_finalized`, and `proof` (the Merkle proof at the newest valid root, the tree of the
  newest batch that applied: `depth`, `rate_commitment`, `path_elements` (20),
  `identity_path_index` (20), `root`, `to_lez_block_id`; `null` while no batch carries the leaf,
  or once it left that tree). The `proof` object stands on its own (it repeats the leaf for
  that): a prover, `generate_proof` or lez-rln's `path_root` takes it as it is. Its `root` and
  `to_lez_block_id` are the registry's newest published root.
- `/memberships` lists the registry's `tree_id` and its `live` (the leaf is in the tree),
  `expired` (the expiry step removed the leaf, no `Erase` yet) and `ended` (a `Slash` or an
  `Erase`) memberships at the LEZ head, by leaf index, with the same keys as `/merkle_proof`
  minus the proof. One page per list: `?limit=` (1,000 at most, and by default) and
  `?offset=`, echoed as `limit` and `offset`; `live_count`, `expired_count` and `ended_count`
  are the whole lists' sizes.

## Parity with on-chain `ConfigState`

The registration program keeps no Merkle tree: it holds `ConfigState` (with `next_index`) and
one `MembershipState` per membership (with `leaf_index` and `holder`), while the zone derives
the depth-20 tree from the LEZ blocks. `bash e2e/testnet/parity.sh` reads `ConfigState` from the
public LEZ sequencer JSON-RPC (the one place that RPC is used; the zone itself never calls it)
and checks `tree.depth` (20), `tree.capacity` (2^20), `next_index`, `total_registrations`,
`current_total_rate_limit` and every immutable `ConfigState` field against the zone's `/`; see
`e2e/testnet/README.md`. Run it after a fresh replay, after every program or decoder change, and
whenever `inconsistency_count` moves.

## Monitoring

```bash
curl -s localhost:3000/ | jq '{in_flight, batch_count, pending_change_count, inconsistency_count, stall, orphaned_count, superseded_count, parked_count, lez, head}'
curl -s localhost:3000/ | jq '.registries[] | {registry_id, tree, messages, newest_published, newest_finalized, total_registrations: .config.total_registrations}'
watch -n 10 "curl -s 'localhost:3000/roots/3?\$R' | jq -c '.roots[] | {root, to_lez_block_id, batches: [.batches[] | {channel_status, l1_slot}]}'"
curl -s localhost:8080/cryptarchia/info | jq '.cryptarchia_info | {slot, height, lib_slot, state}'   # height must move
curl -s localhost:8080/wallet/$(yq .public_keys.PoWClaim ~/keystore.yaml)/balance | jq
curl -s localhost:8080/mempool/view | jq
echo "LEZ lag: $(( $(curl -s localhost:8080/cryptarchia/info | jq '.cryptarchia_info.slot') - $(curl -s localhost:8080/channel/0404040404040404040404040404040404040404040404040404040404040404 | jq '.tip_slot') )) slots"   # < 500 as a rule
bash e2e/testnet/parity.sh    # the zone's ConfigState counters and next_index against on chain
```

Worth watching: the wallet balance before and after a batch lands (the real fee), `lib_slot`
against `slot` (finality), how long a batch stays `in_flight`, the LEZ lag (LEZ inscribing),
`inconsistency_count` (any move is a message the rules could not apply: read the ERROR line with the
block and the transaction), the node's `height` (a node whose `height` stands still, `Online`
or not, is stuck: restart it, the zone follows).

## Troubleshooting

Start-up refusals, each with the store intact:

- `Failed to fetch immutable blocks ... Failed to parse response` repeating: Zone SDK older than
  the node; bump the `logos-blockchain` and Zone SDK tags.
- `the node is in InitialBlockDownload (...); waiting until it follows the chain` (INFO, once
  per phase): the node is catching up; the zone starts when it is `Following`.
- `REGISTRY_ID must be logos:<reference>:<64 hex>`, `REGISTRATION_PROGRAM is not a base58
  account id`: the two registry keys are malformed.
- `LEZ_FIRST_SLOT N is past the node's LIB (slot L)`, `no finalized Bedrock block between
  LEZ_FIRST_SLOT N and the LIB L`: a fresh store cannot start reading the LEZ channel there;
  lower `LEZ_FIRST_SLOT` (`4500000` is the LEZ channel's genesis on the testnet). The same two
  lines with `ZONE_FIRST_SLOT` are about the slot a fresh indexer reads the Zone channel from.
- `finalized channel entry msg X rests on msg Y, which this node never read`: an indexer on a
  fresh `DATA_DIR` read the Zone channel from a slot past the channel's first message, so the
  batches before are missing and it stops. Empty its `DATA_DIR` (an indexer has no key
  there) and start it with `ZONE_FIRST_SLOT` before the channel's first message; `0` reads
  the channel from the chain's first block (tens of minutes on the testnet).
- `batch [A..B] would not apply on our own head (...); stopping before publishing it`: a bug or a
  store from another configuration; nothing reaches Bedrock.
- `zone.json follows the registries [X], REGISTRY_ID says [Y]`, `registry.json mirrors the
  registries [X] of program P, not [Y] of Q`: the data dir belongs to another list of
  registries, which is another Zone channel; use another `DATA_DIR` and channel name.
- `REGISTRY_ID names the registry X twice`, `REGISTRY_ID names no registry`: the list is
  malformed.
- `Error: data/registry.json` (or `config`, or `lez.json`) with `Caused by: missing field ...`
  or `Unexpected length of input` at start: state files written for other layouts of the
  program; use a fresh `DATA_DIR`.
- `finalized LEZ block N (H..) does not extend the final tier at LEZ block M: ...; skipped`
  (WARN): the LEZ channel holds a block that skips blocks, chains on another parent or has
  the id of the final block with another hash. LEZ's nodes skip such a block and so does the
  zone; a few, with the tier moving on, are a faulty LEZ sequencer. `the final tier has stood
  at LEZ block M for N finalized LEZ blocks` (ERROR, at 10 and every 100): the tier holds a
  block LEZ itself skipped (compare block M with a LEZ node: this node cannot tell, it
  executes nothing, and a rebuild reads the same channel to the same block), or
  `registry.json` and `lez.json` are of different runs (`REBUILD_TREE=true` once reads the LEZ
  channel again from `LEZ_FIRST_SLOT`, minutes).
- `channel is on chain with accredited keys [...], not the sequencer's (..., ZONE_SEQUENCER_KEY)`:
  an indexer was given the sequencer's key and another key holds the channel of that name
  (it inscribed first), or the key given is wrong. Nothing the channel carries is read.
- The channel checks of the sequencer (`channel is on chain with accredited keys ..., not ours`,
  `channel is on chain (tip X..) but this data dir holds no batch`, `... holds no Zone SDK
  checkpoint`): the data dir does not continue the channel on chain; restore it or start a new
  channel ("Start a new channel"). `N batch(es) of ours after the channel tip X.. are not on
  chain: orphaned, published again at the next tick` (WARN) and `the Zone SDK checkpoint's tip
  was not the channel's tip T.. on chain: corrected` (WARN) are handled, nothing to do.

While running:

- `LEZ block N tx H: ...; skipped` (ERROR): an inconsistency, see "Derivation rules"; the
  counter in `/` moves, the node goes on. `Register before the registry's Initialize was read
  (start from an earlier LEZ_FIRST_SLOT)` means the LEZ channel was read from after the
  registry's `Initialize`: fix `LEZ_FIRST_SLOT`, then `REBUILD_TREE=true` once.
- `LEZ block N tx H: reverted by the program (gas_exec G); nothing applied` (INFO): a transaction
  the program refused (a duplicate `Register`, a wrong rate limit, an unfunded payer); the
  receipt says so, nothing to do.
- `LEZ channel entry msg M.. is not a LEZ block: ...` (WARN): an inscription of the LEZ channel
  that is not a borsh `Block` of LEZ v0.4.1, or whose header hash is not its contents'; skipped.
- `adopted LEZ block N skips LEZ blocks A..B: deferred until the head reaches it` (WARN, once
  per block): the SDK reported a block ahead of the ones before it; it is applied as soon as the
  head reaches it (`N deferred LEZ block(s) applied onto the head`, INFO), dropped once the
  final tier passes it.
- `adopted LEZ block N does not chain on the head: ...; not applied` (WARN): a lineage a
  `Conflict` is due for; the SDK reports the lineage again.
  `LEZ channel reorg on Bedrock: the head is the final tier replayed over the canonical lineage
  again` (INFO): a Bedrock reorg on the LEZ channel, handled.
- A batch stays `in_flight` for more than a few minutes: `mempool/view` lists it, the mempool
  is congested (FIFO, a tip buys nothing, eviction after 9 hours); not listed, the node dropped
  it (`curl localhost:8080/cryptarchia/transaction/<tx hash>` says whether it was mined), or
  the node's `height` does not move (stuck node).
- `the channel's root R.. at LEZ block N is not the tree's S..: correction batch [F..H] restates
  the tree from there (K changes), every root it re-covers is superseded` (WARN) after `LEZ
  channel reorg on Bedrock ...` and `batch msg M.. states root R.. ..., LEZ now gives S..`: a
  Bedrock reorg replaced a LEZ block a batch covered; the correction applies on every node (to
  an indexer whose tip froze before the wrong batch it is the next batch), moves the frozen tip,
  and the roots it re-covers leave `/roots` (`superseded_count`). No restart, no new channel.
- `the final tier is frozen at batch msg M.. (Bedrock slot S): ...` (WARN) or a batch `parked`:
  a finalized batch did not apply (its error says which check), `/` shows it as `stall`; on the
  indexer that is the evidence it holds until the correction applies.
- `channel entry msg X.. chains on Y.., which the view does not hold: the lineage has a gap`
  (WARN, once per gap): the SDK reported entries out of order; the view mends itself.
- `Pending tx ... expired unmined; orphaned` in a burst from the Zone SDK, then `the SDK reports
  a conflict on the channel, but the node's channel tip is still our newest entry`: the SDK
  could not see its entries mined (slow node); the node's tip says otherwise, nothing is
  published again. `LEZ block N finalized with hash H.., the view held G..`: the view is
  refilled from the final tier, nothing to do.
- `batch [A..B] does not fit one inscription of N bytes`, `the node's inscription bound was not
  read`, `not ready to publish (...)`, `publish failed: ...`, each `said once`: the next poll
  tries again; the first should not happen (a batch stops at the last LEZ block whose changes
  fit the era's bound).
- `no Bedrock block from the Zone SDK for N min on both channels; the node's tip is at slot S,
  height H, LIB slot L, phase P; whether its height moves is said within 3 min` (WARN, once):
  the L1 watchdog. Then either `the node's height stands at H ... the node, or Bedrock,
  produces no block and the zone waits` (restart or check the node; the zone is fine) or `the
  node's height moved A -> B and the Zone SDK still reports no block: Bedrock runs, both streams
  are dead, restart this process` (the SDK reconnects only when the node closes its stream,
  not when it stalls). One stream silent while the other receives blocks: `the Zone SDK stream
  on the X channel reported no Bedrock block for N min while the Y channel's did: that stream
  is dead, restart this process`. `Bedrock blocks reach both Zone SDK streams again` ends it.
- `the Zone SDK published msg X.. on parent P.. but the channel's tip is T..: the SDK's tip is
  stale ...` (fatal, after a publish line ending in `(stale: the parent moved)`): the Zone SDK
  restores the channel's tip from its checkpoint only, never from the node, and it had fallen
  behind; the publish can never land. The process stops on purpose, the service restarts it,
  the start corrects the checkpoint from the chain and drops the stale publish (`... dropped`,
  WARN), and the next tick publishes on the tip.
- `channel: N final ... (checkpoint resumed)` right after changing `ZONE_CHANNEL_NAME`: the old
  state is still there; stop, `rm -f data/*.json data/*.jsonl` (keep `key.hex`), start again.
- `parity.sh` reports a `FAIL`: the zone is behind (its `head` row: `head.lez_block_id` against
  the LEZ tip), or an inconsistency the ERROR log names; a counter that stays different with
  `inconsistency_count` at zero points at the derivation rules.

## Cleanup

```bash
rm -f data/*.json data/*.jsonl       # the sequencer's state, the key stays
rm -rf data-indexer                  # the indexer's: nothing to keep
rm -rf data data-indexer target      # everything, key and build included
```

## Tests

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

The unit tests cover the LEZ read path (a hand-built 0.4.1 block with receipts: a reverted
`Register` skipped, a `Register` delivered by a privacy-preserving transaction, every message
variant told apart by registry and receiver, a forged header hash refused), the derivation rules
(a `Register` sets the leaf at the program's index, its holder and its depth-20 proof, which
proves under Zerokit as it is; expiry removes it at the LEZ timestamp; the holder's `Extend` puts
it back, another payer's is an inconsistency; `Slash` ends it and uncounts it), the state files
surviving a reopen, a crash between two writes and a torn line, the
LEZ chain (adopted blocks replayed over the final tier, a reorg replaying them, finality moving
them), the zone channel (final tier, view, parked and waiting batches, orphaned batches published
again, corrections) and the HTTP answers. Several registries on one channel are covered at
every layer: the batch bytes against the RFC's protobuf, the messages of each registry told
apart in a block, one mirror per registry in one file, a batch of several trees replayed, a
wrong root or an entry that is not one parking the whole batch, a batch that leaves a registry
out refused by the sequencer before it publishes and parked by an indexer, a correction naming
only the trees that differ, and the API answering for the registry named. From there the logic
is exercised end to end on the testnet (`e2e/testnet/`, then `parity.sh` against on-chain
`ConfigState`) and on one machine (`e2e/local/`: the Bedrock dev node, a LEZ sequencer, the
lez-rln program with two registries and both zone roles; fourteen scenarios, from register to
a wrong batch corrected).

## References

- [RLN Membership Zone](https://github.com/logos-co/logos-lips/pull/548): this zone's
  specification (logos-lips)
- [RLN-API](https://lip.logos.co/anoncomms/raw/rln-api.html): the interface the Module exposes,
  and the `logos` namespace binding
- [logos-lez-rln](https://github.com/logos-co/logos-lez-rln): the registration program, its
  layouts crate and the deployment tools
- [logos-rln-modules](https://github.com/logos-co/logos-rln-modules): the Logos Core RLN Modules
- [Zerokit](https://github.com/vacp2p/zerokit): RLN proofs and Merkle trees
- [Bedrock v1.1 Mantle specification][mantle]: channels and inscriptions
- [LEE v0.3 specification][lee], and the LEZ v0.4.1 sources (`common`, `lee`) for the 0.4 block
  and transaction shapes
- Zone SDK: `logos-blockchain/logos-zone-sdk` (`BRIDGING.md`, `DECENTRALIZED_SEQUENCING.md`,
  `src/`)

[mantle]: https://lip.logos.co/blockchain/raw/bedrock-v1.1-mantle-specification.html
[lee]: https://lip.logos.co/blockchain/raw/lez/lee-v0.3-specifications.html
