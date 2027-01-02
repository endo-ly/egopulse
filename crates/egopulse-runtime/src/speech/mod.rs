//! Speech synthesis: provider implementations and the shared service.

mod cache_key;
mod plan;
mod process;
mod providers;
mod service;
#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use process::{STDERR_TAIL_BYTES, read_stderr_tail};
pub use service::{SpeechPlan, SpeechPlanChunk, SpeechService};
