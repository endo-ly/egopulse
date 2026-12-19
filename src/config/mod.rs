pub(crate) mod codex_auth;
pub(crate) mod loader;
pub(crate) mod manager;
mod model_catalog;
pub(crate) mod model_metadata;
pub(crate) mod persist;
pub(crate) mod provider;
pub(crate) mod resolve;
pub(crate) mod secret_ref;
pub(crate) mod secrets;
pub(crate) mod types;
pub(crate) mod web_fetch;

pub(crate) use loader::is_valid_base_url;
pub(crate) use loader::resolve_state_root;
pub(crate) use manager::ConfigManager;
pub(crate) use model_metadata::{ModelMetadata, ModelValueSource};
pub use resolve::default_config_path;
pub(crate) use resolve::default_state_root;
pub use types::*;

#[cfg(test)]
mod tests;
