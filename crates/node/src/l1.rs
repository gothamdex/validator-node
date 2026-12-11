//! The node's view of L1, and its hand on it.
//!
//! - [`follow`] reads the Vault's deposits and the forced queue's requests
//!   from blocks that are deep enough, in order, and the committee of the
//!   registry's current epoch, and hands them to the state thread.
//! - [`submit`] posts signed batches to the BatchManager, one after the
//!   other, and starts again from L1's own count after a restart.
//!
//! What is read is not trusted further than the depth it was read at: the
//! engine chains every deposit and request into the queue hash, and the
//! BatchManager compares that hash with its own when a batch arrives. A
//! reorganisation deeper than the configured number of confirmations makes
//! the next batch fail on L1; the node then has to be stopped by hand.

use std::sync::mpsc::Sender;
use std::time::Duration;

use alloy::network::EthereumWallet;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use alloy::signers::local::PrivateKeySigner;

use alloy::sol_types::{SolEvent, SolValue};
use alloy_primitives::{Address, B256, Bytes, keccak256};
use anyhow::{Context, bail, ensure};
use gothamdex_consensus::bls::{G1_LEN, PublicKey};
use gothamdex_engine::market::{MarginMode, MarketStatus, OracleType};
use gothamdex_engine::settlement::{Deposit, Forced, ForcedKind, MarketChange, MarketParameters};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::runner::Command;
use abi::{
    BatchHeader, G2Point, IBatchManager, IForcedQueue, IMarketRegistry, IValidatorRegistry, IVault,
};
use gothamdex_verifier::batch::BatchRecord;

/// The L1 contracts as this node uses them.
#[allow(
    clippy::too_many_arguments,
    reason = "the constructors of the events, as the macro writes them"
)]
mod abi {
    use alloy::sol;

    sol! {
    struct TokenAmount {
        address token;
        uint128 amount;
    }

    // The same struct as `gothamdex_types::header::BatchHeader`. A header is
    // moved between the two by its ABI bytes, and its hash is compared
    // before it is sent, so the two cannot drift apart unnoticed.
    struct BatchHeader {
        uint64 batchId;
        uint64 epoch;
        uint32 engineVersion;
        uint64 round;
        bytes32 prevStateRoot;
        bytes32 stateRoot;
        bytes32 accountsRoot;
        bytes32[] shardRoots;
        bytes32 dataRoot;
        bytes32 eventsRoot;
        bytes32 withdrawalsRoot;
        bytes32 pricesRoot;
        uint64 depositCount;
        bytes32 depositQueueHash;
        uint64 forcedCount;
        bytes32 forcedQueueHash;
        TokenAmount[] totalLiabilities;
    }

    struct G1Point {
        bytes32 x_a;
        bytes32 x_b;
        bytes32 y_a;
        bytes32 y_b;
    }

    struct G2Point {
        bytes32 x_c0_a;
        bytes32 x_c0_b;
        bytes32 x_c1_a;
        bytes32 x_c1_b;
        bytes32 y_c0_a;
        bytes32 y_c0_b;
        bytes32 y_c1_a;
        bytes32 y_c1_b;
    }

    #[sol(rpc)]
    interface IBatchManager {
        function tip() external view returns (uint64);
        function submitBatch(BatchHeader calldata header, bytes calldata signers, G2Point calldata signature) external;
    }

    #[sol(rpc)]
    interface IValidatorRegistry {
        function epoch() external view returns (uint64);
        function committee(uint64 epoch_) external view returns (G1Point[] memory);
    }

    interface IVault {
        event Deposited(uint64 indexed index, address indexed account, address indexed token, uint256 amount, bytes32 queueHash);
    }

    interface IForcedQueue {
                event Requested(uint64 indexed index, address indexed account, uint8 kind, address token, uint128 amount, uint32 market, uint64 qty, uint64 limitPrice, bytes32 queueHash);
    }

    /// `Identity` of the market registry, its enums as the numbers they
    /// are encoded as.
    struct MarketIdentity {
        uint8 group;
        uint8 kind;
        uint8 oracleType;
        uint8 marginMode;
        bytes32 feedId;
        int8 tickExponent;
        uint64 unit;
        address baseToken;
        string name;
    }

    struct MarketParameters {
        uint64 minQty;
        uint64 maxQty;
        uint128 minNotional;
        uint16 bandBps;
        uint16 initialMarginBps;
        uint16 maintenanceMarginBps;
        uint32 takerFeePpm;
        uint32 makerFeePpm;
        uint128 openInterestCap;
        uint16 shard;
    }

    interface IMarketRegistry {
        event Listed(uint32 indexed id, MarketIdentity identity, MarketParameters parameters, uint64 version);
        event ParametersChanged(uint32 indexed id, MarketParameters parameters, uint64 version);
        event StatusChanged(uint32 indexed id, uint8 status, uint64 version);
    }
    }
}

/// Where L1 is and which contracts the node follows.
#[derive(Debug, Clone)]
pub struct L1Config {
    pub rpc: String,
    pub vault: Address,
    pub inbox: Address,
    pub registry: Address,
    pub forced_queue: Address,
    /// The market registry, when the network has one: markets are then
    /// listed and changed while the exchange runs.
    pub market_registry: Option<Address>,
    /// Block the contracts were deployed in: where reading starts.
    pub deploy_block: u64,
    /// A block is read once this many blocks are on top of it.
    pub confirmations: u64,
    pub poll: Duration,
}

/// Blocks asked for in one request for logs.
const CHUNK: u64 = 2_000;
/// Pause after a request to L1 failed.
const RETRY: Duration = Duration::from_secs(5);

struct Follower {
    config: L1Config,
    commands: Sender<Command>,
    /// Next block to read.
    next: u64,
    /// Epoch whose committee was handed over last.
    epoch: Option<u64>,
}

impl Follower {
    fn send(&self, command: Command) -> anyhow::Result<()> {
        self.commands
            .send(command)
            .map_err(|_| anyhow::anyhow!("the node is stopping"))
    }

    async fn round(&mut self, provider: &impl Provider) -> anyhow::Result<()> {
        let head = provider.get_block_number().await?;
        let safe = head.saturating_sub(self.config.confirmations);
        while self.next <= safe {
            let to = safe.min(self.next.saturating_add(CHUNK - 1));
            let mut sources = vec![self.config.vault, self.config.forced_queue];
            sources.extend(self.config.market_registry);
            let filter = Filter::new()
                .address(sources)
                .from_block(self.next)
                .to_block(to);
            for log in provider.get_logs(&filter).await? {
                let from = log.address();
                let topic = log.topic0().copied();
                if from == self.config.vault && topic == Some(IVault::Deposited::SIGNATURE_HASH) {
                    let event = log.log_decode::<IVault::Deposited>()?.inner.data;
                    let amount = u128::try_from(event.amount)
                        .context("a deposit above what the Vault can record")?;
                    self.send(Command::L1Deposit(Deposit {
                        index: event.index,
                        account: event.account,
                        token: event.token,
                        amount,
                    }))?;
                } else if from == self.config.forced_queue
                    && topic == Some(IForcedQueue::Requested::SIGNATURE_HASH)
                {
                    let event = log.log_decode::<IForcedQueue::Requested>()?.inner.data;
                    let kind = ForcedKind::from_code(event.kind)
                        .context("a forced request of an unknown kind")?;
                    self.send(Command::L1Forced(Forced {
                        index: event.index,
                        kind,
                        account: event.account,
                        token: event.token,
                        amount: event.amount,
                        market: event.market,
                        qty: event.qty,
                        limit_price: event.limitPrice,
                    }))?;
                } else if Some(from) == self.config.market_registry
                    && let Some((version, change)) = market_change(&log)?
                {
                    self.send(Command::L1Market(version, change))?;
                }
            }
            self.next = to.saturating_add(1);
        }

        let registry = IValidatorRegistry::new(self.config.registry, provider);
        let epoch = registry.epoch().block(safe.into()).call().await?;
        if self.epoch != Some(epoch) {
            let points = registry.committee(epoch).block(safe.into()).call().await?;
            let mut keys = Vec::with_capacity(points.len());
            for point in points {
                let bytes: [u8; G1_LEN] = point
                    .abi_encode()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("a committee key of the wrong size"))?;
                keys.push(PublicKey::from_evm(&bytes).context("a committee key")?);
            }
            info!(epoch, validators = keys.len(), "committee read from L1");
            self.send(Command::Committee { epoch, keys })?;
            self.epoch = Some(epoch);
        }
        Ok(())
    }
}

fn parameters(p: &abi::MarketParameters) -> MarketParameters {
    MarketParameters {
        min_qty: p.minQty,
        max_qty: p.maxQty,
        min_notional: p.minNotional,
        band_bps: u32::from(p.bandBps),
        initial_margin_bps: u32::from(p.initialMarginBps),
        maintenance_margin_bps: u32::from(p.maintenanceMarginBps),
        taker_fee_ppm: p.takerFeePpm,
        maker_fee_ppm: p.makerFeePpm,
        open_interest_cap: p.openInterestCap,
    }
}

/// An event of the market registry as the change the engine applies. What
/// this version does not run (a spot market, a status it does not know) is
/// still handed over, to be counted: the engine takes the versions of the
/// registry without a gap.
fn market_change(log: &alloy::rpc::types::Log) -> anyhow::Result<Option<(u64, MarketChange)>> {
    let topic = log.topic0().copied();
    if topic == Some(IMarketRegistry::Listed::SIGNATURE_HASH) {
        let event = log.log_decode::<IMarketRegistry::Listed>()?.inner.data;
        let oracle = match event.identity.oracleType {
            0 => Some(OracleType::Pyth),
            1 => Some(OracleType::Twap),
            2 => Some(OracleType::Deployer),
            _ => None,
        };
        let margin_mode = match event.identity.marginMode {
            0 => Some(MarginMode::Cross),
            1 => Some(MarginMode::Isolated),
            _ => None,
        };
        // Kind 0 is a perp.
        let change = match (event.identity.kind, oracle, margin_mode) {
            (0, Some(oracle), Some(margin_mode)) => MarketChange::List {
                spec: parameters(&event.parameters).listed(
                    event.id,
                    event.identity.unit,
                    oracle,
                    margin_mode,
                ),
                home: event.parameters.shard,
            },
            _ => MarketChange::Unsupported,
        };
        Ok(Some((event.version, change)))
    } else if topic == Some(IMarketRegistry::ParametersChanged::SIGNATURE_HASH) {
        let event = log
            .log_decode::<IMarketRegistry::ParametersChanged>()?
            .inner
            .data;
        Ok(Some((
            event.version,
            MarketChange::Parameters {
                market: event.id,
                parameters: parameters(&event.parameters),
            },
        )))
    } else if topic == Some(IMarketRegistry::StatusChanged::SIGNATURE_HASH) {
        let event = log
            .log_decode::<IMarketRegistry::StatusChanged>()?
            .inner
            .data;
        // The registry counts from 1: open, reduce-only, settled.
        let change = match event.status {
            1 => MarketChange::Status {
                market: event.id,
                status: MarketStatus::Open,
            },
            2 => MarketChange::Status {
                market: event.id,
                status: MarketStatus::ReduceOnly,
            },
            3 => MarketChange::Status {
                market: event.id,
                status: MarketStatus::Settled,
            },
            _ => MarketChange::Unsupported,
        };
        Ok(Some((event.version, change)))
    } else {
        Ok(None)
    }
}

/// Follows L1 until the node stops. A failed request is tried again; the
/// position only moves past blocks that were read whole.
pub async fn follow(config: L1Config, commands: Sender<Command>) -> anyhow::Result<()> {
    let provider = ProviderBuilder::new().connect_http(config.rpc.parse().context("the L1 URL")?);
    let poll = config.poll;
    let mut follower = Follower {
        next: config.deploy_block,
        config,
        commands,
        epoch: None,
    };
    loop {
        match follower.round(&provider).await {
            Ok(()) => tokio::time::sleep(poll).await,
            Err(error) if error.to_string() == "the node is stopping" => return Ok(()),
            Err(error) => {
                warn!(%error, block = follower.next, "reading L1 failed; trying again");
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

async fn stored(commands: &Sender<Command>, id: u64) -> anyhow::Result<Option<BatchRecord>> {
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::Batch(id, reply))
        .map_err(|_| anyhow::anyhow!("the node is stopping"))?;
    answer
        .await
        .map_err(|_| anyhow::anyhow!("the node is stopping"))
}

/// Posts one batch, unless L1 already has it. Fails when an earlier batch
/// is missing on L1 or the transaction reverts.
async fn submit_one(
    inbox: Address,
    provider: &impl Provider,
    record: &BatchRecord,
) -> anyhow::Result<()> {
    let manager = IBatchManager::new(inbox, provider);
    let tip = manager.tip().call().await?;
    if tip >= record.id {
        return Ok(());
    }
    ensure!(
        tip.checked_add(1) == Some(record.id),
        "L1 is at batch {tip}; batch {} cannot go before the ones between",
        record.id
    );
    let header = BatchHeader::abi_decode(&record.header).context("the stored header")?;
    ensure!(
        keccak256(header.abi_encode()) == keccak256(&record.header),
        "the header does not survive re-encoding"
    );
    let signature = G2Point::abi_decode(&record.signature).context("the stored signature")?;
    let pending = manager
        .submitBatch(header, Bytes::from(record.bitmap.clone()), signature)
        .send()
        .await?;
    let hash: B256 = *pending.tx_hash();
    let receipt = pending.get_receipt().await?;
    if !receipt.status() {
        bail!("submitBatch of batch {} reverted in {hash}", record.id);
    }
    info!(batch = record.id, tx = %hash, "batch posted to L1");
    Ok(())
}

/// Posts signed batches in order until the node stops. Gas price and nonce
/// are filled by the provider.
pub async fn submit(
    config: L1Config,
    key: PrivateKeySigner,
    commands: Sender<Command>,
    mut batches: UnboundedReceiver<BatchRecord>,
) -> anyhow::Result<()> {
    let provider = ProviderBuilder::new()
        .wallet(EthereumWallet::from(key))
        .connect_http(config.rpc.parse().context("the L1 URL")?);

    // Batches signed before a restart and not yet on L1.
    let mut next = loop {
        match IBatchManager::new(config.inbox, &provider)
            .tip()
            .call()
            .await
        {
            Ok(tip) => break tip.saturating_add(1),
            Err(error) => {
                warn!(%error, "reading the L1 batch count failed; trying again");
                tokio::time::sleep(RETRY).await;
            }
        }
    };
    loop {
        let record = match stored(&commands, next).await {
            Ok(Some(record)) if record.is_signed() => record,
            Ok(_) => break,
            Err(_) => return Ok(()),
        };
        while let Err(error) = submit_one(config.inbox, &provider, &record).await {
            warn!(%error, batch = record.id, "posting a batch failed; trying again");
            tokio::time::sleep(RETRY).await;
        }
        next = next.saturating_add(1);
    }

    while let Some(record) = batches.recv().await {
        if record.id < next {
            continue;
        }
        while let Err(error) = submit_one(config.inbox, &provider, &record).await {
            warn!(%error, batch = record.id, "posting a batch failed; trying again");
            tokio::time::sleep(RETRY).await;
        }
        next = record.id.saturating_add(1);
    }
    Ok(())
}
