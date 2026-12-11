//! `verifier`: follows the batches posted to L1, replays each from its data
//! and compares the result with the header L1 holds.
//!
//! It listens on no port: it only asks an Ethereum node and the nodes that
//! serve batch data. A batch that does not replay to its header stops it,
//! with the reason in the log and in the file `HALTED` of its data
//! directory; if the difference is one L1 can judge and a key was given, it
//! sends the proof first.

use std::path::{Path, PathBuf};
use std::time::Duration;

use alloy::network::EthereumWallet;
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy_primitives::{Address, keccak256};
use alloy_sol_types::SolValue;
use anyhow::{Context, bail, ensure};
use clap::Parser;
use gothamdex_types::header::BatchHeader;
use gothamdex_verifier::chain::{self, Posted};
use gothamdex_verifier::check::{self, Finding};
use gothamdex_verifier::core::{Core, Input};
use gothamdex_verifier::genesis::Genesis;
use gothamdex_verifier::key;
use gothamdex_verifier::source::{Published, Source};
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "GothamDEX verifier: replays the batches posted to L1"
)]
struct Args {
    /// Directory of the state tree and the log.
    #[arg(long)]
    data_dir: PathBuf,
    /// The genesis file of the network.
    #[arg(long)]
    genesis: PathBuf,
    /// URL of an Ethereum node.
    #[arg(long)]
    l1_rpc: String,
    /// URL of a node that serves batch data. May be given several times;
    /// they are asked in this order.
    #[arg(long = "source", required = true)]
    sources: Vec<String>,
    /// The FraudProofs contract. With it and a key, a wrong batch that L1
    /// can judge is proved there.
    #[arg(long)]
    fraud_proofs: Option<Address>,
    /// File with the key that pays for a proof on L1: 32 bytes in hex,
    /// readable by the owner only.
    #[arg(long)]
    l1_key_file: Option<PathBuf>,
    /// Milliseconds between two looks at L1 when nothing is new.
    #[arg(long, default_value_t = 12_000)]
    poll_ms: u64,
    /// A batch that is on L1 for this many seconds while no source has its
    /// data is reported as withheld.
    #[arg(long, default_value_t = 600)]
    withheld_after: u64,
    /// Pages of the state tree's table, 4 KiB each, fixed when the state is
    /// first created.
    #[arg(long, default_value_t = 64_000)]
    tree_buckets: u32,
}

/// Name of the file that marks a state the verifier stopped on.
const HALTED: &str = "HALTED";

/// What was read of one batch, checked against L1 as far as that goes
/// before anything is applied.
struct Fetched {
    header: BatchHeader,
    signers: Vec<u8>,
    inputs: Vec<Input>,
}

/// Asks the sources in order for the batch L1 holds and for the inputs of
/// its steps. `None` when no source has all of it yet.
async fn fetch(
    sources: &[Source],
    core: &Core,
    id: u64,
    posted: &Posted,
) -> anyhow::Result<Option<Fetched>> {
    for source in sources {
        let published = match source.batch(id).await {
            Ok(Some(published)) => published,
            Ok(None) => continue,
            Err(error) => {
                warn!(source = source.name(), %error, "asking for a batch failed");
                continue;
            }
        };
        let Published { header, signers } = published;
        if keccak256(&header) != posted.header_hash {
            warn!(
                source = source.name(),
                batch = id,
                "the source holds another header than L1"
            );
            continue;
        }
        let header = BatchHeader::abi_decode(&header).context("decoding the header")?;
        // The header is L1's from here on; what it says is not yet checked.
        let first = core.step().checked_add(1).context("step number overflow")?;
        let mut inputs = Vec::new();
        let mut complete = header.round >= first;
        for step in first..=header.round {
            match source.input(step).await {
                Ok(Some(bytes)) => match borsh::from_slice::<Input>(&bytes) {
                    Ok(input) => inputs.push(input),
                    Err(error) => {
                        warn!(source = source.name(), step, %error, "an input does not decode");
                        complete = false;
                        break;
                    }
                },
                Ok(None) => {
                    complete = false;
                    break;
                }
                Err(error) => {
                    warn!(source = source.name(), step, %error, "asking for an input failed");
                    complete = false;
                    break;
                }
            }
        }
        if header.round < first {
            // No step is left for the batch: the header itself is wrong.
            return Ok(Some(Fetched {
                header,
                signers,
                inputs,
            }));
        }
        if complete && check::check_form(core, &inputs).is_ok() {
            return Ok(Some(Fetched {
                header,
                signers,
                inputs,
            }));
        }
    }
    Ok(None)
}

/// Marks the state as one the verifier stopped on, and why.
fn halt(dir: &Path, reason: &str) -> anyhow::Error {
    error!(reason, "ALERT: the verifier stops");
    if let Err(error) = std::fs::write(dir.join(HALTED), reason) {
        error!(%error, "writing the HALTED file failed");
    }
    anyhow::anyhow!("{reason}")
}

async fn follow(args: &Args, provider: &DynProvider, can_send: bool) -> anyhow::Result<()> {
    let genesis = Genesis::read(&args.genesis)?;
    if genesis.referrals.is_some() {
        info!(
            taken = genesis.referred.len(),
            refused = genesis.referrals_refused,
            "referral list read"
        );
    }
    let inbox = genesis.inbox;
    let sources: Vec<Source> = args
        .sources
        .iter()
        .map(|url| Source::new(url))
        .collect::<Result<_, _>>()?;
    let mut core = Core::open(&args.data_dir, genesis, args.tree_buckets)?;
    info!(
        step = core.step(),
        batches = core.batches_sealed(),
        "state opened"
    );
    let poll = Duration::from_millis(args.poll_ms.max(1_000));
    let mut waiting_since: Option<std::time::Instant> = None;
    let mut reported = false;

    loop {
        let id = core
            .batches_sealed()
            .checked_add(1)
            .context("batch number overflow")?;
        let posted = match chain::posted(provider, inbox, id).await {
            Ok(Some(posted)) => posted,
            Ok(None) => {
                tokio::time::sleep(poll).await;
                continue;
            }
            Err(error) => {
                warn!(%error, "reading L1 failed; trying again");
                tokio::time::sleep(poll).await;
                continue;
            }
        };
        let Some(fetched) = fetch(&sources, &core, id, &posted).await? else {
            let since = *waiting_since.get_or_insert_with(std::time::Instant::now);
            if !reported && since.elapsed() >= Duration::from_secs(args.withheld_after) {
                error!(
                    batch = id,
                    "ALERT: the batch is on L1 and no source serves its data"
                );
                reported = true;
            }
            tokio::time::sleep(poll).await;
            continue;
        };
        waiting_since = None;
        reported = false;

        if fetched.inputs.is_empty() {
            return Err(halt(
                &args.data_dir,
                &format!(
                    "batch {id} on L1 ends at step {}, which the state is already past",
                    fetched.header.round
                ),
            ));
        }
        let replayed = match check::replay(&mut core, &fetched.inputs) {
            Ok(replayed) => replayed,
            Err(error) => {
                return Err(halt(
                    &args.data_dir,
                    &format!("batch {id} cannot be replayed from its data: {error:#}"),
                ));
            }
        };
        match check::compare(&fetched.header, &replayed) {
            Finding::Agrees => {
                info!(batch = id, step = core.step(), root = %core.state_root(), "batch agrees");
            }
            Finding::BadSignature(proof) => {
                error!(
                    batch = id,
                    step = proof.message.step,
                    account = %proof.message.account,
                    "ALERT: the batch takes a message whose signature does not hold"
                );
                ensure!(
                    keccak256(&fetched.signers) == posted.signers_hash,
                    halt(
                        &args.data_dir,
                        &format!(
                            "batch {id} takes a message with a bad signature; \
                             the source does not hold the signers L1 names, so no proof was sent"
                        ),
                    )
                );
                let sent = match (args.fraud_proofs, can_send) {
                    (Some(address), true) => chain::prove_bad_signature(
                        provider,
                        address,
                        &fetched.header,
                        &fetched.signers,
                        &proof,
                    )
                    .await
                    .map(Some),
                    _ => Ok(None),
                };
                let outcome = match sent {
                    Ok(Some(hash)) => format!("proved on L1 in {hash}"),
                    Ok(None) => "no proof sent: no FraudProofs address or no key".to_owned(),
                    Err(error) => format!("sending the proof failed: {error:#}"),
                };
                return Err(halt(
                    &args.data_dir,
                    &format!("batch {id} takes a message with a bad signature; {outcome}"),
                ));
            }
            Finding::Differs(fields) => {
                return Err(halt(
                    &args.data_dir,
                    &format!(
                        "batch {id} does not replay to the header on L1; fields that differ: {}",
                        fields.join(", ")
                    ),
                ));
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let args = Args::parse();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        format = gothamdex_engine::FORMAT_VERSION,
        "verifier"
    );
    let marker = args.data_dir.join(HALTED);
    if marker.exists() {
        let reason = std::fs::read_to_string(&marker).unwrap_or_default();
        bail!(
            "this state was stopped on: {reason}\n\
             Its data directory holds a batch that did not agree with L1. \
             Start again from an empty directory once the cause is known."
        );
    }
    let url = args.l1_rpc.parse().context("the L1 URL")?;
    let (provider, can_send) = match &args.l1_key_file {
        Some(path) => {
            let signer = PrivateKeySigner::from_bytes(&key::read(path)?)
                .context("the L1 key is not a secp256k1 key")?;
            let provider = ProviderBuilder::new()
                .wallet(EthereumWallet::from(signer))
                .connect_http(url)
                .erased();
            (provider, true)
        }
        None => (ProviderBuilder::new().connect_http(url).erased(), false),
    };
    tokio::select! {
        result = follow(&args, &provider, can_send) => result,
        _ = tokio::signal::ctrl_c() => {
            info!("stopping");
            Ok(())
        }
    }
}
