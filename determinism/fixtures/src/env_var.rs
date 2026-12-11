//! expect: clippy::disallowed_methods

pub fn has_home() -> bool {
    std::env::var("HOME").is_ok()
}
