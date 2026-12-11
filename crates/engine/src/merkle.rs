//! The Merkle trees under `withdrawalsRoot` and `pricesRoot`, in the form
//! the L1 contracts check with Solady's `MerkleProofLib`: a node is the keccak256 of its two
//! children with the smaller first, and a node without a sibling moves up
//! unchanged.
//!
//! The tree itself is `rs_merkle`; only the way two nodes are hashed is set
//! here. A withdrawal leaf is the hash of 160 bytes, a price leaf the hash
//! of 128, and a node the hash of 64, so a node can never be passed off as a
//! leaf, nor a leaf of one tree as a leaf of the other.

use alloc::vec::Vec;

use alloy_primitives::{B256, I256, U256, keccak256};
use rs_merkle::{Hasher, MerkleTree};

use gothamdex_types::batch::MarketId;

use crate::fault::Fault;
use crate::margin::States;
use crate::market::{Config, Prices};
use crate::num::{Price, Signed};
use crate::perp::{MarketState, Sums};
use crate::settlement::Withdrawal;

/// keccak256 over the sorted pair.
#[derive(Debug, Clone)]
pub struct SortedKeccak;

impl Hasher for SortedKeccak {
    type Hash = [u8; 32];

    fn hash(data: &[u8]) -> [u8; 32] {
        keccak256(data).0
    }

    fn concat_and_hash(left: &[u8; 32], right: Option<&[u8; 32]>) -> [u8; 32] {
        let Some(right) = right else {
            return *left;
        };
        let (low, high) = if left <= right {
            (left, right)
        } else {
            (right, left)
        };
        let mut pair = Vec::with_capacity(64);
        pair.extend_from_slice(low);
        pair.extend_from_slice(high);
        keccak256(pair).0
    }
}

fn tree(withdrawals: &[Withdrawal]) -> MerkleTree<SortedKeccak> {
    let leaves: Vec<[u8; 32]> = withdrawals.iter().map(|w| w.leaf().0).collect();
    MerkleTree::from_leaves(&leaves)
}

/// Root of the withdrawals of one batch, in the order they were granted.
/// Zero when there are none: no leaf hashes to zero, so nothing can be
/// proved under it.
pub fn withdrawals_root(withdrawals: &[Withdrawal]) -> B256 {
    tree(withdrawals).root().map_or(B256::ZERO, B256::from)
}

/// The proof `Vault.withdraw` takes for the withdrawal at `place` of the
/// batch. `None` when the batch has no such withdrawal.
pub fn withdrawal_proof(withdrawals: &[Withdrawal], place: usize) -> Option<Vec<B256>> {
    if place >= withdrawals.len() {
        return None;
    }
    let proof = tree(withdrawals).proof(&[place]);
    Some(
        proof
            .proof_hashes()
            .iter()
            .copied()
            .map(B256::from)
            .collect(),
    )
}

/// Hashed first into every price leaf.
const PRICE_TAG: &[u8] = b"GothamDEX price leaf v0";

/// Leaf of one market in the prices tree:
/// `keccak256(abi.encode(keccak256("GothamDEX price leaf v0"), market,
/// price, unit, fundingLong, fundingShort))`. With the funding sums of the
/// market a position can be valued on L1 from its leaf and this one alone.
pub fn price_leaf(market: MarketId, price: Price, unit: u64, sums: Sums) -> Result<B256, Fault> {
    let word = |sum: Signed| {
        I256::try_from(sum)
            .map(|sum| sum.to_be_bytes::<32>())
            .map_err(|_| Fault::Overflow)
    };
    let mut data = Vec::with_capacity(192);
    data.extend_from_slice(keccak256(PRICE_TAG).as_slice());
    data.extend_from_slice(&U256::from(market).to_be_bytes::<32>());
    data.extend_from_slice(&U256::from(price).to_be_bytes::<32>());
    data.extend_from_slice(&U256::from(unit).to_be_bytes::<32>());
    data.extend_from_slice(&word(sums.long)?);
    data.extend_from_slice(&word(sums.short)?);
    Ok(keccak256(data))
}

fn price_tree(
    prices: &Prices,
    config: &Config,
    states: &States,
) -> Result<MerkleTree<SortedKeccak>, Fault> {
    let mut leaves: Vec<[u8; 32]> = Vec::with_capacity(prices.len());
    for (market, price) in prices {
        let unit = config
            .market(*market)
            .ok_or(Fault::Corrupt("price of an unknown market"))?
            .unit;
        let sums = states
            .get(market)
            .map(MarketState::sums)
            .unwrap_or_default();
        leaves.push(price_leaf(*market, *price, unit, sums)?.0);
    }
    Ok(MerkleTree::from_leaves(&leaves))
}

/// Root of the reference price of every market that has one, ascending by
/// market. Zero when no market has a price.
pub fn prices_root(prices: &Prices, config: &Config, states: &States) -> Result<B256, Fault> {
    Ok(price_tree(prices, config, states)?
        .root()
        .map_or(B256::ZERO, B256::from))
}

/// The proof of one market's price under [`prices_root`]. `None` when the
/// market has no price.
pub fn price_proof(
    prices: &Prices,
    config: &Config,
    states: &States,
    market: MarketId,
) -> Result<Option<Vec<B256>>, Fault> {
    let Some(place) = prices.keys().position(|m| *m == market) else {
        return Ok(None);
    };
    let proof = price_tree(prices, config, states)?.proof(&[place]);
    Ok(Some(
        proof
            .proof_hashes()
            .iter()
            .copied()
            .map(B256::from)
            .collect(),
    ))
}
