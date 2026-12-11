//! Tests of the ledger's rules, without consensus.
//!
//! The scripted tests show each rule on one account. The random schedules
//! run three nodes that execute at different moments through stops, voids,
//! resets and new shards, and compare them after every round. The last test
//! breaks each rule in turn and requires that the schedules notice.

use super::*;

const MARKETS_OF: [&[usize]; MAX_SHARDS] = [&[0, 1], &[2, 3], &[4, 5], &[6, 7]];
const CLEAN: Violations = Violations {
    overdrawn: 0,
    over_reserved: 0,
    over_granted: 0,
    beyond_grant: 0,
};
const ACCOUNT: usize = 77;
const PERCENT: u64 = START_BALANCE / 100;

/// The rules of `mode`, without deposits and withdrawals.
fn quiet(mode: Mode) -> Rules {
    Rules {
        transfers: false,
        ..Rules::of(mode)
    }
}

fn batch(shard: usize, height: u64, orders: u32) -> Batch {
    Batch {
        shard,
        height,
        markets: MARKETS_OF[shard].to_vec(),
        orders,
        probes: 0,
    }
}

fn settle(ledger: &mut Ledger, round: u64, settle: u8) -> Applied {
    ledger.apply(&Step {
        round,
        settle,
        ..Step::default()
    })
}

/// Executes the next micro-batch of `shard`, with random orders.
fn run(ledger: &mut Ledger, shard: usize) {
    let height = ledger.executed(shard) + 1;
    ledger.execute(shard, Some(&batch(shard, height, 40)));
}

/// Executes one micro-batch of `shard` that holds only the given debits;
/// returns which of them fitted the shard's grant.
fn spend(ledger: &mut Ledger, shard: usize, debits: &[(usize, u64)]) -> Vec<bool> {
    assert!(ledger.can_execute(shard));
    let height = ledger.executed[shard] + 1;
    let mut fills = Vec::new();
    let mut tried = BTreeMap::new();
    let mut fitted = Vec::new();
    for &(account, debit) in debits {
        *tried.entry(account as u32).or_default() += debit;
        let fits = debit <= ledger.left[shard][account];
        if fits {
            ledger.left[shard][account] -= debit;
            fills.push(Fill {
                account: account as u32,
                debit,
                credit: 0,
            });
        }
        fitted.push(fits);
    }
    ledger.executed[shard] = height;
    ledger.in_flight[shard] = Some(Executed {
        height,
        fills,
        tried,
        probes_hit: 0,
        before: Vec::new(),
        hash: mix(shard as u64, height),
    });
    fitted
}

/// Reserves, as round `round` would, for a micro-batch of `shard` that holds
/// only the given debits; returns which of them the round accepted.
fn reserve(ledger: &mut Ledger, round: u64, shard: usize, debits: &[(usize, u64)]) -> Vec<bool> {
    let height = ledger.settled[shard] + 1;
    let orders = debits
        .iter()
        .map(|&(account, amount)| Order {
            market: MARKETS_OF[shard][0],
            account: account as u32,
            amount,
            spend: amount,
            credit: false,
            probe: None,
        })
        .collect();
    ledger.reserve(batch(shard, height, 0), orders, round);
    let plan = ledger.plan[shard].as_ref().expect("just reserved");
    plan.accepted.clone()
}

/// Two shards at different speeds, one of them stopped for a while, and
/// every micro-batch of the slow one settled a round after it was executed:
/// no account is ever overdrawn and grants never exceed balances.
#[test]
fn uneven_shards_never_overdraw() {
    let mut ledger = Ledger::new(Rules::of(Mode::Equal), 2);
    for round in 1..=900u64 {
        // Shard 0 executes and is settled in every round.
        run(&mut ledger, 0);
        let mut settled = 1u8;
        // Shard 1 is stopped for rounds 300..600. Otherwise it executes in
        // one round and is settled in a later one, so its micro-batch is in
        // flight while shard 0's grant is set again.
        let live = !(300..600).contains(&round);
        if live && round % 3 == 0 && ledger.can_execute(1) {
            run(&mut ledger, 1);
        } else if live && round % 3 == 2 && ledger.in_flight(1) {
            settled |= 2;
        }
        settle(&mut ledger, round, settled);
        let (balance, held) = ledger.totals();
        assert!(
            held <= balance,
            "round {round}: {held} held, {balance} in balances"
        );
    }
    assert_eq!(ledger.violations, CLEAN);
    assert!(ledger.settled(0) > ledger.settled(1));
    assert!(ledger.settled(1) > 100);
}

/// Splitting all that is free among all shards at every round (the sketch
/// of PL57) would hand shard 0 the money shard 1 is spending. The rule
/// keeps shard 1's grant reserved while its micro-batch is in flight.
#[test]
fn a_grant_in_flight_is_not_given_out_again() {
    let half = START_BALANCE / 2;
    let mut ledger = Ledger::new(quiet(Mode::Equal), 2);
    // Shard 1 spends its whole grant; that micro-batch stays in flight.
    assert_eq!(spend(&mut ledger, 1, &[(ACCOUNT, half)]), [true]);
    assert_eq!(spend(&mut ledger, 0, &[(ACCOUNT, half)]), [true]);
    // The round settles shard 0 only. Nothing is free: the other half is
    // reserved for shard 1, so shard 0 gets no new grant.
    settle(&mut ledger, 1, 0b01);
    assert_eq!(ledger.grant[0][ACCOUNT], 0);
    assert_eq!(spend(&mut ledger, 0, &[(ACCOUNT, half / 2)]), [false]);
    settle(&mut ledger, 2, 0b01);
    settle(&mut ledger, 3, 0b10);
    assert_eq!(ledger.violations, CLEAN);
    assert_eq!(ledger.balance[ACCOUNT], 0);
}

/// A shard does not execute before the round that creates it is applied.
#[test]
fn a_shard_waits_for_the_round_that_creates_it() {
    let mut ledger = Ledger::new(quiet(Mode::Equal), 1);
    assert!(!ledger.can_execute(1));
    run(&mut ledger, 0);
    ledger.apply(&Step {
        round: 1,
        settle: 0b01,
        joining: 0b10,
        ..Step::default()
    });
    assert!(ledger.can_execute(1));
    assert_eq!(ledger.violations, CLEAN);
}

/// A node that executes a micro-batch before applying a round that does
/// not settle it, and a node that does it the other way round, end in the
/// same state.
#[test]
fn order_of_arrival_does_not_matter() {
    let mut early = Ledger::new(Rules::of(Mode::Equal), 2);
    let mut late = Ledger::new(Rules::of(Mode::Equal), 2);
    for round in 1..=300u64 {
        // Both nodes: shard 0 executes, then the round settles shard 0
        // and, every other round, the micro-batch of shard 1 in flight.
        let settled = 1 | if round % 2 == 0 { 2 } else { 0 };
        for ledger in [&mut early, &mut late] {
            run(ledger, 0);
        }
        // `early` executes the next micro-batch of shard 1 before the
        // round when it may, `late` only after it.
        if early.can_execute(1) {
            run(&mut early, 1);
        }
        settle(&mut early, round, settled);
        settle(&mut late, round, settled);
        if late.can_execute(1) {
            run(&mut late, 1);
        }
        if early.can_execute(1) {
            run(&mut early, 1);
        }
        assert_eq!(early.root(), late.root(), "round {round}");
        assert_eq!(early.grant, late.grant, "round {round}");
        assert_eq!(early.balance, late.balance, "round {round}");
    }
    assert_eq!(early.books, late.books);
    assert_eq!(early.violations, CLEAN);
    assert!(early.settled(1) > 100);
}

/// `Demand`: an order larger than the shard's grant is not accepted at once,
/// but the shard is given what the account asked for as soon as the other
/// shard has been settled, and the order then goes through.
#[test]
fn a_shard_gets_what_the_account_asked_for() {
    let most = 80 * PERCENT;
    let mut ledger = Ledger::new(quiet(Mode::Demand), 2);
    // Each shard starts with half, so the order does not fit.
    assert_eq!(spend(&mut ledger, 0, &[(ACCOUNT, most)]), [false]);
    spend(&mut ledger, 1, &[]);
    // Shard 0 asks. The other half is still with shard 1.
    settle(&mut ledger, 1, 0b01);
    assert_eq!(ledger.pending[0][ACCOUNT], most - START_BALANCE / 2);
    // Shard 1 is settled: it keeps nothing the account does not use there.
    settle(&mut ledger, 2, 0b10);
    assert_eq!(ledger.grant[1][ACCOUNT], 0);
    // This micro-batch still runs under the grant of round 1.
    assert_eq!(spend(&mut ledger, 0, &[(ACCOUNT, most)]), [false]);
    settle(&mut ledger, 3, 0b01);
    assert_eq!(spend(&mut ledger, 0, &[(ACCOUNT, most)]), [true]);
    settle(&mut ledger, 4, 0b01);
    assert_eq!(ledger.balance[ACCOUNT], START_BALANCE - most);
    assert_eq!(ledger.violations, CLEAN);
}

/// An account asks each of two shards, in turn, for 80% of its balance.
/// Returns whether one of the two orders was accepted within 40 rounds.
fn two_asks(fault: Fault) -> bool {
    let most = 80 * PERCENT;
    let mut ledger = Ledger::new(quiet(Mode::Demand), 2);
    ledger.fault = fault;
    for round in 1..=40u64 {
        let shard = (round % 2) as usize;
        if spend(&mut ledger, shard, &[(ACCOUNT, most)])[0] {
            assert_eq!(ledger.violations, CLEAN);
            return true;
        }
        settle(&mut ledger, round, 1 << shard);
    }
    false
}

/// `Demand`: two shards that ask for more than the balance together do not
/// block each other. The one that asked first is served.
#[test]
fn asks_are_served_oldest_first() {
    assert!(two_asks(Fault::None));
    assert!(!two_asks(Fault::NoQueue), "the queue is what decides");
}

/// `Demand`: a shard that is no longer settled keeps its grants until the
/// maximum age, and not longer.
#[test]
fn a_stopped_shard_gives_back_after_the_maximum_age() {
    let most = 80 * PERCENT;
    let rules = quiet(Mode::Demand);
    let age = rules.max_age.expect("demand has a maximum age");
    let mut ledger = Ledger::new(rules, 2);
    let mut accepted_at = None;
    for round in 1..=2 * age {
        if spend(&mut ledger, 0, &[(ACCOUNT, most)])[0] {
            accepted_at = Some(round);
            break;
        }
        // Shard 1 is never settled.
        let applied = settle(&mut ledger, round, 0b01);
        assert_eq!(applied.suspended != 0, round == age, "round {round}");
    }
    // The grant set by the round that suspends shard 1 is spent in the
    // micro-batch after it.
    assert_eq!(accepted_at, Some(age + 1));
    assert_eq!(ledger.suspended(), 0b10);
    assert_eq!(ledger.held()[1], 0);
    assert_eq!(ledger.violations, CLEAN);
}

/// A node that executed a micro-batch whose hold was then taken back ends
/// in the same state as a node that never executed it, and both execute it
/// again after the shard resumes.
#[test]
fn a_void_execution_leaves_no_trace() {
    let rules = Rules {
        max_age: Some(5),
        ..Rules::of(Mode::Demand)
    };
    let mut early = Ledger::new(rules, 2);
    let mut late = Ledger::new(rules, 2);
    run(&mut early, 1);
    for round in 1..=5u64 {
        run(&mut early, 0);
        run(&mut late, 0);
        let voided = settle(&mut early, round, 0b01).voided;
        assert!(settle(&mut late, round, 0b01).voided.is_empty());
        assert_eq!(
            voided.as_slice(),
            if round == 5 { &[(1, 1)][..] } else { &[] }
        );
        assert_eq!(early.root(), late.root(), "round {round}");
    }
    assert_eq!(early.books, late.books);
    assert_eq!(early.market_seq, late.market_seq);
    assert_eq!(early.executed(1), 0);

    for ledger in [&mut early, &mut late] {
        run(ledger, 0);
        ledger.apply(&Step {
            round: 6,
            settle: 0b01,
            resume: 0b10,
            ..Step::default()
        });
        run(ledger, 0);
        run(ledger, 1);
        settle(ledger, 7, 0b11);
        assert_eq!(ledger.violations, CLEAN);
    }
    assert_eq!(early.root(), late.root());
    assert_eq!(early.books, late.books);
    assert_eq!(early.settled(1), 1);
}

/// `Reserve`: whatever is free can be used in any shard, and the same money
/// is never reserved twice.
#[test]
fn what_is_free_can_be_used_in_any_shard() {
    let mut ledger = Ledger::new(quiet(Mode::Reserve), 2);
    // 95% in shard 0 while shard 1 reserves 1% for the same account.
    assert_eq!(reserve(&mut ledger, 1, 1, &[(ACCOUNT, PERCENT)]), [true]);
    assert_eq!(
        reserve(&mut ledger, 1, 0, &[(ACCOUNT, 95 * PERCENT)]),
        [true]
    );
    ledger.execute(0, None);
    ledger.execute(1, None);
    // Shard 1 is settled and has spent its 1%. Shard 0 still holds 95%, so
    // 4% is free: an order of 5% does not fit, one of 4% does.
    settle(&mut ledger, 2, 0b10);
    let second = [(ACCOUNT, 5 * PERCENT), (ACCOUNT, 4 * PERCENT)];
    assert_eq!(reserve(&mut ledger, 2, 1, &second), [false, true]);
    settle(&mut ledger, 3, 0b01);
    ledger.execute(1, None);
    settle(&mut ledger, 4, 0b10);
    assert_eq!(ledger.balance[ACCOUNT], 0);
    assert_eq!(ledger.violations, CLEAN);
    assert_eq!(ledger.stats.locked_out, 0);
}

/// `Reserve`: a reservation that is not settled returns at the maximum age.
/// The execution is void and the micro-batch waits to be reserved for again.
#[test]
fn a_reservation_expires() {
    let most = 80 * PERCENT;
    let rules = Rules {
        max_age: Some(5),
        ..quiet(Mode::Reserve)
    };
    let mut ledger = Ledger::new(rules, 2);
    assert_eq!(reserve(&mut ledger, 1, 1, &[(ACCOUNT, most)]), [true]);
    ledger.execute(1, None);
    // While shard 1 holds the reservation, shard 0 cannot use the money.
    assert_eq!(reserve(&mut ledger, 1, 0, &[(ACCOUNT, most)]), [false]);
    ledger.execute(0, None);
    settle(&mut ledger, 2, 0b01);
    for round in 3..=5u64 {
        let applied = settle(&mut ledger, round, 0);
        assert_eq!(applied.expired, 0, "round {round}");
    }
    let applied = settle(&mut ledger, 6, 0);
    assert_eq!(applied.expired, 0b10);
    assert_eq!(applied.voided, [(1, 1)]);
    assert_eq!(ledger.held()[1], 0);
    assert_eq!((ledger.enabled(1), ledger.executed(1)), (0, 0));
    assert!(!ledger.can_execute(1));
    // Now shard 0 gets it, and shard 1's micro-batch, reserved for again,
    // does not.
    assert_eq!(reserve(&mut ledger, 6, 0, &[(ACCOUNT, most)]), [true]);
    assert_eq!(reserve(&mut ledger, 6, 1, &[(ACCOUNT, most)]), [false]);
    ledger.execute(0, None);
    ledger.execute(1, None);
    settle(&mut ledger, 7, 0b11);
    assert_eq!(ledger.balance[ACCOUNT], START_BALANCE - most);
    assert_eq!(ledger.violations, CLEAN);
}

/// A withdrawal is paid from what no shard holds, never from a grant, and
/// before any grant is set again.
#[test]
fn a_withdrawal_never_takes_what_a_shard_holds() {
    let mut ledger = Ledger::new(quiet(Mode::Demand), 2);
    ledger.owed[ACCOUNT] = 60 * PERCENT;
    ledger.owed_since[ACCOUNT] = 1;
    // A round that touches no shard can pay nothing: each shard holds half.
    settle(&mut ledger, 1, 0);
    assert_eq!(ledger.balance[ACCOUNT], START_BALANCE);
    // Shard 0 is settled. Its half goes to the withdrawal, not back to it.
    spend(&mut ledger, 0, &[]);
    settle(&mut ledger, 2, 0b01);
    assert_eq!(ledger.balance[ACCOUNT], 50 * PERCENT);
    assert_eq!(ledger.owed[ACCOUNT], 10 * PERCENT);
    assert_eq!(ledger.grant[0][ACCOUNT], 0);
    // Shard 1 is settled: the rest is paid.
    spend(&mut ledger, 1, &[]);
    settle(&mut ledger, 3, 0b10);
    assert_eq!(ledger.owed[ACCOUNT], 0);
    assert_eq!(ledger.balance[ACCOUNT], 40 * PERCENT);
    assert_eq!(ledger.stats.withdrawals, 1);
    assert_eq!(ledger.stats.withdrawal_longest, 2);
    assert_eq!(ledger.violations, CLEAN);
}

/// A single shard checks every order against the balance itself.
#[test]
fn a_single_shard_needs_no_grant() {
    let mut ledger = Ledger::new(Rules::of(Mode::Single), 1);
    let mut probes = 0;
    for height in 1..=200u64 {
        let mut next = batch(0, height, 40);
        next.markets = (0..MARKETS).collect();
        next.probes = 0b0010_1111;
        probes |= ledger.execute(0, Some(&next)).probes_hit;
    }
    // Probes 0, 1, 2, 3 and 5 are for shard 0, and each is accepted once.
    assert_eq!(probes, 0b0010_1111);
    assert_eq!(ledger.balance[1], START_BALANCE - 80 * PERCENT);
    assert_eq!(ledger.violations, CLEAN);
    assert_eq!(ledger.stats.locked_out, 0);
    assert!(ledger.stats.withdrawals > 50);
    assert_eq!(ledger.stats.withdrawal_longest, 0);
}

#[derive(Clone, Copy, Default, Debug)]
struct Tally {
    settled: u64,
    voided: u64,
    suspended: u64,
    expired: u64,
    resumed: u64,
    resets: u64,
    created: u64,
    locked_out: u64,
    withdrawals: u64,
    longest_wait: u64,
}

impl Tally {
    fn add(&mut self, other: Tally) {
        self.settled += other.settled;
        self.voided += other.voided;
        self.suspended += other.suspended;
        self.expired += other.expired;
        self.resumed += other.resumed;
        self.resets += other.resets;
        self.created += other.created;
        self.locked_out += other.locked_out;
        self.withdrawals += other.withdrawals;
        self.longest_wait = self.longest_wait.max(other.longest_wait);
    }
}

/// Three nodes that see the same decisions and execute at different moments:
/// node 0 as early as it may, node 1 only when a round needs it, node 2 at
/// random. Shards stop deciding, and stop being settled, for random spells.
struct Net {
    nodes: [Ledger; 3],
    /// Micro-batches each shard has decided.
    decided: [u64; MAX_SHARDS],
    /// Resets of each shard: micro-batches decided after one are new ones.
    epoch: [u64; MAX_SHARDS],
    deciding: [bool; MAX_SHARDS],
    settling: [bool; MAX_SHARDS],
    seed: u64,
    random: u64,
    tally: Tally,
}

impl Net {
    fn new(rules: Rules, fault: Fault, seed: u64) -> Self {
        let node = || {
            let mut ledger = Ledger::new(rules, 3);
            ledger.fault = fault;
            ledger
        };
        Self {
            nodes: [node(), node(), node()],
            decided: [0; MAX_SHARDS],
            epoch: [0; MAX_SHARDS],
            deciding: [true; MAX_SHARDS],
            settling: [true; MAX_SHARDS],
            seed,
            random: mix(seed, 0xfeed),
            tally: Tally::default(),
        }
    }

    fn roll(&mut self, below: u64) -> u64 {
        self.random = mix(self.random, 0x51);
        self.random % below
    }

    fn batch(&self, shard: usize, height: u64) -> Batch {
        let era = (shard as u64) << 32 | self.epoch[shard];
        let salt = mix(mix(self.seed, era), height);
        Batch {
            shard,
            height,
            markets: MARKETS_OF[shard].to_vec(),
            orders: 10 + (salt % 30) as u32,
            probes: if salt.is_multiple_of(8) {
                (salt >> 8) as u8
            } else {
                0
            },
        }
    }

    fn ready(&self, node: usize, shard: usize) -> bool {
        let ledger = &self.nodes[node];
        ledger.can_execute(shard)
            && (ledger.mode() == Mode::Reserve || self.decided[shard] > ledger.executed(shard))
    }

    fn execute(&mut self, node: usize, shard: usize) -> Result<(), String> {
        if !self.nodes[node].can_execute(shard) {
            return Err(format!(
                "node {node} cannot execute the micro-batch of shard {shard} a round settles"
            ));
        }
        let reserve = self.nodes[node].mode() == Mode::Reserve;
        let next = self.nodes[node].executed(shard) + 1;
        let batch = (!reserve).then(|| self.batch(shard, next));
        self.nodes[node].execute(shard, batch.as_ref());
        Ok(())
    }

    fn round(&mut self, round: u64, join_at: u64) -> Result<(), String> {
        let reserve = self.nodes[0].mode() == Mode::Reserve;
        let created = self.nodes[0].created();
        for shard in bits(created) {
            if self.roll(40) == 0 {
                self.deciding[shard] = !self.deciding[shard];
            }
            if self.roll(60) == 0 {
                self.settling[shard] = !self.settling[shard];
            }
            let ahead = self.decided[shard] - self.nodes[0].settled(shard);
            if self.deciding[shard] && ahead < 3 && self.roll(10) < 7 {
                self.decided[shard] += 1;
            }
        }
        for shard in 0..MAX_SHARDS {
            if self.ready(0, shard) {
                self.execute(0, shard)?;
            }
            if self.ready(2, shard) && self.roll(2) == 0 {
                self.execute(2, shard)?;
            }
        }

        // The proposer of the round knows what node 0 knows.
        let suspended = self.nodes[0].suspended();
        let (mut settle, mut resume, mut reset) = (0u8, 0u8, 0u8);
        for shard in bits(created) {
            let bit = 1u8 << shard;
            if self.nodes[0].in_flight(shard) && self.settling[shard] && self.roll(10) < 8 {
                settle |= bit;
            }
            if suspended & bit != 0 && self.deciding[shard] && self.roll(4) == 0 {
                resume |= bit;
            }
            if self.roll(400) == 0 {
                reset |= bit;
            }
        }
        let joining = if round == join_at {
            1u8 << created.count_ones()
        } else {
            0
        };
        let mut enable = Vec::new();
        if reserve {
            for shard in bits(created & !reset) {
                let settles = settle & (1 << shard) != 0;
                let settled = self.nodes[0].settled(shard) + u64::from(settles);
                let idle = settles || self.nodes[0].enabled(shard) == self.nodes[0].settled(shard);
                if idle && self.decided[shard] > settled && self.roll(10) < 8 {
                    enable.push(self.batch(shard, settled + 1));
                }
            }
        }
        let enabling = enable.iter().fold(0u8, |mask, b| mask | 1 << b.shard);
        if !self.nodes[0].admits(settle, resume, enabling) {
            return Err(format!(
                "round {round}: the rules refuse what an honest proposer built"
            ));
        }

        for node in 0..3 {
            for shard in bits(settle) {
                if !self.nodes[node].in_flight(shard) {
                    self.execute(node, shard)?;
                }
            }
        }
        let step = Step {
            round,
            settle,
            resume,
            joining,
            reset,
            enable: &enable,
        };
        let mut seen = Applied::default();
        for (node, ledger) in self.nodes.iter_mut().enumerate() {
            let applied = ledger.apply(&step);
            if node == 0 {
                seen = applied;
            }
        }
        // A reset drops what the shard decided and did not get settled.
        for shard in bits(reset) {
            self.decided[shard] = self.nodes[0].settled(shard);
            self.epoch[shard] += 1;
        }

        let first = &self.nodes[0];
        for (node, ledger) in self.nodes.iter().enumerate() {
            if ledger.violations != CLEAN {
                return Err(format!(
                    "round {round}: node {node}: {:?}",
                    ledger.violations
                ));
            }
            if ledger.root() != first.root() {
                return Err(format!("round {round}: node {node} has another root"));
            }
            if ledger.balance != first.balance || ledger.grant != first.grant {
                return Err(format!("round {round}: node {node} has other accounts"));
            }
        }
        // The ledger's own check, made again from outside.
        for account in 0..ACCOUNTS {
            let held: u64 = first.grant.iter().map(|per_shard| per_shard[account]).sum();
            if held > first.balance[account] || first.owed[account] > first.balance[account] {
                return Err(format!("round {round}: account {account} is overcommitted"));
            }
        }

        self.tally.settled += settle.count_ones() as u64;
        self.tally.resumed += resume.count_ones() as u64;
        self.tally.resets += reset.count_ones() as u64;
        self.tally.created += joining.count_ones() as u64;
        self.tally.voided += seen.voided.len() as u64;
        self.tally.suspended += seen.suspended.count_ones() as u64;
        self.tally.expired += seen.expired.count_ones() as u64;
        Ok(())
    }
}

/// Plays `rounds` rounds of a random schedule; fails at the first round
/// after which the nodes differ or a rule is broken.
fn play(rules: Rules, fault: Fault, seed: u64, rounds: u64) -> Result<Tally, String> {
    let mut net = Net::new(rules, fault, seed);
    let join_at = 50 + seed % 100;
    for round in 1..=rounds {
        net.round(round, join_at)?;
    }
    let mut tally = net.tally;
    tally.locked_out = net.nodes.iter().map(|n| n.stats.locked_out).sum();
    tally.withdrawals = net.nodes[0].stats.withdrawals;
    tally.longest_wait = net.nodes[0].stats.withdrawal_longest;
    Ok(tally)
}

fn survey(rules: Rules) -> Tally {
    let mut total = Tally::default();
    for seed in 0..24 {
        match play(rules, Fault::None, seed, 1_000) {
            Ok(tally) => total.add(tally),
            Err(error) => panic!("{:?}, seed {seed}: {error}", rules.mode),
        }
    }
    println!("{:?} {:?}: {total:?}", rules.mode, rules.max_age);
    assert!(total.settled > 10_000, "{total:?}");
    assert!(total.created == 24 && total.resets > 50, "{total:?}");
    assert!(total.voided > 20 && total.withdrawals > 5_000, "{total:?}");
    total
}

#[test]
fn random_schedules_with_equal_grants() {
    let total = survey(Rules::of(Mode::Equal));
    assert!(total.resumed > 50, "{total:?}");
    let aged = survey(Rules {
        max_age: Some(25),
        ..Rules::of(Mode::Equal)
    });
    assert!(aged.suspended > total.suspended, "{aged:?}");
}

#[test]
fn random_schedules_with_grants_by_demand() {
    let total = survey(Rules::of(Mode::Demand));
    assert!(total.suspended > 100 && total.resumed > 100, "{total:?}");
    survey(Rules {
        home_cap: 70,
        ..Rules::of(Mode::Demand)
    });
}

#[test]
fn random_schedules_with_reservations() {
    let total = survey(Rules::of(Mode::Reserve));
    assert!(total.expired > 100, "{total:?}");
}

/// Each rule, broken on purpose, is noticed by the random schedules.
#[test]
fn every_broken_rule_is_noticed() {
    let equal = Rules::of(Mode::Equal);
    let demand = Rules::of(Mode::Demand);
    let reserve = Rules::of(Mode::Reserve);
    for (rules, fault) in [
        (equal, Fault::LeftOnly),
        (equal, Fault::RegrantAll),
        (equal, Fault::KeepVoid),
        (equal, Fault::PayFromHeld),
        (demand, Fault::LeftOnly),
        (demand, Fault::RegrantAll),
        (demand, Fault::KeepVoid),
        (demand, Fault::NoUndo),
        (demand, Fault::PayFromHeld),
        (reserve, Fault::KeepVoid),
        (reserve, Fault::NoUndo),
        (reserve, Fault::IgnoreHeld),
        (reserve, Fault::PayFromHeld),
    ] {
        let noticed = (0..12)
            .filter(|&seed| play(rules, fault, seed, 600).is_err())
            .count();
        println!(
            "{:?} with {fault:?}: noticed in {noticed} of 12",
            rules.mode
        );
        assert!(
            noticed > 0,
            "{:?} with {fault:?} went unnoticed",
            rules.mode
        );
    }
}

/// `admits` is what voters reject a round with. It must say no to each kind
/// of round that breaks a rule, not only yes to the rounds that keep them.
#[test]
fn a_round_that_breaks_a_rule_is_not_admitted() {
    for mode in [Mode::Equal, Mode::Demand, Mode::Reserve] {
        // A shard that does not exist.
        let ledger = Ledger::new(quiet(mode), 2);
        assert!(ledger.admits(0, 0, 0));
        assert!(!ledger.admits(0b100, 0, 0));
        assert!(!ledger.admits(0, 0b100, 0));
        assert!(!ledger.admits(0, 0, 0b100));
    }
    assert!(!Ledger::new(quiet(Mode::Single), 1).admits(0, 0, 0));

    // Standing grants.
    let rules = Rules {
        max_age: Some(2),
        ..quiet(Mode::Demand)
    };
    let mut ledger = Ledger::new(rules, 2);
    assert!(!ledger.admits(0, 0, 0b01), "a reservation");
    assert!(
        !ledger.admits(0, 0b01, 0),
        "a shard that is not stopped resumes"
    );
    run(&mut ledger, 0);
    settle(&mut ledger, 1, 0b01);
    settle(&mut ledger, 2, 0);
    assert_eq!(ledger.suspended, 0b10);
    assert!(ledger.admits(0, 0b10, 0));
    assert!(!ledger.admits(0b10, 0, 0), "a stopped shard is settled");
    assert!(
        !ledger.admits(0, 0b11, 0),
        "a shard that is not stopped resumes"
    );

    // Reservations.
    let mut ledger = Ledger::new(quiet(Mode::Reserve), 2);
    assert!(!ledger.admits(0b01, 0, 0), "settled without a reservation");
    assert!(!ledger.admits(0, 0b01, 0), "a shard resumes");
    assert!(ledger.admits(0, 0, 0b01));
    ledger.apply(&Step {
        round: 1,
        enable: &[batch(0, 1, 40)],
        ..Step::default()
    });
    assert!(!ledger.admits(0, 0, 0b01), "a second reservation");
    assert!(!ledger.admits(0b10, 0, 0), "settled without a reservation");
    assert!(ledger.admits(0b01, 0, 0b01));
}
