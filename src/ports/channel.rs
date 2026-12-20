//! チャネルアダプターと配送に必要な port 定義。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::attachment::AttachmentInfo;

/// Keeps a channel-specific turn activity indicator alive until dropped.
pub(crate) trait TurnActivity: Send {}

struct NoopTurnActivity;

impl TurnActivity for NoopTurnActivity {}

/// A workspace-validated attachment whose bytes are fixed before channel delivery.
pub(crate) struct PreparedAttachment {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl PreparedAttachment {
    /// Creates an attachment from its validated path and already-read bytes.
    pub(crate) fn new(path: PathBuf, bytes: Vec<u8>) -> Self {
        Self { path, bytes }
    }

    /// Returns the canonical path used to prepare the attachment.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the stable attachment bytes.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Displays tool execution progress for a single turn.
///
/// A channel that supports progress indicators (Discord, Telegram) returns an
/// `Arc<dyn ToolProgressSink>` from [`ChannelAdapter::tool_progress_sink`]. The
/// coordinator clones this `Arc` and hands it to a `tokio::spawn`-ed task, so
/// the sink must be `Send + Sync + 'static`.
#[async_trait]
pub(crate) trait ToolProgressSink: Send + Sync {
    /// Posts the initial progress message and returns a handle for later edits.
    ///
    /// `external_chat_id` identifies the target chat (e.g. `discord:123:agent:lyre`)
    /// and `body` is the initial cumulative log text.
    ///
    /// # Errors
    ///
    /// Returns `Err` with a human-readable message if the channel rejects the post.
    async fn begin(
        &self,
        external_chat_id: &str,
        body: &str,
    ) -> Result<Box<dyn ToolProgressHandle>, String>;
}

/// Handle returned by [`ToolProgressSink::begin`], used to edit and close the
/// posted progress message.
#[async_trait]
pub(crate) trait ToolProgressHandle: Send {
    /// Replaces the progress body by editing the posted message.
    ///
    /// Implementations truncate over-length bodies to the channel limit.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the edit API call fails.
    async fn update(&mut self, body: &str) -> Result<(), String>;

    /// Closes the progress display. The message is left in place as a log.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the channel rejects the final edit.
    async fn close(self: Box<Self>) -> Result<(), String>;
}

/// Narrow channel lookup capability used by domain services that need to
/// address channels without depending on the concrete channel registry.
pub(crate) trait ChannelDirectory: Send + Sync {
    /// Returns the adapter registered under `name`, if any.
    fn get(&self, name: &str) -> Option<Arc<dyn ChannelAdapter>>;

    /// Returns the names of the active channel adapters.
    fn names(&self) -> Vec<String>;
}

/// Trait that each channel (Web, Discord, Telegram) implements for outbound message delivery.
#[async_trait]
pub(crate) trait ChannelAdapter: Send + Sync {
    fn name(&self) -> &str;
    /// Starts a channel-specific activity indicator for a running turn.
    async fn begin_turn_activity(
        &self,
        external_chat_id: &str,
    ) -> Result<Box<dyn TurnActivity>, String> {
        let _ = external_chat_id;
        Ok(Box::new(NoopTurnActivity))
    }

    async fn send_text(&self, external_chat_id: &str, text: &str) -> Result<(), String>;

    /// Returns the channel's tool-progress sink, if supported.
    ///
    /// The default returns `None`, leaving Voice / CLI / TUI / Web unaffected.
    /// Discord and Telegram override this to return their edit-based sink.
    fn tool_progress_sink(&self) -> Option<Arc<dyn ToolProgressSink>> {
        None
    }

    /// Sends a prepared file attachment to the specified chat.
    ///
    /// When provided, `text` is delivered alongside the attachment. Discord
    /// forwards up to 2000 Unicode scalar values without truncation and
    /// rejects longer text. Telegram truncates at 1024 UTF-8 bytes on a
    /// character boundary and discards the remainder.
    ///
    /// Returns the stored attachment metadata when the channel makes the file
    /// available to a client that renders it later (currently Web only).
    ///
    /// Returns an error if the channel does not support file attachments.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the channel lacks attachment support, the channel's
    /// text contract rejects the request, or the upstream API rejects it.
    async fn send_attachment(
        &self,
        external_chat_id: &str,
        text: Option<&str>,
        attachment: &PreparedAttachment,
    ) -> Result<Option<AttachmentInfo>, String> {
        let _ = (external_chat_id, text, attachment);
        Err("file attachments not supported on this channel".to_string())
    }
}
