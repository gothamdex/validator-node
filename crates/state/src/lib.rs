//! State store of a node: the Merkle tree of the state (`nomt`, keccak-256,
//! `spec/decisions/0002`) and a log (RocksDB) of what the node was given to
//! apply.
//!
//! The two are written separately, so a crash can leave them one step
//! apart. The order of writes makes every such state recoverable:
//!
//! 1. the input of step N is appended to the log before it is applied;
//! 2. the root step N leads to is written to the log (the intent);
//! 3. the tree is committed;
//! 4. the leaves, the meta data and the checkpoint of step N are written to
//!    the log in one atomic write.
//!
//! On start the root of the tree must be the root of the checkpoint or of
//! the intent that follows it. Anything else means the two stores do not
//! belong together, and the node refuses to start. Steps after the
//! checkpoint are applied again from the log; applying one twice writes the
//! same leaves and gives the same root.

use std::path::Path;

use alloy_primitives::B256;
use nomt::hasher::BinaryHasher;
use nomt::proof::PathProofTerminal;
use nomt::{KeyReadWrite, Nomt, Options, SessionParams, WitnessMode};
use rocksdb::{DB, Direction, IteratorMode, WriteBatch, WriteOptions};
use sha3::Keccak256;

type Hasher = BinaryHasher<Keccak256>;

/// Why the store cannot be used.
#[derive(Debug)]
pub enum StoreError {
    /// The kernel refuses io_uring, which `nomt` needs on Linux (a seccomp
    /// profile must allow it).
    IoUring,
    Tree(String),
    Log(String),
    /// A stored record has a form this version does not write.
    Corrupt(&'static str),
    /// The tree and the log do not belong together.
    Mismatch {
        tree: B256,
        checkpoint: B256,
        intent: Option<B256>,
    },
    /// The log lacks an input between the checkpoint and its end.
    Gap {
        missing: u64,
    },
}

impl core::fmt::Display for StoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::IoUring => write!(f, "io_uring is not permitted, and the state tree needs it"),
            Self::Tree(error) => write!(f, "state tree: {error}"),
            Self::Log(error) => write!(f, "log: {error}"),
            Self::Corrupt(what) => write!(f, "stored record is malformed: {what}"),
            Self::Mismatch {
                tree,
                checkpoint,
                intent,
            } => write!(
                f,
                "the state tree (root {tree}) does not belong to the log (checkpoint {checkpoint}, intent {intent:?})"
            ),
            Self::Gap { missing } => write!(f, "the log lacks the input of step {missing}"),
        }
    }
}

impl std::error::Error for StoreError {}

fn tree_error(error: impl core::fmt::Display) -> StoreError {
    StoreError::Tree(error.to_string())
}

fn log_error(error: rocksdb::Error) -> StoreError {
    StoreError::Log(error.into_string())
}

/// One changed leaf.
#[derive(Debug, Clone)]
pub struct Change {
    /// Key in the tree.
    pub key: B256,
    /// Where the log keeps the leaf, so leaves can be read back in order.
    /// `None` for a leaf the log does not keep.
    pub slot: Option<u32>,
    /// `None` deletes the leaf.
    pub leaf: Option<Vec<u8>>,
}

/// The last step whose result is fully stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub step: u64,
    pub root: B256,
    /// What the node stored with it, opaque to the store.
    pub meta: Vec<u8>,
}

const INPUT: u8 = b'i';
const LEAF: u8 = b'a';
const BATCH: u8 = b'b';
const CHECKPOINT: &[u8] = b"m/checkpoint";
const INTENT: &[u8] = b"m/intent";

fn input_key(step: u64) -> [u8; 9] {
    let mut key = [INPUT; 9];
    if let Some(rest) = key.get_mut(1..) {
        rest.copy_from_slice(&step.to_be_bytes());
    }
    key
}

fn batch_key(id: u64) -> [u8; 9] {
    let mut key = [BATCH; 9];
    if let Some(rest) = key.get_mut(1..) {
        rest.copy_from_slice(&id.to_be_bytes());
    }
    key
}

fn leaf_key(slot: u32) -> [u8; 5] {
    let mut key = [LEAF; 5];
    if let Some(rest) = key.get_mut(1..) {
        rest.copy_from_slice(&slot.to_be_bytes());
    }
    key
}

fn marker(step: u64, root: B256) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(40);
    bytes.extend_from_slice(&step.to_be_bytes());
    bytes.extend_from_slice(root.as_slice());
    bytes
}

fn parse_marker(bytes: &[u8]) -> Result<(u64, B256, &[u8]), StoreError> {
    let step = bytes.get(..8).and_then(|b| <[u8; 8]>::try_from(b).ok());
    let root = bytes.get(8..40);
    match (step, root, bytes.get(40..)) {
        (Some(step), Some(root), Some(rest)) => {
            Ok((u64::from_be_bytes(step), B256::from_slice(root), rest))
        }
        _ => Err(StoreError::Corrupt("marker")),
    }
}

/// The tree and the log of one node.
pub struct Store {
    tree: Nomt<Hasher>,
    log: DB,
}

impl core::fmt::Debug for Store {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.root())
            .finish_non_exhaustive()
    }
}

fn durable() -> WriteOptions {
    let mut options = WriteOptions::default();
    options.set_sync(true);
    options
}

impl Store {
    /// Opens the store under `dir`, creating it if it is not there.
    /// `buckets` sizes the page table of the tree, which is allocated up
    /// front at 4 KiB a bucket and cannot grow later.
    pub fn open(dir: &Path, buckets: u32) -> Result<Self, StoreError> {
        if matches!(
            nomt::check_iou_permissions(),
            nomt::IoUringPermission::Denied
        ) {
            return Err(StoreError::IoUring);
        }
        let mut options = Options::new();
        options.path(dir.join("tree"));
        options.hashtable_buckets(buckets);
        options.rollback(false);
        let tree = Nomt::open(options).map_err(tree_error)?;

        let mut options = rocksdb::Options::default();
        options.create_if_missing(true);
        let log = DB::open(&options, dir.join("log")).map_err(log_error)?;
        Ok(Self { tree, log })
    }

    /// Root of the tree; zero when nothing was ever committed.
    pub fn root(&self) -> B256 {
        let root = self.tree.root();
        if root.is_empty() {
            B256::ZERO
        } else {
            B256::from(root.into_inner())
        }
    }

    /// Leaf stored under `key`.
    pub fn read(&self, key: B256) -> Result<Option<Vec<u8>>, StoreError> {
        self.tree.read(key.0).map_err(tree_error)
    }

    /// Path of `key` to the root of the tree: the sibling of each node on
    /// the way, from the leaf up. `None` when the tree holds no leaf under
    /// the key. With the key and the hash of the leaf's bytes, the path
    /// gives the root (`EscapeHatch._inTree` in the contracts).
    pub fn prove(&self, key: B256) -> Result<Option<Vec<B256>>, StoreError> {
        let session = self
            .tree
            .begin_session(SessionParams::default().witness_mode(WitnessMode::disabled()));
        let proof = session.prove(key.0).map_err(tree_error)?;
        drop(session);
        match proof.terminal {
            PathProofTerminal::Leaf(leaf) if leaf.key_path == key.0 => Ok(Some(
                proof
                    .siblings
                    .iter()
                    .rev()
                    .map(|node| B256::from(*node))
                    .collect(),
            )),
            PathProofTerminal::Leaf(_) | PathProofTerminal::Terminator(_) => Ok(None),
        }
    }

    /// Writes the input of a step to the log, before the step is applied.
    pub fn append(&self, step: u64, input: &[u8]) -> Result<(), StoreError> {
        self.log
            .put_opt(input_key(step), input, &durable())
            .map_err(log_error)
    }

    pub fn input(&self, step: u64) -> Result<Option<Vec<u8>>, StoreError> {
        self.log.get(input_key(step)).map_err(log_error)
    }

    /// Stores the record of a sealed batch (header, certificate, what it
    /// grants). Not part of the state: it can be built again from the log.
    pub fn put_batch(&self, id: u64, record: &[u8]) -> Result<(), StoreError> {
        self.log
            .put_opt(batch_key(id), record, &durable())
            .map_err(log_error)
    }

    pub fn batch(&self, id: u64) -> Result<Option<Vec<u8>>, StoreError> {
        self.log.get(batch_key(id)).map_err(log_error)
    }

    /// The last fully stored step, if there is one.
    pub fn checkpoint(&self) -> Result<Option<Checkpoint>, StoreError> {
        let Some(bytes) = self.log.get(CHECKPOINT).map_err(log_error)? else {
            return Ok(None);
        };
        let (step, root, meta) = parse_marker(&bytes)?;
        Ok(Some(Checkpoint {
            step,
            root,
            meta: meta.to_vec(),
        }))
    }

    fn intent(&self) -> Result<Option<(u64, B256)>, StoreError> {
        let Some(bytes) = self.log.get(INTENT).map_err(log_error)? else {
            return Ok(None);
        };
        let (step, root, _) = parse_marker(&bytes)?;
        Ok(Some((step, root)))
    }

    /// Checks on start that the tree and the log belong together, and
    /// returns the checkpoint to continue from.
    pub fn verify(&self) -> Result<Option<Checkpoint>, StoreError> {
        let tree = self.root();
        let checkpoint = self.checkpoint()?;
        let (step, root) = checkpoint
            .as_ref()
            .map_or((0, B256::ZERO), |c| (c.step, c.root));
        let intent = self
            .intent()?
            .filter(|(intended, _)| step.checked_add(1) == Some(*intended))
            .map(|(_, root)| root);
        if tree == root || intent == Some(tree) {
            Ok(checkpoint)
        } else {
            Err(StoreError::Mismatch {
                tree,
                checkpoint: root,
                intent,
            })
        }
    }

    /// Inputs of the steps after `step`, in order, up to the end of the log.
    /// Fails when one is missing in between.
    pub fn inputs_after(&self, step: u64) -> Result<Vec<(u64, Vec<u8>)>, StoreError> {
        let Some(first) = step.checked_add(1) else {
            return Ok(Vec::new());
        };
        let mut inputs = Vec::new();
        let mut expected = first;
        let start = input_key(first);
        for entry in self
            .log
            .iterator(IteratorMode::From(&start, Direction::Forward))
        {
            let (key, value) = entry.map_err(log_error)?;
            if key.first() != Some(&INPUT) {
                break;
            }
            let number = key
                .get(1..)
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map(u64::from_be_bytes)
                .ok_or(StoreError::Corrupt("input key"))?;
            if number != expected {
                return Err(StoreError::Gap { missing: expected });
            }
            inputs.push((number, value.into_vec()));
            expected = match expected.checked_add(1) {
                Some(next) => next,
                None => break,
            };
        }
        Ok(inputs)
    }

    /// Leaves the log keeps, ascending by slot.
    pub fn leaves(&self) -> Result<Vec<(u32, Vec<u8>)>, StoreError> {
        let mut leaves = Vec::new();
        let start = [LEAF];
        for entry in self
            .log
            .iterator(IteratorMode::From(&start, Direction::Forward))
        {
            let (key, value) = entry.map_err(log_error)?;
            if key.first() != Some(&LEAF) {
                break;
            }
            let slot = key
                .get(1..)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or(StoreError::Corrupt("leaf key"))?;
            leaves.push((slot, value.into_vec()));
        }
        Ok(leaves)
    }

    /// Stores the result of a step: steps 2 to 4 of the module description.
    /// Returns the new root.
    pub fn commit(
        &mut self,
        step: u64,
        mut changes: Vec<Change>,
        meta: &[u8],
    ) -> Result<B256, StoreError> {
        changes.sort_by_key(|change| change.key);
        changes.dedup_by_key(|change| change.key);
        let session = self
            .tree
            .begin_session(SessionParams::default().witness_mode(WitnessMode::disabled()));
        for change in &changes {
            session.warm_up(change.key.0);
        }
        let writes = changes
            .iter()
            .map(|c| (c.key.0, KeyReadWrite::Write(c.leaf.clone())))
            .collect();
        let finished = session.finish(writes).map_err(tree_error)?;
        let root = B256::from(finished.root().into_inner());

        self.log
            .put_opt(INTENT, marker(step, root), &durable())
            .map_err(log_error)?;
        finished.commit(&self.tree).map_err(tree_error)?;

        let mut batch = WriteBatch::default();
        for change in &changes {
            let Some(slot) = change.slot else {
                continue;
            };
            match &change.leaf {
                Some(leaf) => batch.put(leaf_key(slot), leaf),
                None => batch.delete(leaf_key(slot)),
            }
        }
        let mut checkpoint = marker(step, root);
        checkpoint.extend_from_slice(meta);
        batch.put(CHECKPOINT, checkpoint);
        self.log.write_opt(batch, &durable()).map_err(log_error)?;
        Ok(root)
    }

    /// Drops inputs up to and including `step` from the log. Only inputs at
    /// or before the checkpoint may go.
    pub fn prune(&self, step: u64) -> Result<(), StoreError> {
        let kept = self.checkpoint()?.map_or(0, |c| c.step).min(step);
        let Some(end) = kept.checked_add(1) else {
            return Ok(());
        };
        let mut batch = WriteBatch::default();
        batch.delete_range(input_key(0), input_key(end));
        self.log.write(batch).map_err(log_error)
    }
}
