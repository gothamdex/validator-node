//! expect: clippy::panic

pub fn check(ok: bool) {
    if !ok {
        panic!("invariant broken");
    }
}
