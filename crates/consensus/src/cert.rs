//! The committee's certificate on a batch header: who signed, and the sum
//! of their signatures. This is what `BatchManager.submitBatch` takes.

use alloy_primitives::Address;
use gothamdex_types::header::BatchHeader;

use crate::bls::{self, BlsError, PublicKey, SecretKey, Signature};

/// Signatures of more than two thirds of a committee on one header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderCert {
    /// Positions in the committee of the header's epoch ([`bls::bitmap`]).
    pub bitmap: Vec<u8>,
    pub signature: Signature,
}

/// One validator's signature on a header, for one deployment.
pub fn sign_header(
    key: &SecretKey,
    header: &BatchHeader,
    chain_id: u64,
    inbox: Address,
) -> Signature {
    key.sign(header.signing_digest(chain_id, inbox))
}

/// Puts signatures together. `parts` holds each signer's position in the
/// committee of `size` with its signature; a position counts once.
pub fn assemble(parts: &[(usize, Signature)], size: usize) -> Result<HeaderCert, BlsError> {
    let mut sorted: Vec<&(usize, Signature)> = parts.iter().filter(|(p, _)| *p < size).collect();
    sorted.sort_by_key(|(position, _)| *position);
    sorted.dedup_by_key(|(position, _)| *position);
    let positions: Vec<usize> = sorted.iter().map(|(position, _)| *position).collect();
    let signatures: Vec<Signature> = sorted.iter().map(|(_, signature)| *signature).collect();
    Ok(HeaderCert {
        bitmap: bls::bitmap(&positions, size),
        signature: bls::aggregate(&signatures)?,
    })
}

/// Whether the certificate carries a quorum of `committee` and their
/// signatures on the header: the check the L1 contract makes.
pub fn verify(
    cert: &HeaderCert,
    header: &BatchHeader,
    chain_id: u64,
    inbox: Address,
    committee: &[PublicKey],
) -> bool {
    let Some(positions) = bls::signers(&cert.bitmap, committee.len()) else {
        return false;
    };
    if !bls::is_quorum(positions.len(), committee.len()) {
        return false;
    }
    let keys: Vec<PublicKey> = positions
        .iter()
        .filter_map(|position| committee.get(*position).copied())
        .collect();
    cert.signature
        .verify(header.signing_digest(chain_id, inbox), &keys)
}
