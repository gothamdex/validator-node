//! The types Malachite is run with.
//!
//! A value is only its id: 32 bytes. What the id stands for (a micro-batch
//! of a shard, a step of the settlement) is kept by the application, which
//! sends it to the other nodes as one signed [`Parcel`].

use std::fmt;
use std::sync::Arc;

use alloy_primitives::{Address, B256, Keccak256};
use anyhow::{bail, ensure};
use borsh::{BorshDeserialize, BorshSerialize};
use malachitebft_app_channel::app::types::core::{
    self, NilOrVal, Round, SignedExtension, VoteType, VotingPower,
};
use malachitebft_signing_ed25519::PublicKey;

use crate::context::Ctx;

/// Position in the chain of an instance: the height of a micro-batch in a
/// shard, the number of a step in the settlement. The first is 1.
#[derive(Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Height(pub u64);

impl fmt::Display for Height {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for Height {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Height({})", self.0)
    }
}

impl core::Height for Height {
    const ZERO: Self = Self(0);
    const INITIAL: Self = Self(1);

    fn increment_by(&self, n: u64) -> Self {
        Self(self.0.saturating_add(n))
    }

    fn decrement_by(&self, n: u64) -> Option<Self> {
        self.0.checked_sub(n).map(Self)
    }

    fn as_u64(&self) -> u64 {
        self.0
    }
}

/// A validator, named by its operator address in the validator registry.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, BorshSerialize, BorshDeserialize)]
pub struct Operator(pub [u8; 20]);

impl Operator {
    #[must_use]
    pub fn address(&self) -> Address {
        Address::from(self.0)
    }
}

impl From<Address> for Operator {
    fn from(address: Address) -> Self {
        Self(address.into_array())
    }
}

impl fmt::Display for Operator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.address().fmt(f)
    }
}

impl fmt::Debug for Operator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Operator({})", self.address())
    }
}

impl core::Address for Operator {}

/// What consensus agrees on: the id of a micro-batch or of a step.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueId(pub B256);

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValueId({})", self.0)
    }
}

/// The value as consensus carries it: nothing but its id.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Value(pub ValueId);

impl core::Value for Value {
    type Id = ValueId;

    fn id(&self) -> ValueId {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vote {
    pub typ: VoteType,
    pub height: Height,
    pub round: Round,
    pub value: NilOrVal<ValueId>,
    pub voter: Operator,
    pub extension: Option<SignedExtension<Ctx>>,
}

impl core::Vote<Ctx> for Vote {
    fn height(&self) -> Height {
        self.height
    }

    fn round(&self) -> Round {
        self.round
    }

    fn value(&self) -> &NilOrVal<ValueId> {
        &self.value
    }

    fn take_value(self) -> NilOrVal<ValueId> {
        self.value
    }

    fn vote_type(&self) -> VoteType {
        self.typ
    }

    fn validator_address(&self) -> &Operator {
        &self.voter
    }

    fn extension(&self) -> Option<&SignedExtension<Ctx>> {
        self.extension.as_ref()
    }

    fn take_extension(&mut self) -> Option<SignedExtension<Ctx>> {
        self.extension.take()
    }

    fn extend(self, extension: SignedExtension<Ctx>) -> Self {
        Self {
            extension: Some(extension),
            ..self
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub height: Height,
    pub round: Round,
    pub value: Value,
    pub pol_round: Round,
    pub proposer: Operator,
}

impl core::Proposal<Ctx> for Proposal {
    fn height(&self) -> Height {
        self.height
    }

    fn round(&self) -> Round {
        self.round
    }

    fn value(&self) -> &Value {
        &self.value
    }

    fn take_value(self) -> Value {
        self.value
    }

    fn pol_round(&self) -> Round {
        self.pol_round
    }

    fn validator_address(&self) -> &Operator {
        &self.proposer
    }
}

/// A proposed value on its way to the other nodes, in one piece: values
/// here are lists of hashes and certificates, far below the size at which
/// cutting them up would pay.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Parcel {
    pub height: u64,
    pub round: u32,
    /// The round the proposer saw two thirds of the prevotes for this value
    /// in, when it proposes the value again.
    pub pol_round: Option<u32>,
    pub proposer: Operator,
    /// What the application of the instance makes the value from.
    pub body: Vec<u8>,
    /// The proposer's signature on all of the above
    /// ([`crate::signing::parcel_bytes`]).
    pub signature: [u8; 64],
}

impl core::ProposalPart<Ctx> for Parcel {
    fn is_first(&self) -> bool {
        true
    }

    fn is_last(&self) -> bool {
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Validator {
    pub operator: Operator,
    /// The key of the node: it signs votes and names the node on the network.
    pub key: PublicKey,
    /// Every seat has one vote.
    pub power: VotingPower,
    /// How likely the validator is to lead a height: its stake.
    pub weight: u64,
}

impl core::Validator<Ctx> for Validator {
    fn address(&self) -> &Operator {
        &self.operator
    }

    fn public_key(&self) -> &PublicKey {
        &self.key
    }

    fn voting_power(&self) -> VotingPower {
        self.power
    }
}

/// The voters of an instance. The position of a voter in the list is its
/// bit in the `signers` of the certificates of the instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatorSet {
    validators: Arc<Vec<Validator>>,
}

impl ValidatorSet {
    pub fn new(validators: Vec<Validator>) -> anyhow::Result<Self> {
        ensure!(!validators.is_empty(), "an instance needs a voter");
        let mut seen: Vec<Operator> = validators.iter().map(|v| v.operator).collect();
        seen.sort_unstable();
        seen.dedup();
        ensure!(seen.len() == validators.len(), "a voter is named twice");
        let mut power: u64 = 0;
        for validator in &validators {
            ensure!(
                validator.power != 0 && validator.weight != 0,
                "voter {} has no vote or no weight",
                validator.operator
            );
            let Some(sum) = power.checked_add(validator.power) else {
                bail!("the votes of the voters do not fit a number");
            };
            power = sum;
        }
        Ok(Self {
            validators: Arc::new(validators),
        })
    }

    #[must_use]
    pub fn validators(&self) -> &[Validator] {
        &self.validators
    }

    #[must_use]
    pub fn position(&self, operator: &Operator) -> Option<usize> {
        self.validators.iter().position(|v| v.operator == *operator)
    }

    /// How many voters may be faulty with the rest still deciding.
    #[must_use]
    pub fn faulty(&self) -> usize {
        self.validators.len().saturating_sub(1) / 3
    }

    /// Who proposes in `round` of `height`: round 0 is the leader of the
    /// height, rounds 1 and 2 its two stand-ins, and so on through every
    /// voter before any comes again. The order is drawn by weight, without
    /// putting a voter back, from `seed` and the height alone, so every
    /// node computes the same one.
    #[must_use]
    pub fn proposer(&self, seed: &B256, height: u64, round: u32) -> &Validator {
        let count = self.validators.len().max(1);
        let turn = usize::try_from(round).unwrap_or(0) % count;
        let mut left: Vec<&Validator> = self.validators.iter().collect();
        let mut chosen = None;
        for pick in 0..=turn {
            let total: u128 = left.iter().map(|v| u128::from(v.weight)).sum();
            let mut hasher = Keccak256::new();
            hasher.update(seed);
            hasher.update(height.to_le_bytes());
            hasher.update(u64::try_from(pick).unwrap_or(u64::MAX).to_le_bytes());
            let hash = hasher.finalize();
            let mut low = [0u8; 16];
            low.copy_from_slice(&hash[..16]);
            let draw = u128::from_le_bytes(low) % total.max(1);
            let mut below: u128 = 0;
            let mut at = 0;
            for (slot, validator) in left.iter().enumerate() {
                below = below.saturating_add(u128::from(validator.weight));
                if draw < below {
                    at = slot;
                    break;
                }
            }
            chosen = Some(left.remove(at));
        }
        chosen
            .or_else(|| self.validators.first())
            .expect("a validator set is never empty")
    }
}

impl core::ValidatorSet<Ctx> for ValidatorSet {
    fn count(&self) -> usize {
        self.validators.len()
    }

    fn total_voting_power(&self) -> VotingPower {
        self.validators
            .iter()
            .fold(0, |sum: u64, v| sum.saturating_add(v.power))
    }

    fn get_by_address(&self, address: &Operator) -> Option<&Validator> {
        self.validators.iter().find(|v| v.operator == *address)
    }

    fn get_by_index(&self, index: usize) -> Option<&Validator> {
        self.validators.get(index)
    }
}
