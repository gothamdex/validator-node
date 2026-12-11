//! What the settlement's instance decides: the next step of the state.
//!
//! A height is a step. The value names the micro-batches the step takes by
//! their ordering certificates (the round of `spec/batch.md`) and carries
//! what else goes into the step: prices, the next items of the L1 queues,
//! and whether the step ends a batch. Once decided, every node makes the
//! same input out of it and runs it.
//!
//! With its precommit for a height, a voter signs what its own state holds
//! after the step before: the result of each shard it votes in, and the
//! header of a batch that waits for signatures. A node never signs what
//! another one claims.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{B256, Keccak256};
use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_bft::committee::Instance;
use gothamdex_bft::driver::{Logic, Proposed, Received};
use gothamdex_bft::store::Decisions;
use gothamdex_bft::types::Operator;
use gothamdex_consensus::bls::{self, PublicKey, Signature};
use gothamdex_engine::market::Prices;
use gothamdex_engine::settlement::{Deposit, Forced, MarketChange};
use gothamdex_types::batch::{Executed, FillCert, MarketId, Round, ShardId};
use gothamdex_verifier::core::{Input, Seal};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::cluster::{AHEAD_MS, BEHIND_MS, Shared, aggregate, certified, unix_ms};
use crate::runner::{Applied, Command, Sealed, View};

/// Items of one L1 queue a step takes at most.
const L1_AT_ONCE: usize = 256;
/// How far a proposed price may be from the one this node holds, in
/// hundredths of a percent.
const PRICE_TOLERANCE_BPS: u128 = 50;
/// How long a voter waits for a micro-batch its shard instance has not
/// handed over yet, or for an L1 item it has not read yet, before it votes
/// against the proposal.
const PATIENCE: Duration = Duration::from_millis(250);
/// Steps whose results this node keeps to check and sign.
const KEPT_STEPS: usize = 256;
/// Results with a certificate that wait to be named in a round.
const KEPT_CERTS: usize = 1_024;
/// Batch headers a voter signs with one precommit: the oldest that wait.
const HEADERS_AT_ONCE: usize = 2;

/// The value of the settlement.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
struct StepBody {
    round: Round,
    prices: Prices,
    deposits: Vec<Deposit>,
    forced: Vec<Forced>,
    markets: Vec<(u64, MarketChange)>,
    seal: Option<Seal>,
}

/// A voter's signature on the result of a micro-batch in its own state.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
struct SignedResult {
    executed: Executed,
    signature: [u8; 96],
}

/// A voter's signature on the header of a sealed batch.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
struct SignedHeader {
    batch: u64,
    digest: B256,
    signature: [u8; 96],
}

/// What a voter attaches to its precommit.
#[derive(Debug, Clone, Default, BorshSerialize, BorshDeserialize)]
struct Attached {
    /// The step the results are of: the one before the height voted on.
    step: u64,
    /// At most one for a shard, in ascending order of shard.
    results: Vec<SignedResult>,
    /// The oldest batches the voter knows no certificate of.
    headers: Vec<SignedHeader>,
}

/// A sealed batch that waits for the committee's signatures.
#[derive(Debug)]
struct Waiting {
    sealed: Sealed,
    /// By position in the L1 committee of the batch's epoch.
    parts: BTreeMap<usize, Signature>,
    /// Voters that signed another header for the same batch.
    differing: BTreeMap<usize, B256>,
}

/// The id of the round of `step`, the last one the state holds, from the
/// node's store of decisions: what the next round names as its parent.
pub fn tip(shared: &Shared, decisions: &Decisions, step: u64) -> anyhow::Result<B256> {
    if step == 0 {
        return Ok(B256::ZERO);
    }
    let decision = decisions.get(step)?.with_context(|| {
        format!("the store of decisions lacks step {step}, which the state holds")
    })?;
    let body: StepBody = borsh::from_slice(&decision.value)
        .map_err(|_| anyhow!("the stored decision of step {step} is not a step"))?;
    body.round
        .id(shared.committee.deployment())
        .map_err(|_| anyhow!("the round of step {step} cannot be encoded"))
}

const fn faulty(voters: usize) -> usize {
    voters.saturating_sub(1) / 3
}

fn within(proposed: u64, own: u64) -> bool {
    let gap = u128::from(proposed.abs_diff(own));
    gap.saturating_mul(10_000) <= u128::from(own).saturating_mul(PRICE_TOLERANCE_BPS)
}

/// Whether `proposed` is the start of what this node read from an L1
/// queue. `None` when it is longer than what this node has read and agrees
/// with it so far: the node cannot tell yet.
fn starts<T: PartialEq, U>(proposed: &[T], own: &[(T, U)]) -> Option<bool> {
    let agree = proposed
        .iter()
        .zip(own)
        .all(|(theirs, (mine, _))| theirs == mine);
    if !agree {
        return Some(false);
    }
    (proposed.len() <= own.len()).then_some(true)
}

#[derive(Debug)]
pub struct SettlementLogic {
    shared: Arc<Shared>,
    shards: Vec<ShardId>,
    /// The voters of each shard and their BLS keys, in the order of their
    /// bits in a certificate.
    seats: BTreeMap<ShardId, (Vec<Operator>, Vec<PublicKey>)>,
    /// The last decided step and the id of its round.
    tip: (u64, B256),
    /// The table's id for the homes it was made from.
    table: Option<(BTreeMap<MarketId, ShardId>, B256)>,
    /// What this node's state held after each of the last steps.
    results: BTreeMap<u64, Vec<Executed>>,
    /// The same by shard and height.
    mine: BTreeMap<(ShardId, u64), Executed>,
    /// Results a quorum of the shard signed, not yet named in a round.
    certs: BTreeMap<(ShardId, u64), FillCert>,
    /// The last height of each shard a round named a result of.
    confirmed: BTreeMap<ShardId, u64>,
    headers: VecDeque<Waiting>,
}

impl SettlementLogic {
    /// `tip` is the last step the state holds with the id of its round;
    /// `unsigned` the sealed batches the node holds no certificate of.
    pub fn new(shared: Arc<Shared>, tip: (u64, B256), unsigned: Vec<Sealed>) -> Self {
        let shards: Vec<ShardId> = (0..shared.committee.shards())
            .filter_map(|shard| ShardId::try_from(shard).ok())
            .collect();
        let seats = shards
            .iter()
            .map(|shard| {
                let instance = Instance::Shard(*shard);
                let voters = shared.committee.voters(instance).to_vec();
                (*shard, (voters, shared.keys(instance)))
            })
            .collect();
        Self {
            shared,
            shards,
            seats,
            tip,
            table: None,
            results: BTreeMap::new(),
            mine: BTreeMap::new(),
            certs: BTreeMap::new(),
            confirmed: BTreeMap::new(),
            headers: unsigned
                .into_iter()
                .map(|sealed| Waiting {
                    sealed,
                    parts: BTreeMap::new(),
                    differing: BTreeMap::new(),
                })
                .collect(),
        }
    }

    /// The id of a value: every byte of it, for this deployment.
    fn id_of(&self, bytes: &[u8]) -> B256 {
        let deployment = self.shared.committee.deployment();
        let mut hasher = Keccak256::new();
        hasher.update(b"GothamDEX step v0");
        hasher.update(deployment.chain_id.to_le_bytes());
        hasher.update(deployment.inbox);
        hasher.update(bytes);
        hasher.finalize()
    }

    fn table_id(&mut self, homes: &BTreeMap<MarketId, ShardId>) -> anyhow::Result<B256> {
        if let Some((known, id)) = &self.table
            && known == homes
        {
            return Ok(*id);
        }
        let id = self
            .shared
            .committee
            .table(homes)?
            .id(self.shared.committee.deployment())
            .map_err(|_| anyhow!("the table cannot be encoded"))?;
        self.table = Some((homes.clone(), id));
        Ok(id)
    }

    async fn view(&self) -> anyhow::Result<View> {
        self.shared.ask(Command::View).await
    }

    fn prices_hold(&self, proposed: &Prices, now_ms: u64) -> bool {
        let own = self.shared.prices(now_ms);
        if self.shared.dev_prices.is_some() {
            return *proposed == own;
        }
        // A price this node cannot confirm is not voted for.
        proposed
            .iter()
            .all(|(market, price)| own.get(market).is_some_and(|mine| within(*price, *mine)))
    }

    /// Whether the L1 items of a proposal are the next ones of the queues
    /// as this node read them. Waits a moment for items it has not read.
    async fn l1_holds(&self, body: &StepBody, mut view: View) -> anyhow::Result<bool> {
        let until = Instant::now() + PATIENCE;
        loop {
            let verdicts = [
                starts(&body.deposits, &view.deposits),
                starts(&body.forced, &view.forced),
                starts(&body.markets, &view.markets),
            ];
            if verdicts.contains(&Some(false)) {
                return Ok(false);
            }
            if verdicts.iter().all(|verdict| *verdict == Some(true)) {
                return Ok(true);
            }
            if Instant::now() >= until {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            view = self.view().await?;
        }
    }

    /// Whether this node votes for a proposal. An error when the proposal
    /// shows that this node's state is not the committee's: the node stops.
    async fn holds(&mut self, height: u64, body: &StepBody) -> anyhow::Result<bool> {
        let round = &body.round;
        if round.check_form().is_err()
            || round.number != height
            || round.command.is_some()
            || self.tip.0.checked_add(1) != Some(height)
            || round.parent != self.tip.1
            || body.deposits.len() > L1_AT_ONCE
            || body.forced.len() > L1_AT_ONCE
            || body.markets.len() > L1_AT_ONCE
        {
            return Ok(false);
        }
        let view = self.view().await?;
        let now = unix_ms();
        if view.step.checked_add(1) != Some(height)
            || round.time_ms <= view.time_ms
            || round.time_ms < now.saturating_sub(BEHIND_MS)
            || round.time_ms > now.saturating_add(AHEAD_MS)
            || round.table != self.table_id(&view.homes)?
            || !self.prices_hold(&body.prices, now)
        {
            return Ok(false);
        }
        let seal_holds = match (&body.seal, &view.committee) {
            (None, _) => true,
            (Some(seal), Some((epoch, _))) => seal.epoch == *epoch,
            (Some(_), None) => false,
        };
        if !seal_holds {
            return Ok(false);
        }
        let deployment = *self.shared.committee.deployment();

        for cert in &round.reserve {
            let ordered = &cert.ordered;
            let Some((_, keys)) = self.seats.get(&ordered.shard) else {
                return Ok(false);
            };
            let next = view
                .chains
                .get(&ordered.shard)
                .map_or(0, |(height, _)| *height)
                .checked_add(1);
            if ordered.start != 0 || next != Some(ordered.height) {
                return Ok(false);
            }
            let Ok(digest) = ordered.id(&deployment) else {
                return Ok(false);
            };
            // The micro-batch in full comes from this node's own instance
            // of the shard.
            let until = Instant::now() + PATIENCE;
            let ready = loop {
                if let Some(ready) = self.shared.ready(ordered.shard, ordered.height) {
                    break ready;
                }
                if Instant::now() >= until {
                    return Ok(false);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let same = ready.cert.as_ref() == Some(cert);
            if !same && !certified(digest, keys, &cert.signers, &cert.signature.0) {
                return Ok(false);
            }
            if ready.id != ordered.micro_batch {
                bail!(
                    "shard {} has two decided micro-batches at height {}",
                    ordered.shard,
                    ordered.height
                );
            }
        }

        for cert in &round.settle {
            let executed = &cert.executed;
            let Some((_, keys)) = self.seats.get(&executed.shard) else {
                return Ok(false);
            };
            let key = (executed.shard, executed.height);
            let same = self.certs.get(&key) == Some(cert);
            if !same {
                let Ok(digest) = executed.id(&deployment) else {
                    return Ok(false);
                };
                if !certified(digest, keys, &cert.signers, &cert.signature.0) {
                    return Ok(false);
                }
            }
            if let Some(mine) = self.mine.get(&key)
                && mine != executed
            {
                bail!(
                    "the voters of shard {} signed another result of height {} than this node holds",
                    executed.shard,
                    executed.height
                );
            }
        }

        self.l1_holds(body, view).await
    }

    /// Takes what the voters attached to the precommits of `height`: their
    /// signatures on the results of the step before, and on a header.
    async fn collect(
        &mut self,
        height: u64,
        extensions: &[(Operator, Vec<u8>)],
    ) -> anyhow::Result<()> {
        let step = height.saturating_sub(1);
        let deployment = *self.shared.committee.deployment();
        let own = self.results.get(&step).cloned().unwrap_or_default();
        let mut agree: BTreeMap<ShardId, BTreeMap<usize, Signature>> = BTreeMap::new();
        let mut differ: BTreeMap<ShardId, BTreeMap<usize, (Executed, Signature)>> = BTreeMap::new();
        let mut headers: Vec<(Operator, SignedHeader)> = Vec::new();
        for (voter, bytes) in extensions {
            let Ok(attached) = borsh::from_slice::<Attached>(bytes) else {
                continue;
            };
            if attached.step != step {
                continue;
            }
            for signed in attached.results {
                let shard = signed.executed.shard;
                let position = self
                    .seats
                    .get(&shard)
                    .and_then(|(voters, _)| voters.iter().position(|known| known == voter));
                let (Some(position), Ok(signature)) =
                    (position, Signature::from_compressed(&signed.signature))
                else {
                    continue;
                };
                match own.iter().find(|mine| mine.shard == shard) {
                    Some(mine) if *mine == signed.executed => {
                        agree.entry(shard).or_default().insert(position, signature);
                    }
                    Some(_) => {
                        differ
                            .entry(shard)
                            .or_default()
                            .insert(position, (signed.executed, signature));
                    }
                    None => {}
                }
            }
            for header in attached.headers.into_iter().take(HEADERS_AT_ONCE) {
                headers.push((*voter, header));
            }
        }

        for mine in &own {
            let Some((_, keys)) = self.seats.get(&mine.shard) else {
                continue;
            };
            if let Some(others) = differ.get(&mine.shard) {
                let signed = others
                    .iter()
                    .filter(|(position, (executed, signature))| {
                        keys.get(**position).is_some_and(|key| {
                            executed
                                .id(&deployment)
                                .is_ok_and(|digest| signature.verify(digest, &[*key]))
                        })
                    })
                    .count();
                if signed > faulty(keys.len()) {
                    bail!(
                        "{signed} voters of shard {} signed another result of height {} than this node holds",
                        mine.shard,
                        mine.height
                    );
                }
                if signed != 0 {
                    error!(
                        shard = mine.shard,
                        height = mine.height,
                        voters = signed,
                        "voters signed another result than this node holds"
                    );
                }
            }
            let parts: Vec<(usize, Signature)> = agree
                .get(&mine.shard)
                .map(|parts| {
                    parts
                        .iter()
                        .map(|(at, signature)| (*at, *signature))
                        .collect()
                })
                .unwrap_or_default();
            let Ok(digest) = mine.id(&deployment) else {
                continue;
            };
            if let Some((signers, signature)) = aggregate(digest, keys, &parts) {
                self.certs.insert(
                    (mine.shard, mine.height),
                    FillCert {
                        executed: *mine,
                        signers,
                        signature: signature.to_compressed().into(),
                    },
                );
            }
        }
        while self.certs.len() > KEPT_CERTS {
            self.certs.pop_first();
        }

        if headers.is_empty() || self.headers.is_empty() {
            return Ok(());
        }
        let Some((epoch, committee)) = self.view().await?.committee else {
            return Ok(());
        };
        for (voter, header) in headers {
            let position = self
                .shared
                .committee
                .member(&voter)
                .and_then(|member| committee.iter().position(|key| *key == member.bls));
            let waiting = self.headers.iter_mut().find(|waiting| {
                waiting.sealed.batch == header.batch && waiting.sealed.epoch == epoch
            });
            let (Some(position), Some(waiting), Ok(signature)) = (
                position,
                waiting,
                Signature::from_compressed(&header.signature),
            ) else {
                continue;
            };
            if header.digest == waiting.sealed.digest {
                waiting.parts.insert(position, signature);
            } else if committee
                .get(position)
                .is_some_and(|key| signature.verify(header.digest, &[*key]))
            {
                waiting.differing.insert(position, header.digest);
            }
        }
        for waiting in &mut self.headers {
            if waiting.differing.len() > faulty(committee.len()) {
                bail!(
                    "{} validators signed another header of batch {} than this node holds",
                    waiting.differing.len(),
                    waiting.sealed.batch
                );
            }
            if !bls::is_quorum(waiting.parts.len(), committee.len()) {
                continue;
            }
            let parts: Vec<(usize, Signature)> = waiting
                .parts
                .iter()
                .map(|(at, signature)| (*at, *signature))
                .collect();
            match aggregate(waiting.sealed.digest, &committee, &parts) {
                Some((bitmap, signature)) => {
                    info!(
                        batch = waiting.sealed.batch,
                        signers = parts.len(),
                        "the committee signed a batch header"
                    );
                    self.shared
                        .commands
                        .send(Command::Certificate {
                            batch: waiting.sealed.batch,
                            bitmap,
                            signature: signature.to_evm().to_vec(),
                        })
                        .map_err(|_| anyhow!("the state thread is gone"))?;
                    waiting.parts.clear();
                    waiting.sealed.batch = 0;
                }
                None => {
                    // Signatures that do not hold are dropped; the next
                    // heights bring the others.
                    let digest = waiting.sealed.digest;
                    waiting.parts.retain(|position, signature| {
                        committee
                            .get(*position)
                            .is_some_and(|key| signature.verify(digest, &[*key]))
                    });
                }
            }
        }
        // Batch numbers start at 1: zero marks what is done.
        self.headers.retain(|waiting| waiting.sealed.batch != 0);
        Ok(())
    }

    fn remember(&mut self, applied: &Applied) {
        for executed in &applied.executed {
            self.mine
                .insert((executed.shard, executed.height), *executed);
        }
        self.results.insert(applied.step, applied.executed.clone());
        while self.results.len() > KEPT_STEPS {
            if let Some((_, old)) = self.results.pop_first() {
                for executed in old {
                    self.mine.remove(&(executed.shard, executed.height));
                }
            }
        }
        if let Some(sealed) = applied.sealed {
            self.headers.push_back(Waiting {
                sealed,
                parts: BTreeMap::new(),
                differing: BTreeMap::new(),
            });
        }
    }
}

#[async_trait]
impl Logic for SettlementLogic {
    async fn propose(
        &mut self,
        height: u64,
        _round: u32,
        _within: Duration,
    ) -> anyhow::Result<Option<Proposed>> {
        if self.tip.0.checked_add(1) != Some(height) {
            return Ok(None);
        }
        let view = self.view().await?;
        if view.step.checked_add(1) != Some(height) {
            return Ok(None);
        }
        let now = unix_ms();
        // The next micro-batch of each shard, when it is decided and this
        // node holds its certificate.
        let mut reserve = Vec::new();
        let mut settle = Vec::new();
        for shard in &self.shards {
            let next = view
                .chains
                .get(shard)
                .map_or(0, |(height, _)| *height)
                .saturating_add(1);
            if let Some(cert) = self.shared.ready(*shard, next).and_then(|ready| ready.cert) {
                reserve.push(cert);
            }
            let after = self
                .confirmed
                .get(shard)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            if let Some((_, cert)) = self
                .certs
                .range((*shard, after)..=(*shard, u64::MAX))
                .next()
            {
                settle.push(cert.clone());
            }
        }
        let patience = self.shared.l1_patience;
        fn aged<T: Clone>(queue: &[(T, Duration)], patience: Duration) -> Vec<T> {
            queue
                .iter()
                .take_while(|(_, age)| *age >= patience)
                .take(L1_AT_ONCE)
                .map(|(item, _)| item.clone())
                .collect()
        }
        let body = StepBody {
            round: Round {
                number: height,
                parent: self.tip.1,
                time_ms: now.max(view.time_ms.saturating_add(1)),
                reserve,
                settle,
                command: None,
                table: self.table_id(&view.homes)?,
            },
            prices: self.shared.prices(now),
            deposits: aged(&view.deposits, patience),
            forced: aged(&view.forced, patience),
            markets: aged(&view.markets, patience),
            seal: view.seal,
        };
        let bytes = borsh::to_vec(&body)?;
        Ok(Some(Proposed {
            body: bytes.clone(),
            value: bytes,
        }))
    }

    async fn receive(
        &mut self,
        height: u64,
        _proposer: Operator,
        body: &[u8],
    ) -> anyhow::Result<Option<Received>> {
        let Ok(step) = borsh::from_slice::<StepBody>(body) else {
            return Ok(None);
        };
        let valid = self.holds(height, &step).await?;
        if !valid {
            warn!(step = height, "a proposed step this node does not vote for");
        }
        Ok(Some(Received {
            value: body.to_vec(),
            valid,
        }))
    }

    fn id(&self, value: &[u8]) -> Option<B256> {
        borsh::from_slice::<StepBody>(value)
            .ok()
            .map(|_| self.id_of(value))
    }

    async fn extend(&mut self, height: u64, _value: B256) -> anyhow::Result<Vec<u8>> {
        let step = height.saturating_sub(1);
        let mut attached = Attached {
            step,
            ..Attached::default()
        };
        if let Some(key) = &self.shared.bls {
            let deployment = self.shared.committee.deployment();
            let me = self.shared.me;
            for executed in self.results.get(&step).into_iter().flatten() {
                let votes = self
                    .seats
                    .get(&executed.shard)
                    .is_some_and(|(voters, _)| voters.contains(&me));
                if votes && let Ok(digest) = executed.id(deployment) {
                    attached.results.push(SignedResult {
                        executed: *executed,
                        signature: key.sign(digest).to_compressed(),
                    });
                }
            }
            attached.results.sort_by_key(|signed| signed.executed.shard);
            attached.headers = self
                .headers
                .iter()
                .take(HEADERS_AT_ONCE)
                .map(|waiting| SignedHeader {
                    batch: waiting.sealed.batch,
                    digest: waiting.sealed.digest,
                    signature: key.sign(waiting.sealed.digest).to_compressed(),
                })
                .collect();
        }
        Ok(borsh::to_vec(&attached)?)
    }

    fn extension_holds(
        &self,
        height: u64,
        _value: B256,
        voter: &Operator,
        extension: &[u8],
    ) -> bool {
        // Only the form: the signatures are checked together once the
        // height is decided. A step goes on without them; a batch header
        // gathers its signatures over several heights.
        let Ok(attached) = borsh::from_slice::<Attached>(extension) else {
            return false;
        };
        let shards: Vec<ShardId> = attached
            .results
            .iter()
            .map(|signed| signed.executed.shard)
            .collect();
        attached.step.checked_add(1) == Some(height)
            && attached.headers.len() <= HEADERS_AT_ONCE
            && shards.windows(2).all(|pair| pair.first() < pair.last())
            && shards.iter().all(|shard| {
                self.seats
                    .get(shard)
                    .is_some_and(|(voters, _)| voters.contains(voter))
            })
    }

    async fn decided(
        &mut self,
        height: u64,
        value: &[u8],
        extensions: &[(Operator, Vec<u8>)],
    ) -> anyhow::Result<()> {
        if height <= self.tip.0 {
            return Ok(());
        }
        let body: StepBody = borsh::from_slice(value)
            .map_err(|_| anyhow!("height {height} decided what is not a step"))?;
        let deployment = *self.shared.committee.deployment();
        let round_id = body
            .round
            .id(&deployment)
            .map_err(|_| anyhow!("the round of step {height} cannot be encoded"))?;
        self.collect(height, extensions).await?;

        // The micro-batches in full come from this node's instances of the
        // shards; a quorum saw them decided, so they arrive.
        let mut batches = Vec::new();
        for cert in &body.round.reserve {
            let ordered = &cert.ordered;
            let since = Instant::now();
            let mut told = since;
            let ready = loop {
                if let Some(ready) = self.shared.ready(ordered.shard, ordered.height) {
                    break ready;
                }
                if told.elapsed() >= Duration::from_secs(5) {
                    told = Instant::now();
                    warn!(
                        step = height,
                        shard = ordered.shard,
                        height = ordered.height,
                        waited_s = since.elapsed().as_secs(),
                        "waiting for a decided micro-batch of a step"
                    );
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            if ready.id != ordered.micro_batch {
                bail!(
                    "step {height} takes another micro-batch of shard {} at height {} than this node decided",
                    ordered.shard,
                    ordered.height
                );
            }
            batches.push(ready.batch);
        }
        let input = Input {
            step: height,
            time_ms: body.round.time_ms,
            prices: body.prices,
            deposits: body.deposits,
            forced: body.forced,
            markets: body.markets,
            batches,
            seal: body.seal,
        };
        let applied = self
            .shared
            .ask(|reply| Command::Step(Box::new(input), reply))
            .await?
            .map_err(|fault| anyhow!("step {height} failed: {fault}"))?;
        self.shared.settled(&applied.chains);
        self.remember(&applied);
        for cert in &body.round.settle {
            let executed = &cert.executed;
            let confirmed = self.confirmed.entry(executed.shard).or_default();
            *confirmed = (*confirmed).max(executed.height);
        }
        let confirmed = &self.confirmed;
        self.certs
            .retain(|(shard, height), _| confirmed.get(shard).is_none_or(|done| *height > *done));
        self.tip = (height, round_id);
        Ok(())
    }
}
