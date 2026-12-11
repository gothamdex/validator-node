//! Time of a micro-batch or a round (architecture, "Thời gian của lô").
//!
//! The engine never reads a clock. The time it uses is proposed in decided
//! data, and is held to the two outside clocks a proposer cannot move: the
//! latest Ethereum block the round names and the publish time of the oracle
//! prices it carries. It also never goes back.

/// How far the time may be from the outside clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeBounds {
    /// Milliseconds the time may be behind the later of the two clocks.
    pub behind_ms: u64,
    /// Milliseconds the time may be ahead of it.
    pub ahead_ms: u64,
}

/// The time the engine uses, given the proposed one.
///
/// `l1_ms` and `oracle_ms` are zero when the round names no block or carries
/// no price; with neither, only the rule of never going back applies.
pub fn clamp(
    proposed_ms: u64,
    previous_ms: u64,
    l1_ms: u64,
    oracle_ms: u64,
    bounds: TimeBounds,
) -> u64 {
    let anchor = l1_ms.max(oracle_ms);
    let held = if anchor == 0 {
        proposed_ms
    } else {
        let low = anchor.saturating_sub(bounds.behind_ms);
        let high = anchor.saturating_add(bounds.ahead_ms);
        proposed_ms.clamp(low, high)
    };
    held.max(previous_ms.saturating_add(1))
}
