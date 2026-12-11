//! The state machine of the exchange as one process runs it: every step is
//! one round that carries a micro-batch for each shard. A validator node
//! drives it with the steps it makes; a verifier with the steps it reads
//! from the data of a batch.
//!
//! A step reserves at the settlement, matches in the shards and settles, the
//! three stages of `spec/decisions/0003`, one after the other in the same
//! step. With consensus (M2) the same stages are driven by decided rounds
//! and certificates instead.
//!
//! The input of a step is written to the log before it is applied, and the
//! result is committed after; see `gothamdex-state` for what a crash in
//! between leaves and how a start recovers.

use std::collections::BTreeMap;
use std::path::Path;

use alloy_primitives::{Address, B256, keccak256};
use anyhow::{Context, anyhow, bail};
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_engine::account::{Account, Accounts, leaf};
use gothamdex_engine::evidence::{self, FillLeaf, MessageLeaf};
use gothamdex_engine::flow::Outcome;
use gothamdex_engine::market::Prices;
use gothamdex_engine::num::Price;
use gothamdex_engine::settlement::{
    Deposit, Forced, MarketChange, Meta, Settlement, Verdict, Withdrawal,
};
use gothamdex_engine::shard::Shard;
use gothamdex_engine::time::{self, TimeBounds};
use gothamdex_engine::{margin, merkle};
use gothamdex_state::{Change, Store};
use gothamdex_types::auth::SignedAction;
use gothamdex_types::batch::{Deployment, MarketId, MicroBatch, ShardId};
use gothamdex_types::eip712::{self, Action};
use gothamdex_types::header::{self, BatchHeader, TokenAmount};

use crate::genesis::Genesis;

/// Key of the leaf that holds everything of the state that is not an
/// account. Account keys are hashes of 20 bytes, so this cannot be one.
fn meta_key() -> B256 {
    keccak256(b"GothamDEX settlement meta v0")
}

/// What one step applies. Stored in the log.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct Input {
    pub step: u64,
    pub time_ms: u64,
    pub prices: Prices,
    pub deposits: Vec<Deposit>,
    /// Requests of the L1 forced queue, in its order.
    pub forced: Vec<Forced>,
    /// Changes of the L1 market registry, each with its version there.
    pub markets: Vec<(u64, MarketChange)>,
    /// One micro-batch per shard, ascending by shard.
    pub batches: Vec<MicroBatch>,
    /// Ends a batch with this step: its header covers everything since the
    /// last one.
    pub seal: Option<Seal>,
}

/// What was read from L1 since the last step, each queue in its order.
#[derive(Debug, Clone, Default)]
pub struct FromL1 {
    pub deposits: Vec<Deposit>,
    pub forced: Vec<Forced>,
    pub markets: Vec<(u64, MarketChange)>,
}

/// What ends a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Seal {
    /// Epoch of the committee that signs the header.
    pub epoch: u64,
}

/// What the header of the batch being filled is made from. Part of the
/// state, so every node builds the same header and a node that restarts
/// can build it again.
#[derive(Debug, Clone, Default, BorshSerialize, BorshDeserialize)]
struct BatchAcc {
    /// Batches sealed before this one.
    sealed: u64,
    /// First step of the batch; zero before its first step.
    first_step: u64,
    /// State root when the batch began.
    prev_state_root: B256,
    /// Chain of the hashes of the step inputs.
    data: B256,
    /// Chain of the result roots of the settled micro-batches.
    events: B256,
    withdrawals: Vec<Withdrawal>,
    /// Fills settled in the batch.
    fills: u64,
    /// How far the two L1 queues were applied when the batch began.
    deposits_before: u64,
    forced_before: u64,
    /// Set by the step that ends the batch. The next step starts a new one.
    seal: Option<Seal>,
}

/// A batch that is sealed and waits for signatures.
#[derive(Debug, Clone)]
pub struct SealedBatch {
    pub header: BatchHeader,
    /// The leaves of the header's withdrawals root, in order.
    pub withdrawals: Vec<Withdrawal>,
    /// The steps whose inputs the batch is rebuilt from.
    pub first_step: u64,
    pub last_step: u64,
}

/// State that is not an account: stored as one leaf and with the checkpoint.
#[derive(Debug, Clone, Default, BorshSerialize, BorshDeserialize)]
struct NodeMeta {
    genesis: B256,
    settlement: Meta,
    /// Where each book of each shard is centred.
    centers: BTreeMap<ShardId, BTreeMap<MarketId, Price>>,
    /// Height and id of the last micro-batch of each shard.
    chains: BTreeMap<ShardId, (u64, B256)>,
    time_ms: u64,
    batch: BatchAcc,
}

/// What a step did.
#[derive(Debug, Clone)]
pub struct StepOutput {
    pub step: u64,
    pub time_ms: u64,
    /// For each micro-batch of the input: the verdict on each of its messages.
    pub verdicts: Vec<Vec<Verdict>>,
    pub outcomes: Vec<Outcome>,
    /// The withdrawals the step granted: leaves of the batch's withdrawals
    /// root.
    pub withdrawals: Vec<Withdrawal>,
    pub state_root: B256,
    pub evidence: StepEvidence,
}

/// What a step put into the data chain of its batch (`evidence` in the
/// engine): what a proof about one of its messages is built from.
#[derive(Debug, Clone)]
pub struct StepEvidence {
    /// The chain before the step; zero for the first step of a batch.
    pub before: B256,
    /// Hash of the input of the step.
    pub input_hash: B256,
    /// One leaf for each message of the step, in the order of its
    /// micro-batches.
    pub messages: Vec<MessageLeaf>,
}

#[derive(Debug)]
pub struct Core {
    genesis: Genesis,
    deployment: Deployment,
    settlement: Settlement,
    shards: BTreeMap<ShardId, Shard>,
    chains: BTreeMap<ShardId, (u64, B256)>,
    store: Store,
    step: u64,
    time_ms: u64,
    state_root: B256,
    accounts_root: B256,
    batch: BatchAcc,
}

/// How far the time of a step may be from the outside clocks. Without an L1
/// block and an oracle time (M1) only the rule of never going back applies.
const BOUNDS: TimeBounds = TimeBounds {
    behind_ms: 30_000,
    ahead_ms: 5_000,
};

impl Core {
    /// Opens the state under `dir` and brings it to the end of its log.
    pub fn open(dir: &Path, genesis: Genesis, buckets: u32) -> anyhow::Result<Self> {
        let store = Store::open(dir, buckets)?;
        let checkpoint = store.verify()?;
        let config = genesis.config();
        let domain = eip712::domain(genesis.chain_id, genesis.vault);
        let deployment = Deployment {
            chain_id: genesis.chain_id,
            inbox: genesis.inbox,
        };

        let mut core = match checkpoint {
            None => {
                let mut settlement = Settlement::new(config, domain, genesis.homes());
                // Referrals signed before the start. Their accounts are
                // written to the tree with the first step, so the root
                // before it stays that of an empty tree.
                for (account, referrer) in &genesis.referred {
                    settlement
                        .import_referral(*account, *referrer)
                        .map_err(|fault| anyhow!("importing a referral: {fault}"))?;
                }
                let shards = genesis
                    .shards()
                    .into_iter()
                    .map(|id| (id, Shard::new(id)))
                    .collect();
                let mut core = Self {
                    genesis,
                    deployment,
                    settlement,
                    shards,
                    chains: BTreeMap::new(),
                    store,
                    step: 0,
                    time_ms: 0,
                    state_root: B256::ZERO,
                    accounts_root: B256::ZERO,
                    batch: BatchAcc::default(),
                };
                // The root before the first step: an empty tree and empty
                // books. It depends on the number of shards and on nothing
                // else, and is what the L1 contract is deployed with.
                core.accounts_root = core.store.root();
                core.state_root = core.compute_root(core.accounts_root);
                core.batch.prev_state_root = core.state_root;
                core
            }
            Some(checkpoint) => {
                let meta: NodeMeta =
                    borsh::from_slice(&checkpoint.meta).context("decoding the checkpoint")?;
                if meta.genesis != genesis.hash {
                    bail!("the stored state was made from another genesis file");
                }
                let mut accounts = Vec::new();
                for (expected, (slot, bytes)) in store.leaves()?.into_iter().enumerate() {
                    if usize::try_from(slot).ok() != Some(expected) {
                        bail!("the log lacks the account at position {expected}");
                    }
                    let account: Account =
                        borsh::from_slice(&bytes).context("decoding an account")?;
                    accounts.push(account);
                }
                let accounts =
                    Accounts::restore(accounts).map_err(|_| anyhow!("too many accounts"))?;
                let settlement = Settlement::restore(config, domain, accounts, meta.settlement);
                let mut shards = BTreeMap::new();
                for id in genesis.shards() {
                    let centers = meta.centers.get(&id).cloned().unwrap_or_default();
                    let shard =
                        Shard::rebuild(id, settlement.accounts(), &centers, &settlement.config)?;
                    shards.insert(id, shard);
                }
                let mut core = Self {
                    genesis,
                    deployment,
                    settlement,
                    shards,
                    chains: meta.chains,
                    store,
                    step: checkpoint.step,
                    time_ms: meta.time_ms,
                    state_root: B256::ZERO,
                    accounts_root: checkpoint.root,
                    batch: meta.batch,
                };
                core.state_root = core.compute_root(checkpoint.root);
                core
            }
        };

        // Steps the log holds past the checkpoint are applied again.
        for (number, bytes) in core.store.inputs_after(core.step)? {
            let input: Input = borsh::from_slice(&bytes)
                .with_context(|| format!("decoding the input of step {number}"))?;
            core.apply(&input)?;
        }
        Ok(core)
    }

    fn compute_root(&self, accounts_root: B256) -> B256 {
        let shard_roots: Vec<B256> = self.shards.values().map(Shard::book_root).collect();
        header::state_root(accounts_root, &shard_roots)
    }

    pub const fn step(&self) -> u64 {
        self.step
    }

    pub const fn time_ms(&self) -> u64 {
        self.time_ms
    }

    pub const fn state_root(&self) -> B256 {
        self.state_root
    }

    /// Batches sealed so far, the one the last step sealed included.
    pub const fn batches_sealed(&self) -> u64 {
        if self.batch.seal.is_some() {
            self.batch.sealed.saturating_add(1)
        } else {
            self.batch.sealed
        }
    }

    pub const fn settlement(&self) -> &Settlement {
        &self.settlement
    }

    pub const fn genesis(&self) -> &Genesis {
        &self.genesis
    }

    /// The last micro-batch of each shard the state holds: its height and
    /// its id. A shard that has none yet is not listed.
    pub const fn chains(&self) -> &BTreeMap<ShardId, (u64, B256)> {
        &self.chains
    }

    /// The deployment every id and signature of the exchange is bound to.
    pub const fn deployment(&self) -> &Deployment {
        &self.deployment
    }

    /// The shards of the exchange, ascending.
    pub fn shard_ids(&self) -> Vec<ShardId> {
        self.shards.keys().copied().collect()
    }

    pub fn shard(&self, id: ShardId) -> Option<&Shard> {
        self.shards.get(&id)
    }

    /// Root of the tree of accounts after the last step.
    pub const fn accounts_root(&self) -> B256 {
        self.accounts_root
    }

    /// The leaf of an account as the tree of accounts holds it, and its
    /// path to [`Self::accounts_root`] from the leaf up: what the escape
    /// hatch on L1 asks for. `None` for an account that never deposited.
    pub fn account_proof(&self, address: Address) -> anyhow::Result<Option<(Vec<u8>, Vec<B256>)>> {
        let Some(account) = self.account(address) else {
            return Ok(None);
        };
        let Some(path) = self.store.prove(keccak256(address))? else {
            return Ok(None);
        };
        Ok(Some((leaf(account), path)))
    }

    pub fn account(&self, address: Address) -> Option<&Account> {
        let accounts = self.settlement.accounts();
        accounts.get(accounts.id(address)?)
    }

    /// The shard a message goes to: the one that matches its market, or
    /// that holds the order it cancels. Messages about no market go to the
    /// first shard.
    pub fn route(&self, action: &Action) -> ShardId {
        let homes = &self.settlement.meta().homes;
        let first = self.shards.keys().next().copied().unwrap_or(0);
        let market = match action {
            Action::Order(order) => Some(order.market),
            Action::Stop(stop) => Some(stop.market),
            Action::Cancel(cancel) => self
                .account(cancel.account)
                .and_then(|account| account.order(cancel.nonce))
                .map(|order| order.market),
            _ => None,
        };
        market
            .and_then(|market| homes.get(&market).copied())
            .unwrap_or(first)
    }

    /// Makes the input of the next step from what arrived since the last.
    pub fn build(
        &self,
        time_ms: u64,
        prices: Prices,
        l1: FromL1,
        actions: Vec<SignedAction>,
        seal: Option<Seal>,
    ) -> anyhow::Result<Input> {
        let mut by_shard: BTreeMap<ShardId, Vec<SignedAction>> =
            self.shards.keys().map(|id| (*id, Vec::new())).collect();
        for action in actions {
            let shard = self.route(&action.action);
            by_shard.entry(shard).or_default().push(action);
        }
        let time_ms = time::clamp(time_ms, self.time_ms, 0, 0, BOUNDS);
        let mut batches = Vec::new();
        for (shard, actions) in by_shard {
            let (height, parent) = self.chains.get(&shard).copied().unwrap_or((0, B256::ZERO));
            batches.push(MicroBatch {
                shard,
                start: 0,
                height: height.checked_add(1).context("height overflow")?,
                parent,
                time_ms,
                takes_over: false,
                actions,
            });
        }
        let step = self.step.checked_add(1).context("step overflow")?;
        Ok(Input {
            step,
            time_ms,
            prices,
            deposits: l1.deposits,
            forced: l1.forced,
            markets: l1.markets,
            batches,
            seal,
        })
    }

    /// The header of the batch the last step sealed, with the withdrawals
    /// under its withdrawals root. `None` when the last step sealed nothing.
    /// Built from the state alone, so it is the same after a restart and on
    /// every node.
    pub fn sealed(&self) -> anyhow::Result<Option<SealedBatch>> {
        let Some(seal) = self.batch.seal else {
            return Ok(None);
        };
        let meta = self.settlement.meta();
        let config = &self.settlement.config;
        let owed = margin::liabilities(
            self.settlement.accounts(),
            config,
            &meta.prices,
            &meta.markets,
        )?;
        let mut liabilities = Vec::with_capacity(owed.len());
        for (token, amount) in owed {
            let token = config
                .token(token)
                .context("liability in an unlisted token")?
                .address;
            liabilities.push(TokenAmount { token, amount });
        }
        liabilities.sort_by_key(|liability| liability.token);
        let header = BatchHeader {
            batchId: self
                .batch
                .sealed
                .checked_add(1)
                .context("batch number overflow")?,
            epoch: seal.epoch,
            engineVersion: gothamdex_engine::FORMAT_VERSION,
            round: self.step,
            prevStateRoot: self.batch.prev_state_root,
            stateRoot: self.state_root,
            accountsRoot: self.accounts_root,
            shardRoots: self.shards.values().map(Shard::book_root).collect(),
            dataRoot: self.batch.data,
            eventsRoot: self.batch.events,
            withdrawalsRoot: merkle::withdrawals_root(&self.batch.withdrawals),
            pricesRoot: merkle::prices_root(&meta.prices, config, &meta.markets)?,
            depositCount: meta.deposits,
            depositQueueHash: meta.deposit_hash,
            forcedCount: meta.forced,
            forcedQueueHash: meta.forced_hash,
            totalLiabilities: liabilities,
        };
        header
            .check_form()
            .map_err(|error| anyhow!("the sealed header is malformed: {error:?}"))?;
        Ok(Some(SealedBatch {
            header,
            withdrawals: self.batch.withdrawals.clone(),
            first_step: self.batch.first_step,
            last_step: self.step,
        }))
    }

    /// The logged input of a step, as it was stored.
    pub fn input_bytes(&self, step: u64) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.store.input(step)?)
    }

    pub fn put_batch(&self, id: u64, record: &[u8]) -> anyhow::Result<()> {
        Ok(self.store.put_batch(id, record)?)
    }

    pub fn batch_bytes(&self, id: u64) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.store.batch(id)?)
    }

    /// Whether anything happened since the last sealed batch that a header
    /// would carry to L1: a withdrawal, a deposit or a forced request
    /// applied, or a trade.
    pub fn batch_has_news(&self) -> bool {
        let meta = self.settlement.meta();
        self.batch.seal.is_none()
            && (!self.batch.withdrawals.is_empty()
                || self.batch.fills != 0
                || meta.deposits != self.batch.deposits_before
                || meta.forced != self.batch.forced_before)
    }

    /// Logs the input of a step, then applies it.
    pub fn run(&mut self, input: &Input) -> anyhow::Result<StepOutput> {
        self.store.append(input.step, &borsh::to_vec(input)?)?;
        self.apply(input)
    }

    fn apply(&mut self, input: &Input) -> anyhow::Result<StepOutput> {
        if self.step.checked_add(1) != Some(input.step) {
            bail!("step {} does not follow step {}", input.step, self.step);
        }
        if input.time_ms <= self.time_ms && self.step != 0 {
            bail!("the time of step {} does not advance", input.step);
        }
        // The step after a sealed batch starts the next one, from the root
        // the sealed header carries.
        if self.batch.seal.is_some() {
            self.batch = BatchAcc {
                sealed: self
                    .batch
                    .sealed
                    .checked_add(1)
                    .context("batch number overflow")?,
                prev_state_root: self.state_root,
                deposits_before: self.settlement.meta().deposits,
                forced_before: self.settlement.meta().forced,
                ..BatchAcc::default()
            };
        }
        if self.batch.first_step == 0 {
            self.batch.first_step = input.step;
        }

        self.settlement
            .begin_round(input.step, input.time_ms, &input.prices)?;
        for (version, change) in &input.markets {
            self.settlement.change_market(*version, change)?;
        }
        for deposit in &input.deposits {
            self.settlement.deposit(deposit)?;
        }
        // In the order their numbers were given: forced requests, accounts
        // that leave, then what the micro-batches of the step grant.
        let mut withdrawals = Vec::new();
        for forced in &input.forced {
            withdrawals.extend(self.settlement.force(forced)?);
        }
        withdrawals.extend(self.settlement.sweep_exits()?);
        if !self.settlement.expire()?.is_empty() {
            bail!("a micro-batch became void, which a single node never lets happen");
        }

        let mut reserved = Vec::new();
        let mut messages = Vec::new();
        for batch in &input.batches {
            batch
                .check_form()
                .map_err(|error| anyhow!("malformed micro-batch: {error:?}"))?;
            let (height, parent) = self
                .chains
                .get(&batch.shard)
                .copied()
                .unwrap_or((0, B256::ZERO));
            if height.checked_add(1) != Some(batch.height) || parent != batch.parent {
                bail!(
                    "micro-batch {} of shard {} does not follow",
                    batch.height,
                    batch.shard
                );
            }
            let id = batch
                .id(&self.deployment)
                .map_err(|error| anyhow!("encoding a micro-batch: {error:?}"))?;
            self.chains.insert(batch.shard, (batch.height, id));
            let result = self.settlement.reserve(batch)?;
            for (place, (signed, verdict)) in batch.actions.iter().zip(&result.verdicts).enumerate()
            {
                let leaf = MessageLeaf::of(
                    input.step,
                    batch.shard,
                    u32::try_from(place).context("too many messages in a micro-batch")?,
                    signed,
                    matches!(verdict, Verdict::Accepted),
                    self.settlement.domain(),
                );
                messages.push(leaf);
            }
            reserved.push(result);
        }
        // What the batch commits to for this step: its input, and one leaf
        // for each message with what the engine decided (`evidence`).
        let evidence = StepEvidence {
            before: self.batch.data,
            input_hash: keccak256(borsh::to_vec(input)?),
            messages,
        };
        let leaves: Vec<B256> = evidence.messages.iter().map(MessageLeaf::hash).collect();
        self.batch.data = evidence::link(
            self.batch.data,
            evidence::data_item(evidence.input_hash, evidence::leaves_root(&leaves)),
        );
        // Shards share nothing, so this loop can run on several threads.
        let mut outcomes = Vec::new();
        for reserved in &reserved {
            let shard = self
                .shards
                .get_mut(&reserved.package.shard)
                .with_context(|| format!("no shard {}", reserved.package.shard))?;
            outcomes.push(shard.execute(&reserved.package, &self.settlement.config)?);
        }
        // Applied in the order of the shards, whatever order they finished in.
        let mut results = B256::ZERO;
        let mut fills = Vec::new();
        for outcome in &outcomes {
            self.settlement.settle(outcome)?;
            results = evidence::link(results, outcome.root());
            for fill in &outcome.fills {
                let account = self
                    .settlement
                    .accounts()
                    .get(fill.key.account)
                    .context("a fill for an unknown account")?
                    .address;
                let leaf = FillLeaf {
                    step: input.step,
                    shard: outcome.shard,
                    account,
                    market: fill.key.market,
                    nonce: fill.key.nonce,
                    is_buy: fill.is_buy,
                    price: fill.price,
                    qty: fill.qty,
                };
                fills.push(leaf.hash());
            }
            self.batch.fills = self
                .batch
                .fills
                .saturating_add(u64::try_from(outcome.fills.len()).unwrap_or(u64::MAX));
        }
        self.batch.events = evidence::link(
            self.batch.events,
            evidence::events_item(results, evidence::leaves_root(&fills)),
        );
        for reserved in &reserved {
            withdrawals.extend(reserved.withdrawals.iter().cloned());
        }
        self.batch.withdrawals.extend(withdrawals.iter().cloned());
        self.batch.seal = input.seal;

        self.step = input.step;
        self.time_ms = input.time_ms;
        let meta = NodeMeta {
            genesis: self.genesis.hash,
            settlement: self.settlement.meta().clone(),
            centers: self
                .shards
                .iter()
                .map(|(id, shard)| (*id, shard.centers()))
                .collect(),
            chains: self.chains.clone(),
            time_ms: self.time_ms,
            batch: self.batch.clone(),
        };
        let meta = borsh::to_vec(&meta)?;
        let mut changes = Vec::new();
        for id in self.settlement.accounts_mut().take_dirty() {
            let account = self
                .settlement
                .accounts()
                .get(id)
                .context("dirty account is missing")?;
            changes.push(Change {
                key: keccak256(account.address),
                slot: Some(id),
                leaf: Some(leaf(account)),
            });
        }
        changes.push(Change {
            key: meta_key(),
            slot: None,
            leaf: Some(meta.clone()),
        });
        self.accounts_root = self.store.commit(input.step, changes, &meta)?;
        self.state_root = self.compute_root(self.accounts_root);

        let mut verdicts = Vec::new();
        for reserved in reserved {
            verdicts.push(reserved.verdicts);
        }
        Ok(StepOutput {
            step: self.step,
            time_ms: self.time_ms,
            verdicts,
            outcomes,
            withdrawals,
            state_root: self.state_root,
            evidence,
        })
    }
}
