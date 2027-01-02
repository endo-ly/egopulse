//! Pulse API endpoints: an agent's intentions with their next firing, and the
//! run history for auditing.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::Utc;
use serde::Deserialize;

use super::agents::resolved_agent_id;
use super::{
    ApiError, ApiResult, WebState, clamp_run_limit, internal_error, not_found, parse_before,
    parse_statuses,
};
use egopulse_runtime::pulse::capsule::{HomeSurface, resolve_home_surface};
use egopulse_storage::pulse_core::definition::{
    DeliverySpec, TemporalIntention, TemporalSchedule, load_pulse_definition,
};
use egopulse_storage::pulse_core::next_due::{NextDue, resolve_next_due};
use egopulse_storage::storage::{PulseRun, PulseRunStatus, call_blocking};

/// Runs per intention shown as its recent results.
const RECENT_RUNS_PER_INTENTION: usize = 10;

#[derive(Deserialize)]
pub(super) struct PulseRunsQuery {
    agent_id: String,
    /// Comma-separated statuses; every status when absent.
    status: Option<String>,
    /// The `started_at` and id of the oldest run already returned, for paging
    /// back through history.
    before: Option<String>,
    limit: Option<usize>,
}

/// Returns the agent's Pulse definition: the agent-level switch, the default
/// delivery, and each intention with its next firing, the conversation it
/// would be delivered to now, and recent runs.
///
/// The delivery conversation (`target`) is resolved the same way the
/// scheduler resolves it at firing time; it is null when nothing resolves, in
/// which case a firing is skipped.
///
/// A `PULSE.yaml` that fails to parse is reported in `error` with no
/// intentions, so the screen can show what the scheduler is skipping.
///
/// # Errors
///
/// Returns `404` for an unknown agent and `500` on database errors.
pub(super) async fn get_agent_pulse(
    State(state): State<WebState>,
    Path(agent_id): Path<String>,
) -> ApiResult {
    let agent_id =
        resolved_agent_id(&state, &agent_id).ok_or_else(|| not_found("agent_not_found"))?;
    let timezone = state
        .turn
        .config_manager
        .current_blocking()
        .config
        .timezone
        .clone();
    let state_root = PathBuf::from(&state.turn.config.state_root);
    let agent = agent_id.as_str().to_string();
    let definition =
        tokio::task::spawn_blocking(move || load_pulse_definition(&state_root, &agent))
            .await
            .map_err(|error| {
                tracing::warn!(%error, "pulse definition task panicked");
                internal_error()
            })?;
    let definition = match definition {
        Ok(definition) => definition,
        Err(error) => {
            return Ok(Json(serde_json::json!({
                "ok": true,
                "pulse": {
                    "enabled": null,
                    "error": error.to_string(),
                    "timezone": timezone,
                    "default_delivery": null,
                    "intentions": [],
                }
            })));
        }
    };

    let now = Utc::now();
    let channel_names = state.turn.channels.names();
    let available_channels: Vec<&str> = channel_names.iter().map(String::as_str).collect();
    // Intentions without an explicit delivery all fall back to the same
    // auto-resolved home surface, so resolve it once instead of per intention.
    let auto_target = if definition.default_delivery.is_none()
        && definition
            .intentions
            .iter()
            .any(|intention| intention.delivery.is_none())
    {
        resolve_home_surface(&state.turn.db, agent_id.as_str(), &available_channels, None)
            .await
            .map_err(storage_error)?
    } else {
        None
    };
    let mut intentions = Vec::with_capacity(definition.intentions.len());
    for intention in &definition.intentions {
        let delivery = intention
            .delivery
            .as_ref()
            .or(definition.default_delivery.as_ref());
        let target = match delivery {
            Some(spec) => resolve_home_surface(
                &state.turn.db,
                agent_id.as_str(),
                &available_channels,
                Some(spec),
            )
            .await
            .map_err(storage_error)?,
            None => auto_target.clone(),
        };
        let next = if definition.enabled && intention.enabled {
            let next =
                resolve_next_due(&state.turn.db, agent_id.as_str(), intention, &timezone, now)
                    .await
                    .map_err(storage_error)?;
            Some(next_due_json(next))
        } else {
            None
        };
        let recent_runs = {
            let agent = agent_id.as_str().to_string();
            let intention_id = intention.id.clone();
            call_blocking(Arc::clone(&state.turn.db), move |db| {
                db.list_pulse_runs(
                    &agent,
                    Some(&intention_id),
                    &[],
                    None,
                    RECENT_RUNS_PER_INTENTION,
                )
            })
            .await
            .map_err(storage_error)?
        };
        intentions.push(intention_json(
            intention,
            next,
            target.as_ref(),
            &recent_runs,
        ));
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "pulse": {
            "enabled": definition.enabled,
            "error": null,
            "timezone": timezone,
            "default_delivery": definition.default_delivery.as_ref().map(delivery_json),
            "intentions": intentions,
        }
    })))
}

/// Lists an agent's pulse runs, newest first.
///
/// Query parameters:
/// - `agent_id`: the agent whose runs to list
/// - `status` (optional): comma-separated statuses to keep
/// - `before` (optional): cursor of the oldest run already returned, so the
///   caller can page back through the whole history
/// - `limit` (optional, default 20, at most 200): maximum number of runs
///
/// `has_more` says whether older runs exist beyond the returned page.
///
/// # Errors
///
/// Returns `400` for an unknown status or `before` value and `500` on database
/// errors.
pub(super) async fn list_pulse_runs(
    State(state): State<WebState>,
    Query(query): Query<PulseRunsQuery>,
) -> ApiResult {
    let statuses = parse_statuses::<PulseRunStatus>(query.status.as_deref())?;
    let before = parse_before(query.before.as_deref())?;
    let limit = clamp_run_limit(query.limit);
    let agent_id = query.agent_id;
    let (runs, has_more) = call_blocking(Arc::clone(&state.turn.db), move |db| {
        // One row past the page tells us whether older runs exist.
        let mut runs =
            db.list_pulse_runs(&agent_id, None, &statuses, before.as_ref(), limit + 1)?;
        let has_more = runs.len() > limit;
        runs.truncate(limit);
        Ok((runs, has_more))
    })
    .await
    .map_err(storage_error)?;

    Ok(Json(serde_json::json!({
        "ok": true,
        "runs": runs.iter().map(pulse_run_json).collect::<Vec<_>>(),
        "has_more": has_more,
    })))
}

/// Returns one pulse run with the attention it was activated with and, for
/// a delivered notification, the session it was delivered to.
///
/// # Errors
///
/// Returns `404` when the run does not exist and `500` on database errors.
pub(super) async fn get_pulse_run_detail(
    State(state): State<WebState>,
    Path(run_id): Path<String>,
) -> ApiResult {
    let run = call_blocking(Arc::clone(&state.turn.db), move |db| {
        db.get_pulse_run(&run_id)
    })
    .await
    .map_err(storage_error)?
    .ok_or_else(|| not_found("not_found"))?;

    let chat = match run.chat_id {
        Some(chat_id) => call_blocking(Arc::clone(&state.turn.db), move |db| {
            db.get_chat_by_id(chat_id)
        })
        .await
        .map_err(storage_error)?,
        None => None,
    };

    let mut run_json = pulse_run_json(&run);
    run_json["attention_snapshot"] = serde_json::json!(run.attention_snapshot);
    run_json["delivery"] = serde_json::json!(chat.map(|chat| serde_json::json!({
        "channel": chat.channel,
        "external_chat_id": chat.external_chat_id,
        "session_key": session_key(chat.chat_id),
    })));

    Ok(Json(serde_json::json!({"ok": true, "run": run_json})))
}

fn pulse_run_json(run: &PulseRun) -> serde_json::Value {
    serde_json::json!({
        "id": run.id,
        "agent_id": run.agent_id,
        "intention_id": run.intention_id,
        "status": run.status.to_string(),
        "started_at": run.started_at,
        "finished_at": run.finished_at,
        "output_kind": run.output_kind.map(|kind| kind.to_string()),
        "output_text": run.output_text,
        "error_message": run.error_message,
    })
}

/// The WebUI's key for the session of a chat.
fn session_key(chat_id: i64) -> String {
    format!("chat:{chat_id}")
}

fn intention_json(
    intention: &TemporalIntention,
    next: Option<serde_json::Value>,
    target: Option<&HomeSurface>,
    recent_runs: &[PulseRun],
) -> serde_json::Value {
    serde_json::json!({
        "id": intention.id,
        "enabled": intention.enabled,
        "schedule": schedule_json(&intention.schedule),
        "attention": intention.attention,
        "delivery": intention.delivery.as_ref().map(delivery_json),
        "target": target.map(|surface| serde_json::json!({
            "channel": surface.channel,
            "session_key": session_key(surface.chat_id),
        })),
        "next": next,
        "recent_runs": recent_runs
            .iter()
            .map(|run| serde_json::json!({
                "id": run.id,
                "status": run.status.to_string(),
                "output_kind": run.output_kind.map(|kind| kind.to_string()),
                "started_at": run.started_at,
            }))
            .collect::<Vec<_>>(),
    })
}

fn schedule_json(schedule: &TemporalSchedule) -> serde_json::Value {
    match schedule {
        TemporalSchedule::Daily { at } => serde_json::json!({"kind": "daily", "at": at}),
        TemporalSchedule::Weekly { day, at } => {
            serde_json::json!({"kind": "weekly", "day": day, "at": at})
        }
        TemporalSchedule::Interval { interval_days, at } => {
            serde_json::json!({"kind": "interval", "interval_days": interval_days, "at": at})
        }
        TemporalSchedule::Once { date, at } => {
            serde_json::json!({"kind": "once", "date": date, "at": at})
        }
    }
}

fn delivery_json(delivery: &DeliverySpec) -> serde_json::Value {
    serde_json::json!({
        "channel": delivery.channel,
        "external_chat_id": delivery.external_chat_id,
    })
}

fn next_due_json(next: NextDue) -> serde_json::Value {
    let (state, at) = match next {
        NextDue::DueNow => ("due_now", None),
        NextDue::At(instant) => ("scheduled", Some(instant.to_rfc3339())),
        NextDue::AttemptedThisPeriod => ("attempted_this_period", None),
        NextDue::AttemptedOnce => ("attempted_once", None),
        NextDue::NoUpcoming => ("no_upcoming", None),
    };
    serde_json::json!({"state": state, "at": at})
}

fn storage_error(error: egopulse_core::error::StorageError) -> ApiError {
    tracing::warn!(%error, "pulse api storage failure");
    internal_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use chrono::{Datelike, Duration};

    use async_trait::async_trait;

    use crate::ChannelRegistry;
    use egopulse_core::ports::channel::ChannelAdapter;
    use egopulse_storage::storage::PulseOutputKind;

    /// A sendable channel, so delivery targets on it can resolve.
    struct StubAdapter(&'static str);

    #[async_trait]
    impl ChannelAdapter for StubAdapter {
        fn name(&self) -> &str {
            self.0
        }
        async fn send_text(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn web_state(dir: &tempfile::TempDir) -> WebState {
        let state_root = dir.path().to_string_lossy().to_string();
        let config = egopulse_core::test_support::test_config(&state_root);
        let mut channels = ChannelRegistry::new();
        channels.register(Arc::new(StubAdapter("discord")));
        channels.register(Arc::new(StubAdapter("web")));
        let app_state = egopulse_runtime::test_support::build_state_with_config(
            config,
            None,
            None,
            None,
            Some(Arc::new(channels)),
        );
        WebState {
            turn: Arc::new(app_state.clone()),
            mcp_manager: None,
            instance_lock_held: false,
            config_path: None,
            run_hub: super::super::RunHub::default(),
            active_ws_connections: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            push: crate::web::push::test_transport(),
        }
    }

    fn write_pulse(dir: &tempfile::TempDir, yaml: &str) {
        let path = dir.path().join("agents/default/PULSE.yaml");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, yaml).expect("write PULSE.yaml");
    }

    fn runs_query(status: Option<&str>) -> Query<PulseRunsQuery> {
        Query(PulseRunsQuery {
            agent_id: "default".to_string(),
            status: status.map(str::to_string),
            before: None,
            limit: None,
        })
    }

    #[tokio::test]
    async fn agent_pulse_lists_intentions_with_next_firing_target_and_recent_runs() {
        // Arrange: target tomorrow's weekday at noon so the schedule is never
        // due at test time. A fixed weekday would only be future on other days.
        let tomorrow = Utc::now() + Duration::days(1);
        let target_day = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
            [tomorrow.weekday().num_days_from_monday() as usize];
        let dir = tempfile::tempdir().expect("tempdir");
        let yaml = r#"
enabled: true
default_delivery:
  channel: discord
  external_chat_id: "123"
intentions:
  - id: morning
    schedule: { kind: weekly, day: __DAY__, at: "12:00" }
    attention: Check the calendar.
  - id: paused
    enabled: false
    schedule: { kind: daily, at: "21:00" }
    attention: Reflect.
    delivery: { channel: telegram, external_chat_id: "456" }
"#
        .replace("__DAY__", target_day);
        write_pulse(&dir, &yaml);
        let state = web_state(&dir);
        let chat_id = state
            .turn
            .db
            .resolve_or_create_chat_id("discord", "discord:123:agent:default", "dm", "default")
            .expect("chat");
        state
            .turn
            .db
            .try_create_pulse_run(
                "run-1",
                "default",
                "morning",
                "default:morning:2025-W01",
                "x",
            )
            .expect("run");

        // Act
        let body = get_agent_pulse(State(state), Path("default".to_string()))
            .await
            .expect("ok")
            .0;

        // Assert
        let pulse = &body["pulse"];
        assert_eq!(pulse["enabled"], true);
        assert_eq!(pulse["error"], serde_json::Value::Null);
        assert_eq!(pulse["default_delivery"]["channel"], "discord");
        let morning = &pulse["intentions"][0];
        assert_eq!(
            morning["schedule"],
            serde_json::json!({"kind": "weekly", "day": target_day, "at": "12:00"})
        );
        assert_eq!(morning["delivery"], serde_json::Value::Null);
        assert_eq!(
            morning["target"],
            serde_json::json!({"channel": "discord", "session_key": format!("chat:{chat_id}")})
        );
        assert_eq!(morning["next"]["state"], "scheduled");
        assert!(morning["next"]["at"].is_string());
        assert_eq!(morning["recent_runs"][0]["id"], "run-1");
        assert_eq!(morning["recent_runs"][0]["status"], "running");
        let paused = &pulse["intentions"][1];
        assert_eq!(paused["enabled"], false);
        assert_eq!(paused["next"], serde_json::Value::Null);
        assert_eq!(paused["delivery"]["external_chat_id"], "456");
        assert_eq!(paused["target"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn agent_pulse_resolves_the_auto_target_for_every_intention() {
        // Arrange: no default delivery, so each intention falls back to the
        // agent's home surface
        let dir = tempfile::tempdir().expect("tempdir");
        write_pulse(
            &dir,
            r#"
enabled: true
intentions:
  - id: morning
    schedule: { kind: daily, at: "09:00" }
    attention: Check the calendar.
  - id: evening
    schedule: { kind: daily, at: "21:00" }
    attention: Reflect.
"#,
        );
        let state = web_state(&dir);
        let chat_id = state
            .turn
            .db
            .resolve_or_create_chat_id("discord", "discord:123:agent:default", "dm", "default")
            .expect("chat");

        // Act
        let body = get_agent_pulse(State(state), Path("default".to_string()))
            .await
            .expect("ok")
            .0;

        // Assert: both intentions point at the same auto-resolved conversation
        let expected =
            serde_json::json!({"channel": "discord", "session_key": format!("chat:{chat_id}")});
        let intentions = body["pulse"]["intentions"].as_array().expect("intentions");
        assert_eq!(intentions.len(), 2);
        for intention in intentions {
            assert_eq!(intention["target"], expected);
        }
    }

    #[tokio::test]
    async fn agent_pulse_resolves_web_delivery_targets() {
        // Arrange: one intention names the WebUI session ID explicitly; the
        // other relies on the agent's latest conversation, which is the web
        // chat below.
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let chat_id = state
            .turn
            .db
            .resolve_or_create_chat_id("web", "web:session-1:agent:default", "web", "default")
            .expect("chat");
        write_pulse(
            &dir,
            &format!(
                r#"
enabled: true
intentions:
  - id: explicit_web
    schedule: {{ kind: daily, at: "09:00" }}
    attention: Check the calendar.
    delivery: {{ channel: web, external_chat_id: "chat:{chat_id}" }}
  - id: auto_web
    schedule: {{ kind: daily, at: "21:00" }}
    attention: Reflect.
"#
            ),
        );

        // Act
        let body = get_agent_pulse(State(state), Path("default".to_string()))
            .await
            .expect("ok")
            .0;

        // Assert
        let expected = serde_json::json!({
            "channel": "web",
            "session_key": format!("chat:{chat_id}")
        });
        let intentions = body["pulse"]["intentions"].as_array().expect("intentions");
        assert_eq!(intentions.len(), 2);
        for intention in intentions {
            assert_eq!(intention["target"], expected);
        }
    }

    #[tokio::test]
    async fn agent_pulse_reports_a_definition_that_fails_to_parse() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        write_pulse(&dir, "intentions: [ {id: broken");
        let state = web_state(&dir);

        // Act
        let body = get_agent_pulse(State(state), Path("default".to_string()))
            .await
            .expect("ok")
            .0;

        // Assert
        let pulse = &body["pulse"];
        assert_eq!(pulse["enabled"], serde_json::Value::Null);
        assert!(
            pulse["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("pulse_parse_error"))
        );
        assert_eq!(pulse["intentions"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn pulse_runs_filter_by_status() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let db = &state.turn.db;
        db.try_create_pulse_run("run-ok", "default", "morning", "k1", "x")
            .expect("run");
        db.update_pulse_run_success("run-ok", None, None, PulseOutputKind::Silent, "PULSE_OK")
            .expect("success");
        db.try_create_pulse_run("run-skip", "default", "morning", "k2", "x")
            .expect("run");
        db.update_pulse_run_skipped("run-skip", "no sendable home surface")
            .expect("skip");

        // Act
        let body = list_pulse_runs(State(state), runs_query(Some("skipped")))
            .await
            .expect("ok")
            .0;

        // Assert
        let runs = body["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], "run-skip");
        assert_eq!(runs[0]["error_message"], "no sendable home surface");
    }

    #[tokio::test]
    async fn pulse_runs_clamp_zero_limit_to_one() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let db = &state.turn.db;
        db.try_create_pulse_run("run-1", "default", "morning", "k1", "x")
            .expect("run");
        db.try_create_pulse_run("run-2", "default", "morning", "k2", "x")
            .expect("run");

        // Act
        let body = list_pulse_runs(
            State(state),
            Query(PulseRunsQuery {
                agent_id: "default".to_string(),
                status: None,
                before: None,
                limit: Some(0),
            }),
        )
        .await
        .expect("ok")
        .0;

        // Assert
        assert_eq!(body["runs"].as_array().expect("runs").len(), 1);
        assert_eq!(body["has_more"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn pulse_runs_report_whether_older_runs_exist() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let db = &state.turn.db;
        db.try_create_pulse_run("run-1", "default", "morning", "k1", "x")
            .expect("run");
        db.try_create_pulse_run("run-2", "default", "morning", "k2", "x")
            .expect("run");

        let page = |limit: usize| {
            let state = state.clone();
            async move {
                list_pulse_runs(
                    State(state),
                    Query(PulseRunsQuery {
                        agent_id: "default".to_string(),
                        status: None,
                        before: None,
                        limit: Some(limit),
                    }),
                )
                .await
                .expect("ok")
                .0
            }
        };

        // Act
        let first = page(1).await;
        let all = page(10).await;

        // Assert
        assert_eq!(first["runs"].as_array().expect("runs").len(), 1);
        assert_eq!(first["has_more"], serde_json::json!(true));
        assert_eq!(all["runs"].as_array().expect("runs").len(), 2);
        assert_eq!(all["has_more"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn pulse_runs_page_back_from_the_before_cursor() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let db = &state.turn.db;
        db.try_create_pulse_run("run-old", "default", "morning", "k1", "x")
            .expect("run");
        db.try_create_pulse_run("run-new", "default", "morning", "k2", "x")
            .expect("run");
        let conn = egopulse_storage::test_support::connection(db).expect("pool");
        conn.execute(
            "UPDATE pulse_runs SET started_at = '2026-10-01T09:00:00+00:00' WHERE id = 'run-old'",
            [],
        )
        .expect("pin old");
        conn.execute(
            "UPDATE pulse_runs SET started_at = '2026-10-02T09:00:00+00:00' WHERE id = 'run-new'",
            [],
        )
        .expect("pin new");

        // Act
        let older = list_pulse_runs(
            State(state),
            Query(PulseRunsQuery {
                agent_id: "default".to_string(),
                status: None,
                before: Some("2026-10-02T09:00:00+00:00|run-new".to_string()),
                limit: None,
            }),
        )
        .await
        .expect("ok")
        .0;

        // Assert: the cursor is exclusive.
        let runs = older["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], "run-old");
        assert_eq!(older["has_more"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn pulse_run_detail_includes_attention_and_delivered_session() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);
        let db = &state.turn.db;
        let chat_id = db
            .resolve_or_create_chat_id("discord", "discord:123", "dm", "default")
            .expect("chat");
        db.try_create_pulse_run("run-1", "default", "morning", "k1", "Check the calendar.")
            .expect("run");
        db.update_pulse_run_success(
            "run-1",
            Some(chat_id),
            Some("msg-1"),
            PulseOutputKind::Notify,
            "Two meetings today.",
        )
        .expect("success");

        // Act
        let body = get_pulse_run_detail(State(state), Path("run-1".to_string()))
            .await
            .expect("ok")
            .0;

        // Assert
        let run = &body["run"];
        assert_eq!(run["attention_snapshot"], "Check the calendar.");
        assert_eq!(run["output_kind"], "notify");
        assert_eq!(run["output_text"], "Two meetings today.");
        assert_eq!(run["delivery"]["channel"], "discord");
        assert_eq!(run["delivery"]["session_key"], format!("chat:{chat_id}"));
    }

    #[tokio::test]
    async fn pulse_run_detail_returns_404_for_a_missing_run() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let state = web_state(&dir);

        // Act
        let result = get_pulse_run_detail(State(state), Path("nope".to_string())).await;

        // Assert
        let (status, _) = result.expect_err("not found");
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
