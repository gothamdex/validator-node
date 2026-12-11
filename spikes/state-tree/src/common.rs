//! Workload, timing and the interface every candidate tree is measured through.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use sha3::{Digest, Keccak256};

pub type Hash = [u8; 32];

/// Size of the stand-in account leaf. The real layout is M1-ENG-02; this only
/// needs to be about the right size, and it fits one keccak block.
pub const VALUE_LEN: usize = 128;

pub fn keccak(data: &[u8]) -> Hash {
    Keccak256::digest(data).into()
}

/// The tree key of account `i`: keccak of its 20-byte address, so keys are
/// spread evenly, which is what `jmt` and `nomt` expect.
pub fn key(i: u64) -> Hash {
    let mut preimage = b"gothamdex spike account ".to_vec();
    preimage.extend_from_slice(&i.to_be_bytes());
    let address = &keccak(&preimage)[12..];
    keccak(address)
}

/// The leaf of account `i` after `revision` updates.
pub fn value(i: u64, revision: u32) -> Vec<u8> {
    let mut rng = Rng(i
        .wrapping_mul(0x1_0000_0001)
        .wrapping_add(u64::from(revision)));
    let mut out = Vec::with_capacity(VALUE_LEN);
    while out.len() < VALUE_LEN {
        out.extend_from_slice(&rng.next().to_be_bytes());
    }
    out
}

/// SplitMix64. Only picks which accounts a benchmark round touches.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A proof reduced to what a contract needs besides the account itself: one
/// 32-byte sibling per level, lowest level first.
pub struct EvmProof {
    pub siblings: Vec<Hash>,
}

pub trait Candidate {
    type Proof;

    /// Writes a batch and returns the new root. Durable when the store is on disk.
    fn commit(&mut self, batch: Vec<(Hash, Vec<u8>)>) -> Hash;

    fn prove(&self, key: Hash) -> Self::Proof;

    /// Bytes of the proof in the library's own encoding.
    fn proof_len(proof: &Self::Proof) -> usize;

    /// Checks a proof with the hasher `D`, so a counting hasher can be swapped in.
    fn verify<D: Digest32>(root: Hash, key: Hash, value: &[u8], proof: &Self::Proof) -> bool;

    /// The proof as a contract would take it, where the format allows that.
    fn evm_proof(proof: &Self::Proof) -> Option<EvmProof>;

    /// Bytes of one proof covering all `keys`, where the library has one.
    fn multi_proof_len(&self, keys: &[Hash]) -> Option<usize>;

    /// Bytes the store holds, after any compaction.
    fn stored_bytes(&mut self) -> u64;
}

/// Any 32-byte digest from the RustCrypto family.
pub trait Digest32:
    Digest<OutputSize = digest::typenum::U32> + Default + Send + Sync + 'static
{
}

impl<T> Digest32 for T where
    T: Digest<OutputSize = digest::typenum::U32> + Default + Send + Sync + 'static
{
}

static HASH_CALLS: AtomicU64 = AtomicU64::new(0);

/// Keccak-256 that counts how many digests were finished.
#[derive(Default, Clone)]
pub struct CountingKeccak(Keccak256);

impl CountingKeccak {
    pub fn take_count() -> u64 {
        HASH_CALLS.swap(0, Ordering::Relaxed)
    }
}

impl digest::Update for CountingKeccak {
    fn update(&mut self, data: &[u8]) {
        digest::Update::update(&mut self.0, data);
    }
}

impl digest::OutputSizeUser for CountingKeccak {
    type OutputSize = digest::typenum::U32;
}

impl digest::FixedOutput for CountingKeccak {
    fn finalize_into(self, out: &mut digest::Output<Self>) {
        HASH_CALLS.fetch_add(1, Ordering::Relaxed);
        digest::FixedOutput::finalize_into(self.0, out);
    }
}

impl digest::HashMarker for CountingKeccak {}

/// Peak resident memory of this process, in MiB.
pub fn peak_rss_mib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map_or(0, |kb| kb / 1024)
}

/// Disk blocks actually allocated at or under `path`, in bytes.
pub fn dir_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(path) else {
        return std::fs::metadata(path).map_or(0, |meta| meta.blocks() * 512);
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_bytes(&entry.path()),
            Ok(meta) => meta.blocks() * 512,
            Err(_) => 0,
        })
        .sum()
}
