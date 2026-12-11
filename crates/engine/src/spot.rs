//! Spot markets (architecture, "Mở rộng: giao dịch spot").
//!
//! A spot market trades a token against the settlement token. Nothing is
//! lent: an order is taken only when the account holds all of what it
//! spends, and a fill moves balances, not a position. There is no funding,
//! no mark price and no liquidation.
//!
//! What open orders spend is held, but not set aside: it stays in the
//! balance, and every rule that lets a balance leave an account (another
//! order, a withdrawal, the margin of perp positions) counts the balance
//! without it.
//!
//! - A buy holds the value of the order at its limit price, and the taker
//!   fee on it, in the settlement token. The fee is held lot by lot, each
//!   rounded up, so that no way of filling the order in parts can cost
//!   more than was held.
//! - A sell holds the lots it offers, in the base token. Its fee comes out
//!   of what it is paid.

use alloc::collections::BTreeMap;

use crate::account::Account;
use crate::fault::Fault;
use crate::market::{Config, MarketSpec, Spot, TokenId};
use crate::num::{self, Amount, Price, Qty, Rounding};

const PPM: Amount = 1_000_000;

/// Smallest units of the base token in `qty` lots.
pub fn base_amount(spot: &Spot, qty: Qty) -> Result<Amount, Fault> {
    Amount::from(qty)
        .checked_mul(Amount::from(spot.lot))
        .ok_or(Fault::Overflow)
}

/// What a buy of `qty` lots at `price` holds of the settlement token.
pub fn buy_hold(spec: &MarketSpec, price: Price, qty: Qty) -> Result<Amount, Fault> {
    let value = num::notional(price, qty, spec.unit)?;
    let fee_per_lot = num::mul_div(
        num::notional(price, 1, spec.unit)?,
        Amount::from(spec.taker_fee_ppm),
        PPM,
        Rounding::Up,
    )?;
    let fees = fee_per_lot
        .checked_mul(Amount::from(qty))
        .ok_or(Fault::Overflow)?;
    Ok(num::add(value, fees)?)
}

/// What the open spot orders of an account hold of each token.
pub fn held(account: &Account, config: &Config) -> Result<BTreeMap<TokenId, Amount>, Fault> {
    let mut held: BTreeMap<TokenId, Amount> = BTreeMap::new();
    for order in &account.orders {
        let Some(spec) = config.market(order.market) else {
            continue;
        };
        let Some(spot) = &spec.spot else {
            continue;
        };
        let (token, amount) = if order.is_buy {
            (
                config.params.settlement_token,
                buy_hold(spec, order.price, order.qty)?,
            )
        } else {
            (spot.base, base_amount(spot, order.qty)?)
        };
        let sum = held.entry(token).or_insert(0);
        *sum = num::add(*sum, amount)?;
    }
    Ok(held)
}

/// What the open spot orders of an account hold of one token.
pub fn held_of(account: &Account, config: &Config, token: TokenId) -> Result<Amount, Fault> {
    Ok(held(account, config)?.get(&token).copied().unwrap_or(0))
}

/// Whether the account holds what its open spot orders spend of `token`.
pub fn covers(account: &Account, config: &Config, token: TokenId) -> Result<bool, Fault> {
    let held = held_of(account, config, token)?;
    if held == 0 {
        return Ok(true);
    }
    let balance = account.balance(token);
    Ok(balance >= 0 && num::unsigned(balance)? >= held)
}
