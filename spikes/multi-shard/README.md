# Spike: several shards on one set of nodes (M0-NODE-02)

Runs several Malachite consensus instances on each node, one per market shard
and one more that settles the shards' results, and changes the shards and their
voters while orders keep flowing. The second round (2026-12-10) compares three
ways to share an account's collateral among shards with one shard that needs
none, and four ways to keep an instance at its pace. The results and the
reasoning are in
[spec/decisions/0003-multi-shard-rounds.md](../../spec/decisions/0003-multi-shard-rounds.md).

This is measurement code. Nothing here is used by the node.

## What it runs

Every node is in one process and talks to the others over TCP on loopback.
Each consensus instance is Malachite's own test application, whose value is a
32-bit number. The spike drives it through the test application's middleware
hooks: the value to propose, the validator set of each height, whether a
proposed value is valid, and when a height may start.

- A **shard** instance orders micro-batches. Its value says how many orders
  each of its markets gets, and which probes are in it.
- The **settlement** instance orders rounds. A round says which shards have one
  more micro-batch settled, which shards get collateral again, and may carry
  one change of the table: who votes where, which market is in which shard,
  or a shard that starts again.
- The **ledger** (`src/ledger.rs`) is a toy exchange state: 1,000 accounts,
  8 markets, a running hash per market in place of an order book, and, in place
  of the account root, a running hash of everything settled and of every
  balance and of all that the shards hold after each round. One account in ten
  tries to spend half its balance in every shard at once. Each round also
  brings a deposit, and every other round a withdrawal.
- A **probe** is a scripted order of a fixed share of an account's balance. A
  proposer brings it in again in every micro-batch until it was accepted once,
  so the output shows how long an order of that size had to wait.

The rules under test:

1. **Rounds.** Every node applies the settled micro-batches of a round in shard
   order, so all nodes compute the same root whichever result reached them
   first.
2. **Lock-step.** A shard executes micro-batch `h` only after the round that
   settled its micro-batch `h - 1` has been applied.
3. **Collateral** (`mode=`). A shard may spend, for an account, only what it
   holds for that account.
   - `equal`: every shard holds a standing equal share. A round sets again the
     shares of the shards it settles; the share of any other shard stays as it
     was set.
   - `demand`: a shard holds twice what the account tried to spend there in
     its last micro-batch; the shard the account last asked the most in holds
     the rest. What a shard asked for and could not get waits in a queue,
     oldest first.
   - `reserve`: no shard holds anything between micro-batches. A round
     reserves, order by order, for the next decided micro-batch of a shard,
     from what the account has less all reservations. What is not spent
     returns when the micro-batch is settled.
   - `single` (scenario `single`): one shard, no settlement; an order is
     checked against the balance.
4. **Maximum age** (`age=`). What a shard holds returns to the accounts when
   the shard was not settled for that many rounds. An execution that was not
   settled by then is void and is done again later.
5. **Reset.** A shard that lost its quorum is started again by a command of
   the settlement, after its last settled micro-batch and with new voters.
6. **Checked rounds** (`checked=`). A voter votes against a round that breaks
   a rule, and waits a short time for a shard decision it has not seen yet.
7. **Lead.** A change of the table decided in a round takes effect 10 heights
   later, so every node knows the validator set of a height before it needs it.
8. **Follow first, vote later.** A new node follows every instance and reports
   itself ready once it is within two rounds of the voters for ten rounds in a
   row. It is made a voter only after that.
9. **Split in place.** A new shard starts with the voters of the shard it is
   split from. It takes its markets over in the first micro-batch it proposes
   after the old shard's last micro-batch with them is settled, and a node
   executes that micro-batch only then: an execution that is not settled can
   still become void. A take-over decided and not settled is dropped by a
   reset. The spike moves markets once.
10. **Pace** (`pacing=`).
    - `proposer`: the proposer proposes a fixed time after the previous
      proposal. No other node waits.
    - `arrival`: every node holds the start of a height until the pace has
      passed since the previous proposal reached it.
    - `target`: Malachite's `target_time`, given only by a node that is in
      step.
    - `floor`: every node holds the start of a height until the pace has
      passed since it started the previous one itself, unless more nodes than
      can be faulty are already at a later height.

## Scenarios

| Command | What happens | What must hold |
|---|---|---|
| `cost <instances> <seconds> <target ms>` | 4 nodes, each running that many instances of the test application without hooks | Prints interval, start-to-decision time, CPU and memory |
| `single <seconds>` | 4 nodes, 1 shard with all markets, no settlement | The baseline: every probe is accepted in the next micro-batch |
| `halt <seconds> <settlement ms>` | 4 nodes, 2 shards. Two of the four voters of shard 1 are stopped for a phase, then started again | Shard 0 keeps its pace; shard 1 resumes; prints what the stopped shard held and how long each probe waited |
| `stall <seconds> <settlement ms>` | As `halt`, but shard 1 keeps deciding and no round settles it for a phase | Its unsettled execution is void on every node and is done again |
| `sabotage <seconds> <settlement ms>` | One node proposes rounds that settle a shard that does not exist | With `checked=true` the exchange goes on; with `checked=false` the run shows that it stops |
| `reset <seconds> <settlement ms>` | Two voters of shard 1 can no longer sign. A phase later the settlement starts the shard again with the other two | The shard decides again; no market history is broken |
| `pace <seconds> <settlement ms>` | Steady run; node 3 stopped and started again; with `slow=<ms>` shard 1 changes pace. `early=`, `odd=`, `late=` make one node misbehave | Prints the intervals in each phase and how the restarted node caught up |
| `grow full <settlement ms>` | 4 nodes with 1 shard; 4 more nodes join as followers; all 4 become voters in one step; the shard is split in two; the voters are changed step by step until each shard has its own 4 | Every command decided, no market history broken |
| `grow stepwise <settlement ms>` | As `full`, but the new nodes become voters one at a time | Same |
| `grow never-ready <settlement ms>` | Only 2 of the 4 new nodes are started | No command is decided; the shard runs as before |
| `grow kill <settlement ms>` | As `stepwise`, and node 2 is stopped for good when the split is decided | Same as `stepwise`, on the 7 nodes left |

Every scenario ends with `result pass` or `result FAIL`, and exits with an
error on failure. A run fails if two nodes differ on a root or on a market
batch, if a rule of the ledger was broken (an account overdrawn, more held or
reserved than a balance, a micro-batch that spent more than its shard held),
if a market's history has a gap, if a node had to guess a validator set, or
if a node stopped at a decided round that breaks a rule (`sabotage
checked=false` is there to show exactly that, and does not fail on it).

Options go after the arguments, as `key=value`:

| Option | Meaning | Default |
|---|---|---|
| `mode=equal\|demand\|reserve` | How collateral is shared | `equal` |
| `age=<rounds>\|none` | Maximum age of what a shard holds | 25 for `demand` and `reserve`, none for `equal` |
| `cap=<percent>` | `demand`: most of a balance the home shard may hold | 100 |
| `transfers=true\|false` | Deposits and withdrawals in rounds | `true` |
| `checked=true\|false` | Voters check a round before they vote | `true` |
| `saboteur=<node>` | `sabotage`: the node that proposes bad rounds | 3 |
| `pacing=proposer\|arrival\|target\|floor` | Who keeps the pace | `proposer` |
| `slack=<ms>` | `target`: how early a proposal may come for a node to count as in step | 0 |
| `early=<node>` | A node that never waits for the pace | none |
| `odd=<node>:<percent>` | A node whose own pace is that percent of the pace | none |
| `late=<node>:<ms>` | A node that waits that long before each of its proposals | none |
| `slow=<ms>` | `pace`: the pace shard 1 changes to in a last phase | none |
| `stall=<s>` | `grow`: for this long no round settles the last micro-batch the old shard matched the moved markets in. With a maximum age, give more than that age so that the execution is void at least once | none |
| `propose=<ms>` | How long a node waits for a proposal | 1000 |
| `data=<dir>` | Data directory | `target/spike-data/<scenario>` |

## Run

```sh
./fetch-malachite.sh     # Malachite at the pinned commit, plus one small patch
cargo build --release
cargo test --release     # the ledger: rules, random schedules, broken rules;
                         # the node: a split with a void execution or a reset

./target/release/spike-multi-shard single 12
./target/release/spike-multi-shard halt 20 200 mode=reserve
./target/release/spike-multi-shard reset 12 200 mode=reserve
./target/release/spike-multi-shard pace 10 200 mode=reserve pacing=floor early=1
./target/release/spike-multi-shard grow stepwise 100
./target/release/spike-multi-shard grow full 100 mode=reserve stall=6
```

Shard instances are paced at 200 ms. The data directory is emptied at the
start of a run; a path given must be under a directory named `spike-data`.
`SPIKE_LOG=1` prints Malachite's warnings.

The patch (`malachite-test-app.patch`) changes the test application in three
places: the proposer stores the value the hook chose and not the random value
it would have proposed otherwise; the application asks a hook whether the
next height may start, and holds its reply to `Finalized` until it may,
without blocking; and a hook can give the target time of a height.

Ports from 31000 up on loopback are used: a block of 100 for each instance,
and one more block for a shard that is started again.

## Reading the output

Lines are tab-separated. Times are in milliseconds unless the name says
otherwise. Figures are those of node 0 unless a line says otherwise.

- `interval_ms`: time between two decisions of an instance.
- `decided_to_executed_ms`: how long a decided micro-batch waited for the round
  that lets it execute.
- `decided_to_settled_ms`: how long until the round that settled it was
  applied. Only then is its result final.
- `probe`: for each scripted order, when it was sent, how long after that a
  micro-batch with it was first decided, how long after that the node executed
  the micro-batch that accepted it, and how often an execution that had
  accepted it became void.
- `percent_of_all_balances_held_by_shard1`: what shard 1 held at a few moments.
- `orders_refused_although_the_balance_covered_them`: orders a shard rejected
  because of how collateral is shared, not for lack of money.
- `votes_against_a_round`: votes against a proposed round because it broke a
  rule, and because the voter could not tell in time.
- `command`: when each table change was decided, and the longest interval of
  each instance from 1 s before it to 6 s after.
- `joiner`: when a new node first applied a round within 300 ms of node 0, when
  it reported itself ready, and how far behind node 0 it applied rounds after
  that.
- `market_batch_gap_ms`: time between two consecutive micro-batches of the same
  market. `at_hand_over` is the gap between a moved market's last micro-batch
  in the old shard and its first in the new one.
- `hand_over_s_after_the_split`: for one moved market on node 0, seconds after
  the split was decided, with the height: the old shard's last micro-batch
  with the market, the take-over decided by the new shard, and the new
  shard's first micro-batch with the market; and how many micro-batches the
  new shard had decided before the take-over.
- `hand_over_not_settled_for_s` (with `stall=`): when the stall began and
  ended and when the markets were taken over, in seconds after the join. The
  run fails if they were taken over before the stall ended.
- `rounds_compared`, `market_batches_compared`: how many were compared across
  all nodes, and how many differed.

## Limits

- One laptop with 4 cores. Eight nodes with three instances each use all of it,
  which stretches the intervals of the later phases.
- The ledger is a toy. No order book, no matching, no signatures on results,
  and no losses at the mark price, funding or liquidation: nothing lowers a
  balance except a settled order and a withdrawal.
- A value is 32 bits, so a round names a micro-batch by its number only. A
  voter that has not seen that decision yet must wait for it; a real round
  would carry the shard's certificate.
- A node learns the voters' latest round, which followers are ready, and which
  commands the operators have agreed to from memory shared inside the process.
  A real network carries all three as signed messages.
- A new node catches up on about 20 s of history. Catching up from a snapshot
  is not covered, and neither is a node that is behind at a reset or comes
  back after one: it needs decisions of the old start of the shard that its
  peers no longer serve.
- A split whose hand-over is not settled is a scenario (`grow` with
  `stall=`). A shard that is reset just after it took markets over is not:
  that case is covered only by a test that gives two nodes the same decisions
  in a different order, without consensus (`src/node/tests.rs`).
- The random schedules of the ledger tests use fixed markets for each shard
  and one proposer. That a probe is accepted exactly once is asserted only
  with one shard. Proposals of a shard are not checked by voters.
