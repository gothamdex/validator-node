//! Can account state live in nomt and the batch log in RocksDB with no
//! protocol that keeps the two in step?
//!
//! Each store holds different things. The log holds every ordered batch and,
//! for each checkpoint, the root it leads to. nomt holds the accounts. A
//! checkpoint is three separate writes: the batch to the log, the root to the
//! log, then the nomt commit. Old log entries are cut some time later.
//!
//! After a crash, nomt is at the root of some checkpoint, whole or not at all.
//! The node looks that root up in the log and replays the batches after it.
//! The engine is deterministic, so the replay lands on the same state.
//!
//! `crash-test` kills the worker with SIGKILL at random moments and restarts
//! it. It then reads every account back and compares it with the state the
//! checkpoints should have left, and compares the root with a fresh database
//! that receives that state in one commit. This covers a crashed process. It
//! does not cover a power cut.
//!
//! `mismatch-test` starts the node on stores that do not belong together: one
//! of them older than the other, or missing. The node has to recover when the
//! log still holds what nomt lacks, and refuse to start otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use rocksdb::{DB, Options, WriteOptions};

use crate::common::{Hash, Rng, key, value};
use crate::nomt_tree::NomtTree;

const ACCOUNTS: u64 = 10_000;
/// Accounts picked by one checkpoint.
const BATCH: usize = 500;
/// Checkpoints kept in the log behind the last commit.
const KEEP: u64 = 5;
/// Checkpoints the last, uninterrupted run adds.
const FINISH: u64 = 20;
const BUCKETS: u32 = 16_000;

/// The node refuses to start: nomt needs batches the log no longer has.
const EXIT_LOG_CUT: i32 = 3;
/// The node refuses to start: the log does not know the root nomt is at.
const EXIT_UNKNOWN_ROOT: i32 = 4;

/// What a checkpoint does to the accounts.
#[derive(Clone, Copy, PartialEq)]
pub enum Workload {
    /// Overwrites 500 accounts with values of one size.
    Overwrite,
    /// Also deletes accounts, changes the size of values up to several
    /// kilobytes, and removes and restores every account under one key prefix,
    /// so that leaves split and merge and pages empty.
    Churn,
}

impl Workload {
    pub fn parse(name: &str) -> Self {
        match name {
            "overwrite" => Self::Overwrite,
            "churn" => Self::Churn,
            _ => panic!("workload is overwrite or churn"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Overwrite => "overwrite",
            Self::Churn => "churn",
        }
    }
}

type Ops = Vec<(Hash, Option<Vec<u8>>)>;

fn keys() -> &'static [Hash] {
    static KEYS: OnceLock<Vec<Hash>> = OnceLock::new();
    KEYS.get_or_init(|| (0..ACCOUNTS).map(key).collect())
}

fn filler(rng: &mut Rng, len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len as usize + 8);
    while (out.len() as u64) < len {
        out.extend_from_slice(&rng.next().to_be_bytes());
    }
    out.truncate(len as usize);
    out
}

/// What checkpoint `n` does. Stands in for a batch run through the engine: a
/// fixed function from the batch to the accounts it leaves changed.
fn ops(n: u64, workload: Workload) -> Ops {
    let mut rng = Rng(n);
    let mut picked = BTreeSet::new();
    while picked.len() < BATCH {
        picked.insert(rng.below(ACCOUNTS));
    }

    let mut out = BTreeMap::new();
    for i in picked {
        let op = match workload {
            Workload::Overwrite => Some(value(i, n as u32)),
            Workload::Churn => match rng.below(10) {
                0..=2 => None,
                3..=7 => {
                    let len = 40 + rng.below(360);
                    Some(filler(&mut rng, len))
                }
                8 => {
                    let len = 400 + rng.below(900);
                    Some(filler(&mut rng, len))
                }
                // Above 1,332 bytes nomt stores a value outside its leaf.
                _ => {
                    let len = 1_400 + rng.below(1_600);
                    Some(filler(&mut rng, len))
                }
            },
        };
        out.insert(keys()[i as usize], op);
    }

    if workload == Workload::Churn {
        // Neighbours in key order: gone at checkpoints 3, 13, 23, ... and back
        // five checkpoints later.
        let prefix = (n / 10) as u8;
        let phase = n % 10;
        if phase == 3 || phase == 8 {
            for key in keys().iter().filter(|key| key[0] == prefix) {
                let op = (phase == 8).then(|| filler(&mut rng, 128));
                out.insert(*key, op);
            }
        }
    }
    out.into_iter().collect()
}

/// The accounts as checkpoints 1 to `last` should leave them.
fn model(last: u64, workload: Workload) -> BTreeMap<Hash, Vec<u8>> {
    let mut accounts = BTreeMap::new();
    for n in 1..=last {
        for (key, op) in ops(n, workload) {
            match op {
                Some(value) => accounts.insert(key, value),
                None => accounts.remove(&key),
            };
        }
    }
    accounts
}

/// The log: `b` + checkpoint number -> marker that the batch was ordered,
/// `r` + root -> checkpoint number.
struct Log(DB);

impl Log {
    fn open(path: &Path) -> Self {
        let mut options = Options::default();
        options.create_if_missing(true);
        Self(DB::open(&options, path).expect("open log"))
    }

    fn put(&self, key: Vec<u8>, value: &[u8]) {
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.0.put_opt(key, value, &options).expect("log write");
    }

    fn batch_key(n: u64) -> Vec<u8> {
        [b"b".as_slice(), &n.to_be_bytes()].concat()
    }

    fn root_key(root: &Hash) -> Vec<u8> {
        [b"r".as_slice(), root].concat()
    }

    fn has_batch(&self, n: u64) -> bool {
        self.0.get(Self::batch_key(n)).expect("log read").is_some()
    }

    fn last_batch(&self) -> u64 {
        let mut iter = self.0.raw_iterator();
        iter.seek_for_prev(Self::batch_key(u64::MAX));
        match iter.key() {
            Some(key) if key.first() == Some(&b'b') => {
                u64::from_be_bytes(key[1..9].try_into().expect("batch key"))
            }
            _ => 0,
        }
    }

    fn checkpoint_of(&self, root: &Hash) -> Option<u64> {
        let bytes = self.0.get(Self::root_key(root)).expect("log read")?;
        Some(u64::from_be_bytes(
            bytes.as_slice().try_into().expect("checkpoint"),
        ))
    }
}

/// One checkpoint, as three writes with nothing tying them together.
fn checkpoint(log: &Log, tree: &mut NomtTree, n: u64, workload: Workload) -> Hash {
    log.put(Log::batch_key(n), b"ordered");
    tree.commit_ops(ops(n, workload), |root| {
        log.put(Log::root_key(&root), &n.to_be_bytes());
    })
}

fn refuse(code: i32, reason: &str) -> ! {
    eprintln!("refusing to start: {reason}");
    std::process::exit(code)
}

/// Opens both stores, recovers, then adds `more` checkpoints (`None`: until
/// killed). Returns the last checkpoint and its root.
fn run(dir: &Path, more: Option<u64>, workload: Workload) -> (u64, Hash) {
    let log = Log::open(&dir.join("log"));
    let mut tree = NomtTree::open(&dir.join("nomt"), BUCKETS);

    // Where is nomt? The log knows every root nomt can be at.
    let mut root = tree.root().unwrap_or_default();
    let mut at = match tree.root() {
        None => 0,
        Some(root) => log.checkpoint_of(&root).unwrap_or_else(|| {
            refuse(EXIT_UNKNOWN_ROOT, "nomt is at a root the log does not know")
        }),
    };
    // Replay what was ordered but had not reached nomt. A real node replays
    // the batches it reads from the log, so they all have to be there still.
    let ordered = log.last_batch();
    if at > ordered {
        refuse(EXIT_UNKNOWN_ROOT, "nomt is ahead of the log");
    }
    if let Some(missing) = (at + 1..=ordered).find(|n| !log.has_batch(*n)) {
        refuse(
            EXIT_LOG_CUT,
            &format!("batch {missing} was cut from the log; a snapshot is needed"),
        );
    }
    let behind = ordered - at;
    while at < ordered {
        at += 1;
        root = checkpoint(&log, &mut tree, at, workload);
    }
    println!("recovered\t{at}\t{behind}");
    std::io::stdout().flush().expect("flush");

    let stop_at = more.map(|more| at + more);
    while stop_at.is_none_or(|stop| at < stop) {
        at += 1;
        root = checkpoint(&log, &mut tree, at, workload);
        // The log is cut later and separately from the commit.
        if at > KEEP {
            log.0
                .delete(Log::batch_key(at - KEEP))
                .expect("cut the log");
        }
    }
    (at, root)
}

/// `crash-worker <dir> <workload> [more]`: run until killed, or for `more`
/// checkpoints.
pub fn worker(dir: &Path, workload: Workload, more: Option<u64>) {
    let (at, root) = run(dir, more, workload);
    println!("stopped\t{at}\t0x{}", hex::encode(root));
}

/// `crash-test [data dir] [kills] [workload]`.
pub fn test(data: &Path, kills: u64, workload: Workload) {
    let dir = crate::fresh_dir(data, "crash");
    let exe = std::env::current_exe().expect("own path");
    let mut rng = Rng(2026);
    let (mut restarts_behind, mut max_behind) = (0u64, 0u64);
    let mut refused = 0u64;

    for _ in 0..kills {
        let mut child = Command::new(&exe)
            .arg("crash-worker")
            .arg(&dir)
            .arg(workload.name())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start worker");
        std::thread::sleep(Duration::from_millis(150 + rng.below(450)));
        child.kill().expect("kill worker");
        let output = child.wait_with_output().expect("wait for worker");
        // Killed by the signal: no exit code. Anything else stopped by itself.
        if output.status.code().is_some() {
            refused += 1;
            let reason = String::from_utf8_lossy(&output.stderr);
            println!(
                "worker_stopped_by_itself\t{}",
                reason.lines().last().unwrap_or("")
            );
        }
        let line = String::from_utf8_lossy(&output.stdout);
        // "recovered <checkpoint> <batches replayed>", if it got that far.
        if let Some(behind) = line.split_whitespace().nth(2) {
            let behind: u64 = behind.parse().expect("replayed count");
            restarts_behind += u64::from(behind > 0);
            max_behind = max_behind.max(behind);
        }
    }

    let (last, root) = run(&dir, Some(FINISH), workload);
    let expected = model(last, workload);

    // Every account, read back from the store that was killed.
    let tree = NomtTree::open(&dir.join("nomt"), BUCKETS);
    let wrong = keys()
        .iter()
        .filter(|key| tree.read(**key).as_ref() != expected.get(*key))
        .count();
    drop(tree);

    // The same state written once into a fresh database.
    let mut reference = NomtTree::open(&crate::fresh_dir(data, "crash-reference"), BUCKETS);
    let state = expected.iter().map(|(key, value)| (*key, value.clone()));
    let reference_root = reference.commit_with(state.collect(), |_| {});

    println!("workload\t{}", workload.name());
    println!("kills\t{kills}");
    println!("restarts_that_replayed\t{restarts_behind}");
    println!("most_batches_replayed\t{max_behind}");
    println!("workers_that_stopped_by_themselves\t{refused}");
    println!("checkpoints\t{last}");
    println!("accounts_left\t{}", expected.len());
    println!("accounts_read_back_wrong\t{wrong}");
    println!("root\t0x{}", hex::encode(root));
    println!("fresh_database\t0x{}", hex::encode(reference_root));
    if root == reference_root && wrong == 0 && refused == 0 {
        println!("result\tsame root, every account right");
    } else {
        println!("result\tFAILED");
        std::process::exit(1);
    }
}

/// `mismatch-test [data dir]`.
pub fn mismatch_test(data: &Path) {
    let dir = crate::fresh_dir(data, "mismatch");
    let exe = std::env::current_exe().expect("own path");
    let workload = Workload::Overwrite;

    // Runs the node for `more` checkpoints. Returns its exit code and output.
    let node = |more: u64| -> (i32, String) {
        let output = Command::new(&exe)
            .arg("crash-worker")
            .arg(&dir)
            .arg(workload.name())
            .arg(more.to_string())
            .stderr(Stdio::null())
            .output()
            .expect("run worker");
        let code = output.status.code().expect("worker exit code");
        (code, String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let copy = |from: &str, to: &str| {
        let status = Command::new("cp")
            .args(["-a", "--sparse=always"])
            .arg(dir.join(from))
            .arg(dir.join(to))
            .status()
            .expect("run cp");
        assert!(status.success(), "copy {from} to {to}");
    };
    let save = |at: u64| {
        copy("log", &format!("log@{at}"));
        copy("nomt", &format!("nomt@{at}"));
    };
    let stopped_root = |output: &str| -> String {
        let line = output.lines().find(|line| line.starts_with("stopped"));
        line.and_then(|line| line.split('\t').nth(2))
            .unwrap_or("")
            .to_string()
    };

    // The log keeps five checkpoints, so at 20 it starts at 16.
    let mut roots = BTreeMap::new();
    for (more, at) in [(10, 10u64), (2, 12), (8, 20)] {
        let (code, output) = node(more);
        assert_eq!(code, 0, "the undisturbed node runs");
        roots.insert(at, stopped_root(&output));
        save(at);
    }

    // Each case: what is wrong, the checkpoint the log copy and the nomt copy
    // were taken at (`None`: the store is missing), the exit code to expect,
    // and the checkpoint the node must reach if it starts.
    type Case = (&'static str, Option<u64>, Option<u64>, i32, Option<u64>);
    let stored = Some(20);
    let cases: [Case; 6] = [
        ("stores as the node left them", stored, stored, 0, stored),
        (
            "nomt two checkpoints older, log still has them",
            Some(12),
            Some(10),
            0,
            Some(12),
        ),
        (
            "nomt older than what the log kept",
            stored,
            Some(10),
            EXIT_LOG_CUT,
            None,
        ),
        ("nomt lost", stored, None, EXIT_LOG_CUT, None),
        (
            "log older than nomt",
            Some(10),
            Some(12),
            EXIT_UNKNOWN_ROOT,
            None,
        ),
        ("log lost", None, stored, EXIT_UNKNOWN_ROOT, None),
    ];
    let mut failed = false;
    for (name, log_at, nomt_at, want_code, want_at) in cases {
        for (store, at) in [("log", log_at), ("nomt", nomt_at)] {
            let path = dir.join(store);
            if path.exists() {
                std::fs::remove_dir_all(&path).expect("remove store");
            }
            if let Some(at) = at {
                copy(&format!("{store}@{at}"), store);
            }
        }
        let (code, output) = node(0);
        let outcome = match code {
            0 => "started",
            EXIT_LOG_CUT => "refused: log was cut, needs a snapshot",
            EXIT_UNKNOWN_ROOT => "refused: root unknown to the log",
            _ => "crashed",
        };
        let root_ok = want_at.is_none_or(|at| stopped_root(&output) == roots[&at]);
        let ok = code == want_code && root_ok;
        failed |= !ok;
        println!(
            "{name}\t{outcome}\t{}",
            if ok { "as expected" } else { "NOT EXPECTED" }
        );
    }
    if failed {
        std::process::exit(1);
    }
}
