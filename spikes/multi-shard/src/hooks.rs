//! Connects one Malachite instance of a node to the node's own state: the
//! instance asks here for the value to propose, for the validator set of each
//! height, whether a proposed round is valid and when to start a height.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use malachitebft_core_consensus::LocallyProposedValue;
use malachitebft_core_types::{LinearTimeouts, Round, Validity};
use malachitebft_signing_ed25519::PrivateKey;
use malachitebft_test::middleware::Middleware;
use malachitebft_test::{Genesis, Height, TestContext, ValidatorSet, Value};

use crate::net;
use crate::node::{Node, SETTLE};

pub struct Hooks {
    pub node: Arc<Node>,
    pub instance: usize,
    /// Which start of the instance this engine runs: 0, then one more after
    /// each reset. Heights count from 1 in each of them.
    pub epoch: usize,
    /// Consensus keys of every node of the run, to build validator sets.
    pub keys: Arc<Vec<PrivateKey>>,
    /// How long a node waits for a proposal before it votes for none.
    pub propose_timeout: Duration,
    /// While set, this engine cannot sign: its votes and proposals are lost.
    pub muted: Arc<AtomicBool>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Hooks(node {}, instance {}, start {})",
            self.node.id, self.instance, self.epoch
        )
    }
}

impl Middleware for Hooks {
    fn get_validator_set(
        &self,
        _ctx: &TestContext,
        _current_height: Height,
        height: Height,
        _genesis: &Genesis,
    ) -> Option<ValidatorSet> {
        self.node
            .voters(self.instance, self.epoch, height.as_u64())
            .map(|members| net::validator_set(&self.keys, &members))
    }

    /// Malachite waits 3 s for a proposal by default, which suits blocks a
    /// second apart or more.
    fn get_timeouts(
        &self,
        _ctx: &TestContext,
        _current_height: Height,
        _height: Height,
    ) -> Option<LinearTimeouts> {
        Some(LinearTimeouts {
            propose: self.propose_timeout,
            ..LinearTimeouts::default()
        })
    }

    fn on_propose_value(
        &self,
        _ctx: &TestContext,
        proposed: &mut LocallyProposedValue<TestContext>,
        reproposal: bool,
    ) {
        if reproposal {
            return;
        }
        let value = self.node.propose(
            self.instance,
            self.epoch,
            proposed.height.as_u64(),
            proposed.round.as_i64(),
        );
        proposed.value = Value::new(value);
    }

    /// A voter checks a round of the settlement before it votes for it.
    fn get_validity(
        &self,
        _ctx: &TestContext,
        height: Height,
        _round: Round,
        value: &Value,
    ) -> Validity {
        let valid =
            self.instance != SETTLE || self.node.check_round(height.as_u64(), value.id().as_u64());
        if valid {
            Validity::Valid
        } else {
            Validity::Invalid
        }
    }

    fn fail_signing(&self, _height: Height, _round: Round) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    fn start_due(&self, height: Height) -> bool {
        self.node
            .start_due(self.instance, self.epoch, height.as_u64())
    }

    fn target_time(&self, height: Height, _configured: Option<Duration>) -> Option<Duration> {
        Some(self.node.target(self.instance, self.epoch, height.as_u64()))
    }
}
