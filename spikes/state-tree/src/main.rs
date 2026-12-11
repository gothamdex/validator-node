//! Spike for M0-ENG-03: measure candidate state trees on the same workload.
//!
//! ```text
//! spike-state-tree <jmt-mem|jmt-rocksdb|smt-mem|nomt> [accounts] [data dir] [vector file]
//! spike-state-tree determinism [data dir]
//! spike-state-tree crash-test [data dir] [kills] [overwrite|churn]
//! spike-state-tree mismatch-test [data dir]
//! spike-state-tree nomt-growth [data dir]
//! spike-state-tree log-growth [data dir] [GiB]
//! spike-state-tree witness [accounts] [data dir]
//! ```
//!
//! Each candidate runs in its own process so that peak memory is its own.
//! The default is 10,000 accounts. One million accounts needs about 1 GiB of
//! free memory for the disk-backed candidates and more for the in-memory ones.

mod common;
mod crash;
mod growth;
mod jmt_tree;
mod kv;
mod nomt_tree;
mod smt_tree;
mod witness;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha3::Keccak256;

use common::{Candidate, CountingKeccak, Hash, Rng, key, peak_rss_mib, value};
use jmt_tree::JmtTree;
use kv::{MemKv, RocksKv};
use nomt_tree::NomtTree;
use smt_tree::SmtTree;

/// Accounts written per commit while the tree is first filled.
const BUILD_BATCH: u64 = 50_000;
/// Accounts changed per checkpoint, and how many checkpoints of each size.
/// Sizes above half of the accounts are skipped.
const UPDATE_SIZES: [u64; 5] = [100, 1_000, 5_000, 10_000, 50_000];
const UPDATE_ROUNDS: usize = 5;
/// Timed passes over the proofs; the fastest pass is reported.
const PROOF_PASSES: usize = 3;
/// Accounts proved one by one, and together where the library can.
const PROOFS: u64 = 1_000;
/// Proofs written out for the contract gas test.
const VECTORS: usize = 3;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let candidate = args.first().map_or("", String::as_str);
    if candidate == "determinism" {
        let data = PathBuf::from(args.get(1).map_or("target/bench-data", String::as_str));
        determinism(&data);
        return;
    }
    if candidate == "crash-test" {
        let data = PathBuf::from(args.get(1).map_or("target/bench-data", String::as_str));
        let kills = args.get(2).map_or(40, |n| n.parse().expect("kills"));
        let workload = args.get(3).map_or("overwrite", String::as_str);
        crash::test(&data, kills, crash::Workload::parse(workload));
        return;
    }
    if candidate == "crash-worker" {
        let dir = Path::new(args.get(1).expect("data dir"));
        let workload = crash::Workload::parse(args.get(2).expect("workload"));
        let more = args.get(3).map(|n| n.parse().expect("checkpoints"));
        crash::worker(dir, workload, more);
        return;
    }
    if candidate == "mismatch-test" || candidate == "nomt-growth" || candidate == "log-growth" {
        let data = PathBuf::from(args.get(1).map_or("target/bench-data", String::as_str));
        match candidate {
            "mismatch-test" => crash::mismatch_test(&data),
            "nomt-growth" => growth::nomt(&data),
            _ => growth::log(&data, args.get(2).map_or(4, |n| n.parse().expect("GiB"))),
        }
        return;
    }
    let accounts: u64 = args.get(1).map_or(10_000, |n| n.parse().expect("accounts"));
    let data = PathBuf::from(args.get(2).map_or("target/bench-data", String::as_str));
    if candidate == "witness" {
        witness::run(&data, accounts);
        return;
    }
    let vectors = args.get(3).map(PathBuf::from);
    let dir = fresh_dir(&data, candidate);
    match candidate {
        "jmt-mem" => run(candidate, JmtTree::new(MemKv::default()), accounts, vectors),
        "jmt-rocksdb" => run(
            candidate,
            JmtTree::new(RocksKv::open(&dir)),
            accounts,
            vectors,
        ),
        "smt-mem" => run(candidate, SmtTree::default(), accounts, vectors),
        "nomt" => {
            println!("io_uring\t{}", nomt_tree::io_uring());
            let tree = NomtTree::open(&dir, nomt_buckets(accounts));
            run(candidate, tree, accounts, vectors);
        }
        _ => {
            eprintln!(
                "usage: spike-state-tree <jmt-mem|jmt-rocksdb|smt-mem|nomt|determinism|crash-test|witness> ..."
            );
            std::process::exit(2);
        }
    }
}

/// nomt needs roughly one 4 KiB page per four accounts at this scale; the table
/// is sized to stay under half full.
fn nomt_buckets(accounts: u64) -> u32 {
    u32::try_from((accounts * 7 / 10).max(64_000)).expect("bucket count")
}

fn fresh_dir(data: &Path, name: &str) -> PathBuf {
    let dir = data.join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear data dir");
    }
    std::fs::create_dir_all(&dir).expect("create data dir");
    dir
}

fn pick_distinct(rng: &mut Rng, accounts: u64, count: u64) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut picked = Vec::new();
    while (picked.len() as u64) < count.min(accounts) {
        let i = rng.below(accounts);
        if seen.insert(i) {
            picked.push(i);
        }
    }
    picked
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn run<C: Candidate>(name: &str, mut tree: C, accounts: u64, vectors: Option<PathBuf>) {
    println!("candidate\t{name}");
    println!("accounts\t{accounts}");
    let keys: Vec<Hash> = (0..accounts).map(key).collect();
    let mut revision = vec![0u32; keys.len()];
    let mut rng = Rng(42);
    let mut root = [0u8; 32];

    let mut build = Duration::ZERO;
    let mut start = 0;
    while start < accounts {
        let end = (start + BUILD_BATCH).min(accounts);
        let batch = (start..end)
            .map(|i| (keys[i as usize], value(i, 0)))
            .collect();
        let timer = Instant::now();
        root = tree.commit(batch);
        build += timer.elapsed();
        start = end;
    }
    println!("build_s\t{:.1}", build.as_secs_f64());
    println!(
        "build_us_per_account\t{:.1}",
        build.as_secs_f64() * 1e6 / accounts as f64
    );

    for size in UPDATE_SIZES.into_iter().filter(|size| size * 2 <= accounts) {
        let mut times = Vec::new();
        for _ in 0..UPDATE_ROUNDS {
            let batch = pick_distinct(&mut rng, accounts, size)
                .into_iter()
                .map(|i| {
                    revision[i as usize] += 1;
                    (keys[i as usize], value(i, revision[i as usize]))
                })
                .collect();
            let timer = Instant::now();
            root = tree.commit(batch);
            times.push(millis(timer.elapsed()));
        }
        times.sort_by(f64::total_cmp);
        println!(
            "update_{size}_ms\tmedian {:.1}\tmax {:.1}",
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }
    println!("root\t0x{}", hex::encode(root));

    let sample = pick_distinct(&mut rng, accounts, PROOFS);
    let count = sample.len() as f64;
    let current = |i: u64| value(i, revision[i as usize]);

    let mut proofs: Vec<C::Proof> = Vec::new();
    let mut prove = Duration::MAX;
    for _ in 0..PROOF_PASSES {
        let timer = Instant::now();
        proofs = sample
            .iter()
            .map(|&i| tree.prove(keys[i as usize]))
            .collect();
        prove = prove.min(timer.elapsed());
    }
    println!("prove_us\t{:.1}", millis(prove) * 1e3 / count);

    let sizes: Vec<usize> = proofs.iter().map(C::proof_len).collect();
    println!(
        "proof_bytes\tmin {}\tmean {:.0}\tmax {}",
        sizes.iter().min().unwrap_or(&0),
        sizes.iter().sum::<usize>() as f64 / count,
        sizes.iter().max().unwrap_or(&0)
    );

    let mut verify = Duration::MAX;
    for _ in 0..PROOF_PASSES {
        let timer = Instant::now();
        for (&i, proof) in sample.iter().zip(&proofs) {
            assert!(C::verify::<Keccak256>(
                root,
                keys[i as usize],
                &current(i),
                proof
            ));
        }
        verify = verify.min(timer.elapsed());
    }
    println!("verify_us\t{:.1}", millis(verify) * 1e3 / count);

    CountingKeccak::take_count();
    for (&i, proof) in sample.iter().zip(&proofs) {
        assert!(C::verify::<CountingKeccak>(
            root,
            keys[i as usize],
            &current(i),
            proof
        ));
    }
    println!(
        "verify_hashes\t{:.1}",
        CountingKeccak::take_count() as f64 / count
    );

    // A proof must not pass for another value, another account or another root.
    let (first, second) = (sample[0], sample[1]);
    let stale = value(first, revision[first as usize] + 1);
    assert!(!C::verify::<Keccak256>(
        root,
        keys[first as usize],
        &stale,
        &proofs[0]
    ));
    assert!(!C::verify::<Keccak256>(
        root,
        keys[second as usize],
        &current(first),
        &proofs[0]
    ));
    assert!(!C::verify::<Keccak256>(
        keys[0],
        keys[first as usize],
        &current(first),
        &proofs[0]
    ));

    let evm: Vec<_> = proofs.iter().filter_map(C::evm_proof).collect();
    if evm.len() == proofs.len() {
        let siblings: Vec<usize> = evm.iter().map(|proof| proof.siblings.len()).collect();
        println!(
            "evm_siblings\tmin {}\tmean {:.1}\tmax {}",
            siblings.iter().min().unwrap_or(&0),
            siblings.iter().sum::<usize>() as f64 / count,
            siblings.iter().max().unwrap_or(&0)
        );
    } else {
        println!("evm_siblings\tnot a sibling path");
    }

    let sample_keys: Vec<Hash> = sample.iter().map(|&i| keys[i as usize]).collect();
    let timer = Instant::now();
    match tree.multi_proof_len(&sample_keys) {
        Some(len) => println!(
            "multi_proof\t{len} bytes for {} accounts ({:.0} each)\t{:.1} ms",
            sample.len(),
            len as f64 / count,
            millis(timer.elapsed())
        ),
        None => println!("multi_proof\tnot offered"),
    }

    println!(
        "stored_mib\t{:.0}",
        tree.stored_bytes() as f64 / (1024.0 * 1024.0)
    );
    println!("peak_rss_mib\t{}", peak_rss_mib());

    if let Some(path) = vectors {
        if evm.len() == proofs.len() {
            let entries: Vec<String> = sample
                .iter()
                .zip(&evm)
                .take(VECTORS)
                .map(|(&i, proof)| {
                    let siblings: Vec<String> = proof
                        .siblings
                        .iter()
                        .map(|hash| format!("\"0x{}\"", hex::encode(hash)))
                        .collect();
                    format!(
                        "    {{\n      \"key\": \"0x{}\",\n      \"value\": \"0x{}\",\n      \"siblings\": [{}]\n    }}",
                        hex::encode(keys[i as usize]),
                        hex::encode(current(i)),
                        siblings.join(", ")
                    )
                })
                .collect();
            let json = format!(
                "{{\n  \"accounts\": {accounts},\n  \"root\": \"0x{}\",\n  \"proofs\": [\n{}\n  ]\n}}\n",
                hex::encode(root),
                entries.join(",\n")
            );
            std::fs::write(&path, json).expect("write vectors");
            println!("vectors\t{}", path.display());
        }
    }
}

/// The root must depend only on the final accounts, not on how the writes were
/// split into commits or in what order they arrived.
fn determinism(data: &Path) {
    const ACCOUNTS: u64 = 20_000;

    fn one_commit<C: Candidate>(mut tree: C) -> Hash {
        tree.commit((0..ACCOUNTS).map(|i| (key(i), value(i, 2))).collect())
    }

    fn many_commits<C: Candidate>(mut tree: C) -> Hash {
        let mut rng = Rng(7);
        let mut root = [0u8; 32];
        // Every account is first written with an older value, highest index first.
        let mut order: Vec<u64> = (0..ACCOUNTS).rev().collect();
        for chunk in order.chunks(1_700) {
            root = tree.commit(chunk.iter().map(|&i| (key(i), value(i, 1))).collect());
        }
        // Then with its final value, in a shuffled order and uneven commits.
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i as u64 + 1) as usize);
        }
        for chunk in order.chunks(3_331) {
            root = tree.commit(chunk.iter().map(|&i| (key(i), value(i, 2))).collect());
        }
        root
    }

    let mut all_equal = true;
    let mut check = |name: &str, a: Hash, b: Hash| {
        let verdict = if a == b {
            "same root"
        } else {
            "DIFFERENT ROOTS"
        };
        println!("{name}\t{verdict}\t0x{}", hex::encode(a));
        all_equal &= a == b;
    };
    check(
        "jmt-mem",
        one_commit(JmtTree::new(MemKv::default())),
        many_commits(JmtTree::new(MemKv::default())),
    );
    check(
        "jmt-rocksdb",
        one_commit(JmtTree::new(RocksKv::open(&fresh_dir(data, "det-jmt-a")))),
        many_commits(JmtTree::new(RocksKv::open(&fresh_dir(data, "det-jmt-b")))),
    );
    check(
        "smt-mem",
        one_commit(SmtTree::default()),
        many_commits(SmtTree::default()),
    );
    check(
        "nomt",
        one_commit(NomtTree::open(&fresh_dir(data, "det-nomt-a"), 64_000)),
        many_commits(NomtTree::open(&fresh_dir(data, "det-nomt-b"), 64_000)),
    );
    if !all_equal {
        std::process::exit(1);
    }
}
