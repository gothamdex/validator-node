//! expect: clippy::as_conversions

pub fn narrow(a: u64) -> u32 {
    a as u32
}
