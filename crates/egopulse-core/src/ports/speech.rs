//! Speech synthesis port and its shared request/result types.

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::error::SpeechError;

/// Maximum synthesized audio size accepted from any provider (50 MiB).
pub const MAX_AUDIO_BYTES: usize = crate::attachment::MAX_ATTACHMENT_BYTES;

/// A voice selected for one agent: a model file or a provider preset name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedVoice {
    /// Absolute path to the agent voice model file.
    File(PathBuf),
    /// Provider preset name.
    Preset(String),
}

/// The chunk synthesized immediately before this one, offered to providers
/// that can continue it instead of starting fresh.
#[derive(Debug, Clone)]
pub struct ContinuationContext {
    /// Normalized text of the previous chunk.
    pub text: String,
    /// Audio synthesized for the previous chunk.
    pub audio: SynthesizedAudio,
}

/// One chunk of text to synthesize with a resolved voice.
#[derive(Debug, Clone)]
pub struct SynthesisRequest {
    /// Normalized chunk text.
    pub text: String,
    /// Voice to synthesize with.
    pub voice: ResolvedVoice,
    /// Provider-specific opaque options.
    pub options: BTreeMap<String, serde_json::Value>,
    /// Previous chunk to continue from, when the caller chained one.
    pub continuation: Option<ContinuationContext>,
}

/// Audio produced by a speech provider.
#[derive(Debug, Clone)]
pub struct SynthesizedAudio {
    /// Encoded audio bytes.
    pub bytes: Vec<u8>,
    /// MIME type of `bytes`.
    pub mime_type: String,
    /// File extension matching `mime_type`, without a leading dot.
    pub extension: String,
}

/// Engine-independent text-to-speech synthesis.
#[async_trait]
pub trait SpeechSynthesizer: Send + Sync {
    /// Synthesizes one chunk of text.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError`] when synthesis is cancelled, times out, or the
    /// provider fails to produce audio.
    async fn synthesize(
        &self,
        req: SynthesisRequest,
        cancel: CancellationToken,
    ) -> Result<SynthesizedAudio, SpeechError>;

    /// Whether this provider can use [`SynthesisRequest::continuation`]
    /// to continue the previous chunk instead of starting fresh.
    fn supports_continuation(&self) -> bool {
        false
    }

    /// Releases provider resources such as worker processes.
    async fn shutdown(&self) {}
}
