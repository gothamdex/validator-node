//! What an instance decided, kept for the node's own restart and for the
//! nodes that catch up from it.

use std::path::Path;

use anyhow::Context as _;
use borsh::{BorshDeserialize, BorshSerialize};
use rocksdb::{DB, IteratorMode, Options, WriteOptions};

/// A decided value with the votes that decided it.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct Decision {
    pub id: [u8; 32],
    /// The value in full, as the application of the instance reads it.
    pub value: Vec<u8>,
    /// [`crate::codec::encode_certificate`].
    pub certificate: Vec<u8>,
}

pub struct Decisions {
    db: DB,
}

impl core::fmt::Debug for Decisions {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Decisions")
            .field("path", &self.db.path())
            .finish_non_exhaustive()
    }
}

fn height_of(key: &[u8]) -> anyhow::Result<u64> {
    let bytes: [u8; 8] = key.try_into().context("a key of the wrong length")?;
    Ok(u64::from_be_bytes(bytes))
}

impl Decisions {
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut options = Options::default();
        options.create_if_missing(true);
        let db = DB::open(&options, dir).with_context(|| format!("opening {}", dir.display()))?;
        Ok(Self { db })
    }

    /// Stores a decision. It is on disk when this returns.
    pub fn put(&self, height: u64, decision: &Decision) -> anyhow::Result<()> {
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.db
            .put_opt(height.to_be_bytes(), borsh::to_vec(decision)?, &options)
            .context("storing a decision")
    }

    pub fn get(&self, height: u64) -> anyhow::Result<Option<Decision>> {
        match self.db.get(height.to_be_bytes())? {
            Some(bytes) => Ok(Some(borsh::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    fn edge(&self, mode: IteratorMode<'_>) -> anyhow::Result<Option<u64>> {
        match self.db.iterator(mode).next() {
            Some(entry) => Ok(Some(height_of(&entry?.0)?)),
            None => Ok(None),
        }
    }

    /// The lowest height held.
    pub fn first(&self) -> anyhow::Result<Option<u64>> {
        self.edge(IteratorMode::Start)
    }

    /// The highest height held.
    pub fn last(&self) -> anyhow::Result<Option<u64>> {
        self.edge(IteratorMode::End)
    }
}
