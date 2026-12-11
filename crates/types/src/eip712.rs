//! EIP-712 messages signed by users.
//!
//! Every message names the `account` it acts on and the `signer` that
//! authorizes it. In the MVP both are the same EOA. They are separate fields
//! so that agent keys can be enabled later without changing the formats.
//!
//! The Solidity definitions below are the specification: the EIP-712 type
//! strings, type hashes and signing hashes are derived from them. They are
//! checked against vectors produced with viem in `vectors/eip712.json`.

use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::{Eip712Domain, SolStruct, sol};
use borsh::{BorshDeserialize, BorshSerialize};

/// EIP-712 domain name.
pub const DOMAIN_NAME: &str = "GothamDEX";
/// EIP-712 domain version. Changes only with a hard fork of the message formats.
pub const DOMAIN_VERSION: &str = "1";

/// Bits of [`Order::flags`].
pub mod order_flags {
    /// Reject the order if it would match immediately.
    pub const POST_ONLY: u8 = 1;
    /// The order may only reduce an open position.
    pub const REDUCE_ONLY: u8 = 2;
    /// Immediate-or-cancel: the unfilled remainder is cancelled.
    pub const IOC: u8 = 4;
    /// Every defined bit.
    pub const ALL: u8 = POST_ONLY | REDUCE_ONLY | IOC;
}

sol! {
    /// Places a limit order on a perp or spot market.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct Order {
        address account;
        address signer;
        /// Market id from the on-chain market registry. It fixes the market
        /// type (perp or spot) and, for spot, the token pair.
        /// Ids are never reused and never change meaning.
        uint32 market;
        bool isBuy;
        /// Price in ticks of the market.
        uint64 price;
        /// Quantity in lots of the market.
        uint64 qty;
        /// Combination of the `order_flags` bits.
        uint8 flags;
        /// Unique per account. Also identifies the order for `Cancel`.
        uint64 nonce;
        /// Must equal the account's current cancel epoch.
        uint32 epoch;
        /// Unix time in seconds after which the order is rejected.
        uint64 deadline;
    }

    /// Cancels the order placed with `nonce`, and burns the nonce so that an
    /// order still in flight can no longer be accepted.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct Cancel {
        address account;
        address signer;
        uint64 nonce;
    }

    /// Cancels every open order of the account by raising its cancel epoch.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct CancelAll {
        address account;
        address signer;
        /// Must be greater than the account's current cancel epoch.
        uint32 newEpoch;
        uint64 deadline;
    }

    /// Withdraws `amount` of `token` from the account to `to` on L1.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct Withdraw {
        address account;
        address signer;
        address token;
        /// Amount in the smallest unit of the token.
        uint128 amount;
        /// L1 address that receives the funds.
        address to;
        uint64 nonce;
        uint64 deadline;
    }

    /// Sets the referrer of the account. Accepted once per account.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct SetReferrer {
        address account;
        address signer;
        address referrer;
        uint64 nonce;
        uint64 deadline;
    }

    /// Sets how a referrer splits the referral budget with its referees.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct SetReferralSplit {
        address account;
        address signer;
        /// Share of the referral budget kept by the referrer, in basis
        /// points. The rest is a fee discount for the referee.
                uint16 referrerShareBps;
        uint64 nonce;
        uint64 deadline;
    }

    /// Places an order once the mark price of its market reaches
    /// `triggerPrice`: a stop, or beside a position a take-profit or a
    /// stop-loss. Until then it holds no margin; `Cancel` with its nonce
    /// takes it back.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct Stop {
        address account;
        address signer;
        uint32 market;
        bool isBuy;
        /// In ticks of the market.
        uint64 triggerPrice;
        /// The order is placed when the mark price is at or above the
        /// trigger price; otherwise when it is at or below.
        bool triggerAbove;
        /// Limit price of the order that is placed, in ticks. One beyond
        /// the price band is brought to its edge.
        uint64 price;
        uint64 qty;
        /// As for `Order`.
        uint8 flags;
        uint64 nonce;
        uint32 epoch;
        /// Unix time in seconds after which the stop is void, and the
        /// deadline of the order it places.
        uint64 deadline;
    }

    /// Moves `amount` of the settlement token from the account to the LP
    /// vault, for shares of the vault at their value of the moment.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct LpDeposit {
        address account;
        address signer;
        uint128 amount;
        uint64 nonce;
        uint64 deadline;
    }

    /// Asks to turn `shares` of the LP vault back into the settlement
    /// token. They are paid at their value once the waiting time is over.
    #[derive(Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
    struct LpWithdraw {
        address account;
        address signer;
        uint128 shares;
        uint64 nonce;
        uint64 deadline;
    }
}

impl Order {
    /// Returns whether `flags` holds only defined bits in a valid combination.
    #[must_use]
    pub const fn flags_valid(&self) -> bool {
        let unknown = self.flags & !order_flags::ALL;
        let post_only_ioc = order_flags::POST_ONLY | order_flags::IOC;
        unknown == 0 && self.flags & post_only_ioc != post_only_ioc
    }
}

impl Stop {
    /// The order the stop places when it is triggered, at the limit price
    /// `price`.
    #[must_use]
    pub const fn order(&self, price: u64) -> Order {
        Order {
            account: self.account,
            signer: self.signer,
            market: self.market,
            isBuy: self.isBuy,
            price,
            qty: self.qty,
            flags: self.flags,
            nonce: self.nonce,
            epoch: self.epoch,
            deadline: self.deadline,
        }
    }
}

/// Builds the EIP-712 domain for one deployment.
///
/// `verifying_contract` is the Vault. Binding the chain and the contract
/// keeps a signature from being replayed on another chain or deployment.
#[must_use]
pub fn domain(chain_id: u64, verifying_contract: Address) -> Eip712Domain {
    Eip712Domain::new(
        Some(DOMAIN_NAME.into()),
        Some(DOMAIN_VERSION.into()),
        Some(U256::from(chain_id)),
        Some(verifying_contract),
        None,
    )
}

/// A user message of any kind.
///
/// In a micro-batch a message is preceded by one byte that names its kind:
/// the number written next to each kind below (`spec/batch.md`).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum Action {
    Order(Order) = 0,
    Cancel(Cancel) = 1,
    CancelAll(CancelAll) = 2,
    Withdraw(Withdraw) = 3,
    SetReferrer(SetReferrer) = 4,
    SetReferralSplit(SetReferralSplit) = 5,
    Stop(Stop) = 6,
    LpDeposit(LpDeposit) = 7,
    LpWithdraw(LpWithdraw) = 8,
}

impl Action {
    /// Account the message acts on.
    #[must_use]
    pub const fn account(&self) -> Address {
        match self {
            Self::Order(m) => m.account,
            Self::Cancel(m) => m.account,
            Self::CancelAll(m) => m.account,
            Self::Withdraw(m) => m.account,
            Self::SetReferrer(m) => m.account,
            Self::SetReferralSplit(m) => m.account,
            Self::Stop(m) => m.account,
            Self::LpDeposit(m) => m.account,
            Self::LpWithdraw(m) => m.account,
        }
    }

    /// Key that authorizes the message.
    #[must_use]
    pub const fn signer(&self) -> Address {
        match self {
            Self::Order(m) => m.signer,
            Self::Cancel(m) => m.signer,
            Self::CancelAll(m) => m.signer,
            Self::Withdraw(m) => m.signer,
            Self::SetReferrer(m) => m.signer,
            Self::SetReferralSplit(m) => m.signer,
            Self::Stop(m) => m.signer,
            Self::LpDeposit(m) => m.signer,
            Self::LpWithdraw(m) => m.signer,
        }
    }

    /// Hash that the signer signs: `keccak256(0x1901 ‖ domainSeparator ‖ hashStruct(message))`.
    #[must_use]
    pub fn signing_hash(&self, domain: &Eip712Domain) -> B256 {
        match self {
            Self::Order(m) => m.eip712_signing_hash(domain),
            Self::Cancel(m) => m.eip712_signing_hash(domain),
            Self::CancelAll(m) => m.eip712_signing_hash(domain),
            Self::Withdraw(m) => m.eip712_signing_hash(domain),
            Self::SetReferrer(m) => m.eip712_signing_hash(domain),
            Self::SetReferralSplit(m) => m.eip712_signing_hash(domain),
            Self::Stop(m) => m.eip712_signing_hash(domain),
            Self::LpDeposit(m) => m.eip712_signing_hash(domain),
            Self::LpWithdraw(m) => m.eip712_signing_hash(domain),
        }
    }
}
