//! `egopulse gateway` and `egopulse update`: the systemd user service that runs
//! EgoPulse, and self-update.

mod update;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use clap::Subcommand;
use egopulse_core::config::Config;
use egopulse_core::error::{ClassifiedError, ConfigError};
use reqwest::StatusCode;
use serde_json::{Value, json};

pub(crate) use self::update::run_update;

const SERVICE_NAME: &str = "egopulse.service";

/// How long systemd waits before it starts a service that exited again.
const RESTART_DELAY: Duration = Duration::from_secs(10);

/// How long systemd lets the service stop before killing it, which would orphan
/// its speech and MCP processes. It exceeds the worst case of about 57s: turns
/// 30s, tasks 15s, speech 1s, MCP 6s, and blocking calls 5s.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Subcommand)]
pub(crate) enum GatewayAction {
    /// Install and enable the systemd service
    Install,
    /// Start the installed systemd service
    Start,
    /// Stop the installed systemd service
    Stop,
    /// Disable and remove the systemd service
    Uninstall,
    /// Show systemd service status with live runtime info
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Restart the systemd service
    Restart,
}

const GATEWAY_HELP: &str = "\
Gateway service management

USAGE:
    egopulse gateway <ACTION>

ACTIONS:
    install      Install and enable the systemd service
    start        Start the installed systemd service
    stop         Stop the installed systemd service
    uninstall    Disable and remove the systemd service
    status       Show systemd service status
    restart      Restart the systemd service
";

/// Runs one action on the EgoPulse systemd service, or prints help without one.
///
/// # Errors
///
/// Returns an error when systemd operations or configuration resolution fail.
pub(crate) async fn run_gateway(action: Option<GatewayAction>) -> Result<(), GatewayError> {
    let Some(action) = action else {
        println!("{GATEWAY_HELP}");
        return Ok(());
    };

    let service = UserService::connect()?;
    match action {
        GatewayAction::Install => install(&service)?,
        GatewayAction::Start => {
            service.start()?;
            println!("egopulse service started");
        }
        GatewayAction::Stop => {
            service.stop()?;
            println!("egopulse service stopped");
        }
        GatewayAction::Uninstall => uninstall(&service)?,
        GatewayAction::Status { json } => show_status(&service, json).await?,
        GatewayAction::Restart => {
            service.restart()?;
            println!("egopulse service restarted");
        }
    }
    Ok(())
}

fn install(service: &UserService) -> Result<(), GatewayError> {
    let exe = current_exe()?;
    let config_path = Config::resolve_config_path()?.ok_or(GatewayError::SetupRequired)?;
    let unit = render_unit(
        &exe,
        parent_dir(&config_path, "config file")?,
        &service_env(home_dir()?, std::env::var_os("PATH").as_deref()),
    )?;

    let unit_path = unit_path()?;
    let unit_dir = parent_dir(&unit_path, "unit file")?;
    let updating = unit_path.exists();
    fs::create_dir_all(unit_dir).map_err(io_error("create unit directory", unit_dir))?;
    fs::write(&unit_path, unit).map_err(io_error("write unit file", &unit_path))?;
    service.reload_units()?;

    let outcome = if updating {
        service.restart()?;
        "Updated and restarted"
    } else {
        service.enable_now()?;
        "Installed and started"
    };
    println!("{outcome} egopulse service: {}", unit_path.display());
    Ok(())
}

fn uninstall(service: &UserService) -> Result<(), GatewayError> {
    service.disable_now();

    let unit_path = unit_path()?;
    if unit_path.exists() {
        fs::remove_file(&unit_path).map_err(io_error("remove unit file", &unit_path))?;
    }
    service.reload_units()?;

    println!("Uninstalled egopulse service");
    Ok(())
}

async fn show_status(service: &UserService, json: bool) -> Result<(), GatewayError> {
    let state = service.active_state()?;
    let active = state == "active";
    let live = if active {
        LiveStatus::fetch().await
    } else {
        None
    };

    match live {
        Some(live) if json => println!("{:#}", live.to_json()),
        Some(live) => print!("{live}"),
        None if json => println!(
            "{:#}",
            json!({
                "ok": false,
                "service": state,
                "recent_logs": service.recent_logs(),
            })
        ),
        None => {
            print!("{}", service.systemctl_status()?);
            if !active && let Some(logs) = service.recent_logs() {
                println!("\nLast error:\n{logs}");
            }
        }
    }
    Ok(())
}

// An observation shorter than one poll, or longer than the timeout, could never
// be made.
const _: () = {
    assert!(
        UserService::START_POLL_INTERVAL.as_millis() <= UserService::START_OBSERVATION.as_millis()
    );
    assert!(UserService::START_OBSERVATION.as_millis() <= UserService::START_TIMEOUT.as_millis());
};

// ---------------------------------------------------------------------------
// systemd user service
// ---------------------------------------------------------------------------

/// The EgoPulse service in the invoking user's systemd instance.
struct UserService {
    /// Runtime directory to reach the user session through. `None` uses the
    /// inherited environment as is.
    runtime_dir: Option<String>,
}

impl UserService {
    /// How long the service must stay active to count as started.
    const START_OBSERVATION: Duration = Duration::from_secs(2);
    /// A longer wait would judge the next attempt of a service that crashed.
    const START_TIMEOUT: Duration = RESTART_DELAY;
    const START_POLL_INTERVAL: Duration = Duration::from_millis(500);

    /// Reaches the user's systemd instance, enabling lingering when the user has
    /// no session yet.
    fn connect() -> Result<Self, GatewayError> {
        let inherited = Self { runtime_dir: None };
        if inherited
            .systemctl(&["status"])
            .is_ok_and(|output| output.status.success())
        {
            return Ok(inherited);
        }

        let service = if std::env::var_os("XDG_RUNTIME_DIR").is_some() {
            inherited
        } else {
            let uid = current_uid()?;
            let runtime_dir = format!("/run/user/{uid}");
            if !Path::new(&runtime_dir).exists() {
                enable_linger(uid)?;
            }
            Self {
                runtime_dir: Some(runtime_dir),
            }
        };
        service.ensure_available()?;
        Ok(service)
    }

    fn from_current_environment() -> Self {
        Self {
            runtime_dir: std::env::var("XDG_RUNTIME_DIR").ok(),
        }
    }

    fn start(&self) -> Result<(), GatewayError> {
        self.run(&["start", SERVICE_NAME], "start service")?;
        self.wait_until_started()
    }

    fn stop(&self) -> Result<(), GatewayError> {
        self.run(&["stop", SERVICE_NAME], "stop service")
    }

    fn restart(&self) -> Result<(), GatewayError> {
        self.run(&["restart", SERVICE_NAME], "restart service")?;
        self.wait_until_started()
    }

    fn enable_now(&self) -> Result<(), GatewayError> {
        self.run(&["enable", "--now", SERVICE_NAME], "enable service")?;
        self.wait_until_started()
    }

    /// Best effort: a service that is already gone needs no disabling.
    fn disable_now(&self) {
        let _ = self.systemctl(&["disable", "--now", SERVICE_NAME]);
    }

    fn reload_units(&self) -> Result<(), GatewayError> {
        self.run(&["daemon-reload"], "daemon-reload")
    }

    fn active_state(&self) -> Result<String, GatewayError> {
        let output = self.systemctl(&["is-active", SERVICE_NAME])?;
        Ok(trimmed(&output.stdout))
    }

    fn systemctl_status(&self) -> Result<String, GatewayError> {
        let output = self.systemctl(&["status", SERVICE_NAME, "--no-pager"])?;
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    fn recent_logs(&self) -> Option<String> {
        let args = ["-u", SERVICE_NAME, "--no-pager", "-n", "10"];
        let output = self.command("journalctl", &args).output().ok()?;
        Some(trimmed(&output.stdout)).filter(|logs| !logs.is_empty())
    }

    /// `systemctl start` returns once the process is spawned, so a service that
    /// dies during startup is only seen by watching it.
    fn wait_until_started(&self) -> Result<(), GatewayError> {
        let begun = Instant::now();
        loop {
            std::thread::sleep(Self::START_POLL_INTERVAL);
            let state = self.active_state()?;
            let waited = begun.elapsed();
            if state == "active" && waited >= Self::START_OBSERVATION {
                return Ok(());
            }
            if state == "failed" || waited >= Self::START_TIMEOUT {
                return Err(GatewayError::ServiceStartFailed {
                    logs: self.recent_logs(),
                });
            }
        }
    }

    fn ensure_available(&self) -> Result<(), GatewayError> {
        let found = output_of(Command::new("which").arg("systemctl"), "which")?;
        if !found.status.success() {
            return Err(GatewayError::CommandNotFound {
                command: "systemctl".to_string(),
            });
        }

        let output = self.systemctl(&["status"])?;
        if output.status.success() {
            return Ok(());
        }
        let detail = format!("{} {}", trimmed(&output.stderr), trimmed(&output.stdout));
        let detail = detail.trim().to_string();
        if detail.to_lowercase().contains("not found") {
            return Err(GatewayError::SystemdNotInstalled);
        }
        Err(GatewayError::SystemdUnavailable { detail })
    }

    fn run(&self, args: &[&str], action: &str) -> Result<(), GatewayError> {
        let output = self.systemctl(args)?;
        if output.status.success() {
            return Ok(());
        }
        Err(GatewayError::ServiceCommandFailed {
            action: action.to_string(),
            stderr: trimmed(&output.stderr),
            stdout: trimmed(&output.stdout),
        })
    }

    fn systemctl(&self, args: &[&str]) -> Result<Output, GatewayError> {
        output_of(&mut self.command("systemctl", args), "systemctl --user")
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.arg("--user").args(args);
        if let Some(runtime_dir) = &self.runtime_dir {
            command.env("XDG_RUNTIME_DIR", runtime_dir).env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={runtime_dir}/bus"),
            );
        }
        command
    }
}

fn current_uid() -> Result<u32, GatewayError> {
    let output = output_of(Command::new("id").arg("-u"), "id -u")?;
    if !output.status.success() {
        return Err(GatewayError::UidResolveFailed {
            stderr: trimmed(&output.stderr),
        });
    }
    trimmed(&output.stdout)
        .parse()
        .map_err(|source| GatewayError::UidParseFailed { source })
}

/// Lets the user's systemd instance, and so the service, run without a login.
fn enable_linger(uid: u32) -> Result<(), GatewayError> {
    const COMMAND: &str = "loginctl enable-linger";

    let mut command = Command::new("loginctl");
    command.arg("enable-linger").arg(uid.to_string());
    let output = output_of(&mut command, COMMAND)?;
    if !output.status.success() {
        return Err(GatewayError::CommandFailed {
            command: COMMAND,
            stderr: trimmed(&output.stderr),
        });
    }
    println!("Enabled lingering for uid {uid}");
    Ok(())
}

fn output_of(command: &mut Command, name: &'static str) -> Result<Output, GatewayError> {
    command
        .output()
        .map_err(|source| GatewayError::CommandSpawnFailed {
            command: name,
            source,
        })
}

fn trimmed(output: &[u8]) -> String {
    String::from_utf8_lossy(output).trim().to_string()
}

// ---------------------------------------------------------------------------
// Unit file
// ---------------------------------------------------------------------------

fn render_unit(
    exe: &Path,
    working_dir: &Path,
    env: &BTreeMap<&str, String>,
) -> Result<String, GatewayError> {
    let mut parsed_env = Vec::with_capacity(env.len());
    for (key, value) in env {
        parsed_env.push((SystemdEnvKey::parse(key)?, SystemdEnvValue::parse(value)?));
    }

    let working_dir = SystemdWorkingDir::parse(&working_dir.to_string_lossy())?;
    let exe = SystemdExecPath::parse(&exe.to_string_lossy())?;

    Ok(format_unit(&exe, &working_dir, &parsed_env))
}

fn format_unit(
    exe: &SystemdExecPath,
    working_dir: &SystemdWorkingDir,
    env: &[(SystemdEnvKey, SystemdEnvValue)],
) -> String {
    let mut rendered_env = String::new();
    for (key, value) in env {
        rendered_env.push_str(&format!("Environment={key}={value}\n"));
    }

    format!(
        "\
[Unit]
Description=EgoPulse Agent Runtime
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory={working_dir}
ExecStart={exe} run
{rendered_env}\
Restart=always
RestartSec={restart_delay}
TimeoutStopSec={stop_timeout}
KillMode=process

[Install]
WantedBy=default.target
",
        restart_delay = RESTART_DELAY.as_secs(),
        stop_timeout = STOP_TIMEOUT.as_secs(),
    )
}

/// Environment the service gets in place of the login shell's: tools on the
/// installing user's `PATH` stay reachable for the agent.
fn service_env(home: PathBuf, path: Option<&OsStr>) -> BTreeMap<&'static str, String> {
    let system_dirs = ["/usr/local/bin", "/usr/bin", "/bin"];
    let mut seen = BTreeSet::new();
    let search_path: Vec<String> = std::iter::once(home.join(".local/bin"))
        .chain(path.into_iter().flat_map(std::env::split_paths))
        .chain(system_dirs.map(PathBuf::from))
        .map(|dir| dir.to_string_lossy().into_owned())
        .filter(|dir| seen.insert(dir.clone()))
        .collect();

    BTreeMap::from([
        ("HOME", home.to_string_lossy().into_owned()),
        ("PATH", search_path.join(":")),
    ])
}

/// Validated `Environment=` variable name.
#[derive(Debug)]
struct SystemdEnvKey(String);

impl SystemdEnvKey {
    fn parse(key: &str) -> Result<Self, GatewayError> {
        let mut chars = key.chars();
        let valid_start = chars
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
        let valid_rest = chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if valid_start && valid_rest {
            Ok(Self(key.to_string()))
        } else {
            Err(GatewayError::InvalidUnitValue {
                field: "environment key",
            })
        }
    }
}

impl std::fmt::Display for SystemdEnvKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated and systemd-escaped `Environment=` value.
#[derive(Debug)]
struct SystemdEnvValue(String);

impl SystemdEnvValue {
    fn parse(value: &str) -> Result<Self, GatewayError> {
        quote_systemd_value(value, "environment value").map(Self)
    }
}

impl std::fmt::Display for SystemdEnvValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated and systemd-escaped `ExecStart=` binary path.
#[derive(Debug)]
struct SystemdExecPath(String);

impl SystemdExecPath {
    fn parse(value: &str) -> Result<Self, GatewayError> {
        quote_systemd_value(value, "executable path").map(Self)
    }
}

impl std::fmt::Display for SystemdExecPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated and systemd-escaped `WorkingDirectory=` value.
///
/// systemd treats `WorkingDirectory=` as a literal unquoted path after `%`
/// specifier expansion, so surrounding quotes make the unit fail validation.
#[derive(Debug)]
struct SystemdWorkingDir(String);

impl SystemdWorkingDir {
    fn parse(value: &str) -> Result<Self, GatewayError> {
        if value.is_empty()
            || value != value.trim()
            || value.chars().any(char::is_control)
            || value.ends_with('\\')
        {
            return Err(GatewayError::InvalidUnitValue {
                field: "working directory",
            });
        }
        Ok(Self(value.replace('%', "%%")))
    }
}

impl std::fmt::Display for SystemdWorkingDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn quote_systemd_value(value: &str, field: &'static str) -> Result<String, GatewayError> {
    if value.chars().any(char::is_control) {
        return Err(GatewayError::InvalidUnitValue { field });
    }
    let percent_escaped = value.replace('%', "%%");
    let is_special = |c: char| c.is_whitespace() || matches!(c, '"' | '\\' | '\'');
    if percent_escaped.is_empty() || value.contains(is_special) {
        let escaped = percent_escaped.replace('\\', "\\\\").replace('"', "\\\"");
        Ok(format!("\"{escaped}\""))
    } else {
        Ok(percent_escaped)
    }
}

// ---------------------------------------------------------------------------
// Live status
// ---------------------------------------------------------------------------

/// Diagnostics reported by the running service.
///
/// Kept as untyped JSON: the service may run another version than this binary,
/// and a missing field should only drop its own line. `Display` renders the
/// report for a terminal.
struct LiveStatus {
    /// Body of `/api/status`.
    status: Value,
    /// Body of `/telemetry`.
    telemetry: Value,
}

impl LiveStatus {
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
    /// Recent errors and turns listed, newest first.
    const RECENT_LIMIT: usize = 5;

    /// Queries the service through its web channel. `None` when that channel is
    /// not configured or does not answer.
    async fn fetch() -> Option<Self> {
        let config_path = Config::resolve_config_path().ok()?;
        let config = Config::load_allow_missing_api_key(config_path.as_deref()).ok()?;
        let base_url = format!("http://127.0.0.1:{}", config.web_port());
        Self::fetch_from(&base_url, config.web_auth_token()?).await
    }

    async fn fetch_from(base_url: &str, auth_token: &str) -> Option<Self> {
        let client = reqwest::Client::builder()
            .timeout(Self::REQUEST_TIMEOUT)
            .build()
            .ok()?;

        // Checked first so the token only goes to something that acts like EgoPulse.
        let health = client.get(format!("{base_url}/health")).send().await.ok()?;
        if !matches!(
            health.status(),
            StatusCode::OK | StatusCode::SERVICE_UNAVAILABLE
        ) {
            return None;
        }
        health.json::<Value>().await.ok()?;

        let get = async |path: &str| -> reqwest::Result<Value> {
            let request = client.get(format!("{base_url}{path}"));
            let response = request.bearer_auth(auth_token).send().await?;
            response.error_for_status()?.json().await
        };
        Some(Self {
            status: get("/api/status").await.ok()?,
            telemetry: get("/telemetry").await.ok()?,
        })
    }

    fn to_json(&self) -> Value {
        let mut merged = self.status.clone();
        if let Some(fields) = merged.as_object_mut() {
            fields.insert("telemetry".to_string(), self.telemetry.clone());
        }
        merged
    }

    fn write_service(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let health = if is_true(&self.status["ok"]) {
            "healthy"
        } else {
            "unhealthy"
        };
        writeln!(f, "Service: active (systemd)  [{health}]\n")?;

        if let Some(version) = self.status["version"].as_str() {
            let pid = self.status["pid"].as_u64().unwrap_or(0);
            let uptime = format_uptime(self.status["uptime_secs"].as_u64().unwrap_or(0));
            writeln!(f, "EgoPulse v{version}  PID {pid}  uptime {uptime}")?;
        }
        if let Some(db) = self.status.get("db") {
            let ok = is_true(&db["ok"]);
            let label = if ok { "ok" } else { "unhealthy" };
            writeln!(f, "DB       {} {label}", marker(ok))?;
        }
        Ok(())
    }

    fn write_channels(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(channels) = self.status.get("channels") else {
            return Ok(());
        };
        writeln!(f, "\nChannels")?;
        for name in ["web", "discord", "telegram"] {
            if let Some(channel) = channels.get(name) {
                let state = channel["state"].as_str().unwrap_or("unknown");
                writeln!(f, "{name:>10} {} {state}", marker(state == "running"))?;
            }
        }
        Ok(())
    }

    fn write_tooling(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (heading, state) in [("MCP", "connected"), ("", "failed")] {
            let servers = items(&self.status["mcp"][state]);
            if !servers.is_empty() {
                let names: Vec<&str> = servers.iter().map(|it| text(&it["name"])).collect();
                let count = servers.len();
                writeln!(f, "{heading:<9} {count} {state} ({})", names.join(", "))?;
            }
        }

        let sandbox = &self.status["bash_sandbox"];
        if is_true(&sandbox["enabled"]) {
            writeln!(f, "Bash sandbox {} enabled", marker(true))?;
        } else if sandbox.is_object() {
            let reason = sandbox["reason"].as_str().unwrap_or("unknown reason");
            writeln!(f, "Bash sandbox {} disabled ({reason})", marker(false))?;
        }

        if let Some(turns) = self.status["active_turns"].as_u64() {
            writeln!(f, "Active Turns: {turns}")?;
        }
        Ok(())
    }

    fn write_metrics(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let turns = self.counter("egopulse_turns_total");
        let errors = self.counter("egopulse_turn_errors_total");
        let tokens = items(&self.telemetry["metrics"]["egopulse_llm_tokens_total"]);
        let tokens = |direction: &str| {
            let matching = tokens
                .iter()
                .filter(|sample| sample["labels"]["direction"] == direction);
            sum_samples(matching)
        };
        let (tokens_in, tokens_out) = (tokens("input"), tokens("output"));
        let tool_calls = self.counter("egopulse_tool_calls_total");

        let turn_counts: Vec<String> = [("Turns", turns), ("Errors", errors)]
            .into_iter()
            .filter_map(|(name, count)| Some(format!("{name}: {}", count?)))
            .collect();
        let has_tokens = tokens_in + tokens_out > 0;
        if turn_counts.is_empty() && !has_tokens && tool_calls.is_none() {
            return Ok(());
        }

        writeln!(f, "\nMetrics")?;
        if !turn_counts.is_empty() {
            writeln!(f, "  {}", turn_counts.join("  "))?;
        }
        if has_tokens {
            writeln!(f, "  Tokens: {tokens_in} in / {tokens_out} out")?;
        }
        if let Some(calls) = tool_calls {
            writeln!(f, "  Tool Calls: {calls}")?;
        }
        Ok(())
    }

    fn write_recent(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let errors = items(&self.telemetry["recent_errors"]);
        if !errors.is_empty() {
            writeln!(f, "\nRecent Errors (last 1h): {}", errors.len())?;
        }
        for error in errors.iter().rev().take(Self::RECENT_LIMIT) {
            let kind = text(&error["error_kind"]);
            let trace = text(&error["trace_id"]);
            let summary = error["summary"].as_str().unwrap_or_default();
            writeln!(f, "  [{kind}] trace={trace} {summary}")?;
        }

        let turns = items(&self.telemetry["recent_turns"]);
        if !turns.is_empty() {
            let shown = turns.len().min(Self::RECENT_LIMIT);
            writeln!(f, "\nRecent Turns (last {shown} shown):")?;
        }
        for turn in turns.iter().rev().take(Self::RECENT_LIMIT) {
            let agent = text(&turn["agent_id"]);
            let channel = text(&turn["channel"]);
            let outcome = if is_true(&turn["ok"]) { "ok" } else { "FAIL" };
            let seconds = turn["duration_secs"].as_f64().unwrap_or(0.0);
            writeln!(f, "  {agent}/{channel} [{outcome}] {seconds:.1}s")?;
        }
        Ok(())
    }

    /// Sum over all label sets of a counter. `None` when it was never recorded.
    fn counter(&self, name: &str) -> Option<u64> {
        let samples = items(&self.telemetry["metrics"][name]);
        (!samples.is_empty()).then(|| sum_samples(samples))
    }
}

impl fmt::Display for LiveStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_service(f)?;
        self.write_channels(f)?;
        self.write_tooling(f)?;
        self.write_metrics(f)?;
        self.write_recent(f)
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("?")
}

fn is_true(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

fn marker(ok: bool) -> char {
    if ok { '●' } else { '✗' }
}

fn sum_samples<'a>(samples: impl IntoIterator<Item = &'a Value>) -> u64 {
    samples
        .into_iter()
        .map(|sample| sample["value"].as_f64().unwrap_or(0.0) as u64)
        .sum()
}

fn format_uptime(secs: u64) -> String {
    let (days, hours) = (secs / 86_400, secs / 3_600 % 24);
    let (mins, secs) = (secs / 60 % 60, secs % 60);
    match (days, hours, mins) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, _) => format!("{mins}m {secs}s"),
        (0, _, _) => format!("{hours}h {mins}m {secs}s"),
        _ => format!("{days}d {hours}h {mins}m"),
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

fn home_dir() -> Result<PathBuf, GatewayError> {
    dirs::home_dir().ok_or(GatewayError::HomeDirectoryUnavailable)
}

fn unit_path() -> Result<PathBuf, GatewayError> {
    Ok(home_dir()?.join(".config/systemd/user").join(SERVICE_NAME))
}

fn current_exe() -> Result<PathBuf, GatewayError> {
    std::env::current_exe().map_err(|source| GatewayError::CurrentExeUnavailable { source })
}

fn parent_dir<'a>(path: &'a Path, context: &'static str) -> Result<&'a Path, GatewayError> {
    path.parent().ok_or_else(|| GatewayError::InvalidPath {
        context,
        path: path.to_path_buf(),
    })
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> GatewayError {
    let path = path.to_path_buf();
    move |source| GatewayError::Io {
        action,
        path,
        source,
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Failures while managing the systemd gateway or updating the binary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GatewayError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("gateway_home_directory_unavailable")]
    HomeDirectoryUnavailable,
    #[error(
        "gateway_setup_required: no configuration found; run 'egopulse setup' first, then retry"
    )]
    SetupRequired,
    #[error(
        "gateway_systemd_not_installed: systemctl is not available; systemd user services are required"
    )]
    SystemdNotInstalled,
    #[error("gateway_systemd_unavailable: systemctl --user unavailable: {detail}")]
    SystemdUnavailable { detail: String },
    #[error("gateway_command_spawn_failed: failed to run {command}: {source}")]
    CommandSpawnFailed {
        command: &'static str,
        source: io::Error,
    },
    #[error("gateway_uid_resolve_failed: failed to resolve uid: {stderr}")]
    UidResolveFailed { stderr: String },
    #[error("gateway_uid_parse_failed: failed to parse uid: {source}")]
    UidParseFailed { source: std::num::ParseIntError },
    #[error("gateway_command_failed: {command} failed: {stderr}")]
    CommandFailed {
        command: &'static str,
        stderr: String,
    },
    #[error("gateway_command_not_found: '{command}' not found in PATH")]
    CommandNotFound { command: String },
    #[error("gateway_service_command_failed: {action} failed: {stderr} {stdout}")]
    ServiceCommandFailed {
        action: String,
        stderr: String,
        stdout: String,
    },
    #[error("gateway_service_start_failed: egopulse service failed to start{logs_suffix}", logs_suffix = format_service_start_logs(.logs))]
    ServiceStartFailed { logs: Option<String> },
    #[error("gateway_current_exe_unavailable: failed to get current exe: {source}")]
    CurrentExeUnavailable { source: io::Error },
    #[error("gateway_invalid_path: {context}: no parent directory ({path})")]
    InvalidPath {
        context: &'static str,
        path: PathBuf,
    },
    #[error("gateway_io_failed: failed to {action} ({path}): {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("gateway_http_client_build_failed: {source}")]
    HttpClientBuild { source: reqwest::Error },
    #[error(
        "gateway_release_asset_missing: no binary found for {target} in the latest release ({release_tag})"
    )]
    ReleaseAssetMissing { target: String, release_tag: String },
    #[error(
        "gateway_checksum_manifest_missing: no SHA256SUMS.txt found in the latest release ({release_tag})"
    )]
    ChecksumManifestMissing { release_tag: String },
    #[error(
        "gateway_self_update_install_missing: self-update requires a user-local install at {expected}: {source}"
    )]
    SelfUpdateInstallMissing {
        expected: PathBuf,
        source: io::Error,
    },
    #[error(
        "gateway_self_update_symlink: self-update requires {expected} to be a regular file, not a symlink. Reinstall EgoPulse with:\n  install -m 0755 target/release/egopulse \"$HOME/.local/bin/egopulse\""
    )]
    SelfUpdateSymlink { expected: PathBuf },
    #[error(
        "gateway_self_update_wrong_install: self-update requires a user-local install at {expected}. Current binary is {current}. Reinstall EgoPulse with:\n  mkdir -p \"$HOME/.local/bin\"\n  curl -fsSL https://raw.githubusercontent.com/endo-ly/egopulse/main/scripts/install.sh | bash\nThen refresh the systemd user service with:\n  egopulse gateway install"
    )]
    SelfUpdateWrongInstall { expected: PathBuf, current: PathBuf },
    #[error("gateway_release_fetch_failed: failed to fetch latest release: {source}")]
    ReleaseFetchFailed { source: reqwest::Error },
    #[error("gateway_release_http_failed: GitHub API error: {source}")]
    ReleaseHttpFailed { source: reqwest::Error },
    #[error("gateway_release_parse_failed: failed to parse release JSON: {source}")]
    ReleaseParseFailed { source: reqwest::Error },
    #[error("gateway_release_field_missing: missing '{field}' in release response")]
    ReleaseFieldMissing { field: &'static str },
    #[error("gateway_download_failed: download failed: {source}")]
    DownloadFailed { source: reqwest::Error },
    #[error("gateway_download_http_failed: download error: {source}")]
    DownloadHttpFailed { source: reqwest::Error },
    #[error(
        "gateway_download_too_large: download exceeds {max_bytes} bytes (received at least {size})"
    )]
    DownloadTooLarge { size: u64, max_bytes: u64 },
    #[error("gateway_temp_dir_failed: failed to create temp dir: {source}")]
    TempDirFailed { source: io::Error },
    #[error("gateway_archive_read_failed: failed to read archive: {source}")]
    ArchiveReadFailed { source: io::Error },
    #[error("gateway_archive_entry_path_failed: failed to resolve entry path: {source}")]
    ArchiveEntryPathFailed { source: io::Error },
    #[error("gateway_archive_unpack_failed: failed to extract binary: {source}")]
    ArchiveUnpackFailed { source: io::Error },
    #[error(
        "gateway_archive_binary_missing: could not find 'egopulse' binary in downloaded archive"
    )]
    ArchiveBinaryMissing,
    #[error("gateway_checksum_fetch_failed: failed to fetch SHA256SUMS.txt: {source}")]
    ChecksumFetchFailed { source: reqwest::Error },
    #[error("gateway_checksum_http_failed: SHA256SUMS.txt download error: {source}")]
    ChecksumHttpFailed { source: reqwest::Error },
    #[error("gateway_checksum_read_failed: failed to read SHA256SUMS.txt: {source}")]
    ChecksumReadFailed { source: reqwest::Error },
    #[error("gateway_archive_name_missing: failed to derive archive filename from {url}")]
    ArchiveNameMissing { url: String },
    #[error(
        "gateway_checksum_entry_missing: SHA256SUMS.txt does not contain checksum for {archive_name}"
    )]
    ChecksumEntryMissing { archive_name: String },
    #[error(
        "gateway_checksum_mismatch: checksum mismatch for {archive_name}: expected {expected}, got {actual}"
    )]
    ChecksumMismatch {
        archive_name: String,
        expected: String,
        actual: String,
    },
    #[cfg(not(unix))]
    #[error(
        "gateway_binary_install_rolled_back: failed to install new binary (rolled back): {source}"
    )]
    BinaryInstallRolledBack { source: io::Error },
    #[cfg(not(unix))]
    #[error(
        "gateway_binary_install_rollback_failed: failed to install new binary and rollback failed: install error: {install}; rollback error: {rollback}"
    )]
    BinaryInstallRollbackFailed {
        install: io::Error,
        rollback: io::Error,
    },
    #[error("gateway_invalid_unit_value: {field} cannot be represented safely in a systemd unit")]
    InvalidUnitValue { field: &'static str },
}

fn format_service_start_logs(logs: &Option<String>) -> String {
    logs.as_deref()
        .map(|logs| format!("\n\nRecent logs:\n{logs}"))
        .unwrap_or_default()
}

impl ClassifiedError for GatewayError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Config(error) => error.error_code(),
            Self::HomeDirectoryUnavailable => "gateway_home_directory_unavailable",
            Self::SetupRequired => "gateway_setup_required",
            Self::SystemdNotInstalled => "gateway_systemd_not_installed",
            Self::SystemdUnavailable { .. } => "gateway_systemd_unavailable",
            Self::CommandSpawnFailed { .. } => "gateway_command_spawn_failed",
            Self::UidResolveFailed { .. } => "gateway_uid_resolve_failed",
            Self::UidParseFailed { .. } => "gateway_uid_parse_failed",
            Self::CommandFailed { .. } => "gateway_command_failed",
            Self::CommandNotFound { .. } => "gateway_command_not_found",
            Self::ServiceCommandFailed { .. } => "gateway_service_command_failed",
            Self::ServiceStartFailed { .. } => "gateway_service_start_failed",
            Self::CurrentExeUnavailable { .. } => "gateway_current_exe_unavailable",
            Self::InvalidPath { .. } => "gateway_invalid_path",
            Self::Io { .. } => "gateway_io_failed",
            Self::HttpClientBuild { .. } => "gateway_http_client_build_failed",
            Self::ReleaseAssetMissing { .. } => "gateway_release_asset_missing",
            Self::ChecksumManifestMissing { .. } => "gateway_checksum_manifest_missing",
            Self::SelfUpdateInstallMissing { .. } => "gateway_self_update_install_missing",
            Self::SelfUpdateSymlink { .. } => "gateway_self_update_symlink",
            Self::SelfUpdateWrongInstall { .. } => "gateway_self_update_wrong_install",
            Self::ReleaseFetchFailed { .. } => "gateway_release_fetch_failed",
            Self::ReleaseHttpFailed { .. } => "gateway_release_http_failed",
            Self::ReleaseParseFailed { .. } => "gateway_release_parse_failed",
            Self::ReleaseFieldMissing { .. } => "gateway_release_field_missing",
            Self::DownloadFailed { .. } => "gateway_download_failed",
            Self::DownloadHttpFailed { .. } => "gateway_download_http_failed",
            Self::DownloadTooLarge { .. } => "gateway_download_too_large",
            Self::TempDirFailed { .. } => "gateway_temp_dir_failed",
            Self::ArchiveReadFailed { .. } => "gateway_archive_read_failed",
            Self::ArchiveEntryPathFailed { .. } => "gateway_archive_entry_path_failed",
            Self::ArchiveUnpackFailed { .. } => "gateway_archive_unpack_failed",
            Self::ArchiveBinaryMissing => "gateway_archive_binary_missing",
            Self::ChecksumFetchFailed { .. } => "gateway_checksum_fetch_failed",
            Self::ChecksumHttpFailed { .. } => "gateway_checksum_http_failed",
            Self::ChecksumReadFailed { .. } => "gateway_checksum_read_failed",
            Self::ArchiveNameMissing { .. } => "gateway_archive_name_missing",
            Self::ChecksumEntryMissing { .. } => "gateway_checksum_entry_missing",
            Self::ChecksumMismatch { .. } => "gateway_checksum_mismatch",
            #[cfg(not(unix))]
            Self::BinaryInstallRolledBack { .. } => "gateway_binary_install_rolled_back",
            #[cfg(not(unix))]
            Self::BinaryInstallRollbackFailed { .. } => "gateway_binary_install_rollback_failed",
            Self::InvalidUnitValue { .. } => "gateway_invalid_unit_value",
        }
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn runtime_dir_selects_the_user_session() {
        let session_env = |runtime_dir: Option<&str>| {
            let service = UserService {
                runtime_dir: runtime_dir.map(str::to_string),
            };
            let command = service.command("systemctl", &["status"]);
            command
                .get_envs()
                .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
                .collect::<BTreeMap<_, _>>()
        };

        assert_eq!(session_env(None), BTreeMap::new());
        assert_eq!(
            session_env(Some("/run/user/1000")),
            BTreeMap::from([
                ("XDG_RUNTIME_DIR".into(), Some("/run/user/1000".into())),
                (
                    "DBUS_SESSION_BUS_ADDRESS".into(),
                    Some("unix:path=/run/user/1000/bus".into())
                ),
            ])
        );
    }

    #[test]
    fn unit_runs_the_binary_with_the_given_environment() {
        let env = BTreeMap::from([
            ("HOME", "/home/user".to_string()),
            ("PATH", "/home/my tools:/usr/bin".to_string()),
        ]);

        let unit = render_unit(
            Path::new("/home/user/.local/bin/egopulse"),
            Path::new("/home/user/.egopulse"),
            &env,
        )
        .expect("render unit");

        assert_eq!(
            unit,
            r#"[Unit]
Description=EgoPulse Agent Runtime
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/home/user/.egopulse
ExecStart=/home/user/.local/bin/egopulse run
Environment=HOME=/home/user
Environment=PATH="/home/my tools:/usr/bin"
Restart=always
RestartSec=10
TimeoutStopSec=60
KillMode=process

[Install]
WantedBy=default.target
"#
        );
    }

    #[test]
    fn env_values_are_quoted_only_when_needed() {
        for (value, expected) in [
            ("/usr/bin", "/usr/bin"),
            ("", r#""""#),
            ("with space", r#""with space""#),
            (r#"a"b\c"#, r#""a\"b\\c""#),
            ("100%", "100%%"),
            ("50% off", r#""50%% off""#),
        ] {
            assert_eq!(
                SystemdEnvValue::parse(value).expect("quote").to_string(),
                expected
            );
        }
    }

    #[test]
    fn unit_values_reject_control_characters() {
        for value in ["line1\nline2", "line1\rline2", "nul\0byte", "tab\tvalue"] {
            let error = SystemdEnvValue::parse(value).expect_err("control character must fail");
            assert_eq!(error.error_code(), "gateway_invalid_unit_value");
        }
    }

    #[test]
    fn unit_paths_are_quoted_and_percent_escaped() {
        // Arrange
        let env = BTreeMap::from([("PATH", "/usr/bin".to_string())]);

        // Act
        let unit = render_unit(
            Path::new("/home/my user/100%/egopulse"),
            Path::new("/home/my user/100%/work"),
            &env,
        )
        .expect("render");

        // Assert
        assert!(unit.contains("WorkingDirectory=/home/my user/100%%/work\n"));
        assert!(unit.contains(r#"ExecStart="/home/my user/100%%/egopulse" run"#));
    }

    #[test]
    fn render_unit_rejects_bad_paths_and_env_entries() {
        let good_env = BTreeMap::new();
        let path_error = render_unit(
            Path::new("/tmp/bad\nexe"),
            Path::new("/tmp/work"),
            &good_env,
        )
        .expect_err("newline in exe must fail");
        assert_eq!(path_error.error_code(), "gateway_invalid_unit_value");

        let dir_error = render_unit(Path::new("/tmp/exe"), Path::new("/tmp/bad\rdir"), &good_env)
            .expect_err("carriage return in working dir must fail");
        assert_eq!(dir_error.error_code(), "gateway_invalid_unit_value");

        let trailing_backslash_dir = render_unit(
            Path::new("/tmp/exe"),
            Path::new(r"/tmp/trailing\"),
            &good_env,
        )
        .expect_err("trailing backslash in working dir must fail");
        assert_eq!(
            trailing_backslash_dir.error_code(),
            "gateway_invalid_unit_value"
        );

        let value_env = BTreeMap::from([("PATH", "/usr/bin\0bad".to_string())]);
        let value_error = render_unit(Path::new("/tmp/exe"), Path::new("/tmp/work"), &value_env)
            .expect_err("NUL in environment value must fail");
        assert_eq!(value_error.error_code(), "gateway_invalid_unit_value");

        let key_env = BTreeMap::from([("BAD\nKEY", "value".to_string())]);
        let key_error = render_unit(Path::new("/tmp/exe"), Path::new("/tmp/work"), &key_env)
            .expect_err("newline in environment key must fail");
        assert_eq!(key_error.error_code(), "gateway_invalid_unit_value");
    }

    #[test]
    fn working_directory_rejects_leading_and_trailing_whitespace() {
        let env = BTreeMap::new();
        for path in [" /tmp/work", "/tmp/work "] {
            let error = render_unit(Path::new("/tmp/exe"), Path::new(path), &env)
                .expect_err("surrounding whitespace must fail");
            assert_eq!(error.error_code(), "gateway_invalid_unit_value");
        }
    }

    #[test]
    fn service_path_extends_the_users_path_without_duplicates() {
        let env = service_env(
            PathBuf::from("/home/user"),
            Some(OsStr::new("/opt/bin:/usr/bin:/opt/bin")),
        );

        assert_eq!(
            env,
            BTreeMap::from([
                ("HOME", "/home/user".to_string()),
                (
                    "PATH",
                    "/home/user/.local/bin:/opt/bin:/usr/bin:/usr/local/bin:/bin".to_string()
                ),
            ])
        );
    }

    #[tokio::test]
    async fn live_status_is_fetched_from_an_unhealthy_service() {
        // Arrange
        let server = MockServer::start().await;
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(503).set_body_json(json!({"ok": false})))
            .mount(&server)
            .await;
        for (endpoint, body) in [
            ("/api/status", json!({"ok": false})),
            ("/telemetry", json!({"recent_turns": []})),
        ] {
            Mock::given(path(endpoint))
                .and(header("authorization", "Bearer gateway-secret"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }

        // Act
        let live = LiveStatus::fetch_from(&server.uri(), "gateway-secret").await;
        let unauthorized = LiveStatus::fetch_from(&server.uri(), "wrong").await;

        // Assert
        assert_eq!(
            live.expect("live status").to_json(),
            json!({"ok": false, "telemetry": {"recent_turns": []}})
        );
        assert!(unauthorized.is_none());
    }

    #[test]
    fn full_status_report() {
        let turn = |agent: &str, ok, secs| json!({"agent_id": agent, "channel": "web", "ok": ok, "duration_secs": secs});
        let error = |trace: &str| json!({"error_kind": "timeout", "trace_id": trace, "summary": "connection lost"});
        let tokens =
            |direction: &str, value| json!({"labels": {"direction": direction}, "value": value});
        let errors = ["e1", "e2", "e3", "e4", "e5", "e6"].map(error);
        let live = LiveStatus {
            status: json!({
                "ok": true,
                "version": "1.2.3",
                "uptime_secs": 90_061,
                "pid": 42,
                "db": {"ok": true},
                "channels": {"web": {"state": "running"}, "discord": {"state": "failed"}},
                "mcp": {
                    "connected": [{"name": "files"}, {"name": "github"}],
                    "failed": [{"name": "broken", "error": "timeout"}],
                },
                "bash_sandbox": {"enabled": false, "reason": "no bwrap"},
                "active_turns": 2,
            }),
            telemetry: json!({
                "metrics": {
                    "egopulse_turns_total": [
                        {"labels": {"channel": "web"}, "value": 10.0},
                        {"labels": {"channel": "discord"}, "value": 32.0},
                    ],
                    "egopulse_turn_errors_total": [{"labels": {}, "value": 3.0}],
                    "egopulse_llm_tokens_total": [tokens("input", 15_000.0), tokens("output", 3_200.0)],
                    "egopulse_tool_calls_total": [{"labels": {}, "value": 28.0}],
                },
                "recent_errors": errors,
                "recent_turns": [turn("alice", true, 5.25), turn("bob", false, 0.3)],
            }),
        };

        assert_eq!(
            live.to_string(),
            "\
Service: active (systemd)  [healthy]

EgoPulse v1.2.3  PID 42  uptime 1d 1h 1m
DB       ● ok

Channels
       web ● running
   discord ✗ failed
MCP       2 connected (files, github)
          1 failed (broken)
Bash sandbox ✗ disabled (no bwrap)
Active Turns: 2

Metrics
  Turns: 42  Errors: 3
  Tokens: 15000 in / 3200 out
  Tool Calls: 28

Recent Errors (last 1h): 6
  [timeout] trace=e6 connection lost
  [timeout] trace=e5 connection lost
  [timeout] trace=e4 connection lost
  [timeout] trace=e3 connection lost
  [timeout] trace=e2 connection lost

Recent Turns (last 2 shown):
  bob/web [FAIL] 0.3s
  alice/web [ok] 5.2s
"
        );
    }

    #[test]
    fn status_report_omits_missing_sections() {
        let live = LiveStatus {
            status: json!({"ok": false, "mcp": null, "bash_sandbox": {"enabled": true}}),
            telemetry: json!({"metrics": {"egopulse_turns_total": []}}),
        };

        assert_eq!(
            live.to_string(),
            "Service: active (systemd)  [unhealthy]\n\nBash sandbox ● enabled\n"
        );
    }

    #[test]
    fn uptime_shows_the_leading_units() {
        for (secs, expected) in [
            (45, "45s"),
            (90, "1m 30s"),
            (5_400, "1h 30m 0s"),
            (90_061, "1d 1h 1m"),
        ] {
            assert_eq!(format_uptime(secs), expected);
        }
    }

    #[test]
    fn start_failure_reports_the_recent_logs() {
        let error = GatewayError::ServiceStartFailed {
            logs: Some("unit failed".to_string()),
        };

        assert_eq!(
            error.to_string(),
            "gateway_service_start_failed: egopulse service failed to start\n\n\
             Recent logs:\nunit failed"
        );
    }
}
