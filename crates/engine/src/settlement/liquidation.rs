//! What happens to an account whose margin no longer covers its positions
//! (architecture, "Xử lý lỗ: backstop LP và ADL").
//!
//! Every round, each account with a position is judged at the mark prices.
//! One whose equity is below its maintenance margin is liquidated, in this
//! order:
//!
//! 1. Its open orders are cancelled. What open spot orders hold does not
//!    count as margin (`spot`), so an account can be short only because of
//!    them: it then stops here, and is left alone once they are gone.
//! 2. **Into the book.** The engine sells part of its largest position with
//!    an immediate-or-cancel order: enough to bring the equity back above
//!    the maintenance margin, priced a step further from the oracle price
//!    with every attempt. What fills pays the liquidation fee, half to the
//!    LP vault and half to the fees.
//! 3. **The LP vault takes over** when the attempts are used up or the
//!    equity is below zero: every position at the oracle price, with every
//!    balance of the account that counts as margin, whatever its sign. A
//!    token that counts for no margin stays. The vault only takes what
//!    keeps each of its positions within its capital for the market, and
//!    nothing in a market it does not quote.
//! 4. **Nobody is left to take the position.** A loss below a share of the
//!    open interest of the market is spread over every position of the
//!    market (`perp::socialize`), and the position is closed against the
//!    opposite positions at the mark price. A larger loss is put on the
//!    opposite positions themselves, by closing against them at the price
//!    that leaves the account with nothing: the positions with the highest
//!    profit and leverage go first. What that cannot cover is spread.
//!
//! All of it is computed from the state and the prices of the round, so
//! every node does the same and nothing needs a transaction on L1.

use alloc::vec::Vec;

use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::batch::MarketId;
use gothamdex_types::eip712::order_flags;

use super::{ENGINE_NONCES, PPM, Settlement};
use crate::account::{AccountId, OpenOrder};
use crate::fault::Fault;
use crate::flow::{Accepted, OrderKey};
use crate::margin::{self, Margin};
use crate::market::MarketStatus;
use crate::num::{self, Amount, Price, Qty, Rounding, Size};
use crate::perp::{self, MarketState};

/// An account being liquidated.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Liquidation {
    /// Orders made for it so far.
    pub attempts: u32,
    /// The last of them, while the account still holds it: market and
    /// nonce.
    pub order: Option<(MarketId, u64)>,
}

/// The largest position of an account, with what is needed to act on it.
struct Target {
    market: MarketId,
    size: Size,
    unit: u64,
    oracle: Price,
    mark: Price,
}

impl Settlement {
    /// Judges every account with a position and moves every liquidation
    /// one step.
    pub(super) fn run_liquidations(&mut self) -> Result<(), Fault> {
        let vault = self.accounts.id(self.config.params.lp_vault);
        let mut short: Vec<(AccountId, Margin)> = Vec::new();
        for (index, account) in self.accounts.iter().enumerate() {
            if account.positions.is_empty() {
                continue;
            }
            let id = AccountId::try_from(index).map_err(|_| Fault::Overflow)?;
            // The vault is where positions end up; it is wound down by its
            // own orders, not liquidated.
            if Some(id) == vault {
                continue;
            }
            let Some(margin) =
                margin::assess(account, &self.config, &self.meta.marks, &self.meta.markets)?
            else {
                continue;
            };
            if !margin.is_safe()? {
                // The margin without what the account's spot orders hold
                // decides that it is in trouble; the margin with it decides
                // whether cancelling those orders is enough.
                let released = margin::assess_released(
                    account,
                    &self.config,
                    &self.meta.marks,
                    &self.meta.markets,
                )?
                .unwrap_or(margin);
                short.push((id, released));
            }
        }
        // Accounts that are covered again, or hold nothing any more.
        self.meta
            .liquidations
            .retain(|id, _| short.iter().any(|(other, _)| other == id));
        for (id, margin) in short {
            self.liquidate(id, &margin)?;
        }
        Ok(())
    }

    /// Whether the account is being liquidated: it then takes no order.
    pub fn is_liquidating(&self, id: AccountId) -> bool {
        self.meta.liquidations.contains_key(&id)
    }

    /// Whether `nonce` is the liquidation order the account holds in
    /// `market`: its fills pay the liquidation fee.
    pub(super) fn is_liquidation_order(&self, id: AccountId, market: MarketId, nonce: u64) -> bool {
        self.meta
            .liquidations
            .get(&id)
            .is_some_and(|state| state.order == Some((market, nonce)))
    }

    fn liquidate(&mut self, id: AccountId, margin: &Margin) -> Result<(), Fault> {
        if !self.meta.liquidations.contains_key(&id) {
            self.cancel_all(id)?;
            self.meta.liquidations.insert(id, Liquidation::default());
        }
        // Short only of what its spot orders hold: they are on their way
        // out, and nothing is sold. While they are, the account takes no
        // new order, and a fill of one of them is paid from what it held.
        if margin.is_safe()? {
            return Ok(());
        }
        let state = self.meta.liquidations.get(&id).cloned().unwrap_or_default();
        // An order in the book or on its way there: its outcome comes first.
        if let Some((_, nonce)) = state.order
            && self.account(id)?.order(nonce).is_some()
        {
            return Ok(());
        }
        let attempts_left = state.attempts < self.config.params.liquidation_attempts;
        if margin.equity >= 0 && attempts_left && self.liquidation_order(id, margin)? {
            return Ok(());
        }
        if self.backstop(id)? {
            return Ok(());
        }
        if margin.equity >= 0 {
            // Not bankrupt, and the vault is full: keep trying in the book
            // at the widest price.
            self.liquidation_order(id, margin)?;
            return Ok(());
        }
        self.resolve(id, num::deficit(margin.equity))
    }

    /// The position of the account worth the most at the mark prices, among
    /// the markets that can still trade.
    fn target(&self, id: AccountId) -> Result<Option<Target>, Fault> {
        let mut best: Option<(Amount, Target)> = None;
        for position in &self.account(id)?.positions {
            let Some(spec) = self.config.market(position.market) else {
                continue;
            };
            if matches!(spec.status, MarketStatus::Halted | MarketStatus::Settled) {
                continue;
            }
            let (Some(oracle), Some(mark)) = (
                self.meta.prices.get(&position.market).copied(),
                self.meta.marks.get(&position.market).copied(),
            ) else {
                continue;
            };
            let worth = num::notional(mark, position.size.unsigned_abs(), spec.unit)?;
            if best.as_ref().is_none_or(|(most, _)| worth > *most) {
                best = Some((
                    worth,
                    Target {
                        market: position.market,
                        size: position.size,
                        unit: spec.unit,
                        oracle,
                        mark,
                    },
                ));
            }
        }
        Ok(best.map(|(_, target)| target))
    }

    /// Sends one liquidation order to the book. Returns whether one was
    /// made.
    fn liquidation_order(&mut self, id: AccountId, margin: &Margin) -> Result<bool, Fault> {
        let Some(target) = self.target(id)? else {
            return Ok(false);
        };
        let Some(home) = self.meta.homes.get(&target.market).copied() else {
            return Ok(false);
        };
        let spec = self
            .config
            .market(target.market)
            .ok_or(Fault::Corrupt("position in an unknown market"))?
            .clone();
        let params = &self.config.params;
        let attempts = self
            .meta
            .liquidations
            .get(&id)
            .map_or(0, |state| state.attempts);
        let attempt = attempts
            .saturating_add(1)
            .min(params.liquidation_attempts.max(1));
        let step = params.liquidation_step_bps.saturating_mul(attempt);

        // Each lot sold frees its maintenance margin and costs the fee and
        // the distance from the oracle price. When that frees nothing, the
        // whole position goes.
        let held = target.size.unsigned_abs();
        let freed_bps = spec
            .maintenance_margin_bps
            .saturating_sub(params.liquidation_fee_bps)
            .saturating_sub(step);
        let lot = num::notional(target.mark, 1, target.unit)?;
        let freed = num::bps(lot, freed_bps, Rounding::Down)?;
        // A fifth more than is missing, so the account does not come back
        // at the next tick.
        let missing = num::add(
            num::deficit(num::ssub(margin.equity, num::signed(margin.maintenance)?)?),
            margin.maintenance.checked_div(5).unwrap_or(0),
        )?;
        let mut qty = if freed == 0 {
            held
        } else {
            Qty::try_from(missing.div_ceil(freed))
                .unwrap_or(Qty::MAX)
                .clamp(1, held)
        };
        if held.saturating_sub(qty) < spec.min_qty {
            qty = held;
        }
        let qty = qty.min(spec.max_qty);

        // Priced `step` beyond the oracle price, inside what the book holds.
        let band = num::bps(Amount::from(target.oracle), spec.band_bps, Rounding::Down)?;
        let reach = u64::try_from(band)
            .unwrap_or(u64::MAX)
            .min(u64::from(params.book_ticks) / 2);
        let offset = u64::try_from(num::bps(Amount::from(target.oracle), step, Rounding::Up)?)
            .unwrap_or(u64::MAX)
            .min(reach);
        let is_buy = target.size < 0;
        let price = if is_buy {
            target.oracle.saturating_add(offset)
        } else {
            target.oracle.saturating_sub(offset).max(1)
        };

        let nonce = self.engine_nonce()?;
        let flags = order_flags::REDUCE_ONLY | order_flags::IOC;
        let seq = self.meta.next_seq;
        self.meta.next_seq = seq.checked_add(1).ok_or(Fault::Overflow)?;
        self.account_mut(id)?.insert_order(OpenOrder {
            market: target.market,
            nonce,
            is_buy,
            price,
            qty,
            flags,
            deadline: u64::MAX,
            seq,
        });
        self.meta
            .forced_orders
            .entry(home)
            .or_default()
            .push(Accepted {
                key: OrderKey {
                    account: id,
                    market: target.market,
                    nonce,
                },
                is_buy,
                price,
                qty,
                flags,
                deadline: u64::MAX,
                seq,
            });
        let state = self.meta.liquidations.entry(id).or_default();
        state.attempts = attempt;
        state.order = Some((target.market, nonce));
        Ok(true)
    }

    /// The next nonce of an order the engine makes itself.
    pub(super) fn engine_nonce(&mut self) -> Result<u64, Fault> {
        let nonce = ENGINE_NONCES
            .checked_add(self.meta.engine_orders)
            .ok_or(Fault::Overflow)?;
        self.meta.engine_orders = self
            .meta
            .engine_orders
            .checked_add(1)
            .ok_or(Fault::Overflow)?;
        Ok(nonce)
    }

    /// Charges the liquidation fee on `value` that a liquidation order
    /// filled: half to the LP vault. Returns the other half, which goes to
    /// the fees.
    pub(super) fn charge_liquidation(
        &mut self,
        id: AccountId,
        value: Amount,
    ) -> Result<Amount, Fault> {
        let token = self.config.params.settlement_token;
        let fee = num::bps(value, self.config.params.liquidation_fee_bps, Rounding::Up)?;
        let to_vault = fee.checked_div(2).unwrap_or(0);
        self.account_mut(id)?.credit(
            token,
            num::signed(fee)?.checked_neg().ok_or(Fault::Overflow)?,
        )?;
        let vault = self.accounts.open(self.config.params.lp_vault)?;
        self.account_mut(vault)?
            .credit(token, num::signed(to_vault)?)?;
        Ok(num::sub(fee, to_vault)?)
    }

    /// Moves a position of `size` lots between two accounts at `price`, and
    /// keeps the open interest of the market right. `from` sells what it
    /// held long, or buys back what it was short.
    fn transfer(
        &mut self,
        market: MarketId,
        from: AccountId,
        to: AccountId,
        size: Size,
        price: Price,
        unit: u64,
    ) -> Result<(), Fault> {
        let token = self.config.params.settlement_token;
        let sums = self
            .meta
            .markets
            .get(&market)
            .map(MarketState::sums)
            .unwrap_or_default();
        let qty = size.unsigned_abs();
        let value = num::signed(num::notional(price, qty, unit)?)?;
        let held = |size: Size| u128::from(size.max(0).unsigned_abs());
        let mut before: u128 = 0;
        let mut after: u128 = 0;
        for (id, is_buy) in [(from, size < 0), (to, size > 0)] {
            let account = self.account_mut(id)?;
            before = num::add(before, held(account.size(market)))?;
            account.apply_fill(market, is_buy, qty, value, token, sums)?;
            after = num::add(after, held(account.size(market)))?;
        }
        let state = self.meta.markets.entry(market).or_default();
        state.open_interest = state
            .open_interest
            .checked_add(after)
            .and_then(|sum| sum.checked_sub(before))
            .ok_or(Fault::Corrupt("open interest below zero"))?;
        Ok(())
    }

    /// The LP vault takes every position of the account at the oracle
    /// price, and every balance with them. Returns whether it did: it does
    /// not when that would leave one of its positions worth more than its
    /// share of the vault's equity, or a market has no price.
    fn backstop(&mut self, id: AccountId) -> Result<bool, Fault> {
        let vault = self.accounts.open(self.config.params.lp_vault)?;
        let Some(vault_margin) = margin::assess(
            self.account(vault)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )?
        else {
            return Ok(false);
        };
        if vault_margin.equity <= 0 {
            return Ok(false);
        }
        let mut moves: Vec<(MarketId, Size, Price, u64)> = Vec::new();
        for position in &self.account(id)?.positions {
            let (Some(spec), Some(oracle)) = (
                self.config.market(position.market),
                self.meta.prices.get(&position.market).copied(),
            ) else {
                return Ok(false);
            };
            let together = i128::from(self.account(vault)?.size(position.market))
                .checked_add(i128::from(position.size))
                .ok_or(Fault::Overflow)?;
            let together = Qty::try_from(together.unsigned_abs()).map_err(|_| Fault::Overflow)?;
            // Only within the vault's capital for the market; none where it
            // does not quote, since it could not sell the position again.
            if num::notional(oracle, together, spec.unit)? > self.vault_capital(vault, spec)? {
                return Ok(false);
            }
            moves.push((position.market, position.size, oracle, spec.unit));
        }
        for (market, size, oracle, unit) in moves {
            self.transfer(market, id, vault, size, oracle, unit)?;
        }
        let balances: Vec<_> = self
            .account(id)?
            .balances
            .iter()
            .map(|(token, balance)| (*token, *balance))
            .collect();
        for (token, balance) in balances {
            // A token that counts for no margin backed none of the
            // positions: it stays with the account, as it would have had
            // the account kept it elsewhere.
            let backs = self
                .config
                .token(token)
                .is_some_and(|spec| spec.margin_bps > 0);
            if !backs && balance >= 0 {
                continue;
            }
            self.account_mut(id)?
                .credit(token, balance.checked_neg().ok_or(Fault::Overflow)?)?;
            self.account_mut(vault)?.credit(token, balance)?;
        }
        self.meta.liquidations.remove(&id);
        self.prune_reduce_only(vault)?;
        Ok(true)
    }

    /// The account is `deficit` below zero and the vault cannot take its
    /// positions: its largest position is closed against the opposite
    /// positions of the market, and the loss falls on the market.
    fn resolve(&mut self, id: AccountId, deficit: Amount) -> Result<(), Fault> {
        let Some(target) = self.target(id)? else {
            return Ok(());
        };
        let token = self.config.params.settlement_token;
        let open = self
            .meta
            .markets
            .get(&target.market)
            .map_or(0, |state| state.open_interest);
        let open = Qty::try_from(open).map_err(|_| Fault::Overflow)?;
        let threshold = num::mul_div(
            num::notional(target.oracle, open, target.unit)?,
            Amount::from(self.config.params.social_threshold_ppm),
            PPM,
            Rounding::Down,
        )?;

        // What one tick of price is worth over the whole position.
        let per_tick = Amount::from(target.size.unsigned_abs())
            .checked_mul(Amount::from(target.unit))
            .ok_or(Fault::Overflow)?;
        // A small loss is spread; the position then closes at the mark. A
        // large one moves the closing price until the account is at zero,
        // as far as the price can go.
        let mut spread = deficit;
        let mut price = target.mark;
        if deficit >= threshold && per_tick > 0 {
            let wanted = u64::try_from(deficit.div_ceil(per_tick)).unwrap_or(u64::MAX);
            let moved = if target.size > 0 {
                wanted.min(Price::MAX.saturating_sub(target.mark))
            } else {
                wanted.min(target.mark.saturating_sub(1))
            };
            price = if target.size > 0 {
                target.mark.saturating_add(moved)
            } else {
                target.mark.saturating_sub(moved)
            };
            let covered = per_tick
                .checked_mul(Amount::from(moved))
                .ok_or(Fault::Overflow)?;
            spread = deficit.saturating_sub(covered);
        }
        let closed = self.auto_deleverage(id, &target, price)?;
        if closed < target.size.unsigned_abs() {
            // Nobody on the other side for part of it: that part stays, and
            // the loss it would have passed on at `price` is spread too.
            let left = Amount::from(target.size.unsigned_abs().saturating_sub(closed));
            let unpassed = left
                .checked_mul(Amount::from(target.unit))
                .ok_or(Fault::Overflow)?
                .checked_mul(Amount::from(price.abs_diff(target.mark)))
                .ok_or(Fault::Overflow)?;
            spread = num::add(spread, unpassed)?.min(deficit);
        }
        if spread > 0 {
            let state = self.meta.markets.entry(target.market).or_default();
            let unspread = perp::socialize(state, spread)?;
            // What the positions of the market now owe is the account's.
            let granted = num::sub(spread, unspread)?;
            self.account_mut(id)?.credit(token, num::signed(granted)?)?;
        }
        Ok(())
    }

    /// Closes the target position against the opposite positions of its
    /// market at `price`, those with the highest profit and leverage first.
    /// Returns the lots closed.
    fn auto_deleverage(
        &mut self,
        id: AccountId,
        target: &Target,
        price: Price,
    ) -> Result<Qty, Fault> {
        let sums = self
            .meta
            .markets
            .get(&target.market)
            .map(MarketState::sums)
            .unwrap_or_default();
        // (in profit, score, account): ranked highest first.
        let mut ranked: Vec<(bool, Amount, AccountId, Qty)> = Vec::new();
        for (index, account) in self.accounts.iter().enumerate() {
            let other = AccountId::try_from(index).map_err(|_| Fault::Overflow)?;
            let Some(position) = account.position(target.market) else {
                continue;
            };
            if other == id || (position.size > 0) == (target.size > 0) {
                continue;
            }
            let worth = margin::value(position.size, target.mark, target.unit)?;
            let profit = num::ssub(
                num::ssub(worth, position.cost)?,
                position.funding_due(sums)?,
            )?;
            let equity =
                margin::assess(account, &self.config, &self.meta.marks, &self.meta.markets)?
                    .map_or(0, |margin| margin.equity);
            // profit ÷ what the position cost, times its value ÷ equity.
            let gain = num::mul_div(
                profit.unsigned_abs(),
                PPM,
                position.cost.unsigned_abs().max(1),
                Rounding::Down,
            )
            .unwrap_or(Amount::MAX);
            let score = num::mul_div(
                gain,
                worth.unsigned_abs(),
                num::unsigned(equity.max(1))?,
                Rounding::Down,
            )
            .unwrap_or(Amount::MAX);
            ranked.push((profit > 0, score, other, position.size.unsigned_abs()));
        }
        // In profit first, by score; then the others, the smallest loss
        // first; the account number settles a tie.
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| if a.0 { b.1.cmp(&a.1) } else { a.1.cmp(&b.1) })
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut left = target.size.unsigned_abs();
        let mut touched = Vec::new();
        for (_, _, other, held) in ranked {
            if left == 0 {
                break;
            }
            let qty = left.min(held);
            let lots = Size::try_from(qty).map_err(|_| Fault::Overflow)?;
            let size = if target.size > 0 {
                lots
            } else {
                lots.checked_neg().ok_or(Fault::Overflow)?
            };
            self.transfer(target.market, id, other, size, price, target.unit)?;
            left = left.saturating_sub(qty);
            touched.push(other);
        }
        for other in touched {
            self.prune_reduce_only(other)?;
        }
        self.prune_reduce_only(id)?;
        Ok(target.size.unsigned_abs().saturating_sub(left))
    }
}
