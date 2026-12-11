//! Authentication of user messages.
//!
//! A [`SignedAction`] carries two tags next to the message and its signature:
//! how the signer is authorized for the account ([`AuthScheme`]) and which
//! signature algorithm is used ([`SigScheme`]). The MVP accepts one value of
//! each. New values are enabled only by a hard fork, so the tags can grow
//! without changing the message formats.

use alloy_primitives::{Address, Bytes, Signature};
use alloy_sol_types::Eip712Domain;

use borsh::{BorshDeserialize, BorshSerialize};

use crate::eip712::Action;

/// How the signer is authorized to act for the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum AuthScheme {
    /// The signer is the account itself, an EOA.
    Eoa = 0,
    /// The signer is an agent key registered by the account on L1.
    /// Reserved: rejected until agent keys are enabled.
    Agent = 1,
}

/// Signature algorithm.
///
/// Values 1 and above are reserved for post-quantum schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[borsh(use_discriminant = true)]
#[repr(u8)]
pub enum SigScheme {
    /// ECDSA over secp256k1, as produced by Ethereum wallets.
    EcdsaSecp256k1 = 0,
}

/// A tag byte that names no known scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownScheme(pub u8);

impl TryFrom<u8> for AuthScheme {
    type Error = UnknownScheme;

    fn try_from(tag: u8) -> Result<Self, Self::Error> {
        match tag {
            0 => Ok(Self::Eoa),
            1 => Ok(Self::Agent),
            other => Err(UnknownScheme(other)),
        }
    }
}

impl TryFrom<u8> for SigScheme {
    type Error = UnknownScheme;

    fn try_from(tag: u8) -> Result<Self, Self::Error> {
        match tag {
            0 => Ok(Self::EcdsaSecp256k1),
            other => Err(UnknownScheme(other)),
        }
    }
}

/// A user message with its signature.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SignedAction {
    pub auth: AuthScheme,
    pub sig_scheme: SigScheme,
    pub action: Action,
    /// For [`SigScheme::EcdsaSecp256k1`]: 65 bytes `r ‖ s ‖ v`, `v` 27 or 28.
    pub signature: Bytes,
}

/// Why a signed message is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// The authorization scheme is not enabled.
    AuthSchemeDisabled,
    /// With [`AuthScheme::Eoa`] the signer must be the account.
    SignerNotAccount,
    /// The signature does not have the length or `v` value of its scheme.
    MalformedSignature,
    /// `s` is in the upper half of the curve order. Only the low-`s` form is
    /// accepted, so that a signature has a single valid encoding.
    NonCanonicalSignature,
    /// The signature does not recover to the signer named in the message.
    WrongSigner,
}

/// Length of an ECDSA signature: `r ‖ s ‖ v`.
pub const ECDSA_SIGNATURE_LEN: usize = 65;

/// Checks the signature of `signed` under `domain`.
///
/// Returns the account the message is authorized for.
///
/// # Errors
///
/// Returns an [`AuthError`] if the scheme is not enabled, the signature is
/// malformed or not canonical, or it was not made by the named signer.
pub fn verify(domain: &Eip712Domain, signed: &SignedAction) -> Result<Address, AuthError> {
    let account = signed.action.account();
    let signer = signed.action.signer();
    match signed.auth {
        AuthScheme::Eoa => {
            if signer != account {
                return Err(AuthError::SignerNotAccount);
            }
        }
        AuthScheme::Agent => return Err(AuthError::AuthSchemeDisabled),
    }
    let recovered = match signed.sig_scheme {
        SigScheme::EcdsaSecp256k1 => {
            let raw: &[u8; ECDSA_SIGNATURE_LEN] = signed
                .signature
                .as_ref()
                .try_into()
                .map_err(|_| AuthError::MalformedSignature)?;
            if !matches!(raw[64], 27 | 28) {
                return Err(AuthError::MalformedSignature);
            }
            let signature =
                Signature::from_raw_array(raw).map_err(|_| AuthError::MalformedSignature)?;
            if signature.normalize_s().is_some() {
                return Err(AuthError::NonCanonicalSignature);
            }
            signature
                .recover_address_from_prehash(&signed.action.signing_hash(domain))
                .map_err(|_| AuthError::WrongSigner)?
        }
    };
    if recovered != signer {
        return Err(AuthError::WrongSigner);
    }
    Ok(account)
}
