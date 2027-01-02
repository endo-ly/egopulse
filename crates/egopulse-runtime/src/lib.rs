//! EgoPulse execution runtime.
//!
//! Owns agent turns, LLM access, scheduling, memory processing, and tools.

pub mod agent_loop;
pub mod backup_scheduler;
pub mod llm;
pub mod local_api;
mod lru;
mod process_io;
pub mod pulse;
pub mod slash_commands;
pub mod sleep;
pub mod speech;
pub mod tools;
pub mod turn;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
