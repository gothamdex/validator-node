//! Starts Malachite for one instance.
//!
//! The network between validators is Malachite's own (libp2p), here over
//! QUIC and closed to every node that is not in the committee file: a node
//! dials and accepts the announced nodes only.

use std::net::IpAddr;
use std::path::Path;

use anyhow::{Context as _, anyhow};
use malachitebft_app_channel::app::config::{
    ChannelNames, ConsensusConfig, NodeConfig, P2pConfig, PubSubProtocol, ValuePayload,
    ValueSyncConfig,
};
use malachitebft_app_channel::app::types::Keypair;
use malachitebft_app_channel::app::types::codec::Codec;
use malachitebft_app_channel::app::types::core::{SigningScheme, ValidatorProof};
use malachitebft_app_channel::{
    Channels, ConsensusContext, EngineHandle, NetworkContext, NetworkIdentity, RequestContext,
    Signer, SyncContext, WalContext,
};
use malachitebft_signing_ed25519::{Ed25519, PrivateKey};

use crate::codec::WireCodec;
use crate::committee::{Committee, Instance};
use crate::context::Ctx;
use crate::signing::{Checker, Keys};
use crate::types::{Operator, ValidatorSet};

/// What Malachite is configured with: the network and the catching up of
/// one instance.
#[derive(Clone, Debug)]
pub struct Config {
    moniker: String,
    consensus: ConsensusConfig,
    value_sync: ValueSyncConfig,
}

impl NodeConfig for Config {
    fn moniker(&self) -> &str {
        &self.moniker
    }

    fn consensus(&self) -> &ConsensusConfig {
        &self.consensus
    }

    fn consensus_mut(&mut self) -> &mut ConsensusConfig {
        &mut self.consensus
    }

    fn value_sync(&self) -> &ValueSyncConfig {
        &self.value_sync
    }

    fn value_sync_mut(&mut self) -> &mut ValueSyncConfig {
        &mut self.value_sync
    }
}

/// An instance that runs: Malachite on one side of the channels, the
/// application of the instance on the other.
pub struct Running {
    pub instance: Instance,
    pub ctx: Ctx,
    pub me: Operator,
    pub voters: ValidatorSet,
    /// Set when this node votes in the instance; otherwise it only follows.
    pub keys: Option<Keys>,
    pub checker: Checker,
    pub channels: Channels<Ctx>,
    pub engine: EngineHandle,
}

impl core::fmt::Debug for Running {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Running")
            .field("instance", &self.instance)
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

/// Starts one instance. `key` is the node key, `listen` and `port` where
/// this node listens ([`Instance::port`]), `dir` the directory of the
/// instance's log.
pub async fn start(
    committee: &Committee,
    instance: Instance,
    me: Operator,
    key: &PrivateKey,
    listen: IpAddr,
    port: u16,
    dir: &Path,
) -> anyhow::Result<Running> {
    let scope = committee.scope(instance);
    let ctx = Ctx::new(scope);
    let voters = committee.validator_set(instance)?;
    let member = committee
        .member(&me)
        .with_context(|| format!("{me} has no announcement in the committee file"))?;
    anyhow::ensure!(
        member.node == key.public_key(),
        "the node key is not the one {me} announced"
    );
    let votes = voters.position(&me).is_some();
    let name = instance.name();
    let moniker = format!("{me}/{name}");

    let keypair = Keypair::ed25519_from_bytes(key.inner().to_bytes())
        .map_err(|error| anyhow!("the node key: {error}"))?;
    let keys = Keys::new(scope, key.clone());
    let identity = if votes {
        let proof: ValidatorProof<Ctx> = keys
            .sign_validator_proof(
                Ed25519::encode_public_key(&keys.public()),
                keypair.public().to_peer_id().to_bytes(),
            )
            .await
            .map_err(|error| anyhow!("signing the proof of the node: {error}"))?;
        let proof = Codec::<ValidatorProof<Ctx>>::encode(&WireCodec, &proof)
            .map_err(|error| anyhow!("encoding the proof of the node: {error}"))?;
        NetworkIdentity::new_validator(moniker.clone(), keypair, me.to_string(), proof)
    } else {
        NetworkIdentity::new(moniker.clone(), keypair, None)
    };

    // The names carry the scope: a node that reaches the port of another
    // instance, or of another network, shares no channel with it.
    let tag = format!("/gothamdex/{scope:x}");
    let config = Config {
        moniker,
        consensus: ConsensusConfig {
            enabled: true,
            value_payload: ValuePayload::ProposalAndParts,
            p2p: P2pConfig {
                listen_addr: Committee::listen(instance, listen, port)?,
                persistent_peers: committee.peers(instance, &me)?,
                persistent_peers_only: true,
                protocol: PubSubProtocol::default(),
                channel_names: ChannelNames {
                    consensus: format!("{tag}/consensus"),
                    proposal_parts: format!("{tag}/proposal_parts"),
                    sync: format!("{tag}/sync"),
                    liveness: format!("{tag}/liveness"),
                },
                ..P2pConfig::default()
            },
            ..ConsensusConfig::default()
        },
        value_sync: ValueSyncConfig::default(),
    };

    let wal = dir.join("wal");
    std::fs::create_dir_all(&wal).with_context(|| format!("creating {}", wal.display()))?;
    let consensus = if votes {
        ConsensusContext::new_validator(me, Box::new(Checker::new(scope)), Box::new(keys.clone()))
    } else {
        ConsensusContext::new_full_node(me, Box::new(Checker::new(scope)))
    };
    let (channels, engine) = malachitebft_app_channel::start_engine(
        ctx.clone(),
        config,
        WalContext::new(wal.join("consensus.wal"), WireCodec),
        NetworkContext::new(identity, WireCodec),
        consensus,
        SyncContext::new(WireCodec),
        RequestContext::new(100),
    )
    .await
    .map_err(|error| anyhow!("starting the consensus of the {name}: {error:#}"))?;

    Ok(Running {
        instance,
        ctx,
        me,
        voters,
        keys: votes.then_some(keys),
        checker: Checker::new(scope),
        channels,
        engine,
    })
}
