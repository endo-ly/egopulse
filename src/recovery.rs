//! Recovery of failed runs.
//!
//! A failed Turn or Pulse activation leaves its completed work in the
//! conversation. Recovery does not replay the failed run; it starts a new run in
//! the same conversation whose input tells the agent what failed, so the agent
//! continues from the saved history without repeating completed side effects.
//!
//! This module owns the source-independent rules: how a failure is classified,
//! whether and when a recovery is attempted, and the texts that describe a
//! failure and a recovery to the user and to the model.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::error::{EgoPulseError, LlmError};

/// Delay before each recovery attempt, indexed by the attempt that failed.
const BACKOFF: [Duration; 2] = [Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];

/// Why a run failed, as far as recovery is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureClass {
    /// The provider or network failed temporarily (429, 5xx, connection loss,
    /// deadline). The same request is expected to succeed later.
    Transient,
    /// The provider answered with a response that could not be used.
    Malformed,
    /// The run was stopped from outside: timeout, panic, shutdown or restart.
    Interrupted,
    /// Retrying cannot change the outcome (configuration, authentication,
    /// context size, validation).
    Permanent,
}

impl FailureClass {
    /// Classifies the error that ended a run.
    pub(crate) fn of(error: &EgoPulseError) -> Self {
        match error {
            EgoPulseError::Llm(LlmError::InvalidResponse(_)) => Self::Malformed,
            EgoPulseError::Llm(error)
                if error.is_retryable() || matches!(error, LlmError::DeadlineExceeded) =>
            {
                Self::Transient
            }
            EgoPulseError::ShutdownRequested
            | EgoPulseError::ActivationTimeout { .. }
            | EgoPulseError::ActivationPanicked(_) => Self::Interrupted,
            _ => Self::Permanent,
        }
    }

    /// Stable identifier persisted as `recoveries.failure_class`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Malformed => "malformed",
            Self::Interrupted => "interrupted",
            Self::Permanent => "permanent",
        }
    }

    /// Total number of runs allowed for one failure chain, including the
    /// original run. `None` means the failure is not recovered.
    fn max_attempts(self) -> Option<u32> {
        match self {
            Self::Transient => Some(3),
            Self::Malformed | Self::Interrupted => Some(2),
            Self::Permanent => None,
        }
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FailureClass {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "transient" => Ok(Self::Transient),
            "malformed" => Ok(Self::Malformed),
            "interrupted" => Ok(Self::Interrupted),
            "permanent" => Ok(Self::Permanent),
            other => Err(format!("invalid FailureClass: {other}")),
        }
    }
}

/// A recovery decided for a failed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveryPlan {
    /// Attempt number of the recovery run (the original run is attempt 1).
    pub(crate) attempt: u32,
    /// Earliest time the recovery run may start.
    pub(crate) due_at: DateTime<Utc>,
}

/// Decides whether a failed run is recovered and when.
///
/// `failed_attempt` is the attempt number of the run that failed. Returns
/// `None` when the class is not recoverable or the chain has used all of its
/// attempts.
pub(crate) fn plan(
    class: FailureClass,
    failed_attempt: u32,
    now: DateTime<Utc>,
) -> Option<RecoveryPlan> {
    let max_attempts = class.max_attempts()?;
    if failed_attempt == 0 || failed_attempt >= max_attempts {
        return None;
    }
    let backoff_index = usize::try_from(failed_attempt - 1)
        .unwrap_or(usize::MAX)
        .min(BACKOFF.len() - 1);
    let backoff = chrono::Duration::from_std(BACKOFF[backoff_index]).ok()?;
    Some(RecoveryPlan {
        attempt: failed_attempt + 1,
        due_at: now + backoff,
    })
}

/// User-facing sentence appended to a failure entry when a recovery is planned.
pub(crate) fn scheduled_notice(plan: &RecoveryPlan, now: DateTime<Utc>) -> String {
    let seconds = (plan.due_at - now).num_seconds().max(0);
    let minutes = ((seconds + 59) / 60).max(1);
    format!("EgoPulse will try to continue automatically in about {minutes} minutes.")
}

/// Kind of a system event written into a conversation for the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemEventKind {
    /// A Turn ended without a final response.
    TurnFailure,
    /// A Pulse activation ended without a result.
    PulseFailure,
    /// A new Turn that continues a failed one.
    TurnRecovery,
}

impl SystemEventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::TurnFailure => "turn_failure",
            Self::PulseFailure => "pulse_failure",
            Self::TurnRecovery => "turn_recovery",
        }
    }
}

/// Renders a runtime event as model input.
///
/// System events are not said by the user or the agent. The tag keeps them
/// distinguishable from direct input while still reaching the model in the
/// conversation order.
pub(crate) fn system_event(kind: SystemEventKind, text: &str) -> String {
    format!(
        "<system-event kind=\"{}\">\n{}\n</system-event>",
        kind.as_str(),
        text.trim()
    )
}

/// Input of a Turn that recovers a failed one.
///
/// The failed Turn's completed phases are already in the conversation, so the
/// input asks the agent to continue from them instead of replaying the request.
/// Tools whose result is unknown are named so the agent checks their effect
/// before acting again.
pub(crate) fn recovery_input(
    class: FailureClass,
    attempt: u32,
    unknown_tools: &[String],
) -> String {
    let reason = match class {
        FailureClass::Transient => "the model provider failed temporarily",
        FailureClass::Malformed => "the model returned a response that could not be used",
        FailureClass::Interrupted => "the runtime stopped before the turn finished",
        FailureClass::Permanent => "the turn failed",
    };
    let mut input = format!(
        "The previous turn ended without a final response because {reason}.\n\
         This is automatic recovery attempt {attempt}.\n\
         Review the conversation above, including the saved tool results, and continue the unfinished request.\n\
         Do not repeat side effects that already completed."
    );
    if !unknown_tools.is_empty() {
        input.push_str(&format!(
            "\nThe result of these tool calls is unknown: {}. Check their effect before acting again.",
            unknown_tools.join(", ")
        ));
    }
    input.push_str("\nIf continuing is no longer needed or is unsafe, say so briefly.");
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).expect("timestamp")
    }

    #[test]
    fn transient_failures_are_retried_twice_with_growing_backoff() {
        // Arrange
        let now = at(1_000);

        // Act
        let first = plan(FailureClass::Transient, 1, now);
        let second = plan(FailureClass::Transient, 2, now);
        let third = plan(FailureClass::Transient, 3, now);

        // Assert
        assert_eq!(
            first,
            Some(RecoveryPlan {
                attempt: 2,
                due_at: at(1_000 + 5 * 60),
            })
        );
        assert_eq!(
            second,
            Some(RecoveryPlan {
                attempt: 3,
                due_at: at(1_000 + 15 * 60),
            })
        );
        assert_eq!(third, None);
    }

    #[test]
    fn malformed_and_interrupted_failures_are_retried_once() {
        // Arrange
        let now = at(0);

        // Act / Assert
        for class in [FailureClass::Malformed, FailureClass::Interrupted] {
            assert_eq!(plan(class, 1, now).map(|plan| plan.attempt), Some(2));
            assert_eq!(
                plan(class, 2, now),
                None,
                "{class} must stop after one retry"
            );
        }
    }

    #[test]
    fn permanent_failures_are_never_recovered() {
        // Act
        let planned = plan(FailureClass::Permanent, 1, at(0));

        // Assert
        assert_eq!(planned, None);
    }

    #[test]
    fn classifies_provider_and_runtime_errors() {
        // Arrange
        let rate_limited = EgoPulseError::Llm(LlmError::ApiError {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            body_preview: String::new(),
            retry_after_secs: None,
        });
        let unauthorized = EgoPulseError::Llm(LlmError::ApiError {
            status: reqwest::StatusCode::UNAUTHORIZED,
            body_preview: String::new(),
            retry_after_secs: None,
        });

        // Act / Assert
        assert_eq!(FailureClass::of(&rate_limited), FailureClass::Transient);
        assert_eq!(
            FailureClass::of(&EgoPulseError::Llm(LlmError::DeadlineExceeded)),
            FailureClass::Transient
        );
        assert_eq!(
            FailureClass::of(&EgoPulseError::Llm(LlmError::InvalidResponse(
                "assistant content was empty".to_string()
            ))),
            FailureClass::Malformed
        );
        assert_eq!(
            FailureClass::of(&EgoPulseError::ShutdownRequested),
            FailureClass::Interrupted
        );
        assert_eq!(
            FailureClass::of(&EgoPulseError::ActivationTimeout { secs: 2700 }),
            FailureClass::Interrupted
        );
        assert_eq!(
            FailureClass::of(&EgoPulseError::ActivationPanicked("boom".to_string())),
            FailureClass::Interrupted
        );
        assert_eq!(FailureClass::of(&unauthorized), FailureClass::Permanent);
        assert_eq!(
            FailureClass::of(&EgoPulseError::Internal("boom".to_string())),
            FailureClass::Permanent
        );
    }

    #[test]
    fn failure_class_round_trips_through_its_stored_name() {
        for class in [
            FailureClass::Transient,
            FailureClass::Malformed,
            FailureClass::Interrupted,
            FailureClass::Permanent,
        ] {
            assert_eq!(class.as_str().parse::<FailureClass>(), Ok(class));
        }
    }

    #[test]
    fn scheduled_notice_rounds_up_to_whole_minutes() {
        // Arrange
        let now = at(0);
        let plan = RecoveryPlan {
            attempt: 2,
            due_at: at(4 * 60 + 1),
        };

        // Act
        let notice = scheduled_notice(&plan, now);

        // Assert
        assert_eq!(
            notice,
            "EgoPulse will try to continue automatically in about 5 minutes."
        );
    }

    #[test]
    fn recovery_input_names_tools_with_unknown_results() {
        // Act
        let input = recovery_input(
            FailureClass::Interrupted,
            2,
            &["shell".to_string(), "write".to_string()],
        );

        // Assert
        assert!(input.starts_with(
            "The previous turn ended without a final response because the runtime stopped before the turn finished."
        ));
        assert!(input.contains("This is automatic recovery attempt 2."));
        assert!(input.contains("Do not repeat side effects that already completed."));
        assert!(input.contains(
            "The result of these tool calls is unknown: shell, write. Check their effect before acting again."
        ));
    }

    #[test]
    fn recovery_input_omits_the_unknown_tool_line_when_every_result_is_known() {
        // Act
        let input = recovery_input(FailureClass::Transient, 3, &[]);

        // Assert
        assert!(!input.contains("unknown"));
        assert!(input.ends_with("If continuing is no longer needed or is unsafe, say so briefly."));
    }

    #[test]
    fn system_event_wraps_text_with_its_kind() {
        // Act
        let rendered = system_event(SystemEventKind::TurnFailure, "  LLM API rate limited.\n");

        // Assert
        assert_eq!(
            rendered,
            "<system-event kind=\"turn_failure\">\nLLM API rate limited.\n</system-event>"
        );
    }
}
