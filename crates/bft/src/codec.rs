//! The bytes of what Malachite sends over the network and writes to its log.
//!
//! Borsh, like everything else validators pass among themselves. Nothing
//! here is signed in this form: what a signature covers is fixed in
//! [`crate::signing`].

use std::fmt;

use alloy_primitives::B256;
use borsh::{BorshDeserialize, BorshSerialize};
use bytes::Bytes;
use malachitebft_app_channel::app::consensus::{LivenessMsg, ProposedValue, SignedConsensusMsg};
use malachitebft_app_channel::app::streaming::{StreamContent, StreamId, StreamMessage};
use malachitebft_app_channel::app::types::PeerId;
use malachitebft_app_channel::app::types::codec::{Codec, HasEncodedLen};
use malachitebft_app_channel::app::types::core::{
    ExtendedCommitCertificate, ExtendedCommitSignature, NilOrVal, PolkaCertificate, PolkaSignature,
    Round, RoundCertificate, RoundCertificateType, RoundSignature, SignedExtension, SignedProposal,
    SignedVote, ValidatorProof, Validity, VoteType,
};
use malachitebft_signing_ed25519::Signature;
use malachitebft_sync::{RawDecidedValue, Request, Response, Status, ValueRequest, ValueResponse};

use crate::context::Ctx;
use crate::types::{Height, Operator, Parcel, Proposal, Value, ValueId, Vote};

/// The bytes are not one of the messages, or a message cannot be written.
#[derive(Debug)]
pub struct CodecError(String);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CodecError {}

#[derive(Copy, Clone, Debug)]
pub struct WireCodec;

type Sig = [u8; 64];

fn write<T: BorshSerialize>(raw: &T) -> Result<Bytes, CodecError> {
    borsh::to_vec(raw)
        .map(Bytes::from)
        .map_err(|error| CodecError(error.to_string()))
}

fn read<T: BorshDeserialize>(bytes: &[u8]) -> Result<T, CodecError> {
    borsh::from_slice(bytes).map_err(|error| CodecError(error.to_string()))
}

fn round_of(raw: Option<u32>) -> Round {
    raw.map_or(Round::Nil, Round::new)
}

fn value_of(raw: Option<[u8; 32]>) -> NilOrVal<ValueId> {
    raw.map_or(NilOrVal::Nil, |id| NilOrVal::Val(ValueId(B256::from(id))))
}

fn raw_value(value: &NilOrVal<ValueId>) -> Option<[u8; 32]> {
    match value {
        NilOrVal::Nil => None,
        NilOrVal::Val(id) => Some(id.0.0),
    }
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawExtension {
    data: Vec<u8>,
    signature: Sig,
}

fn raw_extension(extension: &SignedExtension<Ctx>) -> RawExtension {
    RawExtension {
        data: extension.message.to_vec(),
        signature: extension.signature.to_bytes(),
    }
}

fn extension(raw: RawExtension) -> SignedExtension<Ctx> {
    SignedExtension::new(Bytes::from(raw.data), Signature::from_bytes(raw.signature))
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawVote {
    precommit: bool,
    height: u64,
    round: Option<u32>,
    value: Option<[u8; 32]>,
    voter: [u8; 20],
    extension: Option<RawExtension>,
    signature: Sig,
}

fn raw_vote(vote: &SignedVote<Ctx>) -> RawVote {
    RawVote {
        precommit: vote.message.typ == VoteType::Precommit,
        height: vote.message.height.0,
        round: vote.message.round.as_u32(),
        value: raw_value(&vote.message.value),
        voter: vote.message.voter.0,
        extension: vote.message.extension.as_ref().map(raw_extension),
        signature: vote.signature.to_bytes(),
    }
}

fn vote(raw: RawVote) -> SignedVote<Ctx> {
    SignedVote::new(
        Vote {
            typ: if raw.precommit {
                VoteType::Precommit
            } else {
                VoteType::Prevote
            },
            height: Height(raw.height),
            round: round_of(raw.round),
            value: value_of(raw.value),
            voter: Operator(raw.voter),
            extension: raw.extension.map(extension),
        },
        Signature::from_bytes(raw.signature),
    )
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawProposal {
    height: u64,
    round: Option<u32>,
    value: [u8; 32],
    pol_round: Option<u32>,
    proposer: [u8; 20],
    signature: Sig,
}

#[derive(BorshSerialize, BorshDeserialize)]
enum RawConsensus {
    Vote(RawVote),
    Proposal(RawProposal),
}

fn raw_consensus(msg: &SignedConsensusMsg<Ctx>) -> RawConsensus {
    match msg {
        SignedConsensusMsg::Vote(vote) => RawConsensus::Vote(raw_vote(vote)),
        SignedConsensusMsg::Proposal(proposal) => RawConsensus::Proposal(RawProposal {
            height: proposal.message.height.0,
            round: proposal.message.round.as_u32(),
            value: proposal.message.value.0.0.0,
            pol_round: proposal.message.pol_round.as_u32(),
            proposer: proposal.message.proposer.0,
            signature: proposal.signature.to_bytes(),
        }),
    }
}

fn consensus(raw: RawConsensus) -> Result<SignedConsensusMsg<Ctx>, CodecError> {
    Ok(match raw {
        RawConsensus::Vote(raw) => SignedConsensusMsg::Vote(vote(raw)),
        RawConsensus::Proposal(raw) => SignedConsensusMsg::Proposal(SignedProposal::new(
            Proposal {
                height: Height(raw.height),
                round: round_of(raw.round),
                value: Value(ValueId(B256::from(raw.value))),
                pol_round: round_of(raw.pol_round),
                proposer: Operator(raw.proposer),
            },
            Signature::from_bytes(raw.signature),
        )),
    })
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawPolka {
    height: u64,
    round: Option<u32>,
    value: [u8; 32],
    signatures: Vec<([u8; 20], Sig)>,
}

fn raw_polka(polka: &PolkaCertificate<Ctx>) -> RawPolka {
    RawPolka {
        height: polka.height.0,
        round: polka.round.as_u32(),
        value: polka.value_id.0.0,
        signatures: polka
            .polka_signatures
            .iter()
            .map(|s| (s.address.0, s.signature.to_bytes()))
            .collect(),
    }
}

fn polka(raw: RawPolka) -> Result<PolkaCertificate<Ctx>, CodecError> {
    Ok(PolkaCertificate {
        height: Height(raw.height),
        round: round_of(raw.round),
        value_id: ValueId(B256::from(raw.value)),
        polka_signatures: raw
            .signatures
            .into_iter()
            .map(|(voter, signature)| PolkaSignature {
                address: Operator(voter),
                signature: Signature::from_bytes(signature),
            })
            .collect(),
    })
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawRoundSignature {
    precommit: bool,
    value: Option<[u8; 32]>,
    voter: [u8; 20],
    signature: Sig,
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawRound {
    height: u64,
    round: Option<u32>,
    /// Whether the certificate is made of precommits only; otherwise it is
    /// the mix of votes that lets a node skip to the round.
    precommits: bool,
    signatures: Vec<RawRoundSignature>,
}

#[derive(BorshSerialize, BorshDeserialize)]
enum RawLiveness {
    Vote(RawVote),
    Polka(RawPolka),
    Round(RawRound),
}

fn raw_liveness(msg: &LivenessMsg<Ctx>) -> RawLiveness {
    match msg {
        LivenessMsg::Vote(vote) => RawLiveness::Vote(raw_vote(vote)),
        LivenessMsg::PolkaCertificate(polka) => RawLiveness::Polka(raw_polka(polka)),
        LivenessMsg::SkipRoundCertificate(cert) => RawLiveness::Round(RawRound {
            height: cert.height.0,
            round: cert.round.as_u32(),
            precommits: cert.cert_type == RoundCertificateType::Precommit,
            signatures: cert
                .round_signatures
                .iter()
                .map(|s| RawRoundSignature {
                    precommit: s.vote_type == VoteType::Precommit,
                    value: raw_value(&s.value_id),
                    voter: s.address.0,
                    signature: s.signature.to_bytes(),
                })
                .collect(),
        }),
    }
}

fn liveness(raw: RawLiveness) -> Result<LivenessMsg<Ctx>, CodecError> {
    Ok(match raw {
        RawLiveness::Vote(raw) => LivenessMsg::Vote(vote(raw)),
        RawLiveness::Polka(raw) => LivenessMsg::PolkaCertificate(polka(raw)?),
        RawLiveness::Round(raw) => LivenessMsg::SkipRoundCertificate(RoundCertificate {
            height: Height(raw.height),
            round: round_of(raw.round),
            cert_type: if raw.precommits {
                RoundCertificateType::Precommit
            } else {
                RoundCertificateType::Skip
            },
            round_signatures: raw
                .signatures
                .into_iter()
                .map(|s| RoundSignature {
                    vote_type: if s.precommit {
                        VoteType::Precommit
                    } else {
                        VoteType::Prevote
                    },
                    value_id: value_of(s.value),
                    address: Operator(s.voter),
                    signature: Signature::from_bytes(s.signature),
                })
                .collect(),
        }),
    })
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawStream {
    stream: Vec<u8>,
    sequence: u64,
    /// `None` ends the stream.
    parcel: Option<Parcel>,
}

fn raw_stream(msg: &StreamMessage<Parcel>) -> RawStream {
    RawStream {
        stream: msg.stream_id.to_bytes().to_vec(),
        sequence: msg.sequence,
        parcel: match &msg.content {
            StreamContent::Data(parcel) => Some(parcel.clone()),
            StreamContent::Fin => None,
        },
    }
}

fn stream(raw: RawStream) -> Result<StreamMessage<Parcel>, CodecError> {
    Ok(StreamMessage::new(
        StreamId::new(Bytes::from(raw.stream)),
        raw.sequence,
        raw.parcel.map_or(StreamContent::Fin, StreamContent::Data),
    ))
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawProof {
    public_key: Vec<u8>,
    peer_id: Vec<u8>,
    signature: Sig,
}

fn raw_proof(proof: &ValidatorProof<Ctx>) -> RawProof {
    RawProof {
        public_key: proof.public_key.clone(),
        peer_id: proof.peer_id.clone(),
        signature: proof.signature.to_bytes(),
    }
}

fn proof(raw: RawProof) -> Result<ValidatorProof<Ctx>, CodecError> {
    Ok(ValidatorProof::new(
        raw.public_key,
        raw.peer_id,
        Signature::from_bytes(raw.signature),
    ))
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawProposed {
    height: u64,
    round: Option<u32>,
    valid_round: Option<u32>,
    proposer: [u8; 20],
    value: [u8; 32],
    valid: bool,
}

fn raw_proposed(value: &ProposedValue<Ctx>) -> RawProposed {
    RawProposed {
        height: value.height.0,
        round: value.round.as_u32(),
        valid_round: value.valid_round.as_u32(),
        proposer: value.proposer.0,
        value: value.value.0.0.0,
        valid: value.validity == Validity::Valid,
    }
}

fn proposed(raw: RawProposed) -> Result<ProposedValue<Ctx>, CodecError> {
    Ok(ProposedValue {
        height: Height(raw.height),
        round: round_of(raw.round),
        valid_round: round_of(raw.valid_round),
        proposer: Operator(raw.proposer),
        value: Value(ValueId(B256::from(raw.value))),
        validity: if raw.valid {
            Validity::Valid
        } else {
            Validity::Invalid
        },
    })
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawStatus {
    peer: Vec<u8>,
    tip: u64,
    min: u64,
}

fn raw_status(status: &Status<Ctx>) -> RawStatus {
    RawStatus {
        peer: status.peer_id.to_bytes(),
        tip: status.tip_height.0,
        min: status.history_min_height.0,
    }
}

fn status(raw: RawStatus) -> Result<Status<Ctx>, CodecError> {
    Ok(Status {
        peer_id: PeerId::from_bytes(&raw.peer)
            .map_err(|error| CodecError(format!("the peer of a status: {error:?}")))?,
        tip_height: Height(raw.tip),
        history_min_height: Height(raw.min),
    })
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawRequest {
    from: u64,
    to: u64,
}

fn raw_request(request: &Request<Ctx>) -> RawRequest {
    match request {
        Request::ValueRequest(request) => RawRequest {
            from: request.range.start().0,
            to: request.range.end().0,
        },
    }
}

fn request(raw: RawRequest) -> Result<Request<Ctx>, CodecError> {
    Ok(Request::ValueRequest(ValueRequest::new(
        Height(raw.from)..=Height(raw.to),
    )))
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawCommit {
    voter: [u8; 20],
    signature: Sig,
    extension: Option<RawExtension>,
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawCertificate {
    height: u64,
    round: Option<u32>,
    value: [u8; 32],
    signatures: Vec<RawCommit>,
}

fn raw_certificate(certificate: &ExtendedCommitCertificate<Ctx>) -> RawCertificate {
    RawCertificate {
        height: certificate.height.0,
        round: certificate.round.as_u32(),
        value: certificate.value_id.0.0,
        signatures: certificate
            .commit_signatures
            .iter()
            .map(|s| RawCommit {
                voter: s.address.0,
                signature: s.signature.to_bytes(),
                extension: s.extension.as_ref().map(raw_extension),
            })
            .collect(),
    }
}

fn certificate(raw: RawCertificate) -> ExtendedCommitCertificate<Ctx> {
    ExtendedCommitCertificate {
        height: Height(raw.height),
        round: round_of(raw.round),
        value_id: ValueId(B256::from(raw.value)),
        commit_signatures: raw
            .signatures
            .into_iter()
            .map(|s| ExtendedCommitSignature {
                address: Operator(s.voter),
                signature: Signature::from_bytes(s.signature),
                extension: s.extension.map(extension),
            })
            .collect(),
    }
}

/// The certificate of a decided value, as the node stores it.
pub fn encode_certificate(value: &ExtendedCommitCertificate<Ctx>) -> Result<Vec<u8>, CodecError> {
    borsh::to_vec(&raw_certificate(value)).map_err(|error| CodecError(error.to_string()))
}

pub fn decode_certificate(bytes: &[u8]) -> Result<ExtendedCommitCertificate<Ctx>, CodecError> {
    read::<RawCertificate>(bytes).map(certificate)
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawDecided {
    value: Vec<u8>,
    certificate: RawCertificate,
}

#[derive(BorshSerialize, BorshDeserialize)]
struct RawResponse {
    start: u64,
    values: Vec<RawDecided>,
}

fn raw_response(response: &Response<Ctx>) -> RawResponse {
    match response {
        Response::ValueResponse(response) => RawResponse {
            start: response.start_height.0,
            values: response
                .values
                .iter()
                .map(|value| RawDecided {
                    value: value.value_bytes.to_vec(),
                    certificate: raw_certificate(&value.certificate),
                })
                .collect(),
        },
    }
}

fn response(raw: RawResponse) -> Result<Response<Ctx>, CodecError> {
    Ok(Response::ValueResponse(ValueResponse::new(
        Height(raw.start),
        raw.values
            .into_iter()
            .map(|value| {
                RawDecidedValue::new(Bytes::from(value.value), certificate(value.certificate))
            })
            .collect(),
    )))
}

macro_rules! codec {
    ($msg:ty, $raw:ty, $to_raw:path, $from_raw:path) => {
        impl Codec<$msg> for WireCodec {
            type Error = CodecError;

            fn decode(&self, bytes: Bytes) -> Result<$msg, CodecError> {
                $from_raw(read::<$raw>(&bytes)?)
            }

            fn encode(&self, msg: &$msg) -> Result<Bytes, CodecError> {
                write(&$to_raw(msg))
            }
        }
    };
}

codec!(
    SignedConsensusMsg<Ctx>,
    RawConsensus,
    raw_consensus,
    consensus
);
codec!(LivenessMsg<Ctx>, RawLiveness, raw_liveness, liveness);
codec!(StreamMessage<Parcel>, RawStream, raw_stream, stream);
codec!(ValidatorProof<Ctx>, RawProof, raw_proof, proof);
codec!(ProposedValue<Ctx>, RawProposed, raw_proposed, proposed);
codec!(PolkaCertificate<Ctx>, RawPolka, raw_polka, polka);
codec!(Status<Ctx>, RawStatus, raw_status, status);
codec!(Request<Ctx>, RawRequest, raw_request, request);
codec!(Response<Ctx>, RawResponse, raw_response, response);

impl Codec<Parcel> for WireCodec {
    type Error = CodecError;

    fn decode(&self, bytes: Bytes) -> Result<Parcel, CodecError> {
        read(&bytes)
    }

    fn encode(&self, msg: &Parcel) -> Result<Bytes, CodecError> {
        write(msg)
    }
}

impl HasEncodedLen<Response<Ctx>> for WireCodec {
    fn encoded_len(&self, msg: &Response<Ctx>) -> Result<usize, CodecError> {
        write(&raw_response(msg)).map(|bytes| bytes.len())
    }
}
