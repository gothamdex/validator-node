//! expect: clippy::disallowed_types

use std::collections::HashMap;

pub fn empty() -> HashMap<u32, u32> {
    HashMap::new()
}
