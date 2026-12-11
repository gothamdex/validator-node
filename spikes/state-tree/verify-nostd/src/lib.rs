//! Links each library's proof verifier into a build without `std`, the way a
//! zkVM guest would use it. One feature per library, so that a library that
//! cannot be built for the target does not hide the result for the others.
#![no_std]

#[cfg(feature = "jmt")]
pub fn verify_jmt(
    root: [u8; 32],
    key: [u8; 32],
    value: &[u8],
    proof: &jmt::proof::SparseMerkleProof<sha3::Keccak256>,
) -> bool {
    proof
        .verify_existence(jmt::RootHash(root), jmt::KeyHash(key), value)
        .is_ok()
}

#[cfg(feature = "nomt")]
pub fn verify_nomt(
    root: [u8; 32],
    key: [u8; 32],
    value_hash: [u8; 32],
    proof: &nomt_core::proof::PathProof,
) -> bool {
    use bitvec::prelude::*;
    type Hasher = nomt_core::hasher::BinaryHasher<sha3::Keccak256>;

    let Ok(verified) = proof.verify::<Hasher>(key.view_bits::<Msb0>(), root) else {
        return false;
    };
    let leaf = nomt_core::trie::LeafData {
        key_path: key,
        value_hash,
    };
    verified.confirm_value(&leaf).unwrap_or(false)
}

/// What a guest checks for a disputed batch: every account held its old value
/// under `before`, and writing the new values gives the returned root.
/// `changes` holds key, hash of the old value and hash of the new value, in
/// key order.
#[cfg(feature = "nomt")]
pub fn update_nomt(
    before: [u8; 32],
    proof: &nomt_core::proof::MultiProof,
    changes: &[([u8; 32], [u8; 32], [u8; 32])],
) -> Option<[u8; 32]> {
    extern crate alloc;
    use nomt_core::proof::{verify_multi_proof, verify_multi_proof_update};
    type Hasher = nomt_core::hasher::BinaryHasher<sha3::Keccak256>;

    let verified = verify_multi_proof::<Hasher>(proof, before).ok()?;
    let mut ops = alloc::vec::Vec::with_capacity(changes.len());
    for (key, old, new) in changes {
        let leaf = nomt_core::trie::LeafData {
            key_path: *key,
            value_hash: *old,
        };
        if !verified.confirm_value(&leaf).ok()? {
            return None;
        }
        ops.push((*key, Some(*new)));
    }
    verify_multi_proof_update::<Hasher>(&verified, ops).ok()
}

/// The same check when the proof is one path per touched part of the tree,
/// already verified against `before` and paired with its writes.
#[cfg(feature = "nomt")]
pub fn update_nomt_paths(
    before: [u8; 32],
    updates: &[nomt_core::proof::PathUpdate],
) -> Option<[u8; 32]> {
    type Hasher = nomt_core::hasher::BinaryHasher<sha3::Keccak256>;
    nomt_core::proof::verify_update::<Hasher>(before, updates).ok()
}

#[cfg(feature = "smt")]
pub fn verify_smt(
    root: [u8; 32],
    key: [u8; 32],
    value_hash: [u8; 32],
    proof: sparse_merkle_tree::CompiledMerkleProof,
) -> bool {
    extern crate alloc;
    use sha3::Digest;
    use sparse_merkle_tree::H256;

    #[derive(Default)]
    struct Keccak(sha3::Keccak256);

    impl sparse_merkle_tree::traits::Hasher for Keccak {
        fn write_h256(&mut self, h: &H256) {
            self.0.update(h.as_slice());
        }

        fn write_byte(&mut self, b: u8) {
            self.0.update([b]);
        }

        fn finish(self) -> H256 {
            let out: [u8; 32] = self.0.finalize().into();
            out.into()
        }
    }

    proof
        .verify::<Keccak>(&root.into(), alloc::vec![(key.into(), value_hash.into())])
        .unwrap_or(false)
}
