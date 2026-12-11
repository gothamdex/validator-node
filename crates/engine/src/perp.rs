//! Prices and funding of a perp market (architecture, "Cơ chế perp").
//!
//! Three prices are in use. The **oracle** price comes with the round and
//! is what the batch commits to: funding is paid on it, and the escape
//! hatch values positions at it. The **mark** price is what margin, profit
//! and loss and liquidation are judged at:
//!
//! ```text
//! mark = median(oracle + average of (mid − oracle),
//!               median(best bid, best ask, last trade),
//!               oracle)                         kept within oracle ± band
//! ```
//!
//! The average is exponential over `Params::mark_ema_ms`, and the band is
//! `MarketSpec::mark_band_bps`: whoever moves the book moves the mark by no
//! more than the band. A book without both sides, or a market without a
//! trade, leaves the mark at the oracle price.
//!
//! **Funding** is paid between longs and shorts once per period. Its rate
//! follows the premium of the book over the oracle price, sampled every
//! round at the impact prices:
//!
//! ```text
//! premium = (impact mid − oracle) ÷ oracle
//! F       = average(premium) + clamp(interest − average(premium), ±clamp)
//! rate    = F ÷ periods, at most ±cap                          per period
//! ```
//!
//! A payment moves two running sums, one for longs and one for shorts, of
//! what a lot has paid since the market opened. A position pays the
//! difference to the sum it last paid at, when it is next touched: nothing
//! walks the accounts.

use alloc::vec::Vec;

use borsh::{BorshDeserialize, BorshSerialize};

use crate::market::{MarketSpec, Params};
use crate::num::{self, Amount, Overflow, Price, Qty, Rounding, Signed};

/// The average premium of the mark price is kept in ticks times this.
pub const PREMIUM_SCALE: Signed = 1_000_000;
/// The funding sums are kept in the settlement token times this.
pub const FUNDING_SCALE: Signed = 1_000_000_000;
const PPM: Signed = 1_000_000;

/// What the settlement keeps for one market besides its prices.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MarketState {
    /// Best prices of the book after its last settled micro-batch; zero
    /// when the side is empty.
    pub bid: Price,
    pub ask: Price,
    /// Price of the last trade; zero before the first.
    pub last: Price,
    /// Average prices an order of the impact notional would get; zero when
    /// the book holds less.
    pub impact_bid: Price,
    pub impact_ask: Price,
    /// Average of `mid − oracle`, in ticks times [`PREMIUM_SCALE`].
    pub premium_ema: Signed,
    /// Time of the round that last moved the average; zero before the
    /// first.
    pub marked_ms: u64,
    /// Lots held long, which is also the lots held short.
    pub open_interest: u128,
    /// Funding premium of the running period: the sum of the samples, in
    /// millionths, and how many there are.
    pub premium_sum: Signed,
    pub premium_samples: u64,
    /// Time of the last funding payment; of the first round before any.
    pub funded_ms: u64,
    /// What one lot held long has paid since the market opened, and what
    /// one lot held short has received, in the settlement token times
    /// [`FUNDING_SCALE`]. A position of `size` lots owes
    /// `size × (sum of its side − sum it last paid at)`, with the sign of
    /// `size`.
    pub funding_long: Signed,
    pub funding_short: Signed,
    /// Oracle price of the round before, and the average of how far the
    /// price moved from one round to the next, in millionths of it.
    pub oracle_before: Price,
    pub volatility: u64,
    /// The orders the LP vault has in the market, as they were placed.
    pub grid: Vec<GridOrder>,
}

/// One order of the LP vault's grid.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct GridOrder {
    pub nonce: u64,
    pub is_buy: bool,
    pub price: Price,
    pub qty: Qty,
}

/// The two funding sums of a market.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sums {
    pub long: Signed,
    pub short: Signed,
}

impl Sums {
    /// The sum a position of `size` lots pays at.
    pub const fn of(&self, size: i64) -> Signed {
        if size > 0 { self.long } else { self.short }
    }
}

impl MarketState {
    pub const fn sums(&self) -> Sums {
        Sums {
            long: self.funding_long,
            short: self.funding_short,
        }
    }
}

/// Moves the average premium to `now_ms` and returns the mark price.
pub fn mark(
    state: &mut MarketState,
    spec: &MarketSpec,
    oracle: Price,
    now_ms: u64,
    params: &Params,
) -> Result<Price, Overflow> {
    let oracle_scaled = num::smul(Signed::from(oracle), PREMIUM_SCALE)?;
    let sample = if state.bid > 0 && state.ask > 0 {
        let twice_mid = num::sadd(Signed::from(state.bid), Signed::from(state.ask))?;
        num::ssub(
            num::sdiv(num::smul(twice_mid, PREMIUM_SCALE)?, 2)?,
            oracle_scaled,
        )?
    } else {
        0
    };
    let span = u64::from(params.mark_ema_ms.max(1));
    let since = if state.marked_ms == 0 {
        0
    } else {
        now_ms.saturating_sub(state.marked_ms)
    };
    let passed = since.min(span);

    // How far the oracle price moved since the round before, averaged the
    // same way.
    if state.oracle_before > 0 {
        let moved = num::mul_div(
            Amount::from(oracle.abs_diff(state.oracle_before)),
            1_000_000,
            Amount::from(state.oracle_before),
            Rounding::Down,
        )?;
        let moved = Signed::from(u64::try_from(moved).unwrap_or(u64::MAX));
        let vol_span = u64::from(params.vol_ema_ms.max(1));
        let step = num::sdiv(
            num::smul(
                num::ssub(moved, Signed::from(state.volatility))?,
                Signed::from(since.min(vol_span)),
            )?,
            Signed::from(vol_span),
        )?;
        let next = num::sadd(Signed::from(state.volatility), step)?;
        state.volatility = u64::try_from(next.max(0)).unwrap_or(u64::MAX);
    }
    state.oracle_before = oracle;

    let step = num::sdiv(
        num::smul(num::ssub(sample, state.premium_ema)?, Signed::from(passed))?,
        Signed::from(span),
    )?;
    state.premium_ema = num::sadd(state.premium_ema, step)?;
    state.marked_ms = now_ms;

    let book = num::sadd(
        Signed::from(oracle),
        num::sdiv(state.premium_ema, PREMIUM_SCALE)?,
    )?;
    let book = Price::try_from(book.max(1)).unwrap_or(Price::MAX);
    let traded = if state.bid > 0 && state.ask > 0 && state.last > 0 {
        num::median(state.bid, state.ask, state.last)
    } else {
        oracle
    };
    let middle = num::median(book, traded, oracle);

    let band = num::bps(Amount::from(oracle), spec.mark_band_bps, Rounding::Down)?;
    let band = Price::try_from(band).map_err(|_| Overflow)?;
    let low = oracle.saturating_sub(band).max(1);
    let high = oracle.saturating_add(band);
    Ok(middle.clamp(low, high))
}

/// Takes one sample of the funding premium and, when a period has passed
/// since the last payment, moves the funding sums of the market.
pub fn fund(
    state: &mut MarketState,
    spec: &MarketSpec,
    params: &Params,
    oracle: Price,
    now_ms: u64,
) -> Result<(), Overflow> {
    if oracle == 0 {
        return Ok(());
    }
    if state.funded_ms == 0 {
        state.funded_ms = now_ms;
    }
    let sample = if state.impact_bid > 0 && state.impact_ask > 0 {
        let twice_mid = num::sadd(
            Signed::from(state.impact_bid),
            Signed::from(state.impact_ask),
        )?;
        let twice_oracle = num::smul(Signed::from(oracle), 2)?;
        num::sdiv(
            num::smul(num::ssub(twice_mid, twice_oracle)?, PPM)?,
            twice_oracle,
        )?
    } else {
        0
    };
    state.premium_sum = num::sadd(state.premium_sum, sample)?;
    state.premium_samples = state.premium_samples.checked_add(1).ok_or(Overflow)?;
    if now_ms.saturating_sub(state.funded_ms) < u64::from(params.funding_period_ms) {
        return Ok(());
    }

    let average = num::sdiv(state.premium_sum, Signed::from(state.premium_samples))?;
    let interest = Signed::from(params.funding_interest_ppm);
    let clamp = Signed::from(params.funding_clamp_ppm);
    let over_span = num::sadd(
        average,
        num::ssub(interest, average)?
            .max(clamp.checked_neg().ok_or(Overflow)?)
            .min(clamp),
    )?;
    let cap = Signed::from(params.funding_cap_ppm);
    let rate = num::sdiv(over_span, Signed::from(params.funding_periods.max(1)))?
        .max(cap.checked_neg().ok_or(Overflow)?)
        .min(cap);
    // What one lot is worth at the oracle price, times the rate.
    let lot = num::smul(Signed::from(oracle), Signed::from(spec.unit))?;
    let paid = num::sdiv(num::smul(num::smul(lot, rate)?, FUNDING_SCALE)?, PPM)?;
    state.funding_long = num::sadd(state.funding_long, paid)?;
    state.funding_short = num::sadd(state.funding_short, paid)?;
    state.premium_sum = 0;
    state.premium_samples = 0;
    state.funded_ms = now_ms;
    Ok(())
}

/// Spreads a loss nobody is left to pay over every position of the market:
/// each lot, long or short, pays the same. Returns what could not be
/// spread because the market has no position.
pub fn socialize(state: &mut MarketState, loss: Amount) -> Result<Amount, Overflow> {
    // Every lot is counted once long and once short.
    let lots = state.open_interest.checked_mul(2).ok_or(Overflow)?;
    if lots == 0 || loss == 0 {
        return Ok(loss);
    }
    let scaled = num::smul(num::signed(loss)?, FUNDING_SCALE)?;
    let each = num::sdiv_up(scaled, num::signed(lots)?)?;
    state.funding_long = num::sadd(state.funding_long, each)?;
    state.funding_short = num::ssub(state.funding_short, each)?;
    Ok(0)
}
