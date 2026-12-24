//! EgoPulse core domain types, contracts, configuration, and shared ports.

pub mod assets;
pub mod attachment;
pub mod builtin_skills;
pub mod config;
pub mod conversation;
pub mod error;
pub mod messages;
pub mod observability;
pub mod ports;
pub mod skills;
pub mod speech;
pub mod turn_contract;
pub mod util;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
