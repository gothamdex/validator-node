//! Deterministic state transition function (STF).
//!
//! The engine must produce bit-identical results on every machine and inside
//! a zkVM: no floating point, no iteration over hash maps, checked arithmetic
//! only, and time taken from batch data only.

#![no_std]

extern crate alloc;

pub mod account;
pub mod book;
pub mod evidence;
pub mod fault;
pub mod flow;
pub mod margin;
pub mod market;
pub mod merkle;
pub mod num;
pub mod perp;
pub mod settlement;
pub mod shard;
pub mod spot;
pub mod time;

pub use gothamdex_types::FORMAT_VERSION;
