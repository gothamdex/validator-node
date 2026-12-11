//! Shared types for the GothamDEX validator node.
//!
//! This crate is the single source of truth for every format that Rust,
//! Solidity and TypeScript must agree on (EIP-712 messages, batch headers,
//! Merkle leaves). Each such format ships with JSON test vectors.

#![no_std]

extern crate alloc;

pub mod auth;
pub mod batch;
pub mod eip712;
pub mod header;

/// Version of the wire and state formats defined in this crate.
pub const FORMAT_VERSION: u32 = 0;
