//! OpenAI-compatible HTTP speech provider (`kind: openai_speech`).

use async_trait::async_trait;
use egopulse_core::config::secret_ref::ResolvedValue;
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{
    MAX_AUDIO_BYTES, ResolvedVoice, SpeechSynthesizer, SynthesisRequest, SynthesizedAudio,
};
use egopulse_core::speech::media::{audio_format_for_bytes, audio_mime_for_extension};
use egopulse_core::util::http::{BoundedReadError, read_response_bounded};
use tokio_util::sync::CancellationToken;

use super::super::process::with_deadline;

/// JSON body keys owned by the provider itself; `options` may not override
/// them.
const CORE_BODY_KEYS: [&str; 4] = ["model", "input", "voice", "response_format"];

/// Synthesizes speech through an OpenAI-compatible `/audio/speech` endpoint.
pub(crate) struct OpenaiSpeechSynthesizer {
    base_url: String,
    model: String,
    api_key: Option<ResolvedValue>,
    response_format: String,
    timeout_secs: u64,
    client: reqwest::Client,
}

impl OpenaiSpeechSynthesizer {
    /// Creates an OpenAI-compatible speech synthesizer.
    pub(crate) fn new(
        base_url: String,
        model: String,
        api_key: Option<ResolvedValue>,
        response_format: String,
        timeout_secs: u64,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            model,
            api_key,
            response_format,
            timeout_secs,
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/audio/speech", self.base_url)
    }

    /// Builds the request JSON body, merging `options` underneath the core
    /// keys so they always win.
    fn request_body(&self, req: &SynthesisRequest) -> serde_json::Value {
        let voice = match &req.voice {
            ResolvedVoice::Preset(name) => name.clone(),
            ResolvedVoice::File(path) => path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let mut body = serde_json::Map::new();
        for (key, value) in &req.options {
            if !CORE_BODY_KEYS.contains(&key.as_str()) {
                body.insert(key.clone(), value.clone());
            }
        }
        body.insert(
            "model".to_string(),
            serde_json::Value::String(self.model.clone()),
        );
        body.insert(
            "input".to_string(),
            serde_json::Value::String(req.text.clone()),
        );
        body.insert("voice".to_string(), serde_json::Value::String(voice));
        body.insert(
            "response_format".to_string(),
            serde_json::Value::String(self.response_format.clone()),
        );
        serde_json::Value::Object(body)
    }
}

#[async_trait]
impl SpeechSynthesizer for OpenaiSpeechSynthesizer {
    async fn synthesize(
        &self,
        req: SynthesisRequest,
        cancel: CancellationToken,
    ) -> Result<SynthesizedAudio, SpeechError> {
        if cancel.is_cancelled() {
            return Err(SpeechError::Cancelled);
        }
        if let ResolvedVoice::File(path) = &req.voice
            && path.file_stem().is_none_or(|stem| stem.is_empty())
        {
            return Err(SpeechError::ProviderFailed(
                "voice file path has no file stem to send as the voice name".to_string(),
            ));
        }
        let body = self.request_body(&req);
        let work = async {
            let mut request = self.client.post(self.endpoint()).json(&body);
            if let Some(api_key) = &self.api_key {
                // The secret is read only while building this header; it is
                // never logged or included in an error.
                request = request.bearer_auth(api_key.value());
            }
            let response = request.send().await.map_err(|error| {
                // Neither variant includes the URL or the underlying error:
                // both may embed credentials or request details.
                if error.is_connect() {
                    SpeechError::ProviderFailed("speech provider connection failed".to_string())
                } else {
                    SpeechError::ProviderFailed("speech provider request failed".to_string())
                }
            })?;
            let status = response.status();
            if !status.is_success() {
                // The body is deliberately not read into the error: an
                // upstream error body may echo the request text.
                return Err(SpeechError::ProviderFailed(format!(
                    "speech provider returned HTTP {status}"
                )));
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|value| {
                    value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                });
            if let Some(content_type) = &content_type
                && (content_type == "application/json" || content_type.starts_with("text/"))
            {
                return Err(SpeechError::ProviderFailed(format!(
                    "speech provider returned a non-audio response ({content_type})"
                )));
            }
            read_response_bounded(response, MAX_AUDIO_BYTES as u64)
                .await
                .map_err(|error| match error {
                    BoundedReadError::TooLarge { .. } => SpeechError::PayloadTooLarge {
                        max_bytes: MAX_AUDIO_BYTES,
                    },
                    BoundedReadError::Transport(_) => SpeechError::ProviderFailed(
                        "speech provider response was interrupted".to_string(),
                    ),
                })
        };
        let bytes = with_deadline(work, &cancel, self.timeout_secs).await?;
        if bytes.is_empty() {
            return Err(SpeechError::ProviderFailed(
                "speech provider returned empty audio".to_string(),
            ));
        }
        if let Some((extension, mime_type)) = audio_format_for_bytes(&bytes) {
            return Ok(SynthesizedAudio {
                bytes,
                mime_type: mime_type.to_string(),
                extension: extension.to_string(),
            });
        }
        let extension = self.response_format.clone();
        let mime_type = audio_mime_for_extension(&extension).ok_or_else(|| {
            SpeechError::ProviderFailed(format!(
                "speech provider response format {extension:?} is not registered"
            ))
        })?;
        Ok(SynthesizedAudio {
            bytes,
            mime_type: mime_type.to_string(),
            extension,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use egopulse_core::config::secret_ref::ResolvedValue;
    use egopulse_core::error::SpeechError;
    use egopulse_core::ports::speech::{ResolvedVoice, SpeechSynthesizer, SynthesisRequest};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::OpenaiSpeechSynthesizer;
    use crate::speech::test_support::wav_bytes;

    fn request(text: &str) -> SynthesisRequest {
        SynthesisRequest {
            text: text.to_string(),
            voice: ResolvedVoice::Preset("alloy".to_string()),
            options: BTreeMap::new(),
            continuation: None,
        }
    }

    fn synthesizer(base_url: String) -> OpenaiSpeechSynthesizer {
        OpenaiSpeechSynthesizer::new(
            base_url,
            "tts-1".to_string(),
            Some(ResolvedValue::Literal("test-secret".to_string())),
            "wav".to_string(),
            10,
        )
    }

    #[tokio::test]
    async fn openai_speech_posts_bearer_and_merged_options() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .and(header("authorization", "Bearer test-secret"))
            .and(body_json(serde_json::json!({
                "model": "tts-1",
                "input": "hello",
                "voice": "alloy",
                "response_format": "wav",
                "speed": 1.25,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(wav_bytes()))
            .mount(&server)
            .await;
        let mut req = request("hello");
        req.options
            .insert("speed".to_string(), serde_json::json!(1.25));
        // Core keys in options must not override the provider's own values.
        req.options
            .insert("model".to_string(), serde_json::json!("forged"));
        req.options
            .insert("input".to_string(), serde_json::json!("forged"));
        let synthesizer = OpenaiSpeechSynthesizer::new(
            format!("{}/v1/", server.uri()),
            "tts-1".to_string(),
            Some(ResolvedValue::Literal("test-secret".to_string())),
            "wav".to_string(),
            10,
        );

        // Act
        let audio = synthesizer
            .synthesize(req, CancellationToken::new())
            .await
            .unwrap();

        // Assert: trailing slash in base_url and bearer header are handled.
        assert_eq!(audio.extension, "wav");
        assert_eq!(audio.mime_type, "audio/wav");
    }

    #[tokio::test]
    async fn openai_speech_restricts_redirect_authorization_to_original_host() {
        // Arrange
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(wav_bytes()))
            .mount(&target)
            .await;
        let redirecting = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/audio/speech", target.uri())),
            )
            .mount(&redirecting)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", redirecting.uri()));

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert: the request succeeded at the target, and wiremock's
        // received-request log shows no Authorization header arrived there.
        assert_eq!(audio.extension, "wav");
        let received = target.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert!(received[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn openai_speech_uses_file_stem_as_voice() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .and(body_json(serde_json::json!({
                "model": "tts-1",
                "input": "hello",
                "voice": "lyre.voice",
                "response_format": "wav",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(wav_bytes()))
            .mount(&server)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", server.uri()));
        let mut req = request("hello");
        req.voice = ResolvedVoice::File(std::path::PathBuf::from("/voices/lyre.voice.gguf"));

        // Act
        let audio = synthesizer
            .synthesize(req, CancellationToken::new())
            .await
            .unwrap();

        // Assert: only the file stem is sent, existence is not required.
        assert_eq!(audio.extension, "wav");
    }

    #[tokio::test]
    async fn openai_speech_http_error_hides_body_and_secret() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(400).set_body_string("bad input: secret echoed hello"),
            )
            .mount(&server)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", server.uri()));

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        let message = error.to_string();
        assert!(message.contains("400"), "{message}");
        assert!(!message.contains("secret echoed"), "{message}");
        assert!(!message.contains("test-secret"), "{message}");
    }

    #[tokio::test]
    async fn openai_speech_rejects_json_content_type() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string("{\"audio\":false}"),
            )
            .mount(&server)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", server.uri()));

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::ProviderFailed(_)), "{error:?}");
    }

    #[tokio::test]
    async fn openai_speech_falls_back_to_response_format_for_m4a() {
        // Arrange: MP4-based audio has no magic signature understood here.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "audio/mp4")
                    .set_body_bytes(b"\x00\x00\x00\x18ftypM4A "),
            )
            .mount(&server)
            .await;
        let synthesizer = OpenaiSpeechSynthesizer::new(
            format!("{}/v1", server.uri()),
            "tts-1".to_string(),
            None,
            "m4a".to_string(),
            10,
        );

        // Act
        let audio = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap();

        // Assert
        assert_eq!(audio.extension, "m4a");
        assert_eq!(audio.mime_type, "audio/mp4");
    }

    #[tokio::test]
    async fn openai_speech_rejects_oversized_response() {
        // Arrange: announce a body larger than the limit in chunks.
        let server = MockServer::start().await;
        let oversized = vec![0u8; egopulse_core::ports::speech::MAX_AUDIO_BYTES + 1];
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(oversized))
            .mount(&server)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", server.uri()));

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        assert!(
            matches!(error, SpeechError::PayloadTooLarge { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn openai_speech_connection_failure_hides_url_and_secret() {
        // Arrange: reserve then release a loopback port so connects refuse.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let synthesizer = synthesizer(format!("http://{addr}/v1"));

        // Act
        let error = synthesizer
            .synthesize(request("hello"), CancellationToken::new())
            .await
            .unwrap_err();

        // Assert
        let message = error.to_string();
        assert!(message.contains("connection failed"), "{message}");
        assert!(!message.contains("test-secret"), "{message}");
        assert!(!message.contains(&addr.to_string()), "{message}");
    }

    #[tokio::test]
    async fn openai_speech_honours_cancellation() {
        // Arrange: the handler delays so the request is in flight.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_secs(5))
                    .set_body_bytes(wav_bytes()),
            )
            .mount(&server)
            .await;
        let synthesizer = synthesizer(format!("{}/v1", server.uri()));
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task =
            tokio::spawn(
                async move { synthesizer.synthesize(request("hello"), task_cancel).await },
            );

        // Act: cancel only once the server has the request.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let received = server.received_requests().await.unwrap_or_default();
            if !received.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "server never received the request"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        cancel.cancel();
        let error = task.await.unwrap().unwrap_err();

        // Assert
        assert!(matches!(error, SpeechError::Cancelled), "{error:?}");
    }
}
