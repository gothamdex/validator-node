//! The batch header that is posted to L1.
//!
//! The Solidity definition below is the specification (`spec/batch.md`).
//! The same struct is declared in the `contracts` repository
//! (`src/libraries/BatchHeaderLib.sol`); `vectors/batch.json` holds headers
//! with their hashes, and both sides are tested against it.

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::{SolValue, sol};

sol! {
    /// An amount of one token.
    #[derive(Debug, PartialEq, Eq)]
    struct TokenAmount {
        address token;
        /// In the smallest unit of the token.
        uint128 amount;
    }

    /// What the validators sign and post for one batch.
    #[derive(Debug, PartialEq, Eq)]
    struct BatchHeader {
        /// Batches are numbered without gaps.
        uint64 batchId;
        /// Epoch of the validator set that signs the header.
        uint64 epoch;
        /// Version of the rules the batch was executed with.
        uint32 engineVersion;
        /// Number of the last settlement round the batch contains. The
        /// roots below are those after that round is applied.
        uint64 round;
        /// `stateRoot` of the previous batch.
        bytes32 prevStateRoot;
        /// `keccak256(abi.encode(accountsRoot, shardRoots))`.
        bytes32 stateRoot;
        /// Root of the accounts: balances, positions, what every shard shares.
        bytes32 accountsRoot;
        /// Root of the order books of each shard after its last settled
        /// micro-batch. The position in the list is the shard number.
        bytes32[] shardRoots;
        /// Root of the data the batch can be rebuilt from.
        bytes32 dataRoot;
        /// Root of the events of the batch.
        bytes32 eventsRoot;
        /// Root of the withdrawals the batch allows.
        bytes32 withdrawalsRoot;
        /// Root of the mark price of every market after the batch.
        bytes32 pricesRoot;
        /// Number of L1 deposits processed up to and including this batch.
        uint64 depositCount;
        /// Hash of the L1 deposit queue at `depositCount`.
        bytes32 depositQueueHash;
        /// Number of L1 forced requests applied up to and including this
        /// batch.
        uint64 forcedCount;
        /// Hash of the L1 forced queue at `forcedCount`.
        bytes32 forcedQueueHash;
        /// Sum of what the exchange owes in each token: every token with a
        /// non-zero sum once, in ascending order of address.
        TokenAmount[] totalLiabilities;
    }
}

/// Hashed into the digest the validators sign, so that a signature on a
/// header cannot stand for anything else. Ends with the format version.
pub const SIGNING_TAG: &str = "GothamDEX BatchHeader v0";

/// Why a header is not accepted, whatever its signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    /// `stateRoot` is not the hash of `accountsRoot` and `shardRoots`.
    StateRoot,
    /// There is no shard root. There is always at least one shard.
    NoShard,
    /// `totalLiabilities` is not in strictly ascending order of token.
    LiabilitiesOrder,
    /// `totalLiabilities` lists a token with amount 0.
    ZeroLiability,
}

/// `keccak256(abi.encode(accountsRoot, shardRoots))`.
///
/// The number of shards is part of what is hashed, and the hashed bytes are
/// never the 64 bytes of two hashes, which is what a node of a Merkle tree
/// hashes.
#[must_use]
pub fn state_root(accounts_root: B256, shard_roots: &[B256]) -> B256 {
    keccak256((accounts_root, shard_roots).abi_encode_params())
}

impl BatchHeader {
    /// `keccak256(abi.encode(header))`: what the contract stores for a batch.
    #[must_use]
    pub fn hash(&self) -> B256 {
        keccak256(self.abi_encode())
    }

    /// What the validators sign:
    /// `keccak256(abi.encode(keccak256(SIGNING_TAG), chainId, inbox, hash))`.
    ///
    /// Binding the chain and the contract keeps a signature from being
    /// replayed on another chain or deployment.
    #[must_use]
    pub fn signing_digest(&self, chain_id: u64, inbox: Address) -> B256 {
        let tag = keccak256(SIGNING_TAG.as_bytes());
        keccak256((tag, U256::from(chain_id), inbox, self.hash()).abi_encode_params())
    }

    /// # Errors
    ///
    /// Returns a [`HeaderError`] if the state root does not fit its parts,
    /// there is no shard root, or the liabilities are not in their one
    /// accepted form.
    pub fn check_form(&self) -> Result<(), HeaderError> {
        if self.shardRoots.is_empty() {
            return Err(HeaderError::NoShard);
        }
        if self.stateRoot != state_root(self.accountsRoot, &self.shardRoots) {
            return Err(HeaderError::StateRoot);
        }
        let mut last: Option<Address> = None;
        for liability in &self.totalLiabilities {
            if last.is_some_and(|token| liability.token <= token) {
                return Err(HeaderError::LiabilitiesOrder);
            }
            if liability.amount == 0 {
                return Err(HeaderError::ZeroLiability);
            }
            last = Some(liability.token);
        }
        Ok(())
    }
}
