//! Local IPC between the shared runtime and local channel clients.

pub mod client;
pub mod protocol;
pub mod server;
pub mod service;

use std::path::{Path, PathBuf};

use egopulse_core::error::ConfigError;

pub use client::LocalRuntimeClient;

/// Stable protocol version used by the runtime and its local clients.
pub(crate) const PROTOCOL_VERSION: u32 = 1;
const SOCKET_FILE_NAME: &str = "egopulse.sock";

/// Returns the local runtime socket path for a state root.
pub fn socket_path(state_root: &Path) -> PathBuf {
    state_root.join("runtime").join(SOCKET_FILE_NAME)
}

/// Resolves the local runtime socket without loading provider or secret configuration.
pub fn resolve_socket_path(config_path: Option<&Path>) -> Result<PathBuf, ConfigError> {
    let state_root = egopulse_core::config::resolve_state_root(config_path)?;
    Ok(socket_path(&state_root))
}
