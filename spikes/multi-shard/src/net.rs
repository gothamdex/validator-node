//! Starts Malachite engines inside this process, one for each (node, instance).
//!
//! An instance is one consensus: a shard, or the settlement that orders the
//! shards' results. Every instance has its own ports, write-ahead log and
//! store, as it would in a node that runs several of them.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use malachitebft_app::types::Keypair;
use malachitebft_config::{
    ConsensusConfig, DiscoveryConfig, LoggingConfig, MetricsConfig, P2pConfig, PubSubProtocol,
    RuntimeConfig, TestConfig, TransportProtocol, ValuePayload, ValueSyncConfig,
};
use malachitebft_signing_ed25519::PrivateKey;
use malachitebft_test::middleware::Middleware;
use malachitebft_test::node::Node;
use malachitebft_test::{Height, Validator, ValidatorSet};
use malachitebft_test_app::config::Config;
use malachitebft_test_app::node::{App, Handle};
use rand::SeedableRng;
use rand::rngs::StdRng;

/// First TCP port the spike uses. Instance `i`, node `n` listens on
/// `BASE_PORT + 100 * i + n`.
const BASE_PORT: usize = 31_000;

/// The consensus keys of the nodes, the same in every instance.
pub fn consensus_keys(nodes: usize) -> Vec<PrivateKey> {
    let mut rng = StdRng::seed_from_u64(0x5ead);
    (0..nodes).map(|_| PrivateKey::generate(&mut rng)).collect()
}

/// A validator set made of the given nodes, each with voting power 1.
pub fn validator_set(keys: &[PrivateKey], members: &[usize]) -> ValidatorSet {
    ValidatorSet::new(
        members
            .iter()
            .map(|&node| Validator::new(keys[node].public_key(), 1)),
    )
}

/// One consensus instance: where each node listens for it and under which
/// network identity.
pub struct Instance {
    pub index: usize,
    pub name: String,
    network_keys: Vec<Keypair>,
}

impl Instance {
    pub fn new(index: usize, name: &str, nodes: usize) -> Self {
        let network_keys = (0..nodes)
            .map(|node| {
                let mut secret = [0x17u8; 32];
                secret[0] = index as u8;
                secret[1] = node as u8;
                Keypair::ed25519_from_bytes(secret).expect("32 bytes are a valid ed25519 secret")
            })
            .collect();
        Self {
            index,
            name: name.to_string(),
            network_keys,
        }
    }

    fn port(&self, node: usize) -> usize {
        BASE_PORT + 100 * self.index + node
    }

    fn config(&self, node: usize, target: Option<Duration>) -> Config {
        let transport = TransportProtocol::Tcp;
        let peers = (0..self.network_keys.len())
            .filter(|&other| other != node)
            .map(|other| {
                let peer_id = self.network_keys[other].public().to_peer_id();
                transport
                    .multiaddr("127.0.0.1", self.port(other))
                    .with(multiaddr::Protocol::P2p(peer_id))
            })
            .collect();

        Config {
            moniker: format!("{}-n{node}", self.name),
            logging: LoggingConfig::default(),
            consensus: ConsensusConfig {
                value_payload: ValuePayload::ProposalAndParts,
                queue_capacity: 100,
                p2p: P2pConfig {
                    protocol: PubSubProtocol::default(),
                    discovery: DiscoveryConfig {
                        max_connections_per_ip: usize::MAX,
                        ..DiscoveryConfig::default()
                    },
                    listen_addr: transport.multiaddr("127.0.0.1", self.port(node)),
                    persistent_peers: peers,
                    ..Default::default()
                },
                ..Default::default()
            },
            value_sync: ValueSyncConfig {
                enabled: true,
                status_update_interval: Duration::from_secs(1),
                request_timeout: Duration::from_secs(5),
                ..Default::default()
            },
            metrics: MetricsConfig {
                enabled: false,
                listen_addr: format!("127.0.0.1:{}", self.port(node) + 50)
                    .parse()
                    .expect("a socket address"),
            },
            runtime: RuntimeConfig::single_threaded(),
            test: TestConfig {
                target_time: target,
                ..TestConfig::default()
            },
            byzantine: None,
            validator_rotation: Default::default(),
        }
    }

    /// Starts this instance on one node. `validators` is the set of the first
    /// height; the middleware, if any, decides later sets and the values.
    pub async fn start(
        &self,
        node: usize,
        data: &Path,
        key: &PrivateKey,
        validators: ValidatorSet,
        middleware: Option<Arc<dyn Middleware>>,
        target: Option<Duration>,
    ) -> eyre::Result<Handle> {
        let home = data.join(format!("n{node}")).join(&self.name);
        std::fs::create_dir_all(home.join("wal"))?;
        std::fs::create_dir_all(home.join("db"))?;

        let app = App {
            home_dir: home,
            config: self.config(node, target),
            validator_set: validators,
            private_key: key.clone(),
            start_height: Some(Height::new(1)),
            middleware,
            validator: true,
            network_keypair: Some(self.network_keys[node].clone()),
        };
        app.start().await
    }
}
