//! What a batch commits to about each message and each fill, in a form the
//! L1 fraud proofs can open (`contracts`, `src/FraudProofs.sol`).
//!
//! Every step adds one item to `dataRoot` and one to `eventsRoot`:
//!
//! ```text
//! dataItem   = keccak256(abi.encode(keccak256("GothamDEX data item v0"),   inputHash,   messagesRoot))
//! eventsItem = keccak256(abi.encode(keccak256("GothamDEX events item v0"), resultsHash, fillsRoot))
//! root'      = keccak256(root ‖ item)
//! ```
//!
//! `messagesRoot` is the Merkle root of one leaf for each message of the
//! step, in the order of its micro-batches; `fillsRoot` is the same for the
//! fills. A leaf is the hash of sixteen or nine words, an item of three and
//! a link of two, so none can be passed off as another.
//!
//! A message leaf says whether the engine accepted the message. A header
//! that commits to an accepted message with a signature that does not
//! verify, to the same order nonce accepted twice, or to a fill beyond the
//! limit of its order, is proved wrong on L1 from these leaves alone.

use alloc::vec::Vec;

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::Eip712Domain;
use gothamdex_types::auth::{AuthScheme, SigScheme, SignedAction};
use gothamdex_types::batch::{MarketId, ShardId};
use gothamdex_types::eip712::Action;
use rs_merkle::MerkleTree;

use crate::merkle::SortedKeccak;
use crate::num::{Price, Qty};

const MESSAGE_TAG: &[u8] = b"GothamDEX message leaf v0";
const FILL_TAG: &[u8] = b"GothamDEX fill leaf v0";
const DATA_ITEM_TAG: &[u8] = b"GothamDEX data item v0";
const EVENTS_ITEM_TAG: &[u8] = b"GothamDEX events item v0";

fn number(value: u64) -> [u8; 32] {
    U256::from(value).to_be_bytes::<32>()
}

fn flag(value: bool) -> [u8; 32] {
    number(u64::from(value))
}

/// One message of a micro-batch, as the batch commits to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLeaf {
    pub step: u64,
    pub shard: ShardId,
    /// Position in the micro-batch.
    pub place: u32,
    /// 0 order, 1 cancel, 2 cancel-all, 3 withdraw, 4 set referrer,
    /// 5 set referral split, 6 stop, 7 LP deposit, 8 LP withdraw.
    pub kind: u8,
    /// Whether the engine took the message.
    pub accepted: bool,
    pub auth: u8,
    pub sig_scheme: u8,
    pub account: Address,
    pub signer: Address,
    /// Zero for a cancel-all.
    pub nonce: u64,
    /// Orders and stops only; otherwise zero.
    pub market: MarketId,
    pub is_buy: bool,
    pub price: Price,
    /// What the signature signs: the EIP-712 hash of the message.
    pub digest: B256,
    pub signature_hash: B256,
}

impl MessageLeaf {
    pub fn of(
        step: u64,
        shard: ShardId,
        place: u32,
        signed: &SignedAction,
        accepted: bool,
        domain: &Eip712Domain,
    ) -> Self {
        let (kind, nonce, market, is_buy, price) = match &signed.action {
            Action::Order(order) => (0, order.nonce, order.market, order.isBuy, order.price),
            Action::Cancel(cancel) => (1, cancel.nonce, 0, false, 0),
            Action::CancelAll(_) => (2, 0, 0, false, 0),
            Action::Withdraw(withdraw) => (3, withdraw.nonce, 0, false, 0),
            Action::SetReferrer(set) => (4, set.nonce, 0, false, 0),
            Action::SetReferralSplit(set) => (5, set.nonce, 0, false, 0),
            Action::Stop(stop) => (6, stop.nonce, stop.market, stop.isBuy, stop.price),
            Action::LpDeposit(deposit) => (7, deposit.nonce, 0, false, 0),
            Action::LpWithdraw(withdraw) => (8, withdraw.nonce, 0, false, 0),
        };
        Self {
            step,
            shard,
            place,
            kind,
            accepted,
            auth: match signed.auth {
                AuthScheme::Eoa => 0,
                AuthScheme::Agent => 1,
            },
            sig_scheme: match signed.sig_scheme {
                SigScheme::EcdsaSecp256k1 => 0,
            },
            account: signed.action.account(),
            signer: signed.action.signer(),
            nonce,
            market,
            is_buy,
            price,
            digest: signed.action.signing_hash(domain),
            signature_hash: keccak256(&signed.signature),
        }
    }

    /// `keccak256(abi.encode(tag, step, shard, place, kind, accepted, auth,
    /// sigScheme, account, signer, nonce, market, isBuy, price, digest,
    /// signatureHash))`.
    pub fn hash(&self) -> B256 {
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(keccak256(MESSAGE_TAG).as_slice());
        data.extend_from_slice(&number(self.step));
        data.extend_from_slice(&number(u64::from(self.shard)));
        data.extend_from_slice(&number(u64::from(self.place)));
        data.extend_from_slice(&number(u64::from(self.kind)));
        data.extend_from_slice(&flag(self.accepted));
        data.extend_from_slice(&number(u64::from(self.auth)));
        data.extend_from_slice(&number(u64::from(self.sig_scheme)));
        data.extend_from_slice(self.account.into_word().as_slice());
        data.extend_from_slice(self.signer.into_word().as_slice());
        data.extend_from_slice(&number(self.nonce));
        data.extend_from_slice(&number(u64::from(self.market)));
        data.extend_from_slice(&flag(self.is_buy));
        data.extend_from_slice(&number(self.price));
        data.extend_from_slice(self.digest.as_slice());
        data.extend_from_slice(self.signature_hash.as_slice());
        keccak256(data)
    }
}

/// One fill, as the batch commits to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillLeaf {
    pub step: u64,
    pub shard: ShardId,
    pub account: Address,
    pub market: MarketId,
    /// Nonce of the order that was filled.
    pub nonce: u64,
    pub is_buy: bool,
    pub price: Price,
    pub qty: Qty,
}

impl FillLeaf {
    /// `keccak256(abi.encode(tag, step, shard, account, market, nonce,
    /// isBuy, price, qty))`.
    pub fn hash(&self) -> B256 {
        let mut data = Vec::with_capacity(288);
        data.extend_from_slice(keccak256(FILL_TAG).as_slice());
        data.extend_from_slice(&number(self.step));
        data.extend_from_slice(&number(u64::from(self.shard)));
        data.extend_from_slice(self.account.into_word().as_slice());
        data.extend_from_slice(&number(u64::from(self.market)));
        data.extend_from_slice(&number(self.nonce));
        data.extend_from_slice(&flag(self.is_buy));
        data.extend_from_slice(&number(self.price));
        data.extend_from_slice(&number(self.qty));
        keccak256(data)
    }
}

fn tree(leaves: &[B256]) -> MerkleTree<SortedKeccak> {
    let leaves: Vec<[u8; 32]> = leaves.iter().map(|leaf| leaf.0).collect();
    MerkleTree::from_leaves(&leaves)
}

/// Merkle root of the leaves of one step. Zero when there are none.
pub fn leaves_root(leaves: &[B256]) -> B256 {
    tree(leaves).root().map_or(B256::ZERO, B256::from)
}

/// The proof of the leaf at `place` under [`leaves_root`].
pub fn leaf_proof(leaves: &[B256], place: usize) -> Option<Vec<B256>> {
    if place >= leaves.len() {
        return None;
    }
    let proof = tree(leaves).proof(&[place]);
    Some(
        proof
            .proof_hashes()
            .iter()
            .copied()
            .map(B256::from)
            .collect(),
    )
}

fn item(tag: &[u8], other: B256, root: B256) -> B256 {
    let mut data = Vec::with_capacity(96);
    data.extend_from_slice(keccak256(tag).as_slice());
    data.extend_from_slice(other.as_slice());
    data.extend_from_slice(root.as_slice());
    keccak256(data)
}

/// What a step adds to `dataRoot`: the hash of its input, and the root of
/// its message leaves.
pub fn data_item(input_hash: B256, messages_root: B256) -> B256 {
    item(DATA_ITEM_TAG, input_hash, messages_root)
}

/// What a step adds to `eventsRoot`: the hash of the result roots of its
/// micro-batches, and the root of its fill leaves.
pub fn events_item(results_hash: B256, fills_root: B256) -> B256 {
    item(EVENTS_ITEM_TAG, results_hash, fills_root)
}

/// The next link of either chain: `keccak256(previous ‖ item)`.
pub fn link(previous: B256, item: B256) -> B256 {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(previous.as_slice());
    data.extend_from_slice(item.as_slice());
    keccak256(data)
}
