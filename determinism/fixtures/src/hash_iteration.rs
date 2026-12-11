//! expect: clippy::iter_over_hash_type

pub fn sum<S: core::hash::BuildHasher>(m: &std::collections::HashMap<u32, u32, S>) -> u32 {
    let mut total = 0_u32;
    for v in m.values() {
        total = total.wrapping_add(*v);
    }
    total
}
