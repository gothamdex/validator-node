//! Errors that are not a user's: the engine found its own state or its
//! arithmetic outside what the rules allow. A node that meets one stops and
//! does not sign.

use crate::num::Overflow;

/// Why the engine cannot go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A result left the range of its type.
    Overflow,
    /// The state contradicts itself; the text names the place.
    Corrupt(&'static str),
    /// Input that the consensus rules must have kept out; the text names it.
    Input(&'static str),
}

impl From<Overflow> for Fault {
    fn from(_: Overflow) -> Self {
        Self::Overflow
    }
}

impl core::fmt::Display for Fault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Overflow => write!(f, "arithmetic overflow"),
            Self::Corrupt(what) => write!(f, "state contradicts itself: {what}"),
            Self::Input(what) => write!(f, "input breaks a consensus rule: {what}"),
        }
    }
}

impl core::error::Error for Fault {}
