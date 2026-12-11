//! What the verifier reads from L1 and sends to it.

use alloy::providers::Provider;
use alloy::sol_types::SolValue;
use alloy_primitives::{Address, B256, Bytes};
use anyhow::{Context, bail, ensure};
use gothamdex_types::header::BatchHeader;

use crate::check::BadSignature;
use abi::{IBatchManager, IFraudProofs};

mod abi {
    use alloy::sol;

    sol! {
    struct TokenAmount {
        address token;
        uint128 amount;
    }

    // The same struct as `gothamdex_types::header::BatchHeader`. A header is
    // moved between the two by its ABI bytes, and its hash is compared
    // before it is sent, so the two cannot drift apart unnoticed.
    struct BatchHeader {
        uint64 batchId;
        uint64 epoch;
        uint32 engineVersion;
        uint64 round;
        bytes32 prevStateRoot;
        bytes32 stateRoot;
        bytes32 accountsRoot;
        bytes32[] shardRoots;
        bytes32 dataRoot;
        bytes32 eventsRoot;
        bytes32 withdrawalsRoot;
        bytes32 pricesRoot;
        uint64 depositCount;
        bytes32 depositQueueHash;
        uint64 forcedCount;
        bytes32 forcedQueueHash;
        TokenAmount[] totalLiabilities;
    }

    struct Batch {
        bytes32 headerHash;
        bytes32 stateRoot;
        bytes32 withdrawalsRoot;
        uint64 submittedAt;
        uint64 depositCount;
        uint64 forcedCount;
        bytes32 signersHash;
    }

    // `FraudProofs.Message` and `FraudProofs.Path` of the contracts.
    struct Message {
        uint64 step;
        uint16 shard;
        uint32 place;
        uint8 kind;
        bool accepted;
        uint8 auth;
        uint8 sigScheme;
        address account;
        address signer;
        uint64 nonce;
        uint32 market;
        bool isBuy;
        uint64 price;
        bytes32 digest;
        bytes32 signatureHash;
    }

    struct LeafPath {
        bytes32 before;
        bytes32 other;
        bytes32 root;
        bytes32[] proof;
        bytes32[] later;
    }

    #[sol(rpc)]
    interface IBatchManager {
        function tip() external view returns (uint64);
        function finalizedTip() external view returns (uint64);
        function batch(uint64 batchId) external view returns (Batch memory);
    }

    #[sol(rpc)]
    interface IFraudProofs {
        function proveBadSignature(BatchHeader calldata header, bytes calldata signers, Message calldata message, LeafPath calldata path, bytes calldata signature) external;
    }
    }
}

/// What L1 holds of a batch that was posted and not cancelled since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Posted {
    pub header_hash: B256,
    /// Hash of the bitmap of the certificate.
    pub signers_hash: B256,
}

/// The batch with this number on L1; `None` when it was not posted yet, or
/// was cancelled and not posted again.
pub async fn posted(
    provider: &impl Provider,
    inbox: Address,
    id: u64,
) -> anyhow::Result<Option<Posted>> {
    let manager = IBatchManager::new(inbox, provider);
    if manager.tip().call().await? < id {
        return Ok(None);
    }
    let batch = manager.batch(id).call().await?;
    if batch.headerHash.is_zero() {
        return Ok(None);
    }
    Ok(Some(Posted {
        header_hash: batch.headerHash,
        signers_hash: batch.signersHash,
    }))
}

/// The number of the last batch posted to L1 and of the last one whose
/// challenge period is over.
pub async fn tips(provider: &impl Provider, inbox: Address) -> anyhow::Result<(u64, u64)> {
    let manager = IBatchManager::new(inbox, provider);
    let tip = manager.tip().call().await?;
    let finalized = manager.finalizedTip().call().await?;
    Ok((tip, finalized))
}

/// Shows L1 a message the committee took though its signature does not
/// hold. The call is tried without sending first, so a proof L1 would
/// refuse costs nothing. Returns the hash of the transaction.
pub async fn prove_bad_signature(
    provider: &impl Provider,
    fraud_proofs: Address,
    header: &BatchHeader,
    signers: &[u8],
    proof: &BadSignature,
) -> anyhow::Result<B256> {
    let encoded = header.abi_encode();
    let sent = abi::BatchHeader::abi_decode(&encoded).context("the header")?;
    ensure!(
        sent.abi_encode() == encoded,
        "the header does not survive re-encoding"
    );
    let leaf = &proof.message;
    let message = abi::Message {
        step: leaf.step,
        shard: leaf.shard,
        place: leaf.place,
        kind: leaf.kind,
        accepted: leaf.accepted,
        auth: leaf.auth,
        sigScheme: leaf.sig_scheme,
        account: leaf.account,
        signer: leaf.signer,
        nonce: leaf.nonce,
        market: leaf.market,
        isBuy: leaf.is_buy,
        price: leaf.price,
        digest: leaf.digest,
        signatureHash: leaf.signature_hash,
    };
    let path = abi::LeafPath {
        before: proof.before,
        other: proof.input_hash,
        root: proof.root,
        proof: proof.proof.clone(),
        later: proof.later.clone(),
    };
    let contract = IFraudProofs::new(fraud_proofs, provider);
    let call = contract.proveBadSignature(
        sent,
        Bytes::copy_from_slice(signers),
        message,
        path,
        Bytes::copy_from_slice(&proof.signature),
    );
    call.call().await.context("L1 would refuse the proof")?;
    let pending = call.send().await?;
    let hash: B256 = *pending.tx_hash();
    let receipt = pending.get_receipt().await?;
    if !receipt.status() {
        bail!("the proof reverted in {hash}");
    }
    Ok(hash)
}
