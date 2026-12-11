//! expect: clippy::arithmetic_side_effects

pub fn div(a: u64, b: u64) -> u64 {
    a / b
}
