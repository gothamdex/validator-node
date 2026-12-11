//! `nomt` (binary Merkle trie with its own on-disk store) with keccak.

use std::path::{Path, PathBuf};

use bitvec::prelude::*;
use nomt::hasher::{BinaryHasher, ValueHasher};
use nomt::proof::{MultiProof, PathProof, PathProofTerminal};
use nomt::trie::LeafData;
use nomt::{KeyReadWrite, Nomt, Options, SessionParams, Witness, WitnessMode};
use sha3::Keccak256;

use crate::common::{Candidate, Digest32, EvmProof, Hash, dir_bytes};

type Hasher = BinaryHasher<Keccak256>;

pub struct NomtTree {
    db: Nomt<Hasher>,
    path: PathBuf,
}

impl NomtTree {
    /// `buckets` sizes the page hash table, which nomt allocates up front at
    /// 4 KiB per bucket. `NOMT_COMMIT_WORKERS` sets how many threads a commit
    /// uses; the default is four.
    pub fn open(path: &Path, buckets: u32) -> Self {
        let workers = std::env::var("NOMT_COMMIT_WORKERS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(4);
        let mut options = Options::new();
        options.path(path);
        options.hashtable_buckets(buckets);
        options.commit_concurrency(workers);
        options.rollback(false);
        Self {
            db: Nomt::open(options).expect("open nomt"),
            path: path.to_path_buf(),
        }
    }

    /// The root of the last commit, or `None` for an empty database.
    pub fn root(&self) -> Option<Hash> {
        let root = self.db.root();
        (!root.is_empty()).then(|| root.into_inner())
    }

    /// Like `commit`, but hands the new root to `before_commit` after it is
    /// computed and before anything is written.
    pub fn commit_with(
        &mut self,
        batch: Vec<(Hash, Vec<u8>)>,
        before_commit: impl FnOnce(Hash),
    ) -> Hash {
        let ops = batch.into_iter().map(|(key, value)| (key, Some(value)));
        self.commit_ops(ops.collect(), before_commit)
    }

    /// A commit that can also delete: `None` removes the key.
    pub fn commit_ops(
        &mut self,
        mut ops: Vec<(Hash, Option<Vec<u8>>)>,
        before_commit: impl FnOnce(Hash),
    ) -> Hash {
        ops.sort_by_key(|entry| entry.0);
        let session = self
            .db
            .begin_session(SessionParams::default().witness_mode(WitnessMode::disabled()));
        for (key, _) in &ops {
            session.warm_up(*key);
        }
        let actuals = ops
            .into_iter()
            .map(|(key, value)| (key, KeyReadWrite::Write(value)))
            .collect();
        let finished = session.finish(actuals).expect("nomt finish");
        let root = finished.root().into_inner();
        before_commit(root);
        finished.commit(&self.db).expect("nomt commit");
        root
    }

    /// The stored value of `key`, read from the value store.
    pub fn read(&self, key: Hash) -> Option<Vec<u8>> {
        self.db.read(key).expect("nomt read")
    }

    /// Used and total 4 KiB pages of the page hash table.
    pub fn table_pages(&self) -> (u64, u64) {
        let table = self.db.hash_table_utilization();
        (table.occupied as u64, table.capacity as u64)
    }

    /// Each file of the database with the bytes allocated to it on disk.
    pub fn files(&self) -> Vec<(String, u64)> {
        use std::os::unix::fs::MetadataExt;
        let mut files: Vec<(String, u64)> = std::fs::read_dir(&self.path)
            .expect("list nomt directory")
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let meta = entry.metadata().ok()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                meta.is_file().then(|| (name, meta.blocks() * 512))
            })
            .collect();
        files.sort();
        files
    }

    /// A commit that reads every account before writing it, as the engine
    /// does. With `witness` on, nomt also records the Merkle paths that let a
    /// verifier check the change against the old root.
    pub fn commit_reading(
        &mut self,
        mut batch: Vec<(Hash, Vec<u8>)>,
        witness: bool,
    ) -> (Hash, Option<Witness>) {
        batch.sort_by_key(|entry| entry.0);
        let mode = if witness {
            WitnessMode::read_write()
        } else {
            WitnessMode::disabled()
        };
        let session = self
            .db
            .begin_session(SessionParams::default().witness_mode(mode));
        for (key, _) in &batch {
            session.warm_up(*key);
        }
        let actuals = batch
            .into_iter()
            .map(|(key, value)| {
                let before = session.read(key).expect("nomt read");
                (key, KeyReadWrite::ReadThenWrite(before, Some(value)))
            })
            .collect();
        let mut finished = session.finish(actuals).expect("nomt finish");
        let root = finished.root().into_inner();
        let witness = finished.take_witness();
        finished.commit(&self.db).expect("nomt commit");
        (root, witness)
    }
}

/// Whether this process may use io_uring, which nomt prefers for disk access.
pub fn io_uring() -> &'static str {
    match nomt::check_iou_permissions() {
        nomt::IoUringPermission::Allowed => "allowed",
        nomt::IoUringPermission::Denied => "denied",
        nomt::IoUringPermission::NotSupported => "not supported",
    }
}

impl Candidate for NomtTree {
    type Proof = PathProof;

    fn commit(&mut self, batch: Vec<(Hash, Vec<u8>)>) -> Hash {
        self.commit_with(batch, |_| {})
    }

    fn prove(&self, key: Hash) -> Self::Proof {
        let session = self
            .db
            .begin_session(SessionParams::default().witness_mode(WitnessMode::disabled()));
        session.prove(key).expect("nomt proof")
    }

    /// The terminal leaf (key path and value hash) plus one hash per sibling.
    fn proof_len(proof: &Self::Proof) -> usize {
        64 + 32 * proof.siblings.len()
    }

    fn verify<D: Digest32>(root: Hash, key: Hash, value: &[u8], proof: &Self::Proof) -> bool {
        let Ok(verified) = proof.verify::<BinaryHasher<D>>(key.view_bits::<Msb0>(), root) else {
            return false;
        };
        let leaf = LeafData {
            key_path: key,
            value_hash: BinaryHasher::<D>::hash_value(value),
        };
        verified.confirm_value(&leaf).unwrap_or(false)
    }

    fn evm_proof(proof: &Self::Proof) -> Option<EvmProof> {
        let PathProofTerminal::Leaf(_) = &proof.terminal else {
            return None;
        };
        Some(EvmProof {
            // nomt lists siblings from the root down.
            siblings: proof.siblings.iter().rev().copied().collect(),
        })
    }

    fn multi_proof_len(&self, keys: &[Hash]) -> Option<usize> {
        let mut keys = keys.to_vec();
        keys.sort();
        let proofs = keys.into_iter().map(|key| self.prove(key)).collect();
        let multi = MultiProof::from_path_proofs(proofs);
        // Per path: the terminal leaf and a one-byte depth. Then the shared siblings.
        Some(multi.paths.len() * 65 + multi.siblings.len() * 32)
    }

    /// The page hash table is allocated in full up front, so only its occupied
    /// 4 KiB pages are counted; every other file counts as allocated.
    fn stored_bytes(&mut self) -> u64 {
        let table = self.path.join("ht");
        let pages = self.db.hash_table_utilization().occupied as u64;
        dir_bytes(&self.path) - dir_bytes(&table) + pages * 4096
    }
}
