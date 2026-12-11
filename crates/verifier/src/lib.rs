//! Replaying the exchange from the data of its batches.
//!
//! [`core`] is the state machine of the exchange as one process runs it,
//! [`genesis`] the file a network starts from, and [`batch`] the record of
//! a sealed batch. A validator node drives the same three with the steps it
//! makes itself.
//!
//! [`check`] replays one batch and compares the result with the header L1
//! holds; [`source`] reads the data of a batch from a node that serves it,
//! and [`chain`] reads L1 and sends it a proof. The `verifier` binary puts
//! them together. It listens on no port and holds no consensus code.

pub mod batch;
pub mod chain;
pub mod check;
pub mod core;
pub mod genesis;
pub mod key;
pub mod source;
