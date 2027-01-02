pub mod codex_auth;
pub mod loader;
pub mod manager;
mod model_catalog;
pub(crate) mod model_metadata;
pub mod persist;
pub mod resolve;
pub mod secret_ref;
pub mod secrets;
mod source;
pub mod types;
pub mod web_fetch;

pub use loader::SafePathId;
pub use loader::is_safe_path_identifier;
pub use loader::is_valid_base_url;
pub use loader::resolve_state_root;
pub use manager::ConfigManager;
pub use model_metadata::{ModelMetadata, ModelValueSource};
pub use resolve::DEFAULT_MAX_HISTORY_MESSAGES;
pub use resolve::default_config_path;
pub use resolve::default_state_root;
pub use types::*;

/// Upper bound on one configuration source file (YAML, `.env`, MCP JSON,
/// `PULSE.yaml`) read into memory.
pub const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(test)]
mod tests;
