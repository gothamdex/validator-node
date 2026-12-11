//! The file a network starts from: chain, contracts, tokens, markets and
//! which shard matches which market. Every node of a network must be started
//! with the same file; its hash is stored with the state, and a node refuses
//! to continue a state made from another file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use alloy_primitives::{Address, B256, hex, keccak256};
use alloy_sol_types::Eip712Domain;
use anyhow::{Context, bail, ensure};
use gothamdex_engine::market::{
    self, Config, FeeRules, FeeTier, MarginMode, MarketSpec, MarketStatus, OracleType, Params,
    TokenSpec,
};
use gothamdex_types::auth::{self, SignedAction};
use gothamdex_types::batch::{self, MarketId, ShardId};
use gothamdex_types::eip712::{self, Action};
use serde::Deserialize;

/// Where the reference price of a market comes from.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Feed {
    /// Pyth price feed id.
    pub id: B256,
    /// One tick is `10^tick_exponent` USD.
    pub tick_exponent: i32,
}

/// Where prices are fetched and what makes one valid.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Oracle {
    /// Base URL of a Pyth price service (Hermes).
    pub hermes: String,
    /// Addresses of the Wormhole guardian set, in its order.
    pub guardians: Vec<Address>,
    pub guardian_set_index: u32,
    /// Wormhole chain id and address of the Pyth emitter.
    pub emitter_chain: u16,
    pub emitter_address: B256,
    /// A price older than this is not used.
    pub max_age_seconds: u64,
    pub poll_ms: u64,
}

impl Oracle {
    /// The guardian addresses must be told apart from an empty list early.
    fn check(&self) -> anyhow::Result<()> {
        ensure!(!self.guardians.is_empty(), "the oracle has no guardian");
        let unique: BTreeSet<&Address> = self.guardians.iter().collect();
        ensure!(
            unique.len() == self.guardians.len(),
            "a guardian is listed twice"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L1 {
    pub validator_registry: Address,
    pub forced_queue: Address,
    /// Left out on a network whose markets are only those of this file.
    pub market_registry: Option<Address>,
    /// Block the contracts were deployed in.
    pub deploy_block: u64,
    /// A block is read once this many blocks are on top of it.
    pub confirmations: u64,
    pub poll_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub id: MarketId,
    pub name: String,
    pub shard: ShardId,
    pub unit: u64,
    pub min_qty: u64,
    pub max_qty: u64,
    pub min_notional: u64,
    pub band_bps: u32,
    pub initial_margin_bps: u32,
    /// Higher initial margin for the part of an exposure above each value.
    #[serde(default)]
    pub tiers: Vec<Tier>,
    pub maintenance_margin_bps: u32,
    /// Left out: the same as `bandBps`.
    pub mark_band_bps: Option<u32>,
    /// Zero for no limit.
    #[serde(default)]
    pub open_interest_cap: u64,
    pub impact_notional: u64,
    #[serde(default)]
    pub taker_fee_ppm: u32,
    #[serde(default)]
    pub maker_fee_ppm: u32,
    pub feed: Option<Feed>,
    /// Fixed reference price in ticks, for a development network without an
    /// oracle. Ignored when the node runs with an oracle.
    pub dev_price: Option<u64>,
    /// The ladder of the LP vault here; none keeps the vault out.
    #[serde(default)]
    pub grid: Option<Grid>,
    /// Set for a spot market: the token it trades against the settlement
    /// token. A market without it is a perp.
    #[serde(default)]
    pub spot: Option<Spot>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spot {
    /// Id of the token bought and sold.
    pub base: u16,
    /// Smallest units of that token in one lot.
    pub lot: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tier {
    pub above: u64,
    pub initial_margin_bps: u32,
}

impl Market {
    fn spec(&self) -> MarketSpec {
        MarketSpec {
            id: self.id,
            status: MarketStatus::Open,
            unit: self.unit,
            min_qty: self.min_qty,
            max_qty: self.max_qty,
            min_notional: u128::from(self.min_notional),
            band_bps: self.band_bps,
            initial_margin_bps: self.initial_margin_bps,
            tiers: self
                .tiers
                .iter()
                .map(|tier| market::Tier {
                    above: u128::from(tier.above),
                    initial_margin_bps: tier.initial_margin_bps,
                })
                .collect(),
            maintenance_margin_bps: self.maintenance_margin_bps,
            mark_band_bps: self.mark_band_bps.unwrap_or(self.band_bps),
            open_interest_cap: u128::from(self.open_interest_cap),
            impact_notional: u128::from(self.impact_notional),
            oracle: OracleType::Pyth,
            margin_mode: MarginMode::Cross,
            taker_fee_ppm: self.taker_fee_ppm,
            maker_fee_ppm: self.maker_fee_ppm,
            grid: self
                .grid
                .as_ref()
                .map_or_else(market::Grid::default, |grid| market::Grid {
                    levels: grid.levels,
                    spread_bps: grid.spread_bps,
                    ratio_pct: grid.ratio_pct,
                    weight_bps: grid.weight_bps,
                    cap_bps: grid.cap_bps,
                    skew_bps: grid.skew_bps,
                    vol_factor_pct: grid.vol_factor_pct,
                    vol_ref_ppm: grid.vol_ref_ppm,
                }),
            spot: self.spot.as_ref().map(|spot| market::Spot {
                base: spot.base,
                lot: spot.lot,
            }),
        }
    }
}

/// The ladder of orders the LP vault keeps in a market
/// (`gothamdex_engine::market::Grid`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grid {
    pub levels: u32,
    pub spread_bps: u32,
    pub ratio_pct: u32,
    pub weight_bps: u32,
    pub cap_bps: u32,
    pub skew_bps: u32,
    #[serde(default)]
    pub vol_factor_pct: u32,
    #[serde(default)]
    pub vol_ref_ppm: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub id: u16,
    pub symbol: String,
    pub address: Address,
    pub margin_bps: u32,
}

/// Lower fees from a volume on: `FeeTier` of the engine.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeStep {
    pub volume: u128,
    pub discount_bps: u32,
}

/// Who pays which fee and where the fees go: `FeeRules` of the engine, where
/// each value is explained. What the file leaves out keeps the engine's
/// value.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Fees {
    pub tiers: Vec<FeeStep>,
    pub referral_bps: u32,
    pub maker_rebate_share_ppm: u32,
    pub maker_rebate_ppm: u32,
    pub private_sale_bps: u32,
    pub private_sale_cap: u128,
    pub dao_bps: u32,
    pub lp_bps_first: u32,
    pub lp_bps_second: u32,
    pub lp_bps_after: u32,
    pub validators_bps: u32,
    pub validators_bps_after_tge: u32,
    pub mainnet_ms: u64,
    pub tge_ms: u64,
    pub orders_per_fill: u32,
    pub free_orders: u32,
    pub spam_fee: u128,
}

impl Default for Fees {
    fn default() -> Self {
        let rules = FeeRules::default();
        Self {
            tiers: rules
                .tiers
                .iter()
                .map(|tier| FeeStep {
                    volume: tier.volume,
                    discount_bps: tier.discount_bps,
                })
                .collect(),
            referral_bps: rules.referral_bps,
            maker_rebate_share_ppm: rules.maker_rebate_share_ppm,
            maker_rebate_ppm: rules.maker_rebate_ppm,
            private_sale_bps: rules.private_sale_bps,
            private_sale_cap: rules.private_sale_cap,
            dao_bps: rules.dao_bps,
            lp_bps_first: rules.lp_bps_first,
            lp_bps_second: rules.lp_bps_second,
            lp_bps_after: rules.lp_bps_after,
            validators_bps: rules.validators_bps,
            validators_bps_after_tge: rules.validators_bps_after_tge,
            mainnet_ms: rules.mainnet_ms,
            tge_ms: rules.tge_ms,
            orders_per_fill: rules.orders_per_fill,
            free_orders: rules.free_orders,
            spam_fee: rules.spam_fee,
        }
    }
}

impl Fees {
    pub fn rules(&self) -> FeeRules {
        FeeRules {
            tiers: self
                .tiers
                .iter()
                .map(|tier| FeeTier {
                    volume: tier.volume,
                    discount_bps: tier.discount_bps,
                })
                .collect(),
            referral_bps: self.referral_bps,
            maker_rebate_share_ppm: self.maker_rebate_share_ppm,
            maker_rebate_ppm: self.maker_rebate_ppm,
            private_sale_bps: self.private_sale_bps,
            private_sale_cap: self.private_sale_cap,
            dao_bps: self.dao_bps,
            lp_bps_first: self.lp_bps_first,
            lp_bps_second: self.lp_bps_second,
            lp_bps_after: self.lp_bps_after,
            validators_bps: self.validators_bps,
            validators_bps_after_tge: self.validators_bps_after_tge,
            mainnet_ms: self.mainnet_ms,
            tge_ms: self.tge_ms,
            orders_per_fill: self.orders_per_fill,
            free_orders: self.free_orders,
            spam_fee: self.spam_fee,
        }
    }
}

/// Referrals that accounts signed before the exchange started, on another
/// network or on a page of their own.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Referrals {
    /// A file next to the genesis file. Each line is one signed
    /// `SetReferrer` message in hex, encoded as it is sent to the exchange.
    pub file: String,
    /// Hash of that file, so the genesis file names one list only.
    pub hash: B256,
    /// The EIP-712 domain the messages were signed for.
    pub chain_id: u64,
    pub contract: Address,
}

impl Referrals {
    /// The referrals of the list whose signature holds, in the order of the
    /// list, and the number of lines that were refused: not a `SetReferrer`
    /// message, or not signed by its account for this domain. The deadline
    /// of a message is not looked at: it was for the place it was signed
    /// for.
    pub fn signed(&self, list: &[u8]) -> anyhow::Result<(Vec<(Address, Address)>, usize)> {
        let domain = eip712::domain(self.chain_id, self.contract);
        let text = std::str::from_utf8(list).context("the referral list is not text")?;
        let mut taken = Vec::new();
        let mut refused = 0_usize;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match referral(&domain, line) {
                Some(pair) => taken.push(pair),
                None => refused = refused.saturating_add(1),
            }
        }
        Ok((taken, refused))
    }
}

/// The account and its referrer of one line of a referral list, when the
/// line is a `SetReferrer` message its account signed.
fn referral(domain: &Eip712Domain, line: &str) -> Option<(Address, Address)> {
    let bytes = hex::decode(line).ok()?;
    let signed: SignedAction = batch::decode(&bytes).ok()?;
    let Action::SetReferrer(request) = &signed.action else {
        return None;
    };
    let account = auth::verify(domain, &signed).ok()?;
    Some((account, request.referrer))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Genesis {
    pub chain_id: u64,
    /// The Vault contract: the EIP-712 domain of user messages.
    pub vault: Address,
    /// The contract that receives batch headers.
    pub inbox: Address,
    pub settlement_token: u16,
    pub tokens: Vec<Token>,
    pub markets: Vec<Market>,
    pub oracle: Option<Oracle>,
    /// The other L1 contracts and how L1 is read. Without it the node
    /// follows no L1 and seals no batch.
    pub l1: Option<L1>,
    #[serde(default)]
    pub fees: Fees,
    pub referrals: Option<Referrals>,
    /// Account and referrer of every referral of the list that holds, set
    /// when the file is read; and the number of lines refused.
    #[serde(skip)]
    pub referred: Vec<(Address, Address)>,
    #[serde(skip)]
    pub referrals_refused: usize,
    /// Hash of the file, set when it is read.
    #[serde(skip)]
    pub hash: B256,
}

impl Genesis {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let mut genesis: Self =
            serde_json::from_slice(&bytes).context("parsing the genesis file")?;
        genesis.hash = keccak256(&bytes);
        genesis.check()?;
        if let Some(referrals) = &genesis.referrals {
            let at = path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&referrals.file);
            let list = std::fs::read(&at).with_context(|| format!("reading {}", at.display()))?;
            ensure!(
                keccak256(&list) == referrals.hash,
                "{} is not the referral list the genesis file names",
                at.display()
            );
            let (taken, refused) = referrals.signed(&list)?;
            genesis.referred = taken;
            genesis.referrals_refused = refused;
        }
        Ok(genesis)
    }

    fn check(&self) -> anyhow::Result<()> {
        if !self
            .tokens
            .iter()
            .any(|token| token.id == self.settlement_token)
        {
            bail!("the settlement token is not among the tokens");
        }
        if let Some(oracle) = &self.oracle {
            oracle.check()?;
        }
        if let Err(what) = self.fees.rules().check() {
            bail!("the fees cannot be run: {what}");
        }
        let mut ids = std::collections::BTreeSet::new();
        for market in &self.markets {
            if !ids.insert(market.id) {
                bail!("market {} is listed twice", market.id);
            }
            if let Err(what) = market.spec().check() {
                bail!("market {} cannot be run: {what}", market.id);
            }
            if let Some(spot) = &market.spot
                && (spot.base == self.settlement_token
                    || !self.tokens.iter().any(|token| token.id == spot.base))
            {
                bail!(
                    "spot market {} trades a token that is not listed, or the settlement token itself",
                    market.id
                );
            }
        }
        let mut ids = std::collections::BTreeSet::new();
        for token in &self.tokens {
            if !ids.insert(token.id) || token.margin_bps > 10_000 {
                bail!(
                    "token {} is listed twice or counts for more than its balance",
                    token.id
                );
            }
        }
        Ok(())
    }

    /// What the engine is configured with.
    pub fn config(&self) -> Config {
        let params = Params {
            settlement_token: self.settlement_token,
            fees: self.fees.rules(),
            ..Params::default()
        };
        let markets = self
            .markets
            .iter()
            .map(|market| (market.id, market.spec()))
            .collect();
        let tokens = self
            .tokens
            .iter()
            .map(|token| TokenSpec {
                id: token.id,
                address: token.address,
                margin_bps: token.margin_bps,
            })
            .collect();
        Config {
            params,
            markets,
            tokens,
        }
    }

    pub fn homes(&self) -> BTreeMap<MarketId, ShardId> {
        self.markets
            .iter()
            .map(|market| (market.id, market.shard))
            .collect()
    }

    pub fn shards(&self) -> Vec<ShardId> {
        let mut shards: Vec<ShardId> = self.markets.iter().map(|market| market.shard).collect();
        shards.sort_unstable();
        shards.dedup();
        if shards.is_empty() {
            shards.push(0);
        }
        shards
    }

    /// What a client needs to know about the network.
    pub fn info(&self, dev: bool) -> serde_json::Value {
        let markets: Vec<serde_json::Value> = self
            .markets
            .iter()
            .map(|m| {
                serde_json::json!({
                    "id": m.id,
                    "name": m.name,
                    "shard": m.shard,
                    "unit": m.unit.to_string(),
                    "minQty": m.min_qty.to_string(),
                    "maxQty": m.max_qty.to_string(),
                    "minNotional": m.min_notional.to_string(),
                    "bandBps": m.band_bps,
                    "initialMarginBps": m.initial_margin_bps,
                    "tiers": m.tiers.iter().map(|tier| serde_json::json!({
                        "above": tier.above.to_string(),
                        "initialMarginBps": tier.initial_margin_bps,
                    })).collect::<Vec<_>>(),
                    "maintenanceMarginBps": m.maintenance_margin_bps,
                    "takerFeePpm": m.taker_fee_ppm,
                    "makerFeePpm": m.maker_fee_ppm,
                    "spot": m.spot.as_ref().map(|spot| serde_json::json!({
                        "baseToken": spot.base,
                        "lot": spot.lot.to_string(),
                    })),
                    "tickExponent": m.feed.as_ref().map(|feed| feed.tick_exponent),
                    "devPrice": m.dev_price.map(|price| price.to_string()),
                })
            })
            .collect();
        let tokens: Vec<serde_json::Value> = self
            .tokens
            .iter()
            .map(|t| serde_json::json!({ "id": t.id, "symbol": t.symbol, "address": t.address }))
            .collect();
        serde_json::json!({
            "chainId": self.chain_id,
            "vault": self.vault,
            "settlementToken": self.settlement_token,
            "dev": dev,
            "tokens": tokens,
            "markets": markets,
            "fees": {
                "tiers": self.fees.tiers.iter().map(|tier| serde_json::json!({
                    "volume": tier.volume.to_string(),
                    "discountBps": tier.discount_bps,
                })).collect::<Vec<_>>(),
                "referralBps": self.fees.referral_bps,
                "makerRebateSharePpm": self.fees.maker_rebate_share_ppm,
                "makerRebatePpm": self.fees.maker_rebate_ppm,
                "ordersPerFill": self.fees.orders_per_fill,
                "freeOrders": self.fees.free_orders,
                "spamFee": self.fees.spam_fee.to_string(),
            },
        })
    }

    pub fn feeds(&self) -> Vec<(MarketId, Feed)> {
        self.markets
            .iter()
            .filter_map(|m| m.feed.clone().map(|feed| (m.id, feed)))
            .collect()
    }

    pub fn dev_prices(&self) -> BTreeMap<MarketId, u64> {
        self.markets
            .iter()
            .filter_map(|m| m.dev_price.map(|price| (m.id, price)))
            .collect()
    }
}
