//! What one node knows and does outside consensus.
//!
//! A node learns the decided values of every instance it runs, in order, and
//! from them alone derives everything else: the table (who votes where, which
//! market is in which shard), the micro-batches it may execute and the rounds
//! it may apply. Two nodes that have seen the same decisions are in the same
//! state, whatever order the decisions of different instances reached them in.
//!
//! A voter checks a proposed round against that state before it votes for it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::ledger::{
    Batch, Ledger, MARKETS, MAX_SHARDS, MarketBatch, Mode, PROBE, PROBES, Rules, Stats, Step,
    Violations, bits, probes,
};
use crate::value;

/// Instance number of the settlement consensus; shards are `0..MAX_SHARDS`.
pub const SETTLE: usize = MAX_SHARDS;
pub const INSTANCES: usize = MAX_SHARDS + 1;
/// A change of table takes effect this many heights after the round that
/// decided it, so that every node knows it before it applies.
pub const LEAD: u64 = 10;
/// Rounds between a change taking effect and the next command.
const COMMAND_GAP: u64 = 15;
/// Rounds a joining node must stay in step before it reports itself ready.
const READY_AFTER: u64 = 10;
/// How many rounds behind the voters a follower may be and still count as in
/// step: it must be deciding from the live messages, not catching up.
const READY_SLACK: u64 = 2;
/// Longest a hook waits for this node to learn what fixes a validator set.
const SET_WAIT: Duration = Duration::from_secs(5);
/// Longest a voter waits to learn what a proposed round refers to. After
/// that it votes against the round.
const CHECK_WAIT: Duration = Duration::from_millis(200);

/// A change of table, decided by a settlement round.
#[derive(Clone, Debug)]
pub enum Command {
    /// These nodes vote in every shard and in the settlement. Proposed only
    /// when each of them has reported itself ready.
    Promote(Vec<usize>),
    /// A new shard is created with the voters of shard 0, and takes these
    /// markets from shard 0.
    Split(Vec<usize>),
    /// These nodes, and no others, vote in this shard.
    Voters(usize, Vec<usize>),
    /// The shard starts again after its last settled micro-batch, with these
    /// voters. What it decided after that micro-batch is dropped. This is
    /// how a shard that lost its quorum is repaired: it cannot decide the
    /// heights a change of voters would have to wait for.
    Reset(usize, Vec<usize>),
}

/// Who keeps an instance at its pace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pacing {
    /// The proposer waits before it proposes. No other node waits.
    Proposer,
    /// Every node holds the start of a height until the pace has passed
    /// since the proposal of the previous height reached it.
    Arrival,
    /// Malachite's target time, given only by a node that is in step: such
    /// a node starts the next height once the pace has passed since it
    /// started this one.
    Target,
    /// Every node holds the start of a height until the pace has passed
    /// since it started the previous one, unless more voters than can be
    /// faulty are at a later height already.
    Floor,
}

impl Pacing {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "proposer" => Some(Self::Proposer),
            "arrival" => Some(Self::Arrival),
            "target" => Some(Self::Target),
            "floor" => Some(Self::Floor),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Proposer => "proposer",
            Self::Arrival => "arrival",
            Self::Target => "target",
            Self::Floor => "floor",
        }
    }
}

/// What a run is made of.
#[derive(Clone)]
pub struct Plan {
    /// Shards at the start; market `m` starts in shard `m % shards`.
    pub shards: usize,
    /// Orders in each market of a micro-batch.
    pub orders: u32,
    /// Commands the settlement proposers bring in, in this order.
    pub script: Vec<Command>,
    /// Nodes that start as followers.
    pub joiners: Vec<usize>,
    /// Voters each instance starts with.
    pub committee: usize,
    pub rules: Rules,
    /// Whether voters check a proposed round before they vote for it.
    pub checked: bool,
    /// A node whose rounds settle a shard that does not exist.
    pub saboteur: Option<usize>,
    pub pacing: Pacing,
    /// A node that never waits for the pace.
    pub early: Option<usize>,
    /// A node set up with another pace: `(node, percent of the pace)`.
    pub odd: Option<(usize, u32)>,
    /// A node that waits this long before each of its proposals:
    /// `(node, milliseconds)`.
    pub late: Option<(usize, u64)>,
    /// `Pacing::Target`: how long before a node started a height the
    /// proposal of that height may have reached it for the node to count as
    /// in step.
    pub slack: Duration,
}

/// What the nodes of a run share outside consensus. Every field stands in
/// for messages a real network would carry.
pub struct Shared {
    /// Latest settlement round a voter has decided: the tip a node would learn
    /// from its peers.
    pub tip: AtomicU64,
    /// Followers that reported themselves ready: signed readiness messages.
    pub ready: Mutex<Vec<usize>>,
    /// Probes users have sent so far.
    pub probes: AtomicU8,
    /// Commands of the script the operators have agreed to so far.
    pub released: AtomicUsize,
    /// Time from one proposal to the next in each instance, in milliseconds.
    /// In the real node the pace is part of the table.
    pub paces: [AtomicU64; INSTANCES],
    /// Whether the saboteur of the plan, if any, acts.
    pub sabotage: AtomicBool,
    /// Shards whose micro-batches no proposer settles, as if their results
    /// did not reach the settlement.
    pub withhold: AtomicU8,
    /// No proposer settles the last micro-batch shard 0 matched the moved
    /// markets in: its result does not reach the settlement, at the moment
    /// of a split where that hurts most.
    pub hold_hand_over: AtomicBool,
}

impl Shared {
    pub fn new(shard: Duration, settle: Duration) -> Self {
        let pace = |instance: usize| {
            let time = if instance == SETTLE { settle } else { shard };
            AtomicU64::new(time.as_millis() as u64)
        };
        Self {
            tip: AtomicU64::new(0),
            ready: Mutex::new(Vec::new()),
            probes: AtomicU8::new(0),
            released: AtomicUsize::new(usize::MAX),
            paces: std::array::from_fn(pace),
            sabotage: AtomicBool::new(false),
            withhold: AtomicU8::new(0),
            hold_hand_over: AtomicBool::new(false),
        }
    }
}

/// Markets on their way from shard 0 to a new shard.
#[derive(Clone)]
struct Move {
    markets: Vec<usize>,
    to: usize,
    /// Shard 0 no longer matches the markets from this height.
    gone_from: u64,
    /// The new shard matches them from this height, once decided.
    taken_at: Option<u64>,
}

/// Who votes in an instance from a height on.
#[derive(Clone)]
struct Seat {
    from: u64,
    /// The start of the shard this belongs to; 0 for the settlement.
    start: usize,
    members: Vec<usize>,
}

/// Who votes where and which market is in which shard, as fixed by the
/// commands decided so far.
#[derive(Clone)]
struct Table {
    /// `(first round, number of shards)`, in order.
    shards: Vec<(u64, usize)>,
    home: [usize; MARKETS],
    /// For each instance, in order. Empty means the validator set the
    /// instance started with.
    voters: [Vec<Seat>; INSTANCES],
    /// For each shard, the height after which each of its starts begins:
    /// 0 for the first one, then the last settled height at each reset.
    bases: [Vec<u64>; MAX_SHARDS],
    /// `(round, shard)` of each reset.
    resets: Vec<(u64, usize)>,
    moved: Option<Move>,
    commands: usize,
    last_command_round: u64,
}

impl Table {
    fn new(shards: usize) -> Self {
        let mut home = [0; MARKETS];
        for (market, shard) in home.iter_mut().enumerate() {
            *shard = market % shards;
        }
        Self {
            shards: vec![(0, shards)],
            home,
            voters: Default::default(),
            bases: std::array::from_fn(|_| vec![0]),
            resets: Vec::new(),
            moved: None,
            commands: 0,
            last_command_round: 0,
        }
    }

    fn shards_now(&self) -> usize {
        self.shards.last().expect("never empty").1
    }

    /// Bit mask of the shards that exist when `round` is applied.
    fn holders(&self, round: u64) -> u8 {
        let count = self
            .shards
            .iter()
            .rev()
            .find(|(from, _)| *from <= round)
            .expect("first entry is round 0")
            .1;
        ((1u16 << count) - 1) as u8
    }

    /// Bit mask of the shards `round` resets.
    fn reset_at(&self, round: u64) -> u8 {
        self.resets
            .iter()
            .filter(|(at, _)| *at == round)
            .fold(0, |mask, (_, shard)| mask | 1 << shard)
    }

    /// Voters of `height` of `instance`, as its start number `start` has
    /// them: an engine of an earlier start does not follow a reset.
    fn voters(&self, instance: usize, start: usize, height: u64) -> Option<Vec<usize>> {
        self.voters[instance]
            .iter()
            .rev()
            .find(|seat| seat.start <= start && seat.from <= height)
            .map(|seat| seat.members.clone())
    }

    fn latest_voters(&self, instance: usize) -> Option<Vec<usize>> {
        self.voters[instance]
            .last()
            .map(|seat| seat.members.clone())
    }

    /// How many times `shard` was started again.
    fn starts(&self, shard: usize) -> usize {
        self.bases[shard].len() - 1
    }

    /// Markets that micro-batch `height` of `shard` matches.
    fn markets(&self, shard: usize, height: u64) -> Vec<usize> {
        (0..MARKETS)
            .filter(|&market| match &self.moved {
                Some(moved) if moved.markets.contains(&market) => {
                    if shard == moved.to {
                        moved.taken_at.is_some_and(|taken| height >= taken)
                    } else {
                        shard == self.home[market] && height < moved.gone_from
                    }
                }
                _ => self.home[market] == shard,
            })
            .collect()
    }

    /// Micro-batch of shard 0 that must be settled before micro-batch
    /// `height` of `shard` is executed: the last one shard 0 matched the
    /// moved markets in.
    fn gate(&self, shard: usize, height: u64) -> Option<u64> {
        let moved = self.moved.as_ref()?;
        (shard == moved.to && moved.taken_at == Some(height)).then(|| moved.gone_from - 1)
    }

    fn apply(&mut self, command: &Command, round: u64, included: &[u64; MAX_SHARDS]) {
        let seat = |from: u64, start: usize, members: &[usize]| Seat {
            from,
            start,
            members: members.to_vec(),
        };
        match command {
            Command::Promote(members) => {
                self.voters[SETTLE].push(seat(round + LEAD, 0, members));
                for shard in 0..self.shards_now() {
                    let start = self.starts(shard);
                    self.voters[shard].push(seat(included[shard] + LEAD, start, members));
                }
            }
            Command::Split(markets) => {
                let to = self.shards_now();
                if let Some(members) = self.latest_voters(0) {
                    self.voters[to].push(seat(0, 0, &members));
                }
                self.shards.push((round, to + 1));
                self.moved = Some(Move {
                    markets: markets.clone(),
                    to,
                    gone_from: included[0] + LEAD,
                    taken_at: None,
                });
            }
            Command::Voters(shard, members) => {
                let start = self.starts(*shard);
                self.voters[*shard].push(seat(included[*shard] + LEAD, start, members));
            }
            Command::Reset(shard, members) => {
                // The new voters are in charge from the first height after
                // the last settled one. Nothing has to be decided first.
                self.bases[*shard].push(included[*shard]);
                // A take-over of markets that the shard decided after that
                // micro-batch is dropped with the rest: some nodes have seen
                // that decision and some have not.
                if let Some(moved) = self.moved.as_mut()
                    && moved.to == *shard
                    && moved.taken_at.is_some_and(|taken| taken > included[*shard])
                {
                    moved.taken_at = None;
                }
                let start = self.starts(*shard);
                self.voters[*shard].push(seat(included[*shard] + 1, start, members));
                self.resets.push((round, *shard));
            }
        }
        self.commands += 1;
        self.last_command_round = round;
    }
}

/// What a node recorded during a run, for the checks and the figures.
#[derive(Clone, Default)]
pub struct Journal {
    pub batches: Vec<(Instant, MarketBatch)>,
    /// `(when applied, round, root after it)`. With a single shard a round
    /// is a micro-batch.
    pub rounds: Vec<(Instant, u64, u64)>,
    /// `(when, instance, height)`.
    pub decided: Vec<(Instant, usize, u64)>,
    /// `(when, shard, height)`.
    pub executed: Vec<(Instant, usize, u64)>,
    /// `(when decided, round, position in the script)`.
    pub commands: Vec<(Instant, u64, usize)>,
    /// When the new shard's take-over micro-batch was decided, and its height.
    pub taken: Option<(Instant, u64)>,
    pub ready_at: Option<Instant>,
    /// `(when, instance)` of each proposal or vote this node sent.
    pub published: Vec<(Instant, usize)>,
    /// Micro-batches proposed empty because execution was behind.
    pub held_back: u64,
    /// Rounds proposed empty because this node had not applied the previous
    /// one.
    pub stale_rounds: u64,
    /// `(instance, height, how long, gave up)` of each wait of more than
    /// 20 ms for what fixes a validator set.
    pub set_waits: Vec<(usize, u64, Duration, bool)>,
    /// `(when applied, round, what each shard holds, all balances)`.
    pub held: Vec<(Instant, u64, [u64; MAX_SHARDS], u64)>,
    /// `(when, shard, height)` of each execution that became void.
    pub voided: Vec<(Instant, usize, u64)>,
    /// `(when, round, shards)` whose hold a round took back, and resumed.
    pub taken_back: Vec<(Instant, u64, u8)>,
    pub resumed: Vec<(Instant, u64, u8)>,
    /// For each probe: when this node first saw it decided, and when it
    /// executed the micro-batch `(shard, height)` that accepted it.
    pub probe_first: [Option<Instant>; PROBES],
    pub probe_hit: [Option<(Instant, usize, u64)>; PROBES],
    /// Proposed rounds this node voted against: because they break a rule,
    /// and because it could not tell in time.
    pub refused: u64,
    pub unsure: u64,
    /// The decided round this node could not apply: it breaks a rule.
    pub stuck_at: Option<u64>,
    /// Times this node held the start of a height, and for how long in all.
    pub holds: u64,
    pub held_for: Duration,
    /// Heights for which this node gave Malachite a target time, and heights
    /// for which it gave none because it was not in step.
    pub targets_given: u64,
    pub targets_withheld: u64,
    /// `(when, instance)` of each round after the first one of a height.
    pub later_rounds: Vec<(Instant, usize)>,
    /// `(when applied, shard, height)` of each micro-batch a round settled.
    pub settled: Vec<(Instant, usize, u64)>,
    /// `(when, shard, decisions dropped)` of each reset.
    pub dropped: Vec<(Instant, usize, u64)>,
    /// Times the execution that had accepted a probe became void.
    pub probe_voids: [u32; PROBES],
}

pub struct Report {
    pub journal: Journal,
    pub violations: Violations,
    pub stats: Stats,
    pub balances: u64,
    /// What the shards hold, summed over all accounts.
    pub held: u64,
    pub applied: u64,
}

/// The micro-batches one start of a shard decided; the first is `base + 1`.
#[derive(Default)]
struct Chain {
    base: u64,
    values: Vec<u64>,
}

struct Inner {
    table: Table,
    /// Decided rounds; index 0 is round 1.
    rounds: Vec<u64>,
    /// What each shard decided, one chain for each time it was started.
    chains: [Vec<Chain>; MAX_SHARDS],
    /// Resets applied to each shard: the chain its micro-batches are read
    /// from. The table may know of a later reset already.
    epoch: [usize; MAX_SHARDS],
    /// Micro-batches of each shard that decided rounds have included.
    included: [u64; MAX_SHARDS],
    /// Rounds applied.
    applied: u64,
    /// A decided round broke the rules: nothing more is applied.
    stuck: bool,
    /// The first decided round with a command that was not the next one.
    poisoned: Option<u64>,
    ledger: Ledger,
    /// By `(instance, epoch, height, round)`.
    proposed: HashMap<(usize, usize, u64, i64), u64>,
    /// `(epoch, height, when)`: the latest height of each instance at which
    /// this node sent a message, and when it first did: close to when that
    /// height was proposed.
    voted: [Option<(usize, u64, Instant)>; INSTANCES],
    /// When this node took in the latest decision of each instance.
    decided_at: [Option<Instant>; INSTANCES],
    in_step: u64,
    ready: bool,
    journal: Journal,
}

impl Inner {
    /// Whether micro-batch `height` of `shard` can be the one that takes over
    /// the markets on their way to it: the last micro-batch shard 0 matched
    /// them in is settled, and this shard is not behind.
    ///
    /// Settled, not only executed: an execution that is not settled can
    /// still become void, and that would take back the books the new shard
    /// had gone on from.
    fn can_take(&self, shard: usize, height: u64) -> bool {
        self.table.moved.as_ref().is_some_and(|moved| {
            moved.to == shard
                && moved.taken_at.is_none()
                && self.ledger.executed(shard) + 2 >= height
                && self.ledger.settled(0) + 1 >= moved.gone_from
        })
    }

    /// What `shard` decided for micro-batch `height`, as far as the rounds
    /// applied so far are concerned.
    fn decided(&self, shard: usize, height: u64) -> Option<u64> {
        let chain = self.chains[shard].get(self.epoch[shard])?;
        let index = height.checked_sub(chain.base + 1)?;
        chain.values.get(index as usize).copied()
    }

    fn batch(&self, shard: usize, height: u64) -> Option<Batch> {
        let value = self.decided(shard, height)?;
        Some(Batch {
            shard,
            height,
            markets: self.table.markets(shard, height),
            orders: value::batch_orders(value),
            probes: value::batch_probes(value),
        })
    }

    /// Whether the next micro-batch of shard 0 to be settled is the last one
    /// it matched the moved markets in.
    fn hand_over_next(&self) -> bool {
        self.table
            .moved
            .as_ref()
            .is_some_and(|moved| self.ledger.settled(0) + 2 == moved.gone_from)
    }

    /// The first height of `instance` in its start number `epoch`, less one.
    fn base(&self, instance: usize, epoch: usize) -> u64 {
        if instance == SETTLE {
            0
        } else {
            self.table.bases[instance][epoch]
        }
    }
}

/// What a voter makes of a proposed round.
enum Verdict {
    Valid,
    Invalid,
    /// It names something this node has not learnt yet.
    Unknown,
}

/// When the latest height of an instance was proposed to this node, and when
/// this node started it: `(epoch, height, when)`.
#[derive(Clone, Default)]
struct Anchor {
    seen: Option<(usize, u64, Instant)>,
    started: Option<(usize, u64, Instant)>,
    /// Since when this node holds the start of the next height.
    holding: Option<Instant>,
    /// For each other node, the latest `(epoch, height)` of a proposal or a
    /// vote of that node that reached this one.
    ahead: Vec<(String, (usize, u64))>,
}

pub struct Node {
    pub id: usize,
    plan: Plan,
    shared: Arc<Shared>,
    inner: Mutex<Inner>,
    anchors: Mutex<[Anchor; INSTANCES]>,
}

fn pause(time: Duration) {
    tokio::task::block_in_place(|| std::thread::sleep(time));
}

impl Node {
    pub fn new(id: usize, plan: Plan, shared: Arc<Shared>) -> Self {
        let inner = Inner {
            table: Table::new(plan.shards),
            rounds: Vec::new(),
            chains: std::array::from_fn(|_| vec![Chain::default()]),
            epoch: [0; MAX_SHARDS],
            included: [0; MAX_SHARDS],
            applied: 0,
            stuck: false,
            poisoned: None,
            ledger: Ledger::new(plan.rules, plan.shards),
            proposed: HashMap::new(),
            voted: [None; INSTANCES],
            decided_at: [None; INSTANCES],
            in_step: 0,
            ready: false,
            journal: Journal::default(),
        };
        Self {
            id,
            plan,
            shared,
            inner: Mutex::new(inner),
            anchors: Mutex::new(std::array::from_fn(|_| Anchor::default())),
        }
    }

    fn joiner(&self) -> bool {
        self.plan.joiners.contains(&self.id)
    }

    /// An engine of this node sent a proposal or a vote at `height` of
    /// `instance`.
    pub fn on_published(&self, instance: usize, epoch: usize, height: u64) {
        let mut inner = self.inner.lock().expect("node lock");
        let now = Instant::now();
        inner.journal.published.push((now, instance));
        if inner.voted[instance].is_none_or(|(e, latest, _)| (epoch, height) > (e, latest)) {
            inner.voted[instance] = Some((epoch, height, now));
        }
    }

    /// A proposal for `height` of `instance` reached this node from the
    /// network, whatever height the node itself is at.
    pub fn on_proposal(&self, instance: usize, epoch: usize, height: u64) {
        let now = Instant::now();
        let mut anchors = self.anchors.lock().expect("anchor lock");
        let seen = &mut anchors[instance].seen;
        if seen.is_none_or(|(e, latest, _)| (epoch, height) > (e, latest)) {
            *seen = Some((epoch, height, now));
        }
    }

    /// An engine of this node started `height` of `instance`.
    pub fn on_started(&self, instance: usize, epoch: usize, height: u64) {
        let now = Instant::now();
        let mut anchors = self.anchors.lock().expect("anchor lock");
        let anchor = &mut anchors[instance];
        if anchor
            .started
            .is_none_or(|(e, latest, _)| (epoch, height) > (e, latest))
        {
            anchor.started = Some((epoch, height, now));
        }
    }

    /// A proposal or a vote of the node `who` for `height` of `instance`
    /// reached this node.
    pub fn on_message(&self, instance: usize, epoch: usize, height: u64, who: String) {
        if self.plan.pacing != Pacing::Floor {
            return;
        }
        let mut anchors = self.anchors.lock().expect("anchor lock");
        let ahead = &mut anchors[instance].ahead;
        // One entry for each node, so that no node can fill the list.
        match ahead.iter_mut().find(|(known, _)| *known == who) {
            Some((_, latest)) => *latest = (*latest).max((epoch, height)),
            None => ahead.push((who, (epoch, height))),
        }
    }

    /// A height of `instance` went to a round after the first one.
    pub fn on_later_round(&self, instance: usize) {
        let mut inner = self.inner.lock().expect("node lock");
        inner.journal.later_rounds.push((Instant::now(), instance));
    }

    /// Time from one proposal of `instance` to the next, as this node has it.
    fn pace(&self, instance: usize) -> Duration {
        let pace = Duration::from_millis(self.shared.paces[instance].load(Ordering::Relaxed));
        match self.plan.odd {
            Some((node, percent)) if node == self.id => pace * percent / 100,
            _ => pace,
        }
    }

    /// Whether this node may start height `next` of `instance` now. The
    /// application asks between the decision of a height and the start of the
    /// next one, and holds the start while the answer is no.
    ///
    /// With `Pacing::Arrival` a node waits until the pace has passed since
    /// the proposal of the previous height reached it. A node that is behind
    /// has no fresh anchor and does not wait, so it can catch up.
    ///
    /// With `Pacing::Floor` a node waits until the pace has passed since it
    /// started the previous height itself, which no other node can move. It
    /// stops waiting when more nodes than can be faulty are at the next
    /// height or later: then it is this node that is late. A proposal that
    /// comes early is not voted on before the honest nodes start the height.
    pub fn start_due(&self, instance: usize, epoch: usize, next: u64) -> bool {
        // Whatever keeps the pace, a shard does not order more than two
        // micro-batches ahead of what this node has executed. A round
        // settles one micro-batch of a shard, so a shard that went on
        // deciding while it was not settled would leave a backlog that never
        // drains, and its proposers would fill nothing meanwhile.
        if instance != SETTLE && self.plan.rules.mode != Mode::Single {
            let inner = self.inner.lock().expect("node lock");
            let current = inner.epoch[instance] == epoch;
            if current && inner.base(instance, epoch) + next > inner.ledger.executed(instance) + 2 {
                return false;
            }
        }
        let arm = self.plan.pacing;
        if !matches!(arm, Pacing::Arrival | Pacing::Floor) || self.plan.early == Some(self.id) {
            return true;
        }
        let pace = self.pace(instance);
        let now = Instant::now();
        let (due, ahead) = {
            let anchors = self.anchors.lock().expect("anchor lock");
            let anchor = &anchors[instance];
            let from = if arm == Pacing::Arrival {
                anchor.seen
            } else {
                anchor.started
            };
            let due = match from {
                Some((e, height, at)) if e == epoch && height + 1 == next => Some(at + pace),
                _ => None,
            };
            // Nodes whose messages show them at `next` or later.
            let ahead = anchor
                .ahead
                .iter()
                .filter(|(_, latest)| *latest >= (epoch, next))
                .count();
            (due, ahead)
        };
        let mut waits = due.is_some_and(|due| now < due);
        if waits && (instance != SETTLE || arm == Pacing::Floor) {
            let inner = self.inner.lock().expect("node lock");
            let height = inner.base(instance, epoch) + next;
            // A new shard takes its markets over as soon as shard 0 has let
            // go of them, without waiting for its own pace.
            if instance != SETTLE && inner.can_take(instance, height) {
                waits = false;
            }
            // More nodes than can be faulty have moved on: this node is the
            // one that is late.
            let voters = inner
                .table
                .voters(instance, epoch, height)
                .map_or(self.plan.committee, |members| members.len());
            if arm == Pacing::Floor && ahead > (voters - 1) / 3 {
                waits = false;
            }
        }
        let held = {
            let mut anchors = self.anchors.lock().expect("anchor lock");
            let holding = &mut anchors[instance].holding;
            match *holding {
                None if waits => {
                    *holding = Some(now);
                    None
                }
                Some(since) if !waits => {
                    *holding = None;
                    Some(now - since)
                }
                _ => None,
            }
        };
        if let Some(held) = held {
            let mut inner = self.inner.lock().expect("node lock");
            inner.journal.holds += 1;
            inner.journal.held_for += held;
        }
        !waits
    }

    /// The target time this node gives Malachite for height `next` of
    /// `instance`: with `Pacing::Target`, the pace if the node is in step and
    /// none if it is not. Malachite starts the height after `next` once the
    /// target has passed since this node started `next`.
    ///
    /// In step: the proposal of the previous height reached this node after
    /// the node had started that height, or at most `slack` before, not
    /// while the node was still busy with an earlier height.
    pub fn target(&self, instance: usize, epoch: usize, next: u64) -> Duration {
        if self.plan.pacing != Pacing::Target || self.plan.early == Some(self.id) {
            return Duration::ZERO;
        }
        let in_step = {
            let anchors = self.anchors.lock().expect("anchor lock");
            let anchor = &anchors[instance];
            let previous = |(e, height, at): (usize, u64, Instant)| {
                (e == epoch && height + 1 == next).then_some(at)
            };
            match (
                anchor.seen.and_then(previous),
                anchor.started.and_then(previous),
            ) {
                (Some(seen), Some(started)) => seen + self.plan.slack >= started,
                _ => false,
            }
        };
        let mut inner = self.inner.lock().expect("node lock");
        if in_step {
            inner.journal.targets_given += 1;
            self.pace(instance)
        } else {
            inner.journal.targets_withheld += 1;
            Duration::ZERO
        }
    }

    /// Commands decided so far, as this node knows.
    pub fn commands(&self) -> usize {
        self.inner.lock().expect("node lock").table.commands
    }

    /// Whether shard 0 is one micro-batch away from having settled all it
    /// matched the moved markets in.
    pub fn hand_over_next(&self) -> bool {
        self.inner.lock().expect("node lock").hand_over_next()
    }

    /// Number of shards in the table as this node knows it.
    pub fn shards(&self) -> usize {
        self.inner.lock().expect("node lock").table.shards_now()
    }

    /// How many times `shard` was reset, as this node knows, and how many of
    /// those resets it has applied.
    pub fn resets(&self, shard: usize) -> (usize, usize) {
        let inner = self.inner.lock().expect("node lock");
        (inner.table.bases[shard].len() - 1, inner.epoch[shard])
    }

    /// Members of the validator set of `instance` at `height` of its start
    /// number `epoch`, if a command has changed it.
    ///
    /// The set of a height is fixed by settlement rounds decided at least
    /// `LEAD` heights earlier. A node that is catching up can be asked for a
    /// set before it has those rounds, so this waits until it does: the
    /// settlement has to be followed ahead of the shards.
    pub fn voters(&self, instance: usize, epoch: usize, height: u64) -> Option<Vec<usize>> {
        if self.plan.rules.mode == Mode::Single {
            // No settlement, so no command can change the set.
            return None;
        }
        let started = Instant::now();
        loop {
            {
                let mut inner = self.inner.lock().expect("node lock");
                let height = inner.base(instance, epoch) + height;
                let known = if instance == SETTLE {
                    inner.rounds.len() as u64 + LEAD >= height
                } else {
                    inner.included[instance] + LEAD > height
                };
                let waited = started.elapsed();
                if known || waited > SET_WAIT {
                    if waited > Duration::from_millis(20) {
                        inner
                            .journal
                            .set_waits
                            .push((instance, height, waited, !known));
                    }
                    return inner.table.voters(instance, epoch, height);
                }
            }
            pause(Duration::from_millis(1));
        }
    }

    /// An engine of this node decided `value` at `height` of `instance`, in
    /// the instance's start number `epoch`.
    pub fn on_decided(&self, instance: usize, epoch: usize, height: u64, value: u64) {
        let mut guard = self.inner.lock().expect("node lock");
        let inner = &mut *guard;
        let now = Instant::now();
        let known = if instance == SETTLE {
            inner.rounds.len()
        } else {
            inner.chains[instance][epoch].values.len()
        };
        if height < known as u64 + 1 {
            return; // Reported again after a restart.
        }
        assert_eq!(
            height,
            known as u64 + 1,
            "node {} missed a decision of instance {instance}",
            self.id
        );
        let height = inner.base(instance, epoch) + height;

        if instance == SETTLE {
            inner.decided_at[instance] = Some(now);
            inner.journal.decided.push((now, instance, height));
            inner.rounds.push(value);
            for shard in bits(value::round_settle(value)) {
                inner.included[shard] += 1;
            }
            let code = value::round_command(value) as usize;
            if code != 0 {
                // Commands come in the order of the script. A round with any
                // other command breaks the rules; no node follows it.
                match self.plan.script.get(code - 1) {
                    Some(command) if code - 1 == inner.table.commands => {
                        inner.table.apply(command, height, &inner.included);
                        if let Command::Reset(shard, _) = command {
                            // What the shard decided after its last settled
                            // micro-batch is dropped.
                            let base = inner.included[*shard];
                            let lost =
                                |(_, i, h): &(Instant, usize, u64)| *i == *shard && *h > base;
                            let journal = &mut inner.journal;
                            let dropped = journal.decided.iter().filter(|d| lost(d)).count();
                            journal.decided.retain(|d| !lost(d));
                            journal.dropped.push((now, *shard, dropped as u64));
                            if journal.taken.is_some_and(|(_, taken)| taken > base) {
                                journal.taken = None;
                            }
                            inner.chains[*shard].push(Chain {
                                base,
                                values: Vec::new(),
                            });
                        }
                        inner.journal.commands.push((now, height, code - 1));
                    }
                    _ => {
                        inner.poisoned.get_or_insert(height);
                    }
                }
            }
            if !self.joiner() {
                self.shared.tip.fetch_max(height, Ordering::Relaxed);
            }
        } else {
            inner.chains[instance][epoch].values.push(value);
            // A start of the shard that a reset has replaced: what it
            // decides after the micro-batch the reset starts from is dropped.
            let dropped = inner.chains[instance]
                .get(epoch + 1)
                .is_some_and(|next| height > next.base);
            if dropped {
                return;
            }
            inner.decided_at[instance] = Some(now);
            inner.journal.decided.push((now, instance, height));
            for probe in probes(value::batch_probes(value)) {
                inner.journal.probe_first[probe].get_or_insert(now);
            }
            if value::batch_takes(value)
                && let Some(moved) = inner.table.moved.as_mut()
                && moved.to == instance
                && moved.taken_at.is_none()
            {
                moved.taken_at = Some(height);
                inner.journal.taken = Some((now, height));
            }
        }

        Self::advance(inner);

        if instance == SETTLE && self.joiner() && !inner.ready {
            let tip = self.shared.tip.load(Ordering::Relaxed);
            inner.in_step = if inner.applied + READY_SLACK >= tip {
                inner.in_step + 1
            } else {
                0
            };
            if inner.in_step >= READY_AFTER {
                inner.ready = true;
                inner.journal.ready_at = Some(Instant::now());
                self.shared.ready.lock().expect("ready lock").push(self.id);
            }
        }
    }

    /// Executes micro-batches and applies rounds for as long as the rules
    /// allow with what has been decided so far.
    fn advance(inner: &mut Inner) {
        let mode = inner.ledger.mode();
        loop {
            let mut progressed = false;

            let round = inner.applied + 1;
            if !inner.stuck
                && let Some(&value) = inner.rounds.get(inner.applied as usize)
            {
                progressed |= Self::apply_round(inner, round, value);
            }

            for shard in 0..MAX_SHARDS {
                if !inner.ledger.can_execute(shard) {
                    continue;
                }
                let height = inner.ledger.executed(shard) + 1;
                // With reservations, the round that enabled the micro-batch
                // has fixed what is in it.
                let batch = if mode == Mode::Reserve {
                    None
                } else {
                    match inner.batch(shard, height) {
                        Some(batch) => Some(batch),
                        None => continue,
                    }
                };
                if inner
                    .table
                    .gate(shard, height)
                    .is_some_and(|needed| inner.ledger.settled(0) < needed)
                {
                    continue;
                }
                let run = inner.ledger.execute(shard, batch.as_ref());
                let now = Instant::now();
                inner.journal.executed.push((now, shard, height));
                inner
                    .journal
                    .batches
                    .extend(run.batches.into_iter().map(|b| (now, b)));
                for probe in probes(run.probes_hit) {
                    inner.journal.probe_hit[probe] = Some((now, shard, height));
                }
                if mode == Mode::Single {
                    inner.applied = height;
                    inner
                        .journal
                        .rounds
                        .push((now, height, inner.ledger.root()));
                }
                progressed = true;
            }

            if !progressed {
                break;
            }
        }
    }

    /// Applies decided round `round` if this node has all it needs for it.
    fn apply_round(inner: &mut Inner, round: u64, value: u64) -> bool {
        let reserve = inner.ledger.mode() == Mode::Reserve;
        let settle = value::round_settle(value);
        let second = value::round_second(value);
        let (resume, enabling) = if reserve { (0, second) } else { (second, 0) };
        let reset = inner.table.reset_at(round);
        if inner.poisoned == Some(round)
            || second & reset != 0
            || !inner.ledger.admits(settle, resume, enabling)
        {
            // Decided although it breaks the rules. This node stops here: it
            // cannot know what other nodes make of such a round.
            inner.stuck = true;
            inner.journal.stuck_at = Some(round);
            return false;
        }
        let enable: Vec<Batch> = bits(enabling)
            .filter_map(|shard| {
                let settled = inner.ledger.settled(shard) + u64::from(settle & (1 << shard) != 0);
                inner.batch(shard, settled + 1)
            })
            .collect();
        if enable.len() != enabling.count_ones() as usize || !inner.ledger.can_apply(settle) {
            return false;
        }
        let holders = inner.table.holders(round);
        let step = Step {
            round,
            settle,
            resume,
            joining: holders & !inner.table.holders(round - 1),
            reset,
            enable: &enable,
        };
        let applied = inner.ledger.apply(&step);
        let now = Instant::now();
        for shard in bits(step.reset) {
            inner.epoch[shard] += 1;
        }
        let journal = &mut inner.journal;
        for shard in bits(settle) {
            journal
                .settled
                .push((now, shard, inner.ledger.settled(shard)));
        }
        for &(shard, height) in &applied.voided {
            // What a void execution produced is not part of the history.
            journal.voided.push((now, shard, height));
            journal
                .executed
                .retain(|(_, s, h)| (*s, *h) != (shard, height));
            journal
                .batches
                .retain(|(_, b)| (b.shard, b.height) != (shard, height));
            for (probe, hit) in journal.probe_hit.iter_mut().enumerate() {
                if hit.is_some_and(|(_, s, h)| (s, h) == (shard, height)) {
                    *hit = None;
                    journal.probe_voids[probe] += 1;
                }
            }
        }
        if applied.suspended | applied.expired != 0 {
            journal
                .taken_back
                .push((now, round, applied.suspended | applied.expired));
        }
        if resume != 0 {
            journal.resumed.push((now, round, resume));
        }
        journal.rounds.push((now, round, inner.ledger.root()));
        let (balances, _) = inner.ledger.totals();
        journal
            .held
            .push((now, round, inner.ledger.held(), balances));
        inner.applied = round;
        true
    }

    /// The value this node proposes at `height` of `instance`. Asked twice for
    /// the same height and round, it answers the same.
    ///
    /// With `Pacing::Proposer` the proposer sets the pace of its instance: it
    /// proposes `pace` after the previous height was proposed, as a leader
    /// that collects orders for that long would. Otherwise it answers at
    /// once: the nodes have held the start of the height.
    pub fn propose(&self, instance: usize, epoch: usize, height: u64, round: i64) -> u64 {
        let key = (instance, epoch, height, round);
        let cached = |inner: &Inner| inner.proposed.get(&key).copied();
        if let Some(value) = cached(&self.inner.lock().expect("node lock")) {
            return value;
        }

        // The engine can ask for a value before this node has taken in the
        // previous decision of the instance; give that a moment.
        for _ in 0..30 {
            let inner = self.inner.lock().expect("node lock");
            let known = if instance == SETTLE {
                inner.applied
            } else {
                inner.chains[instance][epoch].values.len() as u64
            };
            drop(inner);
            if known + 1 >= height {
                break;
            }
            pause(Duration::from_millis(1));
        }

        let waits = self.plan.pacing == Pacing::Proposer && self.plan.early != Some(self.id);
        if round == 0 && waits {
            let pace = self.pace(instance);
            let due = {
                let inner = self.inner.lock().expect("node lock");
                match inner.voted[instance] {
                    Some((e, voted, at)) if e == epoch && voted + 1 == height => Some(at + pace),
                    // This node did not vote at the previous height, so it
                    // only knows when that height was decided.
                    _ => inner.decided_at[instance].map(|at| at + pace),
                }
            };
            // Wait in short steps: a new shard takes its markets over as soon
            // as shard 0 has let go of them, without waiting for its own pace.
            while let Some(left) = due.and_then(|due| due.checked_duration_since(Instant::now())) {
                let inner = self.inner.lock().expect("node lock");
                if instance != SETTLE
                    && inner.can_take(instance, inner.base(instance, epoch) + height)
                {
                    break;
                }
                drop(inner);
                pause(left.min(Duration::from_millis(2)));
            }
        }
        if round == 0
            && let Some((node, late)) = self.plan.late
            && node == self.id
        {
            pause(Duration::from_millis(late));
        }
        if round == 0 {
            self.on_proposal(instance, epoch, height);
        }

        let mut guard = self.inner.lock().expect("node lock");
        let inner = &mut *guard;
        if let Some(value) = cached(inner) {
            return value;
        }
        let value = if instance == SETTLE {
            self.propose_round(inner, height)
        } else {
            self.propose_batch(inner, instance, inner.base(instance, epoch) + height)
        };
        inner.proposed.insert(key, value);
        value
    }

    fn propose_batch(&self, inner: &mut Inner, shard: usize, height: u64) -> u64 {
        // Hold orders back while execution is more than one micro-batch behind
        // ordering, so that the backlog cannot grow.
        let in_step = inner.ledger.executed(shard) + 2 >= height;
        if !in_step {
            inner.journal.held_back += 1;
            return value::batch(0, false, 0);
        }
        // The probes users have sent to this shard and that are still open.
        let sent = self.shared.probes.load(Ordering::Relaxed) & !inner.ledger.probes_done();
        let asked = probes(sent)
            .filter(|&probe| PROBE[probe].shard == shard)
            .fold(0u8, |mask, probe| mask | 1 << probe);
        value::batch(self.plan.orders, inner.can_take(shard, height), asked)
    }

    fn propose_round(&self, inner: &mut Inner, round: u64) -> u64 {
        if inner.applied + 1 != round {
            // Without the state after the previous round this node cannot
            // tell what a round may hold; an empty round is always valid.
            inner.journal.stale_rounds += 1;
            return value::round(0, 0, 0);
        }
        if self.plan.saboteur == Some(self.id) && self.shared.sabotage.load(Ordering::Relaxed) {
            return value::round(1 << (MAX_SHARDS - 1), 0, 0);
        }
        let ledger = &inner.ledger;
        let reserve = ledger.mode() == Mode::Reserve;
        let mut withheld = self.shared.withhold.load(Ordering::Relaxed);
        if self.shared.hold_hand_over.load(Ordering::Relaxed) && inner.hand_over_next() {
            withheld |= 1;
        }
        let mut settle = 0u8;
        let mut second = 0u8;
        for shard in bits(ledger.created()) {
            let bit = 1u8 << shard;
            if ledger.in_flight(shard) && (ledger.suspended() | withheld) & bit == 0 {
                settle |= bit;
            }
            let settled = ledger.settled(shard) + u64::from(settle & bit != 0);
            let waiting = inner.decided(shard, settled + 1).is_some();
            if reserve {
                // Reserve for the next decided micro-batch as soon as the
                // shard holds nothing else.
                let idle = settle & bit != 0 || ledger.enabled(shard) == ledger.settled(shard);
                if idle && waiting {
                    second |= bit;
                }
            } else if ledger.suspended() & bit != 0 && waiting {
                // A suspended shard that decides again gets grants again.
                second |= bit;
            }
        }

        let mut code = 0u8;
        let position = inner.table.commands;
        if let Some(next) = self.plan.script.get(position)
            && self.command_due(inner, next, position, round, settle)
        {
            code = position as u8 + 1;
            if let Command::Reset(shard, _) = next {
                // A shard that starts again has decided nothing yet.
                second &= !(1 << shard);
            }
        }
        value::round(settle, second, code)
    }

    /// Whether `command`, at `position` of the script, may be part of
    /// `round`. The proposer and the voters ask the same question.
    fn command_due(
        &self,
        inner: &Inner,
        command: &Command,
        position: usize,
        round: u64,
        settle: u8,
    ) -> bool {
        position < self.shared.released.load(Ordering::Relaxed)
            && round >= inner.table.last_command_round + LEAD + COMMAND_GAP
            && match command {
                Command::Promote(members) => {
                    let ready = self.shared.ready.lock().expect("ready lock");
                    members
                        .iter()
                        .all(|m| !self.plan.joiners.contains(m) || ready.contains(m))
                }
                // With standing grants the new shard gets its first grant
                // from what shard 0 gives back, so shard 0 must be settled
                // by the same round.
                Command::Split(_) => {
                    // The spike moves markets once, from shard 0.
                    inner.table.moved.is_none()
                        && inner.table.shards_now() < MAX_SHARDS
                        && (inner.ledger.mode() == Mode::Reserve || settle & 1 != 0)
                }
                Command::Voters(..) | Command::Reset(..) => true,
            }
    }

    /// Whether this node votes for `value` as round `round`. It waits a short
    /// time for what it needs to tell.
    pub fn check_round(&self, round: u64, value: u64) -> bool {
        if !self.plan.checked {
            return true;
        }
        let started = Instant::now();
        loop {
            {
                let mut inner = self.inner.lock().expect("node lock");
                if inner.applied >= round {
                    return true; // Decided and applied already.
                }
                let verdict = if inner.applied + 1 == round {
                    self.judge(&inner, round, value)
                } else {
                    Verdict::Unknown
                };
                match verdict {
                    Verdict::Valid => return true,
                    Verdict::Invalid => {
                        inner.journal.refused += 1;
                        return false;
                    }
                    Verdict::Unknown if started.elapsed() > CHECK_WAIT => {
                        inner.journal.unsure += 1;
                        return false;
                    }
                    Verdict::Unknown => {}
                }
            }
            pause(Duration::from_millis(1));
        }
    }

    /// Judges a proposed round against the state after the previous round.
    /// Every honest node that has that state gives the same answer, except
    /// that a node may not know yet that a shard decided a micro-batch.
    fn judge(&self, inner: &Inner, round: u64, value: u64) -> Verdict {
        let settle = value::round_settle(value);
        let second = value::round_second(value);
        let code = value::round_command(value);
        if value != value::round(settle, second, code) {
            return Verdict::Invalid;
        }
        let ledger = &inner.ledger;
        let reserve = ledger.mode() == Mode::Reserve;
        let (resume, enabling) = if reserve { (0, second) } else { (second, 0) };
        if !ledger.admits(settle, resume, enabling) {
            return Verdict::Invalid;
        }
        if code != 0 {
            let position = code as usize - 1;
            let next = self.plan.script.get(position);
            let due = position == inner.table.commands
                && next.is_some_and(|next| self.command_due(inner, next, position, round, settle));
            if !due {
                return Verdict::Invalid;
            }
            if let Some(Command::Reset(shard, _)) = next
                && second & (1 << shard) != 0
            {
                return Verdict::Invalid;
            }
        }
        // Every micro-batch the round names must be one the shard decided.
        // In the real node the round carries the proof; here a voter looks at
        // its own copy of the shard and waits if it is not there yet.
        let named = |shard: usize, height: u64| inner.decided(shard, height).is_some();
        let known = bits(settle | second).all(|shard| {
            let bit = 1u8 << shard;
            let settles = settle & bit != 0;
            let next = ledger.settled(shard) + 1;
            (!settles || reserve || named(shard, next))
                && (second & bit == 0 || named(shard, next + u64::from(settles)))
        });
        if known {
            Verdict::Valid
        } else {
            Verdict::Unknown
        }
    }

    pub fn report(&self) -> Report {
        let inner = self.inner.lock().expect("node lock");
        let (balances, held) = inner.ledger.totals();
        Report {
            journal: inner.journal.clone(),
            violations: inner.ledger.violations,
            stats: inner.ledger.stats,
            balances,
            held,
            applied: inner.applied,
        }
    }
}

#[cfg(test)]
mod tests;
