# Consensus between validators

How the validators of a committee agree on micro-batches and steps, as the
node implements it. The consensus protocol itself is Malachite (decision
[0001](decisions/0001-consensus-library.md)); the rules for several shards
are decision [0003](decisions/0003-multi-shard-rounds.md). The objects named
here (micro-batch, `Ordered`, `Executed`, certificates, round, table) are
those of [batch.md](batch.md).

Status: written and compiled; not run on a network yet. Timeouts, limits and
tolerances below are first values and are not tuned.

## Instances

A node runs one consensus instance for each shard and one for the
settlement. Every node runs every instance: as a voter where the committee
file seats it, otherwise as a follower that receives what is decided.

| Instance | A height is | The value decided |
| --- | --- | --- |
| shard `n` | a micro-batch height of the shard | the micro-batch in full |
| settlement | a step of the state | the round of the step and what else goes into it |

Each instance has its own network: QUIC between the validators only, on its
own port (the validator's announced port for the settlement, that port plus
`n + 1` for shard `n`), with its own gossip topics. A node connects only to
the peers the committee file lists.

Every signature of an instance covers its scope: a hash of the deployment
(chain id and inbox address), the committee file and the instance. Nodes
started with different committee files, or votes of one instance replayed in
another, do not count.

## The committee file

A JSON file every validator of a committee starts with. It lists the
validators and, optionally, who votes where.

```json
{
  "validators": [
    {
      "operator": "0x…",
      "bls": "0x…",
      "nodeKey": "0x…",
      "host": "203.0.113.7",
      "port": 26000,
      "rpc": "http://203.0.113.7:8645",
      "signature": "0x…",
      "weight": 1
    }
  ],
  "settlement": ["0x…"],
  "shards": { "0": ["0x…"], "1": ["0x…"] }
}
```

- `operator`: the validator's address in the validator registry.
- `bls`: its BLS key as the registry stores it (128 bytes).
- `nodeKey`: the Ed25519 key of its node (32 bytes). It signs the node's
  consensus votes and proposals and is its identity on the validators'
  network.
- `host`, `port`: where the node listens for the settlement instance.
- `rpc`: where the node serves messages to the other validators.
- `signature`: the validator's BLS signature (256 bytes, the layout L1 uses)
  on the hash of `"GothamDEX validator announcement v0"`, the chain id, the
  inbox address, `operator`, `bls`, `nodeKey`, `host`, `port` and `rpc`. It
  binds the node key and the addresses to the key registered on L1. A file
  with an entry whose signature does not hold is refused.
- `weight`: how likely the validator is to lead a height. Not signed by the
  validator: whoever writes the file sets it from the stakes on L1. Default 1.
- `settlement`, `shards`: operator addresses of the voters. Left out: every
  validator votes. A shard's voters must be settlement voters.

Every voter has one vote, whatever its stake. The weight only orders the
proposers: for a height, validators are drawn without replacement by weight
from a hash of the scope, the height and the draw. The first leads round 0;
the next ones stand in when a round runs out.

The node reads the committee of the current epoch from the validator
registry and reports when its keys and the file's differ. A batch header
needs the signatures of the committee on L1, whatever the file says.

## Shard instance

**Proposal.** The proposer takes the messages that wait for the shard,
cancels first, at most 2000, and proposes the micro-batch with its messages
named by id: the hash of the whole signed message, signature included. A
shard does not propose a height more than two ahead of the last one the
state holds.

**Check.** A voter looks the ids up among the messages it holds and asks the
proposer for those it lacks; a message it receives is kept only when its
hash is an id it asked for. It votes for the micro-batch when:

- it is for this shard, with `start` 0 and `takes_over` unset;
- its height is the next one and its parent is the last decided micro-batch;
- its time is later than the parent's, at most 30 s behind and 5 s ahead of
  the voter's clock;
- it names at most 2000 messages, none twice.

Signatures and the rules of trading are not checked here: the engine checks
every message when the step runs, the same on every node, and refuses what
does not hold.

**Precommit.** A voter attaches its BLS signature (96 bytes) on the id of
`Ordered` for the micro-batch. A precommit whose signature does not hold is
not counted, so the precommits that decide a height always make the ordering
certificate.

**Decided.** The node puts the signatures together into the ordering
certificate, drops the micro-batch's messages from those that wait, and
keeps the micro-batch for the settlement.

## Settlement instance

**Value.** In borsh: the round (`number` is the step, `command` is none,
`table` is the id of the table), the prices, the next deposits, forced
requests and market changes from L1, and whether the step ends a batch. The
value's id is the hash of `"GothamDEX step v0"`, the chain id, the inbox
address and these bytes.

**Proposal.** For each shard, the next micro-batch after the one the state
holds, when it is decided and the proposer holds its ordering certificate:
at most one for a shard. The proposer's own prices. The L1 items it read
long enough ago for the others to have read them too (two polls of L1 and a
second). Result certificates it holds that no round named yet, at most one
for a shard.

**Check.** A voter votes for the value when:

- the round is well formed, its number is the next step, its parent is the
  round of the last step, it carries no command, and its table is the one
  the voter computes;
- its time is later than the last step's, at most 30 s behind and 5 s ahead
  of the voter's clock;
- every ordering certificate is for the next height of its shard, holds for
  a quorum of the shard's voters, and names the micro-batch the voter's own
  shard instance decided (it waits a moment for it);
- every result certificate holds for a quorum of the shard's voters;
- every price is within 0.5 % of the price the voter holds for that market;
  on a development network, the prices are exactly the fixed ones;
- the L1 items are the next ones of the queues as the voter read them (it
  waits a moment for items it has not read);
- a batch is ended only for the epoch the voter read from L1.

A node stops when a proposal shows that its own state is not the
committee's: a quorum certified another micro-batch at a height than the one
its shard instance decided, or another result than its own.

**Decided.** Every node makes the same step input from the value and the
micro-batches it names, and runs it. A step the state machine refuses stops
the node.

**Precommit.** With its precommit for height `h` a voter signs what its own
state holds after step `h - 1`:

- for each shard it votes in, `Executed` for the micro-batch the step took;
- the header of the oldest sealed batches it knows no certificate of, at
  most two.

Signatures on results that agree with the node's own are put together into
a result certificate once the height is decided. They confirm a step that
has already run; a step does not wait for them. A node stops when more
voters than can be faulty signed another result, or another header, than
its own.

Header signatures are gathered over as many heights as it takes. Once a
quorum of the committee on L1 signed the header the node holds, the batch is
stored with its certificate and handed to the L1 submitter.

## Pace

Every node keeps the pace from its own clock: it starts the next height of
an instance one period after the last one started (half a period for the
settlement), or at once when more voters than can be faulty are already at
a later height.

## Between validators

Besides the consensus networks, validators reach each other at the `rpc`
address of the committee file:

- `POST /internal/actions`: a borsh list of message ids; the answer is the
  borsh list of those messages the node holds.
- `POST /internal/relay`: a borsh list of signed messages another validator
  took from outside. A node sends what it takes to the others once.

These two are not authenticated. What comes through them cannot change what
is decided: a fetched message must hash to an id a proposal named, and a
relayed one is checked by the engine like any other. They must still not be
reachable from outside the validators' network.

## After a stop

A decision is on disk before the node acts on it. On start, decisions the
store holds past what the state holds are handed to the node again, in
order; later heights come from the other validators.

## Not done yet

- Changing the table while running: splitting a shard, resetting one,
  changing voters. The committee is the one of the file for as long as the
  node runs.
- Stake as weight read from L1.
- What the committee does when no result certificate forms for a step.
- The hybrid key exchange (X25519 with ML-KEM) on the validators' network.
- The link from validators to access nodes.
