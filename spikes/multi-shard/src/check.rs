//! Checks and figures computed from what the nodes recorded.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::ledger::MarketBatch;
use crate::node::{Journal, Report};

/// A span of the run, for per-phase figures.
#[derive(Clone, Copy)]
pub struct Window {
    pub from: Instant,
    pub to: Instant,
}

impl Window {
    fn has(&self, at: Instant) -> bool {
        self.from <= at && at < self.to
    }

    pub fn seconds(&self) -> f64 {
        (self.to - self.from).as_secs_f64()
    }
}

/// How far the nodes agree on what they computed.
#[derive(Default, Debug)]
pub struct Agreement {
    /// Rounds applied by at least two nodes, and how many of them ended in
    /// different roots.
    pub rounds: usize,
    pub root_mismatches: usize,
    /// Market micro-batches executed by at least two nodes, and how many of
    /// them differ in any field.
    pub batches: usize,
    pub batch_mismatches: usize,
}

pub fn agreement(reports: &[Report]) -> Agreement {
    let mut result = Agreement::default();

    // For each round: the first root seen, how many nodes applied the round,
    // and whether any node ended it in a different root.
    let mut roots: HashMap<u64, (u64, usize, bool)> = HashMap::new();
    for report in reports {
        for &(_, round, root) in &report.journal.rounds {
            let entry = roots.entry(round).or_insert((root, 0, false));
            entry.1 += 1;
            if entry.0 != root {
                entry.2 = true;
            }
        }
    }
    for (_, count, differs) in roots.values() {
        if *count >= 2 {
            result.rounds += 1;
            if *differs {
                result.root_mismatches += 1;
            }
        }
    }

    let mut batches: HashMap<(usize, u64), (MarketBatch, usize, bool)> = HashMap::new();
    for report in reports {
        for &(_, batch) in &report.journal.batches {
            let entry = batches
                .entry((batch.market, batch.seq))
                .or_insert((batch, 0, false));
            entry.1 += 1;
            if entry.0 != batch {
                entry.2 = true;
            }
        }
    }
    for (_, count, differs) in batches.values() {
        if *count >= 2 {
            result.batches += 1;
            if *differs {
                result.batch_mismatches += 1;
            }
        }
    }
    result
}

/// Heights of `instance` this node saw decided inside the window.
pub fn decided(journal: &Journal, instance: usize, window: Window) -> usize {
    journal
        .decided
        .iter()
        .filter(|(at, i, _)| *i == instance && window.has(*at))
        .count()
}

/// Time between consecutive decisions of `instance` inside the window.
pub fn intervals(journal: &Journal, instance: usize, window: Window) -> Vec<Duration> {
    let times: Vec<Instant> = journal
        .decided
        .iter()
        .filter(|(at, i, _)| *i == instance && window.has(*at))
        .map(|(at, _, _)| *at)
        .collect();
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

/// Time from a micro-batch of `shard` being decided to it being executed, for
/// the micro-batches executed inside the window.
pub fn execution_lag(journal: &Journal, shard: usize, window: Window) -> Vec<Duration> {
    let decided: HashMap<u64, Instant> = journal
        .decided
        .iter()
        .filter(|(_, i, _)| *i == shard)
        .map(|(at, _, height)| (*height, *at))
        .collect();
    journal
        .executed
        .iter()
        .filter(|(at, s, _)| *s == shard && window.has(*at))
        .filter_map(|(at, _, height)| decided.get(height).map(|start| *at - *start))
        .collect()
}

/// Orders accepted and rejected in the micro-batches of `shard` executed
/// inside the window.
pub fn orders(journal: &Journal, shard: usize, window: Window) -> (u64, u64) {
    journal
        .batches
        .iter()
        .filter(|(at, batch)| batch.shard == shard && window.has(*at))
        .fold((0, 0), |(accepted, rejected), (_, batch)| {
            (
                accepted + batch.accepted as u64,
                rejected + batch.rejected as u64,
            )
        })
}

/// Time between consecutive micro-batches of one market, with the shard that
/// executed the later one: `(when, gap, shard)`.
pub fn market_gaps(journal: &Journal, market: usize) -> Vec<(Instant, Duration, usize)> {
    let list: Vec<&(Instant, MarketBatch)> = journal
        .batches
        .iter()
        .filter(|(_, batch)| batch.market == market)
        .collect();
    list.windows(2)
        .map(|pair| (pair[1].0, pair[1].0 - pair[0].0, pair[1].1.shard))
        .collect()
}

/// Whether the micro-batches of `market` this node executed are numbered
/// 1, 2, 3, ... with none missing or repeated.
pub fn market_unbroken(journal: &Journal, market: usize) -> bool {
    journal
        .batches
        .iter()
        .filter(|(_, batch)| batch.market == market)
        .enumerate()
        .all(|(index, (_, batch))| batch.seq == index as u64 + 1)
}

/// How long after `reference` the `follower` applied the same rounds, for the
/// rounds the follower applied inside the window.
pub fn follower_lag(reference: &Journal, follower: &Journal, window: Window) -> Vec<Duration> {
    let at: HashMap<u64, Instant> = reference
        .rounds
        .iter()
        .map(|(when, round, _)| (*round, *when))
        .collect();
    follower
        .rounds
        .iter()
        .filter(|(when, _, _)| window.has(*when))
        .filter_map(|(when, round, _)| {
            at.get(round)
                .map(|first| when.saturating_duration_since(*first))
        })
        .collect()
}

/// When the `follower` first applied a round no later than `within` after
/// `reference` did, at or after `from`.
pub fn caught_up(
    reference: &Journal,
    follower: &Journal,
    from: Instant,
    within: Duration,
) -> Option<Instant> {
    let at: HashMap<u64, Instant> = reference
        .rounds
        .iter()
        .map(|(when, round, _)| (*round, *when))
        .collect();
    follower
        .rounds
        .iter()
        .filter(|(when, _, _)| *when >= from)
        .find(|(when, round, _)| {
            at.get(round)
                .is_some_and(|first| when.saturating_duration_since(*first) <= within)
        })
        .map(|(when, _, _)| *when)
}

/// Proposals and votes this node sent in `instance` inside the window.
pub fn published(journal: &Journal, instance: usize, window: Window) -> usize {
    journal
        .published
        .iter()
        .filter(|(at, i)| *i == instance && window.has(*at))
        .count()
}

/// Time from a micro-batch of `shard` being decided to the round that settled
/// it being applied, for the micro-batches settled inside the window.
pub fn settle_lag(journal: &Journal, shard: usize, window: Window) -> Vec<Duration> {
    let decided: HashMap<u64, Instant> = journal
        .decided
        .iter()
        .filter(|(_, i, _)| *i == shard)
        .map(|(at, _, height)| (*height, *at))
        .collect();
    journal
        .settled
        .iter()
        .filter(|(at, s, _)| *s == shard && window.has(*at))
        .filter_map(|(at, _, height)| decided.get(height).map(|start| *at - *start))
        .collect()
}

/// Rounds after the first one in `instance` inside the window.
pub fn later_rounds(journal: &Journal, instance: usize, window: Window) -> usize {
    journal
        .later_rounds
        .iter()
        .filter(|(at, i)| *i == instance && window.has(*at))
        .count()
}

/// What `shard` held, as a share of all balances, after the last round this
/// node had applied at `at`.
pub fn held_share(journal: &Journal, shard: usize, at: Instant) -> Option<f64> {
    journal
        .held
        .iter()
        .rev()
        .find(|(when, ..)| *when <= at)
        .map(|(_, _, held, balances)| held[shard] as f64 / *balances as f64)
}

/// How long after `reference` the `follower` saw the same heights of
/// `instance` decided, for the heights the follower saw inside the window.
pub fn decided_lag(
    reference: &Journal,
    follower: &Journal,
    instance: usize,
    window: Window,
) -> Vec<Duration> {
    let at: HashMap<u64, Instant> = reference
        .decided
        .iter()
        .filter(|(_, i, _)| *i == instance)
        .map(|(when, _, height)| (*height, *when))
        .collect();
    follower
        .decided
        .iter()
        .filter(|(when, i, _)| *i == instance && window.has(*when))
        .filter_map(|(when, _, height)| {
            at.get(height)
                .map(|first| when.saturating_duration_since(*first))
        })
        .collect()
}

/// When the `follower` is in step again in `instance`: the first of `run`
/// heights in a row, at or after `from`, that it saw decided no later than
/// `within` after `reference` did.
pub fn in_step_from(
    reference: &Journal,
    follower: &Journal,
    instance: usize,
    from: Instant,
    within: Duration,
    run: usize,
) -> Option<Instant> {
    let at: HashMap<u64, Instant> = reference
        .decided
        .iter()
        .filter(|(_, i, _)| *i == instance)
        .map(|(when, _, height)| (*height, *when))
        .collect();
    let theirs: Vec<(Instant, bool)> = follower
        .decided
        .iter()
        .filter(|(when, i, _)| *i == instance && *when >= from)
        .map(|(when, _, height)| {
            let close = at
                .get(height)
                .is_some_and(|first| when.saturating_duration_since(*first) <= within);
            (*when, close)
        })
        .collect();
    theirs
        .windows(run)
        .find(|heights| heights.iter().all(|(_, close)| *close))
        .map(|heights| heights[0].0)
}
