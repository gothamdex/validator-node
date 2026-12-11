//! What a dispute proof has to check: that a batch of account changes turns
//! the old root into the new one.
//!
//! Each library proves one batch while committing it, and its own verifier
//! then checks that proof the way a zkVM guest would: every account held the
//! value the engine read, and writing the new values gives the new root.
//! Keccak calls are counted because hashing is most of what such a guest pays
//! for. Nothing here runs inside a zkVM.

use std::path::Path;
use std::time::{Duration, Instant};

use bitvec::prelude::*;
use jmt::proof::{SparseMerkleProof, UpdateMerkleProof};
use jmt::{KeyHash, RootHash};
use nomt::Witness;
use nomt::hasher::{BinaryHasher, ValueHasher};
use nomt::proof::{
    MultiProof, PathUpdate, verify_multi_proof, verify_multi_proof_update, verify_update,
};
use nomt::trie::LeafData;
use sha3::Keccak256;

use crate::common::{Candidate, CountingKeccak, Digest32, Hash, Rng, key, value};
use crate::jmt_tree::JmtTree;
use crate::kv::RocksKv;
use crate::nomt_tree::NomtTree;

/// Accounts changed in one proved batch. Sizes above half of the accounts are
/// skipped.
const BATCH_SIZES: [u64; 3] = [100, 1_000, 5_000];
/// Batches of each size; times are the median.
const ROUNDS: usize = 3;

/// One account's change as the guest receives it: the value the engine read
/// and the value it wrote.
struct Change {
    key: Hash,
    before: Vec<u8>,
    after: Vec<u8>,
}

/// Picks the accounts of each batch and tracks what they hold.
struct Workload {
    accounts: u64,
    revision: Vec<u32>,
    rng: Rng,
}

impl Workload {
    fn new(accounts: u64) -> Self {
        Self {
            accounts,
            revision: vec![0; accounts as usize],
            rng: Rng(7),
        }
    }

    /// The next batch, in key order.
    fn next(&mut self, size: u64) -> Vec<Change> {
        let mut changes: Vec<Change> = crate::pick_distinct(&mut self.rng, self.accounts, size)
            .into_iter()
            .map(|i| {
                let revision = &mut self.revision[i as usize];
                *revision += 1;
                Change {
                    key: key(i),
                    before: value(i, *revision - 1),
                    after: value(i, *revision),
                }
            })
            .collect();
        changes.sort_by_key(|change| change.key);
        changes
    }
}

fn writes(changes: &[Change]) -> Vec<(Hash, Vec<u8>)> {
    changes.iter().map(|c| (c.key, c.after.clone())).collect()
}

fn fill<C: Candidate>(tree: &mut C, accounts: u64) {
    let mut start = 0;
    while start < accounts {
        let end = (start + crate::BUILD_BATCH).min(accounts);
        tree.commit((start..end).map(|i| (key(i), value(i, 0))).collect());
        start = end;
    }
}

fn median(mut times: Vec<Duration>) -> f64 {
    times.sort();
    crate::millis(times[times.len() / 2])
}

/// Runs `check` once with plain keccak for the time and once with the counting
/// keccak for the number of calls. Both must give `expected`.
fn measure(
    expected: Hash,
    plain: impl FnOnce() -> Option<Hash>,
    counted: impl FnOnce() -> Option<Hash>,
) -> (f64, u64) {
    let started = Instant::now();
    let result = plain();
    let time = crate::millis(started.elapsed());
    assert_eq!(result, Some(expected), "the proof must give the new root");
    CountingKeccak::take_count();
    assert_eq!(counted(), Some(expected));
    (time, CountingKeccak::take_count())
}

fn report(name: &str, size: u64, proofs: usize, bytes: usize, time: f64, hashes: u64) {
    println!(
        "{name}\t{size}\tproofs\t{proofs}\tbytes\t{bytes}\tbytes_per_account\t{:.0}\tkeccak\t{hashes}\tkeccak_per_account\t{:.1}\tcheck_ms\t{time:.2}",
        bytes as f64 / size as f64,
        hashes as f64 / size as f64,
    );
}

pub fn run(data: &Path, accounts: u64) {
    println!("accounts\t{accounts}");
    nomt(&crate::fresh_dir(data, "witness-nomt"), accounts);
    jmt(&crate::fresh_dir(data, "witness-jmt"), accounts);
}

fn sizes(accounts: u64) -> impl Iterator<Item = u64> {
    BATCH_SIZES
        .into_iter()
        .filter(move |size| *size <= accounts / 2)
}

fn nomt(dir: &Path, accounts: u64) {
    let mut tree = NomtTree::open(dir, crate::nomt_buckets(accounts));
    fill(&mut tree, accounts);
    let mut work = Workload::new(accounts);

    for size in sizes(accounts) {
        let mut plain = Vec::new();
        let mut recorded = Vec::new();
        let mut misplaced = 0;
        for round in 0..ROUNDS {
            let changes = work.next(size);
            let started = Instant::now();
            let (before, _) = tree.commit_reading(writes(&changes), false);
            plain.push(started.elapsed());

            let changes = work.next(size);
            let started = Instant::now();
            let (after, witness) = tree.commit_reading(writes(&changes), true);
            recorded.push(started.elapsed());
            let witness = witness.expect("a witness was asked for");
            misplaced += misplaced_keys(&witness);

            let multi = multi_proof(&witness);
            let (paths_time, paths_hashes) = measure(
                after,
                || nomt_paths::<Keccak256>(before, &witness, &changes),
                || nomt_paths::<CountingKeccak>(before, &witness, &changes),
            );
            let (multi_time, multi_hashes) = measure(
                after,
                || nomt_multi::<Keccak256>(before, &multi, &changes),
                || nomt_multi::<CountingKeccak>(before, &multi, &changes),
            );
            nomt_rejects(before, after, &witness, &multi, changes);

            if round + 1 == ROUNDS {
                let paths_bytes: usize = witness
                    .path_proofs
                    .iter()
                    .map(|p| borsh::to_vec(&p.inner).expect("encode proof").len())
                    .sum();
                let multi_bytes = borsh::to_vec(&multi).expect("encode proof").len();
                report(
                    "nomt_paths",
                    size,
                    witness.path_proofs.len(),
                    paths_bytes,
                    paths_time,
                    paths_hashes,
                );
                report("nomt_multi", size, 1, multi_bytes, multi_time, multi_hashes);
            }
        }
        println!(
            "nomt_commit\t{size}\tplain_ms\t{:.1}\twith_witness_ms\t{:.1}\tmisplaced_keys\t{misplaced}\tof\t{}",
            median(plain),
            median(recorded),
            size as usize * ROUNDS
        );
    }
}

/// A changed input must not pass: a wrong old value fails outright, and a
/// wrong new value gives another root.
fn nomt_rejects(
    before: Hash,
    after: Hash,
    witness: &Witness,
    multi: &MultiProof,
    mut changes: Vec<Change>,
) {
    changes[0].before[0] ^= 1;
    assert_eq!(nomt_paths::<Keccak256>(before, witness, &changes), None);
    assert_eq!(nomt_multi::<Keccak256>(before, multi, &changes), None);
    changes[0].before[0] ^= 1;
    changes[0].after[0] ^= 1;
    assert_ne!(
        nomt_paths::<Keccak256>(before, witness, &changes),
        Some(after)
    );
    assert_ne!(
        nomt_multi::<Keccak256>(before, multi, &changes),
        Some(after)
    );
}

/// nomt's witness as it comes out of a commit: one proof per path it touched.
/// Paths of one witness never overlap, so each key belongs to the one path
/// that is a prefix of it. The key-to-path list inside the witness is not
/// used: a guest could not trust it, and see `misplaced_keys`.
fn nomt_paths<D: Digest32>(before: Hash, witness: &Witness, changes: &[Change]) -> Option<Hash> {
    let mut paths = Vec::with_capacity(witness.path_proofs.len());
    for witnessed in &witness.path_proofs {
        let verified = witnessed
            .inner
            .verify::<BinaryHasher<D>>(witnessed.path.path(), before)
            .ok()?;
        paths.push((verified, Vec::new()));
    }
    paths.sort_by(|a, b| a.0.path().cmp(b.0.path()));

    for change in changes {
        let bits = change.key.view_bits::<Msb0>();
        let at = paths
            .binary_search_by(|(verified, _)| {
                let path = verified.path();
                path.cmp(&bits[..path.len()])
            })
            .ok()?;
        let (verified, ops) = &mut paths[at];
        let leaf = LeafData {
            key_path: change.key,
            value_hash: BinaryHasher::<D>::hash_value(&change.before),
        };
        if !verified.confirm_value(&leaf).ok()? {
            return None;
        }
        ops.push((
            change.key,
            Some(BinaryHasher::<D>::hash_value(&change.after)),
        ));
    }

    let updates: Vec<PathUpdate> = paths
        .into_iter()
        .filter(|(_, ops)| !ops.is_empty())
        .map(|(inner, ops)| PathUpdate { inner, ops })
        .collect();
    verify_update::<BinaryHasher<D>>(before, &updates).ok()
}

/// Writes that the witness lists under a path which does not lead to their
/// key. nomt fills that list in the order its commit threads finish.
fn misplaced_keys(witness: &Witness) -> usize {
    let misplaced = |write: &&nomt::WitnessedWrite| {
        let path = witness.path_proofs[write.path_index].path.path();
        write.key.view_bits::<Msb0>()[..path.len()] != *path
    };
    witness.operations.writes.iter().filter(misplaced).count()
}

/// The same paths folded into one proof, where a hash shared by several paths
/// is carried and computed once.
fn multi_proof(witness: &Witness) -> MultiProof {
    let mut paths: Vec<_> = witness.path_proofs.iter().collect();
    paths.sort_by(|a, b| a.path.path().cmp(b.path.path()));
    MultiProof::from_path_proofs(paths.into_iter().map(|p| p.inner.clone()).collect())
}

fn nomt_multi<D: Digest32>(before: Hash, proof: &MultiProof, changes: &[Change]) -> Option<Hash> {
    let verified = verify_multi_proof::<BinaryHasher<D>>(proof, before).ok()?;
    let mut ops = Vec::new();
    for change in changes {
        let leaf = LeafData {
            key_path: change.key,
            value_hash: BinaryHasher::<D>::hash_value(&change.before),
        };
        if !verified.confirm_value(&leaf).ok()? {
            return None;
        }
        ops.push((
            change.key,
            Some(BinaryHasher::<D>::hash_value(&change.after)),
        ));
    }
    verify_multi_proof_update::<BinaryHasher<D>>(&verified, ops).ok()
}

fn jmt(dir: &Path, accounts: u64) {
    let mut tree = JmtTree::new(RocksKv::open(dir));
    fill(&mut tree, accounts);
    let mut work = Workload::new(accounts);

    for size in sizes(accounts) {
        let mut plain = Vec::new();
        let mut proved = Vec::new();
        for round in 0..ROUNDS {
            let changes = work.next(size);
            let started = Instant::now();
            let before = tree.commit(writes(&changes));
            plain.push(started.elapsed());

            let mut changes = work.next(size);
            let started = Instant::now();
            let (after, proof) = tree.commit_with_proof(writes(&changes));
            proved.push(started.elapsed());

            let (time, hashes) = measure(
                after,
                || jmt_update::<Keccak256>(before, after, &proof, &changes),
                || jmt_update::<CountingKeccak>(before, after, &proof, &changes),
            );
            if round + 1 == ROUNDS {
                report("jmt_update", size, changes.len(), proof.len(), time, hashes);
            }

            changes[0].before[0] ^= 1;
            assert_eq!(
                jmt_update::<Keccak256>(before, after, &proof, &changes),
                None
            );
            changes[0].before[0] ^= 1;
            changes[0].after[0] ^= 1;
            assert_eq!(
                jmt_update::<Keccak256>(before, after, &proof, &changes),
                None
            );
        }
        println!(
            "jmt_commit\t{size}\tplain_ms\t{:.1}\twith_proof_ms\t{:.1}",
            median(plain),
            median(proved)
        );
    }
}

/// jmt's update proof: one Merkle proof per account, each checked against the
/// root the accounts before it produced. The library checks the roots; that an
/// account held `before` is read off its proof's leaf (key hash, value hash).
fn jmt_update<D: Digest32>(
    before: Hash,
    after: Hash,
    proof: &[u8],
    changes: &[Change],
) -> Option<Hash> {
    let proofs = borsh::from_slice::<Vec<SparseMerkleProof<D>>>(proof).ok()?;
    if proofs.len() != changes.len() {
        return None;
    }
    for (proof, change) in proofs.iter().zip(changes) {
        let leaf = borsh::to_vec(&proof.leaf()?).ok()?;
        if leaf[..32] != change.key || leaf[32..] != D::digest(&change.before)[..] {
            return None;
        }
    }
    let updates: Vec<(KeyHash, Option<&Vec<u8>>)> = changes
        .iter()
        .map(|c| (KeyHash(c.key), Some(&c.after)))
        .collect();
    UpdateMerkleProof::new(proofs)
        .verify_update(RootHash(before), RootHash(after), updates)
        .ok()
        .map(|()| after)
}
