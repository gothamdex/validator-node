//! Spike for M0-NODE-02: several shards on one set of nodes.
//!
//! Every scenario runs all nodes inside this one process, over loopback, so
//! the figures are the cost of the software and say nothing about network
//! delay between real validators.

mod check;
mod cluster;
mod hooks;
mod ledger;
mod net;
mod node;
mod stats;
mod value;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use malachitebft_core_consensus::SignedConsensusMsg;
use malachitebft_core_types::{Proposal as _, Vote as _};
use malachitebft_engine::util::events::Event;
use malachitebft_test::TestContext;
use malachitebft_test_app::node::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::check::Window;
use crate::cluster::Cluster;
use crate::ledger::{MARKETS, Mode, PROBE, PROBES, Rules};
use crate::node::{Command, LEAD, Node, Pacing, Plan, Report, SETTLE};

/// Validators in the committee.
const NODES: usize = 4;
/// Time from one micro-batch of a shard to the next.
const TARGET: Duration = Duration::from_millis(200);
/// Time given to the instances to connect before measuring.
const WARM_UP: Duration = Duration::from_secs(8);

/// What an engine reported, with the moment this process saw it.
pub struct Seen {
    pub node: usize,
    pub instance: usize,
    pub at: Instant,
    pub what: What,
}

pub enum What {
    StartedHeight(u64),
    /// A round after the first one began at this height.
    LaterRound(u64),
    Decided {
        height: u64,
        value: u64,
    },
}

/// Forwards the events of one engine to `out`.
pub fn watch(node: usize, instance: usize, handle: &Handle, out: mpsc::UnboundedSender<Seen>) {
    let mut events = handle.tx_event.subscribe();
    tokio::spawn(async move {
        loop {
            let what = match events.recv().await {
                Ok(Event::<TestContext>::StartedHeight(height)) => {
                    What::StartedHeight(height.as_u64())
                }
                Ok(Event::StartedRound(height, round, _, _)) if round.as_i64() > 0 => {
                    What::LaterRound(height.as_u64())
                }
                Ok(Event::Decided { commit_certificate }) => What::Decided {
                    height: commit_certificate.height.as_u64(),
                    value: commit_certificate.value_id.as_u64(),
                },
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            let seen = Seen {
                node,
                instance,
                at: Instant::now(),
                what,
            };
            if out.send(seen).is_err() {
                break;
            }
        }
    });
}

/// Hands what one engine reports to the node it belongs to. `epoch` is the
/// start of the instance the engine runs.
pub fn feed(node: Arc<Node>, instance: usize, epoch: usize, handle: &Handle) {
    let mut events = handle.tx_event.subscribe();
    let decisions = node.clone();
    tokio::spawn(async move {
        let node = decisions;
        loop {
            match events.recv().await {
                Ok(Event::<TestContext>::Decided { commit_certificate }) => node.on_decided(
                    instance,
                    epoch,
                    commit_certificate.height.as_u64(),
                    commit_certificate.value_id.as_u64(),
                ),
                Ok(Event::Published(message)) => {
                    node.on_published(instance, epoch, message.height().as_u64())
                }
                Ok(Event::StartedRound(_, round, _, _)) if round.as_i64() > 0 => {
                    node.on_later_round(instance)
                }
                // A skipped decision is caught by the node itself.
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });

    // The moments the pace is measured from, in a task of their own: taking
    // in a decision can keep the task above busy for a while.
    let mut events = handle.tx_event.subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(Event::<TestContext>::StartedHeight(height)) => {
                    node.on_started(instance, epoch, height.as_u64())
                }
                Ok(Event::Received(message)) => {
                    let height = message.height().as_u64();
                    let who = match &message {
                        SignedConsensusMsg::Proposal(proposal) => {
                            node.on_proposal(instance, epoch, height);
                            proposal.message.validator_address().to_string()
                        }
                        SignedConsensusMsg::Vote(vote) => {
                            vote.message.validator_address().to_string()
                        }
                    };
                    node.on_message(instance, epoch, height, who);
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

/// Empties a scenario's data directory. Refuses any path that is not under a
/// `spike-data` directory, so a wrong argument cannot delete something else.
fn fresh_dir(data: &Path) -> eyre::Result<()> {
    if !data
        .components()
        .any(|part| part.as_os_str() == "spike-data")
    {
        eyre::bail!("data directory must be under a `spike-data` directory: {data:?}");
    }
    if data.exists() {
        std::fs::remove_dir_all(data)?;
    }
    std::fs::create_dir_all(data)?;
    Ok(())
}

/// Cost of running `instances` consensus instances on each of the four nodes.
async fn cost(instances: usize, seconds: u64, target: Duration, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let keys = net::consensus_keys(NODES);
    let everyone: Vec<usize> = (0..NODES).collect();
    let validators = net::validator_set(&keys, &everyone);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut handles = Vec::new();
    for index in 0..instances {
        let instance = net::Instance::new(index, &format!("shard{index}"), NODES);
        for (node, key) in keys.iter().enumerate() {
            let handle = instance
                .start(node, data, key, validators.clone(), None, Some(target))
                .await?;
            watch(node, index, &handle, tx.clone());
            handles.push(handle);
        }
    }

    tokio::time::sleep(WARM_UP).await;
    while rx.try_recv().is_ok() {}

    let (cpu_before, _) = stats::process_usage();
    let begin = Instant::now();
    let end = tokio::time::Instant::now() + Duration::from_secs(seconds);

    let mut started: HashMap<(usize, usize, u64), Instant> = HashMap::new();
    let mut decide = Vec::new();
    let mut decided_at: HashMap<usize, Vec<(u64, Instant)>> = HashMap::new();
    let mut later_rounds = 0usize;
    while let Ok(Some(seen)) = tokio::time::timeout_at(end, rx.recv()).await {
        match seen.what {
            What::StartedHeight(height) => {
                started.insert((seen.node, seen.instance, height), seen.at);
            }
            What::LaterRound(_) => later_rounds += 1,
            What::Decided { height, .. } => {
                if let Some(start) = started.remove(&(seen.node, seen.instance, height)) {
                    decide.push(seen.at - start);
                }
                if seen.node == 0 {
                    decided_at
                        .entry(seen.instance)
                        .or_default()
                        .push((height, seen.at));
                }
            }
        }
    }
    let elapsed = begin.elapsed();
    let (cpu_after, peak_rss) = stats::process_usage();

    let mut intervals = Vec::new();
    let mut heights = Vec::new();
    for index in 0..instances {
        let mut list = decided_at.remove(&index).unwrap_or_default();
        list.sort_by_key(|(height, _)| *height);
        heights.push(list.len());
        intervals.extend(list.windows(2).map(|pair| pair[1].1 - pair[0].1));
    }

    let cores = (cpu_after - cpu_before).as_secs_f64() / elapsed.as_secs_f64();
    println!(
        "instances_per_node\t{instances}\ttarget_ms\t{}",
        target.as_millis()
    );
    println!("seconds\t{:.1}", elapsed.as_secs_f64());
    println!("heights_per_instance\t{heights:?}");
    println!("interval_ms\t{}", stats::summary(&intervals));
    println!("start_to_decision_ms\t{}", stats::summary(&decide));
    println!("later_rounds\t{later_rounds}");
    println!("cpu_cores_all_nodes\t{cores:.2}");
    println!("cpu_cores_per_node\t{:.3}", cores / NODES as f64);
    println!("peak_rss_mib\t{peak_rss}");
    Ok(())
}

/// What the `key=value` arguments set.
struct Options {
    rules: Rules,
    checked: bool,
    saboteur: Option<usize>,
    pacing: Pacing,
    early: Option<usize>,
    odd: Option<(usize, u32)>,
    late: Option<(usize, u64)>,
    /// The pace, in milliseconds, shard 1 changes to at the end of `pace`.
    slow: Option<u64>,
    /// `grow`: for this many seconds no round settles the last micro-batch
    /// the old shard matched the moved markets in.
    stall: Option<u64>,
    slack: Duration,
    propose_timeout: Duration,
    data: Option<PathBuf>,
}

impl Options {
    const KEYS: [&'static str; 15] = [
        "mode",
        "age",
        "cap",
        "transfers",
        "checked",
        "saboteur",
        "pacing",
        "early",
        "odd",
        "late",
        "slow",
        "stall",
        "slack",
        "propose",
        "data",
    ];

    fn parse(pairs: &[(&str, &str)]) -> Option<Self> {
        if pairs.iter().any(|(key, _)| !Self::KEYS.contains(key)) {
            return None;
        }
        let find = |key: &str| {
            pairs
                .iter()
                .rev()
                .find(|(k, _)| *k == key)
                .map(|(_, value)| *value)
        };
        fn number<T: std::str::FromStr>(text: Option<&str>) -> Option<Option<T>> {
            match text {
                None => Some(None),
                Some(text) => text.parse().ok().map(Some),
            }
        }
        // `node:value`
        fn pair<T: std::str::FromStr>(text: Option<&str>) -> Option<Option<(usize, T)>> {
            let Some(text) = text else {
                return Some(None);
            };
            let (node, value) = text.split_once(':')?;
            Some(Some((node.parse().ok()?, value.parse().ok()?)))
        }

        let mode = match find("mode") {
            Some(name) => Mode::parse(name)?,
            None => Mode::Equal,
        };
        let mut rules = Rules::of(mode);
        match find("age") {
            Some("none") => rules.max_age = None,
            Some(age) => rules.max_age = Some(age.parse().ok()?),
            None => {}
        }
        if let Some(cap) = number(find("cap"))? {
            rules.home_cap = cap;
        }
        if let Some(transfers) = number(find("transfers"))? {
            rules.transfers = transfers;
        }
        Some(Self {
            rules,
            checked: number(find("checked"))?.unwrap_or(true),
            saboteur: number(find("saboteur"))?,
            pacing: match find("pacing") {
                Some(name) => Pacing::parse(name)?,
                None => Pacing::Proposer,
            },
            early: number(find("early"))?,
            odd: pair(find("odd"))?,
            late: pair(find("late"))?,
            slow: number(find("slow"))?,
            stall: number(find("stall"))?,
            slack: Duration::from_millis(number(find("slack"))?.unwrap_or(0)),
            propose_timeout: Duration::from_millis(number(find("propose"))?.unwrap_or(1_000)),
            data: find("data").map(PathBuf::from),
        })
    }

    fn plan(&self, shards: usize, script: Vec<Command>, joiners: Vec<usize>) -> Plan {
        Plan {
            shards,
            orders: 50,
            script,
            joiners,
            committee: NODES,
            rules: self.rules,
            checked: self.checked,
            saboteur: self.saboteur,
            pacing: self.pacing,
            early: self.early,
            odd: self.odd,
            late: self.late,
            slack: self.slack,
        }
    }

    fn cluster(&self, data: &Path, total: usize, plan: Plan, settle: Duration) -> Cluster {
        let mut cluster = Cluster::new(data.to_path_buf(), total, plan, TARGET, settle);
        cluster.propose_timeout = self.propose_timeout;
        cluster
    }

    fn print(&self) {
        let age = self
            .rules
            .max_age
            .map_or("none".to_string(), |age| age.to_string());
        println!(
            "collateral\t{}\tmax_age_rounds\t{age}\thome_cap_percent\t{}\ttransfers\t{}\tvoters_check_rounds\t{}",
            self.rules.mode.name(),
            self.rules.home_cap,
            self.rules.transfers,
            self.checked,
        );
        println!(
            "pacing\t{}\tearly\t{:?}\todd\t{:?}\tlate\t{:?}\tslack_ms\t{}\tpropose_timeout_ms\t{}",
            self.pacing.name(),
            self.early,
            self.odd,
            self.late,
            self.slack.as_millis(),
            self.propose_timeout.as_millis(),
        );
    }
}

/// Seconds from `from` to `to`.
fn secs(from: Instant, to: Instant) -> f64 {
    to.saturating_duration_since(from).as_secs_f64()
}

/// Users send these probes: from now on the proposers bring them in.
fn send(cluster: &Cluster, probes: &[usize], sent: &mut [Option<Instant>; PROBES]) {
    let now = Instant::now();
    let mut mask = 0u8;
    for &probe in probes {
        mask |= 1 << probe;
        sent[probe] = Some(now);
    }
    cluster.shared.probes.fetch_or(mask, Ordering::Relaxed);
}

/// What became of each probe, as this node saw it: how long after it was
/// sent a micro-batch with it was first decided, and how long after it was
/// sent the node executed the micro-batch that accepted it.
fn print_probes(report: &Report, sent: &[Option<Instant>; PROBES], t0: Instant) {
    let journal = &report.journal;
    for (index, probe) in PROBE.iter().enumerate() {
        let Some(at) = sent[index] else {
            continue;
        };
        let after = |later: Option<Instant>| match later {
            Some(later) => format!("{:.0}", secs(at, later) * 1e3),
            None => "never".to_string(),
        };
        println!(
            "probe\t{index}\taccount\t{}\tshard\t{}\tpercent_of_start_balance\t{}\tsent_at_s\t{:.1}\tordered_after_ms\t{}\taccepted_after_ms\t{}\ttimes_made_void\t{}",
            probe.account,
            probe.shard,
            probe.percent,
            secs(t0, at),
            after(journal.probe_first[index]),
            after(journal.probe_hit[index].map(|(when, _, _)| when)),
            journal.probe_voids[index],
        );
    }
}

/// What `shard` held of all balances at a few moments, as this node saw it.
fn print_held(report: &Report, shard: usize, marks: &[(&str, Instant)]) {
    let shares: Vec<String> = marks
        .iter()
        .map(
            |(name, at)| match check::held_share(&report.journal, shard, *at) {
                Some(share) => format!("{name}\t{:.1}", share * 100.0),
                None => format!("{name}\t-"),
            },
        )
        .collect();
    println!(
        "percent_of_all_balances_held_by_shard{shard}\t{}",
        shares.join("\t")
    );
}

/// Figures of the ledger on node 0, and how the voters judged the rounds.
fn print_ledger(reports: &[Report]) {
    let stats = reports[0].stats;
    println!(
        "orders_refused_although_the_balance_covered_them\t{}",
        stats.locked_out
    );
    println!(
        "executions_made_void\t{}\ttimes_a_shard_was_suspended\t{}\treservations_expired\t{}",
        stats.voided, stats.suspended, stats.expired
    );
    let mean = if stats.withdrawals > 0 {
        stats.withdrawal_rounds as f64 / stats.withdrawals as f64
    } else {
        0.0
    };
    println!(
        "withdrawals_paid\t{}\tmean_wait_rounds\t{mean:.2}\tlongest_wait_rounds\t{}\tcut_to_the_balance\t{}",
        stats.withdrawals, stats.withdrawal_longest, stats.withdrawals_cut
    );
    println!(
        "votes_against_a_round\tit_broke_a_rule\t{}\tcould_not_tell_in_time\t{}",
        reports.iter().map(|r| r.journal.refused).sum::<u64>(),
        reports.iter().map(|r| r.journal.unsure).sum::<u64>(),
    );
}

/// Prints the checks that must hold in every scenario; returns whether they do.
fn print_checks(reports: &[Report]) -> bool {
    print_checks_with(reports, false)
}

/// As `print_checks`. `may_stop` is for the one scenario that shows a round
/// that breaks a rule being decided: everywhere else a node that such a
/// round stopped fails the run.
fn print_checks_with(reports: &[Report], may_stop: bool) -> bool {
    let agreement = check::agreement(reports);
    let stopped: Vec<Option<u64>> = reports.iter().map(|r| r.journal.stuck_at).collect();
    let running = may_stop || stopped.iter().all(Option::is_none);
    let broken = reports
        .iter()
        .map(|r| r.violations)
        .find(|v| *v != Default::default());
    let covered = reports.iter().all(|r| r.held <= r.balances);
    let unbroken = reports
        .iter()
        .all(|r| (0..MARKETS).all(|market| check::market_unbroken(&r.journal, market)));
    println!(
        "rounds_compared\t{}\troot_mismatches\t{}",
        agreement.rounds, agreement.root_mismatches
    );
    println!(
        "market_batches_compared\t{}\tmismatches\t{}",
        agreement.batches, agreement.batch_mismatches
    );
    match broken {
        None => println!("rules_broken\tnone"),
        Some(violations) => println!("rules_broken\t{violations:?}"),
    }
    println!("held_within_balances\t{covered}");
    println!("every_market_history_unbroken\t{unbroken}");
    println!(
        "rounds_applied_by_node\t{:?}",
        reports.iter().map(|r| r.applied).collect::<Vec<_>>()
    );
    println!("stopped_at_round_by_node\t{stopped:?}");
    running
        && agreement.rounds > 0
        && agreement.root_mismatches == 0
        && agreement.batch_mismatches == 0
        && broken.is_none()
        && covered
        && unbroken
}

/// Figures of the shards in one span of a run, as this node saw it.
fn print_shards(name: &str, report: &Report, shards: &[usize], window: Window) {
    let journal = &report.journal;
    for &shard in shards {
        let (accepted, rejected) = check::orders(journal, shard, window);
        println!(
            "{name}\tshard{shard}\tmicro_batches\t{}\tinterval_ms\t{}\tlater_rounds\t{}",
            check::decided(journal, shard, window),
            stats::summary(&check::intervals(journal, shard, window)),
            check::later_rounds(journal, shard, window),
        );
        println!(
            "{name}\tshard{shard}\tdecided_to_executed_ms\t{}\torders_accepted\t{accepted}\trejected\t{rejected}",
            stats::summary(&check::execution_lag(journal, shard, window)),
        );
        let settled = check::settle_lag(journal, shard, window);
        if !settled.is_empty() {
            println!(
                "{name}\tshard{shard}\tdecided_to_settled_ms\t{}",
                stats::summary(&settled),
            );
        }
    }
}

/// Figures of one span of a run, as this node saw it.
fn print_phase(name: &str, report: &Report, shards: &[usize], window: Window) {
    print_shards(name, report, shards, window);
    println!(
        "{name}\tsettle\trounds\t{}\tinterval_ms\t{}\tlater_rounds\t{}",
        check::decided(&report.journal, SETTLE, window),
        stats::summary(&check::intervals(&report.journal, SETTLE, window)),
        check::later_rounds(&report.journal, SETTLE, window),
    );
}

fn print_proposals(reports: &[Report]) {
    println!(
        "empty_micro_batches_proposed\t{}\tempty_rounds_proposed\t{}",
        reports.iter().map(|r| r.journal.held_back).sum::<u64>(),
        reports.iter().map(|r| r.journal.stale_rounds).sum::<u64>(),
    );
}

fn finish(ok: bool) -> eyre::Result<()> {
    println!("result\t{}", if ok { "pass" } else { "FAIL" });
    if !ok {
        eyre::bail!("checks failed");
    }
    Ok(())
}

/// Two shards and the settlement on four nodes; shard 1 loses half of its
/// committee for a while, then gets it back. Shard 0 must not notice, and all
/// nodes must stay in the same state. Probes show what an account can use
/// meanwhile.
async fn halt(seconds: u64, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let plan = opts.plan(2, Vec::new(), Vec::new());
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, NODES, plan, settle);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        for instance in [0, 1, SETTLE] {
            cluster.start(node, instance, &everyone).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let mut sent = [None; PROBES];
    let t0 = Instant::now();
    let (cpu0, _) = stats::process_usage();
    // Accounts 1 and 5 trade a little in shard 1.
    send(&cluster, &[6, 7], &mut sent);
    tokio::time::sleep(phase / 4).await;
    // A small order, and a large one from an account known in shard 1.
    send(&cluster, &[0, 1], &mut sent);
    tokio::time::sleep(phase * 3 / 4).await;
    let (cpu1, _) = stats::process_usage();

    let t1 = Instant::now();
    cluster.stop(2, 1).await?;
    cluster.stop(3, 1).await?;
    // A large order in the shard that runs, just after the other stopped.
    send(&cluster, &[2], &mut sent);
    tokio::time::sleep(phase / 2).await;
    // And another one some time later.
    send(&cluster, &[3], &mut sent);
    tokio::time::sleep(phase / 2).await;

    let t2 = Instant::now();
    cluster.start(2, 1, &everyone).await?;
    cluster.start(3, 1, &everyone).await?;
    tokio::time::sleep(phase / 2).await;
    // A large order in the shard that is back, and one in the other shard
    // from an account whose money was in the shard that stopped.
    send(&cluster, &[4, 5], &mut sent);
    tokio::time::sleep(phase / 2).await;
    let t3 = Instant::now();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    let journal = &reports[0].journal;
    println!("settle_target_ms\t{settle_ms}");
    opts.print();
    for (name, from, to) in [
        ("before", t0, t1),
        ("shard1_stopped", t1, t2),
        ("shard1_back", t2, t3),
    ] {
        print_phase(name, &reports[0], &[0, 1], Window { from, to });
    }
    let first = |list: &[(Instant, usize, u64)]| {
        list.iter()
            .find(|(at, instance, _)| *instance == 1 && *at >= t2)
            .map(|(at, _, _)| secs(t2, *at))
    };
    println!(
        "shard1_after_restart\tfirst_decision_s\t{:.2?}\tfirst_execution_s\t{:.2?}",
        first(&journal.decided),
        first(&journal.executed),
    );
    let taken_back = journal
        .taken_back
        .iter()
        .find(|(at, _, shards)| *at >= t1 && shards & 2 != 0)
        .map(|(at, _, _)| secs(t1, *at));
    println!("shard1_hold_taken_back_after_the_stop_s\t{taken_back:.2?}");
    let second = Duration::from_secs(1);
    print_held(
        &reports[0],
        1,
        &[
            ("at_the_stop", t1),
            ("1s_later", t1 + second),
            ("3s_later", t1 + 3 * second),
            ("6s_later", t1 + 6 * second),
            ("at_the_restart", t2),
            ("3s_later", t2 + 3 * second),
            ("at_the_end", t3),
        ],
    );
    print_probes(&reports[0], &sent, t0);
    print_ledger(&reports);
    println!(
        "cpu_cores_per_node_before_the_stop\t{:.3}",
        (cpu1 - cpu0).as_secs_f64() / secs(t0, t1) / NODES as f64
    );
    print_proposals(&reports);
    finish(print_checks(&reports))
}

/// The same orders in one shard: four nodes, one consensus, no settlement.
/// An order is checked against the whole balance of its account.
async fn single(seconds: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let mut plan = opts.plan(1, Vec::new(), Vec::new());
    plan.rules = Rules::of(Mode::Single);
    let mut cluster = opts.cluster(data, NODES, plan, TARGET);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        cluster.start(node, 0, &everyone).await?;
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let mut sent = [None; PROBES];
    let t0 = Instant::now();
    let (cpu0, _) = stats::process_usage();
    tokio::time::sleep(phase / 4).await;
    send(&cluster, &[0, 1], &mut sent);
    tokio::time::sleep(phase / 4).await;
    send(&cluster, &[2], &mut sent);
    tokio::time::sleep(phase / 4).await;
    send(&cluster, &[3, 5], &mut sent);
    tokio::time::sleep(phase / 4).await;
    let t1 = Instant::now();
    let (cpu1, _) = stats::process_usage();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    println!("collateral\tsingle\tpacing\t{}", opts.pacing.name());
    print_shards("one_shard", &reports[0], &[0], Window { from: t0, to: t1 });
    print_probes(&reports[0], &sent, t0);
    println!(
        "cpu_cores_per_node\t{:.3}",
        (cpu1 - cpu0).as_secs_f64() / secs(t0, t1) / NODES as f64
    );
    print_proposals(&reports);
    finish(print_checks(&reports))
}

/// Two shards on four nodes, one of which proposes rounds that settle a
/// shard that does not exist. With voters that check rounds the exchange
/// goes on; without, one such round stops it.
async fn sabotage(seconds: u64, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let mut plan = opts.plan(2, Vec::new(), Vec::new());
    let saboteur = opts.saboteur.unwrap_or(3);
    plan.saboteur = Some(saboteur);
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, NODES, plan, settle);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        for instance in [0, 1, SETTLE] {
            cluster.start(node, instance, &everyone).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let applied = |cluster: &Cluster| -> Vec<u64> {
        cluster
            .nodes
            .iter()
            .map(|node| node.report().applied)
            .collect()
    };
    let t0 = Instant::now();
    tokio::time::sleep(phase / 4).await;
    let t1 = Instant::now();
    cluster.shared.sabotage.store(true, Ordering::Relaxed);
    tokio::time::sleep(phase / 4).await;
    let half_way = applied(&cluster);
    tokio::time::sleep(phase / 2).await;
    let t2 = Instant::now();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    println!("settle_target_ms\t{settle_ms}\tsaboteur\t{saboteur}");
    opts.print();
    print_phase("honest", &reports[0], &[0, 1], Window { from: t0, to: t1 });
    print_phase(
        "sabotage",
        &reports[0],
        &[0, 1],
        Window { from: t1, to: t2 },
    );
    print_ledger(&reports);
    let stuck: Vec<Option<u64>> = reports.iter().map(|r| r.journal.stuck_at).collect();
    let at_the_end = applied(&cluster);
    println!("rounds_applied_by_node_half_way\t{half_way:?}");
    let halted = stuck.iter().any(Option::is_some) || at_the_end == half_way;
    println!("exchange_stopped_by_one_proposer\t{halted}");
    print_proposals(&reports);
    let ok = print_checks_with(&reports, !opts.checked);
    finish(ok && (!opts.checked || !halted))
}

/// Two shards and the settlement on four nodes; for a while no round settles
/// shard 1, as if the results of its micro-batches did not reach the
/// settlement. After the maximum age what the shard holds goes back, and the
/// execution that was waiting is void; it is done again later.
async fn stall(seconds: u64, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let plan = opts.plan(2, Vec::new(), Vec::new());
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, NODES, plan, settle);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        for instance in [0, 1, SETTLE] {
            cluster.start(node, instance, &everyone).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let mut sent = [None; PROBES];
    let t0 = Instant::now();
    send(&cluster, &[6, 7], &mut sent);
    tokio::time::sleep(phase).await;

    let t1 = Instant::now();
    cluster.shared.withhold.store(0b10, Ordering::Relaxed);
    // A large order in each shard, just as shard 1 stops being settled.
    send(&cluster, &[2, 4], &mut sent);
    tokio::time::sleep(phase).await;

    let t2 = Instant::now();
    cluster.shared.withhold.store(0, Ordering::Relaxed);
    tokio::time::sleep(phase / 2).await;
    send(&cluster, &[5], &mut sent);
    tokio::time::sleep(phase / 2).await;
    let t3 = Instant::now();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    let journal = &reports[0].journal;
    println!("settle_target_ms\t{settle_ms}");
    opts.print();
    for (name, from, to) in [
        ("before", t0, t1),
        ("shard1_not_settled", t1, t2),
        ("shard1_settled_again", t2, t3),
    ] {
        print_phase(name, &reports[0], &[0, 1], Window { from, to });
    }
    let voided: Vec<String> = journal
        .voided
        .iter()
        .map(|(at, shard, height)| format!("shard{shard}:{height}@{:.1}s", secs(t1, *at)))
        .collect();
    println!("executions_made_void_on_node0\t{}", voided.join(" "));
    println!(
        "executions_made_void_by_node\t{:?}",
        reports
            .iter()
            .map(|r| r.journal.voided.len())
            .collect::<Vec<_>>()
    );
    let second = Duration::from_secs(1);
    print_held(
        &reports[0],
        1,
        &[
            ("when_settling_stopped", t1),
            ("3s_later", t1 + 3 * second),
            ("8s_later", t1 + 8 * second),
            ("when_it_resumed", t2),
            ("3s_later", t2 + 3 * second),
            ("at_the_end", t3),
        ],
    );
    print_probes(&reports[0], &sent, t0);
    print_ledger(&reports);
    print_proposals(&reports);
    finish(print_checks(&reports))
}

/// Shard 1 loses half of its committee for good. It cannot decide the
/// heights a change of voters would wait for, so the settlement decides to
/// start it again, after its last settled micro-batch, with the two voters
/// that are left.
async fn reset(seconds: u64, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let survivors = vec![0, 1];
    let plan = opts.plan(2, vec![Command::Reset(1, survivors.clone())], Vec::new());
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, NODES, plan, settle);
    // The command waits until the operators have agreed to it.
    cluster.shared.released.store(0, Ordering::Relaxed);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        for instance in [0, 1, SETTLE] {
            cluster.start(node, instance, &everyone).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let mut sent = [None; PROBES];
    let t0 = Instant::now();
    send(&cluster, &[6, 7], &mut sent);
    tokio::time::sleep(phase).await;

    // Nodes 2 and 3 can no longer sign in shard 1. Their engines keep
    // running, so every node still learns what the shard had decided.
    let t1 = Instant::now();
    cluster.mute(2, 1, true);
    cluster.mute(3, 1, true);
    // A large order in the shard that runs, and one in the shard that
    // cannot decide.
    send(&cluster, &[2, 4], &mut sent);
    tokio::time::sleep(phase).await;

    let t2 = Instant::now();
    cluster.shared.released.store(1, Ordering::Relaxed);
    let mut seen = None;
    let mut probed = false;
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        // A node starts the shard again once it has applied the reset.
        for node in 0..NODES {
            let (_, applied) = cluster.nodes[node].resets(1);
            if cluster.epoch(node, 1).is_some_and(|epoch| epoch < applied) {
                cluster.start_again(node, 1, applied, &survivors).await?;
            }
        }
        if seen.is_none() && cluster.nodes[0].commands() == 1 {
            seen = Some(Instant::now());
        }
        match seen {
            Some(at) if at.elapsed() > phase => break,
            Some(at) if at.elapsed() > phase / 2 && !probed => {
                // An account whose money was in the shard that stopped.
                send(&cluster, &[5], &mut sent);
                probed = true;
            }
            None if t2.elapsed() > phase + Duration::from_secs(20) => break,
            _ => {}
        }
    }
    let t3 = Instant::now();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    let journal = &reports[0].journal;
    println!("settle_target_ms\t{settle_ms}");
    opts.print();
    let command = journal.commands.first().copied();
    let decided = command.map_or(t3, |(at, _, _)| at);
    for (name, from, to) in [
        ("before", t0, t1),
        ("shard1_without_quorum", t1, t2),
        ("reset_asked_for", t2, decided),
        ("after_the_reset", decided, t3),
    ] {
        print_phase(name, &reports[0], &[0, 1], Window { from, to });
    }
    println!(
        "reset_decided_after_it_was_asked_for_s\t{:.2?}\tround\t{:?}",
        command.map(|(at, _, _)| secs(t2, at)),
        command.map(|(_, round, _)| round),
    );
    for (_, shard, dropped) in &journal.dropped {
        println!("reset\tshard{shard}\tdecisions_dropped\t{dropped}");
    }
    let first = |list: &[(Instant, usize, u64)]| {
        list.iter()
            .find(|(at, instance, _)| *instance == 1 && *at >= decided)
            .map(|(at, _, height)| (secs(decided, *at), *height))
    };
    println!(
        "shard1_after_the_reset\tfirst_decision_s_and_height\t{:.2?}\tfirst_execution_s_and_height\t{:.2?}",
        first(&journal.decided),
        first(&journal.executed),
    );
    let starts: Vec<(usize, usize)> = cluster.nodes.iter().map(|node| node.resets(1)).collect();
    println!("resets_known_and_applied_by_node\t{starts:?}");
    let second = Duration::from_secs(1);
    print_held(
        &reports[0],
        1,
        &[
            ("when_quorum_was_lost", t1),
            ("3s_later", t1 + 3 * second),
            ("8s_later", t1 + 8 * second),
            ("when_the_reset_was_asked_for", t2),
            ("when_it_was_decided", decided),
            ("3s_later", decided + 3 * second),
            ("at_the_end", t3),
        ],
    );
    print_probes(&reports[0], &sent, t0);
    print_ledger(&reports);
    print_proposals(&reports);
    let mut ok = command.is_some() && first(&journal.executed).is_some();
    ok &= starts
        .iter()
        .all(|&(known, applied)| (known, applied) == (1, 1));
    ok &= print_checks(&reports);
    finish(ok)
}

/// Two shards and the settlement on four nodes, to compare the ways of
/// keeping the pace: a steady span, node 3 stopped and started again while
/// the others go on, and, with `slow=`, shard 1 changed to another pace.
async fn pace(seconds: u64, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    fresh_dir(data)?;
    let plan = opts.plan(2, Vec::new(), Vec::new());
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, NODES, plan, settle);
    let everyone: Vec<usize> = (0..NODES).collect();
    for node in 0..NODES {
        for instance in [0, 1, SETTLE] {
            cluster.start(node, instance, &everyone).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let phase = Duration::from_secs(seconds);
    let t0 = Instant::now();
    let (cpu0, _) = stats::process_usage();
    tokio::time::sleep(phase).await;
    let (cpu1, _) = stats::process_usage();

    let t1 = Instant::now();
    cluster.stop_node(3).await?;
    tokio::time::sleep(phase.min(Duration::from_secs(8))).await;

    let t2 = Instant::now();
    for instance in [0, 1, SETTLE] {
        cluster.start(3, instance, &everyone).await?;
    }
    tokio::time::sleep(phase).await;
    let t3 = Instant::now();

    let mut phases = vec![
        ("steady", t0, t1),
        ("node3_away", t1, t2),
        ("node3_back", t2, t3),
    ];
    if let Some(slow) = opts.slow {
        cluster.set_pace(1, Duration::from_millis(slow));
        tokio::time::sleep(phase).await;
        phases.push(("shard1_at_another_pace", t3, Instant::now()));
    }

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    println!(
        "settle_target_ms\t{settle_ms}\tshard_target_ms\t{}\tshard1_changes_to_ms\t{:?}",
        TARGET.as_millis(),
        opts.slow
    );
    opts.print();
    for &(name, from, to) in &phases {
        print_phase(name, &reports[0], &[0, 1], Window { from, to });
    }
    // Whether node 3 takes part again, and how far behind node 0 it is.
    let second_half = Window {
        from: t2 + (t3 - t2) / 2,
        to: t3,
    };
    for instance in [0, 1, SETTLE] {
        let back = check::in_step_from(
            &reports[0].journal,
            &reports[3].journal,
            instance,
            t2,
            Duration::from_millis(50),
            5,
        );
        let behind = check::decided_lag(
            &reports[0].journal,
            &reports[3].journal,
            instance,
            second_half,
        );
        let sent: Vec<usize> = reports
            .iter()
            .map(|report| check::published(&report.journal, instance, second_half))
            .collect();
        println!(
            "node3_back\tinstance{instance}\tin_step_after_s\t{:.2?}\tbehind_node0_ms_in_second_half\t{}\tmessages_sent_in_second_half_by_node\t{sent:?}",
            back.map(|at| secs(t2, at)),
            stats::summary(&behind),
        );
    }
    for (node, report) in reports.iter().enumerate() {
        let journal = &report.journal;
        let mean = if journal.holds > 0 {
            journal.held_for.as_secs_f64() * 1e3 / journal.holds as f64
        } else {
            0.0
        };
        println!(
            "node\t{node}\tstarts_held\t{}\tmean_hold_ms\t{mean:.0}\ttargets_given\t{}\ttargets_withheld\t{}\tempty_micro_batches_proposed\t{}\tempty_rounds_proposed\t{}",
            journal.holds,
            journal.targets_given,
            journal.targets_withheld,
            journal.held_back,
            journal.stale_rounds,
        );
    }
    println!(
        "cpu_cores_per_node_steady\t{:.3}",
        (cpu1 - cpu0).as_secs_f64() / secs(t0, t1) / NODES as f64
    );
    print_ledger(&reports);
    finish(print_checks(&reports))
}

/// One shard on four voters grows to two shards on eight: four nodes join as
/// followers, are promoted once they report themselves ready, the shard is
/// split in place, and the two committees are then thinned to four each.
///
/// Variants: `full` promotes the four joiners in one step; `stepwise`
/// promotes them one at a time; `never-ready` starts only two of the four
/// joiners, so the one-step promotion must never happen; `kill` is `stepwise`
/// with node 2 stopped for good as soon as the split is decided.
async fn grow(variant: &str, settle_ms: u64, opts: &Options, data: &Path) -> eyre::Result<()> {
    const TOTAL: usize = 8;
    fresh_dir(data)?;
    let first: Vec<usize> = (0..4).collect();
    let everyone: Vec<usize> = (0..TOTAL).collect();
    let moved = vec![4, 5, 6, 7];
    let plan = opts.plan(
        1,
        {
            let mut script = Vec::new();
            if variant == "stepwise" || variant == "kill" {
                for last in 4..TOTAL {
                    script.push(Command::Promote((0..=last).collect()));
                }
            } else {
                script.push(Command::Promote(everyone.clone()));
            }
            script.extend([
                Command::Split(moved.clone()),
                Command::Voters(0, vec![0, 1, 2, 3, 4, 5]),
                Command::Voters(1, vec![2, 3, 4, 5, 6, 7]),
                Command::Voters(0, vec![0, 1, 2, 3]),
                Command::Voters(1, vec![4, 5, 6, 7]),
            ]);
            script
        },
        vec![4, 5, 6, 7],
    );
    let script_length = plan.script.len();
    let settle = Duration::from_millis(settle_ms);
    let mut cluster = opts.cluster(data, TOTAL, plan, settle);
    for node in 0..4 {
        for instance in [0, SETTLE] {
            cluster.start(node, instance, &first).await?;
        }
    }
    tokio::time::sleep(WARM_UP).await;

    let t0 = Instant::now();
    let (cpu0, _) = stats::process_usage();
    tokio::time::sleep(Duration::from_secs(15)).await;

    let joined = Instant::now();
    let (cpu1, _) = stats::process_usage();
    let joining: &[usize] = if variant == "never-ready" {
        &[4, 5]
    } else {
        &[4, 5, 6, 7]
    };
    for &node in joining {
        for instance in [0, SETTLE] {
            cluster.start(node, instance, &first).await?;
        }
    }

    // Start the engine of the new shard on each node as soon as the node's
    // own table has it; stop when the script is done, or when time is up.
    let limit = Duration::from_secs(if variant == "never-ready" { 40 } else { 200 });
    let split_position = script_length - 5;
    cluster
        .shared
        .hold_hand_over
        .store(opts.stall.is_some(), Ordering::Relaxed);
    let mut stalled = None;
    let mut let_go = None;
    let mut killed = None;
    let mut script_done = None;
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        for node in 0..TOTAL {
            if cluster.running(node, SETTLE)
                && !cluster.running(node, 1)
                && cluster.nodes[node].shards() > 1
            {
                cluster.start(node, 1, &everyone).await?;
            }
        }
        let commands = cluster.nodes[0].commands();
        if let Some(seconds) = opts.stall {
            if stalled.is_none() && cluster.nodes[0].hand_over_next() {
                stalled = Some(Instant::now());
            }
            if let_go.is_none()
                && stalled.is_some_and(|at| at.elapsed() >= Duration::from_secs(seconds))
            {
                cluster
                    .shared
                    .hold_hand_over
                    .store(false, Ordering::Relaxed);
                let_go = Some(Instant::now());
            }
        }
        if variant == "kill" && killed.is_none() && commands > split_position {
            cluster.stop_node(2).await?;
            killed = Some(Instant::now());
        }
        if script_done.is_none() && commands == script_length {
            script_done = Some(Instant::now());
        }
        // After the last command: wait for it to take effect, then measure
        // the final arrangement for a while.
        if script_done.is_some_and(|at| at.elapsed() > Duration::from_secs(14)) {
            break;
        }
        if joined.elapsed() > limit {
            break;
        }
    }
    let end = Instant::now();
    let (cpu2, peak_rss) = stats::process_usage();

    let reports: Vec<Report> = cluster.nodes.iter().map(|node| node.report()).collect();
    let journal = &reports[0].journal;
    println!("variant\t{variant}\tsettle_target_ms\t{settle_ms}");
    opts.print();
    println!(
        "commands_decided\t{}\tof\t{script_length}",
        journal.commands.len()
    );
    let running: Vec<usize> = if variant == "never-ready" {
        vec![0]
    } else {
        vec![0, 1]
    };
    for (at, round, position) in &journal.commands {
        // Longest gap between two decisions of each instance from one second
        // before the command to six seconds after it, when it has taken effect.
        let around = Window {
            from: *at - Duration::from_secs(1),
            to: *at + Duration::from_secs(6),
        };
        let longest =
            |instance: usize| stats::summary(&check::intervals(journal, instance, around)).max;
        println!(
            "command\t{position}\tround\t{round}\tseconds_after_join\t{:.1}\tlongest_gap_ms\tsettle\t{:.0}\tshards\t{:?}",
            (*at - joined).as_secs_f64(),
            longest(SETTLE),
            running
                .iter()
                .map(|&shard| longest(shard).round())
                .collect::<Vec<_>>(),
        );
    }
    // A joiner follows until the first command makes it a voter; when no
    // command is decided it follows to the end.
    let follow_end = journal
        .commands
        .first()
        .map(|(at, _, _)| *at)
        .unwrap_or(end);
    for &node in joining {
        let theirs = &reports[node].journal;
        let since_join = |at: Instant| (at - joined).as_secs_f64();
        let caught = check::caught_up(journal, theirs, joined, Duration::from_millis(300));
        let behind = caught.map(|from| {
            let window = Window {
                from,
                to: follow_end,
            };
            stats::summary(&check::follower_lag(journal, theirs, window)).to_string()
        });
        println!(
            "joiner\t{node}\tcaught_up_after_s\t{:.2?}\tready_after_s\t{:.2?}\trounds_applied\t{}\tbehind_node0_ms_once_caught_up\t{}",
            caught.map(since_join),
            theirs.ready_at.map(since_join),
            reports[node].applied,
            behind.unwrap_or_else(|| "never caught up".to_string()),
        );
    }
    let waits: Vec<&(usize, u64, Duration, bool)> = reports
        .iter()
        .flat_map(|report| report.journal.set_waits.iter())
        .collect();
    println!(
        "waits_for_a_validator_set_over_20ms\t{}\tgave_up\t{}\tlongest_ms\t{:.0}",
        waits.len(),
        waits.iter().filter(|wait| wait.3).count(),
        waits
            .iter()
            .map(|wait| wait.2.as_secs_f64() * 1e3)
            .fold(0.0, f64::max),
    );
    let gave_up = waits.iter().any(|wait| wait.3);

    let before = Window {
        from: t0,
        to: joined,
    };
    print_phase("four_voters_one_shard", &reports[0], &[0], before);
    println!(
        "cpu_cores\tbefore_join\t{:.2}\tfrom_join_to_end\t{:.2}\tnodes_joined\t{}\tpeak_rss_mib\t{peak_rss}",
        (cpu1 - cpu0).as_secs_f64() / before.seconds(),
        (cpu2 - cpu1).as_secs_f64() / (end - joined).as_secs_f64(),
        joining.len(),
    );

    let mut ok = true;
    if variant == "never-ready" {
        // Nothing may change, and the shard must run as before.
        let after = Window {
            from: joined,
            to: end,
        };
        print_phase("two_joiners_missing", &reports[0], &[0], after);
        ok &= journal.commands.is_empty();
    } else {
        ok &= journal.commands.len() == script_length;
        if let (Some(done), Some((taken_at, taken_height))) = (script_done, journal.taken) {
            let settled = Window {
                from: done + Duration::from_secs(4),
                to: end,
            };
            print_phase("two_shards_four_voters_each", &reports[0], &[0, 1], settled);
            println!("take_over_height_of_new_shard\t{taken_height}");

            // The hand-over as each kind of market saw it on node 0.
            for (name, markets) in [("moved", &moved), ("stayed", &vec![0, 1, 2, 3])] {
                let mut all = Vec::new();
                let mut at_switch = Vec::new();
                for &market in markets.iter() {
                    let gaps = check::market_gaps(journal, market);
                    let mut previous_shard = 0;
                    for (when, gap, shard) in gaps {
                        if shard != previous_shard {
                            at_switch.push(gap);
                        }
                        previous_shard = shard;
                        if when >= joined {
                            all.push(gap);
                        }
                    }
                }
                println!(
                    "market_batch_gap_ms\t{name}\tsince_join\t{}",
                    stats::summary(&all)
                );
                if !at_switch.is_empty() {
                    println!(
                        "market_batch_gap_ms\t{name}\tat_hand_over\t{}",
                        stats::summary(&at_switch)
                    );
                }
            }
            let around = Window {
                from: taken_at - Duration::from_secs(3),
                to: taken_at + Duration::from_secs(3),
            };
            print_phase(
                "three_seconds_around_hand_over",
                &reports[0],
                &[0, 1],
                around,
            );

            // Who sent proposals or votes where, once the script is done.
            for instance in [0, 1, SETTLE] {
                let counts: Vec<usize> = reports
                    .iter()
                    .map(|report| check::published(&report.journal, instance, settled))
                    .collect();
                println!("messages_sent_at_the_end\tinstance{instance}\tby_node\t{counts:?}");
            }
        } else {
            ok = false;
        }
        if let Some(at) = killed {
            println!(
                "node_2_stopped_seconds_after_join\t{:.1}",
                (at - joined).as_secs_f64()
            );
        }
    }

    if let Some(&(split_at, _, _)) = journal
        .commands
        .iter()
        .find(|(_, _, position)| *position == split_position)
    {
        // The hand-over of one moved market, on node 0: when the split was
        // decided, the old shard's last micro-batch with the market, the
        // take-over, and the new shard's first micro-batch with it.
        let after = |at: Instant| (at - split_at).as_secs_f64();
        let of = |shard: usize| -> Vec<(f64, u64)> {
            let batches = journal.batches.iter();
            batches
                .filter(|(_, b)| b.market == moved[0] && b.shard == shard)
                .map(|(at, b)| (after(*at), b.height))
                .collect()
        };
        let last_old = of(0).last().copied();
        let first_new = of(1).first().copied();
        let taken = journal.taken.map(|(at, height)| (after(at), height));
        let before_take = journal
            .decided
            .iter()
            .filter(|(at, instance, _)| *instance == 1 && journal.taken.is_some_and(|t| *at < t.0))
            .count();
        println!(
            "hand_over_s_after_the_split\told_shard_last_executed\t{last_old:.2?}\ttake_over_decided\t{taken:.2?}\tnew_shard_first_executed\t{first_new:.2?}\tnew_shard_decisions_before_the_take_over\t{before_take}"
        );
    }
    if let Some(seconds) = opts.stall {
        // The markets must change shard after the old shard's last
        // micro-batch with them is settled, however often it was void.
        let voided: Vec<usize> = reports
            .iter()
            .map(|report| {
                let voided = &report.journal.voided;
                voided.iter().filter(|(_, shard, _)| *shard == 0).count()
            })
            .collect();
        let taken = journal.taken.map(|(at, _)| at);
        let after = |at: Option<Instant>| at.map(|at| (at - joined).as_secs_f64());
        println!(
            "hand_over_not_settled_for_s\t{seconds}\tfrom_s_after_join\t{:.1?}\tto\t{:.1?}\tmarkets_taken_over_at\t{:.2?}",
            after(stalled),
            after(let_go),
            after(taken),
        );
        println!("executions_of_shard0_made_void_by_node\t{voided:?}");
        ok &= matches!((let_go, taken), (Some(let_go), Some(taken)) if taken >= let_go);
        ok &= opts.rules.max_age.is_none() || voided[0] > 0;
    }
    println!("lead_heights\t{LEAD}");
    print_proposals(&reports);
    print_ledger(&reports);
    ok &= !gave_up;
    ok &= print_checks(&reports);
    finish(ok)
}

fn usage() -> ! {
    eprintln!(
        "usage: spike-multi-shard cost <instances per node> <seconds> <target ms> [data dir]"
    );
    eprintln!("       spike-multi-shard halt <seconds per phase> <settlement ms> [options]");
    eprintln!("       spike-multi-shard single <seconds> [options]");
    eprintln!("       spike-multi-shard sabotage <seconds> <settlement ms> [options]");
    eprintln!("       spike-multi-shard stall <seconds per phase> <settlement ms> [options]");
    eprintln!("       spike-multi-shard reset <seconds per phase> <settlement ms> [options]");
    eprintln!("       spike-multi-shard pace <seconds per phase> <settlement ms> [options]");
    eprintln!(
        "       spike-multi-shard grow <full|stepwise|never-ready|kill> <settlement ms> [options]"
    );
    eprintln!("options: mode=equal|demand|reserve  age=<rounds>|none  cap=<percent>");
    eprintln!("         transfers=true|false  checked=true|false  saboteur=<node>");
    eprintln!("         pacing=proposer|arrival|target|floor  early=<node>  odd=<node>:<percent>");
    eprintln!("         late=<node>:<ms>  slow=<ms>  stall=<s>  slack=<ms>  propose=<timeout ms>");
    eprintln!("         data=<dir>");
    std::process::exit(2)
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    if std::env::var_os("SPIKE_LOG").is_some() {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::io::stderr)
            .init();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let pairs: Vec<(&str, &str)> = args.iter().filter_map(|a| a.split_once('=')).collect();
    let plain: Vec<&str> = args
        .iter()
        .filter(|a| !a.contains('='))
        .map(String::as_str)
        .collect();
    let opts = Options::parse(&pairs).unwrap_or_else(|| usage());
    // The data directory: `data=`, or the argument after the last one the
    // scenario takes, or a directory of its own under `target/spike-data`.
    let data = |at: usize, name: &str| -> PathBuf {
        opts.data
            .clone()
            .or_else(|| plain.get(at).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("target/spike-data").join(name))
    };
    let number = |at: usize| -> u64 {
        plain
            .get(at)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| usage())
    };
    match plain.first().copied() {
        Some("cost") => {
            cost(
                number(1) as usize,
                number(2),
                Duration::from_millis(number(3)),
                &data(4, "cost"),
            )
            .await
        }
        Some("grow") => {
            let variant = plain.get(1).copied().unwrap_or_else(|| usage());
            if !["full", "stepwise", "never-ready", "kill"].contains(&variant) {
                usage();
            }
            grow(variant, number(2), &opts, &data(3, "grow")).await
        }
        Some("halt") => halt(number(1), number(2), &opts, &data(3, "halt")).await,
        Some("single") => single(number(1), &opts, &data(2, "single")).await,
        Some("sabotage") => sabotage(number(1), number(2), &opts, &data(3, "sabotage")).await,
        Some("stall") => stall(number(1), number(2), &opts, &data(3, "stall")).await,
        Some("reset") => reset(number(1), number(2), &opts, &data(3, "reset")).await,
        Some("pace") => pace(number(1), number(2), &opts, &data(3, "pace")).await,
        _ => usage(),
    }
}
