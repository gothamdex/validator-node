//! The record a node keeps of a sealed batch: what goes to L1, and what a
//! user or an access node needs from it afterwards.

use borsh::{BorshDeserialize, BorshSerialize};
use gothamdex_engine::settlement::Withdrawal;

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct BatchRecord {
    pub id: u64,
    /// `abi.encode(header)`: the bytes whose hash the committee signs for.
    pub header: Vec<u8>,
    /// The leaves of the header's withdrawals root, in order.
    pub withdrawals: Vec<Withdrawal>,
    /// The steps whose logged inputs the batch is rebuilt from.
    pub first_step: u64,
    pub last_step: u64,
    /// The committee's certificate; both empty until there is a quorum.
    pub bitmap: Vec<u8>,
    /// The aggregate signature in the EIP-2537 layout, 256 bytes.
    pub signature: Vec<u8>,
}

impl BatchRecord {
    pub fn is_signed(&self) -> bool {
        !self.signature.is_empty()
    }
}
