//! Messages waiting for the next micro-batch.
//!
//! When more arrive than a step takes, cancels go first and a share of each
//! step is kept for them (plan, M1-ENG-06): an account can always get out of
//! the book, however many orders are queued.

use std::collections::VecDeque;

use gothamdex_types::auth::SignedAction;
use gothamdex_types::eip712::Action;

#[derive(Debug)]
pub struct Mempool {
    cancels: VecDeque<SignedAction>,
    others: VecDeque<SignedAction>,
    /// Messages one step takes.
    per_step: usize,
    /// Of those, how many only cancels may use.
    kept_for_cancels: usize,
    /// Messages that may wait; beyond it new ones are refused.
    capacity: usize,
}

impl Mempool {
    pub fn new(per_step: usize, kept_for_cancels: usize, capacity: usize) -> Self {
        Self {
            cancels: VecDeque::new(),
            others: VecDeque::new(),
            per_step,
            kept_for_cancels: kept_for_cancels.min(per_step),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.cancels.len() + self.others.len()
    }

    /// Queues a message. Returns `false` when the queue is full; cancels are
    /// taken even then.
    pub fn push(&mut self, action: SignedAction) -> bool {
        if matches!(action.action, Action::Cancel(_) | Action::CancelAll(_)) {
            self.cancels.push_back(action);
            return true;
        }
        if self.others.len() >= self.capacity {
            return false;
        }
        self.others.push_back(action);
        true
    }

    /// The messages of the next step: cancels first, in the order they came.
    pub fn take(&mut self) -> Vec<SignedAction> {
        let cancels = self.cancels.len().min(self.per_step);
        let others = self
            .others
            .len()
            .min(self.per_step - self.kept_for_cancels.max(cancels));
        let mut taken: Vec<SignedAction> = self.cancels.drain(..cancels).collect();
        taken.extend(self.others.drain(..others));
        taken
    }
}
