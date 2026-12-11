//! expect: clippy::disallowed_methods

pub fn is_after_epoch() -> bool {
    std::time::SystemTime::now() > std::time::UNIX_EPOCH
}
