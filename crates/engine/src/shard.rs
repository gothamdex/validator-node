//! A shard: the books of its markets and the matching of one micro-batch.
//!
//! A shard knows no balance and no position. It is handed the orders the
//! settlement accepted and matches exactly those, so shards can run side by
//! side and their results be applied to the accounts in a fixed order.
//!
//! Within a micro-batch (architecture, "Khớp lệnh theo lô"), after the
//! orders of a market that was closed have left:
//!
//! 1. orders past their deadline leave;
//! 2. cancels;
//! 3. post-only orders, which rest or are refused;
//! 4. all other orders join the book;
//! 5. each market that got orders is uncrossed at one price;
//! 6. what is left of immediate-or-cancel orders leaves.
//!
//! So a cancel always wins against an order of the same micro-batch, and
//! the place the proposer gave an order inside the micro-batch changes
//! nothing.
//!
//! Of the configuration a shard reads only what never changes once a
//! market is listed (its unit and impact notional) and the size of a book.
//! Everything else it needs comes in the package, so two nodes that execute
//! a package at different times get the same outcome.

use alloc::collections::btree_map::Entry;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use alloy_primitives::{B256, Keccak256};
use gothamdex_types::batch::{MarketId, ShardId};
use gothamdex_types::eip712::order_flags;

use crate::account::Accounts;
use crate::book::{Book, Resting};
use crate::fault::Fault;
use crate::flow::{Accepted, CloseReason, Closed, Fill, OrderKey, Outcome, Package, Top, Trade};
use crate::market::{Config, Prices};
use crate::num::Price;

/// Orders by the second in which they expire.
///
/// A sorted map in place of the timing wheel of the architecture (B3): the
/// same orders leave at the same micro-batch, with less to get wrong. An
/// entry whose order is gone is skipped when its second comes.
#[derive(Debug, Clone, Default)]
struct Expiries {
    by_deadline: BTreeMap<u64, Vec<OrderKey>>,
}

impl Expiries {
    fn add(&mut self, deadline: u64, key: OrderKey) {
        self.by_deadline.entry(deadline).or_default().push(key);
    }

    /// Orders whose deadline is before `now`, in seconds.
    fn due(&mut self, now: u64) -> Vec<OrderKey> {
        let later = self.by_deadline.split_off(&now);
        let due = core::mem::replace(&mut self.by_deadline, later);
        due.into_values().flatten().collect()
    }
}

/// The books of one shard.
#[derive(Debug, Clone)]
pub struct Shard {
    id: ShardId,
    books: BTreeMap<MarketId, Book>,
    expiries: Expiries,
}

impl Shard {
    pub fn new(id: ShardId) -> Self {
        Self {
            id,
            books: BTreeMap::new(),
            expiries: Expiries::default(),
        }
    }

    pub const fn id(&self) -> ShardId {
        self.id
    }

    pub fn book(&self, market: MarketId) -> Option<&Book> {
        self.books.get(&market)
    }

    pub fn markets(&self) -> impl Iterator<Item = MarketId> + '_ {
        self.books.keys().copied()
    }

    /// Hands a market over: its book leaves this shard as it is.
    pub fn take_book(&mut self, market: MarketId) -> Option<Book> {
        self.books.remove(&market)
    }

    /// Takes a market over with the book the other shard left.
    pub fn put_book(&mut self, book: Book) {
        for order in book.orders() {
            let key = OrderKey {
                account: order.account,
                market: book.market(),
                nonce: order.nonce,
            };
            self.expiries.add(order.deadline, key);
        }
        self.books.insert(book.market(), book);
    }

    /// Hash of every open order of the shard: `Executed::book_root`.
    ///
    /// Recomputed in full each time. A tree that is updated in place can
    /// replace it once books are large enough for this to show in the
    /// profile; the value then changes with the format version.
    pub fn book_root(&self) -> B256 {
        let mut hasher = Keccak256::new();
        for (market, book) in &self.books {
            // Where the price range of a book lies decides which orders it
            // can hold, so it is part of the state.
            hasher.update(market.to_le_bytes());
            hasher.update(book.range().0.to_le_bytes());
            hasher.update(u64::try_from(book.len()).unwrap_or(u64::MAX).to_le_bytes());
            for order in book.orders() {
                hasher.update(order.account.to_le_bytes());
                hasher.update(order.nonce.to_le_bytes());
                hasher.update([u8::from(order.is_buy), order.flags]);
                hasher.update(order.price.to_le_bytes());
                hasher.update(order.qty.to_le_bytes());
                hasher.update(order.deadline.to_le_bytes());
                hasher.update(order.seq.to_le_bytes());
            }
        }
        hasher.finalize()
    }

    fn book_for(
        &mut self,
        market: MarketId,
        prices: &Prices,
        config: &Config,
    ) -> Result<Option<&mut Book>, Fault> {
        match self.books.entry(market) {
            Entry::Occupied(entry) => Ok(Some(entry.into_mut())),
            Entry::Vacant(entry) => {
                let Some(reference) = prices.get(&market).copied() else {
                    return Ok(None);
                };
                Ok(Some(entry.insert(Book::new(
                    market,
                    reference,
                    config.params.book_ticks,
                )?)))
            }
        }
    }

    fn close(
        &mut self,
        key: OrderKey,
        reason: CloseReason,
        closed: &mut Vec<Closed>,
    ) -> Result<(), Fault> {
        if let Some(book) = self.books.get_mut(&key.market)
            && let Some(order) = book.remove(key.account, key.nonce)?
        {
            closed.push(Closed {
                key,
                reason,
                left: order.qty,
            });
        }
        Ok(())
    }

    /// Matches one micro-batch.
    pub fn execute(&mut self, package: &Package, config: &Config) -> Result<Outcome, Fault> {
        if package.shard != self.id {
            return Err(Fault::Input("package of another shard"));
        }
        let mut closed = Vec::new();
        let mut fills = Vec::new();
        let mut trades = Vec::new();
        let ticks = config.params.book_ticks;

        // Markets that were closed: their orders leave first.
        for purge in &package.purges {
            let keys: Vec<OrderKey> = self
                .books
                .get(&purge.market)
                .map(|book| {
                    book.orders()
                        .filter(|order| purge.all || order.flags & order_flags::REDUCE_ONLY == 0)
                        .map(|order| OrderKey {
                            account: order.account,
                            market: purge.market,
                            nonce: order.nonce,
                        })
                        .collect()
                })
                .unwrap_or_default();
            for key in keys {
                self.close(key, CloseReason::MarketClosed, &mut closed)?;
            }
        }

        // A book follows its reference price. Orders left outside leave.
        for (market, reference) in &package.prices {
            let Some(book) = self.books.get_mut(market) else {
                continue;
            };
            if book.center().abs_diff(*reference) > Price::from(ticks / 2) {
                for order in book.recenter(*reference, ticks)? {
                    let key = OrderKey {
                        account: order.account,
                        market: *market,
                        nonce: order.nonce,
                    };
                    closed.push(Closed {
                        key,
                        reason: CloseReason::OutOfRange,
                        left: order.qty,
                    });
                }
            }
        }

        // 1. Deadlines. An order is good through the second of its deadline.
        let now = package.time_ms / 1_000;
        for key in self.expiries.due(now) {
            let expired = self
                .books
                .get(&key.market)
                .and_then(|book| book.get(key.account, key.nonce))
                .is_some_and(|order| order.deadline < now);
            if expired {
                self.close(key, CloseReason::Expired, &mut closed)?;
            }
        }

        // 2. Cancels.
        for key in &package.cancels {
            self.close(*key, CloseReason::Cancelled, &mut closed)?;
        }

        // 3. Post-only orders, then 4. the others.
        let mut touched = BTreeSet::new();
        let post_only = |order: &&Accepted| order.flags & order_flags::POST_ONLY != 0;
        let first = package.orders.iter().filter(post_only);
        let second = package.orders.iter().filter(|order| !post_only(order));
        for order in first.chain(second) {
            let key = order.key;
            let rests = post_only(&order);
            let Some(book) = self.book_for(key.market, &package.prices, config)? else {
                closed.push(Closed {
                    key,
                    reason: CloseReason::OutOfRange,
                    left: order.qty,
                });
                continue;
            };
            if rests {
                let crosses = if order.is_buy {
                    book.best_ask().is_some_and(|ask| order.price >= ask)
                } else {
                    book.best_bid().is_some_and(|bid| order.price <= bid)
                };
                if crosses {
                    closed.push(Closed {
                        key,
                        reason: CloseReason::PostOnlyCross,
                        left: order.qty,
                    });
                    continue;
                }
            }
            let resting = Resting {
                account: key.account,
                nonce: key.nonce,
                is_buy: order.is_buy,
                price: order.price,
                qty: order.qty,
                flags: order.flags,
                deadline: order.deadline,
                seq: order.seq,
                fresh: !rests,
            };
            if book.insert(resting)? {
                self.expiries.add(order.deadline, key);
                touched.insert(key.market);
            } else {
                closed.push(Closed {
                    key,
                    reason: CloseReason::OutOfRange,
                    left: order.qty,
                });
            }
        }

        // 5. One price for each market that got orders.
        for market in &touched {
            let Some(book) = self.books.get_mut(market) else {
                continue;
            };
            let reference = package
                .prices
                .get(market)
                .copied()
                .unwrap_or_else(|| book.center());
            if let Some(cleared) = book.uncross(reference)? {
                for take in cleared.takes {
                    fills.push(Fill {
                        key: OrderKey {
                            account: take.order.account,
                            market: *market,
                            nonce: take.order.nonce,
                        },
                        is_buy: take.order.is_buy,
                        price: cleared.price,
                        qty: take.filled,
                        maker: !take.order.fresh,
                        left: take.order.qty,
                    });
                }
                trades.push(Trade {
                    market: *market,
                    price: cleared.price,
                    volume: cleared.volume,
                });
            }
        }

        // 6. Immediate-or-cancel orders do not rest.
        for order in &package.orders {
            if order.flags & order_flags::IOC != 0 {
                self.close(order.key, CloseReason::IocRemainder, &mut closed)?;
            }
        }
        for market in &touched {
            if let Some(book) = self.books.get_mut(market) {
                book.age();
            }
        }

        let mut tops = Vec::with_capacity(self.books.len());
        for (market, book) in &self.books {
            let (impact_bid, impact_ask) = config.market(*market).map_or((0, 0), |spec| {
                (
                    book.impact(true, spec.impact_notional, spec.unit)
                        .unwrap_or(0),
                    book.impact(false, spec.impact_notional, spec.unit)
                        .unwrap_or(0),
                )
            });
            tops.push(Top {
                market: *market,
                bid: book.best_bid().unwrap_or(0),
                ask: book.best_ask().unwrap_or(0),
                impact_bid,
                impact_ask,
            });
        }

        Ok(Outcome {
            shard: package.shard,
            start: package.start,
            height: package.height,
            fills,
            closed,
            trades,
            tops,
        })
    }

    /// The reference price each book was last centred on. Stored with a
    /// snapshot, because a book built again around another price would hold
    /// other orders.
    pub fn centers(&self) -> BTreeMap<MarketId, Price> {
        self.books
            .iter()
            .map(|(market, book)| (*market, book.center()))
            .collect()
    }

    /// Builds the books again from the open orders the accounts hold: after
    /// a restart from a snapshot, and after a reset of the shard. The
    /// accounts must hold no order of a micro-batch that was not settled.
    /// `centers` is what [`Shard::centers`] gave when the snapshot was taken;
    /// it names every book the shard had, empty ones too.
    pub fn rebuild(
        id: ShardId,
        accounts: &Accounts,
        centers: &BTreeMap<MarketId, Price>,
        config: &Config,
    ) -> Result<Self, Fault> {
        let mut shard = Self::new(id);
        let prices: &Prices = centers;
        let markets: BTreeSet<MarketId> = centers.keys().copied().collect();
        for (market, center) in centers {
            shard.books.insert(
                *market,
                Book::new(*market, *center, config.params.book_ticks)?,
            );
        }
        let mut orders = Vec::new();
        for (number, account) in accounts.iter().enumerate() {
            let number = u32::try_from(number).map_err(|_| Fault::Overflow)?;
            for order in &account.orders {
                if markets.contains(&order.market) {
                    orders.push((number, order));
                }
            }
        }
        orders.sort_by_key(|(_, order)| order.seq);
        for (account, order) in orders {
            let key = OrderKey {
                account,
                market: order.market,
                nonce: order.nonce,
            };
            let Some(book) = shard.book_for(order.market, prices, config)? else {
                return Err(Fault::Input("open order in a market without a price"));
            };
            let resting = Resting {
                account,
                nonce: order.nonce,
                is_buy: order.is_buy,
                price: order.price,
                qty: order.qty,
                flags: order.flags,
                deadline: order.deadline,
                seq: order.seq,
                fresh: false,
            };
            if !book.insert(resting)? {
                return Err(Fault::Input("open order outside the range of its book"));
            }
            shard.expiries.add(order.deadline, key);
        }
        Ok(shard)
    }
}
