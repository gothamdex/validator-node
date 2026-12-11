//! A toy exchange state, just enough to test the rules of the spike.
//!
//! - Each **market** has a book, here a running hash and a batch counter.
//! - Each **shard** matches the micro-batches of its markets. For an account
//!   it may only spend what it **holds** for that account.
//! - The **account part** is the same on every node: balances, what each
//!   shard holds, and what is owed to accounts that asked to withdraw. It
//!   changes only when a settlement round is applied.
//!
//! Three ways to decide what a shard holds are compared (`Mode`), next to a
//! single shard, which needs none of them:
//!
//! - `Equal` and `Demand` give a shard a **standing grant**. Micro-batch `h`
//!   of a shard is executed only after the round that settled its micro-batch
//!   `h - 1` ("lock-step"), so a grant covers exactly one micro-batch and can
//!   be set again when that one is settled. The grant of a shard that a round
//!   does not touch stays reserved **in full, as it was set**: the shard may
//!   have spent part of it in a micro-batch that is not settled yet, and
//!   whether this node has executed that micro-batch already must not change
//!   what the round computes.
//! - `Reserve` gives a shard nothing in advance. A round **enables** one
//!   decided micro-batch of a shard: it walks the orders and reserves for each
//!   one from what the account has free, all shards counted. The shard then
//!   matches the orders the round accepted, and what was reserved and not
//!   spent returns when the micro-batch is settled.
//!
//! What a shard holds has a **maximum age**, counted in rounds. When it is
//! reached, or when a command resets the shard, the hold returns to the
//! account and the execution that was not settled is void: the node undoes
//! it, and the orders are executed again under a new hold.

use std::collections::BTreeMap;

pub const ACCOUNTS: usize = 1_000;
pub const MARKETS: usize = 8;
pub const MAX_SHARDS: usize = 4;
pub const START_BALANCE: u64 = 1_000_000;
/// Scripted orders a scenario can bring in.
pub const PROBES: usize = 8;
const NO_HOME: u8 = u8::MAX;

/// How the collateral of an account is shared among shards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// One shard and no settlement: an order is checked against the balance.
    Single,
    /// Standing grants, the same share for every shard.
    Equal,
    /// Standing grants that follow what the account tried to spend: a shard
    /// gets what it asked for, the account's home shard gets the rest.
    Demand,
    /// The settlement reserves for each decided micro-batch, order by order.
    Reserve,
}

impl Mode {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "single" => Some(Self::Single),
            "equal" => Some(Self::Equal),
            "demand" => Some(Self::Demand),
            "reserve" => Some(Self::Reserve),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Equal => "equal",
            Self::Demand => "demand",
            Self::Reserve => "reserve",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rules {
    pub mode: Mode,
    /// Rounds after which what a shard holds returns to the accounts, if the
    /// shard was not settled in between. `None`: never.
    pub max_age: Option<u64>,
    /// `Demand`: percent of a balance the home shard may hold.
    pub home_cap: u64,
    /// Whether rounds also move money in and out of accounts.
    pub transfers: bool,
}

impl Rules {
    pub fn of(mode: Mode) -> Self {
        Self {
            mode,
            max_age: match mode {
                Mode::Demand | Mode::Reserve => Some(25),
                Mode::Single | Mode::Equal => None,
            },
            home_cap: 100,
            transfers: true,
        }
    }
}

/// A scripted order: `percent` of the start balance of `account`, at `shard`.
/// A proposer brings it in again in every micro-batch until it was accepted
/// once.
pub struct Probe {
    pub account: usize,
    pub shard: usize,
    pub percent: u64,
}

/// Every probe account is left out of the random orders. Probes 6 and 7 are
/// small orders that give accounts 1 and 5 a history in shard 1.
pub const PROBE: [Probe; PROBES] = [
    Probe {
        account: 0,
        shard: 0,
        percent: 30,
    },
    Probe {
        account: 1,
        shard: 0,
        percent: 80,
    },
    Probe {
        account: 2,
        shard: 0,
        percent: 80,
    },
    Probe {
        account: 3,
        shard: 0,
        percent: 80,
    },
    Probe {
        account: 4,
        shard: 1,
        percent: 80,
    },
    Probe {
        account: 5,
        shard: 0,
        percent: 95,
    },
    Probe {
        account: 1,
        shard: 1,
        percent: 1,
    },
    Probe {
        account: 5,
        shard: 1,
        percent: 1,
    },
];

/// What a shard decided for one micro-batch. The orders follow from it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Batch {
    pub shard: usize,
    pub height: u64,
    pub markets: Vec<usize>,
    /// Random orders in each market.
    pub orders: u32,
    /// Bit mask of the probes brought in.
    pub probes: u8,
}

#[derive(Clone, Copy, Debug)]
struct Order {
    market: usize,
    account: u32,
    /// What the order needs free to be accepted; for a credit, what it pays in.
    amount: u64,
    /// What an accepted order pays: never more than `amount`.
    spend: u64,
    credit: bool,
    probe: Option<u8>,
}

/// One accepted order: the account pays `debit` or receives `credit`.
#[derive(Clone, Copy)]
struct Fill {
    account: u32,
    debit: u64,
    credit: u64,
}

/// The result of executing one micro-batch of a shard, waiting to be settled.
struct Executed {
    height: u64,
    fills: Vec<Fill>,
    /// By account, all it tried to spend, accepted or not.
    tried: BTreeMap<u32, u64>,
    probes_hit: u8,
    /// `(market, book, batches)` before the micro-batch, to undo it.
    before: Vec<(usize, u64, u64)>,
    hash: u64,
}

/// A micro-batch a round reserved for, with what the round accepted.
struct Enabled {
    batch: Batch,
    orders: Vec<Order>,
    accepted: Vec<bool>,
}

/// One micro-batch of one market, as a node executed it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MarketBatch {
    pub market: usize,
    /// Position of this batch in the market's own history, from 1.
    pub seq: u64,
    pub shard: usize,
    pub height: u64,
    /// The market's book after the batch.
    pub book: u64,
    pub accepted: u32,
    pub rejected: u32,
}

/// What executing a micro-batch gave.
pub struct Run {
    pub batches: Vec<MarketBatch>,
    /// Probes accepted in it.
    pub probes_hit: u8,
}

/// One settlement round, as the ledger sees it.
#[derive(Default)]
pub struct Step<'a> {
    pub round: u64,
    /// Shards that have one more micro-batch settled.
    pub settle: u8,
    /// Suspended shards that hold grants again (`Equal`, `Demand`).
    pub resume: u8,
    /// Shards this round creates.
    pub joining: u8,
    /// Shards a command of this round resets.
    pub reset: u8,
    /// Micro-batches to reserve for (`Reserve`).
    pub enable: &'a [Batch],
}

/// What a round did besides settling.
#[derive(Default, Debug)]
pub struct Applied {
    /// Executions that are void: `(shard, height)`.
    pub voided: Vec<(usize, u64)>,
    /// Shards suspended by this round.
    pub suspended: u8,
    /// Shards whose reservation this round took back.
    pub expired: u8,
}

/// Counters that must stay at zero if the rules hold.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Violations {
    /// A settled debit was larger than the account's balance.
    pub overdrawn: u64,
    /// What the shards a round does not touch hold exceeded the balance.
    pub over_reserved: u64,
    /// After a round, the shards together held more than the balance.
    pub over_granted: u64,
    /// A settled micro-batch spent more for an account than the shard held.
    pub beyond_grant: u64,
}

/// Figures of a run. They depend on when this node executed what, so they are
/// not part of the state.
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    /// Standing grants: orders rejected although the balance, less what all
    /// shards had accepted and not settled, covered them.
    pub locked_out: u64,
    pub voided: u64,
    pub suspended: u64,
    pub expired: u64,
    /// Withdrawals cut because the account spent the money in the meantime.
    pub withdrawals_cut: u64,
    /// Withdrawals paid in full, the rounds they waited in total and at most.
    pub withdrawals: u64,
    pub withdrawal_rounds: u64,
    pub withdrawal_longest: u64,
}

/// A rule broken on purpose, to show that the tests notice.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// Reserve what is left of an untouched grant, not the grant.
    LeftOnly,
    /// Set every grant again at every round (the sketch of PL57).
    RegrantAll,
    /// Keep an execution whose hold was taken back.
    KeepVoid,
    /// Take the hold back but do not undo the books.
    NoUndo,
    /// `Reserve`: count only what this shard holds for the account.
    IgnoreHeld,
    /// Pay a withdrawal from the balance, whatever the shards hold.
    PayFromHeld,
    /// Serve the asks of two shards without an order between them.
    NoQueue,
}

pub struct Ledger {
    rules: Rules,
    balance: Vec<u64>,
    /// Withdrawals asked for and not paid yet, and since which round.
    owed: Vec<u64>,
    owed_since: Vec<u64>,
    /// `grant[shard][account]`: what the shard holds for the account, as a
    /// round last set it. Changes only when a round is applied.
    grant: Vec<Vec<u64>>,
    /// `left[shard][account]`: what remains of it while the shard executes.
    left: Vec<Vec<u64>>,
    /// `Demand`: what the account tried to spend in the shard's last settled
    /// micro-batch, the part of it no grant covered yet, and the round since
    /// which that part waits.
    want: Vec<Vec<u64>>,
    pending: Vec<Vec<u64>>,
    asked_at: Vec<Vec<u64>>,
    /// `Demand`: the shard where the account last asked for the most.
    home: Vec<u8>,
    /// Bit masks of the shards that exist, and of those that hold nothing
    /// until a round resumes them.
    created: u8,
    suspended: u8,
    /// Round in which what the shard holds was last set or confirmed.
    touched: [u64; MAX_SHARDS],
    /// Micro-batches executed, settled and reserved for, by shard.
    executed: [u64; MAX_SHARDS],
    settled: [u64; MAX_SHARDS],
    enabled: [u64; MAX_SHARDS],
    /// The executed micro-batch of each shard that is not settled yet.
    in_flight: [Option<Executed>; MAX_SHARDS],
    /// `Reserve`: the micro-batch each shard may execute next.
    plan: [Option<Enabled>; MAX_SHARDS],
    /// Probes accepted in a settled micro-batch.
    probes_done: u8,
    books: [u64; MARKETS],
    market_seq: [u64; MARKETS],
    /// Running hash of the account part: the stand-in for the account root.
    root: u64,
    pub violations: Violations,
    pub stats: Stats,
    #[cfg(test)]
    fault: Fault,
}

fn mix(mut state: u64, value: u64) -> u64 {
    // splitmix64 finaliser over the running state: deterministic everywhere.
    state = state
        .wrapping_add(value)
        .wrapping_add(0x9e37_79b9_7f4a_7c15);
    state = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    state ^ (state >> 31)
}

/// The shards in a bit mask.
pub fn bits(mask: u8) -> impl Iterator<Item = usize> {
    (0..MAX_SHARDS).filter(move |shard| mask & (1 << shard) != 0)
}

/// The probes in a bit mask.
pub fn probes(mask: u8) -> impl Iterator<Item = usize> {
    (0..PROBES).filter(move |probe| mask & (1 << probe) != 0)
}

/// The orders of a micro-batch: a function of what the shard decided, so that
/// a round can reserve for them before any node has matched them.
fn orders(batch: &Batch, probes: u8) -> Vec<Order> {
    let mut out = Vec::with_capacity(batch.markets.len() * batch.orders as usize + PROBES);
    if let Some(&first) = batch.markets.first() {
        for (index, probe) in PROBE.iter().enumerate() {
            if probes & (1 << index) != 0 && probe.shard == batch.shard {
                let amount = START_BALANCE / 100 * probe.percent;
                out.push(Order {
                    market: first,
                    account: probe.account as u32,
                    amount,
                    spend: amount,
                    credit: false,
                    probe: Some(index as u8),
                });
            }
        }
    }
    for &market in &batch.markets {
        let mut random = mix(mix(market as u64 + 1, batch.shard as u64), batch.height);
        for _ in 0..batch.orders {
            random = mix(random, 1);
            let account = PROBES + (random % (ACCOUNTS - PROBES) as u64) as usize;
            random = mix(random, 2);
            // One account in ten is greedy: it tries to spend a large part
            // of its balance in every shard at once.
            let ceiling = if account.is_multiple_of(10) {
                START_BALANCE / 2
            } else {
                2_000
            };
            let amount = 1 + random % ceiling;
            random = mix(random, 3);
            let credit = random.is_multiple_of(4);
            random = mix(random, 4);
            out.push(Order {
                market,
                account: account as u32,
                amount: if credit { amount.min(4_000) } else { amount },
                // An order is filled at its limit or better.
                spend: amount - random % (amount / 2 + 1),
                credit,
                probe: None,
            });
        }
    }
    out
}

/// Money that enters and leaves in a round: a deposit `(account, amount)`
/// and, in half of the rounds, an account that asks to withdraw.
fn transfers(round: u64) -> ((usize, u64), Option<(usize, u64)>) {
    let random = mix(0x7a11, round);
    let pick = |salt: u64| PROBES + (mix(random, salt) % (ACCOUNTS - PROBES) as u64) as usize;
    let deposit = (pick(1), 1 + mix(random, 2) % 20_000);
    let asks = mix(random, 3).is_multiple_of(2);
    let withdrawal = asks.then(|| (pick(4), 1 + mix(random, 5) % (START_BALANCE / 4)));
    (deposit, withdrawal)
}

impl Ledger {
    /// A ledger with the first `shards` shards. With standing grants, each
    /// of them starts with an equal share.
    pub fn new(rules: Rules, shards: usize) -> Self {
        let mut grant = vec![vec![0; ACCOUNTS]; MAX_SHARDS];
        if matches!(rules.mode, Mode::Equal | Mode::Demand) {
            for per_shard in grant.iter_mut().take(shards) {
                per_shard.fill(START_BALANCE / shards as u64);
            }
        }
        let zero = vec![vec![0; ACCOUNTS]; MAX_SHARDS];
        Self {
            rules,
            balance: vec![START_BALANCE; ACCOUNTS],
            owed: vec![0; ACCOUNTS],
            owed_since: vec![0; ACCOUNTS],
            left: grant.clone(),
            grant,
            want: zero.clone(),
            pending: zero.clone(),
            asked_at: zero,
            home: vec![NO_HOME; ACCOUNTS],
            created: (1u8 << shards) - 1,
            suspended: 0,
            touched: [0; MAX_SHARDS],
            executed: [0; MAX_SHARDS],
            settled: [0; MAX_SHARDS],
            enabled: [0; MAX_SHARDS],
            in_flight: [const { None }; MAX_SHARDS],
            plan: [const { None }; MAX_SHARDS],
            probes_done: 0,
            books: [0; MARKETS],
            market_seq: [0; MARKETS],
            root: 0,
            violations: Violations::default(),
            stats: Stats::default(),
            #[cfg(test)]
            fault: Fault::None,
        }
    }

    #[cfg(test)]
    fn faulty(&self, fault: Fault) -> bool {
        self.fault == fault
    }

    pub fn mode(&self) -> Mode {
        self.rules.mode
    }

    pub fn executed(&self, shard: usize) -> u64 {
        self.executed[shard]
    }

    pub fn settled(&self, shard: usize) -> u64 {
        self.settled[shard]
    }

    /// Micro-batches of `shard` a round has reserved for (`Reserve`).
    pub fn enabled(&self, shard: usize) -> u64 {
        self.enabled[shard]
    }

    pub fn created(&self) -> u8 {
        self.created
    }

    pub fn suspended(&self) -> u8 {
        self.suspended
    }

    /// Whether `shard` has executed a micro-batch that is not settled yet.
    pub fn in_flight(&self, shard: usize) -> bool {
        self.in_flight[shard].is_some()
    }

    pub fn probes_done(&self) -> u8 {
        self.probes_done
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Whether the next micro-batch of `shard` may be executed.
    ///
    /// With standing grants: the shard exists and is not suspended, and its
    /// previous micro-batch is settled, so that its grant is the one meant
    /// for this micro-batch. With reservations: a round has reserved for it.
    pub fn can_execute(&self, shard: usize) -> bool {
        let bit = 1u8 << shard;
        match self.rules.mode {
            Mode::Single => shard == 0,
            Mode::Reserve => self.plan[shard].is_some() && self.in_flight[shard].is_none(),
            Mode::Equal | Mode::Demand => {
                self.created & !self.suspended & bit != 0
                    && self.settled[shard] == self.executed[shard]
            }
        }
    }

    /// Executes the next micro-batch of `shard`. With reservations the
    /// micro-batch is the one a round enabled, and `batch` is not needed.
    pub fn execute(&mut self, shard: usize, batch: Option<&Batch>) -> Run {
        assert!(
            self.can_execute(shard),
            "micro-batch executed before the shard held anything for it"
        );
        let height = self.executed[shard] + 1;
        let mode = self.rules.mode;
        let (batch, orders, accepted) = match self.plan[shard].as_ref() {
            Some(plan) if mode == Mode::Reserve => (
                plan.batch.clone(),
                plan.orders.clone(),
                Some(plan.accepted.clone()),
            ),
            _ => {
                let batch = batch.expect("the decided micro-batch").clone();
                let orders = orders(&batch, batch.probes & !self.probes_done);
                (batch, orders, None)
            }
        };
        assert_eq!(batch.height, height, "micro-batches out of order");

        let mut book = [0u64; MARKETS];
        let mut counts = [(0u32, 0u32); MARKETS];
        let mut before = Vec::with_capacity(batch.markets.len());
        for &market in &batch.markets {
            before.push((market, self.books[market], self.market_seq[market]));
            book[market] = mix(self.books[market], self.market_seq[market] + 1);
        }
        let mut fills = Vec::new();
        let mut tried: BTreeMap<u32, u64> = BTreeMap::new();
        let mut probes_hit = 0u8;

        for (index, order) in orders.iter().enumerate() {
            let account = order.account as usize;
            let fill = if order.credit {
                if mode == Mode::Single {
                    self.balance[account] += order.amount;
                }
                Fill {
                    account: order.account,
                    debit: 0,
                    credit: order.amount,
                }
            } else {
                *tried.entry(order.account).or_default() += order.amount;
                let fits = match (mode, &accepted) {
                    (Mode::Single, _) => order.amount <= self.balance[account],
                    (_, Some(accepted)) => accepted[index],
                    _ => order.amount <= self.left[shard][account],
                };
                if !fits {
                    counts[order.market].1 += 1;
                    // With reservations this cannot happen: the round counted
                    // exactly what the account's accepted orders hold.
                    if matches!(mode, Mode::Equal | Mode::Demand) {
                        let taken: u64 = bits(self.created)
                            .map(|s| self.grant[s][account] - self.left[s][account])
                            .sum();
                        if order.amount <= self.balance[account].saturating_sub(taken) {
                            self.stats.locked_out += 1;
                        }
                    }
                    continue;
                }
                if mode == Mode::Single {
                    self.balance[account] -= order.spend;
                } else {
                    let left = &mut self.left[shard][account];
                    if order.amount > *left {
                        self.violations.beyond_grant += 1;
                    }
                    *left = left.saturating_sub(order.amount);
                }
                if let Some(probe) = order.probe {
                    probes_hit |= 1 << probe;
                }
                Fill {
                    account: order.account,
                    debit: order.spend,
                    credit: 0,
                }
            };
            counts[order.market].0 += 1;
            book[order.market] = mix(
                mix(book[order.market], fill.account as u64),
                fill.debit ^ (fill.credit << 1),
            );
            fills.push(fill);
        }

        let mut hash = mix(shard as u64, height);
        let mut batches = Vec::with_capacity(batch.markets.len());
        for &market in &batch.markets {
            self.books[market] = book[market];
            self.market_seq[market] += 1;
            hash = mix(hash, book[market]);
            batches.push(MarketBatch {
                market,
                seq: self.market_seq[market],
                shard,
                height,
                book: book[market],
                accepted: counts[market].0,
                rejected: counts[market].1,
            });
        }
        self.executed[shard] = height;

        if mode == Mode::Single {
            // No round: the micro-batch is final as soon as it is executed.
            self.settled[shard] = height;
            self.probes_done |= probes_hit;
            self.move_money(height);
            for account in 0..ACCOUNTS {
                let free = self.balance[account];
                self.pay(account, free, height);
            }
            let mut state = mix(mix(self.root, height), hash);
            for account in 0..ACCOUNTS {
                state = mix(mix(state, self.balance[account]), self.owed[account]);
            }
            self.root = state;
        } else {
            self.in_flight[shard] = Some(Executed {
                height,
                fills,
                tried,
                probes_hit,
                before,
                hash,
            });
        }
        Run {
            batches,
            probes_hit,
        }
    }

    /// Whether a round with these bits keeps the rules, given the rounds
    /// applied so far. Every node answers the same, so voters reject a round
    /// that does not. That the micro-batches named are decided is for the
    /// node to check.
    pub fn admits(&self, settle: u8, resume: u8, enable: u8) -> bool {
        if (settle | resume | enable) & !self.created != 0 || settle & self.suspended != 0 {
            return false;
        }
        match self.rules.mode {
            Mode::Single => false,
            Mode::Reserve => {
                // Only a micro-batch a round reserved for can be settled, and
                // a shard has one reservation at a time.
                resume == 0
                    && bits(settle).all(|s| self.enabled[s] == self.settled[s] + 1)
                    && bits(enable & !settle).all(|s| self.enabled[s] == self.settled[s])
            }
            Mode::Equal | Mode::Demand => enable == 0 && resume & !self.suspended == 0,
        }
    }

    /// Whether this node can apply a round that settles these shards: it must
    /// have executed the micro-batches being settled.
    pub fn can_apply(&self, settle: u8) -> bool {
        bits(settle).all(|shard| self.in_flight[shard].is_some())
    }

    /// Takes back what `shard` holds. An execution not settled yet is void.
    fn drop_hold(&mut self, shard: usize, out: &mut Applied) {
        #[cfg(test)]
        let keep = self.faulty(Fault::KeepVoid);
        #[cfg(not(test))]
        let keep = false;
        if !keep && let Some(lost) = self.in_flight[shard].take() {
            #[cfg(test)]
            let undo = !self.faulty(Fault::NoUndo);
            #[cfg(not(test))]
            let undo = true;
            if undo {
                for &(market, book, seq) in &lost.before {
                    self.books[market] = book;
                    self.market_seq[market] = seq;
                }
            }
            self.executed[shard] = self.settled[shard];
            out.voided.push((shard, lost.height));
            self.stats.voided += 1;
        }
        for table in [
            &mut self.grant,
            &mut self.left,
            &mut self.want,
            &mut self.pending,
            &mut self.asked_at,
        ] {
            table[shard].fill(0);
        }
        if self.rules.mode == Mode::Reserve {
            self.plan[shard] = None;
            self.enabled[shard] = self.settled[shard];
            out.expired |= 1 << shard;
            self.stats.expired += 1;
        } else {
            self.suspended |= 1 << shard;
            out.suspended |= 1 << shard;
            self.stats.suspended += 1;
        }
    }

    /// The deposit and the withdrawal request of a round.
    fn move_money(&mut self, round: u64) {
        if !self.rules.transfers {
            return;
        }
        let ((to, deposit), withdrawal) = transfers(round);
        self.balance[to] += deposit;
        if let Some((from, amount)) = withdrawal {
            let amount = amount.min(self.balance[from].saturating_sub(self.owed[from]));
            if amount > 0 {
                if self.owed[from] == 0 {
                    self.owed_since[from] = round;
                }
                self.owed[from] += amount;
            }
        }
    }

    /// Pays what `account` is owed, as far as `free` goes; returns the amount.
    fn pay(&mut self, account: usize, free: u64, round: u64) -> u64 {
        if self.owed[account] == 0 {
            return 0;
        }
        // What the account has spent since it asked cannot leave any more.
        if self.owed[account] > self.balance[account] {
            self.owed[account] = self.balance[account];
            self.stats.withdrawals_cut += 1;
        }
        #[cfg(test)]
        let free = if self.faulty(Fault::PayFromHeld) {
            self.balance[account]
        } else {
            free
        };
        let paid = self.owed[account].min(free);
        self.balance[account] -= paid;
        self.owed[account] -= paid;
        if self.owed[account] == 0 {
            let waited = round - self.owed_since[account];
            self.stats.withdrawals += 1;
            self.stats.withdrawal_rounds += waited;
            self.stats.withdrawal_longest = self.stats.withdrawal_longest.max(waited);
        }
        paid
    }

    /// Applies one settlement round, in this order: settle one more
    /// micro-batch of each shard in `settle`, in shard order; create the
    /// shards in `joining`; take back what a reset shard holds, and what has
    /// reached the maximum age; resume; move money in and out; then set what
    /// the shards hold.
    ///
    /// With standing grants, the grants of the settled, resumed and created
    /// shards are set again. What they can get is the balance less the grants
    /// of the shards this round does not touch, in full: those shards may be
    /// spending their grants right now. A withdrawal is paid first.
    ///
    /// With reservations, each micro-batch in `enable` gets, order by order,
    /// what the account has free: its balance less everything reserved for it
    /// in any shard.
    pub fn apply(&mut self, step: &Step<'_>) -> Applied {
        let enabling = step
            .enable
            .iter()
            .fold(0u8, |mask, batch| mask | 1 << batch.shard);
        assert!(
            self.admits(step.settle, step.resume, enabling),
            "round {} breaks the rules",
            step.round
        );
        assert!(
            self.can_apply(step.settle),
            "round applied before its micro-batches were executed"
        );
        let round = step.round;
        let reserve = self.rules.mode == Mode::Reserve;
        let mut out = Applied::default();
        let mut state = mix(self.root, round);

        let mut asked: BTreeMap<u32, (u64, usize)> = BTreeMap::new();
        for shard in bits(step.settle) {
            let done = self.in_flight[shard].take().expect("checked by can_apply");
            let mut spent: BTreeMap<u32, u64> = BTreeMap::new();
            for fill in &done.fills {
                let balance = &mut self.balance[fill.account as usize];
                if fill.debit > *balance {
                    self.violations.overdrawn += 1;
                    *balance = 0;
                } else {
                    *balance -= fill.debit;
                }
                *balance += fill.credit;
                if fill.debit > 0 {
                    *spent.entry(fill.account).or_default() += fill.debit;
                }
            }
            for (&account, &total) in &spent {
                if total > self.grant[shard][account as usize] {
                    self.violations.beyond_grant += 1;
                }
            }
            self.settled[shard] = done.height;
            self.touched[shard] = round;
            self.probes_done |= done.probes_hit;
            if reserve {
                self.grant[shard].fill(0);
                self.left[shard].fill(0);
                self.plan[shard] = None;
            } else {
                self.want[shard].fill(0);
                for (&account, &amount) in &done.tried {
                    self.want[shard][account as usize] = amount;
                    let best = asked.entry(account).or_insert((0, shard));
                    if amount > best.0 {
                        *best = (amount, shard);
                    }
                }
            }
            state = mix(mix(state, shard as u64), done.hash);
        }
        for (account, (_, shard)) in asked {
            self.home[account as usize] = shard as u8;
        }

        for shard in bits(step.joining) {
            self.created |= 1 << shard;
            self.touched[shard] = round;
        }

        for shard in bits(self.created) {
            let bit = 1u8 << shard;
            let holds = if reserve {
                self.enabled[shard] > self.settled[shard]
            } else {
                self.suspended & bit == 0
            };
            let fresh = (step.settle | step.resume | step.joining) & bit != 0;
            let old = self
                .rules
                .max_age
                .is_some_and(|age| !fresh && round - self.touched[shard] >= age);
            if holds && (step.reset & bit != 0 || old) {
                self.drop_hold(shard, &mut out);
                state = mix(state, 0x5005 ^ shard as u64);
            }
        }

        for shard in bits(step.resume) {
            self.suspended &= !(1 << shard);
            self.touched[shard] = round;
            state = mix(state, 0x7007 ^ shard as u64);
        }

        self.move_money(round);

        if reserve {
            for account in 0..ACCOUNTS {
                let held: u64 = self.grant.iter().map(|per_shard| per_shard[account]).sum();
                let free = self.balance[account].saturating_sub(held);
                self.pay(account, free, round);
            }
            for batch in step.enable {
                state = mix(state, self.reserve_for(batch, round));
            }
        } else {
            let active = self.created & !self.suspended;
            #[cfg(test)]
            let all = self.faulty(Fault::RegrantAll);
            #[cfg(not(test))]
            let all = false;
            let regranted = if all && (step.settle | step.resume | step.joining) != 0 {
                active
            } else {
                (step.settle | step.resume | step.joining) & active
            };
            self.set_grants(round, regranted, active & !regranted);
        }

        // The root covers the account part itself, not only what the shards
        // report.
        for account in 0..ACCOUNTS {
            let balance = self.balance[account];
            state = mix(mix(state, balance), self.owed[account]);
            state = mix(state, self.home[account] as u64);
            let mut held = 0;
            for shard in 0..MAX_SHARDS {
                held += self.grant[shard][account];
                state = mix(state, self.grant[shard][account]);
                state = mix(state, self.want[shard][account]);
                state = mix(state, self.pending[shard][account]);
                state = mix(state, self.asked_at[shard][account]);
            }
            if held > balance {
                self.violations.over_granted += 1;
            }
        }
        for shard in 0..MAX_SHARDS {
            state = mix(mix(state, self.settled[shard]), self.enabled[shard]);
            state = mix(state, self.touched[shard]);
        }
        let flags = self.created as u64 | (self.suspended as u64) << 8;
        self.root = mix(state, flags | (self.probes_done as u64) << 16);
        out
    }

    /// Reserves for the orders of `batch`; returns a digest of what was
    /// accepted.
    fn reserve_for(&mut self, batch: &Batch, round: u64) -> u64 {
        let orders = orders(batch, batch.probes & !self.probes_done);
        self.reserve(batch.clone(), orders, round)
    }

    fn reserve(&mut self, batch: Batch, orders: Vec<Order>, round: u64) -> u64 {
        let shard = batch.shard;
        assert_eq!(
            batch.height,
            self.settled[shard] + 1,
            "reserved for a micro-batch out of order"
        );
        let mut accepted = Vec::with_capacity(orders.len());
        let mut digest = mix(shard as u64, batch.height);
        for order in &orders {
            let account = order.account as usize;
            let fits = order.credit || {
                #[cfg(test)]
                let own = self.faulty(Fault::IgnoreHeld);
                #[cfg(not(test))]
                let own = false;
                let held: u64 = if own {
                    self.grant[shard][account]
                } else {
                    self.grant.iter().map(|per_shard| per_shard[account]).sum()
                };
                order.amount <= self.balance[account].saturating_sub(held)
            };
            if fits && !order.credit {
                self.grant[shard][account] += order.amount;
                self.left[shard][account] += order.amount;
            }
            digest = mix(digest, fits as u64);
            accepted.push(fits);
        }
        self.enabled[shard] = batch.height;
        self.touched[shard] = round;
        self.plan[shard] = Some(Enabled {
            batch,
            orders,
            accepted,
        });
        digest
    }

    /// Pays withdrawals and sets the grants of the shards in `regranted`;
    /// the shards in `others` keep theirs.
    fn set_grants(&mut self, round: u64, regranted: u8, others: u8) {
        let touched: Vec<usize> = bits(regranted).collect();
        let others: Vec<usize> = bits(others).collect();
        let active = (touched.len() + others.len()).max(1) as u64;
        for account in 0..ACCOUNTS {
            if touched.is_empty() && self.owed[account] == 0 {
                continue;
            }
            #[cfg(test)]
            let left_only = self.faulty(Fault::LeftOnly);
            #[cfg(not(test))]
            let left_only = false;
            let reserved: u64 = others
                .iter()
                .map(|&shard| {
                    if left_only {
                        self.left[shard][account]
                    } else {
                        self.grant[shard][account]
                    }
                })
                .sum();
            let mut free = match self.balance[account].checked_sub(reserved) {
                Some(free) => free,
                None => {
                    self.violations.over_reserved += 1;
                    0
                }
            };
            free = free.saturating_sub(self.pay(account, free, round));
            if touched.is_empty() {
                continue;
            }
            let share = self.balance[account] / active;
            if self.rules.mode == Mode::Equal {
                for &shard in &touched {
                    let grant = share.min(free);
                    self.grant[shard][account] = grant;
                    free -= grant;
                }
            } else {
                self.grant_by_demand(account, round, &touched, &others, free, share);
            }
            for &shard in &touched {
                self.left[shard][account] = self.grant[shard][account];
            }
        }
    }

    /// `Demand`: each touched shard gets twice what the account tried to
    /// spend there in its last micro-batch, as far as `free` goes; the home
    /// shard gets the rest. What another shard asked for earlier and did not
    /// get stays out of reach, so that it is there when that shard is settled.
    fn grant_by_demand(
        &mut self,
        account: usize,
        round: u64,
        touched: &[usize],
        others: &[usize],
        free: u64,
        share: u64,
    ) {
        let mut rest = free;
        for &shard in touched {
            let want = self.want[shard][account];
            // This shard's ask keeps its place in the queue while it waits.
            let since = match self.asked_at[shard][account] {
                0 => round,
                since => since,
            };
            #[cfg(test)]
            let queue = !self.faulty(Fault::NoQueue);
            #[cfg(not(test))]
            let queue = true;
            let aside: u64 = others
                .iter()
                .filter(|&&other| {
                    let theirs = self.asked_at[other][account];
                    self.pending[other][account] > 0 && (!queue || (theirs, other) < (since, shard))
                })
                .map(|&other| self.pending[other][account])
                .sum();
            let grant = rest.saturating_sub(aside).min(want.saturating_mul(2));
            self.grant[shard][account] = grant;
            rest -= grant;
            let pending = want.saturating_sub(grant);
            self.pending[shard][account] = pending;
            self.asked_at[shard][account] = if pending > 0 { since } else { 0 };
        }
        let waiting: u64 = others
            .iter()
            .map(|&other| self.pending[other][account])
            .sum();
        let mut rest = rest.saturating_sub(waiting);
        let home = self.home[account] as usize;
        if touched.contains(&home) {
            let cap = self.balance[account] / 100 * self.rules.home_cap;
            let extra = cap.saturating_sub(self.grant[home][account]).min(rest);
            self.grant[home][account] += extra;
            let pending = self.want[home][account].saturating_sub(self.grant[home][account]);
            self.pending[home][account] = pending;
            if pending == 0 {
                self.asked_at[home][account] = 0;
            }
        } else if !others.contains(&home) {
            // No home yet, or the home is suspended: an equal share each.
            for &shard in touched {
                let extra = share.saturating_sub(self.grant[shard][account]).min(rest);
                self.grant[shard][account] += extra;
                rest -= extra;
            }
        }
        // Otherwise the rest waits, unreserved, for the home shard.
    }

    /// Sum over all accounts of the balance, and of what the shards hold.
    pub fn totals(&self) -> (u64, u64) {
        let held = self.held().iter().sum();
        (self.balance.iter().sum(), held)
    }

    /// What each shard holds, summed over all accounts.
    pub fn held(&self) -> [u64; MAX_SHARDS] {
        let mut held = [0; MAX_SHARDS];
        for (shard, total) in held.iter_mut().enumerate() {
            *total = self.grant[shard].iter().sum();
        }
        held
    }
}

#[cfg(test)]
mod tests;
