//! expect: clippy::allow_attributes_without_reason

#[allow(clippy::arithmetic_side_effects)]
pub fn add(a: u64, b: u64) -> u64 {
    a + b
}
