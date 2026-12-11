//! Order book of one market: an array of price levels around a reference
//! price, each level a first-in-first-out list of orders kept in a slab
//! (architecture, A1).
//!
//! Adding, cancelling and filling an order touch its level and its
//! neighbours only. The map by (account, nonce) is a B-tree, used for lookup
//! and for the one place that needs every order in a fixed sequence.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use gothamdex_types::batch::MarketId;

use crate::account::AccountId;
use crate::fault::Fault;
use crate::num::{Amount, Price, Qty};

const NIL: u32 = u32::MAX;

/// Prices on one side that the impact price looks at.
pub const IMPACT_LEVELS: usize = 64;

/// An order in the book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resting {
    pub account: AccountId,
    pub nonce: u64,
    pub is_buy: bool,
    pub price: Price,
    /// Lots still open.
    pub qty: Qty,
    pub flags: u8,
    /// Unix seconds.
    pub deadline: u64,
    /// Time priority: lower is earlier.
    pub seq: u64,
    /// Arrived in the micro-batch being executed. Such an order pays the
    /// taker fee if it is filled in this micro-batch.
    pub fresh: bool,
}

#[derive(Debug, Clone)]
struct Slot {
    order: Resting,
    prev: u32,
    next: u32,
    live: bool,
}

#[derive(Debug, Clone, Copy)]
struct Level {
    head: u32,
    tail: u32,
    qty: u128,
}

const EMPTY: Level = Level {
    head: NIL,
    tail: NIL,
    qty: 0,
};

/// What a fill took from one order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    /// The order as it is after the fill; `qty` is what remains.
    pub order: Resting,
    pub filled: Qty,
}

/// Result of uncrossing a book: every fill is at `price`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    pub price: Price,
    pub volume: u128,
    pub takes: Vec<Take>,
}

/// The book of one market.
#[derive(Debug, Clone)]
pub struct Book {
    market: MarketId,
    /// Price of level 0.
    low: Price,
    bids: Vec<Level>,
    asks: Vec<Level>,
    best_bid: Option<usize>,
    best_ask: Option<usize>,
    slots: Vec<Slot>,
    free: Vec<u32>,
    by_key: BTreeMap<(AccountId, u64), u32>,
}

fn at(slot: u32) -> Result<usize, Fault> {
    usize::try_from(slot).map_err(|_| Fault::Overflow)
}

impl Book {
    /// An empty book holding `ticks` prices on each side of `reference`.
    pub fn new(market: MarketId, reference: Price, ticks: u32) -> Result<Self, Fault> {
        let ticks = Price::from(ticks);
        let low = reference.saturating_sub(ticks);
        let levels = ticks
            .checked_mul(2)
            .and_then(|n| n.checked_add(1))
            .ok_or(Fault::Overflow)?;
        let levels = usize::try_from(levels).map_err(|_| Fault::Overflow)?;
        Ok(Self {
            market,
            low,
            bids: alloc::vec![EMPTY; levels],
            asks: alloc::vec![EMPTY; levels],
            best_bid: None,
            best_ask: None,
            slots: Vec::new(),
            free: Vec::new(),
            by_key: BTreeMap::new(),
        })
    }

    pub const fn market(&self) -> MarketId {
        self.market
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// Lowest and highest price the book can hold.
    pub fn range(&self) -> (Price, Price) {
        let span = Price::try_from(self.bids.len().saturating_sub(1)).unwrap_or(Price::MAX);
        (self.low, self.low.saturating_add(span))
    }

    /// Middle of the price range.
    pub fn center(&self) -> Price {
        let (low, high) = self.range();
        low.saturating_add(high.saturating_sub(low) / 2)
    }

    fn index(&self, price: Price) -> Option<usize> {
        let offset = usize::try_from(price.checked_sub(self.low)?).ok()?;
        (offset < self.bids.len()).then_some(offset)
    }

    fn price_at(&self, index: usize) -> Result<Price, Fault> {
        Price::try_from(index)
            .ok()
            .and_then(|offset| self.low.checked_add(offset))
            .ok_or(Fault::Overflow)
    }

    pub fn best_bid(&self) -> Option<Price> {
        self.best_bid.and_then(|index| self.price_at(index).ok())
    }

    pub fn best_ask(&self) -> Option<Price> {
        self.best_ask.and_then(|index| self.price_at(index).ok())
    }

    pub fn get(&self, account: AccountId, nonce: u64) -> Option<&Resting> {
        let slot = *self.by_key.get(&(account, nonce))?;
        self.slots
            .get(usize::try_from(slot).ok()?)
            .filter(|s| s.live)
            .map(|s| &s.order)
    }

    /// Every order, ascending by account and nonce.
    pub fn orders(&self) -> impl Iterator<Item = &Resting> {
        self.by_key.values().filter_map(|slot| {
            self.slots
                .get(usize::try_from(*slot).ok()?)
                .map(|s| &s.order)
        })
    }

    /// Open quantity at each price that has any, best first, at most
    /// `depth` levels: `(price, quantity)`.
    pub fn depth(&self, is_buy: bool, depth: usize) -> Vec<(Price, u128)> {
        let mut out = Vec::new();
        let levels = if is_buy { &self.bids } else { &self.asks };
        let mut next = if is_buy { self.best_bid } else { self.best_ask };
        while let Some(index) = next {
            if out.len() >= depth {
                break;
            }
            if let (Some(level), Ok(price)) = (levels.get(index), self.price_at(index))
                && level.qty > 0
            {
                out.push((price, level.qty));
            }
            next = if is_buy {
                index.checked_sub(1)
            } else {
                index.checked_add(1)
            }
            .filter(|i| *i < levels.len());
        }
        out
    }

    /// Average price at which an order worth `notional` would trade against
    /// the bids (`is_buy`) or the asks, where a lot at a tick is worth
    /// `unit`. `None` when the nearest [`IMPACT_LEVELS`] prices hold less.
    pub fn impact(&self, is_buy: bool, notional: Amount, unit: u64) -> Option<Price> {
        let mut value: Amount = 0;
        let mut lots: u128 = 0;
        for (price, qty) in self.depth(is_buy, IMPACT_LEVELS) {
            let lot = Amount::from(price).checked_mul(Amount::from(unit))?;
            if lot == 0 {
                return None;
            }
            let missing = notional.checked_sub(value)?;
            let wanted = missing.div_ceil(lot);
            let taken = wanted.min(qty);
            value = value.checked_add(taken.checked_mul(lot)?)?;
            lots = lots.checked_add(taken)?;
            if value >= notional {
                let average = value.checked_div(lots.checked_mul(Amount::from(unit))?)?;
                return Price::try_from(average).ok();
            }
        }
        None
    }

    fn levels_mut(&mut self, is_buy: bool) -> &mut Vec<Level> {
        if is_buy {
            &mut self.bids
        } else {
            &mut self.asks
        }
    }

    /// Adds an order at the back of its price level. Returns `false`, and
    /// adds nothing, when the price is outside the range of the book, the
    /// quantity is zero or the account already has an order with this nonce.
    pub fn insert(&mut self, order: Resting) -> Result<bool, Fault> {
        let Some(index) = self.index(order.price) else {
            return Ok(false);
        };
        let key = (order.account, order.nonce);
        if order.qty == 0 || self.by_key.contains_key(&key) {
            return Ok(false);
        }
        let is_buy = order.is_buy;
        let qty = u128::from(order.qty);
        let slot = match self.free.pop() {
            Some(slot) => slot,
            None => {
                let slot = u32::try_from(self.slots.len()).map_err(|_| Fault::Overflow)?;
                if slot == NIL {
                    return Err(Fault::Overflow);
                }
                self.slots.push(Slot {
                    order: order.clone(),
                    prev: NIL,
                    next: NIL,
                    live: false,
                });
                slot
            }
        };
        let tail = {
            let level = self
                .levels_mut(is_buy)
                .get_mut(index)
                .ok_or(Fault::Corrupt("level"))?;
            let tail = level.tail;
            level.tail = slot;
            if tail == NIL {
                level.head = slot;
            }
            level.qty = level.qty.checked_add(qty).ok_or(Fault::Overflow)?;
            tail
        };
        if tail != NIL {
            self.slots
                .get_mut(at(tail)?)
                .ok_or(Fault::Corrupt("tail"))?
                .next = slot;
        }
        *self
            .slots
            .get_mut(at(slot)?)
            .ok_or(Fault::Corrupt("slot"))? = Slot {
            order,
            prev: tail,
            next: NIL,
            live: true,
        };
        self.by_key.insert(key, slot);
        if is_buy {
            if self.best_bid.is_none_or(|best| index > best) {
                self.best_bid = Some(index);
            }
        } else if self.best_ask.is_none_or(|best| index < best) {
            self.best_ask = Some(index);
        }
        Ok(true)
    }

    /// Takes an order out of the book.
    pub fn remove(&mut self, account: AccountId, nonce: u64) -> Result<Option<Resting>, Fault> {
        let Some(slot) = self.by_key.get(&(account, nonce)).copied() else {
            return Ok(None);
        };
        self.unlink(slot).map(Some)
    }

    fn unlink(&mut self, slot: u32) -> Result<Resting, Fault> {
        let (order, prev, next) = {
            let entry = self
                .slots
                .get_mut(at(slot)?)
                .ok_or(Fault::Corrupt("slot"))?;
            if !entry.live {
                return Err(Fault::Corrupt("dead slot"));
            }
            entry.live = false;
            (entry.order.clone(), entry.prev, entry.next)
        };
        let index = self.index(order.price).ok_or(Fault::Corrupt("price"))?;
        if prev != NIL {
            self.slots
                .get_mut(at(prev)?)
                .ok_or(Fault::Corrupt("prev"))?
                .next = next;
        }
        if next != NIL {
            self.slots
                .get_mut(at(next)?)
                .ok_or(Fault::Corrupt("next"))?
                .prev = prev;
        }
        let emptied = {
            let level = self
                .levels_mut(order.is_buy)
                .get_mut(index)
                .ok_or(Fault::Corrupt("level"))?;
            if prev == NIL {
                level.head = next;
            }
            if next == NIL {
                level.tail = prev;
            }
            level.qty = level
                .qty
                .checked_sub(u128::from(order.qty))
                .ok_or(Fault::Corrupt("level qty"))?;
            level.head == NIL
        };
        self.by_key.remove(&(order.account, order.nonce));
        self.free.push(slot);
        if emptied {
            self.settle_best(order.is_buy, index);
        }
        Ok(order)
    }

    /// After the level at `index` emptied: moves the best price on if it was
    /// the best.
    fn settle_best(&mut self, is_buy: bool, index: usize) {
        if is_buy {
            if self.best_bid == Some(index) {
                self.best_bid = (0..index)
                    .rev()
                    .find(|i| self.bids.get(*i).is_some_and(|l| l.head != NIL));
            }
        } else if self.best_ask == Some(index) {
            let end = self.asks.len();
            self.best_ask = (index.saturating_add(1)..end)
                .find(|i| self.asks.get(*i).is_some_and(|l| l.head != NIL));
        }
    }

    /// Fills up to `want` lots from the front of one level, first come first
    /// served. Returns what was filled.
    fn fill_level(
        &mut self,
        is_buy: bool,
        index: usize,
        want: u128,
        takes: &mut Vec<Take>,
    ) -> Result<u128, Fault> {
        let mut left = want;
        while left > 0 {
            let head = self
                .levels_mut(is_buy)
                .get(index)
                .ok_or(Fault::Corrupt("level"))?
                .head;
            if head == NIL {
                break;
            }
            let open = self
                .slots
                .get(at(head)?)
                .ok_or(Fault::Corrupt("head"))?
                .order
                .qty;
            if u128::from(open) <= left {
                let mut order = self.unlink(head)?;
                order.qty = 0;
                left = left.checked_sub(u128::from(open)).ok_or(Fault::Overflow)?;
                takes.push(Take {
                    order,
                    filled: open,
                });
            } else {
                let filled = Qty::try_from(left).map_err(|_| Fault::Overflow)?;
                let entry = self
                    .slots
                    .get_mut(at(head)?)
                    .ok_or(Fault::Corrupt("head"))?;
                entry.order.qty = open.checked_sub(filled).ok_or(Fault::Overflow)?;
                let order = entry.order.clone();
                let level = self
                    .levels_mut(is_buy)
                    .get_mut(index)
                    .ok_or(Fault::Corrupt("level"))?;
                level.qty = level
                    .qty
                    .checked_sub(left)
                    .ok_or(Fault::Corrupt("level qty"))?;
                left = 0;
                takes.push(Take { order, filled });
            }
        }
        want.checked_sub(left).ok_or(Fault::Overflow)
    }

    /// Matches everything that crosses at one price (architecture, "Khớp
    /// lệnh theo lô").
    ///
    /// The price is the one at which the most lots trade. Among several, the
    /// one nearest to `reference`, then the lower. Bids are served from the
    /// highest price down and asks from the lowest up, within a price in
    /// time priority, until the volume is used up; so when one side is
    /// larger, its worst-priced and latest orders stay open.
    pub fn uncross(&mut self, reference: Price) -> Result<Option<Cleared>, Fault> {
        let (Some(low), Some(high)) = (self.best_ask, self.best_bid) else {
            return Ok(None);
        };
        if low > high {
            return Ok(None);
        }
        // Supply at or below each price, from the best ask up.
        let mut supply = Vec::new();
        let mut sum = 0_u128;
        for index in low..=high {
            let qty = self.asks.get(index).ok_or(Fault::Corrupt("ask level"))?.qty;
            sum = sum.checked_add(qty).ok_or(Fault::Overflow)?;
            supply.push(sum);
        }
        // Demand at or above each price, from the best bid down.
        let mut best: Option<(u128, Price, usize)> = None;
        let mut demand = 0_u128;
        for index in (low..=high).rev() {
            let qty = self.bids.get(index).ok_or(Fault::Corrupt("bid level"))?.qty;
            demand = demand.checked_add(qty).ok_or(Fault::Overflow)?;
            let offset = index.checked_sub(low).ok_or(Fault::Overflow)?;
            let volume = demand.min(*supply.get(offset).ok_or(Fault::Corrupt("supply"))?);
            let distance = self.price_at(index)?.abs_diff(reference);
            // Going down in price: a tie in volume and distance goes to the
            // lower price, the one seen later.
            let better = best.is_none_or(|(v, d, _)| volume > v || (volume == v && distance <= d));
            if better {
                best = Some((volume, distance, index));
            }
        }
        let Some((volume, _, index)) = best else {
            return Ok(None);
        };
        if volume == 0 {
            return Ok(None);
        }
        let price = self.price_at(index)?;
        let mut takes = Vec::new();
        let mut left = volume;
        let mut level = Some(high);
        while let Some(i) = level.filter(|_| left > 0) {
            let filled = self.fill_level(true, i, left, &mut takes)?;
            left = left.checked_sub(filled).ok_or(Fault::Overflow)?;
            level = i.checked_sub(1).filter(|next| *next >= index);
        }
        if left != 0 {
            return Err(Fault::Corrupt("bids short of the volume"));
        }
        left = volume;
        level = Some(low);
        while let Some(i) = level.filter(|_| left > 0) {
            let filled = self.fill_level(false, i, left, &mut takes)?;
            left = left.checked_sub(filled).ok_or(Fault::Overflow)?;
            level = i.checked_add(1).filter(|next| *next <= index);
        }
        if left != 0 {
            return Err(Fault::Corrupt("asks short of the volume"));
        }
        Ok(Some(Cleared {
            price,
            volume,
            takes,
        }))
    }

    /// Marks every order as resting from an earlier micro-batch.
    pub fn age(&mut self) {
        for slot in &mut self.slots {
            slot.order.fresh = false;
        }
    }

    /// Moves the price range to be centred on `reference`. Orders that no
    /// longer fit are taken out and returned.
    pub fn recenter(&mut self, reference: Price, ticks: u32) -> Result<Vec<Resting>, Fault> {
        let mut kept: Vec<Resting> = self.orders().cloned().collect();
        kept.sort_by_key(|order| order.seq);
        let mut fresh = Self::new(self.market, reference, ticks)?;
        let mut dropped = Vec::new();
        for order in kept {
            if !fresh.insert(order.clone())? {
                dropped.push(order);
            }
        }
        *self = fresh;
        Ok(dropped)
    }
}
