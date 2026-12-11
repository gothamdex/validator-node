//! `jmt` (Jellyfish Merkle tree, Penumbra's fork of the Diem tree) with keccak.
//!
//! Only the newest version is kept: nodes that a commit replaces are deleted in
//! the same write, as a validator that prunes behind its last checkpoint would.

use jmt::proof::SparseMerkleProof;
use jmt::storage::{LeafNode, Node, NodeKey, TreeReader, TreeUpdateBatch};
use jmt::{JellyfishMerkleTree, KeyHash, OwnedValue, RootHash, Version};
use sha3::Keccak256;

use crate::common::{Candidate, Digest32, EvmProof, Hash, keccak};
use crate::kv::{Kv, NODES, VALUES, Write};

const LEAF_DOMAIN: &[u8] = b"JMT::LeafNode";
const INTERNAL_DOMAIN: &[u8] = b"JMT::IntrnalNode";
const PLACEHOLDER: &Hash = b"SPARSE_MERKLE_PLACEHOLDER_HASH__";

pub struct JmtTree<K> {
    store: Store<K>,
    next_version: Version,
    /// Off when `JMT_KEEP_VERSIONS` is set: every version stays readable, which
    /// shows what keeping old roots costs in storage.
    prune: bool,
}

struct Store<K>(K);

impl<K: Kv> TreeReader for Store<K> {
    fn get_node_option(&self, node_key: &NodeKey) -> anyhow::Result<Option<Node>> {
        match self.0.get(NODES, &borsh::to_vec(node_key)?) {
            Some(bytes) => Ok(Some(borsh::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    fn get_value_option(
        &self,
        _max_version: Version,
        key_hash: KeyHash,
    ) -> anyhow::Result<Option<OwnedValue>> {
        Ok(self.0.get(VALUES, &key_hash.0))
    }

    fn get_rightmost_leaf(&self) -> anyhow::Result<Option<(NodeKey, LeafNode)>> {
        Ok(None)
    }
}

impl<K: Kv> JmtTree<K> {
    pub fn new(kv: K) -> Self {
        Self {
            store: Store(kv),
            next_version: 0,
            prune: std::env::var_os("JMT_KEEP_VERSIONS").is_none(),
        }
    }

    /// Like `commit`, through the entry point that also proves the change: one
    /// Merkle proof per account, each against the tree as the accounts before
    /// it left it. Returns the borsh bytes of `UpdateMerkleProof`.
    pub fn commit_with_proof(&mut self, batch: Vec<(Hash, Vec<u8>)>) -> (Hash, Vec<u8>) {
        let version = self.next_version;
        let tree = JellyfishMerkleTree::<_, Keccak256>::new(&self.store);
        let value_set = batch
            .into_iter()
            .map(|(key, value)| (KeyHash(key), Some(value)));
        let (root, proof, update) = tree
            .put_value_set_with_proof(value_set, version)
            .expect("jmt update");
        self.store_update(&update, version);
        (root.0, borsh::to_vec(&proof).expect("encode proof"))
    }

    fn store_update(&mut self, update: &TreeUpdateBatch, version: Version) {
        let mut writes = Vec::new();
        for (node_key, node) in update.node_batch.nodes() {
            writes.push(Write {
                family: NODES,
                key: borsh::to_vec(node_key).expect("encode node key"),
                value: Some(borsh::to_vec(node).expect("encode node")),
            });
        }
        for ((_, key_hash), value) in update.node_batch.values() {
            writes.push(Write {
                family: VALUES,
                key: key_hash.0.to_vec(),
                value: value.clone(),
            });
        }
        let stale_nodes = update.stale_node_index_batch.iter();
        for stale in stale_nodes.filter(|_| self.prune) {
            writes.push(Write {
                family: NODES,
                key: borsh::to_vec(&stale.node_key).expect("encode node key"),
                value: None,
            });
        }
        self.store.0.write(writes);
        self.next_version = version + 1;
    }
}

impl<K: Kv> Candidate for JmtTree<K> {
    /// Borsh bytes of `SparseMerkleProof`, as a verifier would receive them.
    type Proof = Vec<u8>;

    fn commit(&mut self, batch: Vec<(Hash, Vec<u8>)>) -> Hash {
        let version = self.next_version;
        let tree = JellyfishMerkleTree::<_, Keccak256>::new(&self.store);
        let value_set = batch
            .into_iter()
            .map(|(key, value)| (KeyHash(key), value))
            .collect();
        // The batch entry point hashes every touched node once. `put_value_set`
        // inserts key by key and was several times slower here.
        let (roots, update) = tree
            .batch_put_value_sets(vec![value_set], None, version)
            .expect("jmt update");
        let root = roots[0];
        self.store_update(&update, version);
        root.0
    }

    fn prove(&self, key: Hash) -> Self::Proof {
        let tree = JellyfishMerkleTree::<_, Keccak256>::new(&self.store);
        let (_, proof) = tree
            .get_with_proof(KeyHash(key), self.next_version - 1)
            .expect("jmt proof");
        borsh::to_vec(&proof).expect("encode proof")
    }

    fn proof_len(proof: &Self::Proof) -> usize {
        proof.len()
    }

    fn verify<D: Digest32>(root: Hash, key: Hash, value: &[u8], proof: &Self::Proof) -> bool {
        let Ok(proof) = borsh::from_slice::<SparseMerkleProof<D>>(proof) else {
            return false;
        };
        proof
            .verify_existence(RootHash(root), KeyHash(key), value)
            .is_ok()
    }

    /// `jmt` proofs carry each sibling as a node (two hashes), not as its hash,
    /// and the crate keeps the siblings private. A contract only needs the
    /// hashes, so they are recomputed here from the encoded proof.
    fn evm_proof(proof: &Self::Proof) -> Option<EvmProof> {
        let mut rest = proof.as_slice();
        let mut take = |n: usize| {
            let (head, tail) = rest.split_at(n);
            rest = tail;
            head
        };
        // Option<leaf>: tag, key hash, value hash.
        if take(1) != [1] {
            return None;
        }
        take(64);
        let count = u32::from_le_bytes(take(4).try_into().ok()?);
        let mut siblings = Vec::new();
        for _ in 0..count {
            let hash = match take(1) {
                [0] => *PLACEHOLDER,
                [1] => keccak(&[INTERNAL_DOMAIN, take(64)].concat()),
                [2] => keccak(&[LEAF_DOMAIN, take(64)].concat()),
                _ => return None,
            };
            siblings.push(hash);
        }
        Some(EvmProof { siblings })
    }

    fn multi_proof_len(&self, _keys: &[Hash]) -> Option<usize> {
        None
    }

    fn stored_bytes(&mut self) -> u64 {
        self.store.0.stored_bytes()
    }
}
