//! How the two stores grow, and whether a large log slows the node down.
//!
//! `nomt-growth`: the size of a nomt database while the same accounts are
//! overwritten for hundreds of checkpoints, then while accounts are added and
//! removed. nomt keeps only the latest state, so the question is whether it
//! gives space back.
//!
//! `log-growth`: a RocksDB log that only ever appends, grown to a few GiB. At
//! each size: how long a synced append takes, how long reading an old batch
//! takes, and how long a nomt checkpoint takes while the log is idle and while
//! it is being written as fast as it goes. Then the older half is cut.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rocksdb::{DB, DBCompressionType, Options, WriteBatch, WriteOptions};

use crate::common::{Candidate, Rng, dir_bytes, key, value};
use crate::nomt_tree::NomtTree;

const ACCOUNTS: u64 = 10_000;
const BATCH: u64 = 500;
const BUCKETS: u32 = 16_000;
const MIB: f64 = (1 << 20) as f64;

fn overwrite(tree: &mut NomtTree, rng: &mut Rng, accounts: u64, revision: u32) -> Duration {
    let batch = crate::pick_distinct(rng, accounts, BATCH)
        .into_iter()
        .map(|i| (key(i), value(i, revision)))
        .collect();
    let started = Instant::now();
    tree.commit(batch);
    started.elapsed()
}

/// `nomt-growth [data dir]`.
pub fn nomt(data: &Path) {
    let mut tree = NomtTree::open(&crate::fresh_dir(data, "nomt-growth"), BUCKETS);
    let mut rng = Rng(11);
    let mut revision = 0u32;
    let report = |tree: &NomtTree, what: &str, mut times: Vec<Duration>| {
        times.sort();
        let median = times
            .get(times.len() / 2)
            .map_or(0.0, |time| crate::millis(*time));
        let (used, total) = tree.table_pages();
        let files: Vec<String> = tree
            .files()
            .into_iter()
            .filter(|(name, _)| name != "ht")
            .map(|(name, bytes)| format!("{name} {:.1}", bytes as f64 / MIB))
            .collect();
        println!(
            "{what}\tcheckpoint_ms\t{median:.1}\ttable_pages\t{used}\tof\t{total}\ttable_mib\t{:.1}\tother_files_mib\t{}",
            used as f64 * 4096.0 / MIB,
            files.join(", ")
        );
    };

    tree.commit((0..ACCOUNTS).map(|i| (key(i), value(i, 0))).collect());
    report(&tree, "10,000 accounts written", Vec::new());

    for hundreds in 1..=5 {
        let mut times = Vec::new();
        for _ in 0..100 {
            revision += 1;
            times.push(overwrite(&mut tree, &mut rng, ACCOUNTS, revision));
        }
        report(
            &tree,
            &format!("after {} checkpoints of 500 overwrites", hundreds * 100),
            times,
        );
    }

    for start in (ACCOUNTS..2 * ACCOUNTS).step_by(BATCH as usize) {
        tree.commit(
            (start..start + BATCH)
                .map(|i| (key(i), value(i, 0)))
                .collect(),
        );
    }
    report(&tree, "after adding 10,000 accounts", Vec::new());

    let mut times = Vec::new();
    for _ in 0..300 {
        revision += 1;
        times.push(overwrite(&mut tree, &mut rng, 2 * ACCOUNTS, revision));
    }
    report(&tree, "after 300 more checkpoints of 500 overwrites", times);

    for start in (ACCOUNTS..2 * ACCOUNTS).step_by(BATCH as usize) {
        let ops = (start..start + BATCH).map(|i| (key(i), None)).collect();
        tree.commit_ops(ops, |_| {});
    }
    report(&tree, "after deleting 10,000 accounts", Vec::new());
}

fn batch_key(n: u64) -> [u8; 9] {
    let mut out = [b'b'; 9];
    out[1..].copy_from_slice(&n.to_be_bytes());
    out
}

fn random_bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        out.extend_from_slice(&rng.next().to_be_bytes());
    }
    out.truncate(len);
    out
}

fn percentile(sorted: &[Duration], percent: usize) -> f64 {
    crate::millis(sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)])
}

/// Size of a batch written in bulk to grow the log.
const BULK_VALUE: usize = 64 << 10;
/// Size of a micro-batch written with a sync, as the node would.
const SYNCED_VALUE: usize = 16 << 10;

/// Waits until RocksDB has no flush or compaction running or due, so that a
/// measurement is not taken against its own background work. Returns seconds.
fn settle(db: &DB) -> f64 {
    let started = Instant::now();
    let busy = |name: &str| db.property_int_value(name).ok().flatten().unwrap_or(0) > 0;
    while started.elapsed() < Duration::from_secs(120)
        && [
            "rocksdb.num-running-compactions",
            "rocksdb.num-running-flushes",
            "rocksdb.compaction-pending",
            "rocksdb.mem-table-flush-pending",
        ]
        .into_iter()
        .any(busy)
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    started.elapsed().as_secs_f64()
}

/// The disk on its own: append a micro-batch to a plain file and sync it.
/// Tells a slow disk apart from a slow RocksDB.
fn plain_file_appends(file: &mut File, rng: &mut Rng) -> Vec<Duration> {
    let mut times = Vec::new();
    for _ in 0..100 {
        let value = random_bytes(rng, SYNCED_VALUE);
        let started = Instant::now();
        file.write_all(&value).expect("append to file");
        file.sync_data().expect("sync file");
        times.push(started.elapsed());
    }
    times.sort();
    times
}

/// Micro-batches the way the node writes them: one at a time, synced.
fn synced_appends(db: &DB, rng: &mut Rng, next: &mut u64) -> Vec<Duration> {
    let mut synced = WriteOptions::default();
    synced.set_sync(true);
    let mut times = Vec::new();
    for _ in 0..200 {
        let value = random_bytes(rng, SYNCED_VALUE);
        let started = Instant::now();
        db.put_opt(batch_key(*next), value, &synced)
            .expect("append");
        times.push(started.elapsed());
        *next += 1;
    }
    times.sort();
    times
}

/// `log-growth [data dir] [GiB]`.
pub fn log(data: &Path, gib: u64) {
    let dir = crate::fresh_dir(data, "log-growth");
    let mut options = Options::default();
    options.create_if_missing(true);
    // Random bytes do not compress; this keeps the size on disk the size written.
    options.set_compression_type(DBCompressionType::None);
    // Keeps the bulk load out of the page cache, which this machine is short of.
    options.set_use_direct_io_for_flush_and_compaction(true);
    options.set_write_buffer_size(64 << 20);
    options.set_max_write_buffer_number(3);
    let log_dir = dir.join("log");
    let db = DB::open(&options, &log_dir).expect("open log");
    let mut plain = File::create(dir.join("plain-file")).expect("create file");

    let mut tree = NomtTree::open(&dir.join("nomt"), BUCKETS);
    tree.commit((0..ACCOUNTS).map(|i| (key(i), value(i, 0))).collect());

    let mut bulk = WriteOptions::default();
    bulk.disable_wal(true);

    let mut rng = Rng(5);
    let mut next = 0u64;
    let mut revision = 0u32;
    let mut targets = vec![0u64];
    targets.extend([1u64, 2, 4, 8, 16].into_iter().filter(|g| *g <= gib));
    let gib_of = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;

    for target in targets {
        while dir_bytes(&log_dir) < target << 30 {
            for _ in 0..256 {
                let value = random_bytes(&mut rng, BULK_VALUE);
                db.put_opt(batch_key(next), value, &bulk).expect("append");
                next += 1;
            }
        }
        db.flush().expect("flush");
        let settled = settle(&db);

        let files = plain_file_appends(&mut plain, &mut rng);
        let appends = synced_appends(&db, &mut rng, &mut next);

        // Old batches, as a replay or a history query would read them.
        let mut reads = Vec::new();
        for _ in 0..200 {
            let n = rng.below(next);
            let started = Instant::now();
            let found = db.get(batch_key(n)).expect("read");
            reads.push(started.elapsed());
            assert!(found.is_some(), "batch {n} is in the log");
        }
        reads.sort();

        // nomt checkpoints next to an idle log.
        let mut idle = Vec::new();
        for _ in 0..30 {
            revision += 1;
            idle.push(overwrite(&mut tree, &mut rng, ACCOUNTS, revision));
        }
        idle.sort();

        // The same while another thread appends to the log as fast as it goes.
        let stop = AtomicBool::new(false);
        let mut busy = Vec::new();
        let first = next;
        let (appended, busy_rate) = std::thread::scope(|scope| {
            let loader = scope.spawn(|| {
                let mut rng = Rng(first);
                let mut n = first;
                while !stop.load(Ordering::Relaxed) {
                    let value = random_bytes(&mut rng, BULK_VALUE);
                    db.put_opt(batch_key(n), value, &bulk).expect("append");
                    n += 1;
                }
                n - first
            });
            let started = Instant::now();
            for _ in 0..30 {
                revision += 1;
                busy.push(overwrite(&mut tree, &mut rng, ACCOUNTS, revision));
            }
            let seconds = started.elapsed().as_secs_f64();
            stop.store(true, Ordering::Relaxed);
            let appended = loader.join().expect("loader");
            let rate = (appended * BULK_VALUE as u64) as f64 / MIB / seconds;
            (appended, rate)
        });
        next += appended;
        busy.sort();

        println!(
            "log_gib\t{:.1}\tsettle_s\t{settled:.1}\tplain_file_sync_ms_p50\t{:.2}\tsynced_append_ms_p50\t{:.2}\tp99\t{:.2}\tmax\t{:.2}\tread_old_ms_p50\t{:.3}\tp99\t{:.3}\tnomt_checkpoint_ms_idle\t{:.1}\tnomt_checkpoint_ms_log_busy\t{:.1}\tlog_busy_mib_s\t{busy_rate:.0}",
            gib_of(dir_bytes(&log_dir)),
            percentile(&files, 50),
            percentile(&appends, 50),
            percentile(&appends, 99),
            percentile(&appends, 100),
            percentile(&reads, 50),
            percentile(&reads, 99),
            percentile(&idle, 50),
            percentile(&busy, 50),
        );
    }

    // The same disk and the same log after half a minute of rest.
    db.flush().expect("flush");
    settle(&db);
    std::thread::sleep(Duration::from_secs(30));
    let files = plain_file_appends(&mut plain, &mut rng);
    let appends = synced_appends(&db, &mut rng, &mut next);
    println!(
        "after_30_s_rest\tlog_gib\t{:.1}\tplain_file_sync_ms_p50\t{:.2}\tsynced_append_ms_p50\t{:.2}\tp99\t{:.2}",
        gib_of(dir_bytes(&log_dir)),
        percentile(&files, 50),
        percentile(&appends, 50),
        percentile(&appends, 99),
    );

    // Cut the older half of the log: drop the files that lie wholly inside the
    // range, then mark the rest of the range deleted.
    db.flush().expect("flush");
    let before = dir_bytes(&log_dir);
    let started = Instant::now();
    let (from, to) = (batch_key(0), batch_key(next / 2));
    db.delete_file_in_range(from, to).expect("drop files");
    let mut rest = WriteBatch::default();
    rest.delete_range(from, to);
    db.write(rest).expect("delete range");
    let time = crate::millis(started.elapsed());
    println!(
        "cut_older_half_ms\t{time:.1}\tlog_gib_before\t{:.1}\tafter\t{:.1}",
        gib_of(before),
        gib_of(dir_bytes(&log_dir)),
    );
}
