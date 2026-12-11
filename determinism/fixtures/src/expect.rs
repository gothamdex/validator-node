//! expect: clippy::expect_used

pub fn first(v: &[u8]) -> u8 {
    *v.first().expect("not empty")
}
