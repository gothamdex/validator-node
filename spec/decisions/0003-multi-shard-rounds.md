# 0003. Several shards: settlement rounds, grants, and changing shards while running

- Status: proposed on 2026-12-09. Point 8, the split threshold, was approved
  on 2026-12-10. Points 3 and 4 of "Decision" were reviewed on 2026-12-10
  and are not put forward for approval as written: see "Review on
  2026-12-10". A second round of the spike was approved and run the same
  day: see "Second round, 2026-12-10". It withdraws points 3 and 4, changes
  point 7, and puts forward what is under "What is put forward" there. The
  project owner approved the new points 3 (with 3a to 3d), 4 and 7 on
  2026-12-10. What else was decided that day is under "Decided on
  2026-12-10"
- Date: 2026-12-09
- Task: M0-NODE-02

## Context

The number of market shards can change from the MVP on. With 4 validators one
shard holds every market; shards are added when there are enough validators.
Each shard has its own consensus instance, which orders the micro-batches of
its markets. Every node keeps the full account state.

The architecture document left three things open:

1. **Which shard results belong to which step.** Shards decide at their own
   times. If one node applies a shard's fills to the accounts before a
   liquidation check and another node after it, the two compute different
   roots.
2. **What a shard may spend.** An account trades in several shards on the same
   collateral. The document's sketch (PL57) splits what is free among the
   shards at each micro-batch, which assumes that the shards advance together.
3. **How to add a shard and change its voters without stopping.** Agreed on
   2026-12-09 and not measured: follow first and vote later; change when ready
   and not at a fixed time; split in place; add before removing.

Two costs were also unknown: what several instances cost a node, and what an
empty shard costs.

## What was run

Code: [spikes/multi-shard](../../spikes/multi-shard). Malachite 0.9.0 at commit
`0a7347f3a73202336459626563dfef1bdf9546d1`, its test application with one
small patch. Each node runs one instance per shard and one more, the
**settlement** instance. A shard instance orders micro-batches. The settlement
instance orders **rounds**: a round says which shards have one more micro-batch
settled, and may carry one change of the table (who votes where, which market
is in which shard). The exchange state is a toy: 1,000 accounts, 8 markets,
50 orders per market per micro-batch, one account in ten trying to spend half
its balance in every shard at once.

Machine: Intel(R) Core(TM) i5-10210U CPU @ 1.60GHz, 4 cores and 8 threads,
7 GiB of memory. All nodes are in one process and use TCP on loopback. Shards
are paced at 200 ms. Except in the cost runs, a node waits 1 s for a proposal
(Malachite's default is 3 s); the other timeouts are the defaults, 1 s each.

## Measurements

### Cost of an instance

Four nodes, the unmodified test application, 30 s, no later rounds in any run.

| Instances per node | Pace | Interval, mean | Start to decision, mean / p99 | CPU per node | Memory, all nodes |
| --- | --- | --- | --- | --- | --- |
| 1 | 200 ms | 208.5 ms | 36.1 / 80.7 ms | 0.188 cores | 32 MiB |
| 2 | 200 ms | 207.5 ms | 44.5 / 120.3 ms | 0.370 cores | 45 MiB |
| 4 | 200 ms | 227.4 ms | 104.0 / 204.7 ms | 0.733 cores | 72 MiB |
| 1 | 1 s | 1,020.9 ms | 33.5 / 73.2 ms | 0.037 cores | 28 MiB |

CPU follows the number of heights decided: about 37 ms of CPU per node for
each height. With four instances per node the sixteen engines used 2.9 of the
laptop's 4 cores and the interval stretched; that is this machine's limit. An
instance paced at 1 s costs a fifth of one paced at 200 ms.

### One shard stops

Four nodes, two shards. In the middle phase two of the four voters of shard 1
are stopped, so shard 1 cannot decide.

| Settlement pace asked | Settlement interval | Shard 0 interval: before / shard 1 stopped / back | Shard 0, decided to executed, mean | Shard 1 decides again after | Rounds, market batches compared |
| --- | --- | --- | --- | --- | --- |
| 200 ms | 215 ms | 214.7 / 214.9 / 215.0 ms | 54.1 / 33.0 / 34.2 ms | 2.97 s | 316, 2,104 |
| 100 ms | 135 to 138 ms | 234.6 / 235.1 / 234.7 ms | 0.0 ms | 2.96 s | 391, 1,508 |
| 50 ms | 97 to 102 ms | 237.0 / 239.3 / 241.1 ms | 0.0 ms | 3.39 s | 529, 1,468 |

Shard 1 decided nothing while stopped. Shard 0 kept its pace. Every node had
the same root after every round and the same result for every market batch. No
account was overdrawn.

A first version of the grant rule failed this scenario once the settlement ran
faster than the shards: with the settlement asked for 100 ms accounts were
overdrawn, and at 50 ms 473 of 501 rounds had different roots on different
nodes. The cause and the fix are point 3 of "Decision".

### Four more nodes, then a second shard

Four nodes run one shard. Four more start as followers. Then the table is
changed by commands, each decided by a settlement round: the new nodes become
voters; the shard is split in two, four markets each; the voters are changed in
four steps (8 and 8, then 6 and 8, 6 and 6, 4 and 6, 4 and 4) until nodes 0 to
3 vote in shard 0 and nodes 4 to 7 in shard 1. Orders flow the whole time. The
settlement is asked for 100 ms.

| | New voters in one step | New voters one at a time |
| --- | --- | --- |
| Commands decided | 6 of 6 | 9 of 9 |
| A new node first within 300 ms of the voters | 2.26 to 2.36 s after its start | 2.23 to 2.32 s |
| A new node ready | 3.20 to 3.21 s | 3.08 to 3.28 s |
| Last command decided | 20.1 s | 30.9 s |
| Longest interval from 1 s before a command to 6 s after it: settlement, shards | 310 ms, 357 ms | 257 ms, 342 ms |
| Gap between two micro-batches of a market, from the join on: mean, longest | 248 to 251 ms, 325 ms | 251 ms, 342 ms (325 to 348 ms in three more runs) |
| Gap for a moved market at the hand-over | 153 ms | 21 to 70 ms in four runs |
| Rounds, market batches compared on 8 nodes | 446, 1,944 | 515, 2,272 |
| Differences, overdrawn accounts, broken market histories | none | none |

Before the join the shard interval was 216 to 218 ms and the settlement's 120
to 122 ms. At the end, with 8 nodes and 24 engines using 4.7 cores' worth of
CPU on a machine with 4 cores and 8 threads, the shard intervals were 250 to
273 ms and the settlement's 134 to 141 ms. The longer intervals come with that
load. Near a command the longest interval was 310 ms for the settlement, once,
when four nodes became voters in one step; with no command near, at the end,
the longest were 258 ms for the settlement and 325 ms for a shard.

A market that moves does not wait at the hand-over: its gap there is shorter
than an ordinary gap, because the new shard proposes the take-over micro-batch
as soon as the old shard has executed its last one, without waiting for its
own pace.

**A new node never ready.** Only two of the four new nodes are started. In 40 s
no command was decided and the shard ran on: 167 micro-batches, interval 239 ms
(the two followers add load). The two followers applied each round 2.0 and
2.6 ms after node 0 on average (p99 14.0 and 16.6 ms) over 281 rounds, with the
same roots.

**Cost of following.** Starting the two followers raised CPU from 2.11 to 3.73
cores: 0.81 cores for each node added, against 0.53 per voter before. The
figure includes what the four voters spend on two more peers. Following one
shard and the settlement is not cheaper than voting in them.

### A node that is behind stays behind when every node waits

The first version of the spike paced the instances with Malachite's
`target_time`: after a decision every node waits until the target time has
passed, unless the decision came through sync (`core-consensus`,
`handle/decide.rs`). A follower that is behind decides each height from
messages it already holds, and then waits out the same target. It moved at
one round per 123 ms while the voters moved at one per 108 ms, and stayed 4.3
to 4.4 s behind on average (up to 5.2 s). Making four such nodes voters in one
step stopped an instance until two of them reached the voters: 3.4 s in one
run, 3.8 s in another, and one market gap of 5.7 s.

With the pace set by the proposer alone, the same nodes are within 300 ms of
the voters 2.3 s after they start, and the same step causes no pause (table
above).

### A voter stops during the change

As "one at a time", and node 2 is stopped for good at the moment the split is
decided, 17.7 s after the join.

- All 9 commands were decided, the last 55.7 s after the join. The seven nodes
  left agreed on 450 rounds and 2,196 market batches. No market history was
  broken and no account overdrawn.
- Each time node 2's turn to propose came, that instance decided nothing for
  2.1 to 2.3 s: 1 s waiting for the proposal and 1 s waiting for precommits.
- At the end, shard 0 has node 2 among its four voters: interval 578 ms on
  average, 2.1 s every fourth micro-batch. Shard 1 does not have node 2: its
  interval was 273 ms, but its micro-batches waited 1.1 s on average (up to
  2.5 s) for the settlement, where node 2 is still one of eight voters. 65
  micro-batches were proposed empty because execution was behind.
- The hand-over fell inside one of these pauses in this run: 1,054 ms.

## Decision

1. **Settlement rounds.** One more consensus instance, run by every validator
   of the active set, orders rounds. A round lists the shards that have one
   more micro-batch settled and carries at most one change of the table. Every
   node applies the results of a round in shard order. This is the rule the
   architecture document lacked: nodes agree on which results are applied when.
2. **Lock-step.** A shard executes micro-batch `h` only after the round that
   settled its micro-batch `h - 1` is applied. A grant therefore covers exactly
   one micro-batch.
3. **Grants.** A round sets again the grants of the shards it settles, and of a
   shard it creates. The grant of every other shard stays reserved in full, as
   it was last set. This replaces the rule of PL57, which splits all that is
   free at every micro-batch: when shards are out of step, that hands the same
   money to two shards. Reserving only what is left of a grant is also wrong:
   money spent in a micro-batch not yet settled is granted again, and the
   result depends on whether a node has executed that micro-batch already.
   Both failures are unit tests of the spike.
4. **The proposer sets the pace.** It proposes a fixed time after the previous
   proposal, which is what a leader collecting orders for a micro-batch does.
   `target_time` is not used.
5. **Changes of the table take effect after a lead**, 10 heights in the spike,
   so that every node, also one catching up, knows the validator set of a
   height before it needs it. A shard therefore never runs more than the lead
   ahead of the settlement.
6. **Follow first, vote later; ready means at the voters' latest round.** A
   node that is still catching up is not ready, however correct its roots are.
   New voters are added one at a time, as agreed (at most a third per step).
   Four at once worked here, but from that step on the instance needs two of
   the four new nodes for every decision.
7. **Split in place.** A new shard starts with the voters of the shard it is
   split from, and takes over its markets as soon as the old shard has
   executed its last micro-batch with them. (Changed on 2026-12-10: once
   that micro-batch is settled, not only executed. See "What a review of
   the code found".)
8. **Split threshold (approved on 2026-12-10).** A shard has at least 4
   voters on the testnet, so the second shard is added at 8 validators. Every
   validator follows every shard while shards are few. Following was not
   cheaper than voting here; an instance costs a node 0.19 cores at 200 ms on
   this laptop.
9. **The settlement runs at half the shards' pace or faster.** At 100 ms for
   200 ms shards a decided micro-batch does not wait for its round; at 200 ms
   it waits 33 to 54 ms.
10. **An empty shard is paced slower.** Its cost falls in proportion.

## Open points

- **A validator that is down** costs every instance it votes in one pause each
  time its turn to propose comes, and through the settlement it delays
  execution in every shard. The timeouts must be set for a 200 ms pace, and
  the choice of proposer may have to skip a node that does not answer.
  M2-NODE-05.
- **A proposer that proposes early.** With `target_time` every node holds a
  height back until the target has passed. With the pace set by the proposer,
  a faulty proposer can propose before its time and the others vote at once.
  A voter that is at the latest round should hold its vote on a proposal that
  comes before the pace; a node that is catching up must not wait. Not run in
  the spike. M2-NODE-05.
- **A stopped shard keeps its grants.** While shard 1 was stopped, its share of
  every balance stayed reserved. That is what makes the rule safe; it also
  locks collateral for as long as the shard is down. When and how such a grant
  is taken back is not designed. M1-ENG-28.
- **Shares.** The spike gives each shard an equal share of the balance. PL57
  weighs shards by the account's recent trading. The reservation rule does not
  depend on how shares are chosen, but weighted shares were not run. M1-ENG-28.
- **A voter does not check a proposed round** in the spike. A real node must
  reject a round that settles a micro-batch the shard did not certify. The
  format of a round, and who signs the batch header when committees differ,
  belong to M0-ENG-02.
- **Readiness and the voters' latest round** are shared in memory in the
  spike. They have to be messages: a signed readiness statement, and the round
  number peers already announce.
- **Catching up from a snapshot** was not run. A new node here replays about
  20 s of history.
- **One laptop, loopback, a toy state.** Sixteen validators, several regions
  and the real engine were not measured. Adding a shard while the exchange
  runs must be tested on real servers before mainnet, with the five scenarios
  of the plan.
- **Restart in the middle of a change.** The stopped node of the last scenario
  never comes back. In "One shard stops" the consensus engines of two voters
  were restarted, outside any change; their state stayed in memory. A node
  restarted from disk was not run.

## Review on 2026-12-10

Points 3 and 4 were each given to an independent reviewer whose task was to
break them. Both read the spike and Malachite at the pinned commit; the first
also ran tests on a copy of the ledger. This section records what they found
and what was checked again afterwards. Neither point is put forward for
approval as written.

### Point 3, grants

What held: the reservation rule itself. A fuzz of 200 random schedules (50,000
rounds: random masks, stops, new shards, a second node that executes earlier
or later) found no overdrawn account and no difference between nodes. Put
back in, both wrong rules are caught.

What does not hold as written:

1. **A grant has no maximum age, and is safe only in the toy.** The rule
   assumes that nothing but a debit within a grant lowers a balance. A real
   margin engine also lowers it by losses at the mark price, funding, fees,
   liquidation and withdrawals. A shard that is slow, or back after a stop,
   then spends a grant set before the balance fell. This was shown on an
   extension of the ledger. At rest nothing is left ungranted, so a
   withdrawal has no source either.
2. **A shard that lost its quorum cannot be repaired.** A change of a shard's
   voters, and the hand-over of markets, take effect at a height of that
   shard (point 5). A shard that is stuck never reaches that height: its
   markets stay stopped and its grants stay reserved. Needed: a command of
   the settlement that resets a shard at its last settled micro-batch with
   new voters, makes void what was decided above it, and returns its grants.
3. **Equal standing shares lock more than "its share".** With four shards and
   one stopped, an account that spent its shares in the other three is left
   with exactly the stopped shard's grant, and an order of 1 is rejected in
   every shard. A shard paced slower (point 10) holds every account's grant
   for its whole interval, so point 10 holds only for a shard that holds no
   grants. An order above the balance divided by the number of shards is
   never accepted.
4. **The mask decides the fate of orders already ordered.** Whether shard 1 is
   settled in the same round as shard 0 or a round later changes shard 0's
   next grant, and so whether an order in its next micro-batch, which the
   proposer of the round can see, is accepted.
5. **The settlement is the clock of every shard.** Under lock-step no shard
   runs faster than the settlement, and a validator that is behind on one
   shard holds back the others. Sixteen validators in several regions will
   not decide a round in 100 ms.
6. **Cost.** The ledger sets grants in a loop over all accounts: 13 ms per
   round per million accounts on the laptop. Grants depend on which shards
   were settled when, so they belong in snapshots and under the root.
7. **A round is not checked** (already an open point), and that is worse than
   recorded: one wrong bit stops every node, and a settled debit is not
   checked against the grant it was made on.
8. **A shard may read the account part only as of the round that settled its
   previous micro-batch.** If matching reads anything newer, such as a
   liquidation flag, nodes that executed before and after a round differ.

Evidence that was weaker than this record said, and what was done about it:

- The root did not cover balances or grants. It does now, and every account
  is checked after every round. The seven scenarios were run again with it:
  every node had the same root in every round (312, 511 and 760 rounds in
  "One shard stops"; 495, 559, 442 and 514 in the four variants of the
  second scenario), and no account held more grants than its balance. In
  the four runs of the second scenario, made back to back while the laptop
  was slowed (processor at 1.5 GHz, a synchronous write of 13 ms against
  1 ms), the new nodes needed 18 to 19 s to come within 300 ms of the
  voters, not 2.3 s. Three more runs of the same build, one at a time, gave
  2.2 to 2.4 s, one of them on four of the eight hardware threads. How fast
  a node catches up therefore depends on the machine, most likely on how
  long the consensus log takes to write, and has to be measured on the
  servers.
- No unit test caught the rule of PL57, although point 3 said both failures
  were unit tests. One was added. Both wrong rules now fail the tests.
- A shard could execute before the round that creates it was applied. The
  node hid this; the ledger now refuses.
- "Two voters restarted" in "One shard stops" restarted the consensus engines
  of one instance. The state stayed in memory: a node restarted from disk
  was not run.

Two replacements for the standing equal shares are on the table. Neither has
run in the spike:

- **Grants that follow demand, with a maximum age.** A shard holds what the
  account just used there; the rest sits with the shard where the account
  trades, or stays unassigned. A shard not settled for a number of rounds is
  suspended: its grants return and its unsettled micro-batch is executed
  again after it resumes. A model outside the repository (200 accounts, 60
  random schedules of 2,000 rounds, 1,095 suspensions) found no overdrawn
  account and no difference between nodes. What is left for the user is a
  delay: one to three rounds for an order that needs collateral held by
  another shard, and the maximum age when that shard has stopped.
- **A reservation per micro-batch, made by the settlement.** A round reserves,
  for each account with orders in a decided micro-batch, what those orders
  need; the micro-batch executes after that round. Nothing stands with a
  shard that has nothing to execute, and free collateral can be used in any
  shard. The price is up to one settlement round on every order. The first
  reviewer recommends this one.

### Point 4, the proposer sets the pace

What held: the diagnosis. Malachite measures the wait from when this node
started the height, so the wait of a node that is behind never shrinks; only
a decision that comes through sync skips it. Upstream has not changed this
(0.9.0, and the pinned commit is the head of `main`).

What does not hold as written:

1. **The first version used `target_time` in a way upstream advises against.**
   The target is a value the application gives for each height. The test
   application gives the same value on every node, followers included. A
   maintainer, in the review of the change that added it: "If we are lagging
   behind, we should not pass a target time" (circlefin/malachite, pull
   request 1447). That arm, a target only on voters that are in step, was not
   run.
2. **No honest node enforces the pace.** Every voter follows a proposer that
   proposes at once, or just before the propose timeout, and each node holds
   its own pace value. The early case was already an open point.
3. **The wait is in "get value", which blocks.** Malachite's connector waits
   for that answer before it passes anything else to the application: for up
   to one pace the application sees no decision, no proposal part and no
   synced value. The answer to `Finalized`, which starts the next height, is
   awaited without blocking.
4. **A voter that is behind waits one pace on each of its own turns.** The
   engine asks any active validator whose turn it is for a value, also at
   heights the network decided long ago, and the anchor used here (when this
   node voted or decided the previous height) is then "just now". No run
   covered it: followers are never asked, and the voters restarted in "One
   shard stops" had nothing to catch up.
5. **The propose timeout must now be longer than the pace.** The 1 s pace of
   point 10 was measured with `target_time` and the unmodified application.
   With the proposer pacing at 1 s and a propose timeout of 1 s, heights
   would go to a second round.
6. **The interval is the pace plus one proposal hop**: about 215 ms where 200
   was asked, against about 208 ms under `target_time`. Across regions the
   hop is tens of milliseconds and differs per pair of validators.
7. **Two side effects.** A zero target drops precommits that arrive after two
   thirds, which upstream collects for uptime figures. And the catch-up
   figures rest on two settings that are not defaults: a buffer of 100 future
   heights (default 10) and a status message every second (default 10 s).

Proposed instead, not run: keep the policy (a node that is behind does not
wait, and the pace belongs to the application) and change the mechanism. Each
node that is in step holds the start of the next height, by delaying its
answer to `Finalized`, until the pace has passed since the previous proposal
reached it. A follower, or a node with no fresh anchor, does not hold. "Get
value" is answered at once. The voters that hold are a floor that a proposer
cannot undercut, and the propose timeout no longer has to cover the pace.

### What a second round of the spike has to show

- Collateral: both replacements above, with a maximum age and the command
  that resets a shard, measured for delay per order, for what a stopped
  shard holds and for how long, and with rounds that voters check.
- Pace: the hold at the start of a height against a target given only to
  voters in step; a voter restarted under load; a proposer that is early,
  late or set to another pace; a shard that changes to a slower pace.
- Both with the root that covers the account part.

## Second round, 2026-12-10

The second round ran what "What a second round of the spike has to show"
asked for, on the same laptop, and one thing more: the same orders in one
shard, as a baseline. Safety was looked at first and speed second.

Every scenario was run twice with the rules as they are now, 45 runs in
each pass. Every run ended with the same root on all nodes after every
round, no rule of the ledger broken and no market history broken. Figures
are the range over the passes. Between two runs of the same binary a shard
decided every 214 ms or every 227 ms, and the delays moved with it, so a
figure here is good to about a tenth. The wait from decided to executed
with standing grants is good only to a factor of two: it depends on where
the rounds of the settlement fall between the micro-batches of a shard.

### What was added to the spike

- **Three ways to share collateral, and one shard that needs none.**
  `equal` is point 3 as written. `demand`: a shard holds twice what the
  account tried to spend there in its last micro-batch, the shard the account
  last asked the most in holds the rest, and what could not be given waits in
  a queue, oldest first. `reserve`: no shard holds anything between
  micro-batches; a round reserves, order by order, for the next decided
  micro-batch of a shard, from what the account has less all reservations,
  and what is not spent returns when the micro-batch is settled. `single`:
  one shard, no settlement, an order is checked against the balance.
- **A maximum age.** What a shard holds returns to the accounts when the
  shard was not settled for 25 rounds. An execution not settled by then is
  void: the books go back, and the micro-batch is executed again once the
  shard holds collateral again.
- **A reset.** A command of the settlement starts a shard again after its
  last settled micro-batch, with new voters, as a new consensus instance.
- **Voters check a round** before they vote for it: its bits against the
  state after the previous round, its command against the script, and that
  the micro-batches it names were decided.
- **Money moves in rounds.** Every round brings a deposit and every other
  round a withdrawal. A withdrawal is paid from what no shard holds.
- **Probes.** Eight scripted orders of 1 to 95% of an account's balance,
  brought in again in every micro-batch until accepted once.
- **The root covers the account part**: balances, what is owed to
  withdrawals, what each shard holds and has left, what was asked for and
  since when, the home shard, and the counters of each shard.

The ledger has 17 tests and the node 4. Three nodes that execute at
different moments were driven through random schedules (24 seeds of 1,000
rounds for each of five configurations: stops, resets, a shard that joins,
voids, withdrawals): no difference between the nodes and no rule broken.
Thirteen ways of breaking a rule on purpose were put into the ledger; each
one is noticed.

### One shard against two, same orders

2,000 orders a second in all, 4 nodes, 200 ms micro-batches, settlement at
200 ms. `halt 20 200` and `single 12`; figures of node 0 before the stop.

| | 1 shard | 2 shards, `equal` | 2 shards, `demand` | 2 shards, `reserve` |
|---|---|---|---|---|
| Consensus instances on a node | 1 | 3 | 3 | 3 |
| CPU, cores per node | 0.17 to 0.19 | 0.43 to 0.47 | 0.39 to 0.49 | 0.37 to 0.53 |
| Decided to executed, mean ms, shard 0 | 0.3 | 87 to 153 | 39 to 79 | 273 to 366 |
| the same, shard 1 | - | 38 to 74 | 0.1 | 242 to 296 |
| Decided to settled, mean ms, shard 0 | 0.3 | 301 to 380 | 252 to 306 | 487 to 591 |
| Orders rejected | 6.5% | 6.3 to 6.4% | 37.7% | 6.4 to 6.5% |
| of which the balance covered them (whole run) | none | 1,669 to 1,765 | 27,081 to 27,287 | none |

With `reserve` the wait from decided to executed follows the pace of the
settlement, and at 200 ms a shard needs a round for each of its
micro-batches, so nothing is spare. Three runs for each faster pace:

| Settlement asked for | It ran at | Decided to executed, mean | p99 | CPU, cores per node |
|---|---|---|---|---|
| 200 ms | 214 to 226 ms | 242 to 366 ms | 258 to 393 ms | 0.37 to 0.53 |
| 100 ms | 114 to 133 ms | 73 to 127 ms | 136 to 218 ms | 0.52 to 0.58 |
| 50 ms | 59 to 94 ms | 36 to 116 ms | 75 to 174 ms | 0.38 to 0.58 |

The settlement did not reach 50 ms in any run, with twelve instances in one
process on four cores. Asked for 50 ms, the same binary ran it at 59 ms in
one run and at 91 and 94 ms in two others; why was not found.

### What an order waits, and what a stopped shard holds

`halt 20 200`: two of the four voters of shard 1 are stopped for 20 s. Time
from when a probe was sent to when node 0 executed the micro-batch that
accepted it; one shard for comparison. A probe waits up to one micro-batch
before it is ordered at all, which is in every figure.

| Probe | 1 shard | `equal` | `demand` | `reserve` |
|---|---|---|---|---|
| 30% of the balance, all running | 199 to 204 ms | 306 to 419 ms | 128 to 291 ms | 315 to 426 ms |
| 80%, account known in the other shard, all running | 199 to 204 ms | never | 353 to 518 ms | 315 to 426 ms |
| 80% in shard 0, just after shard 1 stopped | 169 to 189 ms | never | 5.4 to 5.6 s | 339 to 639 ms |
| 80% in shard 0, 10 s into the stop | 118 to 231 ms | never | 174 to 228 ms | 433 to 472 ms |
| 80% in shard 1, 10 s after it was back | - | never | 517 to 605 ms | 408 to 634 ms |
| 95% in shard 0, account whose home was shard 1 | 118 to 231 ms | never | 388 to 517 ms | 388 to 429 ms |

| | `equal` | `demand` | `reserve` |
|---|---|---|---|
| Share of all balances shard 1 held when it stopped | 50% | 22% | 0.0% |
| Held for | the whole stop | 5.4 to 5.6 s (25 rounds) | - |
| Withdrawals: mean and longest wait, rounds | 1.3 to 1.9 and 82 to 98 | 0.3 to 0.4 and 18 to 20 | 0 and 0 |

Two variants did not change the picture. `equal` with a maximum age of 25
rounds gives the half of the stopped shard back after 5.6 s; an order above
half the balance is still never accepted while both shards run. `demand`
with the home shard capped at 70% of a balance still rejected 37.5% of
orders.

### Pace

`pace 10 200 mode=reserve`: 10 s steady, node 3 stopped for 8 s, node 3
back for 10 s. Four ways to keep the pace, each run with all nodes honest
and with node 1 misbehaving in one of four ways. Mean interval between
decisions of shard 0 on node 0 in the steady span, where 200 ms was asked;
the two figures are the two passes.

| Mean interval, ms | `proposer` | `arrival` | `target` | `floor` |
|---|---|---|---|---|
| All nodes honest | 227, 214 | 215, 215 | 183, 200 | 201, 201 |
| Node 1 never waits (`early=1`) | 173, 171 | 168, 172 | 138, 137 | 201, 201 |
| Node 1 set to half the pace (`odd=1:50`) | 190, 190 | 190, 189 | 134, 136 | 201, 201 |
| Node 1 set to one and a half times the pace (`odd=1:150`) | 239, 240 | 239, 239 | 173, 171 | 201, 202 |
| Node 1 proposes 100 ms late (`late=1:100`) | 241, 239 | 239, 239 | 179, 182 | 201, 201 |
| Node 3 in step again after its restart, s | 1.1 to 2.7 | 0.4 to 2.1 | 0.4 to 1.1 | 0.4 to 1.9 |
| Shard 1 changed to 400 ms: shard 1 / shard 0 | 419 / 216 | 418 / 215 | 339 to 363 / 148 to 205 | 400 / 200 |

- **`proposer`** is point 4 as written. Whatever one node does on its turn,
  the others follow: one early node of four takes 40 to 55 ms off the mean
  interval.
- **`arrival`** is what the review proposed: every node holds the start of a
  height until the pace has passed since the previous proposal reached it.
  The review claimed that the nodes that hold are a floor a proposer cannot
  undercut. They are not: the anchor is the arrival of a proposal, and the
  proposer chooses when that is. An early proposal is voted on in time, but
  it moves the anchor of the next height forward, and that height comes at
  once. The figures are those of `proposer` in every row.
- **`target`** is Malachite's `target_time` given only by a node that is in
  step, as upstream advises. In step was taken to mean that the proposal of
  the previous height reached the node no more than 50 ms before the node
  started that height; with 0 ms the interval was 140 and 156 ms. It does
  not keep the pace even when every node is honest. A node that judges
  itself late gives no target for one height and so starts the next height
  a whole pace early; the next time it proposes, the others judge themselves
  late. A quarter to a half of the heights had no target.
- **`floor`** was added after the three above failed. Every node holds the
  start of a height until the pace has passed since it started the previous
  one itself, a moment no other node can move. It stops waiting when the
  messages of more nodes than can be faulty show them at the next height or
  later: then this node is the late one, and it joins them without jumping
  ahead of them. The mean was 201 or 202 ms in all ten runs. Single
  intervals reached 320 to 410 ms with a node at one and a half times the
  pace or a late proposer, and 730 to 760 ms once after the restart of
  node 3 when node 1 was set to half the pace; the mean did not move.

In every arm, while node 3 was away the heights where it was the proposer
took 2.1 to 2.4 s: the propose timeout of 1 s and the default 1 s timeouts
after it. In 7 of the 42 runs one such height took 4.0 to 4.2 s. That is
the first open point, unchanged.

### An execution that is not settled becomes void

`stall 12 200`: shard 1 keeps its committee, but for 12 s no round settles
it, as if the results of its micro-batches did not reach the settlement.

With a maximum age (`demand`, `reserve`, and `equal` with `age=25`) the
execution that was waiting was void after 25 rounds (5.3 to 5.7 s), on all four
nodes alike, was done again, and was void once more 25 rounds later. When
rounds settled the shard again it went on from there. Without a maximum age
(`equal` as written) nothing is void and the shard holds its half for the
whole time.

So an order that a shard has executed is not final until the round that
settles it is applied. Until then it can be undone, and the order is then
matched again later, possibly with another result. A settled result was
never undone in any run.

The first run of this scenario found a fault in a rule of the first round.
Proposers held orders back while execution was behind, but the shard went
on deciding empty micro-batches. A round settles one micro-batch of a shard,
so the backlog never drained: in the 12 s after the stall shard 1 accepted
139 to 371 orders where 10,400 is normal. The rule is now that a node does
not start a height of a shard that is more than two micro-batches ahead of
what it has executed. With it, in the 12 s after settling resumed, the shard
accepted 9,461 to 9,658 orders under `reserve` and 9,861 to 10,226 under
`equal`, and no empty micro-batch was proposed. Under `demand` it accepted
6,032 to 6,054: the shard comes back with small grants. An order of 80% of a
balance sent to shard 1 when settling stopped was accepted 12.3 to 12.5 s
later under `demand` and `reserve`, as soon as rounds settled the shard
again, and never under `equal`.

### One faulty proposer

`sabotage 24 200 mode=reserve`: after 6 s node 3 proposes, on each of its
turns, a round that settles a shard that does not exist.

| | Voters do not check | Voters check |
|---|---|---|
| Votes against a round | 0 | 30 to 33 |
| Rounds applied when the run ended | 67 on every node, none after | 99 to 103 on every node |
| Exchange | stopped for good by one round | goes on |
| Interval of the settlement, mean and longest | - | 442 to 451 ms and 1.3 s |
| Interval of a shard, mean and longest | - | 446 to 454 ms and 1.2 s |

Checking turns a halt into a delay. Each bad proposal costs the height one
more round, about a second with Malachite's default timeouts, and through
lock-step every shard waits with the settlement.

### A shard that lost its quorum

`reset 12 200`: nodes 2 and 3 can no longer sign in shard 1. 12 s later the
operators agree to a reset with the two voters that are left.

| | `equal` | `demand` | `reserve` |
|---|---|---|---|
| Reset decided after it was asked for | 0.06 to 0.20 s | 0.21 to 0.24 s | 0.11 to 0.12 s |
| First micro-batch of the new start decided after that | 0.29 to 0.33 s | 0.30 to 0.50 s | 0.36 s |
| First one executed, after the reset was decided | 0.41 to 0.48 s | 0.48 to 0.69 s | 0.46 s |
| Decisions of the old start dropped | 0 | 0 | 0 |
| 80% order in shard 0, sent when quorum was lost, accepted after | 12.1 to 12.2 s | 5.8 to 5.9 s | 0.5 to 0.6 s |

All four nodes applied the reset in the same round and moved to the new
instance; no market history was broken. Nothing was dropped because the
shard had stopped deciding and the settlement had settled everything it had
decided. An order sent to shard 1 when it lost its quorum was ordered 0.3
to 0.5 s after the reset was decided. Under `equal` the reset is also the first
moment at which the half that shard 1 held came back.

### What a review of the code found

After the runs above, a reviewer that had not written the code read it with
one question: how can two nodes end with different state, or an account
spend what it does not have. It ran nothing. It found no way to spend twice
or to overdraw in the ledger. It found two faults in the split, both in
code of the first round that the new rules had made wrong:

- **Markets were handed over too early.** Point 7 let the new shard take
  its markets over once the old shard had executed its last micro-batch with
  them. With a maximum age or a reset that execution can still become void,
  and the books it produced are taken back after the new shard has gone on
  from them. The new shard now waits until that micro-batch is settled.
- **A take-over survived a reset.** The new shard decides the take-over in
  a micro-batch. If the shard was reset before a round settled that
  micro-batch, a node that had seen the decision kept it and a node that had
  not did not. A reset now drops it.

Each has a test in which two nodes are given the same decisions in a
different order, without a consensus engine. With the old rules put back,
under `demand` the two nodes ended with different roots in both tests, and
under `reserve` both nodes ended with the history of a moved market broken.
With the new rules they agree after every round and no history is broken.

Neither fault had shown in a run, because no scenario split a shard and
then stopped settling it. One was added. `grow full 100 mode=reserve
stall=6` keeps the last micro-batch the old shard matched the moved markets
in from being settled for 6 s, so that its execution is void before the
hand-over. With the old rule the run fails: the markets were taken over
0.1 s into the stall, 52 market batches differed between nodes, and a
market history was broken. With the new rule it passes: the execution was
void once on each of the eight nodes, the markets were taken over 0.1 to
0.4 s after rounds settled the old shard again, and all nodes agree. The
same under `demand` with a stall of 8 s: void twice on every node, taken
over 0.2 s after.

Also changed after the review: a second split, or a split with no room for
another shard, is never due (the spike holds one move of markets); a run now
fails when a node has stopped at a round that breaks a rule, except in the
one scenario that shows it; and `admits`, the check voters reject a round
with, is tested for the rounds it must refuse. Each of the four changes was
taken out again once, and the test for it failed.

Found and not changed, because they are limits of the spike and not of the
rules put forward:

- A node that is behind when a shard is reset needs decisions of the old
  start that its peers no longer serve. See "Open after the second round".
- Under `demand` an ask that can never be given in full stays at the head
  of the queue and keeps the account's other shards waiting.
- What the tests do not cover: the random schedules use fixed markets for
  each shard, so a market that moves is covered only by the two tests
  above; the proposer of the random schedules is always the same node; that
  a probe is accepted exactly once is asserted only with one shard; the
  books enter the root only through the result of a settled micro-batch.
- A voter that has already applied a round votes for whatever is proposed
  as that round, and proposals of a shard are not checked at all. Neither
  can change state here: a decided round is one value, and a take-over
  decided too early waits for the settlement. A real node checks both.

### What is put forward

Points 3 and 4 are withdrawn and point 7 is changed. In their place:

3. **Collateral is reserved at the settlement, micro-batch by micro-batch.**
   No shard holds collateral between micro-batches. A round reserves, order
   by order and in the order of the micro-batch, for the next decided
   micro-batch of a shard, from what the account has less every
   reservation; the shard then matches exactly the orders that were covered,
   and what is not spent returns when the micro-batch is settled. Measured:
   every order the balance covered was accepted, whatever its size and
   whatever the other shard was doing; a stopped shard held under 0.1% of
   the balances; no withdrawal waited. The price is one settlement round of
   delay for every order (on average 36 to 116 ms with the settlement at 59
   to 94 ms, 73 to 127 ms at 114 to 133 ms, 242 to 366 ms at 214 to 226 ms,
   on loopback), and that the settlement does a piece of work for every
   order. With the settlement at the pace of the shards an order waited more
   than a whole round, so the settlement should run at least twice as fast
   as a shard.
   `equal` is not put forward: an order above the balance divided by the
   number of shards is never accepted, and a stopped shard holds its share
   until it is back or reset. `demand` is not put forward: 37.7% of
   orders were rejected in the run where one shard rejected 6.5%, an
   order in a shard that is not the account's home waits one to three
   rounds, and an order that needs what a stopped shard holds waits for the
   maximum age (5.4 to 5.6 s).
3a. **Maximum age.** A reservation that is not settled within a fixed
   number of rounds is returned, and the execution it covered is void. A
   result is final when its round is applied, not before. Clients and the
   access nodes must show it that way.
3b. **Reset.** A command of the settlement starts a shard again after its
   last settled micro-batch with new voters. It needs the operators'
   agreement, which the spike only models as a switch.
3c. **Voters check a round.** A round that breaks a rule gets no vote.
3d. **A shard does not order ahead of its execution** by more than two
   micro-batches.
4. **Every node keeps the pace, from its own clock.** A node holds the
   start of a height until the pace has passed since it started the
   previous one, and stops waiting when more nodes than can be faulty are at
   a later height. The proposer proposes at once. In the spike the hold is
   the application's delayed answer to `Finalized`, and the node learns
   where the others are from the votes and proposals that reach it; in
   Malachite proper that needs either the same information passed to the
   application or a change upstream. `target_time` is not used.
7. **Split in place.** A new shard starts with the voters of the shard it
   is split from. It takes its markets over in the first micro-batch it
   proposes after the old shard's last micro-batch with them is settled,
   and a node executes that micro-batch only then. A take-over that was
   decided and not settled is dropped by a reset. Measured with the new
   rule: the moved markets waited 0.07 to 0.7 s at the hand-over in six of
   eleven runs without a stall. In the other five, all with reservations
   and voters added one at a time, they waited 2.4 to 2.7 s; in the one of them
   that was looked at, the new shard had decided nothing before the
   take-over, because its first height went to a second round. The
   hand-over cannot start before the new shard decides.

### One shard or several

Measured here, for the same orders on the same four nodes: one shard needs
a third to a half of the CPU (0.17 to 0.19 against 0.37 to 0.58 cores per
node), executes a micro-batch 0.3 ms after it is decided where two shards
with reservations need 36 to 366 ms more, rejects no order for a reason other
than the balance, and has none of the rules above: no settlement, no
reservation, no maximum age, no void execution, no reset, no checked
rounds, no hand-over of markets. Every one of those rules is code that can
be wrong. In this round five faults were found in them. One was known from
the review and shown by running it (a round that voters do not check stops
the exchange). Two were found only by running (a floor that does not hold
the pace, a backlog that never drains). Two were found only by reading the
code (the two faults of the split above); no run had shown them, and a run
that shows the first one was written afterwards.

Not measured, and what shards are for: throughput. Matching in several
shards uses several cores; with reservation at the settlement the collateral
check of every order is still done in one place and in order, so it is the
settlement that sets the limit. Neither limit was measured, because the
ledger is a toy. Fault tolerance follows from the committee sizes and was
not run: eight validators in one shard keep deciding with two of them down;
split into two committees of four, either shard stops when two of its four
are down.

Whether the exchange starts with one shard and adds a second one only when
measured load asks for it is a decision of the plan, not of this record.

### Open after the second round

- **Losses, funding and liquidation across shards** are not in the toy.
  With reservation the settlement sees every order of an account in one
  place, which is where a margin check on the whole account would go, but
  that was not built.
- **Throughput of the settlement** when it reserves for every order.
- **A faulty proposer costs about a second per turn** with the default
  timeouts, and through lock-step every shard pays it.
- **A round names a micro-batch by number.** A voter that has not seen the
  shard's decision waits up to 200 ms and then votes against. No vote was
  lost that way in these runs, on loopback. A real round carries the
  shard's certificate.
- **The hold needs to know where the other nodes are.** See point 4.
- **A node that is behind at a reset, or comes back after one.** It needs
  what the old start of the shard decided up to the reset, and under
  reservations also a micro-batch that a round had reserved for and the
  reset dropped. Its peers have stopped the old instance. A real node gets
  both from a snapshot or an archive; not built, not run.
- **A shard that is reset just after it took markets over** is covered by a
  test without consensus, not by a run.
- One laptop, loopback, four nodes: as before.

## Decided on 2026-12-10

By the project owner, after the second round:

- **Shards are not merged.** Confirmed again. When validators leave and
  there are too few for separate committees, the number of shards stays,
  validators vote in more than one shard, and no further shard is split off
  until there are enough again. With two shards, voting in both starts
  below 32 validators; from 32 to 35 the committees stay separate and only
  the splitting of a further shard is barred. Not run.
- **Mainnet splits off a second shard when there are 16 voters and 2
  validators standing by for every shard**: 36 validators for two shards,
  54 for three. The voting committee of a shard stays at 16; those standing
  by follow, check and replace voters. This is the starting value, and the
  DAO can change it. (First decided as 64 validators for two shards, then
  changed the same day.) The testnet keeps its threshold of 8.
  The margin of 2 is thin: with 36 validators, losing 5 leaves fewer than
  the 32 that two separate committees need. A larger set does not make one
  committee of 16 harder to take over; it gives replacements. Computed for
  equal weights and committees drawn at random each epoch, not measured:
  with 36 validators, 7 of them acting together have a chance of 2.1% per
  shard and epoch to hold the 6 seats that stop a shard, and 11 of them
  33%; with 64 validators, 13 of them have 5.7%.
- **Mainnet opens with one shard and the settlement instance running**, so
  that a shard can be added later by a command of the settlement and not by
  a scheduled upgrade. Every order then waits for a settlement round from
  the first day. That delay with one shard was not measured separately.
- **A split is proposed automatically from load.** Approved as a direction:
  the condition (orders per micro-batch over a span, enough validators, the
  nodes of the new shard ready, no other change under way) is computed from
  decided data, the proposer brings in the command, and voters check the
  same condition. Thresholds wait for load figures from real servers. Not
  built.
- **What this laptop could not measure must be tested on servers before
  mainnet**, without exception: committees of 16 and 36 or more validators
  across regions; the delay with one shard and the settlement; throughput of a
  shard and of the settlement with the real engine; the hold of the pace
  with real clocks; faulty and absent proposers with timeouts set for the
  pace; a split whose hand-over is not settled, a reset right after a
  split, a second split; a reset with a real procedure and a node that is
  behind at it; validators below the threshold; losses, funding and
  liquidation across shards; how a void execution is shown; the automatic
  split. The list is kept in the plan, section 6.

- **Points 3 (with 3a to 3d), 4 and 7 as put forward by the second round
  are approved**: collateral is reserved at the settlement for each
  micro-batch and no shard holds a standing allowance; every node keeps
  the pace from its own clock; markets change shard only once the old
  shard's last micro-batch is settled. The first versions of points 3 and
  4 are withdrawn. Tasks M1-ENG-28 and M2-NODE-05 of the plan follow the
  new points.

The risks found in both rounds are listed case by case, with what each does
to the system and to the business, in the project's risk register
(`docs/So rui ro an toan - Nhieu shard.md`, outside this repository).

## Reproduce

```sh
cd spikes/multi-shard
./fetch-malachite.sh
cargo build --release
cargo test --release

for n in 1 2 4; do ./target/release/spike-multi-shard cost $n 30 200; done
./target/release/spike-multi-shard cost 1 30 1000
./target/release/spike-multi-shard halt 20 200
./target/release/spike-multi-shard halt 15 100
./target/release/spike-multi-shard halt 15 50
for v in full stepwise never-ready kill; do
  ./target/release/spike-multi-shard grow $v 100
done
```

The second round. A run fails if two nodes differ, a rule of the ledger or
a market history is broken, or a node stops at a round that breaks a rule.

```sh
B=./target/release/spike-multi-shard
$B single 12
for m in equal demand reserve; do
  $B halt 20 200 mode=$m
  $B stall 12 200 mode=$m
  $B reset 12 200 mode=$m
done
$B halt 20 100 mode=reserve
$B halt 20 50 mode=reserve
$B halt 20 200 mode=equal age=25
$B halt 20 200 mode=demand cap=70
$B halt 20 200 mode=reserve pacing=floor
$B sabotage 24 200 mode=reserve checked=true
$B sabotage 24 200 mode=reserve checked=false   # shows the halt; does not fail
for arm in proposer arrival "target slack=50" floor; do
  for v in slow=400 early=1 odd=1:50 odd=1:150 late=1:100; do
    $B pace 10 200 mode=reserve pacing=$arm $v
  done
done
$B pace 10 200 mode=reserve pacing=target slow=400
$B grow full 100
$B grow never-ready 100
$B grow full 100 mode=demand
$B grow stepwise 100 mode=reserve pacing=floor
$B grow kill 100 mode=reserve
$B grow full 100 mode=reserve stall=6
$B grow full 100 mode=demand stall=8
```
