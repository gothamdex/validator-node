//! The LP vault (architecture, "LP vault và vì sao không cần vAMM").
//!
//! The vault is an account no key signs for. The engine acts for it, by
//! rules every node computes from the state and the prices of the round:
//!
//! - **It quotes.** In each market that names a grid it keeps a ladder of
//!   post-only orders around the oracle price:
//!
//!   ```text
//!   middle = oracle × (1 − skew × position ÷ capital)
//!   level i at middle × (1 ± spread × ratio^i)
//!   ```
//!
//!   `capital` is the vault's share of equity for the market. The ladder is
//!   placed again whenever it would differ from what is in the book, and
//!   withdrawn when the round brings no price for the market. Holding a
//!   position moves the middle against it and shrinks the side that would
//!   add to it, to nothing at the cap; the other side always offers the
//!   whole position.
//! - **It takes over** what liquidation could not sell (`liquidation`),
//!   within the same capital, and sells it through its ladder.
//! - **It belongs to those who deposit.** A deposit buys shares at their
//!   value of the moment; a request to leave is paid at the value when its
//!   waiting time is over, from what the vault can spare. The account of
//!   the vault counts every share in `lp_shares`.

use alloc::vec::Vec;

use gothamdex_types::batch::MarketId;
use gothamdex_types::eip712::{LpDeposit, LpWithdraw, order_flags};

use super::{PPM, Reject, Settlement};
use crate::account::{AccountId, OpenOrder};
use crate::fault::Fault;
use crate::flow::{Accepted, OrderKey};
use crate::margin;
use crate::market::{MarketSpec, MarketStatus, Prices};
use crate::num::{self, Amount, BPS, Price, Qty, Rounding, Signed};
use crate::perp::GridOrder;
use borsh::{BorshDeserialize, BorshSerialize};

/// Shares waiting to be paid.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct LpExit {
    pub account: AccountId,
    pub shares: u128,
    /// Time from which they are paid, in Unix milliseconds.
    pub due_ms: u64,
}

/// The spread of a ladder widens at most to this many hundredths of itself.
const WIDEST_PCT: u64 = 1_000;

impl Settlement {
    /// The account of the vault, made if it is not there yet.
    pub(super) fn vault(&mut self) -> Result<AccountId, Fault> {
        Ok(self.accounts.open(self.config.params.lp_vault)?)
    }

    /// What the vault is worth at the mark prices, below zero when it owes
    /// more than it holds. `None` when a market it is in has no price.
    fn vault_equity(&self, vault: AccountId) -> Result<Option<Signed>, Fault> {
        Ok(margin::assess(
            self.account(vault)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )?
        .map(|margin| margin.equity))
    }

    /// Whether the round brought a price for every market the vault holds
    /// a position in. Shares are only bought and paid then: at an old price
    /// a share is worth more or less than its price says, and whoever knows
    /// which would take the difference from the others.
    pub(super) fn vault_priced(&self, fresh: &Prices) -> bool {
        let Some(vault) = self.accounts.id(self.config.params.lp_vault) else {
            return true;
        };
        self.account(vault).is_ok_and(|account| {
            account
                .positions
                .iter()
                .all(|position| fresh.get(&position.market).is_some_and(|price| *price > 0))
        })
    }

    /// The vault's capital for a market: the most a position of the vault
    /// there should be worth.
    pub(super) fn vault_capital(
        &self,
        vault: AccountId,
        spec: &MarketSpec,
    ) -> Result<Amount, Fault> {
        if spec.grid.levels == 0 {
            return Ok(0);
        }
        let Some(equity) = self.vault_equity(vault)? else {
            return Ok(0);
        };
        Ok(num::bps(
            num::unsigned(equity.max(0))?,
            spec.grid.cap_bps,
            Rounding::Down,
        )?)
    }

    /// Brings the ladders of the vault in line with the prices of the
    /// round. `fresh` holds the markets the round brought a price for.
    pub(super) fn quote_vault(&mut self, fresh: &Prices) -> Result<(), Fault> {
        let Some(vault) = self.accounts.id(self.config.params.lp_vault) else {
            return Ok(());
        };
        let markets: Vec<MarketId> = self.config.markets.keys().copied().collect();
        for market in markets {
            let Some(home) = self.meta.homes.get(&market).copied() else {
                continue;
            };
            let Some(spec) = self.config.market(market).cloned() else {
                continue;
            };
            let live = self
                .meta
                .markets
                .get(&market)
                .map(|state| state.grid.clone())
                .unwrap_or_default();
            if spec.grid.levels == 0 && live.is_empty() {
                continue;
            }
            let quoting = spec.status == MarketStatus::Open
                && fresh.get(&market).is_some_and(|price| *price > 0);
            let wanted = if quoting {
                self.ladder(vault, &spec)?
            } else {
                Vec::new()
            };
            let account = self.account(vault)?;
            let same = live.len() == wanted.len()
                && live.iter().zip(&wanted).all(|(old, new)| {
                    old.is_buy == new.is_buy
                        && old.price == new.price
                        && old.qty == new.qty
                        && account
                            .order(old.nonce)
                            .is_some_and(|order| order.qty == old.qty)
                });
            if same {
                continue;
            }

            // What no shard has taken yet is dropped; what is in a book is
            // cancelled.
            let mut dropped: Vec<u64> = Vec::new();
            if let Some(queue) = self.meta.forced_orders.get_mut(&home) {
                for order in queue.extract_if(.., |order| {
                    order.key.account == vault && order.key.market == market
                }) {
                    dropped.push(order.key.nonce);
                }
            }
            for nonce in dropped {
                self.account_mut(vault)?.remove_order(nonce);
            }
            for old in &live {
                if self.account(vault)?.order(old.nonce).is_some() {
                    self.meta
                        .directives
                        .entry(home)
                        .or_default()
                        .push(OrderKey {
                            account: vault,
                            market,
                            nonce: old.nonce,
                        });
                }
            }

            let mut placed = Vec::with_capacity(wanted.len());
            for new in wanted {
                let nonce = self.engine_nonce()?;
                let seq = self.meta.next_seq;
                self.meta.next_seq = seq.checked_add(1).ok_or(Fault::Overflow)?;
                self.account_mut(vault)?.insert_order(OpenOrder {
                    market,
                    nonce,
                    is_buy: new.is_buy,
                    price: new.price,
                    qty: new.qty,
                    flags: order_flags::POST_ONLY,
                    deadline: u64::MAX,
                    seq,
                });
                self.meta
                    .forced_orders
                    .entry(home)
                    .or_default()
                    .push(Accepted {
                        key: OrderKey {
                            account: vault,
                            market,
                            nonce,
                        },
                        is_buy: new.is_buy,
                        price: new.price,
                        qty: new.qty,
                        flags: order_flags::POST_ONLY,
                        deadline: u64::MAX,
                        seq,
                    });
                placed.push(GridOrder { nonce, ..new });
            }
            self.meta.markets.entry(market).or_default().grid = placed;
        }
        Ok(())
    }

    /// The orders the vault should have in a market now, best level first,
    /// the bid of a level before its ask. The nonces are not set.
    fn ladder(&self, vault: AccountId, spec: &MarketSpec) -> Result<Vec<GridOrder>, Fault> {
        let grid = &spec.grid;
        let Some(oracle) = self.meta.prices.get(&spec.id).copied() else {
            return Ok(Vec::new());
        };
        let capital = self.vault_capital(vault, spec)?;
        let position = self.account(vault)?.size(spec.id);
        let held = position.unsigned_abs();
        let held_worth = num::notional(oracle, held, spec.unit)?;
        // Position over capital, in millionths, at most the whole.
        let skew = if held == 0 {
            0
        } else if capital == 0 {
            PPM
        } else {
            num::mul_div(held_worth, PPM, capital, Rounding::Down)
                .unwrap_or(PPM)
                .min(PPM)
        };

        // The middle moves against the position.
        let shift = num::mul_div(
            num::bps(Amount::from(oracle), grid.skew_bps, Rounding::Down)?,
            skew,
            PPM,
            Rounding::Down,
        )?;
        let shift = Price::try_from(shift).map_err(|_| Fault::Overflow)?;
        let middle = if position > 0 {
            oracle.saturating_sub(shift).max(1)
        } else {
            oracle.saturating_add(shift)
        };

        // The spread widens with the movement of the oracle price.
        let volatility = self
            .meta
            .markets
            .get(&spec.id)
            .map_or(0, |state| state.volatility);
        let widen = u64::from(grid.vol_factor_pct)
            .saturating_mul(volatility)
            .checked_div(u64::from(grid.vol_ref_ppm.max(1)))
            .unwrap_or(0)
            .saturating_add(100)
            .min(WIDEST_PCT);
        // Distance of a level from the middle, in basis points times 100.
        let mut distance = Amount::from(grid.spread_bps).saturating_mul(Amount::from(widen));

        let band = num::bps(Amount::from(oracle), spec.band_bps, Rounding::Down)?;
        let reach = u64::try_from(band)
            .unwrap_or(u64::MAX)
            .min(u64::from(self.config.params.book_ticks) / 2);
        let per_level = num::bps(capital, grid.weight_bps, Rounding::Down)?;
        // The side that reduces the position offers all of it, spread over
        // the levels; the side that adds to it shrinks as the cap nears.
        let unload = held.div_ceil(u64::from(grid.levels.max(1)));
        let adding = num::mul_div(per_level, num::sub(PPM, skew)?, PPM, Rounding::Down)?;

        let mut orders = Vec::new();
        for _ in 0..grid.levels {
            let offset = num::mul_div(
                Amount::from(middle),
                distance,
                Amount::from(BPS).saturating_mul(100),
                Rounding::Up,
            )?;
            let offset = Price::try_from(offset).unwrap_or(Price::MAX).max(1);
            distance = distance
                .saturating_mul(Amount::from(grid.ratio_pct))
                .checked_div(100)
                .unwrap_or(distance);
            for is_buy in [true, false] {
                let price = if is_buy {
                    middle.saturating_sub(offset)
                } else {
                    middle.saturating_add(offset)
                };
                if price == 0 || price.abs_diff(oracle) > reach {
                    continue;
                }
                let reduces = if is_buy { position < 0 } else { position > 0 };
                let worth = if reduces || held == 0 {
                    per_level
                } else {
                    adding
                };
                let lot = num::notional(price, 1, spec.unit)?;
                let mut qty =
                    Qty::try_from(worth.checked_div(lot).unwrap_or(0)).unwrap_or(Qty::MAX);
                if reduces {
                    qty = qty.max(unload);
                }
                let qty = qty.min(spec.max_qty);
                if qty == 0 || qty < spec.min_qty {
                    continue;
                }
                orders.push(GridOrder {
                    nonce: 0,
                    is_buy,
                    price,
                    qty,
                });
            }
        }
        Ok(orders)
    }

    /// Shares and assets of the vault as the price of a share is worked
    /// out from them: the real ones and the virtual ones. `None` when the
    /// vault cannot be valued now, or owes more than it holds.
    fn share_price(&self, vault: AccountId) -> Result<Option<(Amount, Amount)>, Fault> {
        if !self.meta.lp_priced {
            return Ok(None);
        }
        let Some(equity) = self.vault_equity(vault)? else {
            return Ok(None);
        };
        if equity < 0 {
            return Ok(None);
        }
        let extra = self.config.params.lp_virtual.max(1);
        let shares = num::add(self.account(vault)?.lp_shares, extra)?;
        let assets = num::add(num::unsigned(equity)?, extra)?;
        Ok(Some((shares, assets)))
    }

    /// Moves the deposit into the vault and gives the account its shares.
    pub(super) fn lp_deposit(
        &mut self,
        id: AccountId,
        deposit: &LpDeposit,
    ) -> Result<Result<(), Reject>, Fault> {
        if deposit.amount == 0 {
            return Ok(Err(Reject::ZeroAmount));
        }
        if self.meta.exits.contains(&id) {
            return Ok(Err(Reject::Exiting));
        }
        if self.is_liquidating(id) {
            return Ok(Err(Reject::Liquidating));
        }
        let vault = self.vault()?;
        if id == vault {
            return Ok(Err(Reject::Unsupported));
        }
        let token = self.config.params.settlement_token;
        if self.spare(id, token)? < deposit.amount {
            return Ok(Err(Reject::InsufficientBalance));
        }
        // No share is sold while the vault cannot be valued, or is short:
        // the buyer would pay for what others lost.
        let Some((shares, assets)) = self.share_price(vault)? else {
            return Ok(Err(Reject::NoPrice));
        };
        let minted = num::mul_div(deposit.amount, shares, assets, Rounding::Down)?;
        if minted == 0 {
            return Ok(Err(Reject::ZeroAmount));
        }
        let amount = num::signed(deposit.amount)?;
        self.account_mut(id)?
            .credit(token, amount.checked_neg().ok_or(Fault::Overflow)?)?;
        let account = self.account_mut(id)?;
        account.lp_shares = num::add(account.lp_shares, minted)?;
        let account = self.account_mut(vault)?;
        account.credit(token, amount)?;
        account.lp_shares = num::add(account.lp_shares, minted)?;
        Ok(Ok(()))
    }

    /// Queues shares to be paid once the waiting time is over. One request
    /// at a time for an account.
    pub(super) fn lp_withdraw(
        &mut self,
        id: AccountId,
        request: &LpWithdraw,
    ) -> Result<Result<(), Reject>, Fault> {
        if request.shares == 0 {
            return Ok(Err(Reject::ZeroAmount));
        }
        let account = self.account(id)?;
        if account.lp_locked > 0 {
            return Ok(Err(Reject::LpExitPending));
        }
        if account.lp_shares < request.shares
            || Some(id) == self.accounts.id(self.config.params.lp_vault)
        {
            return Ok(Err(Reject::InsufficientBalance));
        }
        self.account_mut(id)?.lp_locked = request.shares;
        let due_ms = self
            .meta
            .time_ms
            .saturating_add(self.config.params.lp_cooldown_ms);
        self.meta.lp_exits.push(LpExit {
            account: id,
            shares: request.shares,
            due_ms,
        });
        Ok(Ok(()))
    }

    /// Pays the requests whose waiting time is over, oldest first, as far
    /// as the vault can spare the money. One it cannot pay holds the ones
    /// behind it, and none is paid while the vault cannot be valued or is
    /// short.
    pub(super) fn pay_lp_exits(&mut self) -> Result<(), Fault> {
        let token = self.config.params.settlement_token;
        let mut paid = 0usize;
        for exit in &self.meta.lp_exits.clone() {
            if exit.due_ms > self.meta.time_ms {
                break;
            }
            let vault = self.vault()?;
            let Some((shares, assets)) = self.share_price(vault)? else {
                break;
            };
            let amount = num::mul_div(exit.shares, assets, shares, Rounding::Down)?;
            if self.spare(vault, token)? < amount {
                break;
            }
            let amount = num::signed(amount)?;
            let account = self.account_mut(vault)?;
            account.credit(token, amount.checked_neg().ok_or(Fault::Overflow)?)?;
            account.lp_shares = num::sub(account.lp_shares, exit.shares)?;
            let account = self.account_mut(exit.account)?;
            account.credit(token, amount)?;
            account.lp_shares = num::sub(account.lp_shares, exit.shares)?;
            account.lp_locked = 0;
            paid = paid.saturating_add(1);
        }
        self.meta.lp_exits.drain(..paid);
        Ok(())
    }
}
