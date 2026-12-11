//! Fees: what a fill costs, what goes back to makers and referrers, and who
//! the rest is for.
//!
//! A fill pays the fee of its market, less what the fee tier of the account
//! takes off. The tier follows what the account traded in the last 14 days,
//! a spot trade counted twice.
//!
//! An account that made at least `maker_rebate_share_ppm` of all maker
//! volume of the last 14 days pays no maker fee, and is paid
//! `maker_rebate_ppm` of the value of each perp trade it made. Rebates are
//! never more than the least the taker of the same trade can have paid
//! after its tier and its referral, so trading with oneself for the rebate
//! always costs. They are paid out of the fees of the same micro-batch, in
//! the order of the fills, and stop if those are used up: the fees never go
//! below zero.
//!
//! Of the taker fee of an account that was referred, `referral_bps` go to
//! the one who referred it and back to the account itself, split as the
//! referrer chose.
//!
//! What is left is the net fee. It is written to five shares, in this
//! order: the buyers of the private sale, until their cap; the DAO fund; the
//! LP vault, a share of what is left after those two that falls with time;
//! the validators; and the buyback fund, which takes the rest. The share of
//! the LP vault is paid into the vault's balance at once; the others are
//! counted here and stay with the exchange. Half of every liquidation fee
//! goes to the LP vault before any of this, and the other half is net fee.
//! The five shares always add up to `Meta::fees`.
//!
//! An account that places many orders that do not trade pays for each one
//! beyond its allowance of the day (`FeeRules::orders_per_fill`).

use alloy_primitives::Address;
use borsh::{BorshDeserialize, BorshSerialize};

use super::{PPM, Reject, Settlement};
use crate::account::{AccountId, REFERRER_SHARE_BPS};
use crate::fault::Fault;
use crate::flow::Fill;
use crate::market::{MAX_FEE_DISCOUNT_BPS, MarketSpec};
use crate::num::{self, Amount, BPS, Overflow, Rounding};

const DAY_MS: u64 = 86_400_000;

/// Days each of the first two rates of the LP vault lasts: three months.
const LP_STEP_DAYS: u64 = 90;

/// The net fees by who they are for, since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct FeeShares {
    pub private_sale: Amount,
    pub dao: Amount,
    pub lp_vault: Amount,
    pub validators: Amount,
    pub buyback: Amount,
}

impl FeeShares {
    pub fn total(&self) -> Result<Amount, Overflow> {
        let sum = num::add(self.private_sale, self.dao)?;
        let sum = num::add(sum, self.lp_vault)?;
        let sum = num::add(sum, self.validators)?;
        num::add(sum, self.buyback)
    }
}

/// Where an account stands with the fees, for showing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeeStatus {
    /// What the account traded in the last 14 days, a spot trade counted
    /// twice, and what of its trades it made.
    pub traded: Amount,
    pub made: Amount,
    /// What all accounts made in that time.
    pub all_made: Amount,
    /// What its tier takes off its fees, in basis points.
    pub discount_bps: u32,
    /// Whether it gets the maker rebate now.
    pub rebated: bool,
    pub referrer: Option<Address>,
    /// What it keeps of the referrals of those it referred, in basis
    /// points.
    pub referrer_share_bps: u16,
}

/// What a fill costs the account, and what the account is paid for it.
pub(super) struct Charge {
    pub fee: Amount,
    pub rebate: Amount,
}

impl Settlement {
    /// The day of the round being applied.
    pub(super) fn day(&self) -> u64 {
        self.meta.time_ms.checked_div(DAY_MS).unwrap_or(0)
    }

    /// Whether an account that made `made` in the last 14 days gets the
    /// maker rebate. The LP vault does not: it has its share of the fees.
    fn is_rebated(&self, address: Address, made: Amount, day: u64) -> Result<bool, Fault> {
        let share = self.config.params.fees.maker_rebate_share_ppm;
        if share == 0 || address == self.config.params.lp_vault {
            return Ok(false);
        }
        let (_, all) = self.meta.volume.sums(day)?;
        if all == 0 {
            return Ok(false);
        }
        let have = made.checked_mul(PPM).ok_or(Fault::Overflow)?;
        let need = all
            .checked_mul(Amount::from(share))
            .ok_or(Fault::Overflow)?;
        Ok(have >= need)
    }

    /// What the tier of an account that traded `traded` takes off its fees,
    /// in basis points.
    fn discount(&self, traded: Amount) -> u32 {
        self.config
            .params
            .fees
            .tiers
            .iter()
            .rev()
            .find(|tier| traded >= tier.volume)
            .map_or(0, |tier| tier.discount_bps)
            .min(MAX_FEE_DISCOUNT_BPS)
    }

    /// Where the account stands with the fees at the round being applied.
    pub fn fee_status(&self, id: AccountId) -> Result<FeeStatus, Fault> {
        let day = self.day();
        let account = self.account(id)?;
        let (traded, made) = account.volume.sums(day)?;
        let (_, all_made) = self.meta.volume.sums(day)?;
        Ok(FeeStatus {
            traded,
            made,
            all_made,
            discount_bps: self.discount(traded),
            rebated: self.is_rebated(account.address, made, day)?,
            referrer: account.referrer,
            referrer_share_bps: account.referral_share_bps.unwrap_or(REFERRER_SHARE_BPS),
        })
    }

    /// What a fill of `value` costs, by what the account traded before it.
    pub(super) fn charge(
        &self,
        fill: &Fill,
        spec: &MarketSpec,
        value: Amount,
    ) -> Result<Charge, Fault> {
        let rules = &self.config.params.fees;
        let day = self.day();
        let account = self.account(fill.key.account)?;
        let (traded, made) = account.volume.sums(day)?;
        if fill.maker && self.is_rebated(account.address, made, day)? {
            let rebate = if spec.spot.is_some() {
                0
            } else {
                // The least a taker pays in this market, in millionths:
                // the highest tier, and a referral.
                let kept = BPS.saturating_sub(MAX_FEE_DISCOUNT_BPS);
                let after_referral = BPS.saturating_sub(rules.referral_bps);
                let least = num::bps(Amount::from(spec.taker_fee_ppm), kept, Rounding::Down)?;
                let least = num::bps(least, after_referral, Rounding::Down)?;
                let rate = Amount::from(rules.maker_rebate_ppm).min(least);
                num::mul_div(value, rate, PPM, Rounding::Down)?
            };
            return Ok(Charge { fee: 0, rebate });
        }
        let rate = if fill.maker {
            spec.maker_fee_ppm
        } else {
            spec.taker_fee_ppm
        };
        let full = num::mul_div(value, Amount::from(rate), PPM, Rounding::Up)?;
        let off = num::bps(full, self.discount(traded), Rounding::Down)?;
        Ok(Charge {
            fee: num::sub(full, off)?,
            rebate: 0,
        })
    }

    /// Books a fill that cost `fee`: its volume, its count, and the
    /// referral when the account took. Returns what is left of the fee.
    pub(super) fn after_fill(
        &mut self,
        fill: &Fill,
        spot: bool,
        value: Amount,
        fee: Amount,
    ) -> Result<Amount, Fault> {
        let day = self.day();
        let traded = if spot { num::add(value, value)? } else { value };
        let made = if fill.maker { value } else { 0 };
        let account = self.account_mut(fill.key.account)?;
        account.volume.add(day, traded, made)?;
        let activity = account.activity.on(day);
        activity.fills = activity.fills.saturating_add(1);
        // Both sides of a trade are counted in what was traded, and its
        // one maker in what was made.
        self.meta.volume.add(day, traded, made)?;
        if fill.maker {
            return Ok(fee);
        }
        let paid = self.pay_referral(fill.key.account, fee)?;
        Ok(num::sub(fee, paid)?)
    }

    /// Pays the referral of a taker fee. Returns what was paid, never more
    /// than `referral_bps` of the fee.
    fn pay_referral(&mut self, id: AccountId, fee: Amount) -> Result<Amount, Fault> {
        let Some(referrer) = self.account(id)?.referrer else {
            return Ok(0);
        };
        let Some(to) = self.accounts.id(referrer) else {
            return Ok(0);
        };
        let budget = num::bps(fee, self.config.params.fees.referral_bps, Rounding::Down)?;
        if budget == 0 {
            return Ok(0);
        }
        let share = self
            .account(to)?
            .referral_share_bps
            .unwrap_or(REFERRER_SHARE_BPS);
        let kept = num::bps(budget, u32::from(share).min(BPS), Rounding::Down)?;
        let back = num::sub(budget, kept)?;
        let token = self.config.params.settlement_token;
        if kept > 0 {
            self.account_mut(to)?.credit(token, num::signed(kept)?)?;
        }
        if back > 0 {
            self.account_mut(id)?.credit(token, num::signed(back)?)?;
        }
        self.meta.referrals = num::add(self.meta.referrals, budget)?;
        Ok(budget)
    }

    /// Pays the rebates of a micro-batch out of its fees, in the order of
    /// the fills, as long as fees are left. Returns what is left.
    pub(super) fn pay_rebates(
        &mut self,
        owed: &[(AccountId, Amount)],
        mut pool: Amount,
    ) -> Result<Amount, Fault> {
        let token = self.config.params.settlement_token;
        for (id, rebate) in owed {
            let paid = (*rebate).min(pool);
            if paid == 0 {
                continue;
            }
            self.account_mut(*id)?.credit(token, num::signed(paid)?)?;
            pool = num::sub(pool, paid)?;
            self.meta.rebates = num::add(self.meta.rebates, paid)?;
        }
        Ok(pool)
    }

    /// Share of the LP vault now, in basis points of what is left after
    /// the private sale and the DAO fund.
    fn lp_bps(&self) -> u32 {
        let rules = &self.config.params.fees;
        if rules.mainnet_ms == 0 {
            return rules.lp_bps_first;
        }
        let days = self
            .meta
            .time_ms
            .saturating_sub(rules.mainnet_ms)
            .checked_div(DAY_MS)
            .unwrap_or(0);
        if days < LP_STEP_DAYS {
            rules.lp_bps_first
        } else if days < LP_STEP_DAYS.saturating_mul(2) {
            rules.lp_bps_second
        } else {
            rules.lp_bps_after
        }
    }

    /// Takes `net` into the fees and writes it to who it is for.
    pub(super) fn collect(&mut self, net: Amount) -> Result<(), Fault> {
        if net == 0 {
            return Ok(());
        }
        let rules = &self.config.params.fees;
        let validators_bps = if rules.tge_ms != 0 && self.meta.time_ms >= rules.tge_ms {
            rules.validators_bps_after_tge
        } else {
            rules.validators_bps
        };
        let private_room = rules
            .private_sale_cap
            .saturating_sub(self.meta.shares.private_sale);
        let private_sale = num::bps(net, rules.private_sale_bps, Rounding::Down)?
            .min(private_room)
            .min(net);
        let mut rest = num::sub(net, private_sale)?;
        let dao = num::bps(net, rules.dao_bps, Rounding::Down)?.min(rest);
        rest = num::sub(rest, dao)?;
        let lp_vault = num::bps(rest, self.lp_bps(), Rounding::Down)?.min(rest);
        rest = num::sub(rest, lp_vault)?;
        let validators = num::bps(net, validators_bps, Rounding::Down)?.min(rest);
        let buyback = num::sub(rest, validators)?;

        if lp_vault > 0 {
            let vault = self.vault()?;
            let token = self.config.params.settlement_token;
            self.account_mut(vault)?
                .credit(token, num::signed(lp_vault)?)?;
        }
        let shares = &mut self.meta.shares;
        shares.private_sale = num::add(shares.private_sale, private_sale)?;
        shares.dao = num::add(shares.dao, dao)?;
        shares.lp_vault = num::add(shares.lp_vault, lp_vault)?;
        shares.validators = num::add(shares.validators, validators)?;
        shares.buyback = num::add(shares.buyback, buyback)?;
        self.meta.fees = num::add(self.meta.fees, net)?;
        if self.meta.shares.total()? != self.meta.fees {
            return Err(Fault::Corrupt("fee shares do not add up to the fees"));
        }
        Ok(())
    }

    /// Counts an order the account sent, and takes the fee for it when the
    /// account is past what it may send for its fills of the day. Refuses
    /// the order when the account cannot spare the fee.
    pub(super) fn count_order(&mut self, id: AccountId) -> Result<Result<(), Reject>, Fault> {
        let day = self.day();
        let rules = &self.config.params.fees;
        let (per_fill, free, fee) = (rules.orders_per_fill, rules.free_orders, rules.spam_fee);
        let activity = self.account_mut(id)?.activity.on(day);
        activity.orders = activity.orders.saturating_add(1);
        let (orders, fills) = (activity.orders, activity.fills);
        if per_fill == 0 || fee == 0 {
            return Ok(Ok(()));
        }
        let allowed = u64::from(fills)
            .saturating_mul(u64::from(per_fill))
            .saturating_add(u64::from(free));
        if u64::from(orders) <= allowed {
            return Ok(Ok(()));
        }
        let token = self.config.params.settlement_token;
        if self.spare(id, token)? < fee {
            return Ok(Err(Reject::RateLimited));
        }
        self.account_mut(id)?.credit(
            token,
            num::signed(fee)?.checked_neg().ok_or(Fault::Overflow)?,
        )?;
        self.collect(fee)?;
        Ok(Ok(()))
    }

    /// Records who referred the account: once, an account that exists, and
    /// not the account itself.
    pub(super) fn set_referrer(
        &mut self,
        id: AccountId,
        referrer: Address,
    ) -> Result<Result<(), Reject>, Fault> {
        let account = self.account(id)?;
        if account.referrer.is_some()
            || account.address == referrer
            || self.accounts.id(referrer).is_none()
        {
            return Ok(Err(Reject::Referral));
        }
        self.account_mut(id)?.referrer = Some(referrer);
        Ok(Ok(()))
    }

    /// Sets what the account keeps of the referrals of those it referred,
    /// from the next fill on.
    pub(super) fn set_referral_split(
        &mut self,
        id: AccountId,
        share_bps: u16,
    ) -> Result<Result<(), Reject>, Fault> {
        if u32::from(share_bps) > BPS {
            return Ok(Err(Reject::Referral));
        }
        self.account_mut(id)?.referral_share_bps = Some(share_bps);
        Ok(Ok(()))
    }

    /// Records a referral made before the exchange started, and opens the
    /// two accounts when they are new. Whoever calls has checked that the
    /// account signed it. Returns whether it was taken: not when the
    /// account has a referrer already, or names itself.
    pub fn import_referral(&mut self, account: Address, referrer: Address) -> Result<bool, Fault> {
        if account == referrer {
            return Ok(false);
        }
        self.accounts.open(referrer)?;
        let id = self.accounts.open(account)?;
        if self.account(id)?.referrer.is_some() {
            return Ok(false);
        }
        self.account_mut(id)?.referrer = Some(referrer);
        Ok(true)
    }
}
