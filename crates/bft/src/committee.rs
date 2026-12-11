//! Who the validators are, where their nodes listen, and who votes where.
//!
//! The validator registry on L1 holds an operator address, a stake and a
//! BLS key for each validator, and nothing about its node. A validator
//! therefore announces its node itself: the node key, the address the node
//! listens on and the address it serves data on, signed with the BLS key
//! the registry holds. A node takes as peers only the nodes of such
//! announcements, and it refuses the file when a signature does not hold.
//! Whether a BLS key is in the registry is checked by the caller, which
//! reads L1.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;

use alloy_primitives::{Address, B256, Bytes, Keccak256, keccak256};
use anyhow::{Context as _, bail, ensure};
use gothamdex_consensus::bls;
use gothamdex_types::batch::{Deployment, MarketHome, MarketId, Seat, ShardId, Table};
use malachitebft_app_channel::app::net::Multiaddr;
use malachitebft_signing_ed25519::PublicKey;
use serde::{Deserialize, Serialize};

use crate::types::{Operator, Validator, ValidatorSet};

/// One consensus of the node: that of a shard, or the settlement all
/// validators run.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Instance {
    Settlement,
    Shard(ShardId),
}

impl Instance {
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Settlement => "settlement".to_owned(),
            Self::Shard(shard) => format!("shard-{shard}"),
        }
    }

    /// The port of the instance, counted from the port a validator
    /// announces: the settlement on that port, shard `n` on `n + 1` above.
    pub fn port(&self, base: u16) -> anyhow::Result<u16> {
        let above = match self {
            Self::Settlement => 0,
            Self::Shard(shard) => shard.checked_add(1).context("too many shards")?,
        };
        base.checked_add(above)
            .context("the ports of the instances run past 65535")
    }
}

const fn one() -> u64 {
    1
}

/// What a validator announces about its node, as the file holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Announcement {
    pub operator: Address,
    /// The BLS key of the validator as the registry stores it.
    pub bls: Bytes,
    /// The Ed25519 key of the node.
    pub node_key: B256,
    pub host: IpAddr,
    /// The port of the settlement; see [`Instance::port`].
    pub port: u16,
    /// Where the node serves messages and micro-batches to the others.
    pub rpc: String,
    /// The BLS signature on [`Announcement::digest`], in the EVM layout.
    pub signature: Bytes,
    /// How likely the validator is to lead a height. Not announced by the
    /// validator: whoever writes the file sets it from the stakes on L1.
    #[serde(default = "one")]
    pub weight: u64,
}

impl Announcement {
    /// What the validator signs.
    #[must_use]
    pub fn digest(&self, deployment: &Deployment) -> B256 {
        let host = self.host.to_string();
        let mut hasher = Keccak256::new();
        hasher.update(b"GothamDEX validator announcement v0");
        hasher.update(deployment.chain_id.to_le_bytes());
        hasher.update(deployment.inbox);
        hasher.update(self.operator);
        hasher.update(&self.bls);
        hasher.update(self.node_key);
        hasher.update((host.len() as u64).to_le_bytes());
        hasher.update(host.as_bytes());
        hasher.update(self.port.to_le_bytes());
        hasher.update((self.rpc.len() as u64).to_le_bytes());
        hasher.update(self.rpc.as_bytes());
        hasher.finalize()
    }

    /// Signs the announcement with the validator's BLS key.
    pub fn sign(&mut self, deployment: &Deployment, key: &bls::SecretKey) {
        self.bls = Bytes::from(key.public().to_evm().to_vec());
        self.signature = Bytes::from(key.sign(self.digest(deployment)).to_evm().to_vec());
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct File {
    validators: Vec<Announcement>,
    /// Who votes in the settlement. Left out: every validator.
    #[serde(default)]
    settlement: Vec<Address>,
    /// Who votes in each shard. A shard left out: every validator.
    #[serde(default)]
    shards: BTreeMap<ShardId, Vec<Address>>,
}

/// A validator whose announcement holds.
#[derive(Debug, Clone)]
pub struct Member {
    pub operator: Operator,
    pub bls: bls::PublicKey,
    pub node: PublicKey,
    pub host: IpAddr,
    pub port: u16,
    pub rpc: String,
    pub weight: u64,
}

impl Member {
    /// The name the node has on the network, which follows from its key.
    fn peer(&self) -> anyhow::Result<libp2p_identity::PeerId> {
        let key = libp2p_identity::ed25519::PublicKey::try_from_bytes(self.node.as_bytes())
            .context("a node key")?;
        Ok(libp2p_identity::PublicKey::from(key).to_peer_id())
    }
}

fn quic(host: IpAddr, port: u16) -> String {
    match host {
        IpAddr::V4(ip) => format!("/ip4/{ip}/udp/{port}/quic-v1"),
        IpAddr::V6(ip) => format!("/ip6/{ip}/udp/{port}/quic-v1"),
    }
}

#[derive(Debug, Clone)]
pub struct Committee {
    deployment: Deployment,
    members: Vec<Member>,
    settlement: Vec<Operator>,
    /// Position: the number of the shard.
    shards: Vec<Vec<Operator>>,
    /// Hash of the file. Part of every scope, so nodes started with
    /// different files do not count each other's votes.
    hash: B256,
}

impl Committee {
    /// Reads the file and checks every announcement. `shards` is how many
    /// shards the network has.
    pub fn read(path: &Path, deployment: Deployment, shards: usize) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let file: File = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is not a committee file", path.display()))?;
        ensure!(
            !file.validators.is_empty(),
            "the committee file names no validator"
        );

        let mut members = Vec::with_capacity(file.validators.len());
        for entry in &file.validators {
            let operator = Operator::from(entry.operator);
            let bls_bytes: [u8; bls::G1_LEN] = entry
                .bls
                .as_ref()
                .try_into()
                .ok()
                .with_context(|| format!("the BLS key of {operator} has the wrong length"))?;
            let key = bls::PublicKey::from_evm(&bls_bytes)
                .map_err(|error| anyhow::anyhow!("the BLS key of {operator}: {error}"))?;
            let signature_bytes: [u8; bls::G2_LEN] = entry
                .signature
                .as_ref()
                .try_into()
                .ok()
                .with_context(|| format!("the signature of {operator} has the wrong length"))?;
            let signature = bls::Signature::from_evm(&signature_bytes)
                .map_err(|error| anyhow::anyhow!("the signature of {operator}: {error}"))?;
            ensure!(
                signature.verify(entry.digest(&deployment), &[key]),
                "the announcement of {operator} is not signed by its BLS key"
            );
            let node = PublicKey::from_bytes(entry.node_key.0)
                .map_err(|_| anyhow::anyhow!("the node key of {operator} is not a key"))?;
            ensure!(entry.weight != 0, "{operator} has no weight");
            members.push(Member {
                operator,
                bls: key,
                node,
                host: entry.host,
                port: entry.port,
                rpc: entry.rpc.trim_end_matches('/').to_owned(),
                weight: entry.weight,
            });
        }
        let mut operators: Vec<Operator> = members.iter().map(|m| m.operator).collect();
        operators.sort_unstable();
        operators.dedup();
        ensure!(
            operators.len() == members.len(),
            "a validator is named twice in the committee file"
        );
        let mut nodes: Vec<[u8; 32]> = members.iter().map(|m| *m.node.as_bytes()).collect();
        nodes.sort_unstable();
        nodes.dedup();
        ensure!(
            nodes.len() == members.len(),
            "two validators announce the same node key"
        );

        let everyone: Vec<Operator> = members.iter().map(|m| m.operator).collect();
        let seat = |named: &[Address]| -> anyhow::Result<Vec<Operator>> {
            if named.is_empty() {
                return Ok(everyone.clone());
            }
            let voters: Vec<Operator> = named.iter().copied().map(Operator::from).collect();
            for voter in &voters {
                ensure!(
                    everyone.contains(voter),
                    "{voter} votes but has no announcement"
                );
            }
            Ok(voters)
        };
        let settlement = seat(&file.settlement)?;
        ensure!(shards != 0, "a network has at least one shard");
        let mut by_shard = Vec::with_capacity(shards);
        for shard in 0..shards {
            let id = ShardId::try_from(shard).ok().context("too many shards")?;
            let voters = seat(file.shards.get(&id).map_or(&[][..], Vec::as_slice))?;
            // Whoever votes in a shard also runs the settlement, which
            // carries the signatures of the shard's voters on its results.
            for voter in &voters {
                ensure!(
                    settlement.contains(voter),
                    "{voter} votes in shard {shard} but not in the settlement"
                );
            }
            by_shard.push(voters);
        }
        if let Some(unknown) = file.shards.keys().find(|id| usize::from(**id) >= shards) {
            bail!("the committee file names shard {unknown}, which the network does not have");
        }
        Ok(Self {
            deployment,
            members,
            settlement,
            shards: by_shard,
            hash: keccak256(&bytes),
        })
    }

    #[must_use]
    pub fn deployment(&self) -> &Deployment {
        &self.deployment
    }

    #[must_use]
    pub fn members(&self) -> &[Member] {
        &self.members
    }

    #[must_use]
    pub fn member(&self, operator: &Operator) -> Option<&Member> {
        self.members.iter().find(|m| m.operator == *operator)
    }

    /// The validator a BLS key belongs to.
    #[must_use]
    pub fn by_bls(&self, key: &bls::PublicKey) -> Option<&Member> {
        self.members.iter().find(|m| m.bls == *key)
    }

    #[must_use]
    pub fn shards(&self) -> usize {
        self.shards.len()
    }

    /// The voters of an instance, in the order of their bits in its
    /// certificates.
    #[must_use]
    pub fn voters(&self, instance: Instance) -> &[Operator] {
        match instance {
            Instance::Settlement => &self.settlement,
            Instance::Shard(shard) => self
                .shards
                .get(usize::from(shard))
                .map_or(&[][..], Vec::as_slice),
        }
    }

    pub fn validator_set(&self, instance: Instance) -> anyhow::Result<ValidatorSet> {
        let mut validators = Vec::new();
        for voter in self.voters(instance) {
            let member = self
                .member(voter)
                .with_context(|| format!("{voter} has no announcement"))?;
            validators.push(Validator {
                operator: member.operator,
                key: member.node,
                power: 1,
                weight: member.weight,
            });
        }
        ValidatorSet::new(validators)
            .with_context(|| format!("the voters of the {}", instance.name()))
    }

    /// The BLS keys of the voters of an instance, in the order of their bits.
    #[must_use]
    pub fn bls_keys(&self, instance: Instance) -> Vec<bls::PublicKey> {
        self.voters(instance)
            .iter()
            .filter_map(|voter| self.member(voter).map(|m| m.bls))
            .collect()
    }

    /// What tells an instance from every other: the deployment, the file
    /// and the instance. Every signature of the instance covers it.
    #[must_use]
    pub fn scope(&self, instance: Instance) -> B256 {
        let mut hasher = Keccak256::new();
        hasher.update(b"GothamDEX consensus scope v0");
        hasher.update(self.deployment.chain_id.to_le_bytes());
        hasher.update(self.deployment.inbox);
        hasher.update(self.hash);
        match instance {
            Instance::Settlement => hasher.update([0u8]),
            Instance::Shard(shard) => {
                hasher.update([1u8]);
                hasher.update(shard.to_le_bytes());
            }
        }
        hasher.finalize()
    }

    /// Where the nodes of the other validators listen for an instance.
    /// Every validator follows every instance, so all of them are peers.
    pub fn peers(&self, instance: Instance, me: &Operator) -> anyhow::Result<Vec<Multiaddr>> {
        let mut peers = Vec::new();
        for member in self.members.iter().filter(|m| m.operator != *me) {
            let address = format!(
                "{}/p2p/{}",
                quic(member.host, instance.port(member.port)?),
                member.peer()?
            );
            peers.push(
                address
                    .parse()
                    .with_context(|| format!("the address of {}", member.operator))?,
            );
        }
        Ok(peers)
    }

    /// Where this node listens for an instance.
    pub fn listen(instance: Instance, host: IpAddr, port: u16) -> anyhow::Result<Multiaddr> {
        quic(host, instance.port(port)?)
            .parse()
            .context("the address to listen on")
    }

    /// Where the other validators serve messages and micro-batches: that of
    /// `first` at the head of the list when it is another validator.
    #[must_use]
    pub fn sources(&self, me: &Operator, first: Option<&Operator>) -> Vec<String> {
        let mut sources: Vec<String> = Vec::new();
        if let Some(member) = first
            .filter(|who| *who != me)
            .and_then(|who| self.member(who))
        {
            sources.push(member.rpc.clone());
        }
        for member in &self.members {
            if member.operator != *me && !sources.contains(&member.rpc) {
                sources.push(member.rpc.clone());
            }
        }
        sources
    }

    /// The table of `spec/batch.md` for this committee: who votes where from
    /// the first height on, and which shard matches which market. Nothing
    /// changes it yet; no command is decided.
    pub fn table(&self, homes: &BTreeMap<MarketId, ShardId>) -> anyhow::Result<Table> {
        let seat = |voters: &[Operator]| {
            vec![Seat {
                from: 1,
                start: 0,
                voters: voters.iter().map(Operator::address).collect(),
            }]
        };
        let table = Table {
            version: 0,
            settlement: seat(&self.settlement),
            shards: self.shards.iter().map(|voters| seat(voters)).collect(),
            markets: homes
                .iter()
                .map(|(market, shard)| MarketHome {
                    market: *market,
                    shard: *shard,
                })
                .collect(),
            moving: None,
        };
        table
            .check_form()
            .map_err(|error| anyhow::anyhow!("the table of the committee: {error:?}"))?;
        Ok(table)
    }
}
