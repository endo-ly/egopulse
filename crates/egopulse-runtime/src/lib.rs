//! EgoPulse execution runtime.
//!
//! Owns agent turns, LLM access, scheduling, memory processing, and the shared
//! domain/storage/tool modules that are extracted into dedicated crates in
//! later steps.

pub mod agent_loop;
pub mod assets;
pub mod attachment;
pub mod backup_scheduler;
pub mod builtin_skills;
pub mod config;
pub mod conversation;
pub mod error;
pub mod llm;
pub mod local_api;
pub mod memory;
pub mod observability;
pub mod ports;
pub mod pulse_core;
pub mod pulse_runtime;
pub mod recall;
pub mod skills;
pub mod slash_commands;
pub mod sleep;
pub mod storage;
pub mod tools;
pub mod turn;
pub mod turn_contract;
pub mod util;

#[cfg(any(test, feature = "test-support"))]
pub mod test_util;
