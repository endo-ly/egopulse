//! Speech synthesis provider implementations.
//!
//! One provider is built per configured `TtsProviderConfig`; the factory
//! [`build_synthesizer`] is the only construction entry point used by the
//! speech service.

pub(crate) mod command;
pub(crate) mod openai_speech;
pub(crate) mod worker;

use std::sync::Arc;

use egopulse_core::config::TtsProviderConfig;
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{ResolvedVoice, SpeechSynthesizer};

/// Builds the synthesizer for one provider configuration.
pub(crate) fn build_synthesizer(config: &TtsProviderConfig) -> Arc<dyn SpeechSynthesizer> {
    match config {
        TtsProviderConfig::Command {
            command,
            timeout_secs,
            ..
        } => Arc::new(command::CommandSynthesizer::new(
            command.clone(),
            *timeout_secs,
        )),
        TtsProviderConfig::Worker {
            command,
            idle_timeout_secs,
            timeout_secs,
            ..
        } => Arc::new(worker::WorkerSynthesizer::new(
            command.clone(),
            *idle_timeout_secs,
            *timeout_secs,
        )),
        TtsProviderConfig::OpenaiSpeech {
            base_url,
            model,
            api_key,
            response_format,
            timeout_secs,
            ..
        } => Arc::new(openai_speech::OpenaiSpeechSynthesizer::new(
            base_url.clone(),
            model.clone(),
            api_key.clone(),
            response_format.clone(),
            *timeout_secs,
        )),
    }
}

/// Stringifies `voice` for providers taking a voice argument.
///
/// A file-backed voice must exist; a preset has no file and passes through.
pub(super) fn voice_argument(voice: &ResolvedVoice) -> Result<String, SpeechError> {
    match voice {
        ResolvedVoice::File(path) => {
            if path.is_file() {
                Ok(path.display().to_string())
            } else {
                Err(SpeechError::VoiceFileNotFound { path: path.clone() })
            }
        }
        ResolvedVoice::Preset(name) => Ok(name.clone()),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// Writes a script file for invocation through its interpreter.
    pub(crate) fn write_script(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    /// Polls (bounded) until `path` exists.
    pub(crate) async fn wait_for_file(path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Polls (bounded) until the PID recorded in `pid_file` no longer exists.
    pub(crate) async fn assert_pid_gone(pid_file: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let recorded = std::fs::read_to_string(pid_file)
                .unwrap_or_default()
                .trim()
                .to_string();
            if !recorded.is_empty() {
                let pid: i32 = recorded.parse().unwrap();
                // SAFETY: signal 0 only probes existence of this PID.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    return;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "process recorded in {} still exists",
                pid_file.display()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
