//! BLS12-381 signatures of the committee, in the form the L1 contracts
//! check with the EIP-2537 precompiles: public keys in G1, signatures in G2,
//! messages hashed to G2 with the tag below (`contracts`,
//! `src/libraries/BlsCertLib.sol`).
//!
//! All of the cryptography is `blst`. This module fixes what is signed, how
//! keys and signatures are laid out for the EVM, and how a set of signers
//! is named.
//!
//! What is signed is always a 32-byte digest that already says what it is
//! for (a batch header, a proof of possession), so a signature made for one
//! purpose is never valid for another.

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::SolValue;
use blst::BLST_ERROR;
use blst::min_pk as raw;

/// The hash-to-curve tag of Solady's `BLS.hashToG2`.
pub const DST: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_NUL_";

/// Tag of a proof of possession (`ValidatorRegistry.POP_TAG`).
pub const POP_TAG: &str = "GothamDEX BLS proof of possession v0";

/// Bytes of a G1 point in the EIP-2537 layout.
pub const G1_LEN: usize = 128;
/// Bytes of a G2 point in the EIP-2537 layout.
pub const G2_LEN: usize = 256;
/// Bytes of a compressed G2 point.
pub const G2_COMPRESSED_LEN: usize = 96;

/// Bytes of a field element as `blst` writes it, and as the EVM pads it.
const FP: usize = 48;
const PAD: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlsError {
    /// The bytes are not a secret key.
    BadSecretKey,
    /// The bytes are not a point of the right group.
    BadPoint,
    /// No signature to aggregate.
    Empty,
}

impl core::fmt::Display for BlsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BadSecretKey => "not a BLS secret key",
            Self::BadPoint => "not a point of the group",
            Self::Empty => "no signature to aggregate",
        })
    }
}

impl core::error::Error for BlsError {}

/// Copies 48-byte field elements into the 64-byte slots of the EVM layout.
/// `order` names, for each slot, which element of `raw` goes there.
fn pad<const N: usize>(raw: &[u8], order: &[usize]) -> [u8; N] {
    let mut out = [0u8; N];
    for (slot, from) in order.iter().enumerate() {
        let source = raw.get(from * FP..(from + 1) * FP);
        let target = out.get_mut(slot * (PAD + FP) + PAD..(slot + 1) * (PAD + FP));
        if let (Some(source), Some(target)) = (source, target) {
            target.copy_from_slice(source);
        }
    }
    out
}

/// The reverse of [`pad`]. `None` when a padding byte is not zero.
fn unpad<const N: usize>(evm: &[u8], order: &[usize]) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    for (slot, to) in order.iter().enumerate() {
        let padding = evm.get(slot * (PAD + FP)..slot * (PAD + FP) + PAD)?;
        if padding.iter().any(|byte| *byte != 0) {
            return None;
        }
        let source = evm.get(slot * (PAD + FP) + PAD..(slot + 1) * (PAD + FP))?;
        out.get_mut(to * FP..(to + 1) * FP)?.copy_from_slice(source);
    }
    Some(out)
}

/// `blst` writes G1 as `x, y`, like the EVM.
const G1_ORDER: [usize; 2] = [0, 1];
/// `blst` writes G2 as `x.c1, x.c0, y.c1, y.c0`; the EVM wants `c0` first.
const G2_ORDER: [usize; 4] = [1, 0, 3, 2];

/// A validator's signing key.
pub struct SecretKey(raw::SecretKey);

impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

impl SecretKey {
    /// From the 32 bytes of the scalar, big-endian.
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, BlsError> {
        raw::SecretKey::from_bytes(bytes)
            .map(Self)
            .map_err(|_| BlsError::BadSecretKey)
    }

    /// Derives a key from at least 32 bytes of secret randomness (the
    /// key generation of the BLS signature standard).
    pub fn from_seed(seed: &[u8]) -> Result<Self, BlsError> {
        raw::SecretKey::key_gen(seed, &[])
            .map(Self)
            .map_err(|_| BlsError::BadSecretKey)
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.sk_to_pk())
    }

    pub fn sign(&self, digest: B256) -> Signature {
        Signature(self.0.sign(digest.as_slice(), DST, &[]))
    }

    /// The proof that the holder of this key registers it for `operator`.
    pub fn prove_possession(
        &self,
        chain_id: u64,
        registry: Address,
        operator: Address,
    ) -> Signature {
        self.sign(pop_message(chain_id, registry, operator, &self.public()))
    }
}

/// A validator's public key: a point of G1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(raw::PublicKey);

impl PublicKey {
    /// The key as the registry stores it. The point is checked to be on
    /// the curve, in the group, and not the identity.
    pub fn from_evm(bytes: &[u8; G1_LEN]) -> Result<Self, BlsError> {
        let raw_bytes: [u8; 96] = unpad(bytes, &G1_ORDER).ok_or(BlsError::BadPoint)?;
        let key = raw::PublicKey::deserialize(&raw_bytes).map_err(|_| BlsError::BadPoint)?;
        key.validate().map_err(|_| BlsError::BadPoint)?;
        Ok(Self(key))
    }

    pub fn to_evm(&self) -> [u8; G1_LEN] {
        pad(&self.0.serialize(), &G1_ORDER)
    }
}

/// A signature, or the sum of several on the same digest: a point of G2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signature(raw::Signature);

impl Signature {
    pub fn from_evm(bytes: &[u8; G2_LEN]) -> Result<Self, BlsError> {
        let raw_bytes: [u8; 192] = unpad(bytes, &G2_ORDER).ok_or(BlsError::BadPoint)?;
        let signature = raw::Signature::deserialize(&raw_bytes).map_err(|_| BlsError::BadPoint)?;
        signature.validate(true).map_err(|_| BlsError::BadPoint)?;
        Ok(Self(signature))
    }

    pub fn to_evm(&self) -> [u8; G2_LEN] {
        pad(&self.0.serialize(), &G2_ORDER)
    }

    /// The compressed point: the form of the certificates validators pass
    /// among themselves (`gothamdex_types::batch::BlsSignature`).
    pub fn to_compressed(&self) -> [u8; G2_COMPRESSED_LEN] {
        self.0.compress()
    }

    /// The reverse of [`Signature::to_compressed`]. The point is checked to
    /// be on the curve, in the group, and not the identity.
    pub fn from_compressed(bytes: &[u8; G2_COMPRESSED_LEN]) -> Result<Self, BlsError> {
        let signature = raw::Signature::uncompress(bytes).map_err(|_| BlsError::BadPoint)?;
        signature.validate(true).map_err(|_| BlsError::BadPoint)?;
        Ok(Self(signature))
    }

    /// Whether every one of `keys` signed `digest` and this is the sum of
    /// their signatures. The keys must have passed a proof of possession.
    pub fn verify(&self, digest: B256, keys: &[PublicKey]) -> bool {
        if keys.is_empty() {
            return false;
        }
        let keys: Vec<&raw::PublicKey> = keys.iter().map(|key| &key.0).collect();
        self.0
            .fast_aggregate_verify(true, digest.as_slice(), DST, &keys)
            == BLST_ERROR::BLST_SUCCESS
    }
}

/// The sum of signatures on one digest.
pub fn aggregate(signatures: &[Signature]) -> Result<Signature, BlsError> {
    if signatures.is_empty() {
        return Err(BlsError::Empty);
    }
    let parts: Vec<&raw::Signature> = signatures.iter().map(|s| &s.0).collect();
    raw::AggregateSignature::aggregate(&parts, true)
        .map(|sum| Signature(sum.to_signature()))
        .map_err(|_| BlsError::BadPoint)
}

/// What a proof of possession signs: `keccak256(abi.encode(POP_TAG hash,
/// chainId, registry, operator, pubkey))`.
pub fn pop_message(chain_id: u64, registry: Address, operator: Address, key: &PublicKey) -> B256 {
    let evm = key.to_evm();
    let word = |at: usize| {
        let mut out = [0u8; 32];
        if let Some(bytes) = evm.get(at * 32..(at + 1) * 32) {
            out.copy_from_slice(bytes);
        }
        B256::from(out)
    };
    keccak256(
        (
            keccak256(POP_TAG),
            U256::from(chain_id),
            registry,
            operator,
            (word(0), word(1), word(2), word(3)),
        )
            .abi_encode(),
    )
}

/// The bitmap that names `signers` (positions in a committee of `size`):
/// bit `i mod 8`, counted from the lowest, of byte `i / 8`; exactly the
/// bytes needed, so one set of signers has one encoding.
pub fn bitmap(signers: &[usize], size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size.div_ceil(8)];
    for signer in signers {
        if *signer < size
            && let Some(byte) = out.get_mut(signer / 8)
        {
            *byte |= 1 << (signer % 8);
        }
    }
    out
}

/// The positions a bitmap names, ascending. `None` when the bitmap is not
/// the one encoding for a committee of `size`.
pub fn signers(bitmap: &[u8], size: usize) -> Option<Vec<usize>> {
    if bitmap.len() != size.div_ceil(8) {
        return None;
    }
    let mut out = Vec::new();
    for (at, byte) in bitmap.iter().enumerate() {
        for bit in 0..8 {
            if byte & (1 << bit) != 0 {
                let position = at * 8 + bit;
                if position >= size {
                    return None;
                }
                out.push(position);
            }
        }
    }
    Some(out)
}

/// More than two thirds of `size`.
pub const fn is_quorum(signers: usize, size: usize) -> bool {
    size != 0 && signers * 3 > size * 2
}
