//! Each module breaks exactly one determinism rule. `determinism/check.py`
//! runs Clippy on this crate and fails unless every module is rejected by the
//! lint named on its first line.

pub mod allow_without_reason;
pub mod as_cast;
pub mod env_var;
pub mod expect;
pub mod float_arithmetic;
pub mod float_literal;
pub mod float_type;
pub mod hash_iteration;
pub mod hash_map;
pub mod hash_set;
pub mod indexing;
pub mod instant;
pub mod panic;
pub mod system_time;
pub mod unchecked_add;
pub mod unchecked_div;
pub mod unwrap;
