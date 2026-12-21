//! `agent_send` tool — inter-agent communication within the current channel.
//!
//! Allows one agent to send a message to another agent in the same channel.
//! The message is displayed as `[From → To] message` and the target agent's
//! next turn is durably accepted for background execution.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::tools::{Tool, ToolExecutionContext, ToolResult, parse_params, schema_object};
use egopulse_core::config::{AgentConfig, AgentId};
use egopulse_core::conversation::{ConversationScope, SurfaceContext};
use egopulse_core::messages::ToolDefinition;
use egopulse_core::ports::channel::ChannelDirectory;
use egopulse_core::turn_contract::SubmitOutcome;
use egopulse_core::turn_contract::{ResponseDelivery, ScheduledTurn, TurnInputKind, TurnSubmitter};
use egopulse_core::turn_contract::{StopReason, evaluate_stop_conditions};
use egopulse_storage::storage::{MessageKind, StoredMessage, call_blocking};

use super::{ToolErrorKind, sanitize_tool_result};

const AGENT_SEND_SYSTEM_INSTRUCTION: &str = "\
[System: This message was delivered from another agent via agent_send. \
To reply, use the agent_send tool to respond to the sender.]";

#[derive(serde::Deserialize)]
struct AgentSendParams {
    to: String,
    message: String,
}

pub struct AgentSendTool {
    config_manager: Arc<egopulse_core::config::ConfigManager>,
    db: Arc<egopulse_storage::storage::Database>,
    secret_db: Option<Arc<egopulse_storage::storage::Database>>,
    channels: Arc<dyn ChannelDirectory>,
    /// Shared durable-turn intake. Injected at construction so the tool never
    /// holds a reference back to the whole `TurnContext`: it durably accepts its
    /// target turn (`turn_runs` committed) **before** `delivered: true` is
    /// returned, closing the crash window where an in-memory hand-off could
    /// lose the turn.
    intake: Arc<dyn TurnSubmitter>,
}

impl AgentSendTool {
    /// Constructs an `agent_send` tool that resolves agents from the current
    /// runtime configuration manager when a Turn has no fixed snapshot. A
    /// Turn-provided snapshot takes precedence for the duration of that tool
    /// execution.
    pub fn new_with_manager(
        db: Arc<egopulse_storage::storage::Database>,
        secret_db: Option<Arc<egopulse_storage::storage::Database>>,
        channels: Arc<dyn ChannelDirectory>,
        intake: Arc<dyn TurnSubmitter>,
        config_manager: Arc<egopulse_core::config::ConfigManager>,
    ) -> Self {
        Self {
            config_manager,
            db,
            secret_db,
            channels,
            intake,
        }
    }

    fn db_for(&self, scope: ConversationScope) -> Arc<egopulse_storage::storage::Database> {
        match scope {
            ConversationScope::Normal => Arc::clone(&self.db),
            ConversationScope::Secret => Arc::clone(
                self.secret_db
                    .as_ref()
                    .expect("secret db required for secret mode agent_send"),
            ),
        }
    }
}

fn agent_label<'a>(
    agents: &'a std::collections::HashMap<AgentId, AgentConfig>,
    id: &'a str,
) -> &'a str {
    agents
        .get(&AgentId::new(id))
        .and_then(|c| {
            let label = c.label.trim();
            if label.is_empty() { None } else { Some(label) }
        })
        .unwrap_or(id)
}

/// First 16 hex chars of SHA-256(text) — compact dedup-friendly fingerprint.
fn short_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[async_trait]
impl Tool for AgentSendTool {
    fn name(&self) -> &str {
        "agent_send"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "agent_send".to_string(),
            description: "Send a message to another agent in the current channel. \
                The target agent will process your message and respond in the channel. \
                Use this to collaborate with other agents by delegating tasks or asking questions."
                .to_string(),
            parameters: schema_object(
                json!({
                    "to": {
                        "type": "string",
                        "description": "Agent ID to send the message to (must be a configured agent)"
                    },
                    "message": {
                        "type": "string",
                        "description": "The message content to send to the target agent"
                    }
                }),
                &["to", "message"],
            ),
        }
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolExecutionContext,
    ) -> ToolResult {
        let params: AgentSendParams = match parse_params(input) {
            Ok(p) => p,
            Err(e) => return e,
        };

        let target_id = params.to.trim().to_string();
        if target_id.is_empty() {
            return ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                "parameter 'to' must not be empty".to_string(),
            );
        }

        let config_snapshot = context
            .config_snapshot
            .clone()
            .unwrap_or_else(|| self.config_manager.current_blocking());
        let agents = &config_snapshot.config.agents;

        // Validate: agent must exist in config.agents
        if !agents.contains_key(&AgentId::new(&target_id)) {
            return ToolResult::error_with_kind(
                ToolErrorKind::NotFound,
                format!("agent '{target_id}' not found"),
            );
        }

        // Validate: self-send is prohibited
        if target_id == context.agent_id {
            return ToolResult::error_with_kind(
                ToolErrorKind::InvalidInput,
                "cannot send a message to yourself".to_string(),
            );
        }

        // Preflight: reject if target turn would exceed stop conditions.
        let target_chain_depth = context.chain_depth + 1;
        if let Some(StopReason::ChainDepthExceeded) =
            evaluate_stop_conditions(target_chain_depth, 0, &target_id, &[target_id.as_str()])
        {
            return sanitize_tool_result(
                ToolResult::success(
                    serde_json::to_string(&json!({
                        "delivered": false,
                        "to": target_id,
                        "reason": "ChainDepthExceeded"
                    }))
                    .expect("json"),
                ),
                &[],
            );
        }

        let from_label = agent_label(agents, &context.agent_id).to_string();
        let to_label = agent_label(agents, &target_id).to_string();
        let display_text = format!("[{from_label} → {to_label}] {}", params.message);

        // Durable intake context.
        let target_context = SurfaceContext {
            channel: context.channel.clone(),
            surface_user: "agent_send".to_string(),
            surface_thread: context.surface_thread.clone(),
            chat_type: context.chat_type.clone(),
            agent_id: target_id.clone(),
            channel_log_chat_id: context.channel_log_chat_id,
            chain_depth: target_chain_depth,
            origin_id: context.origin_id.clone(),
            trace_id: String::new(),
            scope: context.scope,

            // Stable across crash retries: the same parent Turn sending the
            // same message to the same target via the same Tool call maps to
            // one target Turn. The Tool Call ID disambiguates two separate
            // `agent_send` calls within a single parent Turn that target the
            // same agent with the same message.
            request_key: format!(
                "agent_send:{}:{}:{}:{}",
                context.turn_id,
                context.tool_call_id,
                target_id,
                short_hash(&params.message),
            ),
        };

        let target_input = format!("{AGENT_SEND_SYSTEM_INSTRUCTION}\n\n{display_text}");

        // Durable acceptance through the shared intake. The target turn is
        // committed to `turn_runs` (`accepted`) *before* `delivered: true` is
        // reported, so a crash between this point and any downstream processing
        // can never lose the turn: the TurnDispatcher resumes it from the
        // database on the next startup. This is the same reservation + durable
        // commit + spawn used by every channel, eliminating the previous
        // in-memory queue window where `delivered: true` could be returned for a
        // turn that had not yet been persisted.
        //
        // Side effects (channel log + on-channel display) run ONLY after this
        // succeeds, so a rejected or undeliverable turn never leaves a message
        // that was not actually accepted.
        let scheduled = ScheduledTurn {
            turn_id: String::new(),
            origin_id: context.origin_id.clone(),
            context: target_context,
            input: target_input,
            input_kind: TurnInputKind::Direct,
            config_snapshot: context.config_snapshot.clone(),
            received_at: Some(chrono::Utc::now().to_rfc3339()),
            response_delivery: ResponseDelivery::Channel,
        };

        let delivered = match self.intake.submit_turn(scheduled).await {
            SubmitOutcome::Rejected(reason) => {
                tracing::warn!(reason = %reason, "agent_send: target turn rejected");
                false
            }
            SubmitOutcome::Started | SubmitOutcome::Queued => true,
        };

        if !delivered {
            return sanitize_tool_result(
                ToolResult::success(
                    serde_json::to_string(&json!({
                        "delivered": false,
                        "to": target_id
                    }))
                    .expect("json"),
                ),
                &[],
            );
        }

        // 1. Save to Channel Log
        let message_id = uuid::Uuid::new_v4().to_string();
        let chat_id = context.chat_id;
        let mut stored = StoredMessage::tool(
            context.channel_log_chat_id.unwrap_or(chat_id),
            context.agent_id.clone(),
            target_id.clone(),
            display_text.clone(),
        );
        stored.id = message_id;
        stored.message_kind = MessageKind::AgentSend;

        if let Err(error) = call_blocking(self.db_for(context.scope), move |db| {
            db.store_message_only(&stored)
        })
        .await
        {
            tracing::warn!(error = %error, "agent_send: failed to save channel log");
        }

        // 2. Display in channel
        let chat_info = call_blocking(self.db_for(context.scope), move |db| {
            db.get_chat_by_id(chat_id)
        })
        .await;
        if let Ok(Some(info)) = chat_info {
            if let Some(adapter) = self.channels.get(&info.channel) {
                if let Err(error) = adapter
                    .send_text(&info.external_chat_id, &display_text)
                    .await
                {
                    tracing::warn!(error = %error, "agent_send: failed to display in channel");
                }
            }
        }

        sanitize_tool_result(
            ToolResult::success(
                serde_json::to_string(&json!({
                    "delivered": delivered,
                    "to": target_id
                }))
                .expect("json"),
            ),
            &[],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestChannelRegistry;
    use crate::test_support::build_sleep_state;
    use crate::tools::Tool;
    use crate::tools::ToolExecutionContext;
    use crate::turn::TurnContext;
    use egopulse_core::config::{AgentConfig, AgentId};
    use egopulse_core::test_support::test_config;
    use egopulse_core::turn_contract::deserialize_scheduled_turn;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn test_agents() -> HashMap<AgentId, AgentConfig> {
        HashMap::from([
            (
                AgentId::new("lyre"),
                AgentConfig {
                    label: "Lyre".to_string(),
                    ..Default::default()
                },
            ),
            (
                AgentId::new("vega"),
                AgentConfig {
                    label: "Vega".to_string(),
                    ..Default::default()
                },
            ),
        ])
    }

    fn tool_with_agents(agents: HashMap<AgentId, AgentConfig>) -> AgentSendTool {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.agents = agents;
        let db =
            Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"));
        let channels = Arc::new(TestChannelRegistry::new());
        AgentSendTool::new_with_manager(
            db,
            None,
            channels,
            Arc::new(crate::test_support::TestTurnIntake::new()),
            Arc::new(egopulse_core::config::ConfigManager::new(config, None)),
        )
    }

    /// Builds a real `TurnContext` and an `AgentSendTool` bound to it via a
    /// `TurnIntake`, so the tool durably accepts its target turns through
    /// the shared intake (the same path production uses). The returned `TempDir`
    /// must outlive `state`.
    fn durable_tool() -> (AgentSendTool, Arc<TurnContext>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        config.agents = test_agents();
        let state = build_sleep_state(config.clone(), None);
        // Mirrors `start_channels`, which flips intake on before serving input.
        state.supervisor.start_accepting();
        let state_arc = Arc::new(state);
        let intake = Arc::new(crate::test_support::TestTurnIntake::new());
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&state_arc.db),
            None,
            Arc::new(TestChannelRegistry::new()),
            intake.clone(),
            Arc::clone(&state_arc.config_manager),
        );
        intake.bind(&state_arc);
        (tool, state_arc, dir)
    }

    /// Returns the durably accepted target turns from `turn_runs` for `state`.
    fn accepted_turns(state: &TurnContext) -> Vec<ScheduledTurn> {
        state
            .db
            .scan_durable_resumable_turns_after("", "", 100)
            .expect("scan durable turns")
            .into_iter()
            .map(|p| {
                deserialize_scheduled_turn(&p.scheduled_request_json)
                    .expect("deserialize scheduled turn")
            })
            .collect()
    }

    fn test_context_with_agent(agent_id: &str) -> ToolExecutionContext {
        ToolExecutionContext {
            chat_id: 1,
            channel: "discord".to_string(),
            surface_thread: "123".to_string(),
            chat_type: "discord".to_string(),
            agent_id: agent_id.to_string(),
            channel_log_chat_id: Some(99),
            chain_depth: 0,
            origin_id: String::new(),
            turn_id: String::new(),
            skill_env: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tool_call_id: String::new(),
            scope: ConversationScope::Normal,
            config_snapshot: None,
        }
    }

    #[test]
    fn agent_send_definition_name() {
        let tool = tool_with_agents(test_agents());
        assert_eq!(tool.name(), "agent_send");
    }

    #[test]
    fn agent_send_definition_has_to_and_message() {
        let tool = tool_with_agents(test_agents());
        let def = tool.definition();
        let params = &def.parameters;
        let props = params.get("properties").expect("properties");
        assert!(props.get("to").is_some(), "should have 'to' parameter");
        assert!(
            props.get("message").is_some(),
            "should have 'message' parameter"
        );
        let required = params
            .get("required")
            .expect("required")
            .as_array()
            .expect("array");
        assert!(required.iter().any(|r| r.as_str() == Some("to")));
        assert!(required.iter().any(|r| r.as_str() == Some("message")));
    }

    #[tokio::test]
    async fn agent_send_rejects_unknown_agent() {
        let tool = tool_with_agents(test_agents());
        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "unknown", "message": "hello"}), &ctx)
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("not found"));
    }

    #[tokio::test]
    async fn agent_send_rejects_self_send() {
        let tool = tool_with_agents(test_agents());
        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "lyre", "message": "hello myself"}), &ctx)
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("yourself"));
    }

    #[tokio::test]
    async fn agent_send_prefers_turn_snapshot_for_recipient_and_labels() {
        let (tool, state, _dir) = durable_tool();
        let mut snapshot_config = state.config_manager.current_blocking().config.clone();
        snapshot_config
            .agents
            .get_mut(&AgentId::new("lyre"))
            .expect("source agent")
            .label = "Snapshot Lyre".to_string();
        snapshot_config.agents.remove(&AgentId::new("vega"));
        snapshot_config.agents.insert(
            AgentId::new("snapshot-only"),
            AgentConfig {
                label: "Snapshot Only".to_string(),
                ..Default::default()
            },
        );

        let mut context = test_context_with_agent("lyre");
        context.config_snapshot = Some(Arc::new(
            egopulse_core::config::manager::ConfigSnapshot::new(2, snapshot_config, None),
        ));
        let result = tool
            .execute(
                json!({"to": "snapshot-only", "message": "use fixed config"}),
                &context,
            )
            .await;

        assert!(!result.is_error, "unexpected error: {}", result.content);
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["delivered"], true);
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].input.contains("[Snapshot Lyre → Snapshot Only]"));
    }

    #[tokio::test]
    async fn agent_send_returns_delivered_true() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        assert!(!result.is_error, "unexpected error: {}", result.content);
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["delivered"], true);
        // The turn is durably accepted, not merely queued in memory.
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1, "exactly one target turn should be accepted");
        assert_eq!(turns[0].context.agent_id, "vega");
    }

    #[tokio::test]
    async fn agent_send_returns_delivered_false_when_chain_depth_exceeded() {
        let (tool, state, _dir) = durable_tool();
        let mut ctx = test_context_with_agent("lyre");
        // MAX_AGENT_CHAIN_DEPTH is 4, so chain_depth=4 means target would be 5 and rejected.
        ctx.chain_depth = 4;
        let result = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        assert!(
            !result.is_error,
            "should be success (not error), but delivered=false"
        );
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["delivered"], false);
        assert_eq!(parsed["reason"], "ChainDepthExceeded");
        // No turn should be durably accepted.
        assert!(
            accepted_turns(&state).is_empty(),
            "no turn should be accepted when chain depth exceeded"
        );
    }

    #[tokio::test]
    async fn agent_send_succeeds_at_max_chain_depth_boundary() {
        let (tool, state, _dir) = durable_tool();
        let mut ctx = test_context_with_agent("lyre");
        // chain_depth=3 means target would be 4, which is allowed by the scheduler stop evaluator.
        ctx.chain_depth = 3;
        let result = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        assert!(!result.is_error, "unexpected error: {}", result.content);
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["delivered"], true);
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].context.chain_depth, 4);
    }

    #[tokio::test]
    async fn agent_send_sends_turn_to_target() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "vega", "message": "check this"}), &ctx)
            .await;
        assert!(!result.is_error, "unexpected error: {}", result.content);
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].context.agent_id, "vega");
    }

    #[tokio::test]
    async fn agent_send_request_key_distinguishes_tool_calls() {
        // Regression: two `agent_send` calls within the same parent Turn that
        // target the same agent with the same message (distinct Tool Call IDs)
        // must map to two distinct child Turns. The Tool Call ID is part of the
        // request key so the Channel Log shows both while the target Turn is
        // deduplicated per call.
        let (tool, state, _dir) = durable_tool();
        let mut ctx_a = test_context_with_agent("lyre");
        ctx_a.turn_id = "parent-turn".to_string();
        ctx_a.tool_call_id = "call-1".to_string();
        let _ = tool
            .execute(json!({"to": "vega", "message": "same message"}), &ctx_a)
            .await;

        let mut ctx_b = test_context_with_agent("lyre");
        ctx_b.turn_id = "parent-turn".to_string();
        ctx_b.tool_call_id = "call-2".to_string();
        let _ = tool
            .execute(json!({"to": "vega", "message": "same message"}), &ctx_b)
            .await;

        // Assert on the durable rows themselves: the second submit's await
        // points let the spawned executor advance the first turn's state, so a
        // resumable-state scan is not a stable view of "how many turns exist".
        let conn = egopulse_storage::test_support::connection(&state.db).expect("conn");
        let request_keys: Vec<String> = conn
            .prepare("SELECT request_key FROM turn_runs ORDER BY request_key")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect");
        assert_eq!(
            request_keys.len(),
            2,
            "two distinct tool calls -> two child turns: {request_keys:?}"
        );
        assert!(
            request_keys[0] != request_keys[1]
                && request_keys.iter().any(|key| key.contains("call-1"))
                && request_keys.iter().any(|key| key.contains("call-2")),
            "distinct tool call IDs must yield distinct request keys: {request_keys:?}"
        );
    }

    #[tokio::test]
    async fn agent_send_target_input_format() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let _ = tool
            .execute(json!({"to": "vega", "message": "check this"}), &ctx)
            .await;
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].input.starts_with("[System:"));
        assert!(turns[0].input.contains("[Lyre → Vega]"));
        assert!(turns[0].input.contains("check this"));
    }

    #[tokio::test]
    async fn agent_send_target_input_includes_system_instruction() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let _ = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        let expected_prefix = format!("{AGENT_SEND_SYSTEM_INSTRUCTION}\n\n");
        assert!(
            turns[0].input.starts_with(&expected_prefix),
            "target input should start with system instruction followed by blank line"
        );
        assert!(
            turns[0].input[expected_prefix.len()..].starts_with("[Lyre → Vega]"),
            "display text should follow system instruction"
        );
    }

    #[tokio::test]
    async fn agent_send_target_context_uses_source_channel() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let _ = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].context.channel, "discord");
        assert_eq!(turns[0].context.channel_log_chat_id, Some(99));
    }

    #[tokio::test]
    async fn agent_send_target_context_replaces_source_agent_scope() {
        let (tool, state, _dir) = durable_tool();
        let ctx = test_context_with_agent("lyre");
        let _ = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;
        let turns = accepted_turns(&state);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].context.surface_thread, "123");
        assert_eq!(turns[0].context.session_key(), "discord:123:agent:vega");
    }

    #[tokio::test]
    async fn agent_send_no_channel_log_without_app_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = test_config(dir.path().to_str().expect("utf8"));
        let db =
            Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"));
        let channels = Arc::new(TestChannelRegistry::new());

        // Create the channel_log chat so messages could be stored
        let log_chat_id = call_blocking(Arc::clone(&db), |db| {
            db.resolve_or_create_chat_id("discord", "discord:123:multi-room-log", "channel_log", "")
        })
        .await
        .expect("create log chat");

        config.agents = test_agents();
        // Intake not bound to a runtime: the turn is not durably accepted, so
        // the channel-log side effect must NOT run.
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&db),
            None,
            channels,
            Arc::new(crate::test_support::TestTurnIntake::new()),
            Arc::new(egopulse_core::config::ConfigManager::new(config, None)),
        );
        let ctx = ToolExecutionContext {
            chat_id: 1,
            channel: "discord".to_string(),
            surface_thread: "123".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "lyre".to_string(),
            channel_log_chat_id: Some(log_chat_id),
            chain_depth: 0,
            origin_id: String::new(),
            turn_id: String::new(),
            skill_env: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tool_call_id: String::new(),
            scope: ConversationScope::Normal,
            config_snapshot: None,
        };

        let result = tool
            .execute(json!({"to": "vega", "message": "test msg"}), &ctx)
            .await;
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(
            parsed["delivered"], false,
            "missing TurnContext: not delivered"
        );

        let messages = call_blocking(Arc::clone(&db), move |db| {
            db.get_recent_messages(log_chat_id, 10)
        })
        .await
        .expect("get messages");

        assert!(
            messages.is_empty(),
            "no channel-log side effect without durable acceptance"
        );
    }

    #[tokio::test]
    async fn agent_send_no_side_effects_without_app_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path().to_str().expect("utf8"));
        let db =
            Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"));
        let channels = Arc::new(TestChannelRegistry::new());

        let log_chat_id = call_blocking(Arc::clone(&db), |db| {
            db.resolve_or_create_chat_id("discord", "discord:123:multi-room-log", "channel_log", "")
        })
        .await
        .expect("create log chat");

        let mut config = config;
        config.agents = test_agents();
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&db),
            None,
            channels,
            Arc::new(crate::test_support::TestTurnIntake::new()),
            Arc::new(egopulse_core::config::ConfigManager::new(config, None)),
        );
        let ctx = ToolExecutionContext {
            chat_id: 1,
            channel: "discord".to_string(),
            surface_thread: "123".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "lyre".to_string(),
            channel_log_chat_id: Some(log_chat_id),
            chain_depth: 0,
            origin_id: String::new(),
            turn_id: String::new(),
            skill_env: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tool_call_id: String::new(),
            scope: ConversationScope::Normal,
            config_snapshot: None,
        };

        let _ = tool
            .execute(json!({"to": "vega", "message": "test"}), &ctx)
            .await;

        let messages = call_blocking(Arc::clone(&db), move |db| {
            db.get_recent_messages(log_chat_id, 10)
        })
        .await
        .expect("messages");

        assert!(
            messages.is_empty(),
            "no sender/recipient side effect without durable acceptance"
        );
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::test_support::TestChannelRegistry;
    use crate::test_support::build_sleep_state;
    use crate::tools::Tool;
    use crate::turn::TurnContext;
    use egopulse_core::config::{AgentConfig, AgentId};
    use egopulse_core::test_support::test_config;
    use egopulse_core::turn_contract::deserialize_scheduled_turn;
    use egopulse_storage::storage::{MessageKind, SenderKind, call_blocking};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn multi_agent_config(state_root: &str) -> egopulse_core::config::Config {
        let mut config = test_config(state_root);
        config.agents = HashMap::from([
            (
                AgentId::new("lyre"),
                AgentConfig {
                    label: "Lyre".to_string(),
                    ..Default::default()
                },
            ),
            (
                AgentId::new("vega"),
                AgentConfig {
                    label: "Vega".to_string(),
                    ..Default::default()
                },
            ),
            (
                AgentId::new("nova"),
                AgentConfig {
                    label: "Nova".to_string(),
                    ..Default::default()
                },
            ),
        ]);
        config
    }

    fn multi_agent_tool(
        config: &egopulse_core::config::Config,
    ) -> (AgentSendTool, Arc<egopulse_storage::storage::Database>) {
        let db =
            Arc::new(egopulse_storage::test_support::open_database(&config.db_path()).expect("db"));
        let channels = Arc::new(TestChannelRegistry::new());
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&db),
            None,
            channels,
            Arc::new(crate::test_support::TestTurnIntake::new()),
            Arc::new(egopulse_core::config::ConfigManager::new(
                config.clone(),
                None,
            )),
        );
        (tool, db)
    }

    /// Builds a real `TurnContext` + tool bound to it for the multi-agent config,
    /// so the target turn is durably accepted.
    fn durable_multi_tool(dir: &tempfile::TempDir) -> (AgentSendTool, Arc<TurnContext>) {
        let config = multi_agent_config(dir.path().to_str().expect("utf8"));
        let state = build_sleep_state(config.clone(), None);
        state.supervisor.start_accepting();
        let state_arc = Arc::new(state);
        let intake = Arc::new(crate::test_support::TestTurnIntake::new());
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&state_arc.db),
            None,
            Arc::new(TestChannelRegistry::new()),
            intake.clone(),
            Arc::clone(&state_arc.config_manager),
        );
        intake.bind(&state_arc);
        (tool, state_arc)
    }

    fn test_context_with_agent(agent_id: &str) -> ToolExecutionContext {
        ToolExecutionContext {
            chat_id: 1,
            channel: "discord".to_string(),
            surface_thread: "123".to_string(),
            chat_type: "discord".to_string(),
            agent_id: agent_id.to_string(),
            channel_log_chat_id: None,
            chain_depth: 0,
            origin_id: String::new(),
            turn_id: String::new(),
            skill_env: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tool_call_id: String::new(),
            scope: ConversationScope::Normal,
            config_snapshot: None,
        }
    }

    async fn accepted_turns(state: &TurnContext) -> Vec<ScheduledTurn> {
        state
            .db
            .scan_durable_resumable_turns_after("", "", 100)
            .expect("scan durable turns")
            .into_iter()
            .map(|p| {
                deserialize_scheduled_turn(&p.scheduled_request_json)
                    .expect("deserialize scheduled turn")
            })
            .collect()
    }

    #[tokio::test]
    async fn queued_child_turn_executes_with_acceptance_snapshot_after_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let mut config = multi_agent_config(dir.path().to_str().expect("utf8"));
        egopulse_core::test_support::set_channel_auth_token(
            &mut config,
            &egopulse_core::config::ChannelName::new("web"),
            "web-test-token",
        );
        config.default_agent = AgentId::new("lyre");
        config.default_model = Some("old-global-model".to_string());
        config.max_history_messages = 7;
        let provider = config
            .providers
            .get_mut(&egopulse_core::config::ProviderId::new("openai"))
            .expect("openai provider");
        provider.default_model = "old-provider-model".to_string();
        provider.models.insert(
            "old-provider-model".to_string(),
            egopulse_core::config::ModelConfig::default(),
        );
        egopulse_core::config::persist::save_config_with_secrets(&config, &config_path)
            .expect("save initial config");
        // Reload resolves LOG_LEVEL from the environment before the file, while
        // the initial state comes from `config`; pin it so reload sees no change.
        let _log_level =
            egopulse_core::test_support::EnvVarGuard::set("LOG_LEVEL", &config.log_level);

        let provider = crate::agent_loop::test_support::RecordingProvider::new(
            vec![Ok(crate::llm::MessagesResponse {
                content: "queued response".to_string(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                usage: None,
            })],
            vec![0],
        );
        let state = crate::test_support::build_state_with_config(
            config.clone(),
            Some(Arc::new(provider.clone())),
            Some(config_path.clone()),
            None,
            None,
        );
        state.supervisor.start_accepting();
        let state = Arc::new(state);
        let intake = Arc::new(crate::test_support::TestTurnIntake::new());
        let tool = AgentSendTool::new_with_manager(
            Arc::clone(&state.db),
            None,
            Arc::new(TestChannelRegistry::new()),
            intake.clone(),
            Arc::clone(&state.config_manager),
        );
        intake.bind(&state);

        // Keep the target session busy so agent_send must enqueue its child.
        let blocker = ScheduledTurn {
            turn_id: "blocker".to_string(),
            origin_id: "blocker-origin".to_string(),
            context: {
                let mut context = egopulse_core::conversation::SurfaceContext::new(
                    "discord".to_string(),
                    "scheduler".to_string(),
                    "123".to_string(),
                    "discord".to_string(),
                    "vega".to_string(),
                );
                context.origin_id = "blocker-origin".to_string();
                context
            },
            input: "blocker".to_string(),
            input_kind: TurnInputKind::Direct,
            config_snapshot: Some(state.config_manager.current_blocking()),
            received_at: None,
            response_delivery: ResponseDelivery::Channel,
        };
        assert!(matches!(
            state.turn_scheduler.submit(blocker),
            egopulse_core::turn_contract::ScheduleResult::Started(_)
        ));

        let mut parent_context = test_context_with_agent("lyre");
        parent_context.turn_id = "parent-turn".to_string();
        parent_context.origin_id = "parent-origin".to_string();
        parent_context.config_snapshot = Some(state.config_manager.current_blocking());
        let result = tool
            .execute(
                json!({"to": "vega", "message": "queued with old config"}),
                &parent_context,
            )
            .await;
        assert!(!result.is_error, "unexpected error: {}", result.content);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.content).expect("tool result")["delivered"],
            true
        );

        let mut reloaded = config.clone();
        reloaded.default_model = Some("new-global-model".to_string());
        reloaded.max_history_messages = 99;
        reloaded
            .providers
            .get_mut(&egopulse_core::config::ProviderId::new("openai"))
            .expect("openai provider")
            .default_model = "new-provider-model".to_string();
        reloaded.agents.remove(&AgentId::new("vega"));
        egopulse_core::config::persist::save_config_with_secrets(&reloaded, &config_path)
            .expect("save reloaded config");
        state
            .config_manager
            .reload_from_file()
            .expect("reload config");

        let current = state.config_manager.current_blocking();
        assert!(!current.config.agents.contains_key(&AgentId::new("vega")));
        assert_eq!(current.config.max_history_messages, 99);

        let child = state
            .turn_scheduler
            .on_turn_completed("discord:123:agent:vega")
            .expect("queued child turn");
        let queued_snapshot = child.config_snapshot.as_ref().expect("snapshot");
        assert_eq!(
            queued_snapshot.config.default_model.as_deref(),
            Some("old-global-model")
        );
        assert_eq!(queued_snapshot.config.max_history_messages, 7);
        assert_eq!(
            queued_snapshot
                .config
                .providers
                .get(&egopulse_core::config::ProviderId::new("openai"))
                .expect("old provider")
                .default_model,
            "old-provider-model"
        );
        assert!(
            queued_snapshot
                .config
                .agents
                .contains_key(&AgentId::new("vega"))
        );
        let queued_run = state.db.get_turn_run(&child.turn_id).expect("queued run");
        assert_eq!(queued_run.config_revision, queued_snapshot.revision as i64);
        assert_eq!(
            queued_run.config_fingerprint.as_deref(),
            Some(queued_snapshot.fingerprint.as_str())
        );

        crate::turn::dispatch::execute_scheduled_turn(&state.shared(), child).await;

        assert_eq!(provider.seen_messages().len(), 1);
    }

    #[tokio::test]
    async fn agent_send_in_single_agent_channel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tool, state) = durable_multi_tool(&dir);

        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "vega", "message": "hey vega"}), &ctx)
            .await;
        assert!(!result.is_error, "{}", result.content);

        let turns = accepted_turns(&state).await;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].context.agent_id, "vega");
        assert_eq!(turns[0].context.channel, "discord");
    }

    #[tokio::test]
    async fn agent_send_to_non_existent_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = multi_agent_config(dir.path().to_str().expect("utf8"));
        let (tool, _db) = multi_agent_tool(&config);

        let ctx = test_context_with_agent("lyre");
        let result = tool
            .execute(json!({"to": "unknown", "message": "hello?"}), &ctx)
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("not found"));
    }

    #[tokio::test]
    async fn agent_send_channel_log_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Bind a real runtime so the target turn is durably accepted and the
        // channel-log side effect is allowed to run (only after delivery).
        let (tool, state) = durable_multi_tool(&dir);

        let log_chat_id = call_blocking(Arc::clone(&state.db), |db| {
            db.resolve_or_create_chat_id("discord", "discord:123:multi-room-log", "channel_log", "")
        })
        .await
        .expect("log chat");

        let ctx = ToolExecutionContext {
            chat_id: 1,
            channel: "discord".to_string(),
            surface_thread: "123".to_string(),
            chat_type: "discord".to_string(),
            agent_id: "lyre".to_string(),
            channel_log_chat_id: Some(log_chat_id),
            chain_depth: 0,
            origin_id: String::new(),
            turn_id: String::new(),
            skill_env: Arc::new(std::sync::Mutex::new(HashMap::new())),
            tool_call_id: String::new(),
            scope: ConversationScope::Normal,
            config_snapshot: None,
        };

        let result = tool
            .execute(json!({"to": "vega", "message": "check this design"}), &ctx)
            .await;
        assert!(!result.is_error, "{}", result.content);

        let messages = call_blocking(Arc::clone(&state.db), move |db| {
            db.get_recent_messages(log_chat_id, 10)
        })
        .await
        .expect("messages");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_kind, MessageKind::AgentSend);
        assert_eq!(messages[0].sender_id, "lyre");
        assert_eq!(messages[0].sender_kind, SenderKind::Tool);
        assert_eq!(messages[0].recipient_agent_id.as_deref(), Some("vega"));
        assert!(messages[0].content.contains("[Lyre → Vega]"));
        assert!(messages[0].content.contains("check this design"));
    }

    #[tokio::test]
    async fn agent_send_target_session_independent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tool, state) = durable_multi_tool(&dir);

        let ctx = test_context_with_agent("lyre");
        let _ = tool
            .execute(json!({"to": "vega", "message": "hello"}), &ctx)
            .await;

        let turns = accepted_turns(&state).await;
        assert_eq!(turns.len(), 1);
        assert_ne!(
            turns[0].context.agent_id, ctx.agent_id,
            "target session should be independent from sender"
        );
        assert_eq!(turns[0].context.surface_thread, "123");
        assert_eq!(turns[0].context.session_key(), "discord:123:agent:vega");
    }

    #[tokio::test]
    async fn agent_send_no_channel_log_when_chain_depth_exceeded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = multi_agent_config(dir.path().to_str().expect("utf8"));
        let (tool, db) = multi_agent_tool(&config);

        let log_chat_id = call_blocking(Arc::clone(&db), |db| {
            db.resolve_or_create_chat_id("discord", "discord:123:multi-room-log", "channel_log", "")
        })
        .await
        .expect("log chat");

        let mut ctx = test_context_with_agent("lyre");
        ctx.chain_depth = 4; // exceeds limit
        let result = tool
            .execute(json!({"to": "vega", "message": "should not persist"}), &ctx)
            .await;

        assert!(!result.is_error);
        let parsed: serde_json::Value = serde_json::from_str(&result.content).expect("json");
        assert_eq!(parsed["delivered"], false);

        let messages = call_blocking(Arc::clone(&db), move |db| {
            db.get_recent_messages(log_chat_id, 10)
        })
        .await
        .expect("messages");

        assert!(
            messages.is_empty(),
            "no message should be persisted when chain depth exceeded"
        );
    }

    #[tokio::test]
    async fn existing_tools_not_affected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = test_config(dir.path().to_str().expect("utf8"));
        let skills = Arc::new(egopulse_core::skills::SkillManager::from_dirs(
            config.user_skills_dir().expect("user_skills_dir"),
            config.skills_dir().expect("skills_dir"),
        ));
        let registry = crate::tools::ToolRegistry::new(
            &config,
            skills,
            crate::test_support::state_root_dotenv(&config),
            crate::test_support::unisolated_bash(),
        );

        assert!(registry.is_read_only("read").await);
        assert!(registry.is_read_only("grep").await);
        assert!(!registry.is_read_only("bash").await);
        assert!(!registry.is_read_only("write").await);
    }
}
