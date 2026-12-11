//! What the instances of a committee node share: the messages that wait,
//! the micro-batches that are decided and not yet in the state, and the
//! way to the thread that owns the state and to the other validators.

use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_primitives::B256;
use anyhow::{Context as _, anyhow};
use gothamdex_bft::committee::{Committee, Instance};
use gothamdex_bft::types::Operator;
use gothamdex_consensus::bls::{self, PublicKey, SecretKey, Signature};
use gothamdex_engine::market::Prices;
use gothamdex_types::auth::SignedAction;
use gothamdex_types::batch::{MicroBatch, OrderingCert, ShardId};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tracing::debug;

use crate::oracle::PriceBoard;
use crate::pool::{Pool, wire_id};
use crate::runner::Command;

/// How far the time a proposer sets may be behind this node's clock.
pub const BEHIND_MS: u64 = 30_000;
/// How far it may be ahead.
pub const AHEAD_MS: u64 = 5_000;
/// Messages sent to the other validators in one request.
const RELAYED_AT_ONCE: usize = 256;
/// Ids asked of a validator in one request: what one micro-batch holds.
pub const ASKED_AT_ONCE: usize = crate::pool::PER_BATCH;

pub fn unix_ms() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

/// A decided micro-batch that waits for a step.
#[derive(Debug, Clone)]
pub struct Ready {
    pub batch: MicroBatch,
    pub id: B256,
    /// The voters' signatures that it is decided. `None` when this node
    /// could not put them together; another node's proposal then carries it.
    pub cert: Option<OrderingCert>,
}

pub struct Shared {
    pub committee: Committee,
    pub me: Operator,
    pub bls: Option<SecretKey>,
    pub commands: Sender<Command>,
    pub board: PriceBoard,
    /// The fixed prices of a development network, used in place of the
    /// oracle.
    pub dev_prices: Option<Prices>,
    pub max_price_age: Duration,
    /// How long this node has known an item of an L1 queue before it
    /// proposes it: time for the others to read it too.
    pub l1_patience: Duration,
    pub http: reqwest::Client,
    pool: Mutex<Pool>,
    shelf: Mutex<BTreeMap<(ShardId, u64), Ready>>,
    /// The height of each shard the state holds.
    applied: Mutex<BTreeMap<ShardId, u64>>,
    relay: UnboundedSender<SignedAction>,
}

impl core::fmt::Debug for Shared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Shared")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a node is started with, besides the committee.
#[derive(Debug)]
pub struct Settings {
    pub board: PriceBoard,
    pub dev_prices: Option<Prices>,
    pub max_price_age: Duration,
    pub l1_patience: Duration,
}

impl Shared {
    pub fn new(
        committee: Committee,
        me: Operator,
        bls: Option<SecretKey>,
        commands: Sender<Command>,
        applied: BTreeMap<ShardId, u64>,
        settings: Settings,
    ) -> anyhow::Result<(Self, UnboundedReceiver<SignedAction>)> {
        let (relay, relayed) = tokio::sync::mpsc::unbounded_channel();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .context("building the HTTP client")?;
        let shared = Self {
            committee,
            me,
            bls,
            commands,
            board: settings.board,
            dev_prices: settings.dev_prices,
            max_price_age: settings.max_price_age,
            l1_patience: settings.l1_patience,
            http,
            pool: Mutex::new(Pool::default()),
            shelf: Mutex::new(BTreeMap::new()),
            applied: Mutex::new(applied),
            relay,
        };
        Ok((shared, relayed))
    }

    pub fn pool(&self) -> MutexGuard<'_, Pool> {
        locked(&self.pool)
    }

    /// Hands a message this node took from outside to the other validators.
    pub fn relay(&self, action: SignedAction) {
        let _ = self.relay.send(action);
    }

    pub fn applied(&self, shard: ShardId) -> u64 {
        locked(&self.applied).get(&shard).copied().unwrap_or(0)
    }

    /// The state now holds these heights: what is on the shelf up to them
    /// is no longer needed.
    pub fn settled(&self, chains: &BTreeMap<ShardId, (u64, B256)>) {
        {
            let mut applied = locked(&self.applied);
            for (shard, (height, _)) in chains {
                applied.insert(*shard, *height);
            }
        }
        locked(&self.shelf).retain(|(shard, height), _| {
            chains
                .get(shard)
                .is_none_or(|(applied, _)| *height > *applied)
        });
    }

    pub fn shelve(&self, ready: Ready) {
        locked(&self.shelf).insert((ready.batch.shard, ready.batch.height), ready);
    }

    pub fn ready(&self, shard: ShardId, height: u64) -> Option<Ready> {
        locked(&self.shelf).get(&(shard, height)).cloned()
    }

    /// The prices this node holds at `now_ms`.
    pub fn prices(&self, now_ms: u64) -> Prices {
        match &self.dev_prices {
            Some(prices) => prices.clone(),
            None => self
                .board
                .fresh(now_ms / 1_000, self.max_price_age.as_secs()),
        }
    }

    /// Sends a command to the thread that owns the state and waits for its
    /// answer.
    pub async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> anyhow::Result<T> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(make(reply))
            .map_err(|_| anyhow!("the state thread is gone"))?;
        answer
            .await
            .map_err(|_| anyhow!("the state thread is gone"))
    }

    /// The BLS keys of the voters of an instance, in the order of their
    /// bits in a certificate.
    pub fn keys(&self, instance: Instance) -> Vec<PublicKey> {
        self.committee.bls_keys(instance)
    }

    /// Asks the other validators, the proposer first, for messages this
    /// node lacks, and keeps what they send for `shard`. Returns whether
    /// every one of `missing` is now in the pool.
    pub async fn fetch(&self, shard: ShardId, proposer: &Operator, missing: &[B256]) -> bool {
        let Ok(body) = borsh::to_vec(&missing.to_vec()) else {
            return false;
        };
        // The proposer holds every message it names; the others are asked
        // only when it does not answer.
        for source in self
            .committee
            .sources(&self.me, Some(proposer))
            .iter()
            .take(3)
        {
            let url = format!("{}/internal/actions", source.trim_end_matches('/'));
            let answer = self
                .http
                .post(&url)
                .timeout(Duration::from_millis(500))
                .body(body.clone())
                .send()
                .await;
            let bytes = match answer {
                Ok(answer) if answer.status().is_success() => answer.bytes().await.ok(),
                Ok(_) | Err(_) => None,
            };
            let Some(bytes) = bytes else {
                debug!(%url, "no answer when asking for messages");
                continue;
            };
            let Ok(actions) = borsh::from_slice::<Vec<SignedAction>>(&bytes) else {
                continue;
            };
            let mut pool = self.pool();
            for action in actions.into_iter().take(missing.len()) {
                // Only what was asked for is kept.
                if missing.contains(&wire_id(&action)) {
                    pool.insert(shard, action);
                }
            }
            if missing.iter().all(|id| pool.get(id).is_some()) {
                return true;
            }
        }
        false
    }
}

/// Sends what this node took from outside to the other validators, once,
/// so whoever proposes next can order it. A validator that misses a message
/// still gets it when a proposal names it.
pub async fn relay(shared: std::sync::Arc<Shared>, mut relayed: UnboundedReceiver<SignedAction>) {
    let peers = shared.committee.sources(&shared.me, None);
    while let Some(first) = relayed.recv().await {
        let mut actions = vec![first];
        while actions.len() < RELAYED_AT_ONCE {
            match relayed.try_recv() {
                Ok(action) => actions.push(action),
                Err(_) => break,
            }
        }
        let Ok(body) = borsh::to_vec(&actions) else {
            continue;
        };
        for peer in &peers {
            let url = format!("{}/internal/relay", peer.trim_end_matches('/'));
            let request = shared.http.post(url).body(body.clone());
            tokio::spawn(async move {
                let _ = request.send().await;
            });
        }
    }
}

/// Puts the signatures of voters together: each with the voter's position
/// in `keys`. A signature that does not hold is left out. Returns the
/// bitmap of the signers and the sum, or `None` when fewer than a quorum
/// hold.
pub fn aggregate(
    digest: B256,
    keys: &[PublicKey],
    parts: &[(usize, Signature)],
) -> Option<(Vec<u8>, Signature)> {
    let mut sorted: Vec<(usize, Signature)> = parts
        .iter()
        .filter(|(position, _)| *position < keys.len())
        .copied()
        .collect();
    sorted.sort_by_key(|(position, _)| *position);
    sorted.dedup_by_key(|(position, _)| *position);
    let sum = |parts: &[(usize, Signature)]| -> Option<(Vec<u8>, Signature)> {
        if !bls::is_quorum(parts.len(), keys.len()) {
            return None;
        }
        let positions: Vec<usize> = parts.iter().map(|(position, _)| *position).collect();
        let signatures: Vec<Signature> = parts.iter().map(|(_, signature)| *signature).collect();
        let signers: Vec<PublicKey> = positions
            .iter()
            .filter_map(|position| keys.get(*position).copied())
            .collect();
        let signature = bls::aggregate(&signatures).ok()?;
        signature
            .verify(digest, &signers)
            .then(|| (bls::bitmap(&positions, keys.len()), signature))
    };
    // One check for all in the usual case; one by one only when it fails.
    if let Some(done) = sum(&sorted) {
        return Some(done);
    }
    sorted.retain(|(position, signature)| {
        keys.get(*position)
            .is_some_and(|key| signature.verify(digest, &[*key]))
    });
    sum(&sorted)
}

/// Whether `signers` and `signature` are a quorum of `keys` on `digest`.
pub fn certified(digest: B256, keys: &[PublicKey], signers: &[u8], signature: &[u8; 96]) -> bool {
    let Some(positions) = bls::signers(signers, keys.len()) else {
        return false;
    };
    if !bls::is_quorum(positions.len(), keys.len()) {
        return false;
    }
    let Ok(signature) = Signature::from_compressed(signature) else {
        return false;
    };
    let signers: Vec<PublicKey> = positions
        .iter()
        .filter_map(|position| keys.get(*position).copied())
        .collect();
    signature.verify(digest, &signers)
}
