//! The config file as the wizard reads and writes it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::fs::{self, DirEntry};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use egopulse_core::config::secret_ref::{
    DISCORD_BOT_TOKEN_ENV_NAME, ResolvedValue, TELEGRAM_BOT_TOKEN_ENV_NAME,
    WEB_AUTH_TOKEN_ENV_NAME, env_resolved_value, env_yaml_value, provider_api_key_env_name,
};
use egopulse_core::config::{
    AgentId, BotId, ChannelConfig, ChannelName, Config, DEFAULT_MAX_HISTORY_MESSAGES,
    DiscordBotConfig, ProviderConfig, ProviderId, TelegramBotConfig, default_state_root,
    is_valid_base_url,
};
use egopulse_core::error::{ConfigError, SetupWizardError};
use yaml_serde::Value;

use super::SetupInputs;
use super::providers::ProviderPreset;

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// Defaults offered to the user, read straight from the YAML so that a config
/// which no longer loads still prefills what it can.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ExistingConfig {
    pub(super) state_root: Option<String>,
    pub(super) agent_label: String,
    pub(super) provider_id: String,
    /// Valid base URLs of the configured providers, by lower-case id.
    base_urls: BTreeMap<String, String>,
    pub(super) model: String,
    pub(super) web_enabled: bool,
    web_port: u64,
    pub(super) discord_enabled: bool,
    pub(super) telegram_enabled: bool,
    /// Whether the user explicitly consented to replacing an unreadable config.
    pub(super) replace_unreadable: bool,
}

impl Default for ExistingConfig {
    fn default() -> Self {
        Self {
            state_root: None,
            agent_label: String::new(),
            provider_id: String::new(),
            base_urls: BTreeMap::new(),
            model: String::new(),
            web_enabled: true,
            web_port: 10961,
            discord_enabled: false,
            telegram_enabled: false,
            replace_unreadable: false,
        }
    }
}

impl ExistingConfig {
    pub(super) fn for_replacement() -> Self {
        Self {
            replace_unreadable: true,
            ..Self::default()
        }
    }

    /// # Errors
    ///
    /// Returns a message for the user when `yaml` is not valid YAML.
    pub(super) fn parse(yaml: &str) -> Result<Self, String> {
        let root: Value = yaml_serde::from_str(yaml)
            .map_err(|error| format!("Failed to parse existing config YAML: {error}"))?;

        let mut existing = Self {
            state_root: root["state_root"].as_str().map(str::to_string),
            ..Self::default()
        };
        if let Some(agent) = root["default_agent"].as_str() {
            existing.agent_label = string(&root["agents"][agent]["label"]).unwrap_or_default();
        }
        existing.base_urls = root["providers"]
            .as_mapping()
            .into_iter()
            .flatten()
            .filter_map(|(id, provider)| Some((id.as_str()?, provider["base_url"].as_str()?)))
            .filter(|(_, url)| is_valid_base_url(url))
            .map(|(id, url)| (id.trim().to_ascii_lowercase(), url.to_string()))
            .collect();
        if let Some(provider) = root["default_provider"].as_str() {
            existing.read_provider(provider.trim(), &root);
        }

        let enabled = |channel: &str| root["channels"][channel]["enabled"].as_bool();
        existing.web_enabled = enabled("web").unwrap_or(existing.web_enabled);
        existing.web_port = root["channels"]["web"]["port"]
            .as_u64()
            .unwrap_or(existing.web_port);
        existing.discord_enabled = enabled("discord").unwrap_or(existing.discord_enabled);
        existing.telegram_enabled = enabled("telegram").unwrap_or(existing.telegram_enabled);
        Ok(existing)
    }

    fn read_provider(&mut self, id: &str, root: &Value) {
        let preset = ProviderPreset::find(id);
        let id = preset.map_or(id, |preset| preset.id);
        let provider = &root["providers"][id];

        self.provider_id = id.to_string();
        self.model = string(&root["default_model"])
            .or_else(|| string(&provider["default_model"]))
            .or_else(|| preset.map(|preset| preset.default_model.to_string()))
            .unwrap_or_default();
    }

    pub(super) fn base_url(&self, provider_id: &str) -> Option<&str> {
        let url = self.base_urls.get(&provider_id.to_ascii_lowercase())?;
        Some(url)
    }

    /// Address of the Web UI on this machine.
    pub(super) fn web_ui_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.web_port)
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

const BACKUP_DIR: &str = "egopulse.config.backups";
const MAX_BACKUPS: usize = 50;

/// Applies validated `inputs` on top of the config at `config_path`, keeping
/// every setting the wizard does not ask about.
///
/// Returns the backup of the previous config, if there was one.
///
/// # Errors
///
/// Returns [`SetupWizardError::Save`] when a directory, the backup, or the
/// config itself cannot be written.
pub(super) fn save(
    inputs: &SetupInputs,
    existing: &ExistingConfig,
    config_path: &Path,
) -> Result<Option<PathBuf>, SetupWizardError> {
    let state_root = match &existing.state_root {
        Some(state_root) => state_root.clone(),
        None => default_state_root()
            .map_err(failed_to("resolve state root"))?
            .to_string_lossy()
            .into_owned(),
    };
    if let Some(config_dir) = config_path.parent() {
        fs::create_dir_all(config_dir).map_err(failed_to("create config directory"))?;
    }
    fs::create_dir_all(Path::new(&state_root).join("workspace"))
        .map_err(failed_to("create workspace directory"))?;

    let mut config = if !config_path.exists() {
        blank_config()
    } else {
        match Config::load_allow_missing_api_key(Some(config_path)) {
            Ok(config) => config,
            Err(ConfigError::ConfigNotFound { .. }) => blank_config(),
            Err(ConfigError::ConfigParseFailed { .. }) if existing.replace_unreadable => {
                blank_config()
            }
            Err(ConfigError::ConfigReadFailed { source, .. })
                if existing.replace_unreadable
                    && source.kind() == std::io::ErrorKind::InvalidData =>
            {
                blank_config()
            }
            Err(error) => {
                return Err(SetupWizardError::Save(format!(
                    "failed to load existing config: {error}"
                )));
            }
        }
    };
    config.state_root = state_root;
    apply_inputs(&mut config, inputs);

    let backup = config_path
        .exists()
        .then(|| back_up(config_path))
        .transpose()?;
    config
        .save_config_with_secrets(config_path)
        .map_err(failed_to("save config"))?;
    Ok(backup)
}

fn blank_config() -> Config {
    Config {
        default_provider: ProviderId::new(""),
        default_model: None,
        providers: HashMap::new(),
        state_root: String::new(),
        log_level: "info".to_string(),
        compaction: Default::default(),
        max_history_messages: DEFAULT_MAX_HISTORY_MESSAGES,
        channels: HashMap::new(),
        default_agent: AgentId::new(""),
        agents: HashMap::new(),
        timezone: "UTC".to_string(),
        sleep_batch: Default::default(),
        pulse: Default::default(),
        db: Default::default(),
        web_fetch: Default::default(),
        webhooks: Default::default(),
        speech: Default::default(),
    }
}

fn apply_inputs(config: &mut Config, inputs: &SetupInputs) {
    let agent_id = AgentId::new(&inputs.agent_id());
    config.default_agent = agent_id.clone();
    config.agents.entry(agent_id).or_default().label = inputs.agent_label.clone();

    let provider_id = ProviderId::new(inputs.provider_id());
    config.default_provider = provider_id.clone();
    config.default_model = Some(inputs.model.clone());
    let provider = config
        .providers
        .entry(provider_id)
        .or_insert_with(|| new_provider(inputs));
    apply_provider(provider, inputs);

    if inputs.web_enabled {
        apply_web_token(enable_channel(config, "web"));
    } else {
        disable_channel(config, "web");
    }
    match &inputs.discord_bot_token {
        Some(token) => apply_discord_token(enable_channel(config, "discord"), token),
        None => disable_channel(config, "discord"),
    }
    match &inputs.telegram_bot_token {
        Some(token) => apply_telegram_token(enable_channel(config, "telegram"), token),
        None => disable_channel(config, "telegram"),
    }
}

fn new_provider(inputs: &SetupInputs) -> ProviderConfig {
    let default_model = inputs
        .provider
        .map_or(inputs.model.as_str(), |preset| preset.default_model);
    ProviderConfig::new(
        inputs.provider_label().to_string(),
        inputs.base_url.clone(),
        None,
        default_model.to_string(),
        HashMap::new(),
    )
}

fn apply_provider(provider: &mut ProviderConfig, inputs: &SetupInputs) {
    provider.base_url = inputs.base_url.clone();
    provider.api_key = (!inputs.api_key.is_empty()).then(|| {
        env_resolved_value(
            provider_api_key_env_name(inputs.provider_id()),
            &inputs.api_key,
        )
    });
    let preset_models = inputs.provider.map_or(&[][..], |preset| preset.models);
    for model in preset_models.iter().copied().chain([inputs.model.as_str()]) {
        provider.models.entry(model.to_string()).or_default();
    }
}

fn enable_channel<'a>(config: &'a mut Config, name: &str) -> &'a mut ChannelConfig {
    let channel = config.channels.entry(ChannelName::new(name)).or_default();
    channel.enabled = Some(true);
    channel
}

/// Keeps the entry: agents may refer to its bots, and its settings are there
/// when the channel is enabled again.
fn disable_channel(config: &mut Config, name: &str) {
    if let Some(channel) = config.channels.get_mut(&ChannelName::new(name)) {
        channel.enabled = Some(false);
    }
}

/// Gives the Web UI an auth token unless it has one.
fn apply_web_token(web: &mut ChannelConfig) {
    let has_token = web
        .auth_token
        .as_ref()
        .is_some_and(|token| !token.value().trim().is_empty());
    if !has_token {
        web.auth_token = Some(env_resolved_value(
            WEB_AUTH_TOKEN_ENV_NAME,
            generate_auth_token(),
        ));
        web.file_auth_token = Some(env_yaml_value(WEB_AUTH_TOKEN_ENV_NAME));
    }
}

fn apply_discord_token(discord: &mut ChannelConfig, token: &str) {
    let bots = discord.discord_bots.get_or_insert_default();
    let tokens = bots.iter().map(|(id, bot)| (id, bot.token.as_ref()));
    if let Some(id) = bot_to_update(tokens, DISCORD_BOT_TOKEN_ENV_NAME, token) {
        let bot = DiscordBotConfig {
            token: Some(env_resolved_value(DISCORD_BOT_TOKEN_ENV_NAME, token)),
            file_token: Some(env_yaml_value(DISCORD_BOT_TOKEN_ENV_NAME)),
        };
        bots.insert(id, bot);
    }
}

fn apply_telegram_token(telegram: &mut ChannelConfig, token: &str) {
    let bots = telegram.telegram_bots.get_or_insert_default();
    let tokens = bots.iter().map(|(id, bot)| (id, bot.token.as_ref()));
    if let Some(id) = bot_to_update(tokens, TELEGRAM_BOT_TOKEN_ENV_NAME, token) {
        let bot = TelegramBotConfig {
            token: Some(env_resolved_value(TELEGRAM_BOT_TOKEN_ENV_NAME, token)),
            file_token: Some(env_yaml_value(TELEGRAM_BOT_TOKEN_ENV_NAME)),
        };
        bots.insert(id, bot);
    }
}

/// Bot that `token` is meant for, or `None` when a bot already uses it: a
/// second bot with the same token would answer every message twice.
///
/// The wizard asks for one token without naming a bot and stores it as
/// `env_name`, so it belongs to the bot that reads `env_name`, else to the only
/// bot there is, else to `default`.
fn bot_to_update<'a>(
    bots: impl Iterator<Item = (&'a BotId, Option<&'a ResolvedValue>)>,
    env_name: &str,
    token: &str,
) -> Option<BotId> {
    let bots: Vec<_> = bots.collect();
    let uses_token = |current: &ResolvedValue| current.value() == token;
    if bots.iter().any(|(_, it)| it.is_some_and(uses_token)) {
        return None;
    }

    let reads_env = |current: &ResolvedValue| match current {
        ResolvedValue::EnvRef { id, .. } => id == env_name,
        ResolvedValue::Literal(_) | ResolvedValue::ExecRef { .. } => false,
    };
    let only_bot = match bots.as_slice() {
        [bot] => Some(bot),
        _ => None,
    };
    let target = bots
        .iter()
        .find(|(_, it)| it.is_some_and(reads_env))
        .or(only_bot);
    Some(target.map_or_else(|| BotId::new("default"), |(id, _)| (*id).clone()))
}

fn generate_auth_token() -> String {
    STANDARD.encode(rand::random::<[u8; 32]>())
}

/// Copies the config aside and drops the oldest copies over [`MAX_BACKUPS`].
fn back_up(config_path: &Path) -> Result<PathBuf, SetupWizardError> {
    let dir = config_path.with_file_name(BACKUP_DIR);
    fs::create_dir_all(&dir).map_err(failed_to("create backup dir"))?;

    let prefix = format!(
        "{}.",
        config_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    );
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let backup = dir.join(format!("{prefix}{timestamp}.bak"));
    fs::copy(config_path, &backup).map_err(failed_to("backup config"))?;

    let mut backups: Vec<DirEntry> = fs::read_dir(&dir)
        .map_err(failed_to("read backup dir"))?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    backups.sort_by_key(|entry| entry.metadata().and_then(|it| it.modified()).ok());
    let excess = backups.len().saturating_sub(MAX_BACKUPS);
    for oldest in &backups[..excess] {
        fs::remove_file(oldest.path()).map_err(failed_to("remove old backup"))?;
    }
    Ok(backup)
}

fn failed_to<E: Display>(action: &'static str) -> impl FnOnce(E) -> SetupWizardError {
    move |error| SetupWizardError::Save(format!("failed to {action}: {error}"))
}

#[cfg(test)]
mod tests {
    use egopulse_core::config::ProviderHeaderValue;
    use tempfile::TempDir;

    use super::*;
    use crate::setup::test_support::inputs;

    #[test]
    fn defaults_come_from_the_previous_config() {
        let yaml = "
state_root: /data
default_provider: my-llm
default_agent: lyre
providers:
  my-llm:
    base_url: https://llm.example/v1
    default_model: m1
agents:
  lyre:
    label: Lyre
channels:
  web:
    enabled: false
    port: 8080
  telegram:
    enabled: true
";

        assert_eq!(
            ExistingConfig::parse(yaml),
            Ok(ExistingConfig {
                state_root: Some("/data".into()),
                agent_label: "Lyre".into(),
                provider_id: "my-llm".into(),
                base_urls: BTreeMap::from([("my-llm".into(), "https://llm.example/v1".into())]),
                model: "m1".into(),
                web_enabled: false,
                web_port: 8080,
                discord_enabled: false,
                telegram_enabled: true,
                replace_unreadable: false,
            })
        );
    }

    #[test]
    fn preset_fills_what_the_provider_entry_leaves_out() {
        let preset = ProviderPreset::find("openai").expect("preset");

        let existing = ExistingConfig::parse("default_provider: OpenAI").expect("valid yaml");

        assert_eq!(
            existing,
            ExistingConfig {
                provider_id: "openai".into(),
                model: preset.default_model.into(),
                ..ExistingConfig::default()
            }
        );
    }

    /// Config directory whose state root stays inside it.
    fn setup_dir(yaml: &str) -> (TempDir, PathBuf, ExistingConfig) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let yaml = format!("state_root: {}/state\n{yaml}", dir.path().display());
        let existing = ExistingConfig::parse(&yaml).expect("valid yaml");
        fs::write(&config_path, yaml).expect("write config");
        (dir, config_path, existing)
    }

    #[test]
    fn new_config_loads_and_keeps_secrets_out_of_the_yaml() {
        // Arrange
        let (dir, config_path, existing) = setup_dir("");
        fs::remove_file(&config_path).expect("remove config");
        let mut inputs = inputs("My Agent", "openai");
        inputs.model = "gpt-next".to_string();
        inputs.web_enabled = true;
        inputs.discord_bot_token = Some("discord-token".to_string());
        inputs.telegram_bot_token = Some("telegram-token".to_string());

        // Act
        let backup = save(&inputs, &existing, &config_path).expect("save");

        // Assert
        assert_eq!(backup, None);
        let config = Config::load(Some(&config_path)).expect("load");
        assert_eq!(config.default_agent, AgentId::new("my-agent"));
        assert_eq!(config.agents[&config.default_agent].label, "My Agent");
        assert_eq!(config.default_model.as_deref(), Some("gpt-next"));
        assert!(
            config.providers[&config.default_provider]
                .models
                .contains_key("gpt-next")
        );
        assert!(config.web_auth_token().is_some());
        assert!(dir.path().join("state/workspace").is_dir());

        let yaml = fs::read_to_string(&config_path).expect("read config");
        let dotenv = fs::read_to_string(dir.path().join(".env")).expect("read .env");
        for secret in ["sk-test-key", "discord-token", "telegram-token"] {
            assert!(!yaml.contains(secret), "{yaml}");
            assert!(dotenv.contains(secret), "{secret}");
        }
    }

    /// A config with settings the wizard never asks about in every section.
    const CUSTOMIZED: &str = "\
default_provider: openai
default_agent: partner
max_history_messages: 77
providers:
  openai:
    label: Mine
    base_url: https://api.openai.com/v1
    default_model: gpt-4o
    models:
      gpt-5:
        context_window_tokens: 1234
    headers:
      x-session: fixed
  ollama:
    label: Ollama
    base_url: http://127.0.0.1:11434/v1
    default_model: llama3.2
agents:
  partner:
    label: Old label
    model: gpt-4o
    discord_bot: main
  researcher:
    label: Researcher
channels:
  web:
    enabled: true
    host: 0.0.0.0
    port: 12345
    allowed_origins: [https://ui.example]
    auth_token:
      source: env
      id: WEB_AUTH_TOKEN
  discord:
    enabled: true
    bots:
      main:
        token: old-discord
    channels:
      '111':
        agents: [researcher]
  telegram:
    enabled: true
    telegram_bots:
      main:
        token: old-telegram
    telegram_channels:
      '-222':
        agents: [researcher]
";

    fn customized_dir() -> (TempDir, PathBuf, ExistingConfig) {
        let (dir, config_path, existing) = setup_dir(CUSTOMIZED);
        fs::write(dir.path().join(".env"), "WEB_AUTH_TOKEN=existing-token\n").expect("write .env");
        (dir, config_path, existing)
    }

    #[test]
    fn rerun_keeps_settings_the_wizard_does_not_ask_about() {
        // Arrange
        let (_dir, config_path, existing) = customized_dir();
        let previous = fs::read_to_string(&config_path).expect("read config");
        let mut inputs = inputs("Partner", "openai");
        inputs.web_enabled = true;
        inputs.discord_bot_token = Some("new-discord".to_string());
        inputs.telegram_bot_token = Some("old-telegram".to_string());

        // Act
        let backup = save(&inputs, &existing, &config_path).expect("save");

        // Assert
        let backup = fs::read_to_string(backup.expect("backup")).expect("read backup");
        assert_eq!(backup, previous);

        let config = Config::load(Some(&config_path)).expect("load");
        assert_eq!(Some(&config.state_root), existing.state_root.as_ref());
        assert_eq!(config.max_history_messages, 77);

        let openai = &config.providers[&ProviderId::new("openai")];
        assert_eq!(openai.label, "Mine");
        assert_eq!(openai.default_model, "gpt-4o");
        assert_eq!(openai.models["gpt-5"].context_window_tokens, Some(1234));
        assert_eq!(
            openai.headers["x-session"],
            ProviderHeaderValue::Literal("fixed".to_string())
        );
        assert!(config.providers.contains_key("ollama"));

        let partner = &config.agents[&AgentId::new("partner")];
        assert_eq!(partner.label, "Partner");
        assert_eq!(partner.model.as_deref(), Some("gpt-4o"));
        assert!(config.agents.contains_key(&AgentId::new("researcher")));

        assert_eq!(config.web_auth_token(), Some("existing-token"));
        assert_eq!((config.web_host(), config.web_port()), ("0.0.0.0", 12345));
        assert_eq!(config.web_allowed_origins(), ["https://ui.example"]);
        let discord_bots = config.discord_bots();
        let discord_bots = discord_bots
            .iter()
            .map(|bot| (bot.bot_id.as_str(), bot.token));
        assert_eq!(discord_bots.collect::<Vec<_>>(), [("main", "new-discord")]);
        assert!(config.discord_channels().contains_key(&111));
        let telegram_bots = config.telegram_bots();
        let telegram_bots = telegram_bots
            .iter()
            .map(|bot| (bot.bot_id.as_str(), bot.token));
        assert_eq!(
            telegram_bots.collect::<Vec<_>>(),
            [("main", "old-telegram")]
        );
        assert!(config.telegram_channels().contains_key(&-222));
    }

    #[test]
    fn disabled_channels_keep_their_settings() {
        // Arrange
        let (_dir, config_path, existing) = customized_dir();

        // Act
        save(&inputs("Partner", "openai"), &existing, &config_path).expect("save");

        // Assert
        let config = Config::load(Some(&config_path)).expect("load");
        for channel in ["web", "discord", "telegram"] {
            assert!(!config.channel_enabled(channel), "{channel}");
        }
        assert_eq!(config.web_port(), 12345);
        assert_eq!(config.web_auth_token(), Some("existing-token"));
        assert!(config.discord_channels().contains_key(&111));
        assert!(config.telegram_channels().contains_key(&-222));
    }

    #[test]
    fn token_goes_to_the_bot_it_is_meant_for() {
        // Arrange
        let ids = ["main", "other", "third"].map(BotId::new);
        let tokens = [("A", "a"), ("B", "b"), ("TOKEN", "c")]
            .map(|(name, token)| env_resolved_value(name, token));
        let target = |bots: usize, token: &str| {
            let known = ids.iter().zip(tokens.iter().map(Some)).take(bots);
            bot_to_update(known, "TOKEN", token).map(|id| id.to_string())
        };

        // Act & Assert
        assert_eq!(target(0, "new").as_deref(), Some("default"));
        assert_eq!(target(1, "new").as_deref(), Some("main"));
        assert_eq!(target(2, "new").as_deref(), Some("default"));
        assert_eq!(target(3, "new").as_deref(), Some("third"));
        assert_eq!(target(3, "b"), None);
    }

    #[test]
    fn existing_invalid_config_is_not_silently_replaced() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let invalid = "default_provider: [\n";
        fs::write(&config_path, invalid).expect("write invalid config");
        let existing = ExistingConfig {
            state_root: Some(dir.path().join("state").to_string_lossy().into_owned()),
            ..ExistingConfig::default()
        };

        // Act
        let result = save(&inputs("Partner", "openai"), &existing, &config_path);

        // Assert
        assert!(
            matches!(result, Err(SetupWizardError::Save(_))),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("read config"),
            invalid
        );
        assert!(!dir.path().join(BACKUP_DIR).exists());
    }

    #[test]
    fn existing_config_with_unresolved_secret_is_not_silently_replaced() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let yaml = format!(
            "state_root: {}/state\ndefault_provider: openai\nproviders:\n  openai:\n    base_url: https://api.openai.com/v1\n    default_model: gpt-4o\n    api_key:\n      source: env\n      id: EGOPULSE_TEST_SETUP_UNRESOLVED\nagents:\n  partner:\n    label: Partner\n",
            dir.path().display()
        );
        fs::write(&config_path, &yaml).expect("write config");
        let existing = ExistingConfig {
            state_root: Some(dir.path().join("state").to_string_lossy().into_owned()),
            ..ExistingConfig::default()
        };

        // Act
        let result = save(&inputs("Partner", "openai"), &existing, &config_path);

        // Assert
        assert!(
            matches!(result, Err(SetupWizardError::Save(_))),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(&config_path).expect("read config"), yaml);
    }

    #[test]
    fn replacement_mode_backs_up_and_replaces_unparseable_config() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let invalid = "default_provider: [\n";
        fs::write(&config_path, invalid).expect("write invalid config");
        let mut existing = ExistingConfig::for_replacement();
        existing.state_root = Some(dir.path().join("state").to_string_lossy().into_owned());

        // Act
        let backup = save(&inputs("Partner", "openai"), &existing, &config_path).expect("save");

        // Assert
        let backup = backup.expect("backup");
        assert_eq!(fs::read_to_string(backup).expect("read backup"), invalid);
        assert!(Config::load(Some(&config_path)).is_ok());
    }

    #[test]
    fn replacement_mode_backs_up_and_replaces_non_utf8_config() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let invalid_bytes = [0xffu8, 0xfe, 0xfd];
        fs::write(&config_path, invalid_bytes).expect("write invalid utf8 config");
        let mut existing = ExistingConfig::for_replacement();
        existing.state_root = Some(dir.path().join("state").to_string_lossy().into_owned());

        // Act
        let backup = save(&inputs("Partner", "openai"), &existing, &config_path).expect("save");

        // Assert
        let backup = backup.expect("backup");
        assert_eq!(fs::read(backup).expect("read backup"), invalid_bytes);
        assert!(Config::load(Some(&config_path)).is_ok());
    }

    #[test]
    fn replacement_mode_still_rejects_unresolved_secret() {
        // Arrange
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("egopulse.config.yaml");
        let yaml = format!(
            "state_root: {}/state\ndefault_provider: openai\nproviders:\n  openai:\n    base_url: https://api.openai.com/v1\n    default_model: gpt-4o\n    api_key:\n      source: env\n      id: EGOPULSE_TEST_SETUP_REPLACEMENT_UNRESOLVED\nagents:\n  partner:\n    label: Partner\n",
            dir.path().display()
        );
        fs::write(&config_path, &yaml).expect("write config");
        let mut existing = ExistingConfig::for_replacement();
        existing.state_root = Some(dir.path().join("state").to_string_lossy().into_owned());

        // Act
        let result = save(&inputs("Partner", "openai"), &existing, &config_path);

        // Assert
        assert!(
            matches!(result, Err(SetupWizardError::Save(_))),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(&config_path).expect("read config"), yaml);
        assert!(!dir.path().join(BACKUP_DIR).exists());
    }

    #[test]
    fn oldest_backups_are_dropped() {
        // Arrange
        let (dir, config_path, _) = setup_dir("");
        let backups = || {
            let entries = fs::read_dir(dir.path().join(BACKUP_DIR)).expect("read backups");
            entries
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>()
        };
        let oldest = back_up(&config_path).expect("back up");
        let epoch = fs::File::open(&oldest).expect("open backup");
        epoch.set_modified(UNIX_EPOCH).expect("age backup");

        // Act
        for _ in 0..MAX_BACKUPS {
            back_up(&config_path).expect("back up");
        }

        // Assert
        assert_eq!(backups().len(), MAX_BACKUPS);
        assert!(!oldest.exists());
    }
}
