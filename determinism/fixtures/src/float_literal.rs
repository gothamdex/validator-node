//! expect: clippy::default_numeric_fallback

pub fn is_big(x: u64) -> bool {
    let threshold = 1.5;
    u64::try_from(1_u8).is_ok_and(|one| x > one) && threshold > 1.0
}
