//! Deterministic cache keys for synthesized speech chunks.

use egopulse_core::config::TtsProviderConfig;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Hashes `bytes` as lowercase hex SHA-256.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

/// Fingerprints the provider definition parts that change the synthesized
/// output. Credentials and timeouts are excluded: neither alters the audio,
/// so rotating a key must not invalidate the cache.
///
/// `serde_json` is built without `preserve_order`, so `Value` objects are
/// key-sorted map entries and `to_string()` is already canonical.
pub(crate) fn provider_fingerprint(config: &TtsProviderConfig) -> String {
    let value = match config {
        TtsProviderConfig::Command { command, .. } => serde_json::json!({
            "command": command,
            "kind": "command",
        }),
        TtsProviderConfig::Worker { command, .. } => serde_json::json!({
            "command": command,
            "kind": "worker",
        }),
        TtsProviderConfig::OpenaiSpeech {
            base_url,
            model,
            response_format,
            ..
        } => serde_json::json!({
            "base_url": base_url,
            "kind": "openai_speech",
            "model": model,
            "response_format": response_format,
        }),
    };
    sha256_hex(value.to_string().as_bytes())
}

/// Computes the cache key for one chunk from the provider, the voice, the
/// chunk text, the provider options that reach the synthesizer, and the
/// previous chunk's key when the chunk continues it. Chaining the previous
/// key keeps a continued chunk's identity tied to the chunk it continues.
pub(crate) fn cache_key(
    provider_id: &str,
    provider_fingerprint: &str,
    voice_fingerprint: &str,
    chunk_text: &str,
    options: &Value,
    continuation_key: Option<&str>,
) -> String {
    let mut material = Vec::new();
    material.extend_from_slice(b"speech-tts-v1\0");
    material.extend_from_slice(provider_id.as_bytes());
    material.push(0);
    material.extend_from_slice(provider_fingerprint.as_bytes());
    material.push(0);
    material.extend_from_slice(voice_fingerprint.as_bytes());
    material.push(0);
    material.extend_from_slice(chunk_text.as_bytes());
    material.push(0);
    material.extend_from_slice(options.to_string().as_bytes());
    material.push(0);
    material.extend_from_slice(continuation_key.unwrap_or_default().as_bytes());
    sha256_hex(&material)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn provider_fingerprint_ignores_credentials_and_timeouts() {
        // Arrange
        let first = TtsProviderConfig::OpenaiSpeech {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "tts-1".to_string(),
            api_key: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                "first-key".to_string(),
            )),
            response_format: "wav".to_string(),
            timeout_secs: 60,
            options: BTreeMap::new(),
        };
        let rotated = TtsProviderConfig::OpenaiSpeech {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "tts-1".to_string(),
            api_key: Some(egopulse_core::config::secret_ref::ResolvedValue::Literal(
                "rotated-key".to_string(),
            )),
            response_format: "wav".to_string(),
            timeout_secs: 120,
            options: BTreeMap::new(),
        };

        // Act & Assert
        assert_eq!(
            provider_fingerprint(&first),
            provider_fingerprint(&rotated),
            "credential rotation and timeout changes must keep the fingerprint"
        );
    }

    #[test]
    fn cache_key_changes_with_every_input() {
        // Arrange
        let no_options = serde_json::json!({});
        let base = cache_key("p", "definition", "voice", "text", &no_options, None);

        // Act
        let variants = [
            cache_key("other", "definition", "voice", "text", &no_options, None),
            cache_key("p", "other", "voice", "text", &no_options, None),
            cache_key("p", "definition", "other", "text", &no_options, None),
            cache_key("p", "definition", "voice", "other", &no_options, None),
            cache_key(
                "p",
                "definition",
                "voice",
                "text",
                &serde_json::json!({"seed": 1}),
                None,
            ),
            cache_key(
                "p",
                "definition",
                "voice",
                "text",
                &no_options,
                Some("previous-chunk-key"),
            ),
        ];

        // Assert
        for (index, variant) in variants.iter().enumerate() {
            assert_ne!(variant, &base, "input {index} is not part of the key");
        }
    }
}
