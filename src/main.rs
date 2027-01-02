//! EgoPulse command-line entry point.

mod app;
mod ask;
mod gateway;
mod setup;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Days, NaiveDate, NaiveTime, ParseError, TimeZone, Utc};
use chrono_tz::Tz;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};
use egopulse_core::config::Config;
use egopulse_core::error::{ClassifiedError, ConfigError, EgoPulseError};
use egopulse_core::observability::init_logging;
use egopulse_runtime::local_api;
use egopulse_runtime::sleep::{self, SleepBatchError};
use egopulse_storage::storage::SleepRunTrigger;
use thiserror::Error;

use crate::app::AppState;
use crate::ask::{AskError, SessionTarget, run_ask};
use crate::gateway::{GatewayAction, GatewayError};

/// How long a finished command waits for blocking calls that cannot be aborted,
/// such as a secret command still running for a config reload. It is part of the
/// service's stop budget.
const BLOCKING_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    install_crypto_provider();
    let cli = Cli::parse_or_exit();
    let runtime = tokio::runtime::Runtime::new().expect("start the Tokio runtime");
    if let Err(error) = runtime.block_on(run(cli)) {
        eprintln!("{}", error.report());
        // Returning instead would make the Tokio runtime wait for blocking tasks.
        std::process::exit(error.exit_code());
    }
    runtime.shutdown_timeout(BLOCKING_DRAIN_TIMEOUT);
}

/// Selects aws-lc-rs as the process-level rustls crypto provider.
///
/// The dependency graph enables more than one rustls provider (aws-lc-rs
/// and ring), so rustls cannot determine a process default on its own and
/// client configuration built without an explicit provider panics.
/// Installing a default here, before any TLS client is constructed, keeps
/// that selection explicit. A provider installed earlier (for example by a
/// test harness) takes precedence, so an already-set default is left in
/// place.
fn install_crypto_provider() {
    let _ = rustls::crypto::CryptoProvider::install_default(
        rustls::crypto::aws_lc_rs::default_provider(),
    );
}

async fn run(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        None if cli.print => {
            let session = SessionTarget::from_args(cli.session, cli.continue_);
            run_ask(cli.prompt, session).await
        }
        None => open_tui(cli.session.as_deref()).await,
        Some(Command::Run) => run_foreground().await,
        Some(Command::Setup) => Ok(setup::run_setup_wizard()?),
        Some(Command::Gateway { action }) => Ok(gateway::run_gateway(action).await?),
        Some(Command::Update) => Ok(gateway::run_update().await?),
        Some(Command::Sleep { agent }) => run_sleep_batch(agent.as_deref()).await,
        Some(Command::Events {
            action: EventsAction::Extract { agent, from, to },
        }) => extract_events(agent.as_deref(), from.as_deref(), to.as_deref()).await,
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

#[derive(Debug, Parser)]
#[command(
    name = "egopulse",
    version,
    about = "EgoPulse persistent agent core",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    /// Run a non-interactive prompt and print only the response.
    #[arg(short = 'p', long = "print")]
    print: bool,
    /// Prompt text. When omitted, read it from piped stdin.
    #[arg(requires = "print", value_name = "PROMPT")]
    prompt: Option<String>,
    /// Persistent session to continue.
    #[arg(long, value_name = "SESSION", conflicts_with = "continue_")]
    session: Option<String>,
    /// Continue the most recently updated session.
    #[arg(long = "continue", requires = "print", conflicts_with = "session")]
    continue_: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run all enabled channel adapters in the foreground.
    Run,
    /// Interactive setup wizard to create egopulse.config.yaml.
    Setup,
    /// Manage the systemd user service.
    Gateway {
        #[command(subcommand)]
        action: Option<GatewayAction>,
    },
    /// Update the installed binary to the latest release.
    Update,
    /// Run a manual sleep batch for long-term memory processing.
    Sleep {
        /// Agent to run the sleep batch for (defaults to config's default_agent).
        #[arg(long)]
        agent: Option<String>,
    },
    /// Event extraction operations.
    Events {
        #[command(subcommand)]
        action: EventsAction,
    },
}

#[derive(Debug, Subcommand)]
enum EventsAction {
    /// Extract episode events from past sessions.
    Extract {
        /// Agent ID (defaults to config's default_agent).
        #[arg(long)]
        agent: Option<String>,
        /// Start date (RFC3339 or YYYY-MM-DD).
        #[arg(long)]
        from: Option<String>,
        /// End date (RFC3339 or YYYY-MM-DD).
        #[arg(long)]
        to: Option<String>,
    },
}

impl Cli {
    fn parse_or_exit() -> Self {
        let cli = Self::parse();
        cli.reject_options_with_subcommand()
            .unwrap_or_else(|error| error.exit());
        cli
    }

    /// Checked by hand because clap's `args_conflicts_with_subcommands` would
    /// parse the `run` in `egopulse -p run` as a prompt.
    fn reject_options_with_subcommand(&self) -> Result<(), clap::Error> {
        let message = match self.command {
            Some(_) if self.print => "-p/--print cannot be used with a subcommand",
            Some(_) if self.session.is_some() => {
                "--session can only be used with the interactive TUI or --print"
            }
            _ => return Ok(()),
        };
        Err(Self::command().error(ErrorKind::ArgumentConflict, message))
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn run_foreground() -> Result<(), CliError> {
    let (config, path) = load_config(Config::load_allow_missing_api_key)?;
    AppState::build(config, path).await?.serve().await?;
    Ok(())
}

async fn open_tui(session: Option<&str>) -> Result<(), CliError> {
    let config_path = match Config::resolve_config_path() {
        Err(ConfigError::AutoConfigNotFound { .. }) => {
            eprintln!("No configuration found. Run 'egopulse setup' to create one.");
            return Ok(());
        }
        resolved => resolved.map_err(EgoPulseError::from)?,
    };
    let socket_path =
        local_api::resolve_socket_path(config_path.as_deref()).map_err(EgoPulseError::from)?;
    egopulse_channels::run_tui(socket_path, session).await?;
    Ok(())
}

async fn run_sleep_batch(agent: Option<&str>) -> Result<(), CliError> {
    let (config, path) = load_config(Config::load)?;
    let state = AppState::build_for_sleep(config, path)?;
    sleep::run_sleep_batch(&state.turn, agent, SleepRunTrigger::Manual).await?;
    Ok(())
}

async fn extract_events(
    agent: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(), CliError> {
    let (config, path) = load_config(Config::load)?;
    let timezone = config.timezone.parse().unwrap_or(Tz::UTC);
    let from = from
        .map(|input| DateBound::From.to_utc(input, timezone))
        .transpose()?;
    let to = to
        .map(|input| DateBound::To.to_utc(input, timezone))
        .transpose()?;

    let state = AppState::build_for_sleep(config, path)?;
    sleep::run_events_extract(&state.turn, agent, from.as_deref(), to.as_deref()).await?;
    Ok(())
}

/// Loads the default config file with `load` and starts logging at its level.
fn load_config(
    load: fn(Option<&Path>) -> Result<Config, ConfigError>,
) -> Result<(Config, Option<PathBuf>), EgoPulseError> {
    let path = Config::resolve_config_path()?;
    let config = load(path.as_deref())?;
    init_logging(config.log_level())?;
    Ok((config, path))
}

// ---------------------------------------------------------------------------
// Date arguments
// ---------------------------------------------------------------------------

/// Which end of a half-open time range a date argument gives.
#[derive(Clone, Copy, Debug)]
enum DateBound {
    From,
    To,
}

impl DateBound {
    fn flag(self) -> &'static str {
        match self {
            Self::From => "--from",
            Self::To => "--to",
        }
    }

    /// Normalizes `input` to UTC RFC3339.
    ///
    /// A bare `YYYY-MM-DD` is a whole day in `timezone`: `--from` starts at its
    /// midnight and `--to` ends at the next one, so the day is included.
    fn to_utc(self, input: &str, timezone: Tz) -> Result<String, CliArgumentError> {
        let instant = if is_date_only(input) {
            let day = NaiveDate::parse_from_str(input, "%Y-%m-%d").map_err(|source| {
                CliArgumentError::InvalidDate {
                    flag: self.flag(),
                    input: input.to_string(),
                    source,
                }
            })?;
            let day = match self {
                Self::From => day,
                Self::To => day + Days::new(1),
            };
            timezone
                .from_local_datetime(&day.and_time(NaiveTime::MIN))
                .single()
                .ok_or_else(|| CliArgumentError::AmbiguousLocalTime {
                    flag: self.flag(),
                    input: input.to_string(),
                    timezone,
                })?
                .with_timezone(&Utc)
        } else {
            DateTime::parse_from_rfc3339(input)
                .map_err(|source| CliArgumentError::InvalidDateTime {
                    flag: self.flag(),
                    input: input.to_string(),
                    source,
                })?
                .with_timezone(&Utc)
        };
        Ok(instant.format("%Y-%m-%dT%H:%M:%SZ").to_string())
    }
}

/// Whether `input` has the shape of `YYYY-MM-DD`, valid or not.
fn is_date_only(input: &str) -> bool {
    matches!(input.as_bytes(), [_, _, _, _, b'-', _, _, b'-', _, _])
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
enum CliError {
    #[error(transparent)]
    Ask(#[from] AskError),
    #[error(transparent)]
    Runtime(#[from] EgoPulseError),
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error(transparent)]
    Argument(#[from] CliArgumentError),
    #[error(transparent)]
    Sleep(#[from] SleepBatchError),
    #[error("cli_io_failed: failed to {operation}: {source}")]
    Io {
        operation: &'static str,
        source: io::Error,
    },
}

#[derive(Debug, Error)]
enum CliArgumentError {
    #[error("invalid {flag} date '{input}': {source}")]
    InvalidDate {
        flag: &'static str,
        input: String,
        source: ParseError,
    },
    #[error("invalid {flag} datetime '{input}': {source}")]
    InvalidDateTime {
        flag: &'static str,
        input: String,
        source: ParseError,
    },
    #[error(
        "ambiguous or non-existent local time for {flag} date '{input}' in timezone {timezone}"
    )]
    AmbiguousLocalTime {
        flag: &'static str,
        input: String,
        timezone: Tz,
    },
}

impl CliError {
    fn report(&self) -> String {
        match self {
            Self::Sleep(SleepBatchError::AlreadyRunning { agent_id }) => {
                format!("sleep batch already running for agent '{agent_id}'")
            }
            error => format!("error: {error}"),
        }
    }

    fn exit_code(&self) -> i32 {
        match self {
            Self::Ask(AskError::NoPrompt) => 2,
            _ => 1,
        }
    }
}

impl ClassifiedError for CliError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Ask(error) => error.error_code(),
            Self::Runtime(error) => error.error_code(),
            Self::Gateway(error) => error.error_code(),
            Self::Argument(error) => error.error_code(),
            Self::Sleep(error) => error.error_code(),
            Self::Io { .. } => "cli_io_failed",
        }
    }
}

impl ClassifiedError for CliArgumentError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidDate { .. } => "cli_invalid_date",
            Self::InvalidDateTime { .. } => "cli_invalid_datetime",
            Self::AmbiguousLocalTime { .. } => "cli_ambiguous_local_time",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> Result<Cli, clap::Error> {
        let cli = Cli::try_parse_from(args.split_whitespace())?;
        cli.reject_options_with_subcommand()?;
        Ok(cli)
    }

    #[test]
    fn crypto_provider_installation_enables_a_client_config() {
        // Arrange: the process-level default is what a client config built
        // without an explicit provider resolves, exactly as TLS backends in
        // the dependency graph do.

        // Act.
        install_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .expect("process-level crypto provider installed");
        let _config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("supported protocol versions")
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();

        // Assert: the installed provider offers cipher suites and the config
        // built from it is usable.
        assert!(!provider.cipher_suites.is_empty());
    }

    #[test]
    fn clap_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn invalid_option_combinations_are_rejected() {
        for args in [
            "egopulse hello",
            "egopulse --continue",
            "egopulse -p --session a --continue",
            "egopulse -p run",
            "egopulse --session local run",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }

    #[test]
    fn options_select_the_session_target() {
        for (args, expected) in [
            ("egopulse -p hi", SessionTarget::OneShot),
            ("egopulse -p hi --continue", SessionTarget::Latest),
            (
                "egopulse -p hi --session local",
                SessionTarget::Named("local".into()),
            ),
        ] {
            let cli = parse(args).expect(args);

            let target = SessionTarget::from_args(cli.session, cli.continue_);

            assert_eq!(cli.prompt.as_deref(), Some("hi"));
            assert_eq!(target, expected);
        }
    }

    #[test]
    fn date_bounds_cover_whole_local_days() {
        use DateBound::{From, To};
        use chrono_tz::Asia::Tokyo;

        for (bound, input, timezone, expected) in [
            (From, "2025-01-15", Tz::UTC, "2025-01-15T00:00:00Z"),
            (From, "2025-01-15", Tokyo, "2025-01-14T15:00:00Z"),
            (To, "2025-01-15", Tokyo, "2025-01-15T15:00:00Z"),
            (To, "2025-12-31", Tz::UTC, "2026-01-01T00:00:00Z"),
            (To, "2025-06-01T23:59:59Z", Tokyo, "2025-06-01T23:59:59Z"),
            (
                From,
                "2025-01-15T10:00:00+09:00",
                Tz::UTC,
                "2025-01-15T01:00:00Z",
            ),
        ] {
            assert_eq!(bound.to_utc(input, timezone).expect(input), expected);
        }
    }

    #[test]
    fn unusable_dates_are_classified() {
        for (input, timezone, expected) in [
            ("2025-13-01", Tz::UTC, "cli_invalid_date"),
            ("yesterday", Tz::UTC, "cli_invalid_datetime"),
            // Midnight is skipped when daylight saving starts.
            (
                "2024-09-08",
                Tz::America__Santiago,
                "cli_ambiguous_local_time",
            ),
        ] {
            let error = DateBound::From.to_utc(input, timezone).expect_err(input);

            assert_eq!(error.error_code(), expected);
        }
    }
}
