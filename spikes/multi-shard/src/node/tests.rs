//! Two nodes are given the same decisions in different orders, with no
//! consensus engine in between. They must end with the same root after every
//! round.

use super::*;
use crate::check;

/// Orders in each market of a micro-batch.
const ORDERS: u32 = 4;

fn node(id: usize, mode: Mode, max_age: Option<u64>, script: Vec<Command>) -> Node {
    let rules = Rules {
        max_age,
        ..Rules::of(mode)
    };
    let plan = Plan {
        shards: 1,
        orders: ORDERS,
        script,
        joiners: Vec::new(),
        committee: 4,
        rules,
        checked: true,
        saboteur: None,
        pacing: Pacing::Proposer,
        early: None,
        odd: None,
        late: None,
        slack: Duration::ZERO,
    };
    let pace = Duration::from_millis(200);
    Node::new(id, plan, Arc::new(Shared::new(pace, pace)))
}

impl Node {
    fn shard_decides(&self, shard: usize, start: usize, height: u64, take: bool) {
        self.on_decided(shard, start, height, value::batch(ORDERS, take, 0));
    }

    fn round_decides(&self, round: u64, settle: u8, second: u8, command: u8) {
        self.on_decided(SETTLE, 0, round, value::round(settle, second, command));
    }

    fn has_executed(&self, shard: usize, height: u64) -> bool {
        let inner = self.inner.lock().expect("node lock");
        inner
            .journal
            .executed
            .iter()
            .any(|&(_, s, h)| (s, h) == (shard, height))
    }

    fn taken_at(&self) -> Option<u64> {
        let inner = self.inner.lock().expect("node lock");
        inner.table.moved.as_ref().and_then(|moved| moved.taken_at)
    }

    fn roots(&self) -> Vec<(u64, u64)> {
        let journal = self.report().journal;
        journal
            .rounds
            .iter()
            .map(|&(_, r, root)| (r, root))
            .collect()
    }
}

fn same_history(a: &Node, b: &Node, rounds: u64) {
    assert_eq!(
        a.report().applied,
        rounds,
        "node 0 did not apply every round"
    );
    assert_eq!(
        b.report().applied,
        rounds,
        "node 1 did not apply every round"
    );
    assert_eq!(a.roots(), b.roots(), "the nodes disagree on a root");
    for node in [a, b] {
        let report = node.report();
        assert_eq!(report.journal.stuck_at, None);
        assert_eq!(report.violations, Violations::default());
        for market in 0..MARKETS {
            assert!(
                check::market_unbroken(&report.journal, market),
                "node {}: the history of market {market} is broken",
                node.id
            );
        }
    }
}

/// Rounds 1 to 6 settle shard 0; round 6 splits markets 4 to 7 off to shard
/// 1, which shard 0 matches up to its micro-batch 15.
fn split(node: &Node, shard_0_decides: u64) {
    for height in 1..=shard_0_decides {
        node.shard_decides(0, 0, height, false);
    }
    for round in 1..=5 {
        node.round_decides(round, 0b01, 0, 0);
    }
    node.round_decides(6, 0b01, 0, 1);
}

/// The new shard takes the markets over while the last micro-batch the old
/// shard matched them in is executed and not settled. That execution then
/// becomes void and is done again. A node that has the take-over early must
/// not let the new shard go on from books that are taken back.
#[test]
fn markets_change_shard_only_after_the_old_shard_is_settled() {
    let script = || vec![Command::Split(vec![4, 5, 6, 7])];
    let early = node(0, Mode::Demand, Some(3), script());
    let late = node(1, Mode::Demand, Some(3), script());

    for node in [&early, &late] {
        split(node, 15);
        for height in 1..=8 {
            node.shard_decides(1, 0, height, false);
        }
        for round in 7..=14 {
            node.round_decides(round, 0b11, 0, 0);
        }
        // Shard 0 has executed micro-batch 15, the last with the markets
        // that move, and no round has settled it.
        assert!(node.has_executed(0, 15));
    }

    early.shard_decides(1, 0, 9, true);
    assert_eq!(early.taken_at(), Some(9));
    assert!(
        !early.has_executed(1, 9),
        "the new shard matched the markets before the old one was settled"
    );

    for node in [&early, &late] {
        // Three rounds settle nothing: at the third, what both shards hold
        // returns and micro-batch 15 of shard 0 is void.
        for round in 15..=17 {
            node.round_decides(round, 0, 0, 0);
        }
        let voided = node.report().journal.voided;
        assert!(voided.iter().any(|&(_, s, h)| (s, h) == (0, 15)));
        node.round_decides(18, 0, 0b11, 0);
        assert!(!node.has_executed(1, 9));
    }

    late.shard_decides(1, 0, 9, true);

    for node in [&early, &late] {
        node.round_decides(19, 0b01, 0, 0);
        assert!(node.has_executed(1, 9));
        node.round_decides(20, 0b10, 0, 0);
    }
    same_history(&early, &late, 20);
}

/// The same with reservations, the way of sharing collateral that is put
/// forward. A round reserves for the take-over micro-batch while the old
/// shard's last micro-batch with the markets is executed and not settled;
/// that reservation then expires and the execution is void. One node has
/// every decision of the shards early, the other just in time.
#[test]
fn reserved_markets_change_shard_only_after_the_old_shard_is_settled() {
    let script = || vec![Command::Split(vec![4, 5, 6, 7])];
    let early = node(0, Mode::Reserve, Some(3), script());
    let late = node(1, Mode::Reserve, Some(3), script());

    for height in 1..=15 {
        early.shard_decides(0, 0, height, false);
    }
    for (node, in_time) in [(&early, false), (&late, true)] {
        let shard_0 = |height: u64| {
            if in_time {
                node.shard_decides(0, 0, height, false);
            }
        };
        // Round 1 reserves for micro-batch 1 of shard 0; each round after it
        // settles one micro-batch and reserves for the next. Round 6 splits:
        // shard 0 matches the markets that move up to its micro-batch 14.
        shard_0(1);
        node.round_decides(1, 0, 0b01, 0);
        for round in 2..=14 {
            shard_0(round);
            node.round_decides(round, 0b01, 0b01, u8::from(round == 6));
            if round == 6 && !in_time {
                node.shard_decides(1, 0, 1, true);
            }
        }
        assert!(node.has_executed(0, 14));
        shard_0(15);
        if in_time {
            node.shard_decides(1, 0, 1, true);
        }
        assert_eq!(node.taken_at(), Some(1));

        // Round 15 reserves for the take-over micro-batch.
        node.round_decides(15, 0, 0b10, 0);
        assert!(
            !node.has_executed(1, 1),
            "the new shard matched the markets before the old one was settled"
        );
        // No round settles shard 0: at round 17 its reservation expires and
        // micro-batch 14 is void. Round 18 reserves for it again.
        node.round_decides(16, 0, 0, 0);
        node.round_decides(17, 0, 0, 0);
        let voided = node.report().journal.voided;
        assert!(voided.iter().any(|&(_, s, h)| (s, h) == (0, 14)));
        node.round_decides(18, 0, 0b01, 0);
        assert!(!node.has_executed(1, 1));
        // Round 19 settles micro-batch 14 and reserves for both shards.
        node.round_decides(19, 0b01, 0b11, 0);
        assert!(node.has_executed(1, 1));
        node.round_decides(20, 0b11, 0, 0);
    }
    same_history(&early, &late, 20);
}

/// The new shard decides the take-over, and is reset before a round settles
/// that micro-batch. One node has seen the decision and one has not. Both
/// must take the markets over where the new start of the shard says.
#[test]
fn a_reset_drops_a_take_over_that_was_not_settled() {
    let script = || {
        vec![
            Command::Split(vec![4, 5, 6, 7]),
            Command::Reset(1, vec![0, 1, 2, 3]),
        ]
    };
    let saw = node(0, Mode::Demand, Some(3), script());
    let missed = node(1, Mode::Demand, Some(3), script());

    for node in [&saw, &missed] {
        split(node, 19);
        for height in 1..=9 {
            node.shard_decides(1, 0, height, false);
        }
        for round in 7..=15 {
            node.round_decides(round, 0b11, 0, 0);
        }
    }

    saw.shard_decides(1, 0, 10, true);
    assert_eq!(saw.taken_at(), Some(10));
    assert!(saw.has_executed(1, 10));

    for node in [&saw, &missed] {
        // Round 16 resets shard 1 after its micro-batch 9.
        node.round_decides(16, 0b01, 0, 2);
        assert_eq!(node.taken_at(), None);
        node.round_decides(17, 0b01, 0b10, 0);
        // The new start of the shard: micro-batch 10 does not take the
        // markets over, micro-batch 11 does.
        node.shard_decides(1, 1, 1, false);
        node.round_decides(18, 0b11, 0, 0);
        node.shard_decides(1, 1, 2, true);
        assert_eq!(node.taken_at(), Some(11));
        node.round_decides(19, 0b11, 0, 0);
    }
    same_history(&saw, &missed, 19);
}

/// A second split, or one that has no room for another shard, is not due.
#[test]
fn only_one_split_is_due() {
    let split = Command::Split(vec![4, 5, 6, 7]);
    let again = Command::Split(vec![2, 3]);
    let node = node(0, Mode::Demand, Some(3), vec![split.clone(), again.clone()]);
    let far = LEAD + COMMAND_GAP + 100;
    {
        let inner = node.inner.lock().expect("node lock");
        assert!(node.command_due(&inner, &split, 0, far, 0b01));
    }
    self::split(&node, 6);
    let inner = node.inner.lock().expect("node lock");
    assert!(!node.command_due(&inner, &again, 1, far, 0b01));
}
