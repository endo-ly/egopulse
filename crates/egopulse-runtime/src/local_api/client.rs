//! Client for the runtime's local Unix socket API.

use std::path::PathBuf;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf};
use tokio::net::UnixStream;
use tokio::time::{Duration, timeout};

use egopulse_core::error::{EgoPulseError, LocalApiError};

use super::PROTOCOL_VERSION;
use super::protocol::{
    CommandOutcome, Request, RequestEnvelope, Response, ResponseEnvelope, SessionReference,
    SessionSummary, SessionView,
};

/// The reply needs no I/O, but a busy host can still delay it by seconds.
const RUNTIME_INFO_TIMEOUT: Duration = Duration::from_secs(5);

/// Limit for requests that only touch the database. Commands and turns run the
/// model, so their duration has no useful bound here.
const SHORT_RPC_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct LocalRuntimeClient {
    socket_path: PathBuf,
}

impl LocalRuntimeClient {
    pub async fn connect(socket_path: PathBuf) -> Result<Self, EgoPulseError> {
        let client = Self { socket_path };
        let info = client.runtime_info().await?;
        tracing::debug!(
            version = %info.egopulse_version,
            "connected to local EgoPulse runtime"
        );
        Ok(client)
    }

    pub async fn runtime_info(&self) -> Result<RuntimeInfo, EgoPulseError> {
        let response = self
            .request_once("runtime_info", RUNTIME_INFO_TIMEOUT, Request::RuntimeInfo)
            .await?;
        match response {
            Response::RuntimeInfo { egopulse_version } => Ok(RuntimeInfo { egopulse_version }),
            other => Err(unexpected_response("runtime_info", other)),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, EgoPulseError> {
        let response = self
            .request_once("list_sessions", SHORT_RPC_TIMEOUT, Request::ListSessions)
            .await?;
        match response {
            Response::Sessions { sessions } => Ok(sessions),
            other => Err(unexpected_response("list_sessions", other)),
        }
    }

    pub async fn open_session(
        &self,
        session: SessionReference,
    ) -> Result<SessionView, EgoPulseError> {
        let request = Request::OpenSession { session };
        let response = self
            .request_once("open_session", SHORT_RPC_TIMEOUT, request)
            .await?;
        match response {
            Response::Session { session } => Ok(session),
            other => Err(unexpected_response("open_session", other)),
        }
    }

    pub async fn execute_command(
        &self,
        session: SessionReference,
        text: String,
    ) -> Result<CommandResult, EgoPulseError> {
        let mut lines = self
            .request(Request::ExecuteCommand {
                session,
                text,
                sender_id: Some("local_user".to_string()),
            })
            .await?;
        match read_response(&mut lines).await? {
            Response::CommandFinished {
                outcome,
                effective_provider,
                effective_model,
            } => Ok(CommandResult {
                outcome,
                effective_provider,
                effective_model,
            }),
            other => Err(unexpected_response("execute_command", other)),
        }
    }

    pub async fn stage_followup(
        &self,
        session: SessionReference,
        input: String,
    ) -> Result<super::protocol::FollowupOutcome, EgoPulseError> {
        let request = Request::StageFollowup { session, input };
        let response = self
            .request_once("stage_followup", SHORT_RPC_TIMEOUT, request)
            .await?;
        match response {
            Response::FollowupFinished { outcome } => Ok(outcome),
            other => Err(unexpected_response("stage_followup", other)),
        }
    }

    pub async fn execute_turn<F>(
        &self,
        session: SessionReference,
        prompt: String,
        on_event: F,
    ) -> Result<(), EgoPulseError>
    where
        F: Fn(super::protocol::TurnEvent) + Send + Sync + 'static,
    {
        let mut lines = self
            .request(Request::ExecuteTurn { session, prompt })
            .await?;
        loop {
            match read_response(&mut lines).await? {
                Response::TurnEvent { event } => on_event(event),
                Response::TurnFinished => return Ok(()),
                other => return Err(unexpected_response("execute_turn", other)),
            }
        }
    }

    /// Sends a request and waits at most `limit` for its single response.
    async fn request_once(
        &self,
        operation: &'static str,
        limit: Duration,
        request: Request,
    ) -> Result<Response, EgoPulseError> {
        timeout(limit, async {
            let mut lines = self.request(request).await?;
            read_response(&mut lines).await
        })
        .await
        .map_err(|_| LocalApiError::RequestTimedOut { operation })?
    }

    async fn request(
        &self,
        request: Request,
    ) -> Result<Lines<BufReader<ReadHalf<UnixStream>>>, EgoPulseError> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|error| map_connect_error(&self.socket_path, error))?;
        let (read_half, mut write_half) = tokio::io::split(stream);
        let envelope = serde_json::to_vec(&RequestEnvelope::new(request))
            .map_err(|source| LocalApiError::SerializeFailed { source })?;
        write_half
            .write_all(&envelope)
            .await
            .map_err(|source| LocalApiError::ConnectionWriteFailed { source })?;
        write_half
            .write_all(b"\n")
            .await
            .map_err(|source| LocalApiError::ConnectionWriteFailed { source })?;
        write_half
            .flush()
            .await
            .map_err(|source| LocalApiError::ConnectionWriteFailed { source })?;
        Ok(BufReader::new(read_half).lines())
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeInfo {
    pub(crate) egopulse_version: String,
}

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub outcome: CommandOutcome,
    pub effective_provider: String,
    pub effective_model: String,
}

async fn read_response(
    lines: &mut Lines<BufReader<ReadHalf<UnixStream>>>,
) -> Result<Response, EgoPulseError> {
    let line = lines
        .next_line()
        .await
        .map_err(|source| LocalApiError::ConnectionReadFailed { source })?
        .ok_or(LocalApiError::ConnectionClosed)?;
    let envelope: ResponseEnvelope =
        serde_json::from_str(&line).map_err(|source| LocalApiError::InvalidResponse { source })?;
    if envelope.protocol_version != PROTOCOL_VERSION {
        return Err(EgoPulseError::RuntimeProtocolMismatch {
            expected: PROTOCOL_VERSION,
            actual: envelope.protocol_version,
        });
    }
    match envelope.response {
        Response::ProtocolMismatch { expected, actual } => {
            Err(EgoPulseError::RuntimeProtocolMismatch { expected, actual })
        }
        Response::Error { message } => Err(LocalApiError::ServerError { message }.into()),
        response => Ok(response),
    }
}

fn map_connect_error(path: &std::path::Path, error: std::io::Error) -> EgoPulseError {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            tracing::debug!(socket = %path.display(), error = %error, "runtime socket unavailable");
            EgoPulseError::RuntimeUnavailable
        }
        _ => LocalApiError::ConnectFailed {
            path: path.to_path_buf(),
            source: error,
        }
        .into(),
    }
}

fn unexpected_response(operation: &'static str, response: Response) -> EgoPulseError {
    LocalApiError::UnexpectedResponse {
        operation,
        detail: format!("{response:?}"),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_api::protocol::{Response, ResponseEnvelope};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn missing_socket_reports_runtime_unavailable() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing.sock");

        // Act
        let error = LocalRuntimeClient::connect(path)
            .await
            .expect_err("must fail");

        // Assert
        assert!(matches!(error, EgoPulseError::RuntimeUnavailable));
    }

    #[tokio::test]
    async fn protocol_mismatch_is_rejected_during_connect() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("egopulse.sock");
        let listener = UnixListener::bind(&path).expect("bind socket");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut lines = BufReader::new(read_half).lines();
            lines.next_line().await.expect("read request");
            let response = ResponseEnvelope {
                protocol_version: PROTOCOL_VERSION,
                response: Response::ProtocolMismatch {
                    expected: PROTOCOL_VERSION,
                    actual: PROTOCOL_VERSION + 1,
                },
            };
            let mut bytes = serde_json::to_vec(&response).expect("encode response");
            bytes.push(b'\n');
            write_half.write_all(&bytes).await.expect("write response");
        });

        // Act
        let error = LocalRuntimeClient::connect(path)
            .await
            .expect_err("must reject");
        server.await.expect("join server");

        // Assert
        assert!(matches!(
            error,
            EgoPulseError::RuntimeProtocolMismatch {
                expected: PROTOCOL_VERSION,
                actual: value,
            } if value == PROTOCOL_VERSION + 1
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn short_requests_give_up_on_a_runtime_that_never_answers() {
        // Arrange: connections queue in the backlog and are never served.
        let dir = tempfile::tempdir().expect("tempdir");
        let socket_path = dir.path().join("egopulse.sock");
        let _listener = UnixListener::bind(&socket_path).expect("bind socket");
        let client = LocalRuntimeClient { socket_path };
        let session = || SessionReference::Existing { chat_id: 1 };

        // Act
        let results = timeout(Duration::from_secs(3_600), async {
            [
                client.list_sessions().await.map(|_| ()),
                client.open_session(session()).await.map(|_| ()),
                client
                    .stage_followup(session(), "hi".to_string())
                    .await
                    .map(|_| ()),
            ]
        })
        .await
        .expect("requests must be bounded");

        // Assert
        for result in results {
            assert!(matches!(
                result,
                Err(EgoPulseError::LocalApi(
                    LocalApiError::RequestTimedOut { .. }
                ))
            ));
        }
    }
}
