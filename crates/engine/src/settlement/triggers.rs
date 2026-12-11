//! Stops: orders that wait for the mark price (`eip712::Stop`).
//!
//! A stop holds no margin while it waits. The settlement keeps every stop
//! in two sets ordered by trigger price, so a round looks only at those the
//! mark price has reached (architecture, A4). A stop that is reached
//! becomes an order with the same nonce, checked then as any order is; one
//! that fails the check is dropped.

use alloc::vec::Vec;

use gothamdex_types::batch::{MarketId, ShardId};
use gothamdex_types::eip712::Stop;

use super::{Reject, Settlement};
use crate::account::{AccountId, Trigger};
use crate::fault::Fault;
use crate::market::MarketStatus;
use crate::num::{self, Amount, Price, Rounding};
use gothamdex_types::eip712::order_flags;

/// A stop in the sets: market, trigger price, account, nonce.
pub type TriggerKey = (MarketId, Price, AccountId, u64);

impl Settlement {
    /// Takes a stop in.
    pub(super) fn add_stop(
        &mut self,
        shard: ShardId,
        id: AccountId,
        stop: &Stop,
        now: u64,
    ) -> Result<Result<(), Reject>, Fault> {
        if !stop.order(stop.price).flags_valid() {
            return Ok(Err(Reject::Flags));
        }
        if self.meta.exits.contains(&id) {
            return Ok(Err(Reject::Exiting));
        }
        if self.is_liquidating(id) {
            return Ok(Err(Reject::Liquidating));
        }
        if stop.epoch != self.account(id)?.cancel_epoch {
            return Ok(Err(Reject::Epoch));
        }
        if self.account(id)?.order(stop.nonce).is_some() {
            return Ok(Err(Reject::NonceUsed));
        }
        let Some(spec) = self.config.market(stop.market) else {
            return Ok(Err(Reject::UnknownMarket));
        };
        if self.meta.homes.get(&stop.market) != Some(&shard) {
            return Ok(Err(Reject::WrongShard));
        }
        // A stop waits for the mark price, and a spot market has none.
        if spec.spot.is_some() {
            return Ok(Err(Reject::SpotMarket));
        }
        let reduce_only = stop.flags & order_flags::REDUCE_ONLY != 0;
        match spec.status {
            MarketStatus::Open => {}
            MarketStatus::ReduceOnly if reduce_only => {}
            MarketStatus::ReduceOnly | MarketStatus::Halted | MarketStatus::Settled => {
                return Ok(Err(Reject::MarketClosed));
            }
        }
        if stop.qty < spec.min_qty || stop.qty == 0 {
            return Ok(Err(Reject::QtyTooSmall));
        }
        if stop.qty > spec.max_qty {
            return Ok(Err(Reject::QtyTooLarge));
        }
        if stop.price == 0 || stop.triggerPrice == 0 {
            return Ok(Err(Reject::PriceOutOfBand));
        }
        // Stops past their deadline make room first.
        let max = usize::try_from(self.config.params.max_triggers).unwrap_or(usize::MAX);
        if self.account(id)?.triggers.len() >= max {
            let stale: Vec<u64> = self
                .account(id)?
                .triggers
                .iter()
                .filter(|trigger| trigger.deadline < now)
                .map(|trigger| trigger.nonce)
                .collect();
            for nonce in stale {
                self.remove_trigger(id, nonce)?;
            }
        }
        if self.account(id)?.triggers.len() >= max {
            return Ok(Err(Reject::TooManyOrders));
        }
        let key = (stop.market, stop.triggerPrice, id, stop.nonce);
        if stop.triggerAbove {
            self.meta.triggers_above.insert(key);
        } else {
            self.meta.triggers_below.insert(key);
        }
        self.account_mut(id)?.insert_trigger(Trigger {
            market: stop.market,
            nonce: stop.nonce,
            is_buy: stop.isBuy,
            trigger_price: stop.triggerPrice,
            above: stop.triggerAbove,
            price: stop.price,
            qty: stop.qty,
            flags: stop.flags,
            epoch: stop.epoch,
            deadline: stop.deadline,
        });
        Ok(Ok(()))
    }

    /// Takes a waiting stop back. Returns it if there was one.
    pub(super) fn remove_trigger(
        &mut self,
        id: AccountId,
        nonce: u64,
    ) -> Result<Option<Trigger>, Fault> {
        let Some(trigger) = self.account_mut(id)?.remove_trigger(nonce) else {
            return Ok(None);
        };
        let key = (trigger.market, trigger.trigger_price, id, nonce);
        if trigger.above {
            self.meta.triggers_above.remove(&key);
        } else {
            self.meta.triggers_below.remove(&key);
        }
        Ok(Some(trigger))
    }

    /// Takes back every waiting stop of an account.
    pub(super) fn drop_triggers(&mut self, id: AccountId) -> Result<(), Fault> {
        let nonces: Vec<u64> = self
            .account(id)?
            .triggers
            .iter()
            .map(|trigger| trigger.nonce)
            .collect();
        for nonce in nonces {
            self.remove_trigger(id, nonce)?;
        }
        Ok(())
    }

    /// Takes back every waiting stop of a market that was settled.
    pub(super) fn drop_market_triggers(&mut self, market: MarketId) -> Result<(), Fault> {
        let from = (market, 0, 0, 0);
        let to = (market, Price::MAX, AccountId::MAX, u64::MAX);
        let keys: Vec<TriggerKey> = self
            .meta
            .triggers_above
            .range(from..=to)
            .chain(self.meta.triggers_below.range(from..=to))
            .copied()
            .collect();
        for (_, _, id, nonce) in keys {
            self.remove_trigger(id, nonce)?;
        }
        Ok(())
    }

    /// Turns the stops the mark prices have reached into orders, at most
    /// `Params::triggers_per_round` of a market in one round; the rest
    /// follow in the next.
    pub(super) fn fire_triggers(&mut self) -> Result<(), Fault> {
        let most = usize::try_from(self.config.params.triggers_per_round).unwrap_or(usize::MAX);
        let marks: Vec<(MarketId, Price)> = self
            .meta
            .marks
            .iter()
            .map(|(market, mark)| (*market, *mark))
            .collect();
        for (market, mark) in marks {
            // At or above their trigger price: every key up to the mark.
            // At or below: every key from the mark up.
            let due: Vec<TriggerKey> =
                self.meta
                    .triggers_above
                    .range((market, 0, 0, 0)..=(market, mark, AccountId::MAX, u64::MAX))
                    .chain(self.meta.triggers_below.range(
                        (market, mark, 0, 0)..=(market, Price::MAX, AccountId::MAX, u64::MAX),
                    ))
                    .take(most)
                    .copied()
                    .collect();
            for (_, _, id, nonce) in due {
                if let Some(trigger) = self.remove_trigger(id, nonce)? {
                    self.place_triggered(id, &trigger)?;
                }
            }
        }
        Ok(())
    }

    /// Places the order of a stop that was reached. Whatever refuses an
    /// order refuses this one, and the stop is gone.
    fn place_triggered(&mut self, id: AccountId, trigger: &Trigger) -> Result<(), Fault> {
        if trigger.deadline < self.meta.time_ms / 1_000 {
            return Ok(());
        }
        let (Some(home), Some(oracle), Some(spec)) = (
            self.meta.homes.get(&trigger.market).copied(),
            self.meta.prices.get(&trigger.market).copied(),
            self.config.market(trigger.market),
        ) else {
            return Ok(());
        };
        // A limit beyond the band is brought to its edge: still within what
        // the account signed, and inside what the book holds.
        let band = num::bps(Amount::from(oracle), spec.band_bps, Rounding::Down)?;
        let reach = u64::try_from(band)
            .unwrap_or(u64::MAX)
            .min(u64::from(self.config.params.book_ticks) / 2);
        let price = if trigger.is_buy {
            trigger.price.min(oracle.saturating_add(reach))
        } else {
            trigger.price.max(oracle.saturating_sub(reach).max(1))
        };
        let address = self.account(id)?.address;
        let order = Stop {
            account: address,
            signer: address,
            market: trigger.market,
            isBuy: trigger.is_buy,
            triggerPrice: trigger.trigger_price,
            triggerAbove: trigger.above,
            price: trigger.price,
            qty: trigger.qty,
            flags: trigger.flags,
            nonce: trigger.nonce,
            epoch: trigger.epoch,
            deadline: trigger.deadline,
        }
        .order(price);
        let seq = self.meta.next_seq;
        if let Ok(accepted) = self.place(home, id, &order, seq)? {
            self.meta.next_seq = seq.checked_add(1).ok_or(Fault::Overflow)?;
            self.meta
                .forced_orders
                .entry(home)
                .or_default()
                .push(accepted);
        }
        Ok(())
    }
}
