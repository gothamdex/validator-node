//! Fixed-point quantities and the rounding rules.
//!
//! Everything is an integer. A price is a number of ticks, a quantity a
//! number of lots, and money a number of the smallest units of a token
//! (for USDC and for USD values, 1e-6). A market fixes what one tick and one
//! lot are worth, so a notional value is an exact product and needs no
//! rounding.
//!
//! Rounding happens only where a ratio is applied (fees, margin rates), and
//! always against the account and for the system: what an account owes or
//! must hold rounds up, what it receives rounds down. A rounding error can
//! then never create money.

use alloy_primitives::U256;

/// Price in ticks of the market.
pub type Price = u64;
/// Quantity in lots of the market.
pub type Qty = u64;
/// Unsigned amount of a token or of USD, in its smallest unit.
pub type Amount = u128;
/// Signed amount: a balance that can be owed, a profit or a loss.
pub type Signed = i128;

/// One hundred percent in basis points.
pub const BPS: u32 = 10_000;

/// A result left the range of its type.
///
/// Limits on prices, quantities and balances keep honest input far from it,
/// so this is never a user error: a node that meets it stops instead of
/// computing a wrong balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overflow;

/// Which way a division rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rounding {
    /// Toward zero: for what an account receives.
    Down,
    /// Away from zero: for what an account owes or must hold.
    Up,
}

/// `a + b`.
pub fn add(a: Amount, b: Amount) -> Result<Amount, Overflow> {
    a.checked_add(b).ok_or(Overflow)
}

/// `a - b`, which must not go below zero.
pub fn sub(a: Amount, b: Amount) -> Result<Amount, Overflow> {
    a.checked_sub(b).ok_or(Overflow)
}

/// `a + b` for signed amounts.
pub fn sadd(a: Signed, b: Signed) -> Result<Signed, Overflow> {
    a.checked_add(b).ok_or(Overflow)
}

/// `a - b` for signed amounts.
pub fn ssub(a: Signed, b: Signed) -> Result<Signed, Overflow> {
    a.checked_sub(b).ok_or(Overflow)
}

/// An unsigned amount as a signed one.
pub fn signed(a: Amount) -> Result<Signed, Overflow> {
    Signed::try_from(a).map_err(|_| Overflow)
}

/// A signed amount that is known not to be negative.
pub fn unsigned(a: Signed) -> Result<Amount, Overflow> {
    Amount::try_from(a).map_err(|_| Overflow)
}

/// The negative part of `a` as a positive amount, zero if `a` is not negative.
pub fn deficit(a: Signed) -> Amount {
    if a < 0 { a.unsigned_abs() } else { 0 }
}

/// `a × b ÷ d` without losing the high bits of the product.
pub fn mul_div(a: Amount, b: Amount, d: Amount, rounding: Rounding) -> Result<Amount, Overflow> {
    if d == 0 {
        return Err(Overflow);
    }
    let product = U256::from(a).checked_mul(U256::from(b)).ok_or(Overflow)?;
    let (quotient, remainder) = product.div_rem(U256::from(d));
    let quotient = if rounding == Rounding::Up && !remainder.is_zero() {
        quotient.checked_add(U256::ONE).ok_or(Overflow)?
    } else {
        quotient
    };
    Amount::try_from(quotient).map_err(|_| Overflow)
}

/// `amount × rate ÷ 10 000`, for a rate in basis points.
pub fn bps(amount: Amount, rate: u32, rounding: Rounding) -> Result<Amount, Overflow> {
    mul_div(amount, Amount::from(rate), Amount::from(BPS), rounding)
}

/// Value of `qty` lots at `price` ticks, where one lot at one tick is worth
/// `unit` of the quote token. Exact.
pub fn notional(price: Price, qty: Qty, unit: u64) -> Result<Amount, Overflow> {
    let value = U256::from(price)
        .checked_mul(U256::from(qty))
        .and_then(|v| v.checked_mul(U256::from(unit)))
        .ok_or(Overflow)?;
    Amount::try_from(value).map_err(|_| Overflow)
}

/// A position: lots held, negative when short.
pub type Size = i64;

/// `size + qty` for a buy, `size - qty` for a sell.
pub fn apply_fill(size: Size, is_buy: bool, qty: Qty) -> Result<Size, Overflow> {
    let qty = Size::try_from(qty).map_err(|_| Overflow)?;
    if is_buy {
        size.checked_add(qty)
    } else {
        size.checked_sub(qty)
    }
    .ok_or(Overflow)
}

/// `a + b` for quantities.
pub fn qadd(a: Qty, b: Qty) -> Result<Qty, Overflow> {
    a.checked_add(b).ok_or(Overflow)
}

/// `a - b` for quantities, which must not go below zero.
pub fn qsub(a: Qty, b: Qty) -> Result<Qty, Overflow> {
    a.checked_sub(b).ok_or(Overflow)
}

/// `a × b` for signed amounts.
pub fn smul(a: Signed, b: Signed) -> Result<Signed, Overflow> {
    a.checked_mul(b).ok_or(Overflow)
}

/// `a ÷ d` toward zero, for a divisor above zero.
pub fn sdiv(a: Signed, d: Signed) -> Result<Signed, Overflow> {
    if d <= 0 {
        return Err(Overflow);
    }
    a.checked_div(d).ok_or(Overflow)
}

/// `a ÷ d` rounded up, for a divisor above zero: what an account owes is
/// never rounded in its favour, whichever sign the amount has.
pub fn sdiv_up(a: Signed, d: Signed) -> Result<Signed, Overflow> {
    if d <= 0 {
        return Err(Overflow);
    }
    let quotient = a.checked_div_euclid(d).ok_or(Overflow)?;
    if a.checked_rem_euclid(d).ok_or(Overflow)? == 0 {
        Ok(quotient)
    } else {
        quotient.checked_add(1).ok_or(Overflow)
    }
}

/// The middle one of three values.
pub fn median(a: Price, b: Price, c: Price) -> Price {
    a.min(b).max(a.max(b).min(c))
}
