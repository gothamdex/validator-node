//! What the engine is told about markets and tokens, and the limits it
//! enforces. All of it comes from the on-chain registries and from parameters
//! the DAO sets; the engine reads it and never changes it.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use alloy_primitives::Address;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::batch::MarketId;

use crate::num::{self, Amount, BPS, Overflow, Price, Qty, Rounding};

/// Index of a token in the token registry. Ids are only ever added.
pub type TokenId = u16;

/// Whether a market takes orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum MarketStatus {
    /// Orders and cancels.
    Open = 0,
    /// Cancels and reduce-only orders: the market is being wound down.
    ReduceOnly = 1,
    /// Cancels only.
    Halted = 2,
    /// Closed for good: every position was paid out at one price.
    Settled = 3,
}

impl MarketStatus {
    /// Whether a market in this state may be put in `next`. A settled
    /// market stays settled.
    pub fn may_become(self, next: Self) -> bool {
        self != Self::Settled && self != next
    }
}

/// Where the reference price of a market comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum OracleType {
    /// A Pyth feed. The only kind this version runs.
    Pyth = 0,
    /// The average price of another market of the exchange.
    Twap = 1,
    /// Prices signed by whoever listed the market.
    Deployer = 2,
}

/// How the positions of a market are margined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum MarginMode {
    /// One margin for all the positions of an account.
    Cross = 0,
    /// A margin of its own for each position. Not in this version.
    Isolated = 1,
}

/// A higher initial margin for the part of an exposure above a value.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Tier {
    /// In the smallest unit of the settlement token.
    pub above: Amount,
    pub initial_margin_bps: u32,
}

/// How the LP vault quotes a market (architecture, "Lưới tham số hoá").
/// With no levels the vault stays out of the market: it places no order
/// there and takes no position over.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Grid {
    /// Orders on each side.
    pub levels: u32,
    /// Distance of the first level from the middle, in basis points.
    pub spread_bps: u32,
    /// Each level is this many hundredths as far as the one before: 300
    /// for three times.
    pub ratio_pct: u32,
    /// Share of the vault's capital for the market that each level
    /// quotes, in basis points. All levels of a side together quote at
    /// most the whole capital.
    pub weight_bps: u32,
    /// The vault's capital for the market, in basis points of its equity:
    /// the most a position of the vault here should be worth.
    pub cap_bps: u32,
    /// How far the middle moves against the vault's position when that
    /// is at the cap, in basis points.
    pub skew_bps: u32,
    /// How much the spread widens with the movement of the oracle price:
    /// hundredths of the spread added for each `vol_ref_ppm` of movement.
    pub vol_factor_pct: u32,
    pub vol_ref_ppm: u32,
}

/// What makes a market a spot market: the token it trades against the
/// settlement token (`spot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Spot {
    /// The token bought and sold.
    pub base: TokenId,
    /// Smallest units of the base token in one lot. At least 1.
    pub lot: u64,
}

/// One market. The meaning of an id never changes (`spec/eip712.md`).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MarketSpec {
    pub id: MarketId,
    pub status: MarketStatus,
    /// Value of one lot at one tick, in the smallest unit of the settlement
    /// token. At least 1, so every notional value is exact.
    pub unit: u64,
    /// Smallest order, in lots.
    pub min_qty: Qty,
    /// Largest order, in lots.
    pub max_qty: Qty,
    /// Smallest order value, against spam.
    pub min_notional: Amount,
    /// An order must be priced within this distance of the reference price,
    /// in basis points of it. Also bounds the price range a book holds.
    pub band_bps: u32,
    /// Initial margin, in basis points of the notional value: the inverse
    /// of the highest leverage of the market.
    pub initial_margin_bps: u32,
    /// Ascending by `above`, each with a rate above the one before: large
    /// exposures get less leverage. May be empty.
    pub tiers: Vec<Tier>,
    /// Margin below which the positions of an account are liquidated, in
    /// basis points of their value at the mark price.
    pub maintenance_margin_bps: u32,
    /// The mark price stays within this distance of the oracle price, in
    /// basis points of it.
    pub mark_band_bps: u32,
    /// Most lots that may be held long in the market; zero for no limit.
    pub open_interest_cap: u128,
    /// Value of the order whose average price in the book is the funding
    /// premium's sample.
    pub impact_notional: Amount,
    pub oracle: OracleType,
    pub margin_mode: MarginMode,
    pub grid: Grid,
    /// Fee of the side that arrives in the micro-batch, in millionths.
    pub taker_fee_ppm: u32,
    /// Fee of the side that was resting, in millionths.
    pub maker_fee_ppm: u32,
    /// Set for a spot market; a perp market has none. A spot market has no
    /// positions: what the fields above say of margin, open interest and
    /// the LP vault does not apply to it.
    pub spot: Option<Spot>,
}

impl MarketSpec {
    /// Initial margin for an exposure worth `notional`: every part of it at
    /// the rate of the tier it falls in, so the margin has no step at a
    /// threshold.
    pub fn initial_margin(&self, notional: Amount) -> Result<Amount, Overflow> {
        let mut required: Amount = 0;
        let mut from: Amount = 0;
        let mut rate = self.initial_margin_bps;
        for tier in &self.tiers {
            if notional <= tier.above {
                break;
            }
            let part = tier.above.saturating_sub(from);
            required = num::add(required, num::bps(part, rate, Rounding::Up)?)?;
            from = from.max(tier.above);
            rate = tier.initial_margin_bps;
        }
        let part = notional.saturating_sub(from);
        num::add(required, num::bps(part, rate, Rounding::Up)?)
    }

    /// Margin a position worth `notional` needs to stay open.
    pub fn maintenance_margin(&self, notional: Amount) -> Result<Amount, Overflow> {
        num::bps(notional, self.maintenance_margin_bps, Rounding::Up)
    }

    /// Whether the engine can run the market as described; the text names
    /// what is wrong. The registry on L1 keeps tighter limits; these are
    /// the ones the arithmetic of the engine relies on.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.unit == 0 {
            return Err("unit of zero");
        }
        if self.min_qty == 0 || self.max_qty < self.min_qty {
            return Err("order sizes");
        }
        if self.band_bps == 0 || self.band_bps > BPS {
            return Err("price band");
        }
        if self.mark_band_bps == 0 || self.mark_band_bps > BPS {
            return Err("mark band");
        }
        if self.initial_margin_bps == 0 || self.initial_margin_bps > BPS {
            return Err("initial margin");
        }
        if self.maintenance_margin_bps == 0
            || self.maintenance_margin_bps >= self.initial_margin_bps
        {
            return Err("maintenance margin");
        }
        let mut above: Amount = 0;
        let mut rate = self.initial_margin_bps;
        for tier in &self.tiers {
            if tier.above <= above || tier.initial_margin_bps <= rate {
                return Err("tiers not ascending");
            }
            if tier.initial_margin_bps > BPS {
                return Err("tier above the whole value");
            }
            above = tier.above;
            rate = tier.initial_margin_bps;
        }
        if self.maker_fee_ppm > self.taker_fee_ppm || self.taker_fee_ppm > 1_000_000 {
            return Err("fees");
        }
        if self.impact_notional == 0 {
            return Err("impact notional of zero");
        }
        let grid = &self.grid;
        if grid.levels > 0
            && (grid.levels > 8
                || grid.spread_bps == 0
                || grid.ratio_pct < 100
                || grid.levels.saturating_mul(grid.weight_bps) > BPS
                || grid.cap_bps > BPS
                || grid.skew_bps >= BPS)
        {
            return Err("vault grid");
        }
        if let Some(spot) = &self.spot {
            if spot.lot == 0 {
                return Err("lot of zero");
            }
            if grid.levels > 0 {
                return Err("vault grid in a spot market");
            }
        }
        if self.oracle != OracleType::Pyth {
            return Err("oracle type not in this version");
        }
        if self.margin_mode != MarginMode::Cross {
            return Err("margin mode not in this version");
        }
        Ok(())
    }
}

/// One token an account can hold.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct TokenSpec {
    pub id: TokenId,
    pub address: Address,
    /// Share of a balance that counts as margin, in basis points. In this
    /// version only USD stablecoins with 6 decimals are listed, valued at
    /// one USD: 10 000 counts the whole balance, 0 none of it.
    pub margin_bps: u32,
}

/// Lower fees for an account that traded at least `volume` in the last 14
/// days (`settlement::fees`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct FeeTier {
    /// In the smallest unit of the settlement token; a spot trade counts
    /// twice.
    pub volume: Amount,
    /// Taken off the fees the account pays, in basis points of them. At
    /// most [`MAX_FEE_DISCOUNT_BPS`].
    pub discount_bps: u32,
}

/// The most a fee tier takes off a fee.
pub const MAX_FEE_DISCOUNT_BPS: u32 = 4_000;
/// The most of a taker fee that goes to a referral.
pub const MAX_REFERRAL_BPS: u32 = 2_000;
/// The most of the net fees that goes to the buyers of the private sale.
pub const MAX_PRIVATE_SALE_BPS: u32 = 1_000;
/// The most of the fees the LP vault or the validators may be given.
pub const MAX_SHARE_BPS: u32 = 4_000;

/// Who pays which fee and where the fees go (`settlement::fees`).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct FeeRules {
    /// Ascending by `volume`, each with a higher discount. May be empty.
    pub tiers: Vec<FeeTier>,
    /// Share of the taker fee of a referred account that goes back to it
    /// and to whoever referred it, in basis points.
    pub referral_bps: u32,
    /// An account whose maker volume of the last 14 days is at least this
    /// share of all maker volume, in millionths, gets the maker rebate. Zero
    /// for no rebate at all.
    pub maker_rebate_share_ppm: u32,
    /// What such an account is paid on a perp trade it made, in millionths
    /// of its value, out of the fees of the same micro-batch. It pays no
    /// maker fee, in a spot market either.
    pub maker_rebate_ppm: u32,
    /// Share of the net fees for the buyers of the private sale, in basis
    /// points, until they were paid `private_sale_cap` in all.
    pub private_sale_bps: u32,
    pub private_sale_cap: Amount,
    /// Share of the net fees for the DAO fund, in basis points.
    pub dao_bps: u32,
    /// Share for the LP vault of what is left after the two above, in
    /// basis points: in the first 90 days after `mainnet_ms`, in the next
    /// 90, and after that.
    pub lp_bps_first: u32,
    pub lp_bps_second: u32,
    pub lp_bps_after: u32,
    /// Share of the net fees for the validators, in basis points: until
    /// `tge_ms`, and after it.
    pub validators_bps: u32,
    pub validators_bps_after_tge: u32,
    /// When the schedule of the LP vault starts, in Unix milliseconds; zero
    /// before it is known, which counts as its first day.
    pub mainnet_ms: u64,
    /// When the token is issued; zero before it is known.
    pub tge_ms: u64,
    /// An account may place this many orders in a day for each fill it had
    /// that day, and `free_orders` more; every order beyond that costs
    /// `spam_fee` of the settlement token. Zero for no limit.
    pub orders_per_fill: u32,
    pub free_orders: u32,
    pub spam_fee: Amount,
}

impl Default for FeeRules {
    fn default() -> Self {
        Self {
            tiers: Vec::new(),
            referral_bps: 1_500,
            maker_rebate_share_ppm: 5_000,
            maker_rebate_ppm: 50,
            private_sale_bps: 0,
            private_sale_cap: 0,
            dao_bps: 200,
            lp_bps_first: 4_000,
            lp_bps_second: 2_500,
            lp_bps_after: 1_000,
            validators_bps: 3_000,
            validators_bps_after_tge: 1_500,
            mainnet_ms: 0,
            tge_ms: 0,
            orders_per_fill: 0,
            free_orders: 0,
            spam_fee: 0,
        }
    }
}

impl FeeRules {
    /// Whether the rules stay within the limits no setting may pass; the
    /// text names what is wrong.
    pub fn check(&self) -> Result<(), &'static str> {
        let mut volume: Amount = 0;
        let mut discount = 0;
        for tier in &self.tiers {
            if tier.volume <= volume || tier.discount_bps <= discount {
                return Err("fee tiers not ascending");
            }
            if tier.discount_bps > MAX_FEE_DISCOUNT_BPS {
                return Err("fee tier takes off too much");
            }
            volume = tier.volume;
            discount = tier.discount_bps;
        }
        if self.referral_bps > MAX_REFERRAL_BPS {
            return Err("referral share");
        }
        if self.maker_rebate_share_ppm > 1_000_000 || self.maker_rebate_ppm > 1_000_000 {
            return Err("maker rebate");
        }
        if self.private_sale_bps > MAX_PRIVATE_SALE_BPS {
            return Err("private sale share");
        }
        let lp = self
            .lp_bps_first
            .max(self.lp_bps_second)
            .max(self.lp_bps_after);
        let validators = self.validators_bps.max(self.validators_bps_after_tge);
        if lp > MAX_SHARE_BPS || validators > MAX_SHARE_BPS || self.dao_bps > BPS {
            return Err("fee shares");
        }
        Ok(())
    }
}

/// Limits and rates that are the same for every account and market.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Params {
    /// Open orders an account may have.
    pub max_orders: u32,
    /// Markets an account may hold a position in.
    pub max_positions: u32,
    /// Token in which perp profit, loss and fees are paid.
    pub settlement_token: TokenId,
    /// Orders an account may place per round whatever its balance.
    pub orders_per_round_base: u32,
    /// One more order per round for each this much margin value.
    pub margin_per_order: Amount,
    /// Ceiling of orders per round.
    pub orders_per_round_max: u32,
    /// Rounds an order allowance can be saved up for.
    pub order_burst_rounds: u32,
    /// Rounds after which a micro-batch that was reserved and not settled is
    /// void (`spec/decisions/0003`, point 3a).
    pub max_age_rounds: u32,
    /// Prices a book holds on each side of its reference price.
    pub book_ticks: u32,
    /// Time over which the mark price averages the distance of the book
    /// from the oracle price, in milliseconds.
    pub mark_ema_ms: u32,
    /// Time between two funding payments, in milliseconds.
    pub funding_period_ms: u32,
    /// Payments the funding formula is stated over: eight, for a rate per
    /// eight hours paid every hour.
    pub funding_periods: u32,
    /// Interest part of the funding rate over that span, in millionths.
    pub funding_interest_ppm: u32,
    /// How far the interest part may move the rate from the premium, in
    /// millionths.
    pub funding_clamp_ppm: u32,
    /// Most a position pays or receives in one payment, in millionths of
    /// its value.
    pub funding_cap_ppm: u32,
    /// The account of the LP vault: no key signs for it, the engine acts
    /// for it.
    pub lp_vault: Address,
    /// Fee on what a liquidation order fills, in basis points of its
    /// value: half to the LP vault, half to the fees.
    pub liquidation_fee_bps: u32,
    /// How much further from the oracle price each liquidation order is
    /// priced than the one before, in basis points.
    pub liquidation_step_bps: u32,
    /// Liquidation orders tried in the book before the LP vault takes the
    /// positions.
    pub liquidation_attempts: u32,
    /// Time a request to leave the LP vault waits before it is paid, in
    /// milliseconds.
    pub lp_cooldown_ms: u64,
    /// Shares and assets the LP vault is counted to hold beyond the real
    /// ones, so that the first to deposit cannot set the value of a share.
    pub lp_virtual: Amount,
    /// Stops an account may have waiting.
    pub max_triggers: u32,
    /// Stops of one market that are turned into orders in one round.
    pub triggers_per_round: u32,
    /// Time over which the movement of an oracle price is averaged for
    /// the vault's spread, in milliseconds.
    pub vol_ema_ms: u32,
    /// A loss nobody is left to pay is spread over the market when it is
    /// below this share of the market's open interest, in millionths;
    /// above it, it falls on the opposite positions first.
    pub social_threshold_ppm: u32,
    pub fees: FeeRules,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            max_orders: 32,
            max_positions: 8,
            settlement_token: 0,
            orders_per_round_base: 4,
            margin_per_order: 100_000_000,
            orders_per_round_max: 200,
            order_burst_rounds: 10,
            max_age_rounds: 20,
            book_ticks: 4_096,
            mark_ema_ms: 150_000,
            funding_period_ms: 3_600_000,
            funding_periods: 8,
            funding_interest_ppm: 100,
            funding_clamp_ppm: 500,
            funding_cap_ppm: 5_000,
            lp_vault: Address::new(*b"GothamDEX LP vault\0\0"),
            liquidation_fee_bps: 100,
            liquidation_step_bps: 20,
            liquidation_attempts: 5,
            lp_cooldown_ms: 345_600_000,
            lp_virtual: 1_000_000,
            max_triggers: 16,
            triggers_per_round: 256,
            vol_ema_ms: 600_000,
            social_threshold_ppm: 100,
            fees: FeeRules::default(),
        }
    }
}

/// Everything the engine is configured with.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Config {
    pub params: Params,
    pub markets: BTreeMap<MarketId, MarketSpec>,
    pub tokens: Vec<TokenSpec>,
}

impl Config {
    pub fn market(&self, id: MarketId) -> Option<&MarketSpec> {
        self.markets.get(&id)
    }

    pub fn token(&self, id: TokenId) -> Option<&TokenSpec> {
        self.tokens.iter().find(|token| token.id == id)
    }

    pub fn token_by_address(&self, address: Address) -> Option<&TokenSpec> {
        self.tokens.iter().find(|token| token.address == address)
    }

    /// Whether the tokens of a market are ones the engine holds: for a spot
    /// market, a listed base token that is not the settlement token.
    pub fn has_tokens_of(&self, spec: &MarketSpec) -> bool {
        spec.spot.as_ref().is_none_or(|spot| {
            spot.base != self.params.settlement_token && self.token(spot.base).is_some()
        })
    }
}

/// Reference prices of a round, in ticks: the oracle price the round carries.
pub type Prices = BTreeMap<MarketId, Price>;
