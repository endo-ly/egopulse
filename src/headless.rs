//! `egopulse -p`: answers one prompt on stdout.

use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use egopulse_core::config::Config;
use egopulse_core::conversation::{ConversationScope, SurfaceContext};
use egopulse_core::error::{ClassifiedError, EgoPulseError};
use egopulse_core::messages::Message;
use egopulse_runtime::agent_loop::process_turn;
use egopulse_runtime::llm::{
    HeaderContext, RetryFailure, RetryPolicy, complete_response, create_provider,
};
use egopulse_storage::storage::call_blocking;
use thiserror::Error;
use tracing::warn;

use crate::app::AppState;
use crate::{CliError, load_config};

/// Conversation a headless prompt belongs to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionTarget {
    Named(String),
    Latest,
    /// Ask the model directly, without agent, tools, or history.
    OneShot,
}

impl SessionTarget {
    pub(crate) fn from_args(session: Option<String>, continue_latest: bool) -> Self {
        match session {
            Some(session) => Self::Named(session),
            None if continue_latest => Self::Latest,
            None => Self::OneShot,
        }
    }
}

/// Answers one prompt on stdout. Ctrl-C ends it quietly.
pub(crate) async fn run_headless(
    prompt: Option<String>,
    target: SessionTarget,
) -> Result<(), CliError> {
    let prompt = combine_prompt(prompt, read_piped_stdin()?)?;
    let (config, path) = load_config(Config::load)?;

    let response = match target {
        SessionTarget::OneShot => ask_model(&config, &prompt).await?,
        SessionTarget::Named(session) => {
            let state = AppState::build(config, path).await?;
            ask_in_session(&state, session, &prompt).await?
        }
        SessionTarget::Latest => {
            let state = AppState::build(config, path).await?;
            let session = latest_session(&state).await?;
            ask_in_session(&state, session, &prompt).await?
        }
    };

    match response {
        Some(response) => write_stdout(&response),
        None => Ok(()),
    }
}

/// Reads stdin unless it is a terminal. Empty input counts as absent.
fn read_piped_stdin() -> Result<Option<String>, CliError> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let text = io::read_to_string(stdin.lock()).map_err(|source| CliError::Io {
        operation: "read stdin",
        source,
    })?;
    Ok(Some(text).filter(|text| !text.is_empty()))
}

fn combine_prompt(
    argument: Option<String>,
    stdin: Option<String>,
) -> Result<String, HeadlessError> {
    match (argument, stdin) {
        (Some(argument), Some(stdin)) => Ok(format!("{argument}\n\n{stdin}")),
        (Some(prompt), None) | (None, Some(prompt)) => Ok(prompt),
        (None, None) => Err(HeadlessError::NoPrompt),
    }
}

async fn latest_session(state: &AppState) -> Result<String, CliError> {
    let sessions = call_blocking(Arc::clone(&state.turn.db), |db| db.list_sessions())
        .await
        .map_err(EgoPulseError::from)?;
    let latest = sessions
        .into_iter()
        .next()
        .ok_or(HeadlessError::NoSessions)?;
    Ok(latest.surface_thread)
}

async fn ask_in_session(
    state: &AppState,
    session: String,
    prompt: &str,
) -> Result<Option<String>, EgoPulseError> {
    let snapshot = state.turn.config_manager.current_blocking();
    let context = SurfaceContext {
        channel: "cli".to_string(),
        surface_user: "local_user".to_string(),
        surface_thread: session,
        chat_type: "cli".to_string(),
        agent_id: snapshot.config.default_agent.to_string(),
        channel_log_chat_id: None,
        chain_depth: 0,
        origin_id: String::new(),
        trace_id: String::new(),
        scope: ConversationScope::Normal,
        request_key: String::new(),
    };
    let services = state.turn.turn_services();
    until_interrupted(process_turn(&services, &context, prompt)).await
}

async fn ask_model(config: &Config, prompt: &str) -> Result<Option<String>, EgoPulseError> {
    /// Covers the whole request, so retries never extend the worst case.
    const DEADLINE: Duration = Duration::from_secs(300);

    let llm = create_provider(
        &config.resolve_global_llm(),
        &HeaderContext::process_global(),
    )?;
    let messages = Arc::new(vec![Message::user(prompt)]);
    until_interrupted(async {
        let response = complete_response(
            RetryPolicy::new(tokio::time::Instant::now() + DEADLINE),
            || llm.send_message("", Arc::clone(&messages), None),
            |attempt, delay, error| {
                let delay_ms = delay.as_millis() as u64;
                warn!(attempt, delay_ms, %error, "ask LLM request failed; retrying");
            },
        )
        .await
        .map_err(RetryFailure::into_llm_error)?;
        Ok(response.content)
    })
    .await
}

/// Resolves to `None` when Ctrl-C arrives before `response`.
async fn until_interrupted(
    response: impl Future<Output = Result<String, EgoPulseError>>,
) -> Result<Option<String>, EgoPulseError> {
    tokio::select! {
        response = response => match response {
            Err(EgoPulseError::ShutdownRequested) => Ok(None),
            response => response.map(Some),
        },
        _ = tokio::signal::ctrl_c() => Ok(None),
    }
}

fn write_stdout(response: &str) -> Result<(), CliError> {
    writeln!(io::stdout().lock(), "{response}").map_err(|source| CliError::Io {
        operation: "write stdout",
        source,
    })
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum HeadlessError {
    #[error("no prompt: pass PROMPT or pipe stdin")]
    NoPrompt,
    #[error("no sessions available to continue")]
    NoSessions,
}

impl ClassifiedError for HeadlessError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::NoPrompt => "headless_no_prompt",
            Self::NoSessions => "headless_no_sessions",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_combines_the_argument_and_stdin() {
        let prompt = |argument: Option<&str>, stdin: Option<&str>| {
            combine_prompt(argument.map(str::to_string), stdin.map(str::to_string))
        };

        assert_eq!(prompt(Some("a"), Some("b")), Ok("a\n\nb".to_string()));
        assert_eq!(prompt(Some("a"), None), Ok("a".to_string()));
        assert_eq!(prompt(None, Some("b")), Ok("b".to_string()));
        assert_eq!(prompt(None, None), Err(HeadlessError::NoPrompt));
    }

    #[tokio::test]
    async fn continuing_without_any_session_is_an_error() {
        // Arrange
        let root = tempfile::tempdir().expect("tempdir");
        let config = egopulse_core::test_support::test_config(root.path().to_str().unwrap());
        let state = AppState::build_for_sleep(config, None).expect("app state");

        // Act
        let latest = latest_session(&state).await;

        // Assert
        assert!(matches!(
            latest,
            Err(CliError::Headless(HeadlessError::NoSessions))
        ));
    }
}
