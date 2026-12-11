//! The settlement side of the engine: accounts, and the three steps a round
//! takes for the micro-batches of the shards (`spec/decisions/0003`).
//!
//! - [`Settlement::reserve`] checks every message of a decided micro-batch
//!   in its order (signature, nonce, deadline, market, sizes, limits,
//!   margin), applies what needs no matching (withdrawals, cancel-all), and
//!   hands the shard the orders it may match.
//! - [`Settlement::settle`] applies what the shard matched.
//! - [`Settlement::expire`] voids a micro-batch that was reserved and not
//!   settled in time.
//!
//! Deposits and forced requests come from the two queues on L1 and are
//! applied in the order of those queues ([`Settlement::deposit`],
//! [`Settlement::force`]), between the micro-batches.
//!
//! Until a micro-batch is settled, the account holds margin for the whole of
//! every order in it; what was not used is free again once the fills are
//! applied, because margin is computed from the account as it then is.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::Eip712Domain;
use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_types::auth::{self, AuthError, SignedAction};
use gothamdex_types::batch::{MarketId, MicroBatch, ShardId};
use gothamdex_types::eip712::{Action, CancelAll, Order, Withdraw, order_flags};

use crate::account::{Account, AccountId, Accounts, OpenOrder, Window};
use crate::fault::Fault;
use crate::flow::{Accepted, Fill, OrderKey, Outcome, Package, Purge};
use crate::margin::{self, States};
use crate::market::{
    Config, Grid, MarginMode, MarketSpec, MarketStatus, OracleType, Prices, Spot, TokenId,
};
use crate::num::{self, Amount, BPS, Price, Qty, Rounding, Size};
use crate::perp;
use crate::spot;

/// Why a message is refused. Each condition has its own code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    Signature(AuthError),
    /// The account never deposited.
    UnknownAccount,
    /// The deadline is before the time of the micro-batch.
    Expired,
    /// The nonce was used, is below the ones the account remembers, or is
    /// in the range kept for the engine's own orders.
    NonceUsed,
    /// The order is not for the account's cancel epoch, or a cancel-all does
    /// not raise it.
    Epoch,
    Flags,
    UnknownMarket,
    /// The market is matched by another shard.
    WrongShard,
    /// The market takes no such order now.
    MarketClosed,
    /// The market has no reference price.
    NoPrice,
    QtyTooSmall,
    QtyTooLarge,
    NotionalTooSmall,
    PriceOutOfBand,
    TooManyOrders,
    TooManyPositions,
    /// More orders than the balance allows per round.
    RateLimited,
    InsufficientMargin,
    /// A reduce-only order that would not reduce the position.
    NotReducing,
    UnknownToken,
    ZeroAmount,
    InsufficientBalance,
    /// A later message of the same micro-batch cancelled the order.
    CancelledInBatch,
    /// Not enabled in this version.
    Unsupported,
    /// The account asked on L1 to leave and takes no order until it has.
    Exiting,
    /// The market holds as much open interest as it may.
    OpenInterestCap,
    /// The account is being liquidated.
    Liquidating,
    /// The account already has shares of the LP vault waiting to be paid.
    LpExitPending,
    /// The message needs a position, and a spot market has none: a stop, a
    /// reduce-only order.
    SpotMarket,
    /// The account has a referrer already, names itself or an address that
    /// never deposited, or asks for more than the whole of a referral.
    Referral,
}

/// What became of one message of a micro-batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Accepted,
    Rejected(Reject),
}

/// A deposit seen on L1: the amount the Vault received.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Deposit {
    /// Position in the deposit queue of the Vault, from 0.
    pub index: u64,
    pub account: Address,
    pub token: Address,
    pub amount: u128,
}

/// A withdrawal the engine granted: a leaf under `withdrawalsRoot`.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Withdrawal {
    /// Counts every withdrawal since genesis, from 0.
    pub index: u64,
    pub account: Address,
    pub to: Address,
    pub token: Address,
    pub amount: u128,
}

fn word(value: u128) -> [u8; 32] {
    U256::from(value).to_be_bytes::<32>()
}

impl Withdrawal {
    /// `keccak256(abi.encode(index, account, to, token, amount))`.
    pub fn leaf(&self) -> B256 {
        let mut data = Vec::with_capacity(160);
        data.extend_from_slice(&word(u128::from(self.index)));
        data.extend_from_slice(self.account.into_word().as_slice());
        data.extend_from_slice(self.to.into_word().as_slice());
        data.extend_from_slice(self.token.into_word().as_slice());
        data.extend_from_slice(&word(self.amount));
        keccak256(data)
    }
}

/// Next link of the deposit queue hash:
/// `keccak256(abi.encode(previous, index, account, token, amount))`.
pub fn deposit_link(previous: B256, deposit: &Deposit) -> B256 {
    let mut data = Vec::with_capacity(160);
    data.extend_from_slice(previous.as_slice());
    data.extend_from_slice(&word(u128::from(deposit.index)));
    data.extend_from_slice(deposit.account.into_word().as_slice());
    data.extend_from_slice(deposit.token.into_word().as_slice());
    data.extend_from_slice(&word(deposit.amount));
    keccak256(data)
}

/// What a request of the L1 forced queue asks for (`ForcedQueue.Kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum ForcedKind {
    /// Cancel every open order of the account.
    CancelAll,
    /// Withdraw up to `amount` of `token` to the account's own address.
    Withdraw,
    /// Close up to `qty` lots of the position in `market` at a price no
    /// worse than `limit_price`.
    Reduce,
    /// Cancel every order and withdraw every free balance.
    Exit,
}

impl ForcedKind {
    /// The number of the kind on L1.
    pub const fn code(self) -> u8 {
        match self {
            Self::CancelAll => 0,
            Self::Withdraw => 1,
            Self::Reduce => 2,
            Self::Exit => 3,
        }
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::CancelAll),
            1 => Some(Self::Withdraw),
            2 => Some(Self::Reduce),
            3 => Some(Self::Exit),
            _ => None,
        }
    }
}

/// A request seen in the forced queue on L1. The sender is the account.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Forced {
    /// Position in the forced queue, from 0.
    pub index: u64,
    pub kind: ForcedKind,
    pub account: Address,
    pub token: Address,
    pub amount: u128,
    pub market: MarketId,
    pub qty: u64,
    pub limit_price: u64,
}

/// Next link of the forced queue hash: `keccak256(abi.encode(previous,
/// index, kind, account, token, amount, market, qty, limitPrice))`.
pub fn forced_link(previous: B256, forced: &Forced) -> B256 {
    let mut data = Vec::with_capacity(288);
    data.extend_from_slice(previous.as_slice());
    data.extend_from_slice(&word(u128::from(forced.index)));
    data.extend_from_slice(&word(u128::from(forced.kind.code())));
    data.extend_from_slice(forced.account.into_word().as_slice());
    data.extend_from_slice(forced.token.into_word().as_slice());
    data.extend_from_slice(&word(forced.amount));
    data.extend_from_slice(&word(u128::from(forced.market)));
    data.extend_from_slice(&word(u128::from(forced.qty)));
    data.extend_from_slice(&word(u128::from(forced.limit_price)));
    keccak256(data)
}

/// A micro-batch that was reserved and is not settled.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
struct Pending {
    /// Round that reserved it.
    round: u64,
    /// Orders it added to accounts.
    orders: Vec<OrderKey>,
    /// Cancels it carried, to be carried again if it becomes void.
    cancels: Vec<OrderKey>,
    /// Books it empties.
    purges: Vec<Purge>,
}

/// A market whose book is still to be emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
struct Closing {
    /// The market is settled: every order leaves, then every position is
    /// paid out at `price`. Otherwise it is being wound down, and the
    /// orders that are not reduce-only leave.
    all: bool,
    price: Price,
}

/// What the owner of the market registry may change of a listed market.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MarketParameters {
    pub min_qty: Qty,
    pub max_qty: Qty,
    pub min_notional: Amount,
    pub band_bps: u32,
    pub initial_margin_bps: u32,
    pub maintenance_margin_bps: u32,
    pub taker_fee_ppm: u32,
    pub maker_fee_ppm: u32,
    pub open_interest_cap: u128,
}

impl MarketParameters {
    /// The market the registry lists with these parameters. What the
    /// registry does not carry is the same for every market listed while
    /// the exchange runs: no tiers, a mark band as wide as the price band,
    /// [`IMPACT_NOTIONAL`], and no grid of the LP vault.
    pub fn listed(
        &self,
        id: MarketId,
        unit: u64,
        oracle: OracleType,
        margin_mode: MarginMode,
    ) -> MarketSpec {
        MarketSpec {
            id,
            status: MarketStatus::Open,
            unit,
            min_qty: self.min_qty,
            max_qty: self.max_qty,
            min_notional: self.min_notional,
            band_bps: self.band_bps,
            initial_margin_bps: self.initial_margin_bps,
            tiers: Vec::new(),
            maintenance_margin_bps: self.maintenance_margin_bps,
            mark_band_bps: self.band_bps,
            open_interest_cap: self.open_interest_cap,
            impact_notional: IMPACT_NOTIONAL,
            oracle,
            margin_mode,
            taker_fee_ppm: self.taker_fee_ppm,
            maker_fee_ppm: self.maker_fee_ppm,
            grid: Grid::default(),
            spot: None,
        }
    }
}

/// Impact notional of a market listed through the registry: 10 000 units
/// of a settlement token with six decimals.
pub const IMPACT_NOTIONAL: Amount = 10_000_000_000;

/// A change of the market registry on L1.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum MarketChange {
    /// A new market, matched by the shard `home`.
    List { spec: MarketSpec, home: ShardId },
    Parameters {
        market: MarketId,
        parameters: MarketParameters,
    },
    Status {
        market: MarketId,
        status: MarketStatus,
    },
    /// A change this version does not run, such as the listing of a spot
    /// market. It is counted and nothing else.
    Unsupported,
}

/// Names a micro-batch: shard, start, height.
pub type BatchKey = (ShardId, u32, u64);

/// Everything the settlement keeps besides the accounts.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Meta {
    /// Number of the round being applied.
    pub round: u64,
    /// Time of the round being applied, in Unix milliseconds.
    pub time_ms: u64,
    /// Latest reference price of each market: the oracle price.
    pub prices: Prices,
    /// Mark price of each market that has a reference price (`perp`).
    pub marks: Prices,
    /// What is kept for each market besides its prices.
    pub markets: States,
    /// The markets as they are now: those of the genesis with every change
    /// of the registry since.
    pub specs: BTreeMap<MarketId, MarketSpec>,
    /// Changes of the market registry applied.
    pub market_version: u64,
    closing: BTreeMap<MarketId, Closing>,
    /// Accounts being liquidated.
    liquidations: BTreeMap<AccountId, Liquidation>,
    /// Orders the engine made itself; the next one gets this number above
    /// [`ENGINE_NONCES`].
    engine_orders: u64,
    /// Stops that wait for the mark price to rise to their trigger price,
    /// and those that wait for it to fall there.
    triggers_above: BTreeSet<TriggerKey>,
    triggers_below: BTreeSet<TriggerKey>,
    /// Shares of the LP vault waiting to be paid, oldest first.
    lp_exits: Vec<LpExit>,
    /// Whether the round brought a price for every market the LP vault is
    /// in, so its shares can be bought and paid.
    lp_priced: bool,
    /// Shard that matches each market.
    pub homes: BTreeMap<MarketId, ShardId>,
    pending: BTreeMap<BatchKey, Pending>,
    /// Orders each shard is to take out with its next micro-batch.
    directives: BTreeMap<ShardId, Vec<OrderKey>>,
    /// Deposits applied.
    pub deposits: u64,
    /// Hash of the deposit queue up to the last applied deposit.
    pub deposit_hash: B256,
    /// Forced requests applied.
    pub forced: u64,
    /// Hash of the forced queue up to the last applied request.
    pub forced_hash: B256,
    /// Orders made for forced requests, which each shard takes with its
    /// next micro-batch.
    forced_orders: BTreeMap<ShardId, Vec<Accepted>>,
    /// Accounts that asked to leave and still have open orders.
    exits: BTreeSet<AccountId>,
    /// Withdrawals granted.
    pub withdrawals: u64,
    /// Net fees collected, in the settlement token: what fills, liquidations
    /// and orders that do not trade paid, less what went back as rebates
    /// and referrals and the half of the liquidation fees of the LP vault.
    pub fees: Amount,
    /// Time priority the next accepted order gets.
    next_seq: u64,
    /// The net fees by who they are for; they add up to `fees`.
    pub shares: FeeShares,
    /// Paid to makers and for referrals since the start.
    pub rebates: Amount,
    pub referrals: Amount,
    /// What every account traded in the last days.
    pub volume: Window,
}

/// What [`Settlement::reserve`] decided for one micro-batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reserved {
    pub package: Package,
    /// One per message, in the order of the micro-batch.
    pub verdicts: Vec<Verdict>,
    pub withdrawals: Vec<Withdrawal>,
}

/// Accounts and the rules that change them.
#[derive(Debug, Clone)]
pub struct Settlement {
    pub config: Config,
    domain: Eip712Domain,
    accounts: Accounts,
    meta: Meta,
}

mod fees;
mod liquidation;
mod triggers;
mod vault;

pub use fees::{FeeShares, FeeStatus};
pub use liquidation::Liquidation;
pub use triggers::TriggerKey;
pub use vault::LpExit;

const PPM: Amount = 1_000_000;

/// Nonces from here up belong to the orders the engine makes itself (a
/// forced reduce counts down from the top). No signed order may use one, so
/// a fill of an engine order is never read against a signed order: the L1
/// proof of a fill beyond its limit (`evidence`) pairs the two by nonce.
pub const ENGINE_NONCES: u64 = 1 << 63;

impl Settlement {
    pub fn new(config: Config, domain: Eip712Domain, homes: BTreeMap<MarketId, ShardId>) -> Self {
        let meta = Meta {
            homes,
            specs: config.markets.clone(),
            ..Meta::default()
        };
        Self {
            config,
            domain,
            accounts: Accounts::default(),
            meta,
        }
    }

    /// Puts back a stored state. The markets are those of the state, not of
    /// the configuration the node was started with.
    pub fn restore(
        mut config: Config,
        domain: Eip712Domain,
        accounts: Accounts,
        meta: Meta,
    ) -> Self {
        config.markets.clone_from(&meta.specs);
        Self {
            config,
            domain,
            accounts,
            meta,
        }
    }

    pub const fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    pub const fn accounts_mut(&mut self) -> &mut Accounts {
        &mut self.accounts
    }

    pub const fn meta(&self) -> &Meta {
        &self.meta
    }

    pub const fn domain(&self) -> &Eip712Domain {
        &self.domain
    }

    /// Whether a micro-batch is reserved and not settled.
    pub fn is_pending(&self, key: &BatchKey) -> bool {
        self.meta.pending.contains_key(key)
    }

    /// Starts a round: its number, its time, and the prices it carries. A
    /// market keeps its last price when the round has none for it. Every
    /// market with a price gets its mark price, and funding moves on.
    pub fn begin_round(&mut self, number: u64, time_ms: u64, prices: &Prices) -> Result<(), Fault> {
        if number <= self.meta.round && self.meta.round != 0 {
            return Err(Fault::Input("round out of order"));
        }
        self.meta.round = number;
        // The clock of a proposer may step back; the engine's does not.
        self.meta.time_ms = self.meta.time_ms.max(time_ms);
        for (market, price) in prices {
            if *price > 0 {
                self.meta.prices.insert(*market, *price);
            }
        }
        let now = self.meta.time_ms;
        for (market, spec) in &self.config.markets {
            // A spot market has no positions to value or to fund.
            if spec.status == MarketStatus::Settled || spec.spot.is_some() {
                continue;
            }
            let Some(oracle) = self.meta.prices.get(market).copied() else {
                continue;
            };
            let state = self.meta.markets.entry(*market).or_default();
            let mark = perp::mark(state, spec, oracle, now, &self.config.params)?;
            self.meta.marks.insert(*market, mark);
            perp::fund(state, spec, &self.config.params, oracle, now)?;
        }
        // Stops go first, so one set to protect a position still can; the
        // vault is valued after it took over what liquidation left.
        self.fire_triggers()?;
        self.run_liquidations()?;
        self.meta.lp_priced = self.vault_priced(prices);
        self.pay_lp_exits()?;
        self.quote_vault(prices)
    }

    /// Applies the next change of the market registry; `version` is its
    /// number there. A change the engine cannot run (a market it does not
    /// know or cannot run, a step a market may not take) is counted and
    /// otherwise ignored, so nothing sent on L1 can stop the engine.
    /// Returns whether the change was applied.
    pub fn change_market(&mut self, version: u64, change: &MarketChange) -> Result<bool, Fault> {
        if self.meta.market_version.checked_add(1) != Some(version) {
            return Err(Fault::Input("market change out of order"));
        }
        self.meta.market_version = version;
        match change {
            MarketChange::List { spec, home } => {
                // Only a shard that already matches a market can be given
                // one more: shards are made by the settlement, not here.
                if self.config.markets.contains_key(&spec.id)
                    || spec.status != MarketStatus::Open
                    || spec.check().is_err()
                    || !self.config.has_tokens_of(spec)
                    || !self.meta.homes.values().any(|shard| shard == home)
                {
                    return Ok(false);
                }
                self.meta.homes.insert(spec.id, *home);
                self.set_spec(spec.clone());
            }
            MarketChange::Parameters { market, parameters } => {
                let Some(old) = self.config.market(*market) else {
                    return Ok(false);
                };
                if old.status == MarketStatus::Settled {
                    return Ok(false);
                }
                let mut spec = old.clone();
                spec.min_qty = parameters.min_qty;
                spec.max_qty = parameters.max_qty;
                spec.min_notional = parameters.min_notional;
                spec.band_bps = parameters.band_bps;
                spec.initial_margin_bps = parameters.initial_margin_bps;
                spec.maintenance_margin_bps = parameters.maintenance_margin_bps;
                spec.taker_fee_ppm = parameters.taker_fee_ppm;
                spec.maker_fee_ppm = parameters.maker_fee_ppm;
                spec.open_interest_cap = parameters.open_interest_cap;
                if spec.check().is_err() {
                    return Ok(false);
                }
                self.set_spec(spec);
            }
            MarketChange::Status { market, status } => {
                let Some(old) = self.config.market(*market) else {
                    return Ok(false);
                };
                if !old.status.may_become(*status) {
                    return Ok(false);
                }
                let mut spec = old.clone();
                spec.status = *status;
                match status {
                    // The price of this round is the one every position is
                    // paid out at, once the book is empty.
                    MarketStatus::Settled => {
                        let price = self.meta.prices.get(market).copied().unwrap_or(0);
                        self.meta
                            .closing
                            .insert(*market, Closing { all: true, price });
                    }
                    MarketStatus::ReduceOnly => {
                        self.meta.closing.insert(
                            *market,
                            Closing {
                                all: false,
                                price: 0,
                            },
                        );
                    }
                    MarketStatus::Open | MarketStatus::Halted => {
                        self.meta.closing.remove(market);
                    }
                }
                self.set_spec(spec);
            }
            MarketChange::Unsupported => return Ok(false),
        }
        Ok(true)
    }

    fn set_spec(&mut self, spec: MarketSpec) {
        self.meta.specs.insert(spec.id, spec.clone());
        self.config.markets.insert(spec.id, spec);
    }

    /// Ends the closing of a market once a micro-batch that emptied its
    /// book is settled: no fill can follow. A settled market then pays out
    /// every position at the price it was closed at.
    fn finish_closing(&mut self, market: MarketId) -> Result<(), Fault> {
        let Some(closing) = self.meta.closing.remove(&market) else {
            return Ok(());
        };
        if !closing.all {
            return Ok(());
        }
        let unit = self
            .config
            .market(market)
            .ok_or(Fault::Corrupt("closing an unknown market"))?
            .unit;
        let sums = self
            .meta
            .markets
            .get(&market)
            .map(perp::MarketState::sums)
            .unwrap_or_default();
        let token = self.config.params.settlement_token;
        // Walks every account, once in the life of a market.
        let mut holders = Vec::new();
        for (index, account) in self.accounts.iter().enumerate() {
            if account.position(market).is_some() {
                holders.push(AccountId::try_from(index).map_err(|_| Fault::Overflow)?);
            }
        }
        if closing.price == 0 && !holders.is_empty() {
            return Err(Fault::Corrupt(
                "position in a market that never had a price",
            ));
        }
        for id in holders {
            self.account_mut(id)?
                .close_position(market, closing.price, unit, token, sums)?;
        }
        if let Some(state) = self.meta.markets.get_mut(&market) {
            state.open_interest = 0;
        }
        self.meta.marks.remove(&market);
        self.drop_market_triggers(market)?;
        Ok(())
    }

    /// Moves a market to a shard (a command of the settlement).
    pub fn set_home(&mut self, market: MarketId, shard: ShardId) {
        self.meta.homes.insert(market, shard);
    }

    /// Credits the next deposit of the Vault's queue.
    pub fn deposit(&mut self, deposit: &Deposit) -> Result<(), Fault> {
        if deposit.index != self.meta.deposits {
            return Err(Fault::Input("deposit out of order"));
        }
        let token = self
            .config
            .token_by_address(deposit.token)
            .ok_or(Fault::Input("deposit of an unlisted token"))?
            .id;
        let id = self.accounts.open(deposit.account)?;
        let account = self.accounts.get_mut(id).ok_or(Fault::Corrupt("account"))?;
        account.credit(token, num::signed(deposit.amount)?)?;
        self.meta.deposit_hash = deposit_link(self.meta.deposit_hash, deposit);
        self.meta.deposits = self.meta.deposits.checked_add(1).ok_or(Fault::Overflow)?;
        Ok(())
    }

    /// Applies the next request of the L1 forced queue. A request that
    /// cannot be met (no such account, nothing to spare, no position) is
    /// counted all the same: the queue moves on, and nothing a user sends
    /// to it can stop the engine.
    pub fn force(&mut self, forced: &Forced) -> Result<Vec<Withdrawal>, Fault> {
        if forced.index != self.meta.forced {
            return Err(Fault::Input("forced request out of order"));
        }
        self.meta.forced_hash = forced_link(self.meta.forced_hash, forced);
        self.meta.forced = self.meta.forced.checked_add(1).ok_or(Fault::Overflow)?;
        let Some(id) = self.accounts.id(forced.account) else {
            return Ok(Vec::new());
        };
        let mut withdrawals = Vec::new();
        match forced.kind {
            ForcedKind::CancelAll => self.cancel_all(id)?,
            ForcedKind::Withdraw => {
                let token = self.config.token_by_address(forced.token).map(|t| t.id);
                if let Some(token) = token
                    && let Some(withdrawal) = self.pay_out(id, token, Some(forced.amount))?
                {
                    withdrawals.push(withdrawal);
                }
            }
            ForcedKind::Reduce => self.force_reduce(id, forced)?,
            ForcedKind::Exit => {
                self.cancel_all(id)?;
                self.meta.exits.insert(id);
            }
        }
        Ok(withdrawals)
    }

    /// Pays out every free balance of the accounts that asked to leave and
    /// have no open order left. Run once a round, after the forced
    /// requests. Margin held for open positions stays: a position is closed
    /// with a forced reduce or an ordinary order first.
    pub fn sweep_exits(&mut self) -> Result<Vec<Withdrawal>, Fault> {
        let ready: Vec<AccountId> = self
            .meta
            .exits
            .iter()
            .copied()
            .filter(|id| {
                self.accounts
                    .get(*id)
                    .is_none_or(|account| account.orders.is_empty())
            })
            .collect();
        let mut withdrawals = Vec::new();
        for id in ready {
            self.meta.exits.remove(&id);
            let tokens: Vec<TokenId> = self.account(id)?.balances.keys().copied().collect();
            for token in tokens {
                if let Some(withdrawal) = self.pay_out(id, token, None)? {
                    withdrawals.push(withdrawal);
                }
            }
        }
        Ok(withdrawals)
    }

    /// Closes every open order of an account without a message from it:
    /// orders signed for the epoch so far are void, and each shard is told
    /// to take out what it holds.
    fn cancel_all(&mut self, id: AccountId) -> Result<(), Fault> {
        self.drop_triggers(id)?;
        let account = self.account_mut(id)?;
        // Saturating: an account already at the last epoch keeps it.
        account.cancel_epoch = account.cancel_epoch.saturating_add(1);
        // Forced orders no shard has taken yet are simply dropped.
        let mut dropped: Vec<u64> = Vec::new();
        for queue in self.meta.forced_orders.values_mut() {
            for order in queue.extract_if(.., |order| order.key.account == id) {
                dropped.push(order.key.nonce);
            }
        }
        let account = self.account_mut(id)?;
        for nonce in dropped {
            account.remove_order(nonce);
        }
        let keys: Vec<OrderKey> = account
            .orders
            .iter()
            .map(|order| OrderKey {
                account: id,
                market: order.market,
                nonce: order.nonce,
            })
            .collect();
        for key in keys {
            let home = self
                .meta
                .homes
                .get(&key.market)
                .copied()
                .ok_or(Fault::Corrupt("open order in a market without a shard"))?;
            self.meta.directives.entry(home).or_default().push(key);
        }
        Ok(())
    }

    /// How much of a token the account can give up and still cover its
    /// positions and open orders.
    fn spare(&self, id: AccountId, token: TokenId) -> Result<Amount, Fault> {
        let account = self.account(id)?;
        let balance = account.balance(token);
        if balance <= 0 {
            return Ok(0);
        }
        // What open spot orders hold stays; the margin below is already
        // counted without it.
        let balance =
            num::unsigned(balance)?.saturating_sub(spot::held_of(account, &self.config, token)?);
        if balance == 0 {
            return Ok(0);
        }
        let Some(margin) =
            margin::assess(account, &self.config, &self.meta.marks, &self.meta.markets)?
        else {
            return Ok(0);
        };
        let free = margin.free()?;
        if free < 0 {
            return Ok(0);
        }
        let free = num::unsigned(free)?;
        let rate = self
            .config
            .token(token)
            .ok_or(Fault::Corrupt("balance in an unlisted token"))?
            .margin_bps;
        let counted = num::bps(balance, rate, Rounding::Down)?;
        if free >= counted {
            return Ok(balance);
        }
        // What stays must still count for `counted - free`. The rate is not
        // zero here, because `counted` is above zero.
        let need = num::sub(counted, free)?;
        let keep = num::mul_div(need, Amount::from(BPS), Amount::from(rate), Rounding::Up)?;
        Ok(balance.saturating_sub(keep))
    }

    /// Grants a withdrawal of what the account can spare of a token, at
    /// most `limit`, to the account's own address.
    fn pay_out(
        &mut self,
        id: AccountId,
        token: TokenId,
        limit: Option<Amount>,
    ) -> Result<Option<Withdrawal>, Fault> {
        let spare = self.spare(id, token)?;
        let amount = limit.map_or(spare, |limit| spare.min(limit));
        if amount == 0 {
            return Ok(None);
        }
        let credit = num::signed(amount)?;
        let debit = credit.checked_neg().ok_or(Fault::Overflow)?;
        self.account_mut(id)?.credit(token, debit)?;
        // The amount was computed to leave the account covered. Checked
        // again by the rule every withdrawal goes through.
        let covered = match margin::assess(
            self.account(id)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )? {
            Some(after) => after.free()? >= 0,
            None => false,
        };
        if !covered {
            self.account_mut(id)?.credit(token, credit)?;
            return Ok(None);
        }
        let address = self.account(id)?.address;
        let token_address = self
            .config
            .token(token)
            .ok_or(Fault::Corrupt("balance in an unlisted token"))?
            .address;
        let withdrawal = Withdrawal {
            index: self.meta.withdrawals,
            account: address,
            to: address,
            token: token_address,
            amount,
        };
        self.meta.withdrawals = self
            .meta
            .withdrawals
            .checked_add(1)
            .ok_or(Fault::Overflow)?;
        Ok(Some(withdrawal))
    }

    /// Makes the order of a forced reduce: against the position, never for
    /// more than the position, filled in the next micro-batch of its shard
    /// or closed. It passes the margin rule of every order.
    fn force_reduce(&mut self, id: AccountId, forced: &Forced) -> Result<(), Fault> {
        let Some(spec) = self.config.market(forced.market).cloned() else {
            return Ok(());
        };
        if matches!(spec.status, MarketStatus::Halted | MarketStatus::Settled) {
            return Ok(());
        }
        let (Some(home), Some(reference)) = (
            self.meta.homes.get(&forced.market).copied(),
            self.meta.prices.get(&forced.market).copied(),
        ) else {
            return Ok(());
        };
        let account = self.account(id)?;
        let size = account.size(forced.market);
        if size == 0 || forced.qty == 0 || forced.limit_price == 0 {
            return Ok(());
        }
        let is_buy = size < 0;
        // Counted down from the top, where no client's clock will reach.
        // Not entered in the account's memory of nonces, which would then
        // refuse everything below it.
        let nonce = !forced.index;
        if account.order(nonce).is_some() || !account.has_order_slot(&self.config.params) {
            return Ok(());
        }
        let mut same_side: u128 = 0;
        for open in &account.orders {
            if open.market == forced.market && open.is_buy == is_buy {
                same_side = num::add(same_side, u128::from(open.qty))?;
            }
        }
        let room = u128::from(size.unsigned_abs()).saturating_sub(same_side);
        let qty = u64::try_from(room)
            .unwrap_or(u64::MAX)
            .min(forced.qty)
            .min(spec.max_qty);
        if qty == 0 {
            return Ok(());
        }

        // The limit is brought inside the band and inside what every book
        // holds around the reference, so "at any price" still trades.
        let band = num::bps(Amount::from(reference), spec.band_bps, Rounding::Down)?;
        let reach = u64::try_from(band)
            .unwrap_or(u64::MAX)
            .min(u64::from(self.config.params.book_ticks) / 2);
        let price = if is_buy {
            forced.limit_price.min(reference.saturating_add(reach))
        } else {
            forced
                .limit_price
                .max(reference.saturating_sub(reach).max(1))
        };
        if price.abs_diff(reference) > reach {
            return Ok(());
        }

        let Some(before) =
            margin::assess(account, &self.config, &self.meta.marks, &self.meta.markets)?
        else {
            return Ok(());
        };
        let flags = order_flags::REDUCE_ONLY | order_flags::IOC;
        let seq = self.meta.next_seq;
        self.account_mut(id)?.insert_order(OpenOrder {
            market: forced.market,
            nonce,
            is_buy,
            price,
            qty,
            flags,
            deadline: u64::MAX,
            seq,
        });
        let covered = match margin::assess(
            self.account(id)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )? {
            Some(after) => after.free()? >= 0 || after.required <= before.required,
            None => false,
        };
        if !covered {
            self.account_mut(id)?.remove_order(nonce);
            return Ok(());
        }
        self.meta.next_seq = seq.checked_add(1).ok_or(Fault::Overflow)?;
        self.meta
            .forced_orders
            .entry(home)
            .or_default()
            .push(Accepted {
                key: OrderKey {
                    account: id,
                    market: forced.market,
                    nonce,
                },
                is_buy,
                price,
                qty,
                flags,
                deadline: u64::MAX,
                seq,
            });
        Ok(())
    }

    fn account(&self, id: AccountId) -> Result<&Account, Fault> {
        self.accounts.get(id).ok_or(Fault::Corrupt("account"))
    }

    fn account_mut(&mut self, id: AccountId) -> Result<&mut Account, Fault> {
        self.accounts.get_mut(id).ok_or(Fault::Corrupt("account"))
    }

    /// Refills the order allowance of an account for the rounds since it
    /// was last used (architecture, "Chống spam lệnh").
    fn refill(&mut self, id: AccountId) -> Result<(), Fault> {
        let params = &self.config.params;
        let equity = margin::assess(
            self.account(id)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )?
        .map_or(0, |m| m.equity);
        let extra = num::unsigned(equity.max(0))?
            .checked_div(params.margin_per_order)
            .unwrap_or(0);
        let rate = u32::try_from(extra)
            .unwrap_or(u32::MAX)
            .saturating_add(params.orders_per_round_base)
            .min(params.orders_per_round_max);
        let cap = rate.saturating_mul(params.order_burst_rounds.max(1));
        let round = self.meta.round;
        let account = self.account_mut(id)?;
        let rounds =
            u32::try_from(round.saturating_sub(account.allowance.round)).unwrap_or(u32::MAX);
        account.allowance.left = account
            .allowance
            .left
            .saturating_add(rate.saturating_mul(rounds))
            .min(cap);
        account.allowance.round = round;
        Ok(())
    }

    /// Checks an order and, if it passes, records it on the account.
    fn place(
        &mut self,
        shard: ShardId,
        id: AccountId,
        order: &Order,
        seq: u64,
    ) -> Result<Result<Accepted, Reject>, Fault> {
        if !order.flags_valid() {
            return Ok(Err(Reject::Flags));
        }
        if self.meta.exits.contains(&id) {
            return Ok(Err(Reject::Exiting));
        }
        if self.is_liquidating(id) {
            return Ok(Err(Reject::Liquidating));
        }
        if order.epoch != self.account(id)?.cancel_epoch {
            return Ok(Err(Reject::Epoch));
        }
        // The order of a forced reduce carries a nonce the account's memory
        // of nonces does not hold.
        if self.account(id)?.order(order.nonce).is_some() {
            return Ok(Err(Reject::NonceUsed));
        }
        let Some(spec) = self.config.market(order.market).cloned() else {
            return Ok(Err(Reject::UnknownMarket));
        };
        if self.meta.homes.get(&order.market) != Some(&shard) {
            return Ok(Err(Reject::WrongShard));
        }
        let reduce_only = order.flags & order_flags::REDUCE_ONLY != 0;
        match spec.status {
            MarketStatus::Open => {}
            MarketStatus::ReduceOnly if reduce_only => {}
            MarketStatus::ReduceOnly | MarketStatus::Halted | MarketStatus::Settled => {
                return Ok(Err(Reject::MarketClosed));
            }
        }
        if order.qty < spec.min_qty || order.qty == 0 {
            return Ok(Err(Reject::QtyTooSmall));
        }
        if order.qty > spec.max_qty {
            return Ok(Err(Reject::QtyTooLarge));
        }
        let Some(reference) = self.meta.prices.get(&order.market).copied() else {
            return Ok(Err(Reject::NoPrice));
        };
        let band = num::bps(Amount::from(reference), spec.band_bps, Rounding::Down)?;
        if order.price == 0 || Amount::from(order.price.abs_diff(reference)) > band {
            return Ok(Err(Reject::PriceOutOfBand));
        }
        if !reduce_only && num::notional(order.price, order.qty, spec.unit)? < spec.min_notional {
            return Ok(Err(Reject::NotionalTooSmall));
        }
        if spec.spot.is_some() && reduce_only {
            return Ok(Err(Reject::SpotMarket));
        }
        if spec.spot.is_none() && !reduce_only && spec.open_interest_cap > 0 {
            let held = self
                .meta
                .markets
                .get(&order.market)
                .map_or(0, |state| state.open_interest);
            if num::add(held, u128::from(order.qty))? > spec.open_interest_cap {
                return Ok(Err(Reject::OpenInterestCap));
            }
        }

        self.refill(id)?;
        let account = self.account(id)?;
        if !account.has_order_slot(&self.config.params) {
            return Ok(Err(Reject::TooManyOrders));
        }
        if spec.spot.is_none() && !account.has_position_slot(order.market, &self.config.params) {
            return Ok(Err(Reject::TooManyPositions));
        }
        if account.allowance.left == 0 {
            return Ok(Err(Reject::RateLimited));
        }
        if reduce_only {
            // Every open order on the same side may fill first, so the
            // order must fit in what is then left of the position.
            let size = account.size(order.market);
            let against = if order.isBuy { size < 0 } else { size > 0 };
            let mut same_side = u128::from(order.qty);
            for open in &account.orders {
                if open.market == order.market && open.is_buy == order.isBuy {
                    same_side = num::add(same_side, u128::from(open.qty))?;
                }
            }
            if !against || same_side > u128::from(size.unsigned_abs()) {
                return Ok(Err(Reject::NotReducing));
            }
        }

        let Some(before) =
            margin::assess(account, &self.config, &self.meta.marks, &self.meta.markets)?
        else {
            return Ok(Err(Reject::NoPrice));
        };
        let open = OpenOrder {
            market: order.market,
            nonce: order.nonce,
            is_buy: order.isBuy,
            price: order.price,
            qty: order.qty,
            flags: order.flags,
            deadline: order.deadline,
            seq,
        };
        self.account_mut(id)?.insert_order(open);
        let after = margin::assess(
            self.account(id)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )?;
        let covered = match (&spec.spot, after) {
            (_, None) => false,
            // A spot order is paid for in full: the account holds what the
            // order spends, on top of what its other spot orders hold, and
            // its margin is no worse for it. Selling a token that counts
            // for no margin leaves the margin as it was, so an account
            // short of margin can still sell.
            (Some(pair), Some(after)) => {
                let spends = if order.isBuy {
                    self.config.params.settlement_token
                } else {
                    pair.base
                };
                if !spot::covers(self.account(id)?, &self.config, spends)? {
                    self.account_mut(id)?.remove_order(order.nonce);
                    return Ok(Err(Reject::InsufficientBalance));
                }
                after.free()? >= 0 || after.free()? >= before.free()?
            }
            // An order that lowers what the account must hold is always
            // taken: an account that is short must be able to reduce.
            (None, Some(after)) => after.free()? >= 0 || after.required <= before.required,
        };
        if !covered {
            self.account_mut(id)?.remove_order(order.nonce);
            return Ok(Err(Reject::InsufficientMargin));
        }
        let account = self.account_mut(id)?;
        account.allowance.left = account.allowance.left.saturating_sub(1);
        Ok(Ok(Accepted {
            key: OrderKey {
                account: id,
                market: order.market,
                nonce: order.nonce,
            },
            is_buy: order.isBuy,
            price: order.price,
            qty: order.qty,
            flags: order.flags,
            deadline: order.deadline,
            seq,
        }))
    }

    fn withdraw(
        &mut self,
        id: AccountId,
        request: &Withdraw,
    ) -> Result<Result<Withdrawal, Reject>, Fault> {
        let Some(token) = self.config.token_by_address(request.token).map(|t| t.id) else {
            return Ok(Err(Reject::UnknownToken));
        };
        if request.amount == 0 {
            return Ok(Err(Reject::ZeroAmount));
        }
        let amount = num::signed(request.amount)?;
        if self.account(id)?.balance(token) < amount {
            return Ok(Err(Reject::InsufficientBalance));
        }
        let debit = amount.checked_neg().ok_or(Fault::Overflow)?;
        self.account_mut(id)?.credit(token, debit)?;
        // What open spot orders hold cannot leave.
        if !spot::covers(self.account(id)?, &self.config, token)? {
            self.account_mut(id)?.credit(token, amount)?;
            return Ok(Err(Reject::InsufficientBalance));
        }
        let free = match margin::assess(
            self.account(id)?,
            &self.config,
            &self.meta.marks,
            &self.meta.markets,
        )? {
            Some(after) => after.free()?,
            None => -1,
        };
        if free < 0 {
            self.account_mut(id)?.credit(token, amount)?;
            return Ok(Err(Reject::InsufficientMargin));
        }
        let withdrawal = Withdrawal {
            index: self.meta.withdrawals,
            account: request.account,
            to: request.to,
            token: request.token,
            amount: request.amount,
        };
        self.meta.withdrawals = self
            .meta
            .withdrawals
            .checked_add(1)
            .ok_or(Fault::Overflow)?;
        Ok(Ok(withdrawal))
    }

    /// Checks a decided micro-batch message by message and reserves margin
    /// for its orders.
    pub fn reserve(&mut self, batch: &MicroBatch) -> Result<Reserved, Fault> {
        let batch_key = (batch.shard, batch.start, batch.height);
        if self.meta.pending.contains_key(&batch_key) {
            return Err(Fault::Input("micro-batch reserved twice"));
        }
        let now = batch.time_ms / 1_000;

        // Time priority inside a micro-batch follows the hash of the signed
        // message, so the proposer's arrangement of the orders decides
        // nothing.
        let mut ranked: Vec<(B256, usize)> = Vec::new();
        for (place, signed) in batch.actions.iter().enumerate() {
            if matches!(signed.action, Action::Order(_)) {
                ranked.push((signed.action.signing_hash(&self.domain), place));
            }
        }
        ranked.sort();
        let mut seqs: BTreeMap<usize, u64> = BTreeMap::new();
        for (_, place) in &ranked {
            seqs.insert(*place, self.meta.next_seq);
            self.meta.next_seq = self.meta.next_seq.checked_add(1).ok_or(Fault::Overflow)?;
        }

        let mut verdicts: Vec<Verdict> = Vec::with_capacity(batch.actions.len());
        let mut accepted: Vec<(usize, Accepted)> = Vec::new();
        let mut cancels = self
            .meta
            .directives
            .remove(&batch.shard)
            .unwrap_or_default();
        let mut withdrawals = Vec::new();

        for (place, signed) in batch.actions.iter().enumerate() {
            let verdict = self.apply(
                batch,
                now,
                place,
                signed,
                &seqs,
                &mut accepted,
                &mut cancels,
                &mut withdrawals,
            )?;
            // A cancel may have withdrawn an order accepted earlier in this
            // micro-batch.
            verdicts.push(verdict);
            for (earlier, _) in accepted.extract_if(.., |(_, order)| order.qty == 0) {
                if let Some(slot) = verdicts.get_mut(earlier) {
                    *slot = Verdict::Rejected(Reject::CancelledInBatch);
                }
            }
        }

        let mut orders: Vec<Accepted> = accepted.into_iter().map(|(_, order)| order).collect();
        // Orders made for forced requests since the shard's last micro-batch.
        for order in self
            .meta
            .forced_orders
            .remove(&batch.shard)
            .unwrap_or_default()
        {
            match self.meta.homes.get(&order.key.market) {
                Some(home) if *home == batch.shard => orders.push(order),
                Some(home) => self
                    .meta
                    .forced_orders
                    .entry(*home)
                    .or_default()
                    .push(order),
                None => return Err(Fault::Corrupt("open order in a market without a shard")),
            }
        }
        orders.sort_by_key(|order| order.seq);
        cancels.sort();
        cancels.dedup();
        let prices = self
            .meta
            .prices
            .iter()
            .filter(|(market, _)| self.meta.homes.get(*market) == Some(&batch.shard))
            .map(|(market, price)| (*market, *price))
            .collect();
        let purges: Vec<Purge> = self
            .meta
            .closing
            .iter()
            .filter(|(market, _)| self.meta.homes.get(*market) == Some(&batch.shard))
            .map(|(market, closing)| Purge {
                market: *market,
                all: closing.all,
            })
            .collect();
        self.meta.pending.insert(
            batch_key,
            Pending {
                round: self.meta.round,
                orders: orders.iter().map(|order| order.key).collect(),
                cancels: cancels.clone(),
                purges: purges.clone(),
            },
        );
        let package = Package {
            shard: batch.shard,
            start: batch.start,
            height: batch.height,
            time_ms: batch.time_ms,
            cancels,
            orders,
            prices,
            purges,
        };
        Ok(Reserved {
            package,
            verdicts,
            withdrawals,
        })
    }

    /// Sends the cancel of one open order to the shard that holds it. An
    /// order accepted earlier in the micro-batch being reserved never
    /// reaches its shard: it is marked by a quantity of zero and dropped.
    fn cancel_order(
        &mut self,
        shard: ShardId,
        id: AccountId,
        nonce: u64,
        accepted: &mut [(usize, Accepted)],
        cancels: &mut Vec<OrderKey>,
    ) -> Result<(), Fault> {
        let Some(market) = self.account(id)?.order(nonce).map(|order| order.market) else {
            return Ok(());
        };
        let key = OrderKey {
            account: id,
            market,
            nonce,
        };
        if let Some((_, order)) = accepted.iter_mut().find(|(_, order)| order.key == key) {
            order.qty = 0;
            self.account_mut(id)?.remove_order(nonce);
            return Ok(());
        }
        match self.meta.homes.get(&market) {
            Some(home) if *home == shard => cancels.push(key),
            Some(home) => self.meta.directives.entry(*home).or_default().push(key),
            None => return Err(Fault::Corrupt("open order in a market without a shard")),
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the working lists of one micro-batch"
    )]
    fn apply(
        &mut self,
        batch: &MicroBatch,
        now: u64,
        place: usize,
        signed: &SignedAction,
        seqs: &BTreeMap<usize, u64>,
        accepted: &mut Vec<(usize, Accepted)>,
        cancels: &mut Vec<OrderKey>,
        withdrawals: &mut Vec<Withdrawal>,
    ) -> Result<Verdict, Fault> {
        let reject = |reason| Ok(Verdict::Rejected(reason));
        if let Err(error) = auth::verify(&self.domain, signed) {
            return reject(Reject::Signature(error));
        }
        let Some(id) = self.accounts.id(signed.action.account()) else {
            return reject(Reject::UnknownAccount);
        };
        match &signed.action {
            Action::Order(order) => {
                if order.deadline < now {
                    return reject(Reject::Expired);
                }
                if order.nonce >= ENGINE_NONCES {
                    return reject(Reject::NonceUsed);
                }
                // The nonce is spent whatever becomes of the order, so a
                // refused order cannot be brought back later by whoever
                // holds the signed message.
                if !self.account_mut(id)?.nonces.burn(order.nonce) {
                    return reject(Reject::NonceUsed);
                }
                let seq = seqs
                    .get(&place)
                    .copied()
                    .ok_or(Fault::Corrupt("order without a rank"))?;
                if let Err(reason) = self.count_order(id)? {
                    return reject(reason);
                }
                match self.place(batch.shard, id, order, seq)? {
                    Ok(order) => {
                        accepted.push((place, order));
                        Ok(Verdict::Accepted)
                    }
                    Err(reason) => reject(reason),
                }
            }
            Action::Cancel(cancel) => {
                // Also spends the nonce of an order that has not arrived.
                self.account_mut(id)?.nonces.burn(cancel.nonce);
                self.remove_trigger(id, cancel.nonce)?;
                self.cancel_order(batch.shard, id, cancel.nonce, accepted, cancels)?;
                Ok(Verdict::Accepted)
            }
            Action::CancelAll(CancelAll {
                newEpoch, deadline, ..
            }) => {
                if *deadline < now {
                    return reject(Reject::Expired);
                }
                if *newEpoch <= self.account(id)?.cancel_epoch {
                    return reject(Reject::Epoch);
                }
                self.account_mut(id)?.cancel_epoch = *newEpoch;
                self.drop_triggers(id)?;
                let open: Vec<u64> = self.account(id)?.orders.iter().map(|o| o.nonce).collect();
                for nonce in open {
                    self.cancel_order(batch.shard, id, nonce, accepted, cancels)?;
                }
                Ok(Verdict::Accepted)
            }
            Action::Withdraw(request) => {
                if request.deadline < now {
                    return reject(Reject::Expired);
                }
                if !self.account_mut(id)?.nonces.burn(request.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.withdraw(id, request)? {
                    Ok(withdrawal) => {
                        withdrawals.push(withdrawal);
                        Ok(Verdict::Accepted)
                    }
                    Err(reason) => reject(reason),
                }
            }
            Action::Stop(stop) => {
                if stop.deadline < now {
                    return reject(Reject::Expired);
                }
                if stop.nonce >= ENGINE_NONCES {
                    return reject(Reject::NonceUsed);
                }
                if !self.account_mut(id)?.nonces.burn(stop.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.add_stop(batch.shard, id, stop, now)? {
                    Ok(()) => Ok(Verdict::Accepted),
                    Err(reason) => reject(reason),
                }
            }
            Action::LpDeposit(deposit) => {
                if deposit.deadline < now {
                    return reject(Reject::Expired);
                }
                if !self.account_mut(id)?.nonces.burn(deposit.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.lp_deposit(id, deposit)? {
                    Ok(()) => Ok(Verdict::Accepted),
                    Err(reason) => reject(reason),
                }
            }
            Action::LpWithdraw(request) => {
                if request.deadline < now {
                    return reject(Reject::Expired);
                }
                if !self.account_mut(id)?.nonces.burn(request.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.lp_withdraw(id, request)? {
                    Ok(()) => Ok(Verdict::Accepted),
                    Err(reason) => reject(reason),
                }
            }
            Action::SetReferrer(request) => {
                if request.deadline < now {
                    return reject(Reject::Expired);
                }
                if !self.account_mut(id)?.nonces.burn(request.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.set_referrer(id, request.referrer)? {
                    Ok(()) => Ok(Verdict::Accepted),
                    Err(reason) => reject(reason),
                }
            }
            Action::SetReferralSplit(request) => {
                if request.deadline < now {
                    return reject(Reject::Expired);
                }
                if !self.account_mut(id)?.nonces.burn(request.nonce) {
                    return reject(Reject::NonceUsed);
                }
                match self.set_referral_split(id, request.referrerShareBps)? {
                    Ok(()) => Ok(Verdict::Accepted),
                    Err(reason) => reject(reason),
                }
            }
        }
    }

    /// Applies what a shard matched for a micro-batch. The micro-batches of
    /// a shard are settled in the order of their heights.
    pub fn settle(&mut self, outcome: &Outcome) -> Result<(), Fault> {
        let key = (outcome.shard, outcome.start, outcome.height);
        let earlier = self
            .meta
            .pending
            .range((outcome.shard, 0, 0)..key)
            .any(|((shard, _, _), _)| *shard == outcome.shard);
        if earlier {
            return Err(Fault::Input(
                "micro-batch settled before an earlier one of its shard",
            ));
        }
        let Some(pending) = self.meta.pending.remove(&key) else {
            return Err(Fault::Input(
                "outcome of a micro-batch that was not reserved",
            ));
        };
        let settlement_token = self.config.params.settlement_token;
        let mut touched: Vec<AccountId> = Vec::new();
        // Fees of this micro-batch, and the rebates to pay out of them.
        let mut pool: Amount = 0;
        let mut rebates: Vec<(AccountId, Amount)> = Vec::new();
        for fill in &outcome.fills {
            let spec = self
                .config
                .market(fill.key.market)
                .ok_or(Fault::Corrupt("fill in an unknown market"))?;
            let value = num::notional(fill.price, fill.qty, spec.unit)?;
            let charge = self.charge(fill, spec, value)?;
            if charge.rebate > 0 {
                rebates.push((fill.key.account, charge.rebate));
            }
            let fee = charge.fee;
            if let Some(pair) = spec.spot {
                let fee = self.settle_spot(fill, &pair, value, fee)?;
                pool = num::add(pool, self.after_fill(fill, true, value, fee)?)?;
                continue;
            }
            let sums = self
                .meta
                .markets
                .get(&fill.key.market)
                .map(perp::MarketState::sums)
                .unwrap_or_default();
            let account = self.account_mut(fill.key.account)?;
            let before = account.size(fill.key.market);
            account.apply_fill(
                fill.key.market,
                fill.is_buy,
                fill.qty,
                num::signed(value)?,
                settlement_token,
                sums,
            )?;
            let after = account.size(fill.key.market);
            account.credit(
                settlement_token,
                num::signed(fee)?.checked_neg().ok_or(Fault::Overflow)?,
            )?;
            if fill.left == 0 {
                account
                    .remove_order(fill.key.nonce)
                    .ok_or(Fault::Corrupt("fill of no order"))?;
            } else {
                account
                    .order_mut(fill.key.nonce)
                    .ok_or(Fault::Corrupt("fill of no order"))?
                    .qty = fill.left;
            }
            pool = num::add(pool, self.after_fill(fill, false, value, fee)?)?;
            touched.push(fill.key.account);
            if self.is_liquidation_order(fill.key.account, fill.key.market, fill.key.nonce) {
                pool = num::add(pool, self.charge_liquidation(fill.key.account, value)?)?;
            }

            // Lots held long: every fill has its other side in the same
            // outcome, so the sum is whole again when the loop ends.
            let state = self.meta.markets.entry(fill.key.market).or_default();
            let held = |size: Size| u128::from(size.max(0).unsigned_abs());
            state.open_interest = state
                .open_interest
                .checked_add(held(after))
                .and_then(|sum| sum.checked_sub(held(before)))
                .ok_or(Fault::Corrupt("open interest below zero"))?;
        }
        let pool = self.pay_rebates(&rebates, pool)?;
        self.collect(pool)?;
        for trade in &outcome.trades {
            self.meta.markets.entry(trade.market).or_default().last = trade.price;
        }
        for top in &outcome.tops {
            let state = self.meta.markets.entry(top.market).or_default();
            state.bid = top.bid;
            state.ask = top.ask;
            state.impact_bid = top.impact_bid;
            state.impact_ask = top.impact_ask;
        }
        for closed in &outcome.closed {
            self.account_mut(closed.key.account)?
                .remove_order(closed.key.nonce);
        }
        touched.sort_unstable();
        touched.dedup();
        for id in touched {
            self.prune_reduce_only(id)?;
        }
        for purge in &pending.purges {
            self.finish_closing(purge.market)?;
        }
        Ok(())
    }

    /// Applies one side of a spot trade: the lots against their value in
    /// the settlement token. Returns the fee taken.
    ///
    /// The fee of a buy is taken from what the account has beyond what its
    /// open spot orders still hold, and never more: the hold of an order
    /// covers its fee, so less is left only when the fee of the market rose
    /// while the order rested, or losses elsewhere took the balance. A spot
    /// fee never leaves a balance below zero or an order without its hold.
    fn settle_spot(
        &mut self,
        fill: &Fill,
        pair: &Spot,
        value: Amount,
        fee: Amount,
    ) -> Result<Amount, Fault> {
        let quote = self.config.params.settlement_token;
        let lots = spot::base_amount(pair, fill.qty)?;
        let account = self.account_mut(fill.key.account)?;
        if fill.is_buy {
            account.credit(
                quote,
                num::signed(value)?.checked_neg().ok_or(Fault::Overflow)?,
            )?;
            account.credit(pair.base, num::signed(lots)?)?;
        } else {
            account.credit(
                pair.base,
                num::signed(lots)?.checked_neg().ok_or(Fault::Overflow)?,
            )?;
            if account.balance(pair.base) < 0 {
                return Err(Fault::Corrupt("spot sale of more than the balance"));
            }
        }
        if fill.left == 0 {
            account
                .remove_order(fill.key.nonce)
                .ok_or(Fault::Corrupt("fill of no order"))?;
        } else {
            account
                .order_mut(fill.key.nonce)
                .ok_or(Fault::Corrupt("fill of no order"))?
                .qty = fill.left;
        }
        if !fill.is_buy {
            // The fee of a sale comes out of what it is paid.
            let fee = fee.min(value);
            self.account_mut(fill.key.account)?
                .credit(quote, num::signed(num::sub(value, fee)?)?)?;
            return Ok(fee);
        }
        let account = self.account(fill.key.account)?;
        let held = spot::held_of(account, &self.config, quote)?;
        let balance = account.balance(quote);
        let room = if balance > 0 {
            num::unsigned(balance)?.saturating_sub(held)
        } else {
            0
        };
        let fee = fee.min(room);
        self.account_mut(fill.key.account)?.credit(
            quote,
            num::signed(fee)?.checked_neg().ok_or(Fault::Overflow)?,
        )?;
        Ok(fee)
    }

    /// Closes reduce-only orders that no longer reduce, after the position
    /// of the account changed.
    fn prune_reduce_only(&mut self, id: AccountId) -> Result<(), Fault> {
        let account = self.account(id)?;
        let mut stale = Vec::new();
        let mut room: BTreeMap<(MarketId, bool), u128> = BTreeMap::new();
        for order in &account.orders {
            if order.flags & order_flags::REDUCE_ONLY == 0 {
                continue;
            }
            let size = account.size(order.market);
            let against = if order.is_buy { size < 0 } else { size > 0 };
            let used = room.entry((order.market, order.is_buy)).or_insert(0);
            *used = num::add(*used, u128::from(order.qty))?;
            if !against || *used > u128::from(size.unsigned_abs()) {
                stale.push(OrderKey {
                    account: id,
                    market: order.market,
                    nonce: order.nonce,
                });
            }
        }
        for key in stale {
            let home = self
                .meta
                .homes
                .get(&key.market)
                .copied()
                .ok_or(Fault::Corrupt("open order in a market without a shard"))?;
            self.meta.directives.entry(home).or_default().push(key);
        }
        Ok(())
    }

    /// Voids every micro-batch that was reserved more than the maximum age
    /// ago, and with it the later ones of its shard, which build on it. The
    /// orders they added are taken off the accounts, and the cancels they
    /// carried are sent again. Returns the shards that must start again
    /// from their last settled micro-batch.
    pub fn expire(&mut self) -> Result<Vec<ShardId>, Fault> {
        let limit = u64::from(self.config.params.max_age_rounds);
        let round = self.meta.round;
        let mut shards: Vec<ShardId> = self
            .meta
            .pending
            .iter()
            .filter(|(_, pending)| round.saturating_sub(pending.round) > limit)
            .map(|((shard, _, _), _)| *shard)
            .collect();
        shards.dedup();
        for shard in &shards {
            let keys: Vec<BatchKey> = self
                .meta
                .pending
                .keys()
                .filter(|(s, _, _)| s == shard)
                .copied()
                .collect();
            for key in keys {
                let Some(pending) = self.meta.pending.remove(&key) else {
                    continue;
                };
                for order in pending.orders {
                    self.account_mut(order.account)?.remove_order(order.nonce);
                }
                self.meta
                    .directives
                    .entry(*shard)
                    .or_default()
                    .extend(pending.cancels);
            }
        }
        Ok(shards)
    }
}
