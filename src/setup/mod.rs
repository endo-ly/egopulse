//! Interactive setup wizard behind `egopulse setup`.

mod config_file;
mod providers;

use std::io::{self, Write};
use std::path::Path;

use dialoguer::theme::ColorfulTheme;
use egopulse_core::config::types::provider_allows_empty_api_key;
use egopulse_core::config::{default_config_path, is_valid_base_url};
use egopulse_core::error::{EgoPulseError, SetupWizardError};

use self::config_file::ExistingConfig;
use self::providers::{PROVIDER_PRESETS, ProviderPreset};

/// Asks for the minimum settings to run an agent and writes the config file.
///
/// Aborting the wizard is not an error.
///
/// # Errors
///
/// Returns an error when the terminal cannot be read or the config cannot be
/// written.
pub(crate) fn run_setup_wizard() -> Result<(), EgoPulseError> {
    let config_path = default_config_path()
        .map_err(|error| SetupWizardError::ConfigResolve(error.to_string()))?;
    match run_wizard(&Console, &config_path) {
        Err(SetupWizardError::Aborted) => Ok(()),
        outcome => Ok(outcome?),
    }
}

/// What to do with reviewed answers.
#[derive(Clone, Copy)]
enum ReviewDecision {
    Save,
    StartOver,
    Abort,
}

fn run_wizard(terminal: &dyn Terminal, config_path: &Path) -> Result<(), SetupWizardError> {
    terminal.print(&welcome_message(config_path));
    let existing = load_existing(terminal, config_path)?;

    loop {
        let inputs = ask_inputs(terminal, &existing)?;
        if let Err(message) = inputs.validate() {
            terminal.print(&format!("Invalid input: {message}"));
            terminal.print("Please answer the questions again.");
            continue;
        }

        terminal.print(&review_message(&inputs));
        match ask_review(terminal)? {
            ReviewDecision::Save => {
                let backup = config_file::save(&inputs, &existing, config_path)?;
                terminal.print(ADDITIONAL_OPTIONS);
                terminal.print(&done_message(
                    &inputs,
                    &existing.web_ui_url(),
                    config_path,
                    backup.as_deref(),
                ));
                return Ok(());
            }
            ReviewDecision::StartOver => {}
            ReviewDecision::Abort => {
                terminal.print("Setup aborted. No configuration was saved.");
                return Err(SetupWizardError::Aborted);
            }
        }
    }
}

fn load_existing(
    terminal: &dyn Terminal,
    config_path: &Path,
) -> Result<ExistingConfig, SetupWizardError> {
    let yaml = match egopulse_core::util::fs::read_optional_to_string_bounded(
        config_path,
        egopulse_core::config::MAX_CONFIG_FILE_BYTES,
    ) {
        Ok(Some(yaml)) => yaml,
        Ok(None) => return Ok(ExistingConfig::default()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            terminal.print(&format!(
                "WARNING: Failed to read existing config as UTF-8: {error}"
            ));
            return if terminal.confirm("Continue with empty defaults?", false)? {
                Ok(ExistingConfig::for_replacement())
            } else {
                Err(SetupWizardError::Aborted)
            };
        }
        Err(error) => {
            return Err(SetupWizardError::Save(format!(
                "failed to read existing config: {error}"
            )));
        }
    };
    match ExistingConfig::parse(&yaml) {
        Ok(existing) => Ok(existing),
        Err(message) => {
            terminal.print(&format!("WARNING: {message}"));
            if terminal.confirm("Continue with empty defaults?", false)? {
                Ok(ExistingConfig::for_replacement())
            } else {
                Err(SetupWizardError::Aborted)
            }
        }
    }
}

fn ask_review(terminal: &dyn Terminal) -> Result<ReviewDecision, SetupWizardError> {
    const CHOICES: [(&str, ReviewDecision); 3] = [
        (
            "Start over (back to Agent Label)",
            ReviewDecision::StartOver,
        ),
        ("Abort (exit without saving)", ReviewDecision::Abort),
        ("Save anyway", ReviewDecision::Save),
    ];

    if terminal.confirm("Save configuration?", true)? {
        return Ok(ReviewDecision::Save);
    }
    let labels = CHOICES.map(|(label, _)| label);
    let index = terminal.select("What would you like to do?", &labels, 0)?;
    Ok(CHOICES[index].1)
}

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

fn ask_inputs(
    terminal: &dyn Terminal,
    existing: &ExistingConfig,
) -> Result<SetupInputs, SetupWizardError> {
    let agent_label = ask_agent_label(terminal, &existing.agent_label)?;
    let (provider, base_url) = ask_provider(terminal, &agent_label, existing)?;
    let model = ask_model(terminal, provider, &existing.model)?;
    let api_key = ask_api_key(terminal, provider, &base_url)?;
    let web_enabled = terminal.confirm(
        &format!(
            "Enable the Web UI?\nYou can access it at {} from your browser.",
            existing.web_ui_url()
        ),
        existing.web_enabled,
    )?;

    Ok(SetupInputs {
        agent_label,
        provider,
        base_url,
        model,
        api_key,
        web_enabled,
        discord_bot_token: ask_bot_token(terminal, "Discord", existing.discord_enabled)?,
        telegram_bot_token: ask_bot_token(terminal, "Telegram", existing.telegram_enabled)?,
    })
}

fn ask_agent_label(terminal: &dyn Terminal, default: &str) -> Result<String, SetupWizardError> {
    let fallback = if default.is_empty() {
        "Default"
    } else {
        default
    };
    ask_text(
        terminal,
        "Name your agent (e.g. Partner, Companion, Assistant):",
        default,
        fallback,
    )
}

/// Returns the chosen preset, or `None` for a custom provider, and its base URL.
fn ask_provider(
    terminal: &dyn Terminal,
    agent_label: &str,
    existing: &ExistingConfig,
) -> Result<(Option<&'static ProviderPreset>, String), SetupWizardError> {
    let mut items: Vec<&str> = PROVIDER_PRESETS.iter().map(|preset| preset.label).collect();
    items.push("Custom");
    let default = if existing.provider_id.is_empty() {
        0
    } else {
        PROVIDER_PRESETS
            .iter()
            .position(|preset| preset.id == existing.provider_id)
            .unwrap_or(PROVIDER_PRESETS.len())
    };

    let label = format!("Choose the LLM provider for {agent_label}:");
    let index = terminal.select(&label, &items, default)?;
    if let Some(preset) = PROVIDER_PRESETS.get(index) {
        let configured = existing.base_url(preset.id);
        let base_url = configured.unwrap_or(preset.default_base_url);
        return Ok((Some(preset), base_url.to_string()));
    }
    let base_url = ask_text(
        terminal,
        "Enter the base_url (e.g. https://api.example.com/v1):",
        existing.base_url(&existing.provider_id).unwrap_or_default(),
        "",
    )?;
    Ok((None, base_url))
}

fn ask_model(
    terminal: &dyn Terminal,
    provider: Option<&ProviderPreset>,
    default: &str,
) -> Result<String, SetupWizardError> {
    let Some(preset) = provider else {
        let label = "Enter the model name (e.g. gpt-4o, claude-3-opus):";
        return ask_text(terminal, label, default, default);
    };

    let mut items = preset.models.to_vec();
    items.push("Custom model...");
    let default_index = preset
        .models
        .iter()
        .position(|model| *model == default)
        .unwrap_or(preset.models.len());
    let index = terminal.select("Choose the model to use:", &items, default_index)?;
    match preset.models.get(index) {
        Some(model) => Ok((*model).to_string()),
        None => ask_text(
            terminal,
            "Enter the model name:",
            default,
            preset.default_model,
        ),
    }
}

fn ask_api_key(
    terminal: &dyn Terminal,
    provider: Option<&'static ProviderPreset>,
    base_url: &str,
) -> Result<String, SetupWizardError> {
    let id = provider_id(provider);
    let label = provider_label(provider);
    let question = format!(
        "Enter the API key for {label} (input is hidden).\n\
         For local endpoints (Ollama/LMStudio), leave it empty and press Enter:"
    );
    let warning =
        format!("WARNING: {label} usually requires an API key. Proceed with an empty key?");
    loop {
        let api_key = ask_secret(terminal, &question)?;
        if !api_key.is_empty()
            || provider_allows_empty_api_key(id, base_url)
            || terminal.confirm(&warning, false)?
        {
            return Ok(api_key);
        }
    }
}

/// Returns `None` when the user does not want the bot.
fn ask_bot_token(
    terminal: &dyn Terminal,
    channel: &str,
    default: bool,
) -> Result<Option<String>, SetupWizardError> {
    if !terminal.confirm(&format!("Configure a {channel} bot?"), default)? {
        return Ok(None);
    }
    let label = format!("Enter the {channel} bot token (input is hidden):");
    ask_secret(terminal, &label).map(Some)
}

/// Asks for trimmed text; a blank answer means `fallback`.
fn ask_text(
    terminal: &dyn Terminal,
    label: &str,
    initial: &str,
    fallback: &str,
) -> Result<String, SetupWizardError> {
    let answer = terminal.text(label, initial)?;
    let answer = answer.trim();
    Ok(if answer.is_empty() { fallback } else { answer }.to_string())
}

fn ask_secret(terminal: &dyn Terminal, label: &str) -> Result<String, SetupWizardError> {
    Ok(terminal.secret(label)?.trim().to_string())
}

// ---------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------

/// Id and label of a provider without a preset.
const CUSTOM_PROVIDER: &str = "custom";

/// One complete set of answers, trimmed.
#[derive(Clone, Debug)]
struct SetupInputs {
    agent_label: String,
    /// `None` for a custom OpenAI-compatible endpoint.
    provider: Option<&'static ProviderPreset>,
    base_url: String,
    model: String,
    api_key: String,
    web_enabled: bool,
    /// `None` when Discord is disabled.
    discord_bot_token: Option<String>,
    /// `None` when Telegram is disabled.
    telegram_bot_token: Option<String>,
}

impl SetupInputs {
    /// Agent id derived from the label: its ASCII alphanumeric runs joined by
    /// hyphens, or `default` when there are none.
    fn agent_id(&self) -> String {
        let words: Vec<&str> = self
            .agent_label
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        if words.is_empty() {
            "default".to_string()
        } else {
            words.join("-").to_ascii_lowercase()
        }
    }

    fn provider_id(&self) -> &'static str {
        provider_id(self.provider)
    }

    fn provider_label(&self) -> &'static str {
        provider_label(self.provider)
    }

    /// Checks that the answers form a usable configuration.
    ///
    /// # Errors
    ///
    /// Returns a message for the user naming the first unusable answer.
    fn validate(&self) -> Result<(), String> {
        let provider = self.provider_id();
        if self.base_url.is_empty() {
            return Err(format!(
                "API base URL is required for provider '{provider}'"
            ));
        }
        if !is_valid_base_url(&self.base_url) {
            return Err(format!("Invalid API base URL: {}", self.base_url));
        }
        if self.model.is_empty() {
            return Err(format!("LLM model is required for provider '{provider}'"));
        }
        if self.api_key.is_empty() && !provider_allows_empty_api_key(provider, &self.base_url) {
            return Err(
                "API key is required for non-local endpoints. Use a local URL (localhost/127.0.0.1) to skip.".into(),
            );
        }
        for (channel, token) in [
            ("Discord", &self.discord_bot_token),
            ("Telegram", &self.telegram_bot_token),
        ] {
            if token.as_deref() == Some("") {
                return Err(format!(
                    "{channel} bot token is required when {channel} is enabled"
                ));
            }
        }
        Ok(())
    }
}

fn provider_id(provider: Option<&'static ProviderPreset>) -> &'static str {
    provider.map_or(CUSTOM_PROVIDER, |preset| preset.id)
}

fn provider_label(provider: Option<&'static ProviderPreset>) -> &'static str {
    provider.map_or(CUSTOM_PROVIDER, |preset| preset.label)
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

const ADDITIONAL_OPTIONS: &str = "
== Additional options ==
The configuration has been saved. The following options were not configured in
this setup, but can be set by editing ~/.egopulse/egopulse.config.yaml:

System:
  - timezone (default: UTC)
  - log_level (default: info)
  - providers.<id>.models.<model>.context_window_tokens / max_output_tokens
  - compaction.enabled / compaction.reserve_tokens / compaction.keep_recent_tokens
  - max_history_messages

Web UI:
  - channels.web.host (default: 127.0.0.1)
  - channels.web.port (default: 10961)
  - channels.web.allowed_origins (default: [])

Channels:
  - Additional providers and agents (add entries under \"providers\" / \"agents\")
  - Discord/Telegram channel access control (see docs/channels.md)
  - Voice channel (channels.voice.*)
  - Per-agent persona (SOUL.md)

Subsystems:
  - sleep_batch (long-term memory processing)
  - pulse (attention activation)
  - db.backup (SQLite backup settings)
  - web_fetch (built-in tool settings)

See docs/config.md for the full reference.

Press Enter to continue.";

fn welcome_message(config_path: &Path) -> String {
    format!(
        "\
== EgoPulse Setup ==
This wizard will create the minimum configuration needed to run an AI agent.

Config file: {}

Non-secret answers remain visible. API keys and bot tokens stay hidden.",
        config_path.display()
    )
}

fn review_message(inputs: &SetupInputs) -> String {
    let enabled = |enabled| if enabled { "enabled" } else { "disabled" };
    let web = if inputs.web_enabled {
        "enabled (an auth token is generated if there is none)"
    } else {
        "disabled"
    };

    format!(
        "
== Review ==
About to save the configuration file with the following values:

  Agent:    {} (id: {})
  Provider: {} ({})
  Model:    {}
  API Key:  {}
  Web:      {web}
  Discord:  {}
  Telegram: {}",
        inputs.agent_label,
        inputs.agent_id(),
        inputs.provider_id(),
        inputs.base_url,
        inputs.model,
        mask_api_key(&inputs.api_key),
        enabled(inputs.discord_bot_token.is_some()),
        enabled(inputs.telegram_bot_token.is_some()),
    )
}

fn done_message(
    inputs: &SetupInputs,
    web_ui_url: &str,
    config_path: &Path,
    backup: Option<&Path>,
) -> String {
    let config_path = config_path.display();
    let mut message = format!("\n== Done ==\nConfiguration saved: {config_path}\n");
    if let Some(backup) = backup {
        message += &format!("Backup: {}\n", backup.display());
    }
    message += &format!(
        "
Next steps:
  - Start chatting now:          egopulse
  - Install as a systemd service: egopulse gateway install
  - Edit configuration:          {config_path}
  - Add more agents:             edit the \"agents\" section in the YAML"
    );
    if inputs.web_enabled {
        message += &format!(
            "

If Web UI is enabled:
  - URL:    {web_ui_url}
  - Token:  see channels.web.auth_token in the YAML
            (a generated one is WEB_AUTH_TOKEN in ~/.egopulse/.env)"
        );
    }
    if inputs.discord_bot_token.is_some() || inputs.telegram_bot_token.is_some() {
        message += "

If Discord or Telegram is enabled:
  - The bot responds to DMs out of the box.
  - To enable server/group responses, add channel/chat IDs to the YAML.
    See docs/channels.md for details.";
    }
    message
}

/// Shows enough of the key to recognize it.
fn mask_api_key(api_key: &str) -> String {
    let chars: Vec<char> = api_key.chars().collect();
    match chars.as_slice() {
        [] => "(empty)".to_string(),
        [a, b, c, _, .., w, x, y, z] => format!("{a}{b}{c}...{w}{x}{y}{z}"),
        _ => "********".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Terminal
// ---------------------------------------------------------------------------

/// Questions and output of the wizard, so tests can script the user.
///
/// Every question returns [`SetupWizardError::Prompt`] when it cannot be read.
trait Terminal {
    fn print(&self, text: &str);

    /// Asks for a line of text, prefilled with `initial`.
    fn text(&self, label: &str, initial: &str) -> Result<String, SetupWizardError>;

    /// Asks for a line of text without echoing it.
    fn secret(&self, label: &str) -> Result<String, SetupWizardError>;

    /// Asks for one of `items` and returns its index.
    fn select(
        &self,
        label: &str,
        items: &[&str],
        default: usize,
    ) -> Result<usize, SetupWizardError>;

    fn confirm(&self, label: &str, default: bool) -> Result<bool, SetupWizardError>;
}

/// The terminal the process runs in.
struct Console;

impl Terminal for Console {
    fn print(&self, text: &str) {
        let _ = writeln!(io::stdout(), "{text}");
    }

    fn text(&self, label: &str, initial: &str) -> Result<String, SetupWizardError> {
        dialoguer::Input::with_theme(&ColorfulTheme::default())
            .with_prompt(label)
            .with_initial_text(initial)
            .allow_empty(true)
            .interact_text()
            .map_err(prompt_error("Input"))
    }

    fn secret(&self, label: &str) -> Result<String, SetupWizardError> {
        dialoguer::Password::with_theme(&ColorfulTheme::default())
            .with_prompt(label)
            .allow_empty_password(true)
            .interact()
            .map_err(prompt_error("Password input"))
    }

    fn select(
        &self,
        label: &str,
        items: &[&str],
        default: usize,
    ) -> Result<usize, SetupWizardError> {
        dialoguer::Select::with_theme(&ColorfulTheme::default())
            .with_prompt(label)
            .items(items)
            .default(default)
            .interact()
            .map_err(prompt_error("Select"))
    }

    /// Reads a line instead of using `dialoguer::Confirm`, which does not show
    /// what is typed.
    fn confirm(&self, label: &str, default: bool) -> Result<bool, SetupWizardError> {
        let hint = if default { "(Y/n)" } else { "(y/N)" };
        loop {
            let answer: String = dialoguer::Input::with_theme(&ColorfulTheme::default())
                .with_prompt(format!("{label} {hint}"))
                .allow_empty(true)
                .interact_text()
                .map_err(prompt_error("Confirm"))?;
            match parse_yes_no(&answer, default) {
                Some(answer) => return Ok(answer),
                None => eprintln!("Please answer yes or no."),
            }
        }
    }
}

fn prompt_error(prompt: &'static str) -> impl FnOnce(dialoguer::Error) -> SetupWizardError {
    move |error| SetupWizardError::Prompt(format!("{prompt} error: {error}"))
}

fn parse_yes_no(answer: &str, default: bool) -> Option<bool> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => Some(default),
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod test_support {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::{ProviderPreset, SetupInputs, SetupWizardError, Terminal};

    /// Valid answers for `provider` with every channel disabled.
    pub(super) fn inputs(agent_label: &str, provider: &str) -> SetupInputs {
        let preset = ProviderPreset::find(provider).expect("known provider");
        SetupInputs {
            agent_label: agent_label.to_string(),
            provider: Some(preset),
            base_url: preset.default_base_url.to_string(),
            model: preset.default_model.to_string(),
            api_key: "sk-test-key".to_string(),
            web_enabled: false,
            discord_bot_token: None,
            telegram_bot_token: None,
        }
    }

    /// An answer to a question, or the default a question offered.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum Answer {
        Text(String),
        Secret(&'static str),
        Select(usize),
        Confirm(bool),
    }

    impl Answer {
        pub(super) fn text(text: &str) -> Self {
            Self::Text(text.to_string())
        }
    }

    /// Terminal whose user gives scripted answers in order.
    ///
    /// Each answer names a part of the question it belongs to, so a changed
    /// order fails the test.
    #[derive(Default)]
    pub(super) struct ScriptedTerminal {
        script: RefCell<VecDeque<(&'static str, Answer)>>,
        asked: RefCell<Vec<(String, Answer)>>,
        output: RefCell<String>,
    }

    impl ScriptedTerminal {
        pub(super) fn new(script: impl IntoIterator<Item = (&'static str, Answer)>) -> Self {
            Self {
                script: RefCell::new(script.into_iter().collect()),
                ..Self::default()
            }
        }

        pub(super) fn output(&self) -> String {
            self.output.borrow().clone()
        }

        /// Default offered by the first question containing `question`.
        pub(super) fn default_of(&self, question: &str) -> Option<Answer> {
            let asked = self.asked.borrow();
            let (_, default) = asked.iter().find(|(label, _)| label.contains(question))?;
            Some(default.clone())
        }

        fn answer(&self, label: &str) -> Answer {
            let next = self.script.borrow_mut().pop_front();
            let (question, answer) = next.unwrap_or_else(|| panic!("unexpected question: {label}"));
            assert!(
                label.contains(question),
                "expected '{question}', asked '{label}'"
            );
            answer
        }

        fn ask(&self, label: &str, default: Answer) -> Answer {
            self.asked.borrow_mut().push((label.to_string(), default));
            self.answer(label)
        }
    }

    impl Terminal for ScriptedTerminal {
        fn print(&self, text: &str) {
            let mut output = self.output.borrow_mut();
            output.push_str(text);
            output.push('\n');
        }

        fn text(&self, label: &str, initial: &str) -> Result<String, SetupWizardError> {
            match self.ask(label, Answer::text(initial)) {
                Answer::Text(text) => Ok(text),
                other => panic!("'{label}' takes text, not {other:?}"),
            }
        }

        fn secret(&self, label: &str) -> Result<String, SetupWizardError> {
            match self.answer(label) {
                Answer::Secret(secret) => Ok(secret.to_string()),
                other => panic!("'{label}' takes a secret, not {other:?}"),
            }
        }

        fn select(
            &self,
            label: &str,
            items: &[&str],
            default: usize,
        ) -> Result<usize, SetupWizardError> {
            match self.ask(label, Answer::Select(default)) {
                Answer::Select(index) if index < items.len() => Ok(index),
                other => panic!("'{label}' takes an index into {items:?}, not {other:?}"),
            }
        }

        fn confirm(&self, label: &str, default: bool) -> Result<bool, SetupWizardError> {
            match self.ask(label, Answer::Confirm(default)) {
                Answer::Confirm(answer) => Ok(answer),
                other => panic!("'{label}' takes yes or no, not {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use egopulse_core::config::Config;
    use egopulse_core::test_support::EnvVarGuard;
    use tempfile::TempDir;

    use super::test_support::Answer::{self, Confirm, Secret, Select};
    use super::test_support::{ScriptedTerminal, inputs};
    use super::*;

    type Script = Vec<(&'static str, Answer)>;

    fn preset_index(id: &str) -> usize {
        let index = PROVIDER_PRESETS.iter().position(|preset| preset.id == id);
        index.expect("known provider")
    }

    /// Answers every question up to the review, with the agent name `name`.
    fn answers(name: &str) -> Script {
        vec![
            ("Name your agent", Answer::text(name)),
            ("LLM provider", Select(preset_index("ollama"))),
            ("Choose the model", Select(0)),
            ("API key", Secret("")),
            ("Web UI", Confirm(true)),
            ("Discord", Confirm(false)),
            ("Telegram", Confirm(false)),
        ]
    }

    /// Runs the wizard with a temporary home directory, optionally holding a
    /// config already.
    fn run(
        script: impl IntoIterator<Item = Script>,
        yaml: Option<&str>,
    ) -> (TempDir, ScriptedTerminal, Result<(), SetupWizardError>) {
        let home = tempfile::tempdir().expect("tempdir");
        let _env = EnvVarGuard::set("HOME", home.path());
        if let Some(yaml) = yaml {
            fs::write(config_path(&home), yaml).expect("write config");
        }
        let terminal = ScriptedTerminal::new(script.into_iter().flatten());
        let outcome = run_wizard(&terminal, &config_path(&home));
        (home, terminal, outcome)
    }

    fn config_path(home: &TempDir) -> std::path::PathBuf {
        home.path().join("egopulse.config.yaml")
    }

    fn saved_config(home: &TempDir) -> Config {
        Config::load(Some(&config_path(home))).expect("saved config loads")
    }

    #[test]
    fn confirmed_answers_are_saved() {
        let save = vec![("Save configuration", Confirm(true))];

        let (home, terminal, outcome) = run([answers("Partner"), save], None);

        outcome.expect("wizard succeeds");
        assert_eq!(saved_config(&home).default_agent.as_str(), "partner");
        assert!(terminal.output().contains("Configuration saved"));
    }

    #[test]
    fn declined_review_offers_start_over_and_save_anyway() {
        let start_over = vec![
            ("Save configuration", Confirm(false)),
            ("What would you like", Select(0)),
        ];
        let save_anyway = vec![
            ("Save configuration", Confirm(false)),
            ("What would you like", Select(2)),
        ];

        let (home, _, outcome) = run(
            [answers("First"), start_over, answers("Second"), save_anyway],
            None,
        );

        outcome.expect("wizard succeeds");
        assert_eq!(saved_config(&home).default_agent.as_str(), "second");
    }

    #[test]
    fn aborted_review_saves_nothing() {
        let abort = vec![
            ("Save configuration", Confirm(false)),
            ("What would you like", Select(1)),
        ];

        let (home, _, outcome) = run([answers("Partner"), abort], None);

        assert!(matches!(outcome, Err(SetupWizardError::Aborted)));
        assert!(!config_path(&home).exists());
    }

    #[test]
    fn invalid_answers_are_asked_again() {
        let mut invalid = answers("Partner");
        invalid.pop();
        invalid.push(("Telegram", Confirm(true)));
        invalid.push(("Telegram bot token", Secret(" ")));
        let save = vec![("Save configuration", Confirm(true))];

        let (_home, terminal, outcome) = run([invalid, answers("Partner"), save], None);

        outcome.expect("wizard succeeds");
        assert!(terminal.output().contains("Invalid input: Telegram"));
    }

    #[test]
    fn custom_model_name_is_accepted_for_a_preset() {
        let preset = &PROVIDER_PRESETS[preset_index("ollama")];
        let mut script = answers("Partner");
        script[2].1 = Select(preset.models.len());
        script.insert(3, ("Enter the model name", Answer::text(" next ")));
        script.push(("Save configuration", Confirm(true)));

        let (home, _, outcome) = run([script], None);

        outcome.expect("wizard succeeds");
        assert_eq!(saved_config(&home).default_model.as_deref(), Some("next"));
    }

    #[test]
    fn previous_config_provides_the_defaults() {
        let yaml = "
default_provider: ollama
default_agent: partner
providers:
  ollama:
    base_url: http://localhost:9999/v1
    default_model: llama3.2
agents:
  partner:
    label: Partner
channels:
  web:
    enabled: false
";
        let save = vec![("Save configuration", Confirm(true))];

        let (home, terminal, outcome) = run([answers(""), save], Some(yaml));

        outcome.expect("wizard succeeds");
        let config = saved_config(&home);
        assert_eq!(
            config.providers[&config.default_provider].base_url,
            "http://localhost:9999/v1"
        );
        for (question, default) in [
            ("Name your agent", Answer::text("Partner")),
            ("LLM provider for Partner", Select(preset_index("ollama"))),
            ("Choose the model", Select(0)),
            ("Web UI", Confirm(false)),
        ] {
            assert_eq!(terminal.default_of(question), Some(default), "{question}");
        }
    }

    #[test]
    fn broken_config_is_only_replaced_with_consent() {
        const BROKEN: &str = "default_provider: [unclosed";
        let decline = vec![("Continue with empty defaults", Confirm(false))];
        let accept = vec![("Continue with empty defaults", Confirm(true))];
        let save = vec![("Save configuration", Confirm(true))];

        let (declined_home, terminal, declined) = run([decline], Some(BROKEN));
        let (accepted_home, _, accepted) = run([accept, answers("Partner"), save], Some(BROKEN));

        assert!(matches!(declined, Err(SetupWizardError::Aborted)));
        assert!(terminal.output().contains("WARNING"));
        let untouched = fs::read_to_string(config_path(&declined_home)).expect("read config");
        assert_eq!(untouched, BROKEN);
        accepted.expect("wizard succeeds");
        saved_config(&accepted_home);
    }

    #[test]
    fn non_utf8_config_prompts_before_replacement() {
        // Arrange: write invalid UTF-8 bytes to the config file.
        let declined_home = tempfile::tempdir().expect("tempdir");
        let declined_path = config_path(&declined_home);
        fs::create_dir_all(declined_path.parent().expect("parent")).expect("mkdir");
        fs::write(&declined_path, [0xff, 0xfe, 0xfd]).expect("write invalid utf8");
        let decline_terminal =
            ScriptedTerminal::new(vec![("Continue with empty defaults", Confirm(false))]);

        let accepted_home = tempfile::tempdir().expect("tempdir");
        let accepted_path = config_path(&accepted_home);
        fs::create_dir_all(accepted_path.parent().expect("parent")).expect("mkdir");
        fs::write(&accepted_path, [0xff, 0xfe, 0xfd]).expect("write invalid utf8");
        let accept_terminal = ScriptedTerminal::new(
            [
                vec![("Continue with empty defaults", Confirm(true))],
                answers("Partner"),
                vec![("Save configuration", Confirm(true))],
            ]
            .into_iter()
            .flatten(),
        );

        // Act
        let declined = {
            let _env = EnvVarGuard::set("HOME", declined_home.path());
            run_wizard(&decline_terminal, &declined_path)
        };
        let accepted = {
            let _env = EnvVarGuard::set("HOME", accepted_home.path());
            run_wizard(&accept_terminal, &accepted_path)
        };

        // Assert
        assert!(matches!(declined, Err(SetupWizardError::Aborted)));
        assert!(decline_terminal.output().contains("WARNING"));
        assert_eq!(fs::read(&declined_path).expect("read"), [0xff, 0xfe, 0xfd]);
        accepted.expect("wizard succeeds after consent");
        saved_config(&accepted_home);
    }

    #[test]
    fn agent_id_is_a_slug_of_the_label() {
        for (label, expected) in [
            ("Lyre", "lyre"),
            ("  Multi   Space  2", "multi-space-2"),
            ("日本語Agent", "agent"),
            ("!!!", "default"),
            ("", "default"),
        ] {
            let inputs = inputs(label, "openai");

            assert_eq!(inputs.agent_id(), expected, "{label:?}");
        }
    }

    #[test]
    fn unusable_answers_are_named() {
        type Change = fn(&mut SetupInputs);
        let cases: [(Change, &str); 6] = [
            (|it| it.base_url.clear(), "API base URL is required"),
            (|it| it.base_url = "nonsense".into(), "Invalid API base URL"),
            (|it| it.model.clear(), "LLM model is required"),
            (|it| it.api_key.clear(), "API key is required"),
            (
                |it| it.discord_bot_token = Some(String::new()),
                "Discord bot token is required",
            ),
            (
                |it| it.telegram_bot_token = Some(String::new()),
                "Telegram bot token is required",
            ),
        ];

        for (change, expected) in cases {
            let mut inputs = inputs("Partner", "openai");
            change(&mut inputs);

            let message = inputs.validate().expect_err(expected);

            assert!(message.starts_with(expected), "{message}");
        }
    }

    #[test]
    fn local_provider_needs_no_api_key() {
        let mut inputs = inputs("Partner", "ollama");
        inputs.api_key.clear();

        assert_eq!(inputs.validate(), Ok(()));
    }

    #[test]
    fn api_key_is_masked_in_the_review() {
        for (key, expected) in [
            ("", "(empty)"),
            ("sk-1234", "********"),
            ("sk-12345", "sk-...2345"),
        ] {
            assert_eq!(mask_api_key(key), expected);
        }
    }

    #[test]
    fn done_message_only_covers_what_was_set_up() {
        let mut inputs = inputs("Partner", "openai");
        let url = "http://127.0.0.1:8080";
        let path = Path::new("/config.yaml");
        let minimal = done_message(&inputs, url, path, None);
        inputs.web_enabled = true;
        inputs.telegram_bot_token = Some("token".to_string());
        let full = done_message(&inputs, url, path, Some(Path::new("/backup.yaml")));

        for section in ["Backup: /backup.yaml", url, "docs/channels.md"] {
            assert!(!minimal.contains(section), "{minimal}");
            assert!(full.contains(section), "{full}");
        }
    }

    #[test]
    fn blank_confirmation_takes_the_default() {
        for (answer, default, expected) in [
            ("", true, Some(true)),
            (" ", false, Some(false)),
            ("Y", false, Some(true)),
            ("no", true, Some(false)),
            ("maybe", true, None),
        ] {
            assert_eq!(parse_yes_no(answer, default), expected, "{answer:?}");
        }
    }
}
