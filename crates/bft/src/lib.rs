//! The committee's consensus instances.
//!
//! Consensus itself is Malachite (decision 0001); nothing of the protocol
//! is written here. This crate gives Malachite the exchange's types, keys
//! and peers, and the part every instance shares on the application side.
//! What a shard or the settlement decides, and what follows from it, is in
//! the node.

pub mod codec;
pub mod committee;
pub mod context;
pub mod driver;
pub mod instance;
pub mod signing;
pub mod store;
pub mod types;

pub use malachitebft_app_channel::app::types::core::LinearTimeouts;
pub use malachitebft_signing_ed25519::{PrivateKey, PublicKey};
