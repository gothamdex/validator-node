//! What the node key signs, and how it is checked.
//!
//! Every signature covers the scope of its instance, so a vote cast in one
//! shard is not a vote in another shard, in the settlement, or on another
//! network.

use alloy_primitives::{B256, keccak256};
use async_trait::async_trait;
use bytes::Bytes;
use malachitebft_app_channel::app::types::core::{
    NilOrVal, Round, SignedExtension, SignedProposal, SignedVote, ValidatorProof,
    VoteExtensionScope, VoteType,
};
use malachitebft_app_channel::{Signer, Verifier};
use malachitebft_signing::{Error, VerificationResult};
use malachitebft_signing_ed25519::{PrivateKey, PublicKey, Signature};

use crate::context::Ctx;
use crate::types::{Parcel, Proposal, Vote};

const DOMAIN: &[u8] = b"GothamDEX consensus v0";

const VOTE: u8 = 1;
const PROPOSAL: u8 = 2;
const EXTENSION: u8 = 3;
const PARCEL: u8 = 4;

fn begin(kind: u8, scope: &B256) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(192);
    bytes.extend_from_slice(DOMAIN);
    bytes.push(kind);
    bytes.extend_from_slice(scope.as_slice());
    bytes
}

fn put_round(bytes: &mut Vec<u8>, round: Round) {
    bytes.extend_from_slice(&round.as_i64().to_le_bytes());
}

fn put_value(bytes: &mut Vec<u8>, value: Option<&B256>) {
    match value {
        Some(id) => {
            bytes.push(1);
            bytes.extend_from_slice(id.as_slice());
        }
        None => bytes.push(0),
    }
}

/// The bytes a vote is signed over. Its extension has a signature of its
/// own and is not part of them.
#[must_use]
pub fn vote_bytes(scope: &B256, vote: &Vote) -> Vec<u8> {
    let mut bytes = begin(VOTE, scope);
    bytes.push(match vote.typ {
        VoteType::Prevote => 0,
        VoteType::Precommit => 1,
    });
    bytes.extend_from_slice(&vote.height.0.to_le_bytes());
    put_round(&mut bytes, vote.round);
    match &vote.value {
        NilOrVal::Nil => put_value(&mut bytes, None),
        NilOrVal::Val(id) => put_value(&mut bytes, Some(&id.0)),
    }
    bytes.extend_from_slice(&vote.voter.0);
    bytes
}

#[must_use]
pub fn proposal_bytes(scope: &B256, proposal: &Proposal) -> Vec<u8> {
    let mut bytes = begin(PROPOSAL, scope);
    bytes.extend_from_slice(&proposal.height.0.to_le_bytes());
    put_round(&mut bytes, proposal.round);
    put_value(&mut bytes, Some(&proposal.value.0.0));
    put_round(&mut bytes, proposal.pol_round);
    bytes.extend_from_slice(&proposal.proposer.0);
    bytes
}

/// The bytes the extension of a precommit is signed over: the precommit it
/// belongs to, then the extension.
#[must_use]
pub fn extension_bytes(scope: &B256, of: &VoteExtensionScope<Ctx>, extension: &[u8]) -> Vec<u8> {
    let mut bytes = begin(EXTENSION, scope);
    bytes.extend_from_slice(&of.height.0.to_le_bytes());
    put_round(&mut bytes, of.round);
    put_value(&mut bytes, Some(&of.value_id.0));
    bytes.extend_from_slice(&of.validator_address.0);
    bytes.extend_from_slice(&(extension.len() as u64).to_le_bytes());
    bytes.extend_from_slice(extension);
    bytes
}

/// The bytes the proposer signs a parcel over.
#[must_use]
pub fn parcel_bytes(scope: &B256, parcel: &Parcel) -> Vec<u8> {
    let mut bytes = begin(PARCEL, scope);
    bytes.extend_from_slice(&parcel.height.to_le_bytes());
    bytes.extend_from_slice(&parcel.round.to_le_bytes());
    match parcel.pol_round {
        Some(round) => {
            bytes.push(1);
            bytes.extend_from_slice(&round.to_le_bytes());
        }
        None => bytes.push(0),
    }
    bytes.extend_from_slice(&parcel.proposer.0);
    bytes.extend_from_slice(keccak256(&parcel.body).as_slice());
    bytes
}

fn holds(key: &PublicKey, bytes: &[u8], signature: &Signature) -> VerificationResult {
    VerificationResult::from_bool(key.verify(bytes, signature).is_ok())
}

/// Checks the signatures of one instance.
#[derive(Clone, Debug)]
pub struct Checker {
    scope: B256,
}

impl Checker {
    #[must_use]
    pub fn new(scope: B256) -> Self {
        Self { scope }
    }

    /// Whether `key` signed the parcel.
    #[must_use]
    pub fn parcel(&self, parcel: &Parcel, key: &PublicKey) -> bool {
        let signature = Signature::from_bytes(parcel.signature);
        key.verify(&parcel_bytes(&self.scope, parcel), &signature)
            .is_ok()
    }
}

#[async_trait]
impl Verifier<Ctx> for Checker {
    async fn verify_signed_vote(
        &self,
        vote: &Vote,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        Ok(holds(public_key, &vote_bytes(&self.scope, vote), signature))
    }

    async fn verify_signed_proposal(
        &self,
        proposal: &Proposal,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        Ok(holds(
            public_key,
            &proposal_bytes(&self.scope, proposal),
            signature,
        ))
    }

    async fn verify_signed_vote_extension(
        &self,
        scope: &VoteExtensionScope<Ctx>,
        extension: &Bytes,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        Ok(holds(
            public_key,
            &extension_bytes(&self.scope, scope, extension),
            signature,
        ))
    }

    async fn verify_validator_proof(
        &self,
        proof: &ValidatorProof<Ctx>,
    ) -> Result<VerificationResult, Error> {
        let key = proof.decoded_public_key().map_err(|error| {
            Error::from_source(format!("the key of a validator proof: {error}"))
        })?;
        Ok(holds(&key, &proof.preimage(), &proof.signature))
    }
}

/// Signs for a voter of one instance, and checks like [`Checker`].
#[derive(Clone)]
pub struct Keys {
    checker: Checker,
    key: PrivateKey,
}

impl core::fmt::Debug for Keys {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Keys")
            .field("scope", &self.checker.scope)
            .finish_non_exhaustive()
    }
}

impl Keys {
    #[must_use]
    pub fn new(scope: B256, key: PrivateKey) -> Self {
        Self {
            checker: Checker::new(scope),
            key,
        }
    }

    #[must_use]
    pub fn public(&self) -> PublicKey {
        self.key.public_key()
    }

    /// Signs a parcel this node proposes.
    pub fn seal(&self, parcel: &mut Parcel) {
        parcel.signature = self
            .key
            .sign(&parcel_bytes(&self.checker.scope, parcel))
            .to_bytes();
    }
}

#[async_trait]
impl Signer<Ctx> for Keys {
    async fn sign_vote(&self, vote: Vote) -> Result<Option<SignedVote<Ctx>>, Error> {
        let signature = self.key.sign(&vote_bytes(&self.checker.scope, &vote));
        Ok(Some(SignedVote::new(vote, signature)))
    }

    async fn sign_proposal(
        &self,
        proposal: Proposal,
    ) -> Result<Option<SignedProposal<Ctx>>, Error> {
        let signature = self
            .key
            .sign(&proposal_bytes(&self.checker.scope, &proposal));
        Ok(Some(SignedProposal::new(proposal, signature)))
    }

    async fn sign_vote_extension(
        &self,
        scope: VoteExtensionScope<Ctx>,
        extension: Bytes,
    ) -> Result<SignedExtension<Ctx>, Error> {
        let signature = self
            .key
            .sign(&extension_bytes(&self.checker.scope, &scope, &extension));
        Ok(SignedExtension::new(extension, signature))
    }

    async fn sign_validator_proof(
        &self,
        public_key: Vec<u8>,
        peer_id: Vec<u8>,
    ) -> Result<ValidatorProof<Ctx>, Error> {
        let signature = self
            .key
            .sign(&ValidatorProof::<Ctx>::signing_bytes(&public_key, &peer_id));
        Ok(ValidatorProof::new(public_key, peer_id, signature))
    }
}

#[async_trait]
impl Verifier<Ctx> for Keys {
    async fn verify_signed_vote(
        &self,
        vote: &Vote,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        self.checker
            .verify_signed_vote(vote, signature, public_key)
            .await
    }

    async fn verify_signed_proposal(
        &self,
        proposal: &Proposal,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        self.checker
            .verify_signed_proposal(proposal, signature, public_key)
            .await
    }

    async fn verify_signed_vote_extension(
        &self,
        scope: &VoteExtensionScope<Ctx>,
        extension: &Bytes,
        signature: &Signature,
        public_key: &PublicKey,
    ) -> Result<VerificationResult, Error> {
        self.checker
            .verify_signed_vote_extension(scope, extension, signature, public_key)
            .await
    }

    async fn verify_validator_proof(
        &self,
        proof: &ValidatorProof<Ctx>,
    ) -> Result<VerificationResult, Error> {
        self.checker.verify_validator_proof(proof).await
    }
}
