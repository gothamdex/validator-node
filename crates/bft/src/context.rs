//! What Malachite asks of the application to be run with its types.

use alloy_primitives::B256;
use bytes::Bytes;
use malachitebft_app_channel::app::types::core::{
    Context, LinearTimeouts, NilOrVal, Round, VoteType,
};
use malachitebft_signing_ed25519::Ed25519;

use crate::types::{
    Height, Operator, Parcel, Proposal, Validator, ValidatorSet, Value, ValueId, Vote,
};

/// One instance of consensus: a shard, or the settlement.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// What tells this instance from every other one
    /// ([`crate::committee::Committee::scope`]). The order of the proposers
    /// is drawn from it.
    scope: B256,
}

impl Ctx {
    #[must_use]
    pub fn new(scope: B256) -> Self {
        Self { scope }
    }

    #[must_use]
    pub fn scope(&self) -> &B256 {
        &self.scope
    }
}

impl Context for Ctx {
    type Address = Operator;
    type ProposalPart = Parcel;
    type Height = Height;
    type Proposal = Proposal;
    type ValidatorSet = ValidatorSet;
    type Validator = Validator;
    type Timeouts = LinearTimeouts;
    type Value = Value;
    type Vote = Vote;
    type Extension = Bytes;
    type SigningScheme = Ed25519;

    fn select_proposer<'a>(
        &self,
        validator_set: &'a ValidatorSet,
        height: Height,
        round: Round,
    ) -> &'a Validator {
        validator_set.proposer(&self.scope, height.0, round.as_u32().unwrap_or(0))
    }

    fn new_proposal(
        &self,
        height: Height,
        round: Round,
        value: Value,
        pol_round: Round,
        address: Operator,
    ) -> Proposal {
        Proposal {
            height,
            round,
            value,
            pol_round,
            proposer: address,
        }
    }

    fn new_prevote(
        &self,
        height: Height,
        round: Round,
        value_id: NilOrVal<ValueId>,
        address: Operator,
    ) -> Vote {
        Vote {
            typ: VoteType::Prevote,
            height,
            round,
            value: value_id,
            voter: address,
            extension: None,
        }
    }

    fn new_precommit(
        &self,
        height: Height,
        round: Round,
        value_id: NilOrVal<ValueId>,
        address: Operator,
    ) -> Vote {
        Vote {
            typ: VoteType::Precommit,
            height,
            round,
            value: value_id,
            voter: address,
            extension: None,
        }
    }
}
