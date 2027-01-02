//! Router-level tests of speech playback, agent voices, and speech settings.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use serial_test::serial;
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;

use super::{RunHub, WebState, build_router};
use egopulse_core::config::secret_ref::{EnvOrigin, ResolvedValue, env_resolved_value};
use egopulse_core::config::{
    AgentConfig, AgentId, AgentVoiceConfig, Config, TtsConfig, TtsProviderConfig, TtsProviderId,
};
use egopulse_core::test_support::{EnvVarGuard, test_config};
use egopulse_runtime::test_support::build_state_with_config;
use egopulse_runtime::turn::TurnContext;
use egopulse_storage::storage::{MessageKind, SenderKind, StoredMessage};

const CHAT_ID: i64 = 100;

/// Records each run, then answers with a minimal WAV on stdout.
const SPEAKING_ENGINE: &str = r#"cat >/dev/null
echo run >>"$DIR/runs"
printf 'RIFF\000\000\000\000WAVEfake-audio'"#;

struct Fixture {
    dir: tempfile::TempDir,
    router: Router,
    state: Arc<TurnContext>,
}

/// A config whose `default` agent speaks through a shell script and whose
/// `mute` agent has no voice.
fn speaking_config(dir: &Path, engine: &str) -> Config {
    let script = dir.join("engine.sh");
    std::fs::write(&script, engine.replace("$DIR", dir.to_str().expect("dir")))
        .expect("engine script");
    let mut config = test_config(dir.to_str().expect("state root"));
    let web = config.channels.get_mut("web").expect("web config");
    web.auth_token = Some(ResolvedValue::Literal("web-secret".to_string()));
    web.file_auth_token = Some(yaml_serde::Value::String("web-secret".to_string()));
    config
        .agents
        .get_mut(&AgentId::new("default"))
        .expect("default agent")
        .voice = Some(AgentVoiceConfig {
        preset: Some("alloy".to_string()),
        ..Default::default()
    });
    config.agents.insert(
        AgentId::new("mute"),
        AgentConfig {
            label: "Mute".to_string(),
            ..Default::default()
        },
    );
    config.speech.tts = Some(TtsConfig {
        default_provider: Some(TtsProviderId::new("fake")),
        providers: HashMap::from([(
            TtsProviderId::new("fake"),
            TtsProviderConfig::Command {
                command: vec!["/bin/sh".to_string(), script.display().to_string()],
                timeout_secs: 60,
                options: BTreeMap::new(),
            },
        )]),
        ..Default::default()
    });
    config
}

fn openai_provider(api_key: Option<ResolvedValue>) -> TtsProviderConfig {
    TtsProviderConfig::OpenaiSpeech {
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "tts-1".to_string(),
        api_key,
        response_format: "wav".to_string(),
        timeout_secs: 60,
        options: BTreeMap::new(),
    }
}

fn add_provider(config: &mut Config, id: &str, provider: TtsProviderConfig) {
    config
        .speech
        .tts
        .as_mut()
        .expect("tts")
        .providers
        .insert(TtsProviderId::new(id), provider);
}

fn set_voice(config: &mut Config, voice: AgentVoiceConfig) {
    config
        .agents
        .get_mut(&AgentId::new("default"))
        .expect("default agent")
        .voice = Some(voice);
}

fn config_path(dir: &Path) -> PathBuf {
    dir.join("egopulse.config.yaml")
}

fn fixture_with(engine: &str, edit: impl FnOnce(&mut Config)) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = speaking_config(dir.path(), engine);
    edit(&mut config);
    let path = config_path(dir.path());
    egopulse_core::config::persist::save_config_with_secrets(&config, &path).expect("save config");
    let state = Arc::new(build_state_with_config(
        config,
        None,
        Some(path.clone()),
        None,
        None,
    ));
    let router = build_router(WebState {
        config_path: Some(path),
        turn: Arc::clone(&state),
        mcp_manager: None,
        instance_lock_held: false,
        run_hub: RunHub::default(),
        active_ws_connections: Arc::new(AtomicUsize::new(0)),
        push: crate::web::push::test_transport(),
    });
    Fixture { dir, router, state }
}

fn fixture() -> Fixture {
    fixture_with(SPEAKING_ENGINE, |_| {})
}

impl Fixture {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, "Bearer web-secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .expect("request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, headers, body.to_vec())
    }

    async fn json(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, body) = self.send(method, uri, body).await;
        let body = serde_json::from_slice(&body).expect("json body");
        (status, body)
    }

    async fn config(&self) -> Value {
        let (status, body) = self.json("GET", "/api/config", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// Sends a PATCH built on the current fingerprint.
    async fn patch(&self, uri: &str, mut body: Value) -> (StatusCode, Value) {
        body["expected_fingerprint"] = self.config().await["fingerprint"].clone();
        self.json("PATCH", uri, Some(body)).await
    }

    async fn patch_tts(&self, body: Value) -> (StatusCode, Value) {
        self.patch("/api/config/speech/tts", body).await
    }

    fn store(&self, id: &str, edit: impl FnOnce(&mut StoredMessage)) {
        let mut message =
            StoredMessage::assistant(CHAT_ID, "default".to_string(), "こんにちは。".to_string());
        message.id = id.to_string();
        edit(&mut message);
        self.state
            .db
            .store_message_only(&message)
            .expect("store message");
    }

    async fn plan(&self, message_id: &str) -> (StatusCode, Value) {
        self.json(
            "POST",
            &format!("/api/sessions/{CHAT_ID}/messages/{message_id}/speech"),
            None,
        )
        .await
    }

    async fn first_chunk_url(&self, message_id: &str) -> String {
        let (status, plan) = self.plan(message_id).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        plan["chunks"][0]["url"].as_str().expect("url").to_string()
    }

    fn engine_runs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("runs")).map_or(0, |runs| runs.lines().count())
    }

    fn dotenv(&self) -> String {
        std::fs::read_to_string(self.dir.path().join(".env")).unwrap_or_default()
    }

    fn reloaded(&self) -> Config {
        Config::load(Some(&config_path(self.dir.path()))).expect("reload config")
    }
}

fn error_body(code: &str) -> Value {
    json!({ "ok": false, "error": code })
}

#[tokio::test]
async fn speech_endpoints_require_authentication() {
    // Arrange
    let fixture = fixture();
    fixture.store("m1", |_| {});
    let plan = Request::post(format!("/api/sessions/{CHAT_ID}/messages/m1/speech"));
    let chunk = Request::get("/api/speech/plans/sp_x/chunks/0");

    for request in [plan, chunk] {
        // Act
        let response = fixture
            .router
            .clone()
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response");

        // Assert
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn planned_chunk_is_served_as_private_audio_and_cached() {
    // Arrange
    let fixture = fixture();
    fixture.store("m1", |_| {});

    // Act
    let (_, plan) = fixture.plan("m1").await;
    let url = plan["chunks"][0]["url"].as_str().expect("url");
    let (status, headers, body) = fixture.send("GET", url, None).await;
    let (_, _, again) = fixture.send("GET", url, None).await;
    let (_, replanned) = fixture.plan("m1").await;

    // Assert
    assert_eq!(plan["agent_id"], "default");
    assert_eq!(plan["chunks"][0]["ready"], false);
    assert_eq!(plan["chunks"][0]["index"], 0);
    let plan_id = plan["plan_id"].as_str().expect("plan id");
    assert_eq!(url, format!("/api/speech/plans/{plan_id}/chunks/0"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "audio/wav");
    assert_eq!(headers[header::CONTENT_DISPOSITION], "inline");
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(body.starts_with(b"RIFF") && body.ends_with(b"fake-audio"));
    assert_eq!(again, body);
    assert_eq!(fixture.engine_runs(), 1);
    assert_eq!(replanned["chunks"][0]["ready"], true);
    assert_eq!(
        replanned["chunks"][0]["asset_key"],
        plan["chunks"][0]["asset_key"]
    );
}

#[tokio::test]
async fn planning_rejects_messages_that_cannot_be_spoken() {
    // Arrange
    let fixture = fixture();
    fixture.store("user", |m| {
        m.sender_kind = SenderKind::User;
    });
    fixture.store("failure", |m| m.message_kind = MessageKind::TurnFailure);
    fixture.store("mute", |m| m.sender_id = "mute".to_string());
    fixture.store("code", |m| m.content = "```\nlet x = 1;\n```".to_string());
    fixture.store("elsewhere", |m| m.chat_id = CHAT_ID + 1);

    for (message_id, status, code) in [
        ("absent", StatusCode::NOT_FOUND, "message_not_found"),
        ("elsewhere", StatusCode::NOT_FOUND, "message_not_found"),
        ("user", StatusCode::BAD_REQUEST, "message_not_speakable"),
        ("failure", StatusCode::BAD_REQUEST, "message_not_speakable"),
        ("mute", StatusCode::NOT_FOUND, "voice_not_configured"),
        (
            "code",
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_speakable_text",
        ),
    ] {
        // Act
        let response = fixture.plan(message_id).await;

        // Assert
        assert_eq!(response, (status, error_body(code)), "{message_id}");
    }
}

#[tokio::test]
async fn unknown_plans_and_indexes_are_not_found() {
    // Arrange
    let fixture = fixture();
    fixture.store("m1", |_| {});
    let url = fixture.first_chunk_url("m1").await;
    let past_end = url.replace("/chunks/0", "/chunks/9");

    // Act
    let unknown = fixture
        .json("GET", "/api/speech/plans/sp_unknown/chunks/0", None)
        .await;
    let out_of_range = fixture.json("GET", &past_end, None).await;

    // Assert
    assert_eq!(
        unknown,
        (StatusCode::NOT_FOUND, error_body("speech_plan_not_found"))
    );
    assert_eq!(
        out_of_range,
        (
            StatusCode::NOT_FOUND,
            error_body("speech_chunk_out_of_range")
        )
    );
}

#[tokio::test]
async fn synthesis_failure_answers_with_a_code_only() {
    // Arrange
    let fixture = fixture_with("cat >/dev/null\necho engine-secret >&2\nexit 1", |_| {});
    fixture.store("m1", |_| {});
    let url = fixture.first_chunk_url("m1").await;

    // Act
    let response = fixture.json("GET", &url, None).await;

    // Assert
    assert_eq!(
        response,
        (
            StatusCode::BAD_GATEWAY,
            error_body("speech_provider_failed")
        )
    );
}

#[tokio::test]
async fn missing_voice_file_is_reported_without_its_path() {
    // Arrange
    let fixture = fixture_with(SPEAKING_ENGINE, |config| {
        set_voice(
            config,
            AgentVoiceConfig {
                file: Some("absent.gguf".to_string()),
                ..Default::default()
            },
        );
    });
    fixture.store("m1", |_| {});

    // Act
    let response = fixture.plan("m1").await;

    // Assert
    assert_eq!(
        response,
        (StatusCode::NOT_FOUND, error_body("voice_file_not_found"))
    );
}

/// Polls until `probe` yields a value; fails after a generous deadline.
#[cfg(target_os = "linux")]
async fn eventually<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(value) = probe() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn disconnecting_the_client_stops_the_synthesis() {
    // Arrange: an engine that announces itself and never finishes.
    let fixture = fixture_with(
        "cat >/dev/null\necho $$ >\"$DIR/pid.tmp\"\nmv \"$DIR/pid.tmp\" \"$DIR/pid\"\nexec sleep 600",
        |_| {},
    );
    fixture.store("m1", |_| {});
    let url = fixture.first_chunk_url("m1").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(axum::serve(listener, fixture.router.clone()).into_future());
    let mut client = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let request = format!(
        "GET {url} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer web-secret\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.expect("send");
    let pid_file = fixture.dir.path().join("pid");
    let pid: u32 = eventually("the engine to start", || {
        std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
    })
    .await;
    assert!(egopulse_runtime::test_support::process_running(pid));

    // Act
    drop(client);

    // Assert: well before the provider timeout.
    eventually("the engine to be killed", || {
        (!egopulse_runtime::test_support::process_running(pid)).then_some(())
    })
    .await;
    server.abort();
}

#[tokio::test]
async fn agent_list_reports_who_has_a_voice() {
    // Arrange
    let fixture = fixture();

    // Act
    let (status, body) = fixture.json("GET", "/api/agents", None).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let enabled: Vec<(&str, bool)> = body["agents"]
        .as_array()
        .expect("agents")
        .iter()
        .map(|agent| {
            (
                agent["id"].as_str().expect("id"),
                agent["voice_enabled"].as_bool().expect("voice_enabled"),
            )
        })
        .collect();
    assert_eq!(enabled, [("default", true), ("mute", false)]);
}

#[cfg(unix)]
#[tokio::test]
async fn config_reports_speech_settings_without_secrets() {
    // Arrange
    let fixture = fixture_with(SPEAKING_ENGINE, |config| {
        add_provider(
            config,
            "cloud",
            openai_provider(Some(ResolvedValue::Literal(
                "tts-literal-secret".to_string(),
            ))),
        );
        set_voice(
            config,
            AgentVoiceConfig {
                file: Some("b.gguf".to_string()),
                provider: Some(TtsProviderId::new("cloud")),
                ..Default::default()
            },
        );
    });
    let voice_dir = fixture.dir.path().join("agents/default/voice");
    std::fs::create_dir_all(voice_dir.join("folder")).expect("voice dir");
    std::fs::write(voice_dir.join("b.gguf"), b"voice").expect("voice file");
    std::fs::write(voice_dir.join(".hidden"), b"voice").expect("hidden file");
    std::os::unix::fs::symlink("b.gguf", voice_dir.join("a.gguf")).expect("symlink");
    std::os::unix::fs::symlink("gone", voice_dir.join("dangling")).expect("symlink");

    // Act
    let config = fixture.config().await;
    let (_, yaml) = fixture.json("GET", "/api/config/yaml", None).await;

    // Assert
    assert!(!config.to_string().contains("tts-literal-secret"));
    assert!(!yaml.to_string().contains("tts-literal-secret"));
    let tts = &config["speech"]["tts"];
    assert_eq!(tts["enabled"], true);
    assert_eq!(tts["default_provider"], "fake");
    assert_eq!(tts["providers"][0]["id"], "cloud");
    assert_eq!(tts["providers"][0]["kind"], "openai_speech");
    assert_eq!(tts["providers"][0]["api_key"]["configured"], true);
    assert_eq!(tts["providers"][0]["used_by"], json!(["default"]));
    assert_eq!(tts["providers"][1]["id"], "fake");
    assert_eq!(tts["providers"][1]["used_by"], json!([]));
    assert_eq!(
        tts["defaults"],
        json!({
            "timeout_secs": 60,
            "idle_timeout_secs": 300,
            "response_format": "wav",
        })
    );
    assert_eq!(
        tts["limits"],
        json!({
            "max_concurrency": { "min": 1, "max": 32 },
            "max_chunk_chars": { "min": 20, "max": 4096 },
            "cache_max_bytes": { "min": 1_048_576 },
        })
    );
    assert_eq!(
        tts["audio_formats"],
        json!([
            "wav", "mp3", "ogg", "oga", "opus", "m4a", "aac", "flac", "webm"
        ])
    );
    let default = &config["agents"][0];
    assert_eq!(
        default["voice"],
        json!({
            "file": "b.gguf",
            "preset": null,
            "provider": "cloud",
            "effective_provider": "cloud",
            "file_exists": true,
        })
    );
    assert_eq!(
        default["available_voice_files"],
        json!(["a.gguf", "b.gguf"])
    );
    assert_eq!(config["agents"][1]["voice"], Value::Null);
    assert_eq!(config["agents"][1]["available_voice_files"], json!([]));
}

#[tokio::test]
#[serial]
async fn replaced_speech_key_lives_in_dotenv_until_nothing_uses_it() {
    // Arrange
    let _guard = EnvVarGuard::set("TTS_CLOUD_API_KEY", "");
    let fixture = fixture();

    // Act: add a provider with a key.
    let (status, added) = fixture
        .patch_tts(json!({ "providers": { "cloud": {
            "kind": "openai_speech",
            "base_url": "http://127.0.0.1:8080/v1",
            "model": "tts-1",
            "api_key": { "action": "replace", "value": "sk-speech" },
        } } }))
        .await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{added}");
    assert!(!added.to_string().contains("sk-speech"));
    let cloud = &added["speech"]["tts"]["providers"][0];
    assert_eq!(cloud["api_key"]["ref"], "TTS_CLOUD_API_KEY");
    assert_eq!(cloud["response_format"], "wav");
    assert_eq!(cloud["timeout_secs"], 60);
    assert!(fixture.dotenv().contains("TTS_CLOUD_API_KEY=sk-speech"));
    let yaml = std::fs::read_to_string(config_path(fixture.dir.path())).expect("yaml");
    assert!(!yaml.contains("sk-speech"));

    // Act: redefine it without mentioning the key.
    let (status, redefined) = fixture
        .patch_tts(json!({ "providers": { "cloud": {
            "kind": "openai_speech",
            "base_url": "http://127.0.0.1:9000/v1",
            "model": "tts-2",
        } } }))
        .await;

    // Assert: the key is kept.
    assert_eq!(status, StatusCode::OK, "{redefined}");
    assert!(fixture.dotenv().contains("TTS_CLOUD_API_KEY=sk-speech"));

    // Act: switch to a kind that has no key.
    let (status, switched) = fixture
        .patch_tts(json!({ "providers": { "cloud": {
            "kind": "worker",
            "command": ["engine"],
        } } }))
        .await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert!(!fixture.dotenv().contains("TTS_CLOUD_API_KEY"));
    assert!(matches!(
        fixture.reloaded().speech.tts.expect("tts").providers[&TtsProviderId::new("cloud")],
        TtsProviderConfig::Worker {
            idle_timeout_secs: 300,
            timeout_secs: 60,
            ..
        }
    ));
}

#[tokio::test]
#[serial]
async fn removing_a_provider_or_key_or_speech_deletes_its_dotenv_entry() {
    let _guard = EnvVarGuard::set("TTS_KEY_A", "").also_set("TTS_KEY_SHARED", "");
    for patch in [
        json!({ "providers": { "cloud": null } }),
        json!({ "providers": { "cloud": {
            "kind": "openai_speech",
            "base_url": "http://127.0.0.1:8080/v1",
            "model": "tts-1",
            "api_key": { "action": "remove" },
        } } }),
        json!({ "enabled": false }),
    ] {
        // Arrange: one key of its own, and one the LLM provider also uses.
        let fixture = fixture_with(SPEAKING_ENGINE, |config| {
            let shared = env_resolved_value("TTS_KEY_SHARED", "sk-shared");
            add_provider(
                config,
                "cloud",
                openai_provider(Some(env_resolved_value("TTS_KEY_A", "sk-own"))),
            );
            add_provider(config, "other", openai_provider(Some(shared.clone())));
            config
                .providers
                .values_mut()
                .next()
                .expect("llm provider")
                .api_key = Some(shared);
        });

        // Act
        let (status, body) = fixture.patch_tts(patch.clone()).await;

        // Assert
        assert_eq!(status, StatusCode::OK, "{patch}: {body}");
        assert!(!fixture.dotenv().contains("TTS_KEY_A"), "{patch}");
        assert!(
            fixture.dotenv().contains("TTS_KEY_SHARED=sk-shared"),
            "{patch}"
        );
    }
}

#[tokio::test]
#[serial]
async fn new_speech_key_never_takes_over_a_referenced_name() {
    // Arrange: the LLM provider already reads the default name.
    let _guard =
        EnvVarGuard::set("TTS_CLOUD_API_KEY", "").also_set("EGOPULSE_TTS_CLOUD_API_KEY", "");
    let fixture = fixture_with(SPEAKING_ENGINE, |config| {
        config
            .providers
            .values_mut()
            .next()
            .expect("llm provider")
            .api_key = Some(env_resolved_value("TTS_CLOUD_API_KEY", "sk-llm"));
    });

    // Act
    let (status, body) = fixture
        .patch_tts(json!({ "providers": { "cloud": {
            "kind": "openai_speech",
            "base_url": "http://127.0.0.1:8080/v1",
            "model": "tts-1",
            "api_key": { "action": "replace", "value": "sk-speech" },
        } } }))
        .await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(fixture.dotenv().contains("TTS_CLOUD_API_KEY=sk-llm"));
    assert!(
        fixture
            .dotenv()
            .contains("EGOPULSE_TTS_CLOUD_API_KEY=sk-speech")
    );
}

#[tokio::test]
#[serial]
async fn process_managed_speech_key_cannot_be_changed() {
    // Arrange
    let _guard = EnvVarGuard::set("TTS_PROCESS_KEY", "sk-process");
    let fixture = fixture_with(SPEAKING_ENGINE, |config| {
        add_provider(
            config,
            "cloud",
            openai_provider(Some(ResolvedValue::EnvRef {
                value: "sk-process".to_string(),
                id: "TTS_PROCESS_KEY".to_string(),
                origin: EnvOrigin::Process,
            })),
        );
    });

    for change in [
        json!({ "action": "replace", "value": "sk-new" }),
        json!({ "action": "remove" }),
    ] {
        // Act
        let response = fixture
            .patch_tts(json!({ "providers": { "cloud": {
                "kind": "openai_speech",
                "base_url": "http://127.0.0.1:8080/v1",
                "model": "tts-1",
                "api_key": change,
            } } }))
            .await;

        // Assert
        assert_eq!(
            response,
            (
                StatusCode::BAD_REQUEST,
                error_body("api_key_managed_by_process_env")
            )
        );
    }
}

#[tokio::test]
async fn speech_patch_with_a_stale_fingerprint_conflicts() {
    // Arrange
    let fixture = fixture();

    // Act
    let response = fixture
        .json(
            "PATCH",
            "/api/config/speech/tts",
            Some(json!({ "expected_fingerprint": "stale", "max_concurrency": 2 })),
        )
        .await;

    // Assert
    assert_eq!(
        response,
        (StatusCode::CONFLICT, error_body("config_conflict"))
    );
}

#[tokio::test]
async fn provider_named_by_an_agent_cannot_disappear() {
    // Arrange
    let fixture = fixture_with(SPEAKING_ENGINE, |config| {
        set_voice(
            config,
            AgentVoiceConfig {
                preset: Some("alloy".to_string()),
                provider: Some(TtsProviderId::new("fake")),
                ..Default::default()
            },
        );
    });

    for patch in [
        json!({ "providers": { "fake": null }, "default_provider": null }),
        json!({ "enabled": false }),
    ] {
        // Act
        let response = fixture.patch_tts(patch).await;

        // Assert
        assert_eq!(
            response,
            (StatusCode::BAD_REQUEST, error_body("provider_in_use"))
        );
    }
}

#[tokio::test]
async fn removing_the_default_provider_needs_a_new_default() {
    // Arrange
    let fixture = fixture();

    // Act
    let (status, body) = fixture
        .patch_tts(json!({ "providers": { "fake": null } }))
        .await;

    // Assert
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_config");
}

#[tokio::test]
async fn speech_can_be_turned_off_and_on_again() {
    // Arrange
    let fixture = fixture();

    // Act
    let (_, off) = fixture.patch_tts(json!({ "enabled": false })).await;
    let ignored = fixture.patch_tts(json!({ "max_concurrency": 2 })).await;
    let (_, on) = fixture
        .patch_tts(json!({ "enabled": true, "max_chunk_chars": 100 }))
        .await;

    // Assert
    assert_eq!(
        off["speech"]["tts"],
        json!({
            "enabled": false,
            "default_provider": null,
            "max_concurrency": 1,
            "max_chunk_chars": 220,
            "cache_max_bytes": 536_870_912,
            "providers": [],
            "defaults": {
                "timeout_secs": 60,
                "idle_timeout_secs": 300,
                "response_format": "wav",
            },
            "audio_formats": [
                "wav", "mp3", "ogg", "oga", "opus", "m4a", "aac", "flac", "webm",
            ],
            "limits": {
                "max_concurrency": { "min": 1, "max": 32 },
                "max_chunk_chars": { "min": 20, "max": 4096 },
                "cache_max_bytes": { "min": 1_048_576 },
            },
        })
    );
    assert_eq!(
        ignored,
        (StatusCode::BAD_REQUEST, error_body("speech_tts_disabled"))
    );
    assert_eq!(on["speech"]["tts"]["enabled"], true);
    assert_eq!(on["speech"]["tts"]["max_chunk_chars"], 100);
    assert_eq!(
        fixture.reloaded().speech.tts.expect("tts").max_chunk_chars,
        100
    );
}

#[tokio::test]
async fn agent_voice_is_replaced_kept_and_cleared() {
    // Arrange
    let fixture = fixture();
    let uri = "/api/config/agents/default";

    // Act
    let (_, replaced) = fixture
        .patch(
            uri,
            json!({ "voice": { "file": "lyre.gguf", "preset": "", "provider": "FAKE" } }),
        )
        .await;
    let (_, kept) = fixture.patch(uri, json!({ "label": "Renamed" })).await;
    let persisted = fixture.reloaded().agents[&AgentId::new("default")]
        .voice
        .clone();
    let both = fixture
        .patch(uri, json!({ "voice": { "file": "a", "preset": "b" } }))
        .await;
    let (_, cleared) = fixture.patch(uri, json!({ "voice": null })).await;

    // Assert
    let expected = json!({
        "file": "lyre.gguf",
        "preset": null,
        "provider": "fake",
        "effective_provider": "fake",
        "file_exists": false,
    });
    assert_eq!(replaced["agents"][0]["voice"], expected);
    assert_eq!(kept["agents"][0]["voice"], expected);
    assert_eq!(
        persisted,
        Some(AgentVoiceConfig {
            file: Some("lyre.gguf".to_string()),
            preset: None,
            provider: Some(TtsProviderId::new("fake")),
        })
    );
    assert_eq!(both.0, StatusCode::BAD_REQUEST);
    assert_eq!(both.1["error"], "invalid_config");
    assert_eq!(cleared["agents"][0]["voice"], Value::Null);
}
