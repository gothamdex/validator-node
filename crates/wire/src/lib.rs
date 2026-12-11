//! JSON forms of what clients send over the HTTP interfaces of a validator
//! node and of an access node, so both read the same requests.
//!
//! Integers that may not fit a JSON number (prices, quantities, amounts,
//! nonces) may be decimal strings or numbers.

use alloy_primitives::{Address, Bytes};
use gothamdex_types::auth::{AuthScheme, SigScheme, SignedAction};
use gothamdex_types::eip712::{
    Action, Cancel, CancelAll, LpDeposit, LpWithdraw, Order, SetReferralSplit, SetReferrer, Stop,
    Withdraw,
};
use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Text(String),
    Small(u64),
}

pub fn u64_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    match Number::deserialize(deserializer)? {
        Number::Text(text) => text.parse().map_err(serde::de::Error::custom),
        Number::Small(number) => Ok(number),
    }
}

pub fn u128_field<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
    match Number::deserialize(deserializer)? {
        Number::Text(text) => text.parse().map_err(serde::de::Error::custom),
        Number::Small(number) => Ok(u128::from(number)),
    }
}

/// A message as the EIP-712 types name its fields.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum ActionBody {
    #[serde(rename_all = "camelCase")]
    Order {
        account: Address,
        signer: Address,
        market: u32,
        is_buy: bool,
        #[serde(deserialize_with = "u64_field")]
        price: u64,
        #[serde(deserialize_with = "u64_field")]
        qty: u64,
        flags: u8,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        epoch: u32,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    Cancel {
        account: Address,
        signer: Address,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
    },
    #[serde(rename_all = "camelCase")]
    CancelAll {
        account: Address,
        signer: Address,
        new_epoch: u32,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    Withdraw {
        account: Address,
        signer: Address,
        token: Address,
        #[serde(deserialize_with = "u128_field")]
        amount: u128,
        to: Address,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    SetReferrer {
        account: Address,
        signer: Address,
        referrer: Address,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    SetReferralSplit {
        account: Address,
        signer: Address,
        referrer_share_bps: u16,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    Stop {
        account: Address,
        signer: Address,
        market: u32,
        is_buy: bool,
        #[serde(deserialize_with = "u64_field")]
        trigger_price: u64,
        trigger_above: bool,
        #[serde(deserialize_with = "u64_field")]
        price: u64,
        #[serde(deserialize_with = "u64_field")]
        qty: u64,
        flags: u8,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        epoch: u32,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    LpDeposit {
        account: Address,
        signer: Address,
        #[serde(deserialize_with = "u128_field")]
        amount: u128,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
    #[serde(rename_all = "camelCase")]
    LpWithdraw {
        account: Address,
        signer: Address,
        #[serde(deserialize_with = "u128_field")]
        shares: u128,
        #[serde(deserialize_with = "u64_field")]
        nonce: u64,
        #[serde(deserialize_with = "u64_field")]
        deadline: u64,
    },
}

impl From<ActionBody> for Action {
    fn from(body: ActionBody) -> Self {
        match body {
            ActionBody::Order {
                account,
                signer,
                market,
                is_buy,
                price,
                qty,
                flags,
                nonce,
                epoch,
                deadline,
            } => Self::Order(Order {
                account,
                signer,
                market,
                isBuy: is_buy,
                price,
                qty,
                flags,
                nonce,
                epoch,
                deadline,
            }),
            ActionBody::Cancel {
                account,
                signer,
                nonce,
            } => Self::Cancel(Cancel {
                account,
                signer,
                nonce,
            }),
            ActionBody::CancelAll {
                account,
                signer,
                new_epoch,
                deadline,
            } => Self::CancelAll(CancelAll {
                account,
                signer,
                newEpoch: new_epoch,
                deadline,
            }),
            ActionBody::Withdraw {
                account,
                signer,
                token,
                amount,
                to,
                nonce,
                deadline,
            } => Self::Withdraw(Withdraw {
                account,
                signer,
                token,
                amount,
                to,
                nonce,
                deadline,
            }),
            ActionBody::SetReferrer {
                account,
                signer,
                referrer,
                nonce,
                deadline,
            } => Self::SetReferrer(SetReferrer {
                account,
                signer,
                referrer,
                nonce,
                deadline,
            }),
            ActionBody::SetReferralSplit {
                account,
                signer,
                referrer_share_bps,
                nonce,
                deadline,
            } => Self::SetReferralSplit(SetReferralSplit {
                account,
                signer,
                referrerShareBps: referrer_share_bps,
                nonce,
                deadline,
            }),
            ActionBody::Stop {
                account,
                signer,
                market,
                is_buy,
                trigger_price,
                trigger_above,
                price,
                qty,
                flags,
                nonce,
                epoch,
                deadline,
            } => Self::Stop(Stop {
                account,
                signer,
                market,
                isBuy: is_buy,
                triggerPrice: trigger_price,
                triggerAbove: trigger_above,
                price,
                qty,
                flags,
                nonce,
                epoch,
                deadline,
            }),
            ActionBody::LpDeposit {
                account,
                signer,
                amount,
                nonce,
                deadline,
            } => Self::LpDeposit(LpDeposit {
                account,
                signer,
                amount,
                nonce,
                deadline,
            }),
            ActionBody::LpWithdraw {
                account,
                signer,
                shares,
                nonce,
                deadline,
            } => Self::LpWithdraw(LpWithdraw {
                account,
                signer,
                shares,
                nonce,
                deadline,
            }),
        }
    }
}

/// A signed message as a client sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedBody {
    #[serde(default)]
    pub auth: u8,
    #[serde(default)]
    pub sig_scheme: u8,
    pub action: ActionBody,
    pub signature: Bytes,
}

/// Why a [`SignedBody`] is not a signed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyError {
    UnknownAuthScheme,
    UnknownSignatureScheme,
}

impl core::fmt::Display for BodyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::UnknownAuthScheme => "unknown auth scheme",
            Self::UnknownSignatureScheme => "unknown signature scheme",
        })
    }
}

impl std::error::Error for BodyError {}

impl TryFrom<SignedBody> for SignedAction {
    type Error = BodyError;

    fn try_from(body: SignedBody) -> Result<Self, Self::Error> {
        Ok(Self {
            auth: AuthScheme::try_from(body.auth).map_err(|_| BodyError::UnknownAuthScheme)?,
            sig_scheme: SigScheme::try_from(body.sig_scheme)
                .map_err(|_| BodyError::UnknownSignatureScheme)?,
            action: body.action.into(),
            signature: body.signature,
        })
    }
}
