//! Margin of an account (architecture, A3).
//!
//! Open orders are counted at their worst case for each market: all buys
//! filled, or all sells filled, whichever leaves the larger position. An
//! account quoting both sides is not charged twice, and a shard can match
//! without looking at balances, because the margin for everything it may
//! fill is already held.
//!
//! Positions and orders are valued at the mark price (`perp`). Initial
//! margin follows the tiers of the market; maintenance margin is one rate
//! of the value of the positions.
//!
//! What the open spot orders of the account hold (`spot`) is not margin:
//! a balance counts without it, as if the orders had already been filled
//! and had brought nothing in.

use alloc::collections::BTreeMap;

use gothamdex_types::batch::MarketId;

use crate::account::{Account, Accounts};
use crate::fault::Fault;
use crate::market::{Config, Prices, TokenId};
use crate::num::{self, Amount, Price, Qty, Rounding, Signed, Size};
use crate::perp::MarketState;
use crate::spot;

/// Where an account stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Margin {
    /// Balances that count as margin, plus profit and less loss of open
    /// positions at the mark prices, less the funding they owe.
    pub equity: Signed,
    /// Initial margin for positions and open orders.
    pub required: Amount,
    /// Margin the positions need to stay open.
    pub maintenance: Amount,
}

impl Margin {
    /// What the account can still commit or withdraw; negative when it is
    /// short.
    pub fn free(&self) -> Result<Signed, Fault> {
        Ok(num::ssub(self.equity, num::signed(self.required)?)?)
    }

    /// Whether the positions may stay open.
    pub fn is_safe(&self) -> Result<bool, Fault> {
        Ok(self.equity >= num::signed(self.maintenance)?)
    }
}

/// The state of every market, by its id.
pub type States = BTreeMap<MarketId, MarketState>;

#[derive(Default)]
struct Exposure {
    size: i128,
    buys: i128,
    sells: i128,
}

/// Value of `size` lots at `price`, negative for a short position.
pub fn value(size: Size, price: Price, unit: u64) -> Result<Signed, Fault> {
    let value = num::signed(num::notional(price, size.unsigned_abs(), unit)?)?;
    if size < 0 {
        Ok(value.checked_neg().ok_or(Fault::Overflow)?)
    } else {
        Ok(value)
    }
}

/// Margin of an account at the given mark prices. `None` when a market the
/// account is in has no price.
///
/// What its open spot orders hold does not count: this is the margin every
/// order and every withdrawal is admitted by.
pub fn assess(
    account: &Account,
    config: &Config,
    marks: &Prices,
    states: &States,
) -> Result<Option<Margin>, Fault> {
    let held = spot::held(account, config)?;
    assess_with(account, config, marks, states, &held)
}

/// The margin the account has once its open spot orders are cancelled:
/// what they hold counts again. An account that is short by [`assess`] and
/// not by this is short only of what its own orders hold.
pub fn assess_released(
    account: &Account,
    config: &Config,
    marks: &Prices,
    states: &States,
) -> Result<Option<Margin>, Fault> {
    assess_with(account, config, marks, states, &BTreeMap::new())
}

fn assess_with(
    account: &Account,
    config: &Config,
    marks: &Prices,
    states: &States,
    held: &BTreeMap<TokenId, Amount>,
) -> Result<Option<Margin>, Fault> {
    let mut equity: Signed = 0;
    for (token, balance) in &account.balances {
        let spec = config
            .token(*token)
            .ok_or(Fault::Corrupt("balance in an unlisted token"))?;
        let held = held.get(token).copied().unwrap_or(0);
        let counted = if *balance > 0 {
            let balance = num::unsigned(*balance)?;
            if balance >= held {
                num::signed(num::bps(
                    num::sub(balance, held)?,
                    spec.margin_bps,
                    Rounding::Down,
                )?)?
            } else {
                // Losses took part of what the orders hold: once they fill,
                // the balance is that far below zero.
                num::signed(num::sub(held, balance)?)?
                    .checked_neg()
                    .ok_or(Fault::Overflow)?
            }
        } else {
            num::ssub(*balance, num::signed(held)?)?
        };
        equity = num::sadd(equity, counted)?;
    }

    let mut markets: BTreeMap<MarketId, Exposure> = BTreeMap::new();
    for position in &account.positions {
        markets.entry(position.market).or_default().size = i128::from(position.size);
    }
    let mut required: Amount = 0;
    for order in &account.orders {
        // A spot order is paid for in full from what it holds.
        if config
            .market(order.market)
            .is_some_and(|spec| spec.spot.is_some())
        {
            continue;
        }
        let exposure = markets.entry(order.market).or_default();
        let side = if order.is_buy {
            &mut exposure.buys
        } else {
            &mut exposure.sells
        };
        *side = num::sadd(*side, i128::from(order.qty))?;

        // An order priced through the mark loses the difference the moment
        // it fills: hold that too.
        let (Some(spec), Some(mark)) = (config.market(order.market), marks.get(&order.market))
        else {
            return Ok(None);
        };
        let through = if order.is_buy {
            order.price.saturating_sub(*mark)
        } else {
            mark.saturating_sub(order.price)
        };
        required = num::add(required, num::notional(through, order.qty, spec.unit)?)?;
    }

    let mut maintenance: Amount = 0;
    for (market, exposure) in &markets {
        let (Some(spec), Some(mark)) = (config.market(*market), marks.get(market)) else {
            return Ok(None);
        };
        if let Some(position) = account.position(*market) {
            let worth = value(position.size, *mark, spec.unit)?;
            equity = num::sadd(equity, num::ssub(worth, position.cost)?)?;
            if let Some(state) = states.get(market) {
                let due = position.funding_due(state.sums())?;
                equity = num::ssub(equity, due)?;
            }
            maintenance = num::add(
                maintenance,
                spec.maintenance_margin(num::notional(
                    *mark,
                    position.size.unsigned_abs(),
                    spec.unit,
                )?)?,
            )?;
        }
        let long = num::sadd(exposure.size, exposure.buys)?;
        let short = num::ssub(exposure.size, exposure.sells)?;
        let worst = long.unsigned_abs().max(short.unsigned_abs());
        let worst = Qty::try_from(worst).map_err(|_| Fault::Overflow)?;
        let exposed = num::notional(*mark, worst, spec.unit)?;
        required = num::add(required, spec.initial_margin(exposed)?)?;
    }
    Ok(Some(Margin {
        equity,
        required,
        maintenance,
    }))
}

/// What the exchange owes in each token, as the escape hatch would pay it:
/// for the settlement token, the balance of each account with the profit
/// and loss of its positions at the reference prices, where that is above
/// zero; for every other token, each balance above zero. Tokens that sum to
/// zero are left out. Funding a position owes is taken off, as the escape
/// hatch takes it off.
///
/// Walks every account. Fine while a batch is sealed once per L1 block;
/// kept as a running sum if that becomes too slow.
pub fn liabilities(
    accounts: &Accounts,
    config: &Config,
    prices: &Prices,
    states: &States,
) -> Result<BTreeMap<TokenId, Amount>, Fault> {
    let settlement = config.params.settlement_token;
    let mut owed: BTreeMap<TokenId, Amount> = BTreeMap::new();
    for account in accounts.iter() {
        let mut settled: Signed = 0;
        for (token, balance) in &account.balances {
            if *token == settlement {
                settled = *balance;
            } else if *balance > 0 {
                let sum = owed.entry(*token).or_insert(0);
                *sum = num::add(*sum, num::unsigned(*balance)?)?;
            }
        }
        for position in &account.positions {
            let (Some(spec), Some(reference)) =
                (config.market(position.market), prices.get(&position.market))
            else {
                return Err(Fault::Corrupt("position in a market without a price"));
            };
            let worth = value(position.size, *reference, spec.unit)?;
            settled = num::sadd(settled, num::ssub(worth, position.cost)?)?;
            if let Some(state) = states.get(&position.market) {
                let due = position.funding_due(state.sums())?;
                settled = num::ssub(settled, due)?;
            }
        }
        if settled > 0 {
            let sum = owed.entry(settlement).or_insert(0);
            *sum = num::add(*sum, num::unsigned(settled)?)?;
        }
    }
    owed.retain(|_, sum| *sum > 0);
    Ok(owed)
}
