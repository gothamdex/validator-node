//! The two stores the pluggable trees are measured on: a hash map, which shows
//! the cost of the tree alone, and RocksDB with a synced write per commit, which
//! is what a validator would run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rocksdb::{ColumnFamilyDescriptor, DB, Options, WriteBatch, WriteOptions};

pub const NODES: usize = 0;
pub const VALUES: usize = 1;
const FAMILIES: [&str; 2] = ["nodes", "values"];

pub struct Write {
    pub family: usize,
    pub key: Vec<u8>,
    /// `None` deletes the key.
    pub value: Option<Vec<u8>>,
}

pub trait Kv {
    fn get(&self, family: usize, key: &[u8]) -> Option<Vec<u8>>;
    /// Applies all writes atomically.
    fn write(&mut self, writes: Vec<Write>);
    fn stored_bytes(&mut self) -> u64;
}

#[derive(Default)]
pub struct MemKv {
    families: [HashMap<Vec<u8>, Vec<u8>>; 2],
}

impl Kv for MemKv {
    fn get(&self, family: usize, key: &[u8]) -> Option<Vec<u8>> {
        self.families[family].get(key).cloned()
    }

    fn write(&mut self, writes: Vec<Write>) {
        for write in writes {
            match write.value {
                Some(value) => self.families[write.family].insert(write.key, value),
                None => self.families[write.family].remove(&write.key),
            };
        }
    }

    fn stored_bytes(&mut self) -> u64 {
        self.families
            .iter()
            .flat_map(|family| family.iter())
            .map(|(key, value)| (key.len() + value.len()) as u64)
            .sum()
    }
}

pub struct RocksKv {
    db: DB,
    path: PathBuf,
}

impl RocksKv {
    pub fn open(path: &Path) -> Self {
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        // Bloom filters and a 256 MiB block cache, the same cache budget nomt
        // gets by default.
        options.optimize_for_point_lookup(256);
        let families = FAMILIES
            .iter()
            .map(|name| ColumnFamilyDescriptor::new(*name, options.clone()));
        let db = DB::open_cf_descriptors(&options, path, families).expect("open rocksdb");
        Self {
            db,
            path: path.to_path_buf(),
        }
    }
}

impl Kv for RocksKv {
    fn get(&self, family: usize, key: &[u8]) -> Option<Vec<u8>> {
        let handle = self.db.cf_handle(FAMILIES[family]).expect("column family");
        self.db.get_cf(handle, key).expect("rocksdb get")
    }

    fn write(&mut self, writes: Vec<Write>) {
        let mut batch = WriteBatch::default();
        for write in writes {
            let handle = self
                .db
                .cf_handle(FAMILIES[write.family])
                .expect("column family");
            match write.value {
                Some(value) => batch.put_cf(handle, write.key, value),
                None => batch.delete_cf(handle, write.key),
            }
        }
        // A checkpoint must survive a crash, so the log is synced on every commit.
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.db.write_opt(batch, &options).expect("rocksdb write");
    }

    fn stored_bytes(&mut self) -> u64 {
        for name in FAMILIES {
            let handle = self.db.cf_handle(name).expect("column family");
            self.db.flush_cf(handle).expect("rocksdb flush");
            self.db
                .compact_range_cf(handle, None::<&[u8]>, None::<&[u8]>);
        }
        crate::common::dir_bytes(&self.path)
    }
}
