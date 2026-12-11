//! What passes between the settlement and a shard for one micro-batch
//! (`spec/decisions/0003`, point 3):
//!
//! 1. the settlement checks every message of the micro-batch against the
//!    accounts and reserves margin: [`Package`];
//! 2. the shard matches exactly what the package holds: [`Outcome`];
//! 3. the settlement applies the outcome to the accounts.
//!
//! Both are computed by every node from decided data, so neither travels in
//! a consensus message: the outcome is signed as its hash
//! (`Executed::result_root`).

use alloc::vec::Vec;

use alloy_primitives::{B256, keccak256};
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::batch::{MarketId, ShardId};

use crate::account::AccountId;
use crate::market::Prices;
use crate::num::{Price, Qty};

/// Names an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
pub struct OrderKey {
    pub account: AccountId,
    pub market: MarketId,
    pub nonce: u64,
}

/// An order the settlement accepted and reserved margin for.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Accepted {
    pub key: OrderKey,
    pub is_buy: bool,
    pub price: Price,
    pub qty: Qty,
    pub flags: u8,
    /// Unix seconds.
    pub deadline: u64,
    /// Time priority in the book. Within a micro-batch it follows the hash
    /// of the signed message, not the place the proposer gave the order.
    pub seq: u64,
}

/// What a shard is to do for one micro-batch.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Package {
    pub shard: ShardId,
    pub start: u32,
    pub height: u64,
    pub time_ms: u64,
    /// Orders to take out before anything else: cancels by users, and
    /// orders the settlement closes (cancel-all, reduce-only orders that no
    /// longer reduce).
    pub cancels: Vec<OrderKey>,
    /// Ascending by `seq`.
    pub orders: Vec<Accepted>,
    /// Reference price of every market of the shard that has one.
    pub prices: Prices,
    /// Markets whose books are emptied before anything else, because the
    /// market was closed.
    pub purges: Vec<Purge>,
}

/// A market that takes no orders as before, so orders resting in its book
/// leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Purge {
    pub market: MarketId,
    /// Every order leaves (the market is settled), or only those that are
    /// not reduce-only (the market is being wound down).
    pub all: bool,
}

/// Lots of one order that traded.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Fill {
    pub key: OrderKey,
    pub is_buy: bool,
    pub price: Price,
    pub qty: Qty,
    /// The order was resting before this micro-batch.
    pub maker: bool,
    /// Lots of the order still open after the fill.
    pub left: Qty,
}

/// Why an order left the book without being filled completely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum CloseReason {
    Cancelled = 0,
    /// Its deadline passed.
    Expired = 1,
    /// Immediate-or-cancel: what did not trade in its micro-batch.
    IocRemainder = 2,
    /// Post-only, and it would have traded on arrival.
    PostOnlyCross = 3,
    /// Its price is outside the range the book holds.
    OutOfRange = 4,
    /// Its market stopped taking such orders.
    MarketClosed = 5,
}

/// An order that left the book with lots unfilled.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Closed {
    pub key: OrderKey,
    pub reason: CloseReason,
    /// Lots that were open.
    pub left: Qty,
}

/// What traded in one market in one micro-batch.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Trade {
    pub market: MarketId,
    pub price: Price,
    pub volume: u128,
}

/// The best prices of a book after a micro-batch. A price of zero stands
/// for none.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Top {
    pub market: MarketId,
    pub bid: Price,
    pub ask: Price,
    /// Average price a sale of the market's impact notional would get.
    pub impact_bid: Price,
    /// Average price a purchase of the market's impact notional would pay.
    pub impact_ask: Price,
}

/// What a shard did for one micro-batch.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Outcome {
    pub shard: ShardId,
    pub start: u32,
    pub height: u64,
    pub fills: Vec<Fill>,
    pub closed: Vec<Closed>,
    pub trades: Vec<Trade>,
    /// One for each book of the shard, ascending by market.
    pub tops: Vec<Top>,
}

impl Outcome {
    /// What the voters of the shard sign as `Executed::result_root`.
    pub fn root(&self) -> B256 {
        keccak256(borsh::to_vec(self).unwrap_or_default())
    }
}
