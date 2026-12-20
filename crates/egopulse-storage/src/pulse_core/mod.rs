//! Pulse core: definition parsing, due policy, and message identifiers.

/// Embedded Pulse core contract shared with the runtime capsule builder.
pub const PULSE_CORE_CONTRACT: &str = include_str!("pulse_core_contract.md");

pub mod definition;
pub mod message_id;
pub mod next_due;
