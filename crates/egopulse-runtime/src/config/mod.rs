pub(crate) mod codex_auth;
pub mod loader;
pub mod manager;
mod model_catalog;
pub(crate) mod model_metadata;
pub(crate) mod persist;
pub mod resolve;
pub mod secret_ref;
pub(crate) mod secrets;
pub mod types;
pub mod web_fetch;

pub use loader::is_valid_base_url;
pub(crate) use loader::resolve_state_root;
pub use manager::ConfigManager;
pub use model_metadata::{ModelMetadata, ModelValueSource};
pub use resolve::default_config_path;
pub use resolve::default_state_root;
pub use types::*;

#[cfg(test)]
mod tests;
