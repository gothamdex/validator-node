//! The thread that owns the state: it serves queries between steps and runs
//! the steps. Everything else talks to it through [`Command`].
//!
//! A node on its own ([`run`]) makes a step every period out of what
//! arrived. A node of a committee ([`serve`]) runs the steps the settlement
//! decides, and tells the consensus what it holds.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy_primitives::{Address, B256};
use alloy_sol_types::SolValue;
use gothamdex_consensus::bls::{self, PublicKey, SecretKey};
use gothamdex_consensus::cert;
use gothamdex_engine::account::Account;
use gothamdex_engine::flow::{Closed, Fill, Trade};
use gothamdex_engine::num::Price;
use gothamdex_engine::settlement::{Deposit, Forced, MarketChange, Verdict};
use gothamdex_types::auth::SignedAction;
use gothamdex_types::batch::{Executed, MarketId, ShardId};
use gothamdex_types::header::BatchHeader;
use tokio::sync::oneshot;
use tracing::{error, info, warn};

use crate::cluster::Shared;
use crate::mempool::Mempool;
use crate::oracle::PriceBoard;
use gothamdex_verifier::batch::BatchRecord;
use gothamdex_verifier::core::{Core, FromL1, Input, Seal, StepOutput};

/// What became of a submitted message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receipt {
    /// Waiting for a micro-batch.
    Queued,
    Accepted {
        step: u64,
    },
    Rejected {
        step: u64,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct BookView {
    pub bids: Vec<(Price, u128)>,
    pub asks: Vec<(Price, u128)>,
    pub trades: Vec<(u64, Trade)>,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub step: u64,
    pub time_ms: u64,
    pub state_root: B256,
    pub queued: usize,
    pub accounts: usize,
}

/// A sealed batch as the committee signs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sealed {
    pub batch: u64,
    pub epoch: u64,
    /// What a validator signs: the header's digest for this deployment.
    pub digest: B256,
}

/// What the state holds and what waits for the next step, for the node's
/// settlement instance.
#[derive(Debug, Clone)]
pub struct View {
    pub step: u64,
    pub time_ms: u64,
    /// The last micro-batch of each shard in the state.
    pub chains: BTreeMap<ShardId, (u64, B256)>,
    pub homes: BTreeMap<MarketId, ShardId>,
    /// The next items of the L1 queues this node read, each with how long
    /// ago it read it.
    pub deposits: Vec<(Deposit, Duration)>,
    pub forced: Vec<(Forced, Duration)>,
    pub markets: Vec<((u64, MarketChange), Duration)>,
    /// Epoch and keys of the committee on L1, once read.
    pub committee: Option<(u64, Vec<PublicKey>)>,
    /// Set when, by this node's settings, the next step ends a batch.
    pub seal: Option<Seal>,
}

/// What a step left in the state.
#[derive(Debug, Clone)]
pub struct Applied {
    pub step: u64,
    pub chains: BTreeMap<ShardId, (u64, B256)>,
    /// The result of each micro-batch of the step, in their order.
    pub executed: Vec<Executed>,
    pub sealed: Option<Sealed>,
}

/// Items of an L1 queue shown to the consensus at once.
const SHOWN: usize = 256;
/// Unsigned batches looked for at the start, from the latest back. Only
/// the latest: an older one without a certificate here was most likely
/// signed while this node was away.
const UNSIGNED: u64 = 1;

pub enum Command {
    /// Replies with the id of the message, or `None` when the queue is full.
    Submit(Box<SignedAction>, oneshot::Sender<Option<B256>>),
    Receipt(B256, oneshot::Sender<Option<Receipt>>),
    Book(MarketId, usize, oneshot::Sender<Option<BookView>>),
    Account(Address, oneshot::Sender<Option<Account>>),
    Status(oneshot::Sender<Status>),
    /// Development networks only: a deposit that no Vault saw.
    DevDeposit {
        account: Address,
        token: Address,
        amount: u128,
    },
    /// From the L1 follower, in the order of the Vault's queue.
    L1Deposit(Deposit),
    /// From the L1 follower, in the order of the forced queue.
    L1Forced(Forced),
    /// The next change of the L1 market registry, with its version there.
    L1Market(u64, MarketChange),
    /// The committee of the registry's current epoch, in its order.
    Committee {
        epoch: u64,
        keys: Vec<PublicKey>,
    },
    /// The record of a sealed batch.
    Batch(u64, oneshot::Sender<Option<BatchRecord>>),
    /// The logged input of a step, as stored.
    Input(u64, oneshot::Sender<Option<Vec<u8>>>),
    /// Committee node: what the state holds and what waits.
    View(oneshot::Sender<View>),
    /// Committee node: runs a decided step. A step that fails stops the
    /// node; the answer then carries why.
    Step(Box<Input>, oneshot::Sender<Result<Applied, String>>),
    /// Committee node: the committee's signatures on a sealed batch.
    Certificate {
        batch: u64,
        bitmap: Vec<u8>,
        signature: Vec<u8>,
    },
    /// Committee node: the latest sealed batches without a certificate,
    /// oldest first.
    Unsigned(oneshot::Sender<Vec<Sealed>>),
    /// Committee node: messages another validator took from outside.
    Relayed(Vec<SignedAction>),
    /// Ends the thread once the step under way is done.
    Stop,
}

pub struct Options {
    pub period: Duration,
    /// Use the fixed prices of the genesis file in place of the oracle.
    pub dev_prices: bool,
    /// Oracle prices older than this are not used.
    pub max_price_age: Duration,
    /// Steps between two batches when there is something to post. Zero:
    /// the node seals no batch.
    pub seal_every: u64,
    /// Steps after which a batch is sealed even when nothing happened, so
    /// L1 sees the exchange alive. Zero: never.
    pub idle_every: u64,
    /// The validator's key for batch headers.
    pub bls: Option<SecretKey>,
    /// Where signed batches go to be posted to L1.
    pub submit: Option<tokio::sync::mpsc::UnboundedSender<BatchRecord>>,
    /// Committee node: what it shares with its consensus instances.
    pub cluster: Option<Arc<Shared>>,
}

const RECEIPTS: usize = 100_000;
const TRADES: usize = 200;

struct Runner {
    core: Core,
    mempool: Mempool,
    /// The next items of the L1 queues, each with when this node read it.
    deposits: Vec<(Deposit, Instant)>,
    forced: Vec<(Forced, Instant)>,
    markets: Vec<((u64, MarketChange), Instant)>,
    /// Epoch and keys of the committee, once L1 was read.
    committee: Option<(u64, Vec<PublicKey>)>,
    /// Steps since the last sealed batch.
    since_seal: u64,
    receipts: BTreeMap<B256, Receipt>,
    receipt_order: VecDeque<B256>,
    trades: BTreeMap<MarketId, VecDeque<(u64, Trade)>>,
    events: tokio::sync::broadcast::Sender<StepEvents>,
    stopped: bool,
}

fn aged<T: Clone>(queue: &[(T, Instant)]) -> Vec<(T, Duration)> {
    queue
        .iter()
        .take(SHOWN)
        .map(|(item, since)| (item.clone(), since.elapsed()))
        .collect()
}

fn unix_ms() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

impl Runner {
    /// Notes what became of a message; the oldest notes make room.
    fn remember(&mut self, id: B256, receipt: Receipt) {
        if self.receipts.insert(id, receipt).is_none() {
            self.receipt_order.push_back(id);
            if self.receipt_order.len() > RECEIPTS
                && let Some(old) = self.receipt_order.pop_front()
            {
                self.receipts.remove(&old);
            }
        }
    }

    fn handle(&mut self, command: Command, options: &Options) {
        match command {
            Command::L1Deposit(deposit) => self.queue_deposit(deposit),
            Command::L1Forced(forced) => self.queue_forced(forced),
            Command::L1Market(version, change) => self.queue_market(version, change),
            Command::Committee { epoch, keys } => {
                if let Some(cluster) = &options.cluster {
                    // The committee file names who this node counts votes
                    // of; L1 names whose signatures a batch needs.
                    let unlisted = keys
                        .iter()
                        .filter(|key| cluster.committee.by_bls(key).is_none())
                        .count();
                    let unregistered = cluster
                        .committee
                        .members()
                        .iter()
                        .filter(|member| !keys.contains(&member.bls))
                        .count();
                    if unlisted != 0 || unregistered != 0 {
                        error!(
                            epoch,
                            unlisted,
                            unregistered,
                            "the committee file and the committee on L1 differ"
                        );
                    }
                }
                self.committee = Some((epoch, keys));
                // A batch sealed before the committee was known.
                if let Err(error) = self.certify(options) {
                    error!(%error, "certifying the sealed batch failed");
                }
            }
            Command::Batch(id, reply) => {
                let record = self
                    .core
                    .batch_bytes(id)
                    .ok()
                    .flatten()
                    .and_then(|bytes| borsh::from_slice::<BatchRecord>(&bytes).ok());
                let _ = reply.send(record);
            }
            Command::Input(step, reply) => {
                let _ = reply.send(self.core.input_bytes(step).ok().flatten());
            }
            Command::Submit(action, reply) => {
                let id = action.action.signing_hash(self.core.settlement().domain());
                let queued = match &options.cluster {
                    Some(cluster) => {
                        let shard = self.core.route(&action.action);
                        let queued = cluster.pool().insert(shard, (*action).clone()).is_some();
                        if queued {
                            cluster.relay(*action);
                        }
                        queued
                    }
                    None => self.mempool.push(*action),
                };
                if queued {
                    self.remember(id, Receipt::Queued);
                }
                let _ = reply.send(queued.then_some(id));
            }
            Command::Relayed(actions) => {
                if let Some(cluster) = &options.cluster {
                    for action in actions {
                        let shard = self.core.route(&action.action);
                        cluster.pool().insert(shard, action);
                    }
                }
            }
            Command::View(reply) => {
                let _ = reply.send(View {
                    step: self.core.step(),
                    time_ms: self.core.time_ms(),
                    chains: self.core.chains().clone(),
                    homes: self.core.settlement().meta().homes.clone(),
                    deposits: aged(&self.deposits),
                    forced: aged(&self.forced),
                    markets: aged(&self.markets),
                    committee: self.committee.clone(),
                    seal: self.seal_due(options),
                });
            }
            Command::Step(input, reply) => {
                // What this node read from L1 and the step took is done.
                let result = self.advance(&input, options);
                self.drop_applied();
                match result {
                    Ok(applied) => {
                        let _ = reply.send(Ok(applied));
                    }
                    Err(fault) => {
                        error!(step = input.step, error = %fault, "step failed; the node stops");
                        let _ = reply.send(Err(format!("{fault:#}")));
                        self.stopped = true;
                    }
                }
            }
            Command::Certificate {
                batch,
                bitmap,
                signature,
            } => {
                if let Err(error) = self.certified(batch, bitmap, signature, options) {
                    error!(%error, batch, "storing the certificate of a batch failed");
                }
            }
            Command::Unsigned(reply) => {
                let _ = reply.send(self.unsigned());
            }
            Command::Stop => self.stopped = true,
            Command::Receipt(id, reply) => {
                let _ = reply.send(self.receipts.get(&id).cloned());
            }
            Command::Book(market, depth, reply) => {
                let home = self.core.settlement().meta().homes.get(&market).copied();
                let view = home.and_then(|shard| self.core.shard(shard)).map(|shard| {
                    let book = shard.book(market);
                    BookView {
                        bids: book.map(|b| b.depth(true, depth)).unwrap_or_default(),
                        asks: book.map(|b| b.depth(false, depth)).unwrap_or_default(),
                        trades: self
                            .trades
                            .get(&market)
                            .map(|trades| trades.iter().cloned().collect())
                            .unwrap_or_default(),
                    }
                });
                let _ = reply.send(view);
            }
            Command::Account(address, reply) => {
                let _ = reply.send(self.core.account(address).cloned());
            }
            Command::Status(reply) => {
                let _ = reply.send(Status {
                    step: self.core.step(),
                    time_ms: self.core.time_ms(),
                    state_root: self.core.state_root(),
                    queued: match &options.cluster {
                        Some(cluster) => cluster.pool().len(),
                        None => self.mempool.len(),
                    },
                    accounts: self.core.settlement().accounts().len(),
                });
            }
            Command::DevDeposit {
                account,
                token,
                amount,
            } => {
                let applied = self.core.settlement().meta().deposits;
                let index = applied.saturating_add(self.deposits.len() as u64);
                self.deposits.push((
                    Deposit {
                        index,
                        account,
                        token,
                        amount,
                    },
                    Instant::now(),
                ));
            }
        }
    }

    /// The seal of the next step, when its turn has come: the batch has
    /// something to carry, or L1 has heard nothing for too long. Without a
    /// committee from L1 there is nobody to sign, and no batch.
    fn seal_due(&self, options: &Options) -> Option<Seal> {
        let waited = self.since_seal.saturating_add(1);
        match &self.committee {
            Some((epoch, _)) if options.seal_every != 0 => {
                let due = waited >= options.seal_every && self.core.batch_has_news();
                let idle = options.idle_every != 0 && waited >= options.idle_every;
                (due || idle).then_some(Seal { epoch: *epoch })
            }
            _ => None,
        }
    }

    /// Drops the items of the L1 queues the state already holds: a step
    /// another validator proposed took them.
    fn drop_applied(&mut self) {
        let meta = self.core.settlement().meta();
        let (deposits, forced, version) = (meta.deposits, meta.forced, meta.market_version);
        self.deposits
            .retain(|(deposit, _)| deposit.index >= deposits);
        self.forced
            .retain(|(forced_item, _)| forced_item.index >= forced);
        self.markets.retain(|((at, _), _)| *at > version);
    }

    /// Runs a step and takes note of what it did.
    fn advance(&mut self, input: &Input, options: &Options) -> anyhow::Result<Applied> {
        let domain = self.core.settlement().domain().clone();
        let ids: Vec<Vec<B256>> = input
            .batches
            .iter()
            .map(|batch| {
                batch
                    .actions
                    .iter()
                    .map(|a| a.action.signing_hash(&domain))
                    .collect()
            })
            .collect();
        let output = self.core.run(input)?;
        self.record(&ids, &output);
        let sealed = if input.seal.is_some() {
            self.since_seal = 0;
            self.certify(options)?;
            let genesis = self.core.genesis();
            self.core.sealed()?.map(|sealed| Sealed {
                batch: sealed.header.batchId,
                epoch: sealed.header.epoch,
                digest: sealed
                    .header
                    .signing_digest(genesis.chain_id, genesis.inbox),
            })
        } else {
            self.since_seal = self.since_seal.saturating_add(1);
            None
        };
        let deployment = *self.core.deployment();
        let mut executed = Vec::with_capacity(input.batches.len());
        for (batch, outcome) in input.batches.iter().zip(&output.outcomes) {
            let book_root = self
                .core
                .shard(batch.shard)
                .map(gothamdex_engine::shard::Shard::book_root)
                .unwrap_or_default();
            executed.push(Executed {
                shard: batch.shard,
                start: batch.start,
                height: batch.height,
                micro_batch: batch
                    .id(&deployment)
                    .map_err(|_| anyhow::anyhow!("encoding a micro-batch"))?,
                round: output.step,
                result_root: outcome.root(),
                book_root,
            });
        }
        let _ = self.events.send(StepEvents {
            step: output.step,
            time_ms: output.time_ms,
            state_root: output.state_root,
            fills: output
                .outcomes
                .iter()
                .flat_map(|o| o.fills.clone())
                .collect(),
            closed: output
                .outcomes
                .iter()
                .flat_map(|o| o.closed.clone())
                .collect(),
            trades: output
                .outcomes
                .iter()
                .flat_map(|o| o.trades.clone())
                .collect(),
        });
        Ok(Applied {
            step: output.step,
            chains: self.core.chains().clone(),
            executed,
            sealed,
        })
    }

    /// The latest sealed batches this node holds no certificate of.
    fn unsigned(&self) -> Vec<Sealed> {
        let genesis = self.core.genesis();
        let latest = self.core.batches_sealed();
        let mut found = Vec::new();
        for id in (latest.saturating_sub(UNSIGNED).saturating_add(1)..=latest).rev() {
            let record = self
                .core
                .batch_bytes(id)
                .ok()
                .flatten()
                .and_then(|bytes| borsh::from_slice::<BatchRecord>(&bytes).ok());
            let Some(record) = record else {
                break;
            };
            if record.is_signed() {
                break;
            }
            let Ok(header) = BatchHeader::abi_decode(&record.header) else {
                break;
            };
            found.push(Sealed {
                batch: id,
                epoch: header.epoch,
                digest: header.signing_digest(genesis.chain_id, genesis.inbox),
            });
        }
        found.reverse();
        found
    }

    /// Stores the committee's signatures on a batch and hands the batch to
    /// the L1 submitter. The consensus checked them against the header this
    /// node holds.
    fn certified(
        &mut self,
        batch: u64,
        bitmap: Vec<u8>,
        signature: Vec<u8>,
        options: &Options,
    ) -> anyhow::Result<()> {
        let Some(bytes) = self.core.batch_bytes(batch)? else {
            anyhow::bail!("no record of the batch");
        };
        let mut record: BatchRecord = borsh::from_slice(&bytes)?;
        if record.is_signed() {
            return Ok(());
        }
        record.bitmap = bitmap;
        record.signature = signature;
        self.core.put_batch(batch, &borsh::to_vec(&record)?)?;
        info!(batch, "batch signed by the committee");
        if let Some(submit) = &options.submit {
            let _ = submit.send(record);
        }
        Ok(())
    }

    /// Queues the next item of an L1 queue. The follower reads from the
    /// deployment block after every start, so what was already applied or
    /// queued comes again and is dropped here.
    fn queue_deposit(&mut self, deposit: Deposit) {
        let applied = self.core.settlement().meta().deposits;
        let expected = applied.saturating_add(self.deposits.len() as u64);
        if deposit.index == expected {
            self.deposits.push((deposit, Instant::now()));
        } else if deposit.index > expected {
            warn!(
                index = deposit.index,
                expected, "a deposit arrived ahead of its turn; dropped"
            );
        }
    }

    fn queue_forced(&mut self, forced: Forced) {
        let applied = self.core.settlement().meta().forced;
        let expected = applied.saturating_add(self.forced.len() as u64);
        if forced.index == expected {
            self.forced.push((forced, Instant::now()));
        } else if forced.index > expected {
            warn!(
                index = forced.index,
                expected, "a forced request arrived ahead of its turn; dropped"
            );
        }
    }

    fn queue_market(&mut self, version: u64, change: MarketChange) {
        let applied = self.core.settlement().meta().market_version;
        let expected = applied
            .saturating_add(self.markets.len() as u64)
            .saturating_add(1);
        if version == expected {
            self.markets.push(((version, change), Instant::now()));
        } else if version > expected {
            warn!(
                version,
                expected, "a market change arrived ahead of its turn; dropped"
            );
        }
    }

    /// Stores the record of the batch the last step sealed, signed if this
    /// node can sign it, and hands a certified one to the L1 submitter.
    /// Safe to run again: after a restart, or when the committee arrives
    /// after the batch was sealed.
    fn certify(&mut self, options: &Options) -> anyhow::Result<()> {
        let Some(sealed) = self.core.sealed()? else {
            return Ok(());
        };
        let id = sealed.header.batchId;
        let known = match self.core.batch_bytes(id)? {
            Some(bytes) => Some(borsh::from_slice::<BatchRecord>(&bytes)?),
            None => None,
        };
        if known.as_ref().is_some_and(BatchRecord::is_signed) {
            return Ok(());
        }
        let mut record = BatchRecord {
            id,
            header: sealed.header.abi_encode(),
            withdrawals: sealed.withdrawals,
            first_step: sealed.first_step,
            last_step: sealed.last_step,
            bitmap: Vec::new(),
            signature: Vec::new(),
        };
        if let (Some(key), Some((epoch, keys))) = (&options.bls, &self.committee)
            && *epoch == sealed.header.epoch
            && let Some(position) = keys.iter().position(|k| *k == key.public())
        {
            let genesis = self.core.genesis();
            let signature = cert::sign_header(key, &sealed.header, genesis.chain_id, genesis.inbox);
            if bls::is_quorum(1, keys.len()) {
                let cert = cert::assemble(&[(position, signature)], keys.len())?;
                record.bitmap = cert.bitmap;
                record.signature = cert.signature.to_evm().to_vec();
            } else {
                // The other validators' signatures come with consensus.
                info!(
                    batch = id,
                    validators = keys.len(),
                    "header signed; no quorum alone"
                );
            }
        }
        if known.is_none() || record.is_signed() {
            self.core.put_batch(id, &borsh::to_vec(&record)?)?;
        }
        info!(
            batch = id,
            steps = %format_args!("{}..={}", record.first_step, record.last_step),
            withdrawals = record.withdrawals.len(),
            signed = record.is_signed(),
            "batch sealed"
        );
        if record.is_signed()
            && let Some(submit) = &options.submit
        {
            let _ = submit.send(record);
        }
        Ok(())
    }

    fn record(&mut self, ids: &[Vec<B256>], output: &StepOutput) {
        for (ids, verdicts) in ids.iter().zip(&output.verdicts) {
            for (id, verdict) in ids.iter().zip(verdicts) {
                let receipt = match verdict {
                    Verdict::Accepted => Receipt::Accepted { step: output.step },
                    Verdict::Rejected(reason) => Receipt::Rejected {
                        step: output.step,
                        reason: format!("{reason:?}"),
                    },
                };
                // Also a message another validator took: kept like the
                // node's own, so the list stays bounded.
                self.remember(*id, receipt);
            }
        }
        for outcome in &output.outcomes {
            for trade in &outcome.trades {
                let trades = self.trades.entry(trade.market).or_default();
                trades.push_back((output.time_ms, trade.clone()));
                if trades.len() > TRADES {
                    trades.pop_front();
                }
            }
        }
    }
}

/// What a step produced, for whoever follows the node (events, later the
/// access node).
#[derive(Debug, Clone)]
#[allow(dead_code, reason = "read by the feed to the access node (M2)")]
pub struct StepEvents {
    pub step: u64,
    pub time_ms: u64,
    pub state_root: B256,
    pub fills: Vec<Fill>,
    pub closed: Vec<Closed>,
    pub trades: Vec<Trade>,
}

fn runner(core: Core, events: tokio::sync::broadcast::Sender<StepEvents>) -> Runner {
    Runner {
        core,
        mempool: Mempool::new(2_000, 500, 50_000),
        deposits: Vec::new(),
        forced: Vec::new(),
        markets: Vec::new(),
        committee: None,
        since_seal: 0,
        receipts: BTreeMap::new(),
        receipt_order: VecDeque::new(),
        trades: BTreeMap::new(),
        events,
        stopped: false,
    }
}

/// Runs until every sender of `commands` is gone, or a step fails. A failed
/// step means the node cannot go on: it stops and does not sign.
pub fn run(
    core: Core,
    commands: Receiver<Command>,
    board: PriceBoard,
    options: Options,
    events: tokio::sync::broadcast::Sender<StepEvents>,
) -> anyhow::Result<()> {
    let mut runner = runner(core, events);
    info!(step = runner.core.step(), root = %runner.core.state_root(), "state ready");
    let mut next = Instant::now() + options.period;
    loop {
        loop {
            let wait = next.saturating_duration_since(Instant::now());
            match commands.recv_timeout(wait) {
                Ok(command) => runner.handle(command, &options),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            if runner.stopped {
                return Ok(());
            }
        }
        next += options.period;

        let now = unix_ms();
        let prices = if options.dev_prices {
            runner.core.genesis().dev_prices()
        } else {
            board.fresh(now / 1_000, options.max_price_age.as_secs())
        };
        let actions = runner.mempool.take();
        fn items<T>(queue: &mut Vec<(T, Instant)>) -> Vec<T> {
            std::mem::take(queue)
                .into_iter()
                .map(|(item, _)| item)
                .collect()
        }
        let l1 = FromL1 {
            deposits: items(&mut runner.deposits),
            forced: items(&mut runner.forced),
            markets: items(&mut runner.markets),
        };
        let seal = runner.seal_due(&options);
        let input = runner.core.build(now, prices, l1, actions, seal)?;
        if let Err(fault) = runner.advance(&input, &options) {
            error!(step = input.step, error = %fault, "step failed; the node stops");
            return Err(fault);
        }
    }
}

/// The state thread of a committee node: runs the steps the settlement
/// decides and answers what it is asked, until it is told to stop or a
/// step fails. A failed step means the node cannot go on: it stops and does
/// not sign.
pub fn serve(
    core: Core,
    commands: Receiver<Command>,
    options: Options,
    events: tokio::sync::broadcast::Sender<StepEvents>,
) -> anyhow::Result<()> {
    let mut runner = runner(core, events);
    info!(step = runner.core.step(), root = %runner.core.state_root(), "state ready");
    // A batch sealed before a stop and not yet stored.
    runner.certify(&options)?;
    while let Ok(command) = commands.recv() {
        let failed = matches!(command, Command::Step(..));
        runner.handle(command, &options);
        if runner.stopped {
            if failed {
                anyhow::bail!("a decided step failed");
            }
            return Ok(());
        }
    }
    Ok(())
}
