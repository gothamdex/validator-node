//! expect: clippy::disallowed_methods

pub fn elapsed_is_zero() -> bool {
    std::time::Instant::now().elapsed().is_zero()
}
