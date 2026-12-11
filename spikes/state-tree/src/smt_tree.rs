//! `sparse-merkle-tree` (Nervos, 256 levels, `trie` storage layout) with keccak,
//! on the crate's own in-memory store.

use digest::Digest;
use sha3::Keccak256;
use sparse_merkle_tree::default_store::DefaultStore;
use sparse_merkle_tree::merge::MergeValue;
use sparse_merkle_tree::traits::Hasher;
use sparse_merkle_tree::{CompiledMerkleProof, H256, SparseMerkleTree};

use crate::common::{Candidate, Digest32, EvmProof, Hash, keccak};

#[derive(Default)]
pub struct SmtHasher<D>(D);

impl<D: Digest32> Hasher for SmtHasher<D> {
    fn write_h256(&mut self, h: &H256) {
        Digest::update(&mut self.0, h.as_slice());
    }

    fn write_byte(&mut self, b: u8) {
        Digest::update(&mut self.0, [b]);
    }

    fn finish(self) -> H256 {
        let out: Hash = self.0.finalize().into();
        out.into()
    }
}

#[derive(Default)]
pub struct SmtTree {
    tree: SparseMerkleTree<SmtHasher<Keccak256>, H256, DefaultStore<H256>>,
}

impl Candidate for SmtTree {
    /// The compiled proof, the form the library's verifiers take.
    type Proof = Vec<u8>;

    fn commit(&mut self, batch: Vec<(Hash, Vec<u8>)>) -> Hash {
        let leaves = batch
            .into_iter()
            .map(|(key, value)| (H256::from(key), H256::from(keccak(&value))))
            .collect();
        (*self.tree.update_all(leaves).expect("smt update")).into()
    }

    fn prove(&self, key: Hash) -> Self::Proof {
        let keys = vec![H256::from(key)];
        let proof = self.tree.merkle_proof(keys.clone()).expect("smt proof");
        proof.compile(keys).expect("smt compile").0
    }

    fn proof_len(proof: &Self::Proof) -> usize {
        proof.len()
    }

    fn verify<D: Digest32>(root: Hash, key: Hash, value: &[u8], proof: &Self::Proof) -> bool {
        let value_hash: Hash = D::digest(value).into();
        CompiledMerkleProof(proof.clone())
            .verify::<SmtHasher<D>>(&root.into(), vec![(key.into(), value_hash.into())])
            .unwrap_or(false)
    }

    /// The compiled proof is a small program, not a list of siblings.
    fn evm_proof(_proof: &Self::Proof) -> Option<EvmProof> {
        None
    }

    fn multi_proof_len(&self, keys: &[Hash]) -> Option<usize> {
        let keys: Vec<H256> = keys.iter().map(|key| H256::from(*key)).collect();
        let proof = self.tree.merkle_proof(keys.clone()).expect("smt proof");
        Some(proof.compile(keys).expect("smt compile").0.len())
    }

    /// What a key-value store would hold: 33-byte branch keys with two merge
    /// values each, and 32-byte leaves under 32-byte keys.
    fn stored_bytes(&mut self) -> u64 {
        let merge_len = |value: &MergeValue| match value {
            MergeValue::Value(_) => 33u64,
            _ => 66,
        };
        let store = self.tree.store();
        let branches: u64 = store
            .branches_map()
            .values()
            .map(|branch| 33 + merge_len(&branch.left) + merge_len(&branch.right))
            .sum();
        branches + store.leaves_map().len() as u64 * 64
    }
}
