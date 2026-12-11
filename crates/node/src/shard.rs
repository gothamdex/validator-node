//! What a shard's instance decides: the next micro-batch of the shard.
//!
//! A proposal names its messages by id (decision 0003, point 5); the value
//! that is decided is the micro-batch in full, and its id is the one of
//! `spec/batch.md`. Every voter signs that the micro-batch is ordered with
//! its BLS key, attached to its precommit; the signatures of the precommits
//! that decide a height are the ordering certificate the settlement needs.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::B256;
use async_trait::async_trait;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_bft::committee::Instance;
use gothamdex_bft::driver::{Logic, Proposed, Received};
use gothamdex_bft::types::Operator;
use gothamdex_consensus::bls::{PublicKey, Signature};
use gothamdex_types::batch::{MicroBatch, Ordered, OrderingCert, ShardId};
use tokio::time::Instant;
use tracing::{error, warn};

use crate::cluster::{AHEAD_MS, BEHIND_MS, Ready, Shared, aggregate, unix_ms};
use crate::pool::{PER_BATCH, wire_id};

/// A shard does not order more than this many micro-batches ahead of what
/// the state holds (decision 0003, point 3d).
const AHEAD_OF_STATE: u64 = 2;

/// A micro-batch as a proposal carries it: its messages by id.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
struct Sketch {
    shard: ShardId,
    start: u32,
    height: u64,
    parent: B256,
    time_ms: u64,
    takes_over: bool,
    actions: Vec<B256>,
}

#[derive(Debug)]
pub struct ShardLogic {
    shared: Arc<Shared>,
    shard: ShardId,
    /// The voters of the shard and their BLS keys, in the order of their
    /// bits in a certificate.
    voters: Vec<Operator>,
    keys: Vec<PublicKey>,
    /// The last decided micro-batch: height, id and time.
    tip: (u64, B256, u64),
}

impl ShardLogic {
    /// `tip` is the last micro-batch of the shard the state holds.
    pub fn new(shared: Arc<Shared>, shard: ShardId, tip: (u64, B256)) -> Self {
        let instance = Instance::Shard(shard);
        let voters = shared.committee.voters(instance).to_vec();
        let keys = shared.keys(instance);
        Self {
            shared,
            shard,
            voters,
            keys,
            tip: (tip.0, tip.1, 0),
        }
    }

    fn ordered(&self, height: u64, micro_batch: B256) -> Option<B256> {
        Ordered {
            shard: self.shard,
            start: 0,
            height,
            micro_batch,
        }
        .id(self.shared.committee.deployment())
        .ok()
    }

    fn decode(&self, value: &[u8]) -> Option<(MicroBatch, B256)> {
        let batch: MicroBatch = borsh::from_slice(value).ok()?;
        if batch.shard != self.shard {
            return None;
        }
        let id = batch.id(self.shared.committee.deployment()).ok()?;
        Some((batch, id))
    }

    /// Whether this node votes for a micro-batch another node proposed.
    fn holds(&self, height: u64, sketch: &Sketch) -> bool {
        let now = unix_ms();
        let unique: BTreeSet<&B256> = sketch.actions.iter().collect();
        sketch.start == 0
            && !sketch.takes_over
            && sketch.height == height
            && self.tip.0.checked_add(1) == Some(height)
            && sketch.parent == self.tip.1
            && sketch.time_ms > self.tip.2
            && sketch.time_ms >= now.saturating_sub(BEHIND_MS)
            && sketch.time_ms <= now.saturating_add(AHEAD_MS)
            && sketch.actions.len() <= PER_BATCH
            && unique.len() == sketch.actions.len()
    }
}

#[async_trait]
impl Logic for ShardLogic {
    async fn propose(
        &mut self,
        height: u64,
        _round: u32,
        within: Duration,
    ) -> anyhow::Result<Option<Proposed>> {
        if self.tip.0.checked_add(1) != Some(height) {
            return Ok(None);
        }
        // Not too far ahead of the state: waits for the settlement to take
        // what is decided, for half of the time the round gives.
        let until = Instant::now() + within / 2;
        while height
            > self
                .shared
                .applied(self.shard)
                .saturating_add(AHEAD_OF_STATE)
        {
            if Instant::now() >= until {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let drafted = self.shared.pool().draft(self.shard);
        let (ids, actions) = drafted.into_iter().unzip();
        let sketch = Sketch {
            shard: self.shard,
            start: 0,
            height,
            parent: self.tip.1,
            time_ms: unix_ms().max(self.tip.2.saturating_add(1)),
            takes_over: false,
            actions: ids,
        };
        let batch = MicroBatch {
            shard: sketch.shard,
            start: sketch.start,
            height: sketch.height,
            parent: sketch.parent,
            time_ms: sketch.time_ms,
            takes_over: sketch.takes_over,
            actions,
        };
        Ok(Some(Proposed {
            body: borsh::to_vec(&sketch)?,
            value: borsh::to_vec(&batch)?,
        }))
    }

    async fn receive(
        &mut self,
        height: u64,
        proposer: Operator,
        body: &[u8],
    ) -> anyhow::Result<Option<Received>> {
        let Ok(sketch) = borsh::from_slice::<Sketch>(body) else {
            return Ok(None);
        };
        if sketch.shard != self.shard || sketch.actions.len() > PER_BATCH {
            return Ok(None);
        }
        let missing: Vec<B256> = {
            let pool = self.shared.pool();
            sketch
                .actions
                .iter()
                .filter(|id| pool.get(id).is_none())
                .copied()
                .collect()
        };
        if !missing.is_empty() && !self.shared.fetch(self.shard, &proposer, &missing).await {
            warn!(
                shard = self.shard,
                height,
                missing = missing.len(),
                "a proposal names messages nobody gave this node"
            );
            return Ok(None);
        }
        let actions = {
            let pool = self.shared.pool();
            sketch
                .actions
                .iter()
                .map(|id| pool.get(id).cloned())
                .collect::<Option<Vec<_>>>()
        };
        let Some(actions) = actions else {
            return Ok(None);
        };
        let valid = self.holds(height, &sketch);
        let batch = MicroBatch {
            shard: sketch.shard,
            start: sketch.start,
            height: sketch.height,
            parent: sketch.parent,
            time_ms: sketch.time_ms,
            takes_over: sketch.takes_over,
            actions,
        };
        Ok(Some(Received {
            value: borsh::to_vec(&batch)?,
            valid,
        }))
    }

    fn id(&self, value: &[u8]) -> Option<B256> {
        self.decode(value).map(|(_, id)| id)
    }

    async fn extend(&mut self, height: u64, value: B256) -> anyhow::Result<Vec<u8>> {
        let (Some(key), Some(digest)) = (&self.shared.bls, self.ordered(height, value)) else {
            return Ok(Vec::new());
        };
        Ok(key.sign(digest).to_compressed().to_vec())
    }

    fn extension_holds(
        &self,
        height: u64,
        value: B256,
        voter: &Operator,
        extension: &[u8],
    ) -> bool {
        // Checked one by one here, so the precommits that decide a height
        // always make a certificate: without one the settlement could not
        // take the micro-batch and the shard would stand still.
        let key = self
            .voters
            .iter()
            .position(|known| known == voter)
            .and_then(|position| self.keys.get(position));
        let signature = <&[u8; 96]>::try_from(extension)
            .ok()
            .and_then(|bytes| Signature::from_compressed(bytes).ok());
        match (key, signature, self.ordered(height, value)) {
            (Some(key), Some(signature), Some(digest)) => signature.verify(digest, &[*key]),
            _ => false,
        }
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
        let (batch, id) = self
            .decode(value)
            .ok_or_else(|| anyhow::anyhow!("height {height} decided what is not a micro-batch"))?;
        if batch.height != height {
            anyhow::bail!(
                "height {height} decided a micro-batch of height {}",
                batch.height
            );
        }
        let parts: Vec<(usize, Signature)> = extensions
            .iter()
            .filter_map(|(voter, extension)| {
                let position = self.voters.iter().position(|known| known == voter)?;
                let bytes = <&[u8; 96]>::try_from(extension.as_slice()).ok()?;
                Some((position, Signature::from_compressed(bytes).ok()?))
            })
            .collect();
        let ordered = Ordered {
            shard: self.shard,
            start: 0,
            height,
            micro_batch: id,
        };
        let cert = self
            .ordered(height, id)
            .and_then(|digest| aggregate(digest, &self.keys, &parts))
            .map(|(signers, signature)| OrderingCert {
                ordered,
                signers,
                signature: signature.to_compressed().into(),
            });
        if cert.is_none() {
            error!(
                shard = self.shard,
                height,
                signatures = parts.len(),
                voters = self.keys.len(),
                "no ordering certificate from the precommits of a decided height"
            );
        }
        let ids: Vec<B256> = batch.actions.iter().map(wire_id).collect();
        self.shared.pool().remove(&ids);
        self.tip = (height, id, batch.time_ms);
        self.shared.shelve(Ready { batch, id, cert });
        Ok(())
    }
}
