//! Account state: what the settlement keeps for every account, and what goes
//! into the state tree.
//!
//! The tree is keyed by `keccak256(address)` (`spec/decisions/0002`), and a
//! leaf is the borsh encoding of [`Account`]. The number an account gets here
//! ([`AccountId`]) is not part of the state: it is the order of first
//! deposits, kept in memory so that books and fills name an account in four
//! bytes.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use alloy_primitives::Address;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::batch::MarketId;

use crate::market::{Params, TokenId};
use crate::num::{self, Amount, Overflow, Price, Qty, Signed, Size};
use crate::perp::{FUNDING_SCALE, Sums};

/// Position of an account in the in-memory list.
pub type AccountId = u32;

/// Nonces an account remembers.
pub const NONCE_WINDOW: usize = 64;

/// A position in a perp market.
///
/// `cost` is what the lots were bought for less what lots were sold for, in
/// the settlement token. Profit and loss at a price is `value(size) - cost`,
/// exactly, with no average price and no rounding. When `size` returns to
/// zero, `-cost` is the realized result and the position is removed.
///
/// Funding is paid into `cost` whenever the position changes: `funding` is
/// the funding sum of its side (`perp::MarketState`) it last paid at.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Position {
    pub market: MarketId,
    pub size: Size,
    pub cost: Signed,
    pub funding: Signed,
}

impl Position {
    /// Funding the position owes since it last paid; negative when it is
    /// owed. `sums` are the funding sums of its market.
    pub fn funding_due(&self, sums: Sums) -> Result<Signed, Overflow> {
        let moved = num::ssub(sums.of(self.size), self.funding)?;
        num::sdiv_up(num::smul(Signed::from(self.size), moved)?, FUNDING_SCALE)
    }

    /// Pays what is due into `cost`.
    fn pay_funding(&mut self, sums: Sums) -> Result<(), Overflow> {
        let due = self.funding_due(sums)?;
        self.cost = num::sadd(self.cost, due)?;
        self.funding = sums.of(self.size);
        Ok(())
    }
}

/// An order that was accepted and is not known to be closed.
///
/// The settlement learns of fills one round after the shard, so `qty` is what
/// was open at the last settled micro-batch: an upper bound, which is the
/// safe side for margin.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct OpenOrder {
    pub market: MarketId,
    pub nonce: u64,
    pub is_buy: bool,
    pub price: Price,
    pub qty: Qty,
    pub flags: u8,
    /// Unix seconds.
    pub deadline: u64,
    /// Time priority in the book: lower is earlier.
    pub seq: u64,
}

/// The highest nonces an account has used.
///
/// A nonce is accepted once: when it is not remembered and, once the memory
/// is full, is above the lowest remembered one. Nonces need not be
/// consecutive, so a client can send in parallel and use a clock.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Nonces {
    /// Ascending.
    recent: Vec<u64>,
}

impl Nonces {
    pub fn is_free(&self, nonce: u64) -> bool {
        if self.recent.binary_search(&nonce).is_ok() {
            return false;
        }
        match self.recent.first() {
            Some(lowest) if self.recent.len() >= NONCE_WINDOW => nonce > *lowest,
            _ => true,
        }
    }

    /// Marks a nonce used. Returns whether it was free.
    pub fn burn(&mut self, nonce: u64) -> bool {
        if !self.is_free(nonce) {
            return false;
        }
        let at = self.recent.partition_point(|used| *used < nonce);
        self.recent.insert(at, nonce);
        if self.recent.len() > NONCE_WINDOW {
            self.recent.remove(0);
        }
        true
    }
}

/// A stop that waits for the mark price of its market to reach its trigger
/// price (`eip712::Stop`).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Trigger {
    pub market: MarketId,
    pub nonce: u64,
    pub is_buy: bool,
    pub trigger_price: Price,
    /// Triggered at or above the trigger price; otherwise at or below.
    pub above: bool,
    /// Limit price of the order it places.
    pub price: Price,
    pub qty: Qty,
    pub flags: u8,
    pub epoch: u32,
    /// Unix seconds.
    pub deadline: u64,
}

/// How many orders an account may still place (`Params::orders_per_round_*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Allowance {
    pub left: u32,
    /// Round the allowance was last refilled in.
    pub round: u64,
}

/// One account.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Account {
    pub address: Address,
    /// Balance per token, in its smallest unit. Only the settlement token
    /// can be negative, when a loss is covered by other margin.
    pub balances: BTreeMap<TokenId, Signed>,
    pub nonces: Nonces,
    /// Orders signed for a lower epoch are void (cancel-all).
    pub cancel_epoch: u32,
    /// Ascending by market. At most `Params::max_positions`.
    pub positions: Vec<Position>,
    /// Shares of the LP vault the account holds; for the account of the
    /// vault itself, every share there is. Kept right after the positions,
    /// where the escape hatch on L1 reads it.
    pub lp_shares: u128,
    /// Ascending by nonce. At most `Params::max_orders`.
    pub orders: Vec<OpenOrder>,
    pub allowance: Allowance,
    /// Keys allowed to sign for the account. Reserved: always empty.
    pub agents: Vec<Address>,
    /// Shares of the LP vault the account asked to be paid for and still
    /// holds.
    pub lp_locked: u128,
    /// Ascending by nonce. At most `Params::max_triggers`.
    pub triggers: Vec<Trigger>,
    /// What the account traded in the last days, which sets its fees.
    pub volume: Window,
    /// Who referred the account. Set once and kept for good.
    pub referrer: Option<Address>,
    /// Of what a referral pays, the share this account keeps when it is
    /// the one who referred, in basis points; the rest goes to whoever it
    /// referred. `None` until the account chose, which counts as
    /// [`REFERRER_SHARE_BPS`].
    pub referral_share_bps: Option<u16>,
    /// Orders placed and fills had on one day.
    pub activity: Activity,
}

/// Days a [`Window`] looks back, the day it is asked for included.
pub const WINDOW_DAYS: u64 = 14;

/// What a referrer keeps of a referral when it never chose: two thirds.
pub const REFERRER_SHARE_BPS: u16 = 6_667;

/// What was traded on one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Day {
    /// Unix time over the length of a day.
    pub day: u64,
    /// Value of every trade, in the settlement token; a spot trade counts
    /// twice.
    pub traded: Amount,
    /// Value of the trades whose order was resting, each counted once.
    pub made: Amount,
}

/// Volume of the last [`WINDOW_DAYS`] days, one entry for each day that
/// had any. Days that fell out stay until the next trade drops them.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Window {
    /// Ascending by day.
    days: Vec<Day>,
}

impl Window {
    pub fn add(&mut self, day: u64, traded: Amount, made: Amount) -> Result<(), Overflow> {
        if traded == 0 && made == 0 {
            return Ok(());
        }
        self.days
            .retain(|at| at.day.saturating_add(WINDOW_DAYS) > day);
        match self.days.last_mut() {
            // Time does not run back; a day that is ahead still takes
            // the sum, so the entries stay ascending.
            Some(last) if last.day >= day => {
                last.traded = num::add(last.traded, traded)?;
                last.made = num::add(last.made, made)?;
            }
            _ => self.days.push(Day { day, traded, made }),
        }
        Ok(())
    }

    /// What was traded and what was made in the window that ends with
    /// `day`.
    pub fn sums(&self, day: u64) -> Result<(Amount, Amount), Overflow> {
        let mut traded: Amount = 0;
        let mut made: Amount = 0;
        for at in &self.days {
            if at.day.saturating_add(WINDOW_DAYS) > day {
                traded = num::add(traded, at.traded)?;
                made = num::add(made, at.made)?;
            }
        }
        Ok((traded, made))
    }
}

/// Orders an account placed and fills it had on one day, for the fee on
/// orders that do not trade.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Activity {
    pub day: u64,
    pub orders: u32,
    pub fills: u32,
}

impl Activity {
    /// The counts of `day`, which start at zero when the day is new.
    pub fn on(&mut self, day: u64) -> &mut Self {
        if self.day != day {
            *self = Self {
                day,
                orders: 0,
                fills: 0,
            };
        }
        self
    }
}

impl Account {
    pub fn new(address: Address) -> Self {
        Self {
            address,
            balances: BTreeMap::new(),
            nonces: Nonces::default(),
            cancel_epoch: 0,
            positions: Vec::new(),
            lp_shares: 0,
            orders: Vec::new(),
            allowance: Allowance::default(),
            agents: Vec::new(),
            lp_locked: 0,
            triggers: Vec::new(),
            volume: Window::default(),
            referrer: None,
            referral_share_bps: None,
            activity: Activity::default(),
        }
    }

    pub fn balance(&self, token: TokenId) -> Signed {
        self.balances.get(&token).copied().unwrap_or(0)
    }

    /// Adds to a balance, or takes from it when `delta` is negative. A
    /// balance of zero is not stored, so equal states have equal leaves.
    pub fn credit(&mut self, token: TokenId, delta: Signed) -> Result<(), Overflow> {
        let balance = num::sadd(self.balance(token), delta)?;
        if balance == 0 {
            self.balances.remove(&token);
        } else {
            self.balances.insert(token, balance);
        }
        Ok(())
    }

    pub fn position(&self, market: MarketId) -> Option<&Position> {
        let at = self
            .positions
            .binary_search_by_key(&market, |p| p.market)
            .ok()?;
        self.positions.get(at)
    }

    pub fn size(&self, market: MarketId) -> Size {
        self.position(market).map_or(0, |p| p.size)
    }

    /// Closes the position in `market` at `price`, where a lot at a tick is
    /// worth `unit`: funding due is paid and the result goes to the
    /// balance. Returns the lots it held.
    pub fn close_position(
        &mut self,
        market: MarketId,
        price: Price,
        unit: u64,
        settlement_token: TokenId,
        sums: Sums,
    ) -> Result<Size, Overflow> {
        let Ok(at) = self.positions.binary_search_by_key(&market, |p| p.market) else {
            return Ok(0);
        };
        let mut position = self.positions.remove(at);
        position.pay_funding(sums)?;
        let value = num::signed(num::notional(price, position.size.unsigned_abs(), unit)?)?;
        let value = if position.size < 0 {
            value.checked_neg().ok_or(Overflow)?
        } else {
            value
        };
        self.credit(settlement_token, num::ssub(value, position.cost)?)?;
        Ok(position.size)
    }

    pub fn order(&self, nonce: u64) -> Option<&OpenOrder> {
        let at = self.orders.binary_search_by_key(&nonce, |o| o.nonce).ok()?;
        self.orders.get(at)
    }

    pub fn order_mut(&mut self, nonce: u64) -> Option<&mut OpenOrder> {
        let at = self.orders.binary_search_by_key(&nonce, |o| o.nonce).ok()?;
        self.orders.get_mut(at)
    }

    /// Records an accepted order. The caller has checked the limit.
    pub fn insert_order(&mut self, order: OpenOrder) {
        let at = self.orders.partition_point(|o| o.nonce < order.nonce);
        self.orders.insert(at, order);
    }

    pub fn remove_order(&mut self, nonce: u64) -> Option<OpenOrder> {
        let at = self.orders.binary_search_by_key(&nonce, |o| o.nonce).ok()?;
        Some(self.orders.remove(at))
    }

    /// Whether one more order fits.
    pub fn insert_trigger(&mut self, trigger: Trigger) {
        let at = self.triggers.partition_point(|t| t.nonce < trigger.nonce);
        self.triggers.insert(at, trigger);
    }

    pub fn remove_trigger(&mut self, nonce: u64) -> Option<Trigger> {
        let at = self
            .triggers
            .binary_search_by_key(&nonce, |t| t.nonce)
            .ok()?;
        Some(self.triggers.remove(at))
    }

    pub fn has_order_slot(&self, params: &Params) -> bool {
        u32::try_from(self.orders.len()).is_ok_and(|open| open < params.max_orders)
    }

    /// Whether a position in `market` exists or one more fits. Open orders
    /// in other markets count: each of them can become a position.
    pub fn has_position_slot(&self, market: MarketId, params: &Params) -> bool {
        let mut markets: BTreeSet<MarketId> = self.positions.iter().map(|p| p.market).collect();
        markets.extend(self.orders.iter().map(|o| o.market));
        markets.contains(&market)
            || u32::try_from(markets.len()).is_ok_and(|held| held < params.max_positions)
    }

    /// Applies a fill to the position: `qty` lots bought or sold for
    /// `value` of the settlement token. Funding due is paid first, at the
    /// funding sums of the market. When the position
    /// closes, its result goes to the balance.
    pub fn apply_fill(
        &mut self,
        market: MarketId,
        is_buy: bool,
        qty: Qty,
        value: Signed,
        settlement_token: TokenId,
        sums: Sums,
    ) -> Result<(), Overflow> {
        let paid = if is_buy {
            value
        } else {
            value.checked_neg().ok_or(Overflow)?
        };
        let at = match self.positions.binary_search_by_key(&market, |p| p.market) {
            Ok(at) => at,
            Err(at) => {
                self.positions.insert(
                    at,
                    Position {
                        market,
                        size: 0,
                        cost: 0,
                        funding: 0,
                    },
                );
                at
            }
        };
        let Some(position) = self.positions.get_mut(at) else {
            return Err(Overflow);
        };
        position.pay_funding(sums)?;
        position.size = num::apply_fill(position.size, is_buy, qty)?;
        position.cost = num::sadd(position.cost, paid)?;
        position.funding = sums.of(position.size);
        if position.size == 0 {
            let result = position.cost.checked_neg().ok_or(Overflow)?;
            self.positions.remove(at);
            self.credit(settlement_token, result)?;
        }
        Ok(())
    }
}

/// Every account, in the order of first deposits.
#[derive(Debug, Clone, Default)]
pub struct Accounts {
    list: Vec<Account>,
    by_address: BTreeMap<Address, AccountId>,
    /// Accounts changed since the tree was last written.
    dirty: BTreeSet<AccountId>,
}

impl Accounts {
    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn id(&self, address: Address) -> Option<AccountId> {
        self.by_address.get(&address).copied()
    }

    pub fn get(&self, id: AccountId) -> Option<&Account> {
        self.list.get(usize::try_from(id).ok()?)
    }

    /// For changing an account: marks it for the next write of the tree.
    pub fn get_mut(&mut self, id: AccountId) -> Option<&mut Account> {
        let account = self.list.get_mut(usize::try_from(id).ok()?)?;
        self.dirty.insert(id);
        Some(account)
    }

    /// The account of `address`, created empty if it has none.
    pub fn open(&mut self, address: Address) -> Result<AccountId, Overflow> {
        if let Some(id) = self.id(address) {
            return Ok(id);
        }
        let id = AccountId::try_from(self.list.len()).map_err(|_| Overflow)?;
        self.list.push(Account::new(address));
        self.by_address.insert(address, id);
        self.dirty.insert(id);
        Ok(id)
    }

    /// Accounts changed since the last call, ascending, for writing the tree.
    pub fn take_dirty(&mut self) -> Vec<AccountId> {
        let dirty = core::mem::take(&mut self.dirty);
        dirty.into_iter().collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Account> {
        self.list.iter()
    }

    /// Rebuilds the list from stored leaves, which must come in the order
    /// the accounts were first created.
    pub fn restore(accounts: Vec<Account>) -> Result<Self, Overflow> {
        let mut restored = Self::default();
        for account in accounts {
            let id = AccountId::try_from(restored.list.len()).map_err(|_| Overflow)?;
            restored.by_address.insert(account.address, id);
            restored.list.push(account);
        }
        Ok(restored)
    }
}

/// Leaf of an account in the state tree.
pub fn leaf(account: &Account) -> Vec<u8> {
    borsh::to_vec(account).unwrap_or_default()
}
