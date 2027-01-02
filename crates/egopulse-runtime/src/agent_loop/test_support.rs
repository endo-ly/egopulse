//! Shared providers and fixtures for agent-loop tests.

use egopulse_core::messages::MessageRole;
use std::sync::Arc;

use crate::llm::LlmProvider;
use crate::llm::tokens::{estimate_prompt_tokens, max_output_tokens_for_request};
use crate::turn::TurnContext;
use egopulse_core::conversation::SurfaceContext;
use egopulse_core::messages::Message;

pub struct DeltaEmittingProvider {
    pub chunks: Vec<String>,
    pub final_response: String,
}

#[async_trait::async_trait]
impl LlmProvider for DeltaEmittingProvider {
    async fn send_message(
        &self,
        _system: &str,
        _messages: Arc<Vec<Message>>,
        _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        Ok(crate::llm::MessagesResponse {
            content: self.final_response.clone(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: None,
        })
    }

    async fn send_message_streaming(
        &self,
        _system: &str,
        _messages: Arc<Vec<Message>>,
        _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        for chunk in self.chunks.clone() {
            on_delta(chunk);
        }
        Ok(crate::llm::MessagesResponse {
            content: self.final_response.clone(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: None,
        })
    }

    fn provider_name(&self) -> &str {
        "delta-test"
    }

    fn model_name(&self) -> &str {
        "delta-model"
    }
}

pub struct FakeProvider {
    pub responses: std::sync::Mutex<Vec<crate::llm::MessagesResponse>>,
}

#[derive(Clone, Copy)]
pub struct TestOutputLimits {
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub minimum_output_tokens: usize,
}

#[derive(Clone)]
pub struct RecordingProvider {
    responses: Arc<
        std::sync::Mutex<Vec<Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError>>>,
    >,
    seen_messages: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
    seen_systems: Arc<std::sync::Mutex<Vec<String>>>,
    seen_tools: Arc<std::sync::Mutex<Vec<Option<Vec<egopulse_core::messages::ToolDefinition>>>>>,
    seen_calibrated_prompt_tokens: Arc<std::sync::Mutex<Vec<Option<usize>>>>,
    delays_ms: Arc<std::sync::Mutex<Vec<u64>>>,
    streaming_delta: Option<String>,
    output_limits: Option<TestOutputLimits>,
}

#[async_trait::async_trait]
impl LlmProvider for FakeProvider {
    async fn send_message(
        &self,
        _system: &str,
        _messages: Arc<Vec<Message>>,
        _tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        let mut locked = self.responses.lock().expect("responses");
        Ok(locked.remove(0))
    }

    async fn send_message_streaming(
        &self,
        system: &str,
        messages: Arc<Vec<Message>>,
        tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        let _ = on_delta;
        self.send_message(system, messages, tools).await
    }

    fn provider_name(&self) -> &str {
        "test"
    }

    fn model_name(&self) -> &str {
        "test-model"
    }
}

#[async_trait::async_trait]
impl LlmProvider for RecordingProvider {
    async fn send_message(
        &self,
        system: &str,
        messages: Arc<Vec<Message>>,
        tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        self.seen_systems
            .lock()
            .expect("systems")
            .push(system.to_string());
        self.seen_tools
            .lock()
            .expect("tools")
            .push(tools.as_deref().cloned());
        self.seen_messages
            .lock()
            .expect("messages")
            .push((*messages).clone());
        let delay_ms = self.delays_ms.lock().expect("delays").remove(0);
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        self.responses.lock().expect("responses").remove(0)
    }

    async fn send_message_streaming(
        &self,
        system: &str,
        messages: Arc<Vec<Message>>,
        tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        if let Some(delta) = &self.streaming_delta {
            on_delta(delta.clone());
        }
        self.send_message(system, messages, tools).await
    }

    fn provider_name(&self) -> &str {
        "test"
    }

    fn model_name(&self) -> &str {
        "test-model"
    }

    async fn send_message_streaming_with_truncation(
        &self,
        system: &str,
        messages: Arc<Vec<Message>>,
        tools: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        calibrated_prompt_tokens: Option<usize>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::StreamedResponse, egopulse_core::error::LlmError> {
        self.seen_calibrated_prompt_tokens
            .lock()
            .expect("calibrated prompt tokens")
            .push(calibrated_prompt_tokens);
        self.send_message_streaming(system, messages, tools, on_delta)
            .await
            .map(crate::llm::StreamedResponse::Complete)
    }

    fn request_output_limit(
        &self,
        system: &str,
        tools_json: Option<&str>,
        messages: &[&Message],
        calibrated_prompt_tokens: Option<usize>,
    ) -> Result<Option<usize>, egopulse_core::error::LlmError> {
        let Some(limits) = self.output_limits else {
            return Ok(None);
        };
        let prompt_tokens = calibrated_prompt_tokens.unwrap_or_else(|| {
            estimate_prompt_tokens(system, tools_json, messages.iter().copied())
        });
        max_output_tokens_for_request(
            limits.context_window,
            prompt_tokens,
            limits.max_output_tokens,
            limits.minimum_output_tokens,
        )
        .map(Some)
        .map_err(Into::into)
    }
}

impl RecordingProvider {
    pub fn new(
        responses: Vec<Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError>>,
        delays_ms: Vec<u64>,
    ) -> Self {
        assert_eq!(
            responses.len(),
            delays_ms.len(),
            "RecordingProvider::new requires one delay value per response"
        );
        Self {
            responses: Arc::new(std::sync::Mutex::new(responses)),
            seen_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
            seen_systems: Arc::new(std::sync::Mutex::new(Vec::new())),
            seen_tools: Arc::new(std::sync::Mutex::new(Vec::new())),
            seen_calibrated_prompt_tokens: Arc::new(std::sync::Mutex::new(Vec::new())),
            delays_ms: Arc::new(std::sync::Mutex::new(delays_ms)),
            streaming_delta: None,
            output_limits: None,
        }
    }

    pub fn with_streaming_delta(mut self, delta: &str) -> Self {
        self.streaming_delta = Some(delta.to_string());
        self
    }

    pub fn with_output_limits(mut self, limits: TestOutputLimits) -> Self {
        self.output_limits = Some(limits);
        self
    }

    pub fn seen_messages(&self) -> Vec<Vec<Message>> {
        self.seen_messages.lock().expect("messages").clone()
    }

    pub fn seen_systems(&self) -> Vec<String> {
        self.seen_systems.lock().expect("systems").clone()
    }

    pub fn seen_tools(&self) -> Vec<Option<Vec<egopulse_core::messages::ToolDefinition>>> {
        self.seen_tools.lock().expect("tools").clone()
    }

    pub fn seen_calibrated_prompt_tokens(&self) -> Vec<Option<usize>> {
        self.seen_calibrated_prompt_tokens
            .lock()
            .expect("calibrated prompt tokens")
            .clone()
    }
}

pub fn test_config(state_root: String) -> egopulse_core::config::Config {
    egopulse_core::test_support::test_config(&state_root)
}

pub fn test_config_with_compaction(
    state_root: String,
    keep_recent_tokens: usize,
) -> egopulse_core::config::Config {
    let mut config = egopulse_core::test_support::test_config(&state_root);
    config.compaction.keep_recent_tokens = keep_recent_tokens;
    config.compaction.reserve_tokens = 512;
    set_context_window(&mut config, 9_000);
    config
}

/// Returns a config whose compaction window triggers on a small conversation.
pub fn test_config_with_compaction_window(
    state_root: String,
    keep_recent_tokens: usize,
    context_window_tokens: usize,
) -> egopulse_core::config::Config {
    let mut config = test_config_with_compaction(state_root, keep_recent_tokens);
    set_context_window(&mut config, context_window_tokens);
    config
}

pub fn build_state_with_compaction_window(
    state_root: &std::path::Path,
    context_window_tokens: usize,
    llm: Box<dyn LlmProvider>,
) -> TurnContext {
    let config = test_config_with_compaction_window(
        state_root.to_string_lossy().into_owned(),
        1,
        context_window_tokens,
    );
    build_state(config, llm)
}

/// Sets the context window of the model used by the test LLM.
///
/// The mock providers report `test/test-model`, so an explicit entry for that
/// pair is what the loop resolves. The default provider's entry is updated too
/// so a test that resolves through the configuration sees the same window.
fn set_context_window(config: &mut egopulse_core::config::Config, context_window_tokens: usize) {
    use egopulse_core::config::{
        ModelConfig, ProviderConfig, ProviderId, secret_ref::ResolvedValue,
    };

    let test_provider = config
        .providers
        .entry(ProviderId::new("test"))
        .or_insert_with(|| {
            ProviderConfig::new(
                "Test".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(ResolvedValue::Literal("sk-test".to_string())),
                "test-model".to_string(),
                std::collections::HashMap::new(),
            )
        });
    test_provider.models.insert(
        "test-model".to_string(),
        ModelConfig {
            context_window_tokens: Some(context_window_tokens),
            ..ModelConfig::default()
        },
    );

    let provider = config
        .providers
        .get_mut(&ProviderId::new("openai"))
        .expect("test provider");
    provider
        .models
        .get_mut("gpt-4o-mini")
        .expect("test model")
        .context_window_tokens = Some(context_window_tokens);
}

pub fn cli_context(session: &str) -> SurfaceContext {
    egopulse_core::test_support::cli_context(session)
}

pub fn tool_result_message(status: &str, result: &str) -> Message {
    Message {
        role: MessageRole::Tool,
        content: egopulse_core::messages::MessageContent::text(
            serde_json::json!({
                "tool": "read",
                "status": status,
                "result": result,
            })
            .to_string(),
        ),
        reasoning_content: None,
        tool_calls: Vec::new(),
        tool_call_id: Some("call-1".to_string()),
        finish_reason: None,
    }
}

pub fn build_state(
    config: egopulse_core::config::Config,
    llm: Box<dyn crate::llm::LlmProvider>,
) -> TurnContext {
    build_state_for_config_file(config, llm, None)
}

pub fn build_state_for_config_file(
    config: egopulse_core::config::Config,
    llm: Box<dyn crate::llm::LlmProvider>,
    config_path: Option<std::path::PathBuf>,
) -> TurnContext {
    crate::test_support::build_state_with_config(
        config,
        Some(Arc::from(llm)),
        config_path,
        None,
        None,
    )
}

pub fn build_state_with_provider(
    state_root: String,
    llm: Box<dyn crate::llm::LlmProvider>,
) -> TurnContext {
    build_state(test_config(state_root), llm)
}

pub struct DeltaThenFailProvider {
    pub delta: String,
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl LlmProvider for DeltaThenFailProvider {
    async fn send_message(
        &self,
        _: &str,
        _: Arc<Vec<Message>>,
        _: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        unreachable!("agent loop uses the streaming path")
    }

    async fn send_message_streaming(
        &self,
        _: &str,
        _: Arc<Vec<Message>>,
        _: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        on_delta(self.delta.clone());
        Err(egopulse_core::error::LlmError::ApiError {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body_preview: "fail after delta".to_string(),
            retry_after_secs: None,
        })
    }

    fn provider_name(&self) -> &str {
        "delta-fail"
    }

    fn model_name(&self) -> &str {
        "delta-fail-model"
    }
}

pub struct DeltaThenThinkingProvider {
    pub delta: String,
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl LlmProvider for DeltaThenThinkingProvider {
    async fn send_message(
        &self,
        _: &str,
        _: Arc<Vec<Message>>,
        _: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        unreachable!("agent loop uses the streaming path")
    }

    async fn send_message_streaming(
        &self,
        _: &str,
        _: Arc<Vec<Message>>,
        _: Option<Arc<Vec<egopulse_core::messages::ToolDefinition>>>,
        on_delta: &(dyn Fn(String) + Send + Sync),
    ) -> Result<crate::llm::MessagesResponse, egopulse_core::error::LlmError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        on_delta(self.delta.clone());
        Ok(crate::llm::MessagesResponse {
            content: "<thinking>internal</thinking>".to_string(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: None,
        })
    }

    fn provider_name(&self) -> &str {
        "delta-thinking"
    }

    fn model_name(&self) -> &str {
        "delta-thinking-model"
    }
}
