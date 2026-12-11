//! All the nodes of a run, with the engines each one is running.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use malachitebft_signing_ed25519::PrivateKey;
use malachitebft_test::middleware::Middleware;
use malachitebft_test::node::NodeHandle;
use malachitebft_test_app::node::Handle;

use crate::hooks::Hooks;
use crate::ledger::MAX_SHARDS;
use crate::net::{self, Instance};
use crate::node::{INSTANCES, Node, Plan, SETTLE, Shared};

/// One engine: which start of its instance it runs, and its signer switch.
struct Engine {
    epoch: usize,
    handle: Handle,
    muted: Arc<AtomicBool>,
}

pub struct Cluster {
    data: PathBuf,
    keys: Arc<Vec<PrivateKey>>,
    pub nodes: Vec<Arc<Node>>,
    pub shared: Arc<Shared>,
    engines: HashMap<(usize, usize), Engine>,
    pub propose_timeout: Duration,
}

impl Cluster {
    /// `total` node identities sharing `plan`; no engine is started yet.
    pub fn new(data: PathBuf, total: usize, plan: Plan, shard: Duration, settle: Duration) -> Self {
        let shared = Arc::new(Shared::new(shard, settle));
        let nodes = (0..total)
            .map(|id| Arc::new(Node::new(id, plan.clone(), shared.clone())))
            .collect();
        Self {
            data,
            keys: Arc::new(net::consensus_keys(total)),
            nodes,
            shared,
            engines: HashMap::new(),
            propose_timeout: Duration::from_secs(1),
        }
    }

    pub fn running(&self, node: usize, instance: usize) -> bool {
        self.engines.contains_key(&(node, instance))
    }

    /// Which start of `instance` the engine of `node` runs, if it runs one.
    pub fn epoch(&self, node: usize, instance: usize) -> Option<usize> {
        self.engines.get(&(node, instance)).map(|e| e.epoch)
    }

    /// Starts `instance` on `node`. `first` is the validator set the instance
    /// begins with; later sets come from the node's table.
    pub async fn start(
        &mut self,
        node: usize,
        instance: usize,
        first: &[usize],
    ) -> eyre::Result<()> {
        self.start_again(node, instance, 0, first).await
    }

    /// Starts on `node` the engine of start number `epoch` of `instance`: 0
    /// at first, one more after each reset. Each start is a network of its
    /// own, with its own ports, keys, log and store.
    pub async fn start_again(
        &mut self,
        node: usize,
        instance: usize,
        epoch: usize,
        first: &[usize],
    ) -> eyre::Result<()> {
        // An engine of an earlier start of the instance stops here.
        self.stop(node, instance).await?;
        let muted = Arc::new(AtomicBool::new(false));
        let hooks: Arc<dyn Middleware> = Arc::new(Hooks {
            node: self.nodes[node].clone(),
            instance,
            epoch,
            keys: self.keys.clone(),
            propose_timeout: self.propose_timeout,
            muted: muted.clone(),
        });
        let (index, name) = match (instance, epoch) {
            (SETTLE, _) => (SETTLE, "settle".to_string()),
            (shard, 0) => (shard, format!("shard{shard}")),
            (shard, _) => (
                INSTANCES + (epoch - 1) * MAX_SHARDS + shard,
                format!("shard{shard}-start{epoch}"),
            ),
        };
        let handle = Instance::new(index, &name, self.nodes.len())
            .start(
                node,
                &self.data,
                &self.keys[node],
                net::validator_set(&self.keys, first),
                Some(hooks),
                // The spike sets the pace itself, see `Pacing`; the hooks
                // give the target of each height. Without a target in the
                // configuration the test app sleeps 500 ms after each height.
                Some(Duration::ZERO),
            )
            .await?;
        crate::feed(self.nodes[node].clone(), instance, epoch, &handle);
        self.engines.insert(
            (node, instance),
            Engine {
                epoch,
                handle,
                muted,
            },
        );
        Ok(())
    }

    /// Stops `instance` on `node`, as a crash of that engine would.
    pub async fn stop(&mut self, node: usize, instance: usize) -> eyre::Result<()> {
        if let Some(engine) = self.engines.remove(&(node, instance)) {
            engine.handle.kill(None).await?;
        }
        Ok(())
    }

    /// Stops every engine of `node`.
    pub async fn stop_node(&mut self, node: usize) -> eyre::Result<()> {
        for instance in 0..INSTANCES {
            self.stop(node, instance).await?;
        }
        Ok(())
    }

    /// Changes the pace of `instance` on every node at once.
    pub fn set_pace(&self, instance: usize, pace: Duration) {
        self.shared.paces[instance].store(pace.as_millis() as u64, Ordering::Relaxed);
    }

    /// Takes away, or gives back, the signer of `node` in `instance`: the
    /// engine keeps running and learning decisions, but cannot vote.
    pub fn mute(&self, node: usize, instance: usize, muted: bool) {
        if let Some(engine) = self.engines.get(&(node, instance)) {
            engine.muted.store(muted, Ordering::Relaxed);
        }
    }
}
