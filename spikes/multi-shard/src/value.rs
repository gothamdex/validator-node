//! What a decided value means.
//!
//! Malachite's test application decides on a number and sends it as its prime
//! factors, so the spike packs what it needs into 32 bits. The top bit is
//! always set: the value is never zero and factoring it stays cheap.
//!
//! In the real node these are the micro-batch (the orders themselves) and the
//! list of `FillCert`s a round settles; here the orders are derived from the
//! shard, the height and a count, so a few bits are enough.

const TOP: u64 = 1 << 31;

/// A shard micro-batch: `orders` orders in each market of the shard, and the
/// probes in the bit mask `probes`. `take` marks the micro-batch from which a
/// new shard carries the markets moved to it.
pub fn batch(orders: u32, take: bool, probes: u8) -> u64 {
    assert!(orders < 1 << 10);
    TOP | orders as u64 | (take as u64) << 10 | (probes as u64) << 11
}

pub fn batch_orders(value: u64) -> u32 {
    (value & 0x3ff) as u32
}

pub fn batch_takes(value: u64) -> bool {
    value & (1 << 10) != 0
}

pub fn batch_probes(value: u64) -> u8 {
    ((value >> 11) & 0xff) as u8
}

/// A settlement round. One more micro-batch is settled for each shard in the
/// bit mask `settle`. `second` is a bit mask too: the suspended shards that
/// get grants again or, with reservations, the shards whose next micro-batch
/// the round reserves for. `command` (0 for none) changes the table.
pub fn round(settle: u8, second: u8, command: u8) -> u64 {
    assert!(settle < 1 << 4 && second < 1 << 4 && command < 1 << 7);
    TOP | settle as u64 | (second as u64) << 4 | (command as u64) << 8
}

pub fn round_settle(value: u64) -> u8 {
    (value & 0xf) as u8
}

pub fn round_second(value: u64) -> u8 {
    ((value >> 4) & 0xf) as u8
}

pub fn round_command(value: u64) -> u8 {
    ((value >> 8) & 0x7f) as u8
}
