//! アプリケーション設定の読み込みと検証。
//!
//! YAML 設定ファイルから provider ベースの設定を構築し、
//! channel ごとの override を実効 LLM 設定へ解決する。

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

use secrecy::ExposeSecret;
use serial_test::serial;

use super::{Config, ProviderHeaderValue, default_state_root};
use crate::error::ConfigError;
use crate::test_support::EnvVarGuard;

#[test]
fn runtime_endpoint_resolution_reads_only_state_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_root = dir.path().join("state");
    let config_path = dir.path().join("egopulse.config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "state_root: {}\nproviders: invalid\napi_key: dotenv:DO_NOT_READ\n",
            state_root.display()
        ),
    )
    .expect("write config");

    let resolved = super::resolve_state_root(Some(&config_path)).expect("resolve endpoint");

    assert_eq!(resolved, state_root);
}

#[test]
fn runtime_endpoint_resolution_uses_default_state_root_when_omitted() {
    // The default root is derived from HOME, so pin it: other tests rewrite
    // HOME through `EnvVarGuard`, and without the guard this assertion can
    // observe one of their temporary directories instead.
    let dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", dir.path());
    let config_path = dir.path().join("egopulse.config.yaml");
    std::fs::write(&config_path, "default_provider: missing\n").expect("write config");

    let resolved = super::resolve_state_root(Some(&config_path)).expect("resolve endpoint");

    assert_eq!(resolved, dir.path().join(".egopulse"));
}

#[test]
fn runtime_endpoint_resolution_rejects_relative_state_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("egopulse.config.yaml");
    std::fs::write(&config_path, "state_root: ./state\n").expect("write config");

    let error = super::resolve_state_root(Some(&config_path)).expect_err("relative root");

    assert!(matches!(
        error,
        crate::error::ConfigError::StateRootMustBeAbsolute { .. }
    ));
}

#[test]
#[serial]
fn full_config_loader_rejects_relative_state_root() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &format!("state_root: ./state\n{}", sample_config()),
    );

    let error = Config::load(Some(&file_path)).expect_err("relative root");

    assert!(matches!(
        error,
        crate::error::ConfigError::StateRootMustBeAbsolute { .. }
    ));
}

fn write_config(temp_dir: &tempfile::TempDir, body: &str) -> PathBuf {
    let file_path = temp_dir.path().join("egopulse.config.yaml");
    let mut file = std::fs::File::create(&file_path).expect("create config");
    writeln!(file, "{body}").expect("write config");
    file_path
}

fn sample_config() -> &'static str {
    r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini: {}
      gpt-5: {}
    headers:
      X-Test-Session: egopulse-test
      x-api-version: "2026-01-01"
      x-session-scope:
  local:
    label: Local OpenAI-compatible
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
  discord:
    enabled: false"#
}

#[test]
#[serial]
fn home_directory_unresolved_error_displays_correctly() {
    let error = ConfigError::HomeDirectoryUnresolved;
    let message = error.to_string();
    assert!(message.contains("home_directory_unresolved"));
}

#[test]
#[serial]
fn loads_provider_based_config() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, sample_config());

    let config = Config::load(Some(&file_path)).expect("load config");

    assert_eq!(config.default_provider.as_str(), "openai");
    assert_eq!(config.global_provider().label, "OpenAI");
    assert_eq!(
        PathBuf::from(&config.state_root),
        default_state_root().unwrap()
    );
    assert_eq!(
        config.workspace_dir().unwrap(),
        default_state_root().unwrap().join("workspace")
    );
    assert_eq!(
        config.skills_dir().unwrap(),
        default_state_root().unwrap().join("skills")
    );
    assert!(config.web_enabled());
    assert_eq!(config.web_auth_token(), Some("web-secret"));

    let web_llm = config
        .resolve_llm_for_agent_channel(&config.default_agent, "web")
        .expect("web llm");
    assert_eq!(web_llm.provider, "openai");
    assert_eq!(web_llm.model, "gpt-4o-mini");
    assert_eq!(web_llm.base_url, "https://api.openai.com/v1");
    assert_eq!(
        web_llm.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-openai")
    );
    assert_eq!(
        web_llm.headers.get("x-test-session"),
        Some(&ProviderHeaderValue::Literal("egopulse-test".to_string()))
    );
    assert_eq!(
        web_llm.headers.get("x-api-version"),
        Some(&ProviderHeaderValue::Literal("2026-01-01".to_string()))
    );
    assert_eq!(
        web_llm.headers.get("x-session-scope"),
        Some(&ProviderHeaderValue::Generated),
        "a header written without a value is generated per request scope"
    );
}

#[test]
#[serial]
fn rejects_invalid_provider_header_name() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = sample_config().replace("X-Test-Session: egopulse-test", "bad header: value");
    let file_path = write_config(&temp_dir, &body);

    let error = Config::load(Some(&file_path)).expect_err("invalid header name");

    assert!(matches!(
        error,
        ConfigError::InvalidProviderHeader { ref provider, header, .. }
            if provider == "openai" && header == "bad header"
    ));
}

#[test]
#[serial]
fn rejects_invalid_provider_header_value() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = sample_config().replace(
        "x-api-version: \"2026-01-01\"",
        "x-api-version: \"bad\\x01value\"",
    );
    let file_path = write_config(&temp_dir, &body);

    let error = Config::load(Some(&file_path)).expect_err("invalid header value");

    assert!(matches!(
        error,
        ConfigError::InvalidProviderHeader { ref provider, header, .. }
            if provider == "openai" && header == "x-api-version"
    ));
}

#[test]
#[serial]
fn provider_debug_redacts_header_values() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, sample_config());

    let config = Config::load(Some(&file_path)).expect("load config");

    let debug = format!("{:?}", config.global_provider());
    assert!(debug.contains("x-test-session"));
    assert!(!debug.contains("egopulse-test"));
}

#[test]
#[serial]
fn voice_channel_config_resolves_declared_values() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = sample_config().replace(
        "  discord:",
        r#"  voice:
    enabled: true
    auth_token: voice-secret
    default_surface: stackchan
    default_session: kitchen
    allowed_surfaces:
      - stackchan
      - desk-mic
  discord:"#,
    );
    let file_path = write_config(&temp_dir, &body);

    let config = Config::load(Some(&file_path)).expect("load voice config");

    assert!(config.voice_enabled());
    assert_eq!(config.voice_auth_token(), Some("voice-secret"));
    assert_eq!(config.voice_default_surface(), "stackchan");
    assert_eq!(config.voice_default_session(), "kitchen");
    assert_eq!(config.voice_allowed_surfaces(), ["stackchan", "desk-mic"]);
}

#[test]
#[serial]
fn voice_channel_enabled_requires_auth_token() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = sample_config().replace("  discord:", "  voice:\n    enabled: true\n  discord:");
    let file_path = write_config(&temp_dir, &body);

    assert!(matches!(
        Config::load(Some(&file_path)),
        Err(ConfigError::MissingVoiceAuthToken)
    ));
}

#[test]
#[serial]
fn voice_channel_enabled_requires_web_channel() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = sample_config()
        .replace(
            "    enabled: true\n    auth_token: web-secret",
            "    enabled: false\n    auth_token: web-secret",
        )
        .replace(
            "  discord:",
            "  voice:\n    enabled: true\n    auth_token: voice-secret\n  discord:",
        );
    let file_path = write_config(&temp_dir, &body);

    assert!(matches!(
        Config::load(Some(&file_path)),
        Err(ConfigError::VoiceRequiresWebChannel)
    ));
}

#[test]
#[serial]
fn allows_missing_api_key_for_local_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load local config");
    let resolved = config
        .resolve_llm_for_agent_channel(&config.default_agent, "web")
        .expect("resolved llm");
    assert!(resolved.api_key.is_none());
}

#[test]
#[serial]
fn rejects_missing_remote_api_key() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("missing api key");
    assert!(matches!(
        error,
        ConfigError::MissingProviderApiKey { provider } if provider == "openai"
    ));
}

#[test]
#[serial]
fn rejects_unknown_top_level_config_fields() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"model: gpt-4o-mini
base_url: https://api.openai.com/v1
api_key: sk-old-shape"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("unknown top-level fields");

    assert!(
        matches!(error, ConfigError::ConfigParseFailed { .. }),
        "expected ConfigParseFailed, got {error:?}"
    );
}

#[test]
#[serial]
fn rejects_unknown_channel_config_fields() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  telegram:
    enabled: true
    bot_token: old-token"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("unknown channel field");

    assert!(
        matches!(error, ConfigError::ConfigParseFailed { .. }),
        "expected ConfigParseFailed, got {error:?}"
    );
}

#[test]
#[serial]
fn rejects_unknown_agent_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
agents:
  alice:
    label: Alice
    provider: missing"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("invalid provider");
    assert!(
        matches!(&error, ConfigError::InvalidProviderReference { provider } if provider == "missing"),
        "expected InvalidProviderReference, got {error:?}"
    );
}

#[test]
#[serial]
fn loader_parses_agent_profiles() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  alice:
    label: Alice
    profiles:
      voice:
        provider: local
        model: qwen2.5
      discord:
        model: gpt-4.1-mini"#,
    );
    let config = Config::load(Some(&file_path)).expect("load config");
    let alice = config
        .agents
        .get(&super::AgentId::new("alice"))
        .expect("alice");
    let voice = alice.profiles.get("voice").expect("voice profile");
    assert_eq!(voice.provider.as_deref(), Some("local"));
    assert_eq!(voice.model.as_deref(), Some("qwen2.5"));
    let discord = alice.profiles.get("discord").expect("discord profile");
    assert!(discord.provider.is_none());
    assert_eq!(discord.model.as_deref(), Some("gpt-4.1-mini"));
}

#[test]
#[serial]
fn loader_parses_agent_mcp_servers() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  alice:
    label: Alice
    mcp_servers:
      - " github "
      - ""
      - filesystem
  bob:
    label: Bob
  carol:
    label: Carol
    mcp_servers: []"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    let alice = config
        .agents
        .get(&super::AgentId::new("alice"))
        .expect("alice");
    assert_eq!(
        alice.mcp_servers.as_deref(),
        Some(["github".to_string(), "filesystem".to_string()].as_slice())
    );
    let bob = config.agents.get(&super::AgentId::new("bob")).expect("bob");
    assert!(bob.mcp_servers.is_none());
    let carol = config
        .agents
        .get(&super::AgentId::new("carol"))
        .expect("carol");
    assert_eq!(carol.mcp_servers, Some(Vec::new()));
}

#[test]
#[serial]
fn loader_normalizes_agent_reasoning_effort() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
default_agent: reviewer
agents:
  reviewer:
    label: Reviewer
    reasoning_effort: " high "
  lightweight:
    label: Lightweight
    reasoning_effort: '   '"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    assert_eq!(
        config
            .agents
            .get(&super::AgentId::new("reviewer"))
            .expect("reviewer")
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    assert!(
        config
            .agents
            .get(&super::AgentId::new("lightweight"))
            .expect("lightweight")
            .reasoning_effort
            .is_none()
    );
}

#[test]
#[serial]
fn save_load_round_trip_preserves_agent_profiles() {
    use crate::config::persist::save_config_with_secrets;
    use crate::config::secret_ref::env_resolved_value;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut agents = HashMap::new();
    agents.insert(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            provider: Some("openai".to_string()),
            model: Some("gpt-5".to_string()),
            reasoning_effort: Some("high".to_string()),
            mcp_servers: Some(vec!["github".to_string()]),
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: Some("local".to_string()),
                    model: Some("qwen2.5".to_string()),
                },
            )]),
            ..Default::default()
        },
    );
    agents.insert(
        super::AgentId::new("default"),
        super::AgentConfig {
            label: "Default Agent".to_string(),
            ..Default::default()
        },
    );

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers: HashMap::from([
            (
                super::ProviderId::new("openai"),
                super::ProviderConfig::new(
                    "OpenAI".to_string(),
                    "https://api.openai.com/v1".to_string(),
                    Some(env_resolved_value("OPENAI_API_KEY", "sk-test")),
                    "gpt-5".to_string(),
                    HashMap::from([("gpt-5".to_string(), super::ModelConfig::default())]),
                ),
            ),
            (
                super::ProviderId::new("local"),
                super::ProviderConfig::new(
                    "Local".to_string(),
                    "http://127.0.0.1:1234/v1".to_string(),
                    None,
                    "qwen2.5".to_string(),
                    HashMap::new(),
                ),
            ),
        ]),
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels: HashMap::new(),
        default_agent: super::AgentId::new("alice"),
        agents,
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    save_config_with_secrets(&config, &path).expect("save config");
    let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load config");

    let alice = loaded
        .agents
        .get(&super::AgentId::new("alice"))
        .expect("alice");
    let voice = alice.profiles.get("voice").expect("voice profile");
    assert_eq!(voice.provider.as_deref(), Some("local"));
    assert_eq!(voice.model.as_deref(), Some("qwen2.5"));
    assert_eq!(alice.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        alice.mcp_servers.as_deref(),
        Some(["github".to_string()].as_slice())
    );
}

#[test]
#[serial]
fn load_allow_missing_api_key_accepts_incomplete_remote_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load_allow_missing_api_key(Some(&file_path)).expect("allow missing key");
    assert!(
        config
            .resolve_llm_for_agent_channel(&config.default_agent, "web")
            .expect("resolved")
            .api_key
            .is_none()
    );
}

#[test]
#[serial]
fn shipped_example_config_loads() {
    // Load a temp copy so the repository's adjacent .env is not consulted.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let example_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../egopulse.config.example.yaml");
    assert!(example_path.is_file(), "example config missing");
    let file_path = temp_dir.path().join("egopulse.config.yaml");
    std::fs::copy(&example_path, &file_path).expect("copy example config");

    // CLI subcommands and hot reload use Config::load, so the example must satisfy both loaders.
    Config::load_allow_missing_api_key(Some(&file_path))
        .expect("lenient loader must load example config");
    Config::load(Some(&file_path)).expect("strict loader must load example config");
}

#[test]
#[serial]
fn default_model_in_yaml_overrides_provider_default() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
default_model: gpt-5
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    // config.default_model preserves the YAML-level override as Some
    assert_eq!(config.default_model, Some("gpt-5".to_string()));

    // resolve_global_llm uses config.default_model
    let global = config.resolve_global_llm();
    assert_eq!(global.model, "gpt-5");

    // channel without model override also falls back to config.default_model
    let web_llm = config
        .resolve_llm_for_agent_channel(&config.default_agent, "web")
        .expect("web llm");
    assert_eq!(web_llm.model, "gpt-5");
}

#[test]
#[serial]
fn default_model_falls_back_to_provider_default() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    assert_eq!(config.default_model, None);
    let global = config.resolve_global_llm();
    assert_eq!(global.model, "gpt-4o-mini");
}

#[test]
#[serial]
fn model_resolution_chain_agent_overrides_global() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
default_model: gpt-5
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  alice:
    label: Alice
  bob:
    label: Bob
    model: gpt-4o"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    // agent.model (bob) overrides config.default_model
    let bob_llm = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("bob"), "web")
        .expect("bob llm");
    assert_eq!(bob_llm.model, "gpt-4o");

    // agent without model → config.default_model
    let alice_llm = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "web")
        .expect("alice llm");
    assert_eq!(alice_llm.model, "gpt-5");
}

#[test]
fn provider_id_normalizes_case() {
    let id = super::ProviderId::new("OpenAI");
    assert_eq!(id.as_str(), "openai");
}

#[test]
fn channel_name_trims_whitespace() {
    let name = super::ChannelName::new(" Web ");
    assert_eq!(name.as_str(), "web");
}

#[test]
#[serial]
fn loads_agents_with_default_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  alice:
    label: Alice"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    assert_eq!(config.default_agent.as_str(), "alice");
    let alice = config.agents.get("alice").expect("alice agent");
    assert_eq!(alice.label, "Alice");
}

#[test]
#[serial]
fn loads_minimal_config_defaults() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, sample_config());

    let config = Config::load(Some(&file_path)).expect("load config");

    assert_eq!(config.default_agent.as_str(), "default");
    assert!(config.agents.contains_key("default"));
    assert!(
        config
            .channels
            .get("discord")
            .expect("discord channel")
            .discord_channels
            .is_none()
    );
    assert!(config.sleep_batch.model.is_none());
    assert!(config.sleep_batch.provider.is_none());
    assert!(!config.sleep_batch.enabled);
    assert!(config.sleep_batch.agents.is_none());
    assert_eq!(config.pulse().tick_interval_secs, 60);
    assert_eq!(config.timezone, "UTC");
}

#[test]
#[serial]
fn rejects_default_agent_not_in_agents() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: missing
agents:
  alice:
    label: Alice"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(matches!(
        error,
        ConfigError::DefaultAgentNotFound { agent_id } if agent_id == "missing"
    ));
}

#[test]
#[serial]
fn rejects_agent_id_path_traversal() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());

    for bad_id in ["../etc", "/etc", "", "foo:bar"] {
        let yaml = format!(
            r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  "{bad_id}":
    label: Bad
  alice:
    label: Alice"#
        );
        let file_path = write_config(&temp_dir, &yaml);
        let error = Config::load(Some(&file_path)).expect_err("should reject bad agent id");
        assert!(
            matches!(error, ConfigError::InvalidAgentId { .. }),
            "expected InvalidAgentId for '{bad_id}', got {error:?}"
        );
    }
}

#[test]
#[serial]
fn persists_agents_without_discord_config_surface() {
    use crate::config::persist::save_config_with_secrets;
    use crate::config::secret_ref::env_resolved_value;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut agents = std::collections::HashMap::new();
    agents.insert(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            provider: Some("openai".to_string()),
            model: Some("gpt-5".to_string()),
            ..Default::default()
        },
    );
    agents.insert(
        super::AgentId::new("default"),
        super::AgentConfig {
            label: "Default Agent".to_string(),
            ..Default::default()
        },
    );

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers: std::collections::HashMap::from([(
            super::ProviderId::new("openai"),
            super::ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-test")),
                "gpt-5".to_string(),
                HashMap::from([("gpt-5".to_string(), super::ModelConfig::default())]),
            ),
        )]),
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels: std::collections::HashMap::new(),
        default_agent: super::AgentId::new("alice"),
        agents,
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    save_config_with_secrets(&config, &path).expect("save config");

    let yaml = std::fs::read_to_string(&path).expect("yaml");
    assert!(yaml.contains("default_agent: alice"));
    assert!(yaml.contains("label: Alice"));
    assert!(yaml.contains("provider: openai"));
    assert!(yaml.contains("model: gpt-5"));
    assert!(!yaml.contains("discord:"));
}

// --- Step 2: Agent LLM Resolution tests ---

fn agent_config() -> &'static str {
    r#"default_provider: openai
default_model: gpt-5
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  discord:
    enabled: true
default_agent: alice
agents:
  alice:
    label: Alice
  bob:
    label: Bob
    provider: openai
    model: gpt-5-mini
  carol:
    label: Carol
    model: custom-model"#
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_falls_back_to_default_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "discord")
        .expect("resolve");

    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-5");
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_agent_provider_takes_priority() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("bob"), "discord")
        .expect("resolve");

    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-5-mini");
    assert_eq!(resolved.base_url, "https://api.openai.com/v1");
}

#[test]
fn resolve_llm_for_agent_channel_uses_agent_reasoning_effort() {
    let config = profile_config(vec![
        (
            super::AgentId::new("assistant"),
            super::AgentConfig {
                label: "Assistant".to_string(),
                provider: Some("openai".to_string()),
                model: Some("gpt-5".to_string()),
                reasoning_effort: Some("medium".to_string()),
                ..Default::default()
            },
        ),
        (
            super::AgentId::new("reviewer"),
            super::AgentConfig {
                label: "Reviewer".to_string(),
                provider: Some("openai".to_string()),
                model: Some("gpt-5".to_string()),
                reasoning_effort: Some("high".to_string()),
                ..Default::default()
            },
        ),
    ]);

    let assistant = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("assistant"), "web")
        .expect("assistant resolve");
    let reviewer = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("reviewer"), "web")
        .expect("reviewer resolve");

    assert_eq!(assistant.model, reviewer.model);
    assert_eq!(assistant.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(reviewer.reasoning_effort.as_deref(), Some("high"));
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_agent_model_with_default_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("carol"), "discord")
        .expect("resolve");

    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "custom-model");
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_falls_back_to_defaults() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "web")
        .expect("resolve");

    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-5");
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_rejects_unknown_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let error = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("unknown"), "discord")
        .expect_err("should fail");

    assert!(
        matches!(error, ConfigError::AgentNotFound { ref agent_id } if agent_id == "unknown"),
        "expected AgentNotFound, got {error:?}"
    );
}

#[test]
#[serial]
fn resolve_llm_for_agent_channel_rejects_unknown_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
default_agent: alice
agents:
  alice:
    label: Alice
    provider: nonexistent"#,
    );
    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(matches!(
        error,
        ConfigError::InvalidProviderReference { provider } if provider == "nonexistent"
    ));
}

#[test]
#[serial]
fn resolve_llm_for_default_agent_matches_resolve_llm() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, agent_config());
    let config = Config::load(Some(&file_path)).expect("load config");

    let via_agent = config
        .resolve_llm_for_agent_channel(&config.default_agent, "web")
        .expect("via agent");
    let via_resolve = config.resolve_global_llm();

    // default agent (alice) uses default_provider + default_model
    assert_eq!(via_agent.provider, via_resolve.provider);
    assert_eq!(via_agent.model, via_resolve.model);
}

// --- Step 1: Discord Agent Bot Config Helper tests ---

use crate::config::secret_ref::{env_resolved_value, env_yaml_value};

// --- Discord Bot Config tests ---

fn write_env(temp_dir: &tempfile::TempDir, contents: &str) {
    let env_path = temp_dir.path().join(".env");
    let mut f = std::fs::File::create(&env_path).expect("create .env");
    write!(f, "{contents}").expect("write .env");
}

fn bot_config_yml(bot_section: &str, discord_channels: Option<&str>) -> String {
    let channels_section = discord_channels
        .map(|s| format!("    channels:\n{s}\n"))
        .unwrap_or_default();
    format!(
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
default_agent: assistant
agents:
  assistant:
    label: Assistant
  reviewer:
    label: Reviewer
channels:
  discord:
    enabled: true
{bot_section}
{channels_section}"#
    )
}

#[test]
#[serial]
fn loads_discord_bots_with_default_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=discord-bot-token-123\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "111222333": {}
      "444555666":
        agents: [reviewer]"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    let discord = config.channels.get("discord").expect("discord channel");
    let bots = discord.discord_bots.as_ref().expect("bots");
    assert_eq!(bots.len(), 1);

    let main_bot = bots.get("main").expect("main bot");
    assert_eq!(
        main_bot.token.as_ref().expect("token").value(),
        "discord-bot-token-123"
    );
    let channels = discord.discord_channels.as_ref().expect("channels");
    assert_eq!(channels.len(), 2);
    assert!(channels.contains_key(&111222333u64));
    assert!(channels.contains_key(&444555666u64));
    assert_eq!(
        channels.get(&444555666u64).map(|c| &c.agents),
        Some(&vec![super::AgentId::new("reviewer")])
    );
}

#[test]
#[serial]
fn discord_bots_validate_channel_agents_exist() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "999":
            agents: [ghost_agent]"#,
            ),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::DiscordBotChannelAgentNotFound { ref bot_id, channel_id: 999, ref agent_id }
                if bot_id == "discord" && agent_id == "ghost_agent"
        ),
        "expected DiscordBotChannelAgentNotFound, got {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Step 5: Multi-agent channel config validation
// ---------------------------------------------------------------------------

#[test]
#[serial]
fn validation_rejects_multi_agent_with_single_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "100":
            agents: [assistant]
            multi_agent: true"#,
            ),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::DiscordBotChannelMultiAgentMismatch {
                ref bot_id,
                channel_id: 100,
                ..
            } if bot_id == "discord"
        ),
        "expected DiscordBotChannelMultiAgentMismatch, got {error:?}"
    );
}

#[test]
#[serial]
fn validation_rejects_single_mode_with_multiple_agents() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "200":
            agents: [assistant, reviewer]
            multi_agent: false"#,
            ),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::DiscordBotChannelMultiAgentMismatch {
                ref bot_id,
                channel_id: 200,
                ..
            } if bot_id == "discord"
        ),
        "expected DiscordBotChannelMultiAgentMismatch, got {error:?}"
    );
}

#[test]
#[serial]
fn validation_accepts_single_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "300":
            agents: [assistant]"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed");

    let discord = config.channels.get("discord").expect("discord channel");
    let bots = discord.discord_bots.as_ref().expect("bots");
    let _bot = bots.get(&super::BotId::new("main")).expect("main bot");
    let ch = discord
        .discord_channels
        .as_ref()
        .expect("channels")
        .get(&300)
        .expect("ch 300");
    assert_eq!(ch.agents, vec![super::AgentId::new("assistant")]);
    assert!(!ch.multi_agent);
}

#[test]
#[serial]
fn validation_accepts_multi_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "400":
            agents: [assistant, reviewer]
            multi_agent: true"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed");

    let discord = config.channels.get("discord").expect("discord channel");
    let bots = discord.discord_bots.as_ref().expect("bots");
    let _bot = bots.get(&super::BotId::new("main")).expect("main bot");
    let ch = discord
        .discord_channels
        .as_ref()
        .expect("channels")
        .get(&400)
        .expect("ch 400");
    assert_eq!(
        ch.agents,
        vec![
            super::AgentId::new("assistant"),
            super::AgentId::new("reviewer")
        ]
    );
    assert!(ch.multi_agent);
}

#[test]
#[serial]
fn validation_agents_reference_must_exist() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "500":
            agents: [unknown_agent]"#,
            ),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::DiscordBotChannelAgentNotFound {
                ref bot_id,
                channel_id: 500,
                ref agent_id,
            } if bot_id == "discord" && agent_id == "unknown_agent"
        ),
        "expected DiscordBotChannelAgentNotFound, got {error:?}"
    );
}

#[test]
#[serial]
fn validation_empty_agents_after_normalization() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "600":
            agents: []
            multi_agent: false"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed after normalization");

    let discord = config.channels.get("discord").expect("discord channel");
    let bots = discord.discord_bots.as_ref().expect("bots");
    let _bot = bots.get(&super::BotId::new("main")).expect("main bot");
    let ch = discord
        .discord_channels
        .as_ref()
        .expect("channels")
        .get(&600)
        .expect("ch 600");
    assert_eq!(ch.agents, vec![super::AgentId::new("assistant")]);
}

#[test]
#[serial]
fn validation_rejects_multi_agent_with_empty_agents_after_defaulting() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
      main:
        token:
          source: env
          id: MY_DISCORD_TOKEN"#,
            Some(
                r#"      "700":
            agents: []
            multi_agent: true"#,
            ),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::DiscordBotChannelMultiAgentMismatch {
                ref bot_id,
                channel_id: 700,
                ..
            } if bot_id == "discord"
        ),
        "expected DiscordBotChannelMultiAgentMismatch, got {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Step 6: AgentConfig.discord_bot
// ---------------------------------------------------------------------------

#[test]
#[serial]
fn parse_agent_config_with_discord_bot() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_DISCORD_TOKEN"#,
            None,
        )
        .replace(
            "agents:\n  assistant:",
            "agents:\n  assistant:\n    discord_bot: main\n  reviewer:",
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed");
    let agent = config
        .agents
        .get(&super::AgentId::new("assistant"))
        .expect("assistant agent");
    assert_eq!(agent.discord_bot.as_ref(), Some(&super::BotId::new("main")));
}

#[test]
#[serial]
fn parse_agent_config_without_discord_bot() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_DISCORD_TOKEN"#,
            None,
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed");
    let agent = config
        .agents
        .get(&super::AgentId::new("assistant"))
        .expect("assistant agent");
    assert!(agent.discord_bot.is_none());
}

#[test]
#[serial]
fn validation_discord_bot_must_exist() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_DISCORD_TOKEN"#,
            None,
        )
        .replace(
            "agents:\n  assistant:",
            "agents:\n  assistant:\n    discord_bot: nonexistent_bot\n  reviewer:",
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::AgentDiscordBotNotFound { ref agent_id, ref bot_id }
                if agent_id == "assistant" && bot_id == "nonexistent_bot"
        ),
        "expected AgentDiscordBotNotFound, got {error:?}"
    );
}

#[test]
#[serial]
fn validation_discord_bot_null_is_ok() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_DISCORD_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_DISCORD_TOKEN"#,
            None,
        )
        .replace(
            "agents:\n  assistant:",
            "agents:\n  assistant:\n    discord_bot: null\n  reviewer:",
        ),
    );

    let config = Config::load(Some(&file_path)).expect("should succeed");
    let agent = config
        .agents
        .get(&super::AgentId::new("assistant"))
        .expect("assistant agent");
    assert!(agent.discord_bot.is_none());
}

#[test]
#[serial]
fn validation_agent_discord_bot_checked_even_without_discord_channel() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());

    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
default_agent: assistant
agents:
  assistant:
    label: Assistant
    discord_bot: nonexistent_bot"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");

    assert!(
        matches!(
            error,
            ConfigError::AgentDiscordBotNotFound { ref agent_id, ref bot_id }
                if agent_id == "assistant" && bot_id == "nonexistent_bot"
        ),
        "expected AgentDiscordBotNotFound, got {error:?}"
    );
}

#[test]
#[serial]
fn discord_bots_preserve_secret_refs_on_save() {
    use crate::config::persist::save_config_with_secrets;

    // Arrange
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut agents = HashMap::new();
    agents.insert(
        super::AgentId::new("assistant"),
        super::AgentConfig {
            label: "Assistant".to_string(),
            ..Default::default()
        },
    );

    let mut discord_bots = HashMap::new();
    discord_bots.insert(
        super::BotId::new("main"),
        super::DiscordBotConfig {
            token: Some(env_resolved_value("DISCORD_BOT_TOKEN", "secret-bot-token")),
            file_token: Some(env_yaml_value("DISCORD_BOT_TOKEN")),
        },
    );

    let mut channels = HashMap::new();
    channels.insert(
        super::ChannelName::new("discord"),
        super::ChannelConfig {
            enabled: Some(true),
            discord_bots: Some(discord_bots),
            discord_channels: Some(
                [(123456u64, super::DiscordChannelConfig::default())]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        },
    );

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers: HashMap::from([(
            super::ProviderId::new("openai"),
            super::ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-test")),
                "gpt-5".to_string(),
                HashMap::from([("gpt-5".to_string(), super::ModelConfig::default())]),
            ),
        )]),
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels,
        default_agent: super::AgentId::new("assistant"),
        agents,
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    // Act
    save_config_with_secrets(&config, &path).expect("save config");

    // Assert - YAML has SecretRef, not plain token
    let yaml = std::fs::read_to_string(&path).expect("yaml");
    assert!(yaml.contains("source: env"));
    assert!(yaml.contains("id: DISCORD_BOT_TOKEN"));
    assert!(!yaml.contains("secret-bot-token"));

    // Assert - .env has the actual token
    let dotenv = std::fs::read_to_string(temp_dir.path().join(".env")).expect(".env");
    assert!(dotenv.contains("DISCORD_BOT_TOKEN=secret-bot-token"));
}

// --- Step 2: Discord Bot Resolver tests ---

#[test]
#[serial]
fn discord_bots_resolve_tokens_sorting_channels_and_disabled_state() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "T1=t1\nT2=t2\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              zeta:
                token:
                  source: env
                  id: T1
              alpha:
                token:
                  source: env
                  id: T2
              no_token_bot: {}"#,
            Some(
                r#"      "42":
          agents: [reviewer]"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let bots = config.discord_bots();

    assert_eq!(bots.len(), 2);
    assert_eq!(bots[0].bot_id.as_str(), "alpha");
    assert_eq!(bots[0].token, "t2");
    assert_eq!(bots[1].bot_id.as_str(), "zeta");
    assert_eq!(bots[1].token, "t1");
    let channels = config.discord_channels();
    assert_eq!(
        channels.get(&42).map(|c| &c.agents),
        Some(&vec![super::AgentId::new("reviewer")])
    );

    let no_channels = Config::load(Some(&write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: T1"#,
            None,
        ),
    )))
    .expect("load config without channels");
    assert!(no_channels.discord_channels().is_empty());

    let disabled_yaml = bot_config_yml(
        r#"    bots:
      main:
        token:
          source: env
          id: T1"#,
        None,
    )
    .replacen(
        "  discord:\n    enabled: true",
        "  discord:\n    enabled: false",
        1,
    );
    let disabled = write_config(&temp_dir, &disabled_yaml);
    let disabled_config = Config::load(Some(&disabled)).expect("load disabled config");
    assert!(disabled_config.discord_bots().is_empty());
}

#[test]
#[serial]
fn loads_openai_codex_without_api_key() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai-codex
providers:
  openai-codex:
    label: OpenAI Codex
    default_model: gpt-5.3-codex
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );
    let config = Config::load(Some(&file_path)).expect("should load openai-codex without api_key");
    let resolved = config
        .resolve_llm_for_agent_channel(&config.default_agent, "web")
        .expect("web llm");
    assert_eq!(resolved.provider, "openai-codex");
    assert!(resolved.api_key.is_none());
}

#[test]
#[serial]
fn openai_codex_gets_default_base_url() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai-codex
providers:
  openai-codex:
    label: OpenAI Codex
    default_model: gpt-5.3-codex
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );
    let config = Config::load(Some(&file_path)).expect("load");
    let provider = config
        .providers
        .get(&super::ProviderId::new("openai-codex"))
        .expect("provider");
    assert_eq!(provider.base_url, "https://chatgpt.com/backend-api/codex");
}

#[test]
#[serial]
fn openai_codex_custom_base_url_preserved() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai-codex
providers:
  openai-codex:
    label: OpenAI Codex
    base_url: https://custom.proxy.example.com/codex
    default_model: gpt-5.3-codex
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );
    let config = Config::load(Some(&file_path)).expect("load");
    let provider = config
        .providers
        .get(&super::ProviderId::new("openai-codex"))
        .expect("provider");
    assert_eq!(provider.base_url, "https://custom.proxy.example.com/codex");
}

// --- Structured channel/chat config tests ---

#[test]
#[serial]
fn loads_complete_discord_channel_config() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_TOKEN"#,
            Some(
                r#"      "123": {}
      "456":
          require_mention: true
          agents: [reviewer]
          tool_progress: true
          secret: true"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let discord = config.channels.get("discord").expect("discord");
    let channels = discord.discord_channels.as_ref().expect("channels");
    let default_channel = channels.get(&123u64).expect("default channel");
    assert!(!default_channel.require_mention);
    assert_eq!(
        default_channel.agents,
        vec![super::AgentId::new("assistant")]
    );
    assert!(!default_channel.multi_agent);
    assert!(!default_channel.tool_progress);
    assert!(!default_channel.secret);

    let configured_channel = channels.get(&456u64).expect("configured channel");
    assert!(configured_channel.require_mention);
    assert_eq!(
        configured_channel.agents,
        vec![super::AgentId::new("reviewer")]
    );
    assert!(configured_channel.tool_progress);
    assert!(configured_channel.secret);
}

#[test]
#[serial]
fn tool_progress_save_load_round_trip_preserves_true() {
    use crate::config::persist::save_config_with_secrets;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_TOKEN"#,
            Some(
                r#"      "123":
          tool_progress: true"#,
            ),
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let saved_path = temp_dir.path().join("egopulse.config.yaml");
    save_config_with_secrets(&config, &saved_path).expect("save config");
    let reloaded = Config::load_allow_missing_api_key(Some(&saved_path)).expect("reload config");

    let discord = reloaded.channels.get("discord").expect("discord");
    let ch = discord
        .discord_channels
        .as_ref()
        .expect("channels")
        .get(&123u64)
        .expect("channel");
    assert!(ch.tool_progress);
}

#[test]
#[serial]
fn discord_channels_empty_means_no_guild_allowed() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_TOKEN"#,
            None,
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");

    let discord = config.channels.get("discord").expect("discord");
    assert!(discord.discord_channels.is_none());

    let bots = config.discord_bots();
    assert_eq!(bots.len(), 1);
    assert!(config.discord_channels().is_empty());
}

#[test]
#[serial]
fn discord_channels_invalid_key_not_u64() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    write_env(&temp_dir, "MY_TOKEN=tok\n");
    let file_path = write_config(
        &temp_dir,
        &bot_config_yml(
            r#"    bots:
              main:
                token:
                  source: env
                  id: MY_TOKEN"#,
            Some(r#"      "not_a_number": {}"#),
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(
            error,
            ConfigError::InvalidChannelsKey { ref key }
                if key == "not_a_number"
        ),
        "expected InvalidChannelsKey, got {error:?}"
    );
}

#[test]
#[serial]
fn telegram_chats_invalid_key_not_i64() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
default_agent: default
agents:
  default:
    label: Default
channels:
  telegram:
    enabled: true
    telegram_bots:
      main:
        token: test-token

    telegram_channels:
      "not_a_number": {}"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(
            error,
            ConfigError::InvalidChatsKey { ref key } if key == "not_a_number"
        ),
        "expected InvalidChatsKey, got {error:?}"
    );
}

// --- Context compaction config tests ---

#[test]
#[serial]
fn loads_provider_models_with_context_windows() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-5
    models:
      gpt-5:
        context_window_tokens: 200000
      gpt-4o-mini:
        context_window_tokens: 128000
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let provider = config.providers.get("openai").expect("openai provider");

    let gpt5 = provider.models.get("gpt-5").expect("gpt-5 model");
    assert_eq!(gpt5.context_window_tokens, Some(200000));

    let mini = provider
        .models
        .get("gpt-4o-mini")
        .expect("gpt-4o-mini model");
    assert_eq!(mini.context_window_tokens, Some(128000));
}

#[test]
#[serial]
fn loads_compaction_settings_from_top_level() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
compaction:
  enabled: false
  reserve_tokens: 4096
  keep_recent_tokens: 12000
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    assert!(!config.compaction.enabled);
    assert_eq!(config.compaction.reserve_tokens, 4096);
    assert_eq!(config.compaction.keep_recent_tokens, 12_000);
}

#[test]
#[serial]
fn defaults_compaction_settings() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    assert!(config.compaction.enabled);
    assert_eq!(config.compaction.reserve_tokens, 16_384);
    assert_eq!(config.compaction.keep_recent_tokens, 20_000);
}

#[test]
#[serial]
fn accepts_zero_and_oversized_compaction_token_settings() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let yaml = r#"default_provider: openai
compaction:
  reserve_tokens: 0
  keep_recent_tokens: 0
  model_overrides:
    "openai/gpt-4o-mini":
      reserve_tokens: 131072
      keep_recent_tokens: 0
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, yaml);

    // Act
    let config = Config::load(Some(&file_path)).expect("load config");

    // Assert: zero is a valid non-negative value, and a reserve larger than the
    // context window is a runtime concern rather than a configuration error.
    assert_eq!(config.compaction.reserve_tokens, 0);
    assert_eq!(config.compaction.keep_recent_tokens, 0);
    let settings = config.compaction.for_model("openai", "gpt-4o-mini");
    assert_eq!(settings.reserve_tokens, 131_072);
    assert_eq!(settings.keep_recent_tokens, 0);
}

#[test]
#[serial]
fn resolves_compaction_token_settings_per_model() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let yaml = r#"default_provider: openai
compaction:
  enabled: false
  reserve_tokens: 4096
  keep_recent_tokens: 12000
  model_overrides:
    "openai/gpt-4o-mini":
      reserve_tokens: 1000
    "router/vendor/model":
      keep_recent_tokens: 500
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, yaml);

    // Act
    let config = Config::load(Some(&file_path)).expect("load config");
    let overridden = config.compaction.for_model("openai", "gpt-4o-mini");
    let nested = config.compaction.for_model("router", "vendor/model");
    let untouched = config.compaction.for_model("openai", "other");

    // Assert: each field resolves independently, keys are exact, and
    // `enabled` stays global.
    assert_eq!(overridden.reserve_tokens, 1_000);
    assert_eq!(overridden.keep_recent_tokens, 12_000);
    assert_eq!(nested.reserve_tokens, 4_096);
    assert_eq!(nested.keep_recent_tokens, 500);
    assert_eq!(untouched.reserve_tokens, 4_096);
    assert_eq!(untouched.keep_recent_tokens, 12_000);
    assert!(!config.compaction.enabled);
}

#[test]
#[serial]
fn rejects_invalid_compaction_settings() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());

    let cases = [
        (
            "compaction:\n  reserve_tokens: -1",
            "negative reserve_tokens",
        ),
        (
            "compaction:\n  keep_recent_tokens: -1",
            "negative keep_recent_tokens",
        ),
        (
            "compaction:\n  model_overrides:\n    \"openai/gpt-4o-mini\":\n      reserve_tokens: -1",
            "negative model override",
        ),
        (
            "compaction:\n  model_overrides:\n    \"openai/gpt-4o-mini\":\n      unknown_field: 1",
            "unknown model override field",
        ),
        (
            "compaction:\n  unknown_field: 1",
            "unknown compaction field",
        ),
    ];

    for (extra, desc) in cases {
        let yaml = format!(
            r#"default_provider: openai
{extra}
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret"#
        );
        let file_path = write_config(&temp_dir, &yaml);
        let error = Config::load(Some(&file_path)).expect_err(desc);
        assert!(
            matches!(
                error,
                ConfigError::InvalidCompactionConfig(_) | ConfigError::ConfigParseFailed { .. }
            ),
            "{desc}: expected a compaction config error, got {error:?}"
        );
    }
}

#[test]
#[serial]
fn rejects_zero_model_token_limits() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());

    for (desc, key) in [
        ("zero model context", "context_window_tokens: 0"),
        ("zero model output", "max_output_tokens: 0"),
    ] {
        let yaml = format!(
            r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        {key}
channels:
  web:
    enabled: true
    auth_token: web-secret"#
        );
        let file_path = write_config(&temp_dir, &yaml);
        let error = Config::load(Some(&file_path)).expect_err(desc);
        assert!(
            matches!(error, ConfigError::InvalidCompactionConfig(_)),
            "{desc}: expected InvalidCompactionConfig, got {error:?}"
        );
    }
}

#[test]
#[serial]
fn persists_provider_model_contexts_without_secret_leak() {
    use crate::config::ModelConfig;
    use crate::config::persist::save_config_with_secrets;
    use crate::config::secret_ref::env_resolved_value;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers: HashMap::from([(
            super::ProviderId::new("openai"),
            super::ProviderConfig::new(
                "OpenAI".to_string(),
                "https://api.openai.com/v1".to_string(),
                Some(env_resolved_value("OPENAI_API_KEY", "sk-secret-key-12345")),
                "gpt-5".to_string(),
                HashMap::from([
                    (
                        "gpt-5".to_string(),
                        ModelConfig {
                            context_window_tokens: Some(200000),
                            max_output_tokens: Some(32_768),
                            ..Default::default()
                        },
                    ),
                    ("gpt-4o-mini".to_string(), ModelConfig::default()),
                ]),
            ),
        )]),
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels: HashMap::new(),
        default_agent: super::AgentId::new("default"),
        agents: HashMap::from([(
            super::AgentId::new("default"),
            super::AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        )]),
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    save_config_with_secrets(&config, &path).expect("save config");

    let yaml = std::fs::read_to_string(&path).expect("yaml");
    // Explicit model limits round-trip with the model entry.
    assert!(yaml.contains("context_window_tokens: 200000"));
    assert!(yaml.contains("max_output_tokens: 32768"));
    // Secret must NOT appear in YAML
    assert!(!yaml.contains("sk-secret-key-12345"));
    // SecretRef should be used instead
    assert!(yaml.contains("source: env"));
    assert!(yaml.contains("OPENAI_API_KEY"));
}

// --- Sleep Batch config tests ---

#[test]
#[serial]
fn loads_complete_sleep_batch_config() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
  deepseek:
    label: DeepSeek
    base_url: https://api.deepseek.com/v1
    api_key: sk-deepseek
    default_model: deepseek-chat-v3
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
agents:
  alice:
    label: Alice
  bob:
    label: Bob
  carol:
    label: Carol
sleep_batch:
  provider: deepseek
  model: deepseek-chat-v3
  enabled: true
  schedule: "04:00"
  agents:
    - carol
    - alice
    - bob
  retry:
    max_attempts: 5
    interval_minutes: 10
timezone: Asia/Tokyo"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    assert_eq!(
        config.sleep_batch.model.as_deref(),
        Some("deepseek-chat-v3")
    );
    assert_eq!(
        config.sleep_batch.provider.as_ref().map(|p| p.as_str()),
        Some("deepseek")
    );
    assert!(config.sleep_batch.enabled);
    assert_eq!(config.sleep_batch.schedule.as_deref(), Some("04:00"));
    assert_eq!(config.timezone, "Asia/Tokyo");
    let agents = config.sleep_batch.agents.as_ref().expect("agents");
    assert_eq!(
        agents
            .iter()
            .map(|agent| agent.as_str())
            .collect::<Vec<_>>(),
        ["alice", "bob", "carol"]
    );
    assert_eq!(config.sleep_batch.retry_max_attempts, 5);
    assert_eq!(config.sleep_batch.retry_interval_minutes, 10);
}

#[test]
#[serial]
fn resolve_sleep_batch_llm_uses_provider_when_set() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
  deepseek:
    label: DeepSeek
    base_url: https://api.deepseek.com/v1
    api_key: sk-deepseek
    default_model: deepseek-chat
channels:
  web:
    enabled: true
    auth_token: web-secret
sleep_batch:
  provider: deepseek"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let resolved = config.resolve_sleep_batch_llm().expect("resolve");
    assert_eq!(resolved.provider, "deepseek");
    assert_eq!(resolved.model, "deepseek-chat");
}

#[test]
#[serial]
fn resolve_sleep_batch_llm_uses_model_when_set() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
default_model: gpt-5
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
sleep_batch:
  model: gpt-4o"#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let resolved = config.resolve_sleep_batch_llm().expect("resolve");
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-4o");
}

#[test]
#[serial]
fn resolve_sleep_batch_llm_uses_reasoning_effort_when_set() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
sleep_batch:
  reasoning_effort: " high ""#,
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let resolved = config.resolve_sleep_batch_llm().expect("resolve");
    assert_eq!(resolved.reasoning_effort.as_deref(), Some("high"));
}

#[test]
#[serial]
fn resolve_sleep_batch_llm_falls_back_to_global_default_model() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, sample_config());
    let config = Config::load(Some(&file_path)).expect("load config");
    let resolved = config.resolve_sleep_batch_llm().expect("resolve");
    assert_eq!(resolved.provider, "openai");
    // sample_config has no default_model, so falls back to provider.default_model
    assert_eq!(resolved.model, "gpt-4o-mini");
}

#[test]
#[serial]
fn rejects_unknown_sleep_batch_provider() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
sleep_batch:
  provider: nonexistent"#,
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(error, ConfigError::InvalidProviderReference { ref provider } if provider == "nonexistent"),
        "expected InvalidProviderReference, got {error:?}"
    );
}

#[test]
#[serial]
fn persist_preserves_sleep_batch_config() {
    use crate::config::persist::save_config_with_secrets;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut providers = HashMap::new();
    providers.insert(
        super::ProviderId::new("openai"),
        super::ProviderConfig::new(
            "OpenAI".to_string(),
            "https://api.openai.com/v1".to_string(),
            Some(super::secret_ref::ResolvedValue::Literal(
                "sk-test".to_string(),
            )),
            "gpt-4o-mini".to_string(),
            HashMap::new(),
        ),
    );
    providers.insert(
        super::ProviderId::new("deepseek"),
        super::ProviderConfig::new(
            "DeepSeek".to_string(),
            "https://api.deepseek.com/v1".to_string(),
            Some(super::secret_ref::ResolvedValue::Literal(
                "sk-ds".to_string(),
            )),
            "deepseek-chat".to_string(),
            HashMap::new(),
        ),
    );

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers,
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels: HashMap::new(),
        default_agent: super::AgentId::new("default"),
        agents: HashMap::from([(
            super::AgentId::new("default"),
            super::AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        )]),
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig {
            provider: Some(super::ProviderId::new("deepseek")),
            model: Some("deepseek-chat-v3".to_string()),
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        },
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    save_config_with_secrets(&config, &path).expect("save config");

    let yaml = std::fs::read_to_string(&path).expect("yaml");
    assert!(yaml.contains("sleep_batch:"));
    assert!(yaml.contains("provider: deepseek"));
    assert!(yaml.contains("model: deepseek-chat-v3"));
    assert!(yaml.contains("reasoning_effort: high"));
}

#[test]
#[serial]
fn persist_round_trips_a_disabled_compaction() {
    use crate::config::persist::save_config_with_secrets;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut providers = HashMap::new();
    providers.insert(
        super::ProviderId::new("openai"),
        super::ProviderConfig::new(
            "OpenAI".to_string(),
            "https://api.openai.com/v1".to_string(),
            Some(super::secret_ref::ResolvedValue::Literal(
                "sk-test".to_string(),
            )),
            "gpt-4o-mini".to_string(),
            HashMap::new(),
        ),
    );

    let mut config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers,
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig {
            enabled: false,
            reserve_tokens: 4096,
            keep_recent_tokens: 12_000,
            model_overrides: HashMap::new(),
        },
        max_history_messages: 50,
        channels: HashMap::new(),
        default_agent: super::AgentId::new("default"),
        agents: HashMap::from([(
            super::AgentId::new("default"),
            super::AgentConfig {
                label: "Default Agent".to_string(),
                ..Default::default()
            },
        )]),
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };
    config.compaction.model_overrides.insert(
        "openai/gpt-4o-mini".to_string(),
        super::CompactionModelOverride {
            reserve_tokens: Some(1_000),
            keep_recent_tokens: None,
        },
    );

    save_config_with_secrets(&config, &path).expect("save config");

    // Act
    let reloaded = Config::load(Some(&path)).expect("reload config");

    // Assert: a non-default `enabled: false` and the per-model overrides must
    // survive the round trip.
    assert!(!reloaded.compaction.enabled);
    assert_eq!(reloaded.compaction.reserve_tokens, 4096);
    assert_eq!(reloaded.compaction.keep_recent_tokens, 12_000);
    assert_eq!(
        reloaded.compaction.model_overrides,
        config.compaction.model_overrides
    );
}

// --- Step 2: Sleep Batch Scheduler Config tests ---

fn sleep_batch_scheduler_yml(sleep_batch_section: &str) -> String {
    sleep_batch_scheduler_yml_with_tz("UTC", sleep_batch_section)
}

fn sleep_batch_scheduler_yml_with_tz(timezone: &str, sleep_batch_section: &str) -> String {
    format!(
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
default_agent: alice
timezone: "{timezone}"
agents:
  alice:
    label: Alice
  bob:
    label: Bob
  carol:
    label: Carol
sleep_batch:
{sleep_batch_section}"#
    )
}

#[test]
#[serial]
fn loads_minimal_sleep_batch_defaults() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, &sleep_batch_scheduler_yml("  {}"));

    let config = Config::load(Some(&file_path)).expect("load config");
    assert_eq!(config.timezone, "UTC");
    assert!(!config.sleep_batch.enabled);
    assert!(config.sleep_batch.provider.is_none());
    assert!(config.sleep_batch.model.is_none());
    assert!(config.sleep_batch.schedule.is_none());
    assert!(config.sleep_batch.agents.is_none());
    assert_eq!(config.sleep_batch.retry_max_attempts, 3);
    assert_eq!(config.sleep_batch.retry_interval_minutes, 5);
}

#[test]
#[serial]
fn sleep_batch_enabled_requires_schedule() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
"#,
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(error, ConfigError::SleepBatchEnabledRequiresSchedule),
        "expected SleepBatchEnabledRequiresSchedule, got {error:?}"
    );
}

#[test]
#[serial]
fn sleep_batch_disabled_allows_missing_schedule() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, &sleep_batch_scheduler_yml(r#"  enabled: false"#));

    let config = Config::load(Some(&file_path)).expect("load config");
    assert!(!config.sleep_batch.enabled);
    assert!(config.sleep_batch.schedule.is_none());
}

#[test]
#[serial]
fn sleep_batch_agents_empty_means_no_agents() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
  schedule: "04:00"
  agents: []"#,
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let agents = config.sleep_batch.agents.expect("agents");
    assert!(agents.is_empty());
}

#[test]
#[serial]
fn sleep_batch_agent_order_puts_default_first() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
  schedule: "04:00"
  agents:
    - carol
    - alice
    - bob"#,
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let agents = config.sleep_batch.agents.expect("agents");
    assert_eq!(agents[0].as_str(), "alice");
    assert_eq!(agents[1].as_str(), "bob");
    assert_eq!(agents[2].as_str(), "carol");
}

#[test]
#[serial]
fn sleep_batch_agents_deduplicates_duplicates() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
  schedule: "04:00"
  agents:
    - alice
    - bob
    - alice"#,
        ),
    );

    let config = Config::load(Some(&file_path)).expect("load config");
    let agents = config.sleep_batch.agents.expect("agents");
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0].as_str(), "alice");
    assert_eq!(agents[1].as_str(), "bob");
}

#[test]
#[serial]
fn rejects_unknown_sleep_batch_agent() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
  schedule: "04:00"
  agents:
    - nonexistent"#,
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(error, ConfigError::SleepBatchUnknownAgent { ref agent_id } if agent_id == "nonexistent"),
        "expected SleepBatchUnknownAgent, got {error:?}"
    );
}

#[test]
#[serial]
fn rejects_invalid_sleep_batch_schedule() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml(
            r#"  enabled: true
  schedule: "25:00"
"#,
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(error, ConfigError::SleepBatchInvalidSchedule { ref schedule } if schedule == "25:00"),
        "expected SleepBatchInvalidSchedule, got {error:?}"
    );
}

#[test]
#[serial]
fn rejects_invalid_global_timezone() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &sleep_batch_scheduler_yml_with_tz(
            "Invalid/Zone",
            r#"  enabled: true
  schedule: "04:00"
"#,
        ),
    );

    let error = Config::load(Some(&file_path)).expect_err("should fail");
    assert!(
        matches!(error, ConfigError::InvalidTimezone { ref timezone } if timezone == "Invalid/Zone"),
        "expected InvalidTimezone, got {error:?}"
    );
}

#[test]
#[serial]
fn persist_preserves_sleep_batch_scheduler_config() {
    use crate::config::persist::save_config_with_secrets;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");

    let mut providers = HashMap::new();
    providers.insert(
        super::ProviderId::new("openai"),
        super::ProviderConfig::new(
            "OpenAI".to_string(),
            "https://api.openai.com/v1".to_string(),
            Some(super::secret_ref::ResolvedValue::Literal(
                "sk-test".to_string(),
            )),
            "gpt-4o-mini".to_string(),
            HashMap::new(),
        ),
    );

    let mut agents = HashMap::new();
    agents.insert(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            ..Default::default()
        },
    );

    let config = Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers,
        state_root: temp_dir.path().to_str().expect("path").to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels: HashMap::new(),
        default_agent: super::AgentId::new("alice"),
        agents,
        timezone: "Asia/Tokyo".to_string(),
        sleep_batch: super::SleepBatchConfig {
            enabled: true,
            schedule: Some("04:00".to_string()),
            agents: Some(vec![super::AgentId::new("alice")]),
            retry_max_attempts: 5,
            retry_interval_minutes: 10,
            ..Default::default()
        },
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    };

    save_config_with_secrets(&config, &path).expect("save config");

    let yaml = std::fs::read_to_string(&path).expect("yaml");
    assert!(yaml.contains("enabled: true"));
    assert!(yaml.contains("schedule:"));
    assert!(yaml.contains("04:00"));
    assert!(yaml.contains("timezone:"));
    assert!(yaml.contains("Asia/Tokyo"));
    assert!(yaml.contains("- alice"));
    assert!(yaml.contains("max_attempts: 5"));
    assert!(yaml.contains("interval_minutes: 10"));
}

// --- Pulse config tests ---

fn pulse_config_yml(pulse_section: &str) -> String {
    format!(
        r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
channels:
  web:
    enabled: true
    auth_token: web-secret
pulse:
{pulse_section}"#
    )
}

#[test]
#[serial]
fn pulse_config_loads_runtime_fields() {
    // Arrange
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        &pulse_config_yml(
            r#"  tick_interval: "2m"
"#,
        ),
    );

    // Act
    let config = Config::load(Some(&file_path)).expect("load config");

    // Assert
    assert_eq!(config.pulse().tick_interval_secs, 120);
}

#[test]
#[serial]
fn pulse_config_rejects_invalid_tick_interval() {
    // Arrange
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(&temp_dir, &pulse_config_yml(r#"  tick_interval: "0s""#));

    // Act
    let error = Config::load(Some(&file_path)).expect_err("should fail");

    // Assert
    assert!(
        matches!(error, ConfigError::PulseInvalidTickInterval { .. }),
        "expected PulseInvalidTickInterval, got {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Step 1: Telegram config type extension tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Step 2: Config Loader / Persist tests for Telegram multi-bot
// ---------------------------------------------------------------------------

#[test]
#[serial]
fn loads_complete_telegram_channel_config() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let yaml_path = temp_dir.path().join("egopulse.config.yaml");

    let yaml = r#"
default_provider: openai
default_agent: default
agents:
  default:
    label: Default Agent
    telegram_bot: main
  alice:
    label: Alice
  bob:
    label: Bob
providers:
  openai:
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-5
channels:
  telegram:
    enabled: true
    telegram_bots:
      main:
        token: 123456:ABC-DEF

      secondary:
        token:
          source: env
          id: TG_BOT_2_TOKEN

    telegram_channels:
      "123": {}
      "456":
        require_mention: true
        agents: [alice, bob]
        multi_agent: true
        tool_progress: true
        secret: true

"#;
    let env_path = temp_dir.path().join(".env");
    std::fs::write(&env_path, "TG_BOT_2_TOKEN=999:ZZZ\n").expect("write dotenv");
    std::fs::write(&yaml_path, yaml).expect("write yaml");

    let config = Config::load_allow_missing_api_key(Some(&yaml_path)).expect("load config");

    let bots = config.telegram_bots();
    assert_eq!(bots.len(), 2, "should have 2 telegram bots");
    let bot_ids: Vec<&str> = bots.iter().map(|b| b.bot_id.as_str()).collect();
    assert!(bot_ids.contains(&"main"), "should contain 'main' bot");
    assert!(
        bot_ids.contains(&"secondary"),
        "should contain 'secondary' bot"
    );
    assert_eq!(
        config.agents["default"].telegram_bot,
        Some(super::BotId::new("main"))
    );

    let channels = config.telegram_channels();
    let default_chat = channels.get(&123).expect("default chat");
    assert!(!default_chat.require_mention);
    assert_eq!(default_chat.agents, vec![super::AgentId::new("default")]);
    assert!(!default_chat.multi_agent);
    assert!(!default_chat.tool_progress);
    assert!(!default_chat.secret);

    let configured_chat = channels.get(&456).expect("configured chat");
    assert!(configured_chat.require_mention);
    assert_eq!(
        configured_chat.agents,
        vec![super::AgentId::new("alice"), super::AgentId::new("bob")]
    );
    assert!(configured_chat.multi_agent);
    assert!(configured_chat.tool_progress);
    assert!(configured_chat.secret);
}

#[test]
#[serial]
fn save_load_round_trip_preserves_telegram_bots() {
    use crate::config::persist::save_config_with_secrets;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let path = temp_dir.path().join("egopulse.config.yaml");
    let env_path = temp_dir.path().join(".env");
    std::fs::write(&env_path, "TG_BOT_TOKEN=123:abc\n").expect("write dotenv");

    let yaml = r#"
default_provider: openai
providers:
  openai:
    base_url: https://api.openai.com/v1
    api_key: sk-test
    default_model: gpt-5
channels:
  telegram:
    enabled: true
    telegram_bots:
      main:
        token:
          source: env
          id: TG_BOT_TOKEN

    telegram_channels:
      "-100111":
        require_mention: true
        agents:
          - default
"#;
    std::fs::write(&path, yaml).expect("write yaml");

    let config = Config::load_allow_missing_api_key(Some(&path)).expect("load first");

    // Verify parsed correctly
    let bots = config.telegram_bots();
    assert_eq!(bots.len(), 1);
    assert_eq!(*bots[0].bot_id, super::BotId::new("main"));
    let channels = config.telegram_channels();
    let ch = channels.get(&-100111).expect("channel");
    assert!(ch.require_mention);

    // Round-trip: save → reload
    save_config_with_secrets(&config, &path).expect("save");
    let loaded = Config::load_allow_missing_api_key(Some(&path)).expect("load second");

    let bots = loaded.telegram_bots();
    assert_eq!(bots.len(), 1);
    assert_eq!(*bots[0].bot_id, super::BotId::new("main"));
    let channels = loaded.telegram_channels();
    let ch = channels.get(&-100111).expect("channel");
    assert!(ch.require_mention);
    assert_eq!(ch.agents, vec![super::AgentId::new("default")]);
}

// ---------------------------------------------------------------------------
// Step 3: Config resolve method tests for Telegram
// ---------------------------------------------------------------------------

#[test]
fn telegram_runtime_resolution_covers_configured_empty_and_disabled_channels() {
    let mut bots = std::collections::HashMap::new();
    bots.insert(
        super::BotId::new("with_token"),
        super::TelegramBotConfig {
            token: Some(crate::config::secret_ref::env_resolved_value(
                "TG_TOKEN", "123:abc",
            )),
            file_token: None,
        },
    );
    bots.insert(
        super::BotId::new("without_token"),
        super::TelegramBotConfig {
            token: None,
            file_token: None,
        },
    );

    let mut channels = std::collections::HashMap::new();
    channels.insert(
        super::ChannelName::new("telegram"),
        super::ChannelConfig {
            enabled: Some(true),
            telegram_bots: Some(bots),
            telegram_channels: Some(std::collections::HashMap::from([(
                -100123i64,
                super::TelegramChatConfig {
                    require_mention: true,
                    agents: vec![super::AgentId::new("default")],
                    multi_agent: false,
                    ..Default::default()
                },
            )])),
            ..Default::default()
        },
    );

    let config = minimal_config_with_channels(channels);
    let runtime_bots = config.telegram_bots();
    assert_eq!(runtime_bots.len(), 1);
    assert_eq!(*runtime_bots[0].bot_id, super::BotId::new("with_token"));
    let ch = config.telegram_channels();
    assert_eq!(ch.len(), 1);
    let chat = ch.get(&-100123).expect("channel");
    assert!(chat.require_mention);

    let empty = minimal_config_with_channels(std::collections::HashMap::new());
    assert!(empty.telegram_channels().is_empty());

    let mut disabled_bots = std::collections::HashMap::new();
    disabled_bots.insert(
        super::BotId::new("main"),
        super::TelegramBotConfig {
            token: Some(crate::config::secret_ref::env_resolved_value(
                "TG_TOKEN", "tok",
            )),
            file_token: None,
        },
    );
    let disabled = minimal_config_with_channels(std::collections::HashMap::from([(
        super::ChannelName::new("telegram"),
        super::ChannelConfig {
            enabled: Some(false),
            telegram_bots: Some(disabled_bots),
            ..Default::default()
        },
    )]));
    assert!(disabled.telegram_bots().is_empty());
}

fn minimal_config_with_channels(
    channels: std::collections::HashMap<super::ChannelName, super::ChannelConfig>,
) -> super::Config {
    let mut providers = std::collections::HashMap::new();
    providers.insert(
        super::ProviderId::new("openai"),
        super::ProviderConfig::new(
            "OpenAI".to_string(),
            "https://api.openai.com/v1".to_string(),
            None,
            "gpt-5".to_string(),
            std::collections::HashMap::new(),
        ),
    );
    let mut agents = std::collections::HashMap::new();
    agents.insert(
        super::AgentId::new("default"),
        super::AgentConfig {
            label: "Default".to_string(),
            ..Default::default()
        },
    );
    super::Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: None,
        providers,
        state_root: "/tmp/egopulse".to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels,
        default_agent: super::AgentId::new("default"),
        agents,
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    }
}

// ---------------------------------------------------------------------------
// Agent Interaction Profiles tests
// ---------------------------------------------------------------------------

fn profile_config(
    agent_overrides: impl IntoIterator<Item = (super::AgentId, super::AgentConfig)>,
) -> super::Config {
    let mut providers = HashMap::new();
    providers.insert(
        super::ProviderId::new("openai"),
        super::ProviderConfig::new(
            "OpenAI".to_string(),
            "https://api.openai.com/v1".to_string(),
            Some(super::secret_ref::ResolvedValue::Literal(
                "sk-openai".to_string(),
            )),
            "gpt-4o-mini".to_string(),
            HashMap::new(),
        ),
    );
    providers.insert(
        super::ProviderId::new("local"),
        super::ProviderConfig::new(
            "Local".to_string(),
            "http://127.0.0.1:1234/v1".to_string(),
            None,
            "qwen2.5".to_string(),
            HashMap::new(),
        ),
    );

    let mut agents: HashMap<super::AgentId, super::AgentConfig> =
        agent_overrides.into_iter().collect();
    agents
        .entry(super::AgentId::new("default"))
        .or_insert_with(|| super::AgentConfig {
            label: "Default".to_string(),
            ..Default::default()
        });

    let default_agent = agents
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| super::AgentId::new("default"));

    let mut channels = HashMap::new();
    channels.insert(
        super::ChannelName::new("web"),
        super::ChannelConfig {
            enabled: Some(true),
            ..Default::default()
        },
    );

    super::Config {
        default_provider: super::ProviderId::new("openai"),
        default_model: Some("gpt-5".to_string()),
        providers,
        state_root: "/tmp/egopulse".to_string(),
        log_level: "info".to_string(),
        compaction: super::CompactionConfig::default(),
        max_history_messages: 50,
        channels,
        default_agent,
        agents,
        timezone: "UTC".to_string(),
        sleep_batch: super::SleepBatchConfig::default(),
        pulse: super::PulseConfig::default(),
        db: super::DatabaseConfig::default(),
        web_fetch: super::web_fetch::WebFetchConfig::default(),
        webhooks: super::WebhooksConfig::default(),
        speech: super::SpeechConfig::default(),
    }
}

#[test]
fn resolve_llm_uses_profile_model_when_channel_matches() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            provider: Some("openai".to_string()),
            model: None,
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: None,
                    model: Some("gpt-4.1-mini".to_string()),
                },
            )]),
            ..Default::default()
        },
    )]);

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect("resolve");

    assert_eq!(resolved.model, "gpt-4.1-mini");
    assert_eq!(resolved.provider, "openai");
}

#[test]
fn resolve_llm_uses_profile_provider_when_specified() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            provider: None,
            model: None,
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: Some("local".to_string()),
                    model: Some("qwen2.5".to_string()),
                },
            )]),
            ..Default::default()
        },
    )]);

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect("resolve");

    assert_eq!(resolved.provider, "local");
    assert_eq!(resolved.model, "qwen2.5");
    assert_eq!(resolved.base_url, "http://127.0.0.1:1234/v1");
}

#[test]
fn resolve_llm_falls_back_when_profile_not_found_for_channel() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            model: Some("gpt-5".to_string()),
            ..Default::default()
        },
    )]);

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect("resolve");

    assert_eq!(resolved.model, "gpt-5");
}

#[test]
fn resolve_llm_profile_takes_priority_over_agent_default_model() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            model: Some("claude-sonnet-4".to_string()),
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: None,
                    model: Some("gpt-4.1-mini".to_string()),
                },
            )]),
            ..Default::default()
        },
    )]);

    let voice = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect("voice resolve");
    assert_eq!(voice.model, "gpt-4.1-mini");

    let web = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "web")
        .expect("web resolve");
    assert_eq!(web.model, "claude-sonnet-4");
}

#[test]
fn different_agents_can_have_different_models_for_same_profile() {
    let config = profile_config(vec![
        (
            super::AgentId::new("alice"),
            super::AgentConfig {
                label: "Alice".to_string(),
                profiles: HashMap::from([(
                    "voice".to_string(),
                    super::AgentProfileConfig {
                        provider: None,
                        model: Some("gpt-4.1-mini".to_string()),
                    },
                )]),
                ..Default::default()
            },
        ),
        (
            super::AgentId::new("bob"),
            super::AgentConfig {
                label: "Bob".to_string(),
                profiles: HashMap::from([(
                    "voice".to_string(),
                    super::AgentProfileConfig {
                        provider: None,
                        model: Some("claude-sonnet-4".to_string()),
                    },
                )]),
                ..Default::default()
            },
        ),
    ]);

    let alice = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect("alice voice");
    assert_eq!(alice.model, "gpt-4.1-mini");

    let bob = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("bob"), "voice")
        .expect("bob voice");
    assert_eq!(bob.model, "claude-sonnet-4");
}

#[test]
fn resolve_llm_without_profiles_unchanged_behavior() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            model: Some("gpt-5".to_string()),
            ..Default::default()
        },
    )]);

    let resolved = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "web")
        .expect("resolve");

    assert_eq!(resolved.model, "gpt-5");
}

#[test]
fn validate_agent_profile_provider_references() {
    let config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: Some("nonexistent".to_string()),
                    model: None,
                },
            )]),
            ..Default::default()
        },
    )]);

    let error = config
        .resolve_llm_for_agent_channel(&super::AgentId::new("alice"), "voice")
        .expect_err("should fail");

    assert!(
        matches!(error, ConfigError::InvalidProviderReference { ref provider } if provider == "nonexistent"),
        "expected InvalidProviderReference, got {error:?}"
    );
}

#[test]
#[serial]
fn model_instructions_conflict_when_both_specified() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        model_instructions: |
          Be concise.
        model_instructions_file: instructions.txt
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, body);

    let error = Config::load(Some(&file_path)).expect_err("conflict should fail");

    match error {
        ConfigError::ModelInstructionsConflict { provider, model } => {
            assert_eq!(provider, "openai");
            assert_eq!(model, "gpt-4o-mini");
        }
        _ => panic!("expected ModelInstructionsConflict, got {error:?}"),
    }
}

#[test]
#[serial]
fn resolve_model_instructions_returns_inline() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let body = r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        model_instructions: "  Be concise.  "
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, body);
    let config = Config::load(Some(&file_path)).expect("load config");

    let result = config
        .resolve_model_instructions(
            &super::ProviderId::new("openai"),
            "gpt-4o-mini",
            temp_dir.path(),
        )
        .expect("resolve");

    assert_eq!(result.as_deref(), Some("Be concise."));
}

#[test]
#[serial]
fn resolve_model_instructions_reads_file_relative_to_base_dir() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    std::fs::write(temp_dir.path().join("instructions.txt"), "Be concise.\n").expect("write file");
    let body = r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        model_instructions_file: instructions.txt
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, body);
    let config = Config::load(Some(&file_path)).expect("load config");

    let result = config
        .resolve_model_instructions(
            &super::ProviderId::new("openai"),
            "gpt-4o-mini",
            temp_dir.path(),
        )
        .expect("resolve");

    assert_eq!(result.as_deref(), Some("Be concise."));
}

#[test]
#[serial]
fn resolve_model_instructions_returns_none_for_blank_content() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    std::fs::write(temp_dir.path().join("blank.txt"), "   \n\t\n  ").expect("write file");
    let body = r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        model_instructions_file: blank.txt
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, body);
    let config = Config::load(Some(&file_path)).expect("load config");

    let result = config
        .resolve_model_instructions(
            &super::ProviderId::new("openai"),
            "gpt-4o-mini",
            temp_dir.path(),
        )
        .expect("resolve");

    assert_eq!(result, None);
}

#[test]
#[serial]
fn config_sources_over_the_size_limit_are_rejected() {
    // Arrange: a valid config, then one oversized source at a time.
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let yaml = "default_provider: local\nproviders:\n  local:\n    label: Local\n    base_url: http://127.0.0.1:1234/v1\n    default_model: test\n";
    let padding = format!("#{}\n", "a".repeat(super::MAX_CONFIG_FILE_BYTES as usize));
    let config_path = temp_dir.path().join("egopulse.config.yaml");
    let dotenv_path = temp_dir.path().join(".env");
    let is_too_large = |error: ConfigError| {
        matches!(
            error,
            ConfigError::ConfigReadFailed { source, .. }
                if source.kind() == std::io::ErrorKind::FileTooLarge
        )
    };
    std::fs::write(&config_path, yaml).expect("write config");
    super::manager::source_fingerprint(&config_path).expect("sources within the limit");

    // Act
    std::fs::write(&dotenv_path, &padding).expect("write dotenv");
    let dotenv_fingerprint = super::manager::source_fingerprint(&config_path);
    std::fs::remove_file(&dotenv_path).expect("remove dotenv");
    std::fs::write(&config_path, format!("{yaml}{padding}")).expect("write config");
    let yaml_fingerprint = super::manager::source_fingerprint(&config_path);
    let loaded = Config::load_allow_missing_api_key(Some(&config_path));
    let state_root = super::resolve_state_root(Some(&config_path));

    // Assert
    assert!(is_too_large(dotenv_fingerprint.expect_err("dotenv")));
    assert!(is_too_large(yaml_fingerprint.expect_err("yaml")));
    assert!(is_too_large(loaded.expect_err("load")));
    assert!(is_too_large(state_root.expect_err("state root")));
}

#[test]
#[serial]
fn resolve_model_instructions_rejects_file_exceeding_size_limit() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let oversized = "a".repeat(64 * 1024 + 1);
    std::fs::write(temp_dir.path().join("oversize.txt"), &oversized).expect("write file");
    let body = r#"default_provider: openai
providers:
  openai:
    label: OpenAI
    base_url: https://api.openai.com/v1
    api_key: sk-openai
    default_model: gpt-4o-mini
    models:
      gpt-4o-mini:
        model_instructions_file: oversize.txt
channels:
  web:
    enabled: true
    auth_token: web-secret"#;
    let file_path = write_config(&temp_dir, body);
    let config = Config::load(Some(&file_path)).expect("load config");

    let error = config
        .resolve_model_instructions(
            &super::ProviderId::new("openai"),
            "gpt-4o-mini",
            temp_dir.path(),
        )
        .expect_err("should fail");

    match error {
        ConfigError::ModelInstructionsFileUnreadable { detail, .. } => {
            assert!(
                detail.contains("file too large"),
                "expected size-limit detail, got: {detail}"
            );
        }
        _ => panic!("expected ModelInstructionsFileUnreadable, got {error:?}"),
    }
}

#[test]
#[serial]
fn backup_config_default_when_db_section_missing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret"#,
    );

    let config = Config::load_allow_missing_api_key(Some(&file_path)).expect("load config");

    let backup = &config.db.backup;
    assert!(backup.enabled, "enabled default");
    assert_eq!(backup.interval_days, 7, "interval_days default");
    assert_eq!(backup.time, "03:00", "time default");
    assert_eq!(backup.max_generations, 12, "max_generations default");
}

#[test]
#[serial]
fn backup_config_scheduler_enabled_returns_false_when_disabled() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
db:
  backup:
    enabled: false"#,
    );

    let config = Config::load_allow_missing_api_key(Some(&file_path)).expect("load config");

    assert!(!config.db.backup.scheduler_enabled());
}

#[test]
#[serial]
fn backup_config_rejects_zero_interval_and_generations() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());

    for (label, body) in [
        (
            "interval_days",
            r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
db:
  backup:
    interval_days: 0"#,
        ),
        (
            "max_generations",
            r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
db:
  backup:
    max_generations: 0"#,
        ),
    ] {
        let file_path = write_config(&temp_dir, body);
        let result = Config::load_allow_missing_api_key(Some(&file_path));
        match result {
            Err(ConfigError::InvalidBackupConfig(_)) => {}
            other => panic!("{label}: expected InvalidBackupConfig, got {other:?}"),
        }
    }
}

#[test]
#[serial]
fn db_backup_config_round_trips_through_save_and_load() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _home = EnvVarGuard::set("HOME", temp_dir.path());
    let file_path = write_config(
        &temp_dir,
        r#"default_provider: local
providers:
  local:
    label: Local
    base_url: http://127.0.0.1:1234/v1
    default_model: qwen2.5
channels:
  web:
    enabled: true
    auth_token: web-secret
db:
  backup:
    enabled: false
    interval_days: 3
    time: "23:45"
    max_generations: 7"#,
    );

    let original = Config::load_allow_missing_api_key(Some(&file_path)).expect("load");

    original.save_config_with_secrets(&file_path).expect("save");

    let reloaded = Config::load_allow_missing_api_key(Some(&file_path)).expect("reload");

    assert!(!reloaded.db.backup.enabled);
    assert_eq!(reloaded.db.backup.interval_days, 3);
    assert_eq!(reloaded.db.backup.time, "23:45");
    assert_eq!(reloaded.db.backup.max_generations, 7);
}

#[test]
#[serial]
fn webhook_receivers_config_resolves_declared_targets() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let _guard = EnvVarGuard::set("HOME", temp_dir.path())
        .also_set("EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN", "egograph-secret")
        .also_set("EGOPULSE_WEBHOOK_GITHUB_TOKEN", "github-secret");

    let body = format!(
        r#"{sample}
webhooks:
  receivers:
    egograph:
      token:
        source: env
        id: EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN
      target:
        channel: discord
        thread: "1234567890123456789"
        agent: default
    github:
      token:
        source: env
        id: EGOPULSE_WEBHOOK_GITHUB_TOKEN
      target:
        channel: telegram
        thread: "-1001234567890"
        agent: default
"#,
        sample = sample_config()
    );
    let file_path = write_config(&temp_dir, &body);

    let config = Config::load(Some(&file_path)).expect("load webhook config");

    let receivers = config.webhook_receivers();
    assert_eq!(receivers.len(), 2);

    let egograph = receivers
        .get(&crate::config::WebhookReceiverId::new("egograph"))
        .expect("egograph receiver");
    assert_eq!(
        egograph.token.as_ref().expect("token").value(),
        "egograph-secret"
    );
    assert_eq!(egograph.target.channel.as_str(), "discord");
    assert_eq!(egograph.target.thread, "1234567890123456789");
    assert_eq!(
        egograph.target.agent.as_ref().expect("agent"),
        &crate::config::AgentId::new("default")
    );

    let github = receivers
        .get(&crate::config::WebhookReceiverId::new("github"))
        .expect("github receiver");
    assert_eq!(
        github.token.as_ref().expect("token").value(),
        "github-secret"
    );
    assert_eq!(github.target.channel.as_str(), "telegram");
    assert_eq!(github.target.thread, "-1001234567890");
}

#[test]
#[serial]
fn webhook_receiver_requires_token_channel_and_non_web_thread() {
    fn webhook_body(extra: &str) -> String {
        format!(
            "{sample}\nwebhooks:\n  receivers:\n{extra}",
            sample = sample_config()
        )
    }

    {
        let missing_token = r#"    egograph:
      target:
        channel: discord
        thread: "123"
"#;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("HOME", temp_dir.path());
        let file_path = write_config(&temp_dir, &webhook_body(missing_token));
        let error = Config::load(Some(&file_path)).expect_err("missing token");
        assert!(matches!(
            error,
            ConfigError::WebhookReceiverTokenMissing { .. }
        ));
    }

    {
        let missing_channel = r#"    egograph:
      token: some-token
      target:
        thread: "123"
"#;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("HOME", temp_dir.path());
        let file_path = write_config(&temp_dir, &webhook_body(missing_channel));
        let error = Config::load(Some(&file_path)).expect_err("empty channel");
        assert!(matches!(
            error,
            ConfigError::WebhookTargetChannelMissing { .. }
        ));
    }

    {
        let discord_empty_thread = r#"    egograph:
      token: some-token
      target:
        channel: discord
"#;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("HOME", temp_dir.path());
        let file_path = write_config(&temp_dir, &webhook_body(discord_empty_thread));
        let error = Config::load(Some(&file_path)).expect_err("discord empty thread");
        assert!(matches!(
            error,
            ConfigError::WebhookTargetThreadRequired { .. }
        ));
    }

    {
        let web_empty_thread = r#"    egograph:
      token: some-token
      target:
        channel: web
"#;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("HOME", temp_dir.path());
        let file_path = write_config(&temp_dir, &webhook_body(web_empty_thread));
        let config = Config::load(Some(&file_path)).expect("web empty thread is allowed");
        assert_eq!(config.webhook_receivers().len(), 1);
    }
}

#[test]
fn resolve_llm_origin_reports_profile_agent_and_global_sources() {
    // Arrange
    let mut config = profile_config(vec![(
        super::AgentId::new("alice"),
        super::AgentConfig {
            label: "Alice".to_string(),
            provider: Some("local".to_string()),
            model: None,
            profiles: HashMap::from([(
                "voice".to_string(),
                super::AgentProfileConfig {
                    provider: Some("openai".to_string()),
                    model: Some("gpt-4.1-mini".to_string()),
                },
            )]),
            ..Default::default()
        },
    )]);
    let alice = super::AgentId::new("alice");

    // Act
    let (voice, voice_origin) = config
        .resolve_llm_origin_for_agent(&alice, Some("voice"))
        .expect("voice resolve");
    let (web, web_origin) = config
        .resolve_llm_origin_for_agent(&alice, None)
        .expect("web resolve");
    config.default_model = None;
    let (fallback, fallback_origin) = config
        .resolve_llm_origin_for_agent(&alice, Some("web"))
        .expect("fallback resolve");

    // Assert
    assert_eq!(
        (voice.provider.as_str(), voice.model.as_str()),
        ("openai", "gpt-4.1-mini")
    );
    assert_eq!(
        voice_origin,
        super::LlmOrigin {
            provider: super::LlmSettingSource::Profile,
            model: super::LlmSettingSource::Profile,
        }
    );
    assert_eq!(
        (web.provider.as_str(), web.model.as_str()),
        ("local", "gpt-5")
    );
    assert_eq!(
        web_origin,
        super::LlmOrigin {
            provider: super::LlmSettingSource::Agent,
            model: super::LlmSettingSource::GlobalDefault,
        }
    );
    assert_eq!(fallback.model, "qwen2.5");
    assert_eq!(
        fallback_origin.model,
        super::LlmSettingSource::ProviderDefault
    );
}

#[test]
fn resolve_llm_origin_matches_resolve_llm_for_agent_channel() {
    // Arrange
    let config = profile_config(vec![(
        super::AgentId::new("bob"),
        super::AgentConfig {
            label: "Bob".to_string(),
            model: Some("gpt-5-mini".to_string()),
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        },
    )]);
    let bob = super::AgentId::new("bob");

    // Act
    let resolved = config
        .resolve_llm_for_agent_channel(&bob, "discord")
        .expect("resolve");
    let (with_origin, origin) = config
        .resolve_llm_origin_for_agent(&bob, Some("discord"))
        .expect("resolve origin");

    // Assert
    assert_eq!(resolved, with_origin);
    assert_eq!(origin.provider, super::LlmSettingSource::GlobalDefault);
    assert_eq!(origin.model, super::LlmSettingSource::Agent);
}

fn speech_sample(extra: &str) -> String {
    format!("{}\n{extra}", sample_config())
}

fn valid_speech_section() -> &'static str {
    r#"speech:
  tts:
    default_provider: cli_tts
    providers:
      cli_tts:
        kind: command
        command: [say, "{text}"]
        timeout_secs: 30
      worker_tts:
        kind: worker
        command: [worker-bin]
      openai_compat:
        kind: openai_speech
        base_url: "http://127.0.0.1:8080/v1"
        model: "tts-1"
        api_key: "${TTS_API_KEY}"
        response_format: "mp3"
      local_compat:
        kind: openai_speech
        base_url: "http://127.0.0.1:9999/v1"
        model: "tts-1"
agents:
  default:
    label: Default
  lyre:
    label: Lyre
    voice:
      file: lyre.voice.gguf
  vega:
    label: Vega
    voice:
      preset: alloy
      provider: openai_compat"#
}

#[test]
#[serial]
fn speech_config_roundtrips_without_leaking_the_api_key() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let _tts_key = EnvVarGuard::set("TTS_API_KEY", "");
    std::fs::write(dir.path().join(".env"), "TTS_API_KEY=tts-secret-value\n")
        .expect("write dotenv");
    let path = write_config(&dir, &speech_sample(valid_speech_section()));

    // Act
    let loaded = Config::load(Some(&path)).expect("load speech config");
    let tts = loaded.speech.tts.as_ref().expect("tts section");
    let out_path = dir.path().join("saved.yaml");
    loaded
        .save_config_with_secrets(&out_path)
        .expect("save speech config");
    let yaml = std::fs::read_to_string(&out_path).expect("saved yaml");
    let dotenv = std::fs::read_to_string(dir.path().join(".env")).expect("saved dotenv");
    let reloaded = Config::load(Some(&out_path)).expect("reload speech config");

    // Assert: every provider kind and both voice shapes survive the round trip.
    assert_eq!(tts.max_concurrency, 1);
    assert_eq!(tts.max_chunk_chars, 220);
    assert_eq!(tts.cache_max_bytes, 536_870_912);
    assert!(matches!(
        tts.providers.get(&super::TtsProviderId::new("cli_tts")),
        Some(super::TtsProviderConfig::Command {
            timeout_secs: 30,
            ..
        })
    ));
    assert!(matches!(
        tts.providers.get(&super::TtsProviderId::new("worker_tts")),
        Some(super::TtsProviderConfig::Worker {
            idle_timeout_secs: 300,
            timeout_secs: 60,
            ..
        })
    ));
    assert!(matches!(
        tts.providers.get(&super::TtsProviderId::new("openai_compat")),
        Some(super::TtsProviderConfig::OpenaiSpeech {
            response_format,
            api_key: Some(key),
            ..
        }) if response_format == "mp3" && key.value() == "tts-secret-value"
    ));
    assert!(matches!(
        tts.providers.get(&super::TtsProviderId::new("local_compat")),
        Some(super::TtsProviderConfig::OpenaiSpeech {
            response_format,
            api_key: None,
            timeout_secs: 60,
            ..
        }) if response_format == "wav"
    ));
    assert_eq!(
        loaded
            .agents
            .get(&super::AgentId::new("lyre"))
            .and_then(|agent| agent.voice.as_ref())
            .and_then(|voice| voice.file.as_deref()),
        Some("lyre.voice.gguf")
    );
    assert_eq!(
        reloaded
            .agents
            .get(&super::AgentId::new("vega"))
            .and_then(|agent| agent.voice.as_ref())
            .and_then(|voice| voice.preset.as_deref()),
        Some("alloy")
    );
    // Assert: the secret lives only in .env, never in YAML or Debug output.
    assert!(!yaml.contains("tts-secret-value"), "saved yaml:\n{yaml}");
    assert!(yaml.contains("id: TTS_API_KEY"), "saved yaml:\n{yaml}");
    assert!(dotenv.contains("TTS_API_KEY=tts-secret-value"));
    let debug = format!(
        "{:?}",
        tts.providers
            .get(&super::TtsProviderId::new("openai_compat"))
            .expect("openai_compat")
    );
    assert!(!debug.contains("tts-secret-value"), "debug output: {debug}");
}

#[test]
#[serial]
fn speech_config_rejects_invalid_sections() {
    // Arrange: each case breaks exactly one speech validation rule.
    let _tts_key = EnvVarGuard::set("TTS_API_KEY", "tts-secret-value");
    let provider = |body: &str| {
        format!(
            "speech:\n  tts:\n    default_provider: cli_tts\n    providers:\n      cli_tts:\n{body}"
        )
    };
    let command_provider = provider("        kind: command\n        command: [say]");
    let cases: Vec<(String, &str)> = vec![
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      file: a.gguf\n      preset: alloy"),
            "exactly one of file and preset",
        ),
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      provider: cli_tts"),
            "exactly one of file and preset",
        ),
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      file: ../evil.gguf"),
            "plain file name",
        ),
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      file: .hidden.gguf"),
            "plain file name",
        ),
        (
            "speech:\n  tts:\n    default_provider: missing\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "unknown provider 'missing'",
        ),
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      preset: alloy\n      provider: missing"),
            "unknown provider 'missing'",
        ),
        (
            "agents:\n  default:\n    label: Default\n    voice:\n      preset: alloy\n      provider: cli_tts".to_string(),
            "unknown provider 'cli_tts'",
        ),
        (
            "speech:\n  tts:\n    max_concurrency: 0\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "max_concurrency",
        ),
        (
            "speech:\n  tts:\n    max_concurrency: 33\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "max_concurrency",
        ),
        (
            "speech:\n  tts:\n    max_chunk_chars: 19\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "max_chunk_chars",
        ),
        (
            "speech:\n  tts:\n    cache_max_bytes: 1024\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "cache_max_bytes",
        ),
        (
            provider("        kind: command\n        command: []"),
            "command must not be empty",
        ),
        (
            provider("        kind: worker\n        command: [worker-bin]\n        idle_timeout_secs: 0"),
            "idle_timeout_secs",
        ),
        (
            "speech:\n  tts:\n    default_provider: compat\n    providers:\n      compat:\n        kind: openai_speech\n        base_url: \"http://127.0.0.1:8080/v1\"\n        model: tts-1\n        response_format: exe".to_string(),
            "response_format",
        ),
        (
            "speech:\n  tts:\n    default_provider: compat\n    providers:\n      compat:\n        kind: openai_speech\n        base_url: \"ftp://127.0.0.1:8080/v1\"\n        model: tts-1".to_string(),
            "base_url",
        ),
        (
            format!("{command_provider}\nagents:\n  default:\n    label: Default\n    voice:\n      file: 'dir\\evil.gguf'"),
            "plain file name",
        ),
        (
            "speech:\n  tts:\n    max_chunk_chars: 4097\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string(),
            "max_chunk_chars",
        ),
        (
            provider("        kind: command\n        command: ['  ']"),
            "command must not be empty",
        ),
        (
            provider("        kind: command\n        command: [say]\n        timeout_secs: 0"),
            "cli_tts.timeout_secs",
        ),
        (
            provider("        kind: openai_speech\n        base_url: \"http://127.0.0.1:8080/v1\"\n        model: ' '"),
            "model must not be empty",
        ),
        (
            provider("        kind: command\n        command: [say]\n      CLI_TTS:\n        kind: command\n        command: [say]"),
            "more than once",
        ),
    ];

    for (body, expected) in cases {
        // Act
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_config(&dir, &speech_sample(&body));
        let error = Config::load(Some(&path)).expect_err("invalid speech config must fail");

        // Assert
        assert!(
            matches!(&error, ConfigError::InvalidSpeechConfig(detail) if detail.contains(expected)),
            "expected {expected:?} in error, got {error}"
        );
    }
}

#[test]
fn speech_config_accepts_the_maximum_chunk_length() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let _tts_key = EnvVarGuard::set("TTS_API_KEY", "tts-secret-value");
    let body = "speech:\n  tts:\n    max_chunk_chars: 4096\n    providers:\n      cli_tts:\n        kind: command\n        command: [say]".to_string();
    let path = write_config(&dir, &speech_sample(&body));

    // Act
    let loaded = Config::load(Some(&path)).expect("load maximum chunk length");

    // Assert
    assert_eq!(loaded.speech.tts.expect("tts").max_chunk_chars, 4096);
}

#[test]
fn resolve_speech_tts_for_agent_prefers_the_agent_provider() {
    use crate::ports::speech::ResolvedVoice;
    use std::collections::HashMap;

    // Arrange
    let mut config = crate::test_support::test_config("/tmp/speech-resolve");
    config.speech.tts = Some(super::TtsConfig {
        default_provider: Some(super::TtsProviderId::new("cli_tts")),
        providers: HashMap::from([
            (
                super::TtsProviderId::new("cli_tts"),
                super::TtsProviderConfig::Command {
                    command: vec!["say".to_string()],
                    timeout_secs: 60,
                    options: Default::default(),
                },
            ),
            (
                super::TtsProviderId::new("openai_compat"),
                super::TtsProviderConfig::OpenaiSpeech {
                    base_url: "http://127.0.0.1:8080/v1".to_string(),
                    model: "tts-1".to_string(),
                    api_key: None,
                    response_format: "wav".to_string(),
                    timeout_secs: 60,
                    options: Default::default(),
                },
            ),
        ]),
        ..Default::default()
    });
    config.agents.insert(
        super::AgentId::new("lyre"),
        super::AgentConfig {
            label: "Lyre".to_string(),
            voice: Some(super::AgentVoiceConfig {
                file: Some("lyre.voice.gguf".to_string()),
                preset: None,
                provider: Some(super::TtsProviderId::new("openai_compat")),
            }),
            ..Default::default()
        },
    );
    config.agents.insert(
        super::AgentId::new("vega"),
        super::AgentConfig {
            label: "Vega".to_string(),
            voice: Some(super::AgentVoiceConfig {
                file: None,
                preset: Some("alloy".to_string()),
                provider: None,
            }),
            ..Default::default()
        },
    );

    // Act
    let lyre = super::AgentId::new("lyre");
    let resolved = config
        .resolve_speech_tts_for_agent(&lyre)
        .expect("resolve lyre");
    let vega = config
        .resolve_speech_tts_for_agent(&super::AgentId::new("vega"))
        .expect("resolve vega");

    // Assert
    assert_eq!(
        config.agent_voice_dir(&lyre),
        std::path::PathBuf::from("/tmp/speech-resolve/agents/lyre/voice")
    );
    assert_eq!(resolved.provider_id.as_str(), "openai_compat");
    assert_eq!(
        resolved.voice,
        ResolvedVoice::File(std::path::PathBuf::from(
            "/tmp/speech-resolve/agents/lyre/voice/lyre.voice.gguf"
        ))
    );
    assert_eq!(vega.provider_id.as_str(), "cli_tts");
    assert_eq!(vega.voice, ResolvedVoice::Preset("alloy".to_string()));
    assert!(matches!(
        config.resolve_speech_tts_for_agent(&super::AgentId::new("default")),
        Err(crate::error::SpeechError::VoiceNotConfigured { .. })
    ));
    assert!(matches!(
        config.resolve_speech_tts_for_agent(&super::AgentId::new("missing")),
        Err(crate::error::SpeechError::VoiceNotConfigured { .. })
    ));
}

#[test]
fn saved_speech_providers_are_written_in_sorted_order() {
    use std::collections::HashMap;

    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("egopulse.config.yaml");
    let mut config = crate::test_support::test_config(dir.path().to_str().expect("path"));
    let command = |program: &str| super::TtsProviderConfig::Command {
        command: vec![program.to_string()],
        timeout_secs: 60,
        options: Default::default(),
    };
    config.speech.tts = Some(super::TtsConfig {
        default_provider: Some(super::TtsProviderId::new("zeta")),
        providers: HashMap::from([
            (super::TtsProviderId::new("zeta"), command("zeta-bin")),
            (super::TtsProviderId::new("alpha"), command("alpha-bin")),
        ]),
        ..Default::default()
    });

    // Act
    config.save_config_with_secrets(&path).expect("save config");
    let yaml = std::fs::read_to_string(&path).expect("saved yaml");

    // Assert: provider output order follows the sorted ids, not map iteration.
    let alpha = yaml.find("alpha:").expect("alpha provider");
    let zeta = yaml.find("zeta:").expect("zeta provider");
    assert!(alpha < zeta, "providers not sorted:\n{yaml}");
}
