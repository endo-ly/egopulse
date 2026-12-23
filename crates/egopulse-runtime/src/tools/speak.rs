//! `speak` ツール。
//!
//! エージェントがテキストを音声合成して現在の会話へ音声メッセージとして
//! 配信するためのツール。合成は [`SpeechService`] が担い、配信は
//! `send_attachment` と共通のチャネル解決ヘルパーを通して行う。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use egopulse_core::config::{AgentId, ConfigManager};
use egopulse_core::conversation::ConversationScope;
use egopulse_core::error::SpeechError;
use egopulse_core::messages::ToolDefinition;
use egopulse_core::ports::channel::{ChannelDirectory, PreparedAttachment};
use egopulse_storage::storage::Database;

use crate::speech::SpeechService;

use super::{
    Tool, ToolErrorKind, ToolExecutionContext, ToolResult, db_for_scope, resolve_channel_adapter,
    schema_object,
};

/// Tool that speaks text aloud into the current conversation.
///
/// Only offered to agents with a configured voice; execution also
/// re-validates the voice because a model can call a hidden tool directly.
pub struct SpeakTool {
    config_manager: Arc<ConfigManager>,
    speech: Arc<SpeechService>,
    channels: Arc<dyn ChannelDirectory>,
    db: Arc<Database>,
    secret_db: Option<Arc<Database>>,
}

impl SpeakTool {
    /// Creates a speak tool bound to the configuration manager, the shared
    /// speech service, and the normal/secret databases behind the channel
    /// directory.
    pub fn new(
        config_manager: Arc<ConfigManager>,
        speech: Arc<SpeechService>,
        channels: Arc<dyn ChannelDirectory>,
        db: Arc<Database>,
        secret_db: Option<Arc<Database>>,
    ) -> Self {
        Self {
            config_manager,
            speech,
            channels,
            db,
            secret_db,
        }
    }

    fn db_for(&self, scope: ConversationScope) -> Arc<Database> {
        db_for_scope(&self.db, self.secret_db.as_ref(), scope)
    }
}

#[async_trait]
impl Tool for SpeakTool {
    fn name(&self) -> &str {
        "speak"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "speak".to_string(),
            description: "Speak text aloud as a voice message in the current conversation. Use this only when the user should hear the reply spoken. For normal text responses, just write your reply — do not use this tool.".to_string(),
            parameters: schema_object(
                json!({
                    "text": {
                        "type": "string",
                        "description": "Text to synthesize and speak (required)"
                    },
                    "caption": {
                        "type": "string",
                        "description": "Optional text to include with the voice message"
                    }
                }),
                &["text"],
            ),
        }
    }

    fn is_available_for_agent(&self, agent_id: &str) -> bool {
        self.config_manager
            .current_blocking()
            .config
            .resolve_speech_tts_for_agent(&AgentId::new(agent_id))
            .is_ok()
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Params {
            #[serde(default)]
            text: Option<String>,
            #[serde(default)]
            caption: Option<String>,
        }

        let params: Params = match super::parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let text = match params.text.filter(|s| !s.trim().is_empty()) {
            Some(text) => text,
            None => {
                return ToolResult::error_with_kind(
                    ToolErrorKind::InvalidInput,
                    "Missing required parameter: text".to_string(),
                );
            }
        };
        let caption = params.caption.filter(|s| !s.trim().is_empty());

        // Voice configuration is validated by the speech service's
        // resolution, which maps back to the same guidance below; this
        // also covers direct invocation of a tool hidden from definitions.
        let audio = match self
            .speech
            .synthesize_text_concatenated(&AgentId::new(&context.agent_id), &text, context.scope)
            .await
        {
            Ok(audio) => audio,
            Err(error) => return speech_tool_error(&error),
        };

        let (chat_info, adapter) = match resolve_channel_adapter(
            &self.channels,
            self.db_for(context.scope),
            context.chat_id,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(error) => return error,
        };

        let attachment = PreparedAttachment::new(
            PathBuf::from(format!("{}-speech.{}", context.agent_id, audio.extension)),
            audio.bytes,
        );
        match adapter
            .send_attachment(&chat_info.external_chat_id, caption.as_deref(), &attachment)
            .await
        {
            Ok(Some(info)) => {
                ToolResult::success("Voice message sent.".to_string()).with_attachments(vec![info])
            }
            Ok(None) => ToolResult::success("Voice message sent.".to_string()),
            Err(e) => ToolResult::error_with_kind(
                ToolErrorKind::Upstream,
                format!("Failed to send speech attachment: {e}"),
            ),
        }
    }
}

/// Maps a speech failure to the tool result the model should see next.
fn speech_tool_error(error: &SpeechError) -> ToolResult {
    match error {
        SpeechError::NotConfigured | SpeechError::VoiceNotConfigured { .. } => {
            ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                "voice is not configured for this agent".to_string(),
            )
        }
        SpeechError::NoSpeakableText => ToolResult::error_with_kind(
            ToolErrorKind::InvalidInput,
            "no speakable text remains after removing markup; provide prose text to speak"
                .to_string(),
        ),
        SpeechError::VoiceFileNotFound { path } => ToolResult::error_with_kind(
            ToolErrorKind::NotFound,
            format!(
                "voice file not found: {}; place the configured voice file and retry",
                path.display()
            ),
        ),
        SpeechError::Timeout { timeout_secs } => ToolResult::error_with_kind(
            ToolErrorKind::Timeout,
            format!("speech synthesis timed out after {timeout_secs}s; retry with shorter text"),
        ),
        SpeechError::PayloadTooLarge { .. } => ToolResult::error_with_kind(
            ToolErrorKind::InvalidInput,
            "speech text is too large; split it into smaller requests".to_string(),
        ),
        SpeechError::Cancelled => ToolResult::error_with_kind(
            ToolErrorKind::Upstream,
            "speech synthesis was cancelled".to_string(),
        ),
        SpeechError::ConcatenationUnsupportedFormat { extension } => ToolResult::error_with_kind(
            ToolErrorKind::Upstream,
            format!(
                "speech provider returned {extension} audio that cannot be joined across chunks; shorten the text or reconfigure the provider"
            ),
        ),
        SpeechError::IncompatibleAudioFormat(_)
        | SpeechError::InvalidWav(_)
        | SpeechError::InvalidWorkerResponse(_)
        | SpeechError::ProviderFailed(_)
        | SpeechError::Storage(_)
        | SpeechError::Io(_)
        | SpeechError::PlanNotFound { .. }
        | SpeechError::ChunkOutOfRange { .. } => ToolResult::error_with_kind(
            ToolErrorKind::Upstream,
            format!("speech synthesis failed: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestChannelRegistry;
    use std::sync::Mutex;

    use crate::speech::test_support::{fake_factory, speech_config, wav_bytes, write_voice_file};
    use async_trait::async_trait;
    use egopulse_core::assets::AssetStore;
    use egopulse_core::attachment::AttachmentInfo;
    use egopulse_core::config::{AgentConfig, Config};
    use egopulse_core::ports::channel::ChannelAdapter;

    #[derive(Clone, Debug)]
    struct ReceivedSpeech {
        text: Option<String>,
        path: PathBuf,
        bytes: Vec<u8>,
    }

    struct RecordingAdapter {
        received: Arc<Mutex<Option<ReceivedSpeech>>>,
        receipt: AttachmentInfo,
    }

    #[async_trait]
    impl ChannelAdapter for RecordingAdapter {
        fn name(&self) -> &str {
            "cli"
        }

        async fn send_text(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }

        async fn send_attachment(
            &self,
            _: &str,
            text: Option<&str>,
            attachment: &PreparedAttachment,
        ) -> Result<Option<AttachmentInfo>, String> {
            *self.received.lock().expect("recording adapter lock") = Some(ReceivedSpeech {
                text: text.map(str::to_string),
                path: attachment.path().to_path_buf(),
                bytes: attachment.bytes().to_vec(),
            });
            Ok(Some(self.receipt.clone()))
        }
    }

    fn speech_test_config(dir: &std::path::Path) -> Config {
        let mut config = speech_config(dir);
        write_voice_file(&config);
        let mute = AgentConfig {
            label: "Mute".to_string(),
            ..AgentConfig::default()
        };
        config.agents.insert(AgentId::new("mute"), mute);
        config
    }

    struct Harness {
        tool: SpeakTool,
        manager: Arc<ConfigManager>,
        config: Config,
        received: Arc<Mutex<Option<ReceivedSpeech>>>,
        receipt: AttachmentInfo,
        db: Arc<Database>,
        chat_id: i64,
    }

    fn harness(dir: &std::path::Path, mp3: bool, max_chunk_chars: usize) -> Harness {
        let mut config = speech_test_config(dir);
        config.speech.tts.as_mut().expect("tts").max_chunk_chars = max_chunk_chars;
        let manager = Arc::new(ConfigManager::new(config.clone(), None));
        let assets = Arc::new(AssetStore::new(&config.assets_dir()).expect("assets"));
        let speech = Arc::new(SpeechService::with_factory(
            Arc::clone(&manager),
            assets,
            fake_factory(Arc::new(Mutex::new(Vec::new())), false, mp3, true),
        ));
        let received = Arc::new(Mutex::new(None));
        let receipt = AttachmentInfo {
            id: "voice-1.wav".to_string(),
            filename: "default-speech.wav".to_string(),
            content_type: "audio/wav".to_string(),
            size_bytes: 364,
        };
        let mut channels = TestChannelRegistry::new();
        channels.register(Arc::new(RecordingAdapter {
            received: Arc::clone(&received),
            receipt: receipt.clone(),
        }));
        let db = Arc::new(
            egopulse_storage::test_support::open_database(&dir.join("egopulse.db"))
                .expect("database"),
        );
        let chat_id = db
            .resolve_or_create_chat_id("cli", "cli:speak", "cli", "default")
            .expect("chat id");
        let tool = SpeakTool::new(
            Arc::clone(&manager),
            speech,
            Arc::new(channels),
            Arc::clone(&db),
            None,
        );
        Harness {
            tool,
            manager,
            config,
            received,
            receipt,
            db,
            chat_id,
        }
    }

    fn context(harness: &Harness) -> ToolExecutionContext {
        let mut context = crate::test_support::test_tool_context();
        context.chat_id = harness.chat_id;
        context
    }

    #[test]
    fn definition_requires_text_and_exposes_caption() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);

        // Act
        let definition = harness.tool.definition();

        // Assert
        assert_eq!(definition.name, "speak");
        assert_eq!(definition.parameters["required"], json!(["text"]));
        assert!(definition.parameters["properties"].get("text").is_some());
        assert!(definition.parameters["properties"].get("caption").is_some());
    }

    #[test]
    fn availability_follows_each_agents_voice_configuration() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);

        // Act / Assert
        assert!(harness.tool.is_available_for_agent("default"));
        assert!(!harness.tool.is_available_for_agent("mute"));
        assert!(!harness.tool.is_available_for_agent("ghost"));
    }

    #[tokio::test]
    async fn definitions_for_agent_hides_speak_from_voiceless_agents() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);
        let skills_dir = harness.config.skills_dir().expect("skills_dir");
        let mut registry = crate::tools::ToolRegistry::new(
            &harness.config,
            Arc::new(egopulse_core::skills::SkillManager::from_dirs(
                skills_dir.clone(),
                skills_dir,
            )),
            crate::test_support::state_root_dotenv(&harness.config),
            crate::test_support::unisolated_bash(),
        );
        registry.set_config_manager(Arc::clone(&harness.manager));
        registry.register_tool(Box::new(SpeakTool::new(
            Arc::clone(&harness.manager),
            Arc::new(SpeechService::with_factory(
                Arc::clone(&harness.manager),
                Arc::new(AssetStore::new(&harness.config.assets_dir()).expect("assets")),
                fake_factory(Arc::new(Mutex::new(Vec::new())), false, false, true),
            )),
            Arc::new(TestChannelRegistry::new()),
            Arc::clone(&harness.db),
            None,
        )));

        // Act
        let voiced = registry
            .definitions_for_agent(Some("default"), &crate::tools::mcp::McpScope::all())
            .await;
        let voiceless = registry
            .definitions_for_agent(Some("mute"), &crate::tools::mcp::McpScope::all())
            .await;
        let all = registry
            .definitions_async(&crate::tools::mcp::McpScope::all())
            .await;

        // Assert
        assert!(
            voiced.iter().any(|d| d.name == "speak"),
            "voiced agent sees speak"
        );
        assert!(
            !voiceless.iter().any(|d| d.name == "speak"),
            "voiceless agent must not see speak"
        );
        assert!(
            all.iter().any(|d| d.name == "speak"),
            "overall list includes speak"
        );
    }

    #[tokio::test]
    async fn execute_guard_rejects_agents_without_a_voice() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);
        let mut context = context(&harness);
        context.agent_id = "mute".to_string();

        // Act
        let result = harness
            .tool
            .execute(json!({"text": "hello"}), &context)
            .await;

        // Assert
        assert!(result.is_error);
        assert_eq!(result.error_kind, Some(ToolErrorKind::InvalidInput));
        assert_eq!(result.content, "voice is not configured for this agent");
        assert!(harness.received.lock().expect("lock").is_none());
    }

    #[tokio::test]
    async fn execute_requires_text() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);
        let context = context(&harness);

        // Act
        let missing = harness.tool.execute(json!({}), &context).await;
        let blank = harness.tool.execute(json!({"text": "   "}), &context).await;

        // Assert
        assert!(missing.is_error);
        assert_eq!(missing.content, "Missing required parameter: text");
        assert!(blank.is_error);
        assert_eq!(blank.error_kind, Some(ToolErrorKind::InvalidInput));
    }

    #[tokio::test]
    async fn execute_sends_synthesized_audio_with_caption_and_receipt() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);
        let context = context(&harness);

        // Act
        let result = harness
            .tool
            .execute(json!({"text": "こんにちは。", "caption": "挨拶"}), &context)
            .await;

        // Assert
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.content, "Voice message sent.");
        assert_eq!(result.attachments, vec![harness.receipt.clone()]);
        let observed = harness
            .received
            .lock()
            .expect("lock")
            .clone()
            .expect("delivered speech");
        assert_eq!(observed.text.as_deref(), Some("挨拶"));
        assert!(
            observed.path.ends_with("default-speech.wav"),
            "{observed:?}"
        );
        assert!(
            observed.bytes.starts_with(b"RIFF"),
            "audio must be wav bytes"
        );
    }

    #[tokio::test]
    async fn execute_treats_blank_caption_like_send_attachment_text() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 220);
        let context = context(&harness);

        // Act
        let result = harness
            .tool
            .execute(json!({"text": "こんにちは。", "caption": "  "}), &context)
            .await;

        // Assert
        assert!(!result.is_error, "{result:?}");
        let observed = harness
            .received
            .lock()
            .expect("lock")
            .clone()
            .expect("delivered speech");
        assert_eq!(observed.text, None);
    }

    #[tokio::test]
    async fn execute_joins_long_text_into_one_wav_attachment() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), false, 20);
        let context = context(&harness);

        // Act
        let result = harness
            .tool
            .execute(
                json!({"text": "これは最初の文です。これは二番目の文です。"}),
                &context,
            )
            .await;

        // Assert
        assert!(!result.is_error, "{result:?}");
        let observed = harness
            .received
            .lock()
            .expect("lock")
            .clone()
            .expect("delivered speech");
        assert!(
            observed.bytes.len() > wav_bytes().len(),
            "joined audio must exceed one chunk: {}",
            observed.bytes.len()
        );
        assert!(observed.bytes.starts_with(b"RIFF"));
    }

    #[tokio::test]
    async fn execute_reports_non_wav_multi_chunk_speech_as_upstream() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let harness = harness(dir.path(), true, 20);
        let context = context(&harness);

        // Act
        let result = harness
            .tool
            .execute(
                json!({"text": "これは最初の文です。これは二番目の文です。"}),
                &context,
            )
            .await;

        // Assert
        assert!(result.is_error);
        assert_eq!(result.error_kind, Some(ToolErrorKind::Upstream));
        assert!(
            result.content.contains("cannot be joined"),
            "{}",
            result.content
        );
        assert!(harness.received.lock().expect("lock").is_none());
    }
}
