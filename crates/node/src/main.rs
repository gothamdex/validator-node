//! Validator node entry point.
//!
//! On its own (plan, M1) one node orders, matches and stores, reads its
//! deposits and forced requests from L1 and posts its batches there. With a
//! committee file (plan, M2) it is one validator of several: a consensus
//! instance for each shard decides the micro-batches, one for the
//! settlement decides the steps, and the node runs what they decide.

mod cluster;
mod l1;
mod mempool;
mod oracle;
mod pool;
mod rpc;
mod runner;
mod settle;
mod shard;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::signers::local::PrivateKeySigner;
use alloy_primitives::{Address, B256, Bytes};
use anyhow::Context;
use clap::Parser;
use gothamdex_bft::committee::{Announcement, Committee, Instance};
use gothamdex_bft::driver;
use gothamdex_bft::store::Decisions;
use gothamdex_bft::{LinearTimeouts, PrivateKey};
use gothamdex_consensus::bls::SecretKey;
use gothamdex_types::batch::ShardId;
use tracing::{error, info};

use crate::cluster::{Settings, Shared};

use crate::oracle::PriceBoard;
use gothamdex_verifier::core::Core;
use gothamdex_verifier::genesis::Genesis;
use gothamdex_verifier::key;

#[derive(Parser, Debug)]
#[command(version, about = "GothamDEX validator node")]
struct Args {
    /// Directory of the state tree and the log.
    #[arg(long)]
    data_dir: PathBuf,
    /// The genesis file of the network.
    #[arg(long)]
    genesis: PathBuf,
    /// Address the temporary HTTP interface listens on.
    #[arg(long, default_value = "127.0.0.1:8645")]
    listen: SocketAddr,
    /// Milliseconds between micro-batches.
    #[arg(long, default_value_t = 200)]
    period_ms: u64,
    /// Development network: fixed prices from the genesis file, and deposits
    /// through the HTTP interface. Never on a network that holds funds.
    #[arg(long)]
    dev: bool,
    /// Pages of the state tree's table, 4 KiB each, fixed when the state is
    /// first created.
    #[arg(long, default_value_t = 64_000)]
    tree_buckets: u32,
    /// Print the state root and stop. On an empty data directory this is
    /// the genesis state root the L1 contracts are deployed with.
    #[arg(long)]
    print_state_root: bool,
    /// URL of an Ethereum node. With it, and the `l1` section of the
    /// genesis file, the node reads deposits and forced requests from L1.
    #[arg(long)]
    l1_rpc: Option<String>,
    /// File with the key that pays for posting batches to L1: 32 bytes in
    /// hex, readable by the owner only. Without it nothing is posted.
    #[arg(long)]
    l1_key_file: Option<PathBuf>,
    /// File with the validator's BLS key for batch headers: 32 bytes in
    /// hex, readable by the owner only. Without it nothing is signed.
    #[arg(long)]
    bls_key_file: Option<PathBuf>,
    /// Steps between two batches when there is something to post.
    #[arg(long, default_value_t = 60)]
    seal_every: u64,
    /// Steps after which a batch is sealed even when nothing happened.
    /// Zero: never.
    #[arg(long, default_value_t = 3_000)]
    idle_every: u64,
    /// The committee file: the validators, where they listen and who votes
    /// where. With it the node runs as one validator of the committee; it
    /// needs `--bls-key-file` and `--node-key-file`.
    #[arg(long)]
    committee: Option<PathBuf>,
    /// File with the node's Ed25519 key, which signs its consensus votes
    /// and names it on the validators' network: 32 bytes in hex, readable
    /// by the owner only.
    #[arg(long)]
    node_key_file: Option<PathBuf>,
    /// Address the consensus instances listen on. The ports are the ones
    /// the committee file announces for this validator.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::UNSPECIFIED))]
    consensus_listen: IpAddr,
    /// Print this validator's signed entry of the committee file for the
    /// operator address given, and stop. Needs `--bls-key-file`,
    /// `--node-key-file`, `--announce-host`, `--announce-port` and
    /// `--announce-rpc`.
    #[arg(long)]
    announce: Option<Address>,
    /// The address the other validators reach this node at.
    #[arg(long)]
    announce_host: Option<IpAddr>,
    /// The port of the settlement instance; shard `n` uses the port
    /// `n + 1` above it.
    #[arg(long)]
    announce_port: Option<u16>,
    /// Where this node serves messages to the other validators.
    #[arg(long)]
    announce_rpc: Option<String>,
}

/// The timeouts of an instance whose heights start `pace` apart: short, so
/// a stand-in takes over soon after a proposer fails. Not tuned on a real
/// network yet.
fn timeouts(pace: Duration) -> LinearTimeouts {
    let propose = (pace * 4).clamp(Duration::from_millis(400), Duration::from_secs(3));
    let vote = (pace * 2).clamp(Duration::from_millis(300), Duration::from_secs(1));
    let step = Duration::from_millis(200);
    LinearTimeouts {
        propose,
        propose_delta: step,
        prevote: vote,
        prevote_delta: step,
        precommit: vote,
        precommit_delta: step,
        rebroadcast: propose + vote + vote,
        ..LinearTimeouts::default()
    }
}

/// What a committee node is started with, read before the state thread
/// takes the state.
struct Seat {
    shared: Arc<Shared>,
    relayed: tokio::sync::mpsc::UnboundedReceiver<gothamdex_types::auth::SignedAction>,
    node_key: PrivateKey,
    /// The port of this validator's settlement instance.
    port: u16,
    /// The last step the state holds.
    step: u64,
    /// The last micro-batch of each shard the state holds.
    tips: BTreeMap<ShardId, (u64, B256)>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let args = Args::parse();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        format = gothamdex_engine::FORMAT_VERSION,
        "validator-node"
    );
    let genesis = Genesis::read(&args.genesis)?;
    if genesis.referrals.is_some() {
        info!(
            taken = genesis.referred.len(),
            refused = genesis.referrals_refused,
            "referral list read"
        );
    }
    let board = PriceBoard::default();
    let oracle = genesis.oracle.clone();
    let feeds = genesis.feeds();
    let l1 = match (&args.l1_rpc, &genesis.l1) {
        (Some(rpc), Some(l1)) => Some(l1::L1Config {
            rpc: rpc.clone(),
            vault: genesis.vault,
            inbox: genesis.inbox,
            registry: l1.validator_registry,
            forced_queue: l1.forced_queue,
            market_registry: l1.market_registry,
            deploy_block: l1.deploy_block,
            confirmations: l1.confirmations,
            poll: Duration::from_millis(l1.poll_ms.max(500)),
        }),
        (Some(_), None) => anyhow::bail!("--l1-rpc needs the l1 section of the genesis file"),
        (None, _) => None,
    };
    // Deposits come from one place: the Vault, or on a development network
    // without L1, the HTTP interface.
    let dev_deposits = args.dev && l1.is_none();
    let info = std::sync::Arc::new(genesis.info(dev_deposits));
    let bls = match &args.bls_key_file {
        Some(path) => Some(
            SecretKey::from_bytes(&key::read(path)?.0)
                .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?,
        ),
        None => None,
    };
    let l1_key = match &args.l1_key_file {
        Some(path) => Some(
            PrivateKeySigner::from_bytes(&key::read(path)?)
                .with_context(|| format!("{} is not an Ethereum key", path.display()))?,
        ),
        None => None,
    };
    let node_key = match &args.node_key_file {
        Some(path) => Some(PrivateKey::from(key::read(path)?.0)),
        None => None,
    };
    if let Some(operator) = args.announce {
        let (Some(bls), Some(node_key), Some(host), Some(port), Some(rpc)) = (
            &bls,
            &node_key,
            args.announce_host,
            args.announce_port,
            &args.announce_rpc,
        ) else {
            anyhow::bail!(
                "--announce needs --bls-key-file, --node-key-file, --announce-host, \
                 --announce-port and --announce-rpc"
            );
        };
        let mut announcement = Announcement {
            operator,
            bls: Bytes::new(),
            node_key: B256::from(*node_key.public_key().as_bytes()),
            host,
            port,
            rpc: rpc.clone(),
            signature: Bytes::new(),
            weight: 1,
        };
        announcement.sign(
            &gothamdex_types::batch::Deployment {
                chain_id: genesis.chain_id,
                inbox: genesis.inbox,
            },
            bls,
        );
        println!("{}", serde_json::to_string_pretty(&announcement)?);
        return Ok(());
    }
    let core =
        Core::open(&args.data_dir, genesis, args.tree_buckets).context("opening the state")?;
    if args.print_state_root {
        println!("{}", core.state_root());
        return Ok(());
    }
    info!(step = core.step(), state_root = %core.state_root(), "state opened");

    let (commands, inbox) = std::sync::mpsc::channel();
    let max_price_age = Duration::from_secs(oracle.as_ref().map_or(10, |o| o.max_age_seconds));
    let seat = match &args.committee {
        Some(path) => {
            let (Some(bls), Some(node_key)) = (&bls, node_key) else {
                anyhow::bail!("--committee needs --bls-key-file and --node-key-file");
            };
            let shards = core.shard_ids();
            let committee = Committee::read(path, *core.deployment(), shards.len())?;
            let member = committee
                .by_bls(&bls.public())
                .context("the committee file does not list this validator's BLS key")?;
            if member.node != node_key.public_key() {
                anyhow::bail!("the committee file announces another node key for this validator");
            }
            let (me, port) = (member.operator, member.port);
            let tips: BTreeMap<ShardId, (u64, B256)> = shards
                .iter()
                .map(|shard| {
                    let tip = core.chains().get(shard).copied().unwrap_or((0, B256::ZERO));
                    (*shard, tip)
                })
                .collect();
            let settings = Settings {
                board: board.clone(),
                dev_prices: args.dev.then(|| core.genesis().dev_prices()),
                max_price_age,
                // Time for every validator to read an item from L1: two of
                // its polls and a margin.
                l1_patience: l1
                    .as_ref()
                    .map_or(Duration::ZERO, |l1| l1.poll * 2 + Duration::from_secs(1)),
            };
            let key = SecretKey::from_bytes(&bls.to_bytes())
                .map_err(|error| anyhow::anyhow!("the BLS key: {error}"))?;
            let (shared, relayed) = Shared::new(
                committee,
                me,
                Some(key),
                commands.clone(),
                tips.iter()
                    .map(|(shard, (height, _))| (*shard, *height))
                    .collect(),
                settings,
            )?;
            info!(operator = %me, shards = shards.len(), "committee read");
            Some(Seat {
                shared: Arc::new(shared),
                relayed,
                node_key,
                port,
                step: core.step(),
                tips,
            })
        }
        None => None,
    };
    // A committee node takes no deposits that L1 did not see: the others
    // could not confirm them.
    let dev_deposits = dev_deposits && seat.is_none();
    let info = if seat.is_some() {
        std::sync::Arc::new(core.genesis().info(dev_deposits))
    } else {
        info
    };
    let (events, _) = tokio::sync::broadcast::channel(1_024);
    let (submit, signed_batches) = tokio::sync::mpsc::unbounded_channel();
    let options = runner::Options {
        period: Duration::from_millis(args.period_ms.max(10)),
        dev_prices: args.dev,
        max_price_age,
        seal_every: if l1.is_some() { args.seal_every } else { 0 },
        idle_every: args.idle_every,
        bls,
        submit: (l1.is_some() && l1_key.is_some()).then_some(submit),
        cluster: seat.as_ref().map(|seat| Arc::clone(&seat.shared)),
    };
    let runner_board = board.clone();
    let committee_node = seat.is_some();
    let state = std::thread::Builder::new()
        .name("state".into())
        .spawn(move || {
            if committee_node {
                runner::serve(core, inbox, options, events)
            } else {
                runner::run(core, inbox, runner_board, options, events)
            }
        })?;
    let stop = commands.clone();
    let period = Duration::from_millis(args.period_ms.max(10));
    let consensus_dir = args.data_dir.join("consensus");
    let consensus_listen = args.consensus_listen;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let served = runtime.block_on(async move {
        if !args.dev
            && let Some(oracle) = oracle
        {
            tokio::spawn(oracle::follow(oracle, feeds, board));
        }
        if let Some(l1) = l1 {
            tokio::spawn(l1::follow(l1.clone(), commands.clone()));
            if let Some(key) = l1_key {
                tokio::spawn(l1::submit(l1, key, commands.clone(), signed_batches));
            }
        }
        // An instance that stops takes the node down with it: a node that
        // misses a shard or the settlement can neither run nor sign.
        let (failed, mut failures) = tokio::sync::mpsc::channel::<anyhow::Error>(1);
        let fault: Arc<Mutex<Option<anyhow::Error>>> = Arc::default();
        let cluster = seat.as_ref().map(|seat| Arc::clone(&seat.shared));
        if let Some(seat) = seat {
            let shared = seat.shared;
            tokio::spawn(cluster::relay(Arc::clone(&shared), seat.relayed));
            let mut instances = vec![Instance::Settlement];
            instances.extend(seat.tips.keys().map(|shard| Instance::Shard(*shard)));
            for instance in instances {
                let dir = consensus_dir.join(instance.name());
                let decisions = Decisions::open(&dir.join("decisions"))?;
                let running = gothamdex_bft::instance::start(
                    &shared.committee,
                    instance,
                    shared.me,
                    &seat.node_key,
                    consensus_listen,
                    instance.port(seat.port)?,
                    &dir,
                )
                .await
                .with_context(|| format!("starting the {}", instance.name()))?;
                let failed = failed.clone();
                match instance {
                    Instance::Settlement => {
                        let tip = settle::tip(&shared, &decisions, seat.step)?;
                        let unsigned = shared.ask(runner::Command::Unsigned).await?;
                        let logic = settle::SettlementLogic::new(
                            Arc::clone(&shared),
                            (seat.step, tip),
                            unsigned,
                        );
                        // At half the shards' pace (decision 0003, point 4).
                        let pace = period / 2;
                        let options = driver::Options {
                            pace,
                            timeouts: timeouts(pace),
                            applied: seat.step,
                        };
                        tokio::spawn(async move {
                            if let Err(error) =
                                driver::run(running, logic, decisions, options).await
                            {
                                let _ = failed.send(error).await;
                            }
                        });
                    }
                    Instance::Shard(shard) => {
                        let tip = seat.tips.get(&shard).copied().unwrap_or((0, B256::ZERO));
                        let logic = shard::ShardLogic::new(Arc::clone(&shared), shard, tip);
                        let options = driver::Options {
                            pace: period,
                            timeouts: timeouts(period),
                            applied: tip.0,
                        };
                        tokio::spawn(async move {
                            if let Err(error) =
                                driver::run(running, logic, decisions, options).await
                            {
                                let _ = failed.send(error).await;
                            }
                        });
                    }
                }
            }
        }
        let api = rpc::Api {
            commands,
            dev: dev_deposits,
            info,
            cluster,
        };
        let listener = tokio::net::TcpListener::bind(args.listen).await?;
        info!(address = %args.listen, dev = args.dev, "listening");
        let noted = Arc::clone(&fault);
        axum::serve(listener, rpc::router(api))
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    failure = failures.recv() => {
                        if let (Some(failure), Ok(mut slot)) = (failure, noted.lock()) {
                            *slot = Some(failure);
                        }
                    }
                }
            })
            .await?;
        // Kept until here: with every sender gone the wait above would end.
        drop(failed);
        let failure = fault.lock().ok().and_then(|mut slot| slot.take());
        match failure {
            Some(failure) => Err(failure),
            None => anyhow::Ok(()),
        }
    });
    // A committee node's state thread holds a way to itself, so it is told
    // to stop; a node on its own stops when nobody can send to it.
    let _ = stop.send(runner::Command::Stop);
    drop(stop);

    // Stops the tasks that follow the oracle and L1, and the consensus
    // instances. The state thread finishes its step and returns.
    drop(runtime);
    let state = match state.join() {
        Ok(result) => result,
        Err(_) => {
            error!("the state thread panicked");
            anyhow::bail!("the state thread panicked")
        }
    };
    served.and(state)
}
