//! Messages a committee node holds until a micro-batch of their shard is
//! decided.
//!
//! A proposal names its messages by id and carries none of them, so every
//! voter looks them up here; what it lacks it fetches from the proposer.
//! The id covers the whole signed message, signature included: two nodes
//! that hold the same id hold the same bytes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use alloy_primitives::{B256, keccak256};
use gothamdex_types::auth::SignedAction;
use gothamdex_types::batch::ShardId;
use gothamdex_types::eip712::Action;

/// The id of a signed message between validators.
pub fn wire_id(action: &SignedAction) -> B256 {
    keccak256(borsh::to_vec(action).unwrap_or_default())
}

/// Messages one micro-batch takes.
pub const PER_BATCH: usize = 2_000;
/// Of those, how many only cancels may use.
pub const KEPT_FOR_CANCELS: usize = 500;
/// Messages that may wait in a node; beyond it new ones are refused.
const CAPACITY: usize = 50_000;
/// Cancels that may wait besides: an account can get out of the book when
/// the pool is full of orders, and the pool still has an end.
const CANCELS: usize = 50_000;
/// A message no micro-batch took in this time is dropped.
const KEPT_FOR: Duration = Duration::from_secs(300);

#[derive(Debug)]
struct Entry {
    shard: ShardId,
    action: SignedAction,
    cancel: bool,
    since: Instant,
}

#[derive(Debug, Default)]
struct Queue {
    cancels: VecDeque<B256>,
    others: VecDeque<B256>,
}

#[derive(Debug, Default)]
pub struct Pool {
    entries: HashMap<B256, Entry>,
    /// Ids in the order they came. An id whose entry is gone is skipped
    /// and dropped when it reaches the head.
    queues: BTreeMap<ShardId, Queue>,
    others: usize,
}

impl Pool {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Keeps a message for `shard`. Returns its id, or `None` when the pool
    /// is full; cancels have room of their own.
    pub fn insert(&mut self, shard: ShardId, action: SignedAction) -> Option<B256> {
        let id = wire_id(&action);
        if self.entries.contains_key(&id) {
            return Some(id);
        }
        let cancel = matches!(action.action, Action::Cancel(_) | Action::CancelAll(_));
        // What is too old leaves here too: a node that never proposes for
        // the shard would keep it otherwise.
        self.trim(shard, cancel);
        let cancels = self.entries.len().saturating_sub(self.others);
        if (!cancel && self.others >= CAPACITY) || (cancel && cancels >= CANCELS) {
            return None;
        }
        let queue = self.queues.entry(shard).or_default();
        if cancel {
            queue.cancels.push_back(id);
        } else {
            queue.others.push_back(id);
            self.others = self.others.saturating_add(1);
        }
        self.entries.insert(
            id,
            Entry {
                shard,
                action,
                cancel,
                since: Instant::now(),
            },
        );
        Some(id)
    }

    pub fn get(&self, id: &B256) -> Option<&SignedAction> {
        self.entries.get(id).map(|entry| &entry.action)
    }

    fn forget(&mut self, id: &B256) {
        if let Some(entry) = self.entries.remove(id)
            && !entry.cancel
        {
            self.others = self.others.saturating_sub(1);
        }
    }

    /// Drops what a decided micro-batch took.
    pub fn remove(&mut self, ids: &[B256]) {
        for id in ids {
            self.forget(id);
        }
    }

    /// Ids at the head of a queue whose message is gone or too old.
    fn trim(&mut self, shard: ShardId, cancels: bool) {
        loop {
            let Some(queue) = self.queues.get_mut(&shard) else {
                return;
            };
            let line = if cancels {
                &mut queue.cancels
            } else {
                &mut queue.others
            };
            let Some(head) = line.front().copied() else {
                return;
            };
            match self.entries.get(&head) {
                Some(entry) if entry.shard == shard && entry.since.elapsed() < KEPT_FOR => return,
                _ => {
                    line.pop_front();
                    self.forget(&head);
                }
            }
        }
    }

    /// The messages of the next micro-batch of `shard`: cancels first, in
    /// the order they came. They stay in the pool until a micro-batch that
    /// holds them is decided.
    pub fn draft(&mut self, shard: ShardId) -> Vec<(B256, SignedAction)> {
        self.trim(shard, true);
        self.trim(shard, false);
        let Some(queue) = self.queues.get(&shard) else {
            return Vec::new();
        };
        let pick = |line: &VecDeque<B256>, most: usize| -> Vec<(B256, SignedAction)> {
            line.iter()
                .filter_map(|id| {
                    self.entries
                        .get(id)
                        .map(|entry| (*id, entry.action.clone()))
                })
                .take(most)
                .collect()
        };
        let mut taken = pick(&queue.cancels, PER_BATCH);
        let room = PER_BATCH.saturating_sub(KEPT_FOR_CANCELS.max(taken.len()));
        taken.extend(pick(&queue.others, room));
        taken
    }
}
