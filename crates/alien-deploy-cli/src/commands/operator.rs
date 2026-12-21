//! Operator service management commands.
//!
//! Install, start, stop, and uninstall the alien-operator as an OS service
//! (systemd on Linux, launchd on macOS, Windows Service on Windows).
//!
//! Every deployment gets its own service: label
//! `dev.alien.operator.<cli>-<deployment>` and data directory
//! `/var/lib/alien-operator/<cli>-<deployment>`. Installs made before that
//! (one fixed label and directory) keep working and are found by `status`,
//! `logs`, `stop` and `uninstall`; a redeploy of the same deployment migrates
//! them.

use super::operator_store;
use crate::error::{ErrorData, Result};
use crate::output;
use alien_error::{AlienError, Context, IntoAlienError};
use clap::{Args, Subcommand};
use service_manager::*;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The label every install used before services became per-deployment.
pub const LEGACY_LABEL: &str = "dev.alien.operator";
const LABEL_PREFIX: &str = "dev.alien.operator.";
/// The logs directory and file inside a data directory.
const LOG_DIR: &str = "logs";
const LOG_FILE: &str = "operator.log";
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SLUG_LEN: usize = 48;

#[derive(Args)]
pub struct OperatorArgs {
    #[command(subcommand)]
    pub command: OperatorCommand,
}

#[derive(Args, Default)]
pub struct ServiceSelector {
    /// Deployment whose operator service to act on. Needed only when more than
    /// one operator service is installed on this machine.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Args)]
pub struct LogsArgs {
    #[command(flatten)]
    pub selector: ServiceSelector,

    /// Number of trailing lines to print.
    #[arg(long, short = 'n', default_value_t = 200)]
    pub lines: usize,
}

#[derive(Subcommand)]
pub enum OperatorCommand {
    /// Install operator as an OS service
    Install(InstallArgs),
    /// Start the operator service
    Start(ServiceSelector),
    /// Stop the operator service
    Stop(ServiceSelector),
    /// Show the operator service status
    Status(ServiceSelector),
    /// Print the operator service log
    Logs(LogsArgs),
    /// Uninstall the operator service
    Uninstall(ServiceSelector),
}

#[derive(Args)]
pub struct InstallArgs {
    /// Path to the operator binary. If omitted, searches PATH.
    #[arg(long)]
    pub binary: Option<PathBuf>,

    /// Manager URL for the operator to sync with
    #[arg(long)]
    pub sync_url: String,

    /// Sync authentication token
    #[arg(long)]
    pub sync_token: String,

    /// Deployment ID this service should manage.
    #[arg(long)]
    pub deployment_id: Option<String>,

    /// Human-readable deployment name this service should manage.
    #[arg(long)]
    pub operator_name: Option<String>,

    /// Target platform (aws, gcp, azure)
    #[arg(long, default_value = "local")]
    pub platform: String,

    /// Data directory for operator state
    #[arg(long)]
    pub data_dir: Option<String>,

    /// Encryption key (64-char hex). Generated if not provided.
    #[arg(long)]
    pub encryption_key: Option<String>,

    /// Generic public endpoint URLs for exposed resources.
    #[arg(skip)]
    pub public_endpoints: Option<alien_core::PublicEndpointUrls>,

    /// Enable Local runtime debug commands and shells.
    #[arg(long)]
    pub enable_local_debug: bool,

    /// Override the shell command used by Local runtime debug shells.
    #[arg(long)]
    pub local_debug_shell_command: Option<String>,

    /// Remove the installed public endpoint mappings instead of keeping them.
    #[arg(long)]
    pub clear_public_endpoints: bool,

    /// Name of the CLI that installs the service; part of the label and data dir.
    #[arg(skip)]
    pub cli_name: Option<String>,

    /// An operator binary that was downloaded and checked: (sha256, bytes).
    #[arg(skip)]
    pub downloaded_binary: Option<(String, Vec<u8>)>,
}

pub async fn operator_command(args: OperatorArgs) -> Result<()> {
    match args.command {
        OperatorCommand::Install(install_args) => install(install_args),
        OperatorCommand::Start(selector) => start(&selector),
        OperatorCommand::Stop(selector) => stop(&selector),
        OperatorCommand::Status(selector) => status(&selector),
        OperatorCommand::Logs(logs_args) => logs(&logs_args),
        OperatorCommand::Uninstall(selector) => uninstall(&selector),
    }
}

fn service_error(message: impl Into<String>) -> ErrorData {
    ErrorData::OperatorServiceError {
        message: message.into(),
    }
}

fn get_manager() -> Result<Box<dyn ServiceManager>> {
    let mut manager = <dyn ServiceManager>::native()
        .into_alien_error()
        .context(service_error("No supported service manager found"))?;
    // Always the system level: the service survives reboot and logout.
    let _ = manager.set_level(ServiceLevel::System);
    Ok(manager)
}

fn parse_label(label: &str) -> ServiceLabel {
    label.parse().expect("valid service label")
}

// ---------------------------------------------------------------------------
// Host and privilege checks
// ---------------------------------------------------------------------------

/// The Local platform runs on macOS (Apple Silicon) and Linux (x64, arm64).
pub fn check_local_host_supported_for(os: &str, arch: &str) -> Result<()> {
    let supported = matches!(
        (os, arch),
        ("linux", "x86_64") | ("linux", "aarch64") | ("macos", "aarch64")
    );
    if supported {
        return Ok(());
    }
    Err(AlienError::new(service_error(format!(
        "The Local platform supports macOS on Apple Silicon and Linux x64/arm64; this machine is {os}/{arch}."
    ))))
}

pub fn check_local_host_supported() -> Result<()> {
    check_local_host_supported_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Replace secret values in a command line so the hint is safe to print.
fn redact_command_line(argv: &[String]) -> Vec<String> {
    const SECRET_FLAGS: [&str; 3] = ["--token", "--sync-token", "--encryption-key"];
    let mut out = Vec::with_capacity(argv.len());
    let mut mask_next = false;
    for arg in argv {
        if mask_next {
            out.push("<redacted>".to_string());
            mask_next = false;
        } else if SECRET_FLAGS.contains(&arg.as_str()) {
            out.push(arg.clone());
            mask_next = true;
        } else if let Some((flag, _)) = arg.split_once('=') {
            if SECRET_FLAGS.contains(&flag) {
                out.push(format!("{flag}=<redacted>"));
            } else {
                out.push(arg.clone());
            }
        } else {
            out.push(arg.clone());
        }
    }
    out
}

pub fn root_required_message(argv: &[String]) -> String {
    let mut argv = redact_command_line(argv);
    if let Some(first) = argv.first_mut() {
        // Show the bare command, not the path it was started from.
        if let Some(name) = Path::new(first.as_str()).file_name() {
            *first = name.to_string_lossy().to_string();
        }
    }
    format!(
        "Installing the operator as a system service needs root. Re-run with sudo: sudo -E {}",
        argv.join(" ")
    )
}

#[cfg(unix)]
fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    true
}

/// Exit early, before any download or write, when the service cannot be
/// installed for lack of root.
pub fn require_root_for_service() -> Result<()> {
    if is_root() {
        return Ok(());
    }
    let argv: Vec<String> = std::env::args().collect();
    Err(AlienError::new(service_error(root_required_message(&argv))))
}

// ---------------------------------------------------------------------------
// Layout: label and data directory per deployment
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceLayout {
    pub label: String,
    pub data_dir: PathBuf,
}

/// Default data directory root for installed operator services.
pub fn default_service_data_dir() -> String {
    if cfg!(windows) {
        r"C:\ProgramData\alien-operator".to_string()
    } else {
        "/var/lib/alien-operator".to_string()
    }
}

/// The layout every install used before per-deployment services.
pub fn legacy_layout() -> ServiceLayout {
    ServiceLayout {
        label: LEGACY_LABEL.to_string(),
        data_dir: PathBuf::from(default_service_data_dir()),
    }
}

fn sanitize_component(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// `<cli>-<deployment>`, safe for a label and a directory name. A name that
/// does not fit is cut and given a short hash of the full name, so two long
/// names do not collide.
pub fn service_slug(cli_name: &str, deployment: &str) -> String {
    let cli = sanitize_component(cli_name);
    let deployment = sanitize_component(deployment);
    let full = match (cli.is_empty(), deployment.is_empty()) {
        (true, true) => "operator".to_string(),
        (true, false) => deployment,
        (false, true) => cli,
        (false, false) => format!("{cli}-{deployment}"),
    };
    if full.len() <= MAX_SLUG_LEN {
        return full;
    }
    let hash = operator_store::sha256_hex(full.as_bytes());
    let head = full[..MAX_SLUG_LEN - 9].trim_end_matches('-');
    format!("{head}-{}", &hash[..8])
}

pub fn layout_for(cli_name: &str, deployment: &str) -> ServiceLayout {
    let slug = service_slug(cli_name, deployment);
    ServiceLayout {
        label: format!("{LABEL_PREFIX}{slug}"),
        data_dir: Path::new(&default_service_data_dir()).join(&slug),
    }
}

/// The layout for an install. A custom data directory replaces the default one
/// only. Without a deployment (a bare `operator install`) the legacy layout is
/// kept.
pub fn resolve_layout(
    cli_name: Option<&str>,
    deployment: Option<&str>,
    data_dir_override: Option<&str>,
) -> ServiceLayout {
    let mut layout = match deployment {
        Some(deployment) => layout_for(cli_name.unwrap_or("alien-deploy"), deployment),
        None => legacy_layout(),
    };
    if let Some(dir) = data_dir_override {
        layout.data_dir = PathBuf::from(dir);
    }
    layout
}

/// The layout a (re)install of `deployment_id` uses. An explicit data directory
/// wins. Without one, a service already installed for this deployment keeps its
/// directory, so a rerun without flags does not start a second database and key.
pub fn plan_layout(
    cli_name: Option<&str>,
    deployment_name: &str,
    deployment_id: Option<&str>,
    data_dir_override: Option<&str>,
    services: &[InstalledService],
) -> ServiceLayout {
    let mut layout = resolve_layout(cli_name, Some(deployment_name), data_dir_override);
    if data_dir_override.is_none() {
        if let Some(existing) = deployment_id.and_then(|id| {
            services
                .iter()
                .find(|s| !s.is_legacy() && s.targets_deployment(id))
        }) {
            layout.data_dir = existing.data_dir.clone();
        }
    }
    layout
}

// ---------------------------------------------------------------------------
// Service definitions: where they live, how to read them back
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefinitionKind {
    Systemd,
    Launchd,
}

fn native_definition_kind() -> Option<DefinitionKind> {
    if cfg!(target_os = "macos") {
        Some(DefinitionKind::Launchd)
    } else if cfg!(target_os = "linux") {
        Some(DefinitionKind::Systemd)
    } else {
        None
    }
}

fn definition_dir(kind: DefinitionKind) -> PathBuf {
    match kind {
        DefinitionKind::Systemd => PathBuf::from("/etc/systemd/system"),
        DefinitionKind::Launchd => PathBuf::from("/Library/LaunchDaemons"),
    }
}

fn definition_path_in(dir: &Path, kind: DefinitionKind, label: &str) -> PathBuf {
    match kind {
        DefinitionKind::Systemd => {
            dir.join(format!("{}.service", parse_label(label).to_script_name()))
        }
        DefinitionKind::Launchd => dir.join(format!("{label}.plist")),
    }
}

/// The program and arguments a service definition runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Read the command back out of a systemd unit or a launchd plist.
pub fn parse_definition_command(contents: &str) -> Option<DefinitionCommand> {
    let words: Vec<String> = if contents.trim_start().starts_with('<') {
        let value: plist::Value = plist::from_bytes(contents.as_bytes()).ok()?;
        value
            .as_dictionary()?
            .get("ProgramArguments")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_string().map(ToString::to_string))
            .collect()
    } else {
        let line = contents
            .lines()
            .find_map(|line| line.trim().strip_prefix("ExecStart="))?;
        split_systemd_words(line)
    };
    let (program, args) = words.split_first()?;
    Some(DefinitionCommand {
        program: program.clone(),
        args: args.to_vec(),
    })
}

/// Split an `ExecStart=` value; understands the double quotes `systemd_quote` writes.
fn split_systemd_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '%' if chars.peek() == Some(&'%') => {
                chars.next();
                current.push('%');
            }
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                current.push('$');
            }
            c if c.is_whitespace() && !in_quotes => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(current);
    }
    words
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

/// Whether an installed service definition manages `deployment_id`.
pub fn definition_targets_deployment(command: &DefinitionCommand, deployment_id: &str) -> bool {
    arg_value(&command.args, "--deployment-id") == Some(deployment_id)
}

/// An operator service found on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledService {
    pub label: String,
    pub data_dir: PathBuf,
    pub command: Option<DefinitionCommand>,
}

impl InstalledService {
    pub fn is_legacy(&self) -> bool {
        self.label == LEGACY_LABEL
    }

    /// `<cli>-<deployment>` for a per-deployment service.
    pub fn slug(&self) -> Option<&str> {
        self.label.strip_prefix(LABEL_PREFIX)
    }

    fn targets_deployment(&self, deployment_id: &str) -> bool {
        self.command
            .as_ref()
            .is_some_and(|c| definition_targets_deployment(c, deployment_id))
    }

    fn deployment_id(&self) -> Option<&str> {
        self.command
            .as_ref()
            .and_then(|c| arg_value(&c.args, "--deployment-id"))
    }

    fn operator_name(&self) -> Option<&str> {
        self.command
            .as_ref()
            .and_then(|c| arg_value(&c.args, "--operator-name"))
    }

    fn display_name(&self) -> String {
        match self.slug() {
            Some(slug) => slug.to_string(),
            None => format!("{} (installed by an earlier version)", self.label),
        }
    }
}

/// Find installed operator services, old layout and new, from their
/// definition files (the one record that exists for every install).
fn discover_in(dir: &Path, kind: DefinitionKind) -> Vec<InstalledService> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();
        let label = match kind {
            DefinitionKind::Launchd => file_name
                .strip_suffix(".plist")
                .filter(|l| *l == LEGACY_LABEL || l.starts_with(LABEL_PREFIX))
                .map(ToString::to_string),
            DefinitionKind::Systemd => {
                let name = file_name.strip_suffix(".service");
                match name {
                    Some("alien-operator") => Some(LEGACY_LABEL.to_string()),
                    Some(n) => n
                        .strip_prefix("alien-operator.")
                        .map(|slug| format!("{LABEL_PREFIX}{slug}")),
                    None => None,
                }
            }
        };
        let Some(label) = label else { continue };
        let command = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|contents| parse_definition_command(&contents));
        let data_dir = command
            .as_ref()
            .and_then(|c| arg_value(&c.args, "--data-dir").map(PathBuf::from))
            .unwrap_or_else(|| legacy_layout().data_dir);
        found.push(InstalledService {
            label,
            data_dir,
            command,
        });
    }
    found.sort_by(|a, b| a.label.cmp(&b.label));
    found
}

pub fn discover_services() -> Vec<InstalledService> {
    match native_definition_kind() {
        Some(kind) => discover_in(&definition_dir(kind), kind),
        None => Vec::new(),
    }
}

/// Pick the service a command is about.
pub fn select_service<'a>(
    services: &'a [InstalledService],
    name: Option<&str>,
) -> Result<&'a InstalledService> {
    let list = || {
        services
            .iter()
            .map(InstalledService::display_name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    if services.is_empty() {
        return Err(AlienError::new(service_error(
            "No operator service is installed on this machine.",
        )));
    }
    let Some(name) = name else {
        return match services {
            [only] => Ok(only),
            _ => Err(AlienError::new(service_error(format!(
                "Several operator services are installed ({}). Pass --name <deployment>.",
                list()
            )))),
        };
    };
    let wanted = sanitize_component(name);
    let matches: Vec<&InstalledService> = services
        .iter()
        .filter(|s| {
            s.deployment_id() == Some(name)
                || s.operator_name() == Some(name)
                || s.slug()
                    .is_some_and(|slug| slug == wanted || slug.ends_with(&format!("-{wanted}")))
        })
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(AlienError::new(service_error(format!(
            "No operator service matches '{name}'. Installed: {}.",
            list()
        )))),
        _ => Err(AlienError::new(service_error(format!(
            "'{name}' matches several operator services ({}). Use a longer name.",
            list()
        )))),
    }
}

// ---------------------------------------------------------------------------
// Service definitions we write (so they can log to a file)
// ---------------------------------------------------------------------------

fn systemd_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@+,".contains(c));
    if plain {
        return arg.to_string();
    }
    let mut quoted = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '$' => quoted.push_str("$$"),
            '%' => quoted.push_str("%%"),
            '\n' => quoted.push_str("\\n"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

pub fn systemd_unit(label: &str, program: &Path, args: &[OsString], log: &Path) -> String {
    let command = std::iter::once(program.to_string_lossy().to_string())
        .chain(args.iter().map(|a| a.to_string_lossy().to_string()))
        .map(|a| systemd_quote(&a))
        .collect::<Vec<_>>()
        .join(" ");
    let log = systemd_quote(&log.to_string_lossy());
    format!(
        "[Unit]\nDescription={label}\n\n[Service]\nExecStart={command}\nRestart=on-failure\nRestartSec=5\nUMask=0077\nStandardOutput=append:{log}\nStandardError=append:{log}\n\n[Install]\nWantedBy=multi-user.target\n"
    )
}

pub fn launchd_plist(label: &str, program: &Path, args: &[OsString], log: &Path) -> String {
    use plist::{Dictionary, Value};
    let mut dict = Dictionary::new();
    dict.insert("Label".into(), Value::String(label.to_string()));
    let mut command = vec![Value::String(program.to_string_lossy().to_string())];
    command.extend(
        args.iter()
            .map(|a| Value::String(a.to_string_lossy().to_string())),
    );
    dict.insert("ProgramArguments".into(), Value::Array(command));
    let mut keep_alive = Dictionary::new();
    keep_alive.insert("SuccessfulExit".into(), Value::Boolean(false));
    dict.insert("KeepAlive".into(), Value::Dictionary(keep_alive));
    dict.insert("RunAtLoad".into(), Value::Boolean(true));
    // Same as the service-manager default: installed, started explicitly.
    dict.insert("Disabled".into(), Value::Boolean(true));
    dict.insert("Umask".into(), Value::Integer(0o077.into()));
    let log = Value::String(log.to_string_lossy().to_string());
    dict.insert("StandardOutPath".into(), log.clone());
    dict.insert("StandardErrorPath".into(), log);
    let mut buffer = Vec::new();
    Value::Dictionary(dict)
        .to_writer_xml(&mut buffer)
        .expect("plist serializes");
    String::from_utf8(buffer).expect("plist is utf-8")
}

// ---------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------

pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOG_DIR).join(LOG_FILE)
}

/// Create the log directory and file (0700 / 0600) and rotate a large log to
/// `operator.log.1`. Runs at every install and start; the log never grows past
/// the cap plus whatever one run writes.
pub fn prepare_log_file(data_dir: &Path) -> Result<PathBuf> {
    let path = log_path(data_dir);
    let dir = path.parent().expect("log path has a parent");
    operator_store::create_private_dir(dir)?;
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let rotated = dir.join(format!("{LOG_FILE}.1"));
        std::fs::rename(&path, &rotated)
            .into_alien_error()
            .context(service_error(format!(
                "Failed to rotate {}",
                path.display()
            )))?;
        operator_store::set_mode(&rotated, 0o600)?;
    }
    if !path.exists() {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .into_alien_error()
            .context(service_error(format!(
                "Failed to create {}",
                path.display()
            )))?;
    }
    operator_store::set_mode(&path, 0o600)?;
    Ok(path)
}

fn tail_lines(contents: &str, lines: usize) -> String {
    let all: Vec<&str> = contents.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}

fn logs(args: &LogsArgs) -> Result<()> {
    let services = discover_services();
    let service = select_service(&services, args.selector.name.as_deref())?;
    let path = log_path(&service.data_dir);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let tail = tail_lines(&text, args.lines);
            if tail.is_empty() {
                output::info(&format!("{} is empty.", path.display()));
            } else {
                println!("{tail}");
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(AlienError::new(service_error(format!(
                "No log file at {}. Services installed by an earlier version do not write one; run the deploy command again to update the service.",
                path.display()
            ))))
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(AlienError::new(service_error(format!(
                "Cannot read {} (it is readable by root only). Re-run with sudo.",
                path.display()
            ))))
        }
        Err(e) => Err(e).into_alien_error().context(service_error(format!(
            "Failed to read {}",
            path.display()
        ))),
    }
}

// ---------------------------------------------------------------------------
// Public entry points used by up.rs and down.rs
// ---------------------------------------------------------------------------

/// Public entry point so `up.rs` can delegate service installation.
pub fn install_service(args: InstallArgs) -> Result<()> {
    install(args)
}

fn service_status(manager: &dyn ServiceManager, label: &str) -> Result<ServiceStatus> {
    manager
        .status(ServiceStatusCtx {
            label: parse_label(label),
        })
        .into_alien_error()
        .context(service_error("Failed to check service status"))
}

/// Services whose data directory is `data_dir`; with none recorded, the legacy one.
fn services_for_data_dir(data_dir: &str) -> Vec<InstalledService> {
    let wanted = Path::new(data_dir);
    discover_services()
        .into_iter()
        .filter(|s| s.data_dir == wanted)
        .collect()
}

/// Stop the service of this data directory when it is installed and running.
pub fn stop_service_if_running(data_dir: &str) -> Result<()> {
    let manager = get_manager()?;
    let services = services_for_data_dir(data_dir);
    if services.is_empty() {
        output::info("alien-operator service is not installed");
        return Ok(());
    }
    for service in &services {
        match service_status(manager.as_ref(), &service.label)? {
            ServiceStatus::Running => stop_label(manager.as_ref(), &service.label)?,
            ServiceStatus::Stopped(_) => {
                output::info("alien-operator service is already stopped");
            }
            ServiceStatus::NotInstalled => {
                output::info("alien-operator service is not installed");
            }
        }
    }
    Ok(())
}

/// Remove the service of this data directory when it is installed.
pub fn uninstall_service_if_installed(data_dir: &str) -> Result<()> {
    let manager = get_manager()?;
    let services = services_for_data_dir(data_dir);
    if services.is_empty() {
        output::info("alien-operator service is not installed");
        return Ok(());
    }
    for service in &services {
        uninstall_label(manager.as_ref(), &service.label)?;
    }
    Ok(())
}

/// Generate an encryption key (public for reuse from up.rs).
pub fn generate_encryption_key_public() -> String {
    generate_encryption_key()
}

// ---------------------------------------------------------------------------
// Migration of an install made under the old fixed label and directory
// ---------------------------------------------------------------------------

/// An installed service of `deployment_id` that is not the one `label` names:
/// it is replaced by the new service. Services of other deployments are left
/// alone. With the same label the install simply updates it in place.
fn replaced_install_for(
    deployment_id: &str,
    label: &str,
    services: &[InstalledService],
) -> Option<InstalledService> {
    services
        .iter()
        .find(|s| s.label != label && s.targets_deployment(deployment_id))
        .cloned()
}

/// Move the state of an old install from `from` into `to`. The old directory
/// is also the root that per-deployment directories live in, so only its own
/// entries move: never `to` and never another service's directory (`keep`).
/// Each entry is renamed on its own, so an interrupted move continues where it
/// stopped on the next run.
fn move_legacy_state(from: &Path, to: &Path, keep: &[PathBuf]) -> Result<()> {
    if from == to || !from.exists() {
        return Ok(());
    }
    let err = |what: String| service_error(format!("Failed to move the data directory ({what})"));
    operator_store::create_private_dir(to)?;
    let entries = std::fs::read_dir(from)
        .into_alien_error()
        .context(err(format!("read {}", from.display())))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path == to || keep.contains(&path) {
            continue;
        }
        let target = to.join(entry.file_name());
        if target.exists() {
            continue;
        }
        std::fs::rename(&path, &target)
            .into_alien_error()
            .context(err(format!("move {}", path.display())))?;
    }
    Ok(())
}

fn migrate_legacy_install(
    manager: &dyn ServiceManager,
    legacy: &InstalledService,
    new_data_dir: &Path,
    other_services: &[InstalledService],
) -> Result<()> {
    output::info(&format!(
        "Migrating the operator service installed by an earlier version ({}) to its own per-deployment service...",
        legacy.label
    ));
    let _ = manager.stop(ServiceStopCtx {
        label: parse_label(&legacy.label),
    });
    let keep: Vec<PathBuf> = other_services
        .iter()
        .filter(|s| !s.is_legacy())
        .map(|s| s.data_dir.clone())
        .collect();
    // Move every file first and remove the old service last: its definition is
    // what a later run finds to finish an interrupted move, so it must outlive
    // the move.
    move_legacy_state(&legacy.data_dir, new_data_dir, &keep)?;
    manager
        .uninstall(ServiceUninstallCtx {
            label: parse_label(&legacy.label),
        })
        .into_alien_error()
        .context(service_error(
            "Failed to remove the earlier operator service",
        ))
}

/// State files an old install keeps directly in the shared root.
const LEGACY_STATE_FILES: [&str; 5] = [
    "operator.db",
    "operator.db-wal",
    "operator.db-shm",
    "encryption-key",
    "sync-token",
];

/// An earlier run may have removed the old service and stopped before the
/// state moved. With no old service left, state files still in the shared root
/// can only be that run's: move them into the new directory (never over files
/// already there) so the deployment keeps its database and encryption key.
///
/// Only when the files are this deployment's: a move was started for it (its
/// database or key is already in the new directory), or an install tracked for
/// it still uses the shared root. Stray files of a removed or different
/// install are left alone.
fn finish_interrupted_move(
    root: &Path,
    to: &Path,
    deployment_id: &str,
    installed: &[InstalledService],
) -> Result<()> {
    if installed.iter().any(InstalledService::is_legacy) {
        return Ok(());
    }
    let move_started = ["operator.db", "encryption-key"]
        .iter()
        .any(|f| to.join(f).exists());
    let tracked_in_root = installed
        .iter()
        .any(|s| s.data_dir == root && s.targets_deployment(deployment_id));
    if !move_started && !tracked_in_root {
        return Ok(());
    }
    let pending: Vec<&str> = LEGACY_STATE_FILES
        .iter()
        .copied()
        .filter(|f| root.join(f).exists() && !to.join(f).exists())
        .collect();
    if pending.is_empty() || root == to {
        return Ok(());
    }
    operator_store::create_private_dir(to)?;
    for f in pending {
        std::fs::rename(root.join(f), to.join(f))
            .into_alien_error()
            .context(service_error(format!(
                "Failed to move {} into {}",
                root.join(f).display(),
                to.display()
            )))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn install(args: InstallArgs) -> Result<()> {
    output::header("Installing alien-operator service");

    require_root_for_service()?;

    let deployment = args
        .operator_name
        .as_deref()
        .or(args.deployment_id.as_deref());
    let installed = discover_services();
    let layout = match deployment {
        Some(deployment) => plan_layout(
            args.cli_name.as_deref(),
            deployment,
            args.deployment_id.as_deref(),
            args.data_dir.as_deref(),
            &installed,
        ),
        None => resolve_layout(None, None, args.data_dir.as_deref()),
    };
    let data_dir = layout.data_dir.clone();

    let manager = get_manager()?;
    operator_store::create_private_dir(Path::new(&default_service_data_dir()))?;

    // An install made under the old fixed label for this same deployment moves
    // to its own service first (its state moves into the new data directory).
    // Installs of other deployments are left alone.
    if let Some(deployment_id) = &args.deployment_id {
        if let Some(old) = replaced_install_for(deployment_id, &layout.label, &installed) {
            migrate_legacy_install(manager.as_ref(), &old, &data_dir, &installed)?;
        } else if !installed.iter().any(|s| s.label == layout.label) {
            finish_interrupted_move(
                Path::new(&default_service_data_dir()),
                &data_dir,
                deployment_id,
                &installed,
            )?;
        }
    }

    // The service runs a copy in its own root-owned directory, never a binary
    // from a user-writable path.
    operator_store::create_private_dir(&data_dir)?;
    let (binary_path, binary_sha) = match args.downloaded_binary {
        Some((sha, bytes)) => {
            let path = operator_store::store_binary(&data_dir, &sha, &bytes)?;
            (path, sha)
        }
        None => {
            let source = match args.binary {
                Some(p) => p,
                None => dev_operator_binary()?,
            };
            if !source.exists() {
                return Err(AlienError::new(service_error(format!(
                    "Binary not found: {}",
                    source.display()
                ))));
            }
            operator_store::store_binary_from_file(&data_dir, &source)?
        }
    };

    #[cfg(unix)]
    operator_store::verify_trusted_program(&data_dir, &binary_path, unsafe { libc::geteuid() })?;

    // The operator rejects `--sync-token`/`--encryption-key` (argv leak via
    // `ps` / `/proc`). Persist secrets to 0o600 files in the service's
    // data directory and pass `--*-file` paths in the service args. The
    // service runs as root, which owns these files.
    let sync_token_path = data_dir.join("sync-token");
    let encryption_key_path = data_dir.join("encryption-key");
    let encryption_key = resolve_encryption_key(args.encryption_key, &encryption_key_path)?;

    alien_core::file_utils::write_secret_file(&sync_token_path, args.sync_token.as_bytes())
        .into_alien_error()
        .context(service_error(format!(
            "Failed to write sync token to {}",
            sync_token_path.display()
        )))?;
    alien_core::file_utils::write_secret_file(&encryption_key_path, encryption_key.as_bytes())
        .into_alien_error()
        .context(service_error(format!(
            "Failed to write encryption key to {}",
            encryption_key_path.display()
        )))?;
    restrict_state_files(&data_dir);

    let public_endpoints_path = data_dir.join("public-endpoints.json");
    // A rerun without endpoints keeps the installed mappings; only an explicit
    // request clears them.
    let mut endpoints_in_use = args.public_endpoints.is_some();
    if let Some(public_endpoints) = &args.public_endpoints {
        let public_endpoints_json = serde_json::to_vec(public_endpoints)
            .into_alien_error()
            .context(service_error("Failed to serialize public endpoints"))?;
        std::fs::write(&public_endpoints_path, public_endpoints_json)
            .into_alien_error()
            .context(service_error(format!(
                "Failed to write public endpoints to {}",
                public_endpoints_path.display()
            )))?;
        operator_store::set_mode(&public_endpoints_path, 0o600)?;
    } else if args.clear_public_endpoints {
        if let Err(e) = std::fs::remove_file(&public_endpoints_path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                output::warn(&format!(
                    "Could not remove public endpoints file {}: {}",
                    public_endpoints_path.display(),
                    e
                ));
            }
        }
    } else {
        endpoints_in_use = public_endpoints_path.is_file();
    }

    let log = prepare_log_file(&data_dir)?;

    let mut service_args = vec![
        OsString::from("--service"),
        OsString::from("--platform"),
        OsString::from(&args.platform),
        OsString::from("--sync-url"),
        OsString::from(&args.sync_url),
        OsString::from("--sync-token-file"),
        OsString::from(&sync_token_path),
        OsString::from("--data-dir"),
        OsString::from(&data_dir),
        OsString::from("--encryption-key-file"),
        OsString::from(&encryption_key_path),
    ];
    if endpoints_in_use {
        service_args.push(OsString::from("--public-endpoints-file"));
        service_args.push(OsString::from(&public_endpoints_path));
    }
    if args.enable_local_debug {
        service_args.push(OsString::from("--enable-local-debug"));
    }
    if let Some(shell_command) = &args.local_debug_shell_command {
        service_args.push(OsString::from("--local-debug-shell-command"));
        service_args.push(OsString::from(shell_command));
    }
    if let Some(deployment_id) = &args.deployment_id {
        service_args.push(OsString::from("--deployment-id"));
        service_args.push(OsString::from(deployment_id));
    }
    if let Some(operator_name) = &args.operator_name {
        service_args.push(OsString::from("--operator-name"));
        service_args.push(OsString::from(operator_name));
    }

    let contents = match native_definition_kind() {
        Some(DefinitionKind::Systemd) => Some(systemd_unit(
            &layout.label,
            &binary_path,
            &service_args,
            &log,
        )),
        Some(DefinitionKind::Launchd) => Some(launchd_plist(
            &layout.label,
            &binary_path,
            &service_args,
            &log,
        )),
        None => None,
    };

    output::step(1, 3, &format!("Registering service ({})", layout.label));

    manager
        .install(ServiceInstallCtx {
            label: parse_label(&layout.label),
            program: binary_path.clone(),
            args: service_args,
            contents,
            username: None,
            working_directory: None,
            environment: None,
            autostart: true,
            restart_policy: RestartPolicy::OnFailure {
                delay_secs: Some(5),
            },
        })
        .into_alien_error()
        .context(service_error("Failed to install service"))?;

    output::step(2, 3, "Stopping existing service");

    // `install` updates the service definition and secret files, but an already
    // running service keeps its old argv and open state until it is restarted.
    // Ignore stop errors: first install has nothing to stop.
    let _ = manager.stop(ServiceStopCtx {
        label: parse_label(&layout.label),
    });

    output::step(3, 3, "Starting service");

    manager
        .start(ServiceStartCtx {
            label: parse_label(&layout.label),
        })
        .into_alien_error()
        .context(service_error("Failed to start service"))?;

    // The service now runs the new binary; older versions can go.
    operator_store::prune_old_binaries(&data_dir, &binary_sha);

    output::success("alien-operator service installed and started");
    output::info(&format!("  Service:    {}", layout.label));
    output::info(&format!("  Binary:     {}", binary_path.display()));
    output::info(&format!("  Data dir:   {}", data_dir.display()));
    output::info(&format!("  Log:        {}", log.display()));
    output::info(&format!("  Platform:   {}", args.platform));
    output::info(&format!("  Sync URL:   {}", args.sync_url));

    Ok(())
}

/// The data directory is root-only. Entries an earlier version created with a
/// wider mode (the database, its journal, key and token files) are tightened.
fn restrict_state_files(data_dir: &Path) {
    let _ = operator_store::set_mode(data_dir, 0o700);
    let Ok(entries) = std::fs::read_dir(data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let mode = if file_type.is_dir() { 0o700 } else { 0o600 };
        let _ = operator_store::set_mode(&entry.path(), mode);
    }
}

fn resolve_encryption_key(
    explicit_key: Option<String>,
    encryption_key_path: &Path,
) -> Result<String> {
    if let Some(key) = explicit_key {
        return Ok(key);
    }

    match std::fs::read_to_string(encryption_key_path) {
        Ok(key) => {
            let key = key.trim().to_string();
            if !key.is_empty() {
                return Ok(key);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            output::warn(&format!(
                "Could not read existing encryption key from {}: {}",
                encryption_key_path.display(),
                e
            ));
        }
    }

    Ok(generate_encryption_key())
}

fn start(selector: &ServiceSelector) -> Result<()> {
    let services = discover_services();
    let service = select_service(&services, selector.name.as_deref())?;
    let manager = get_manager()?;
    // Keep the log under its cap across restarts.
    let _ = prepare_log_file(&service.data_dir);
    manager
        .start(ServiceStartCtx {
            label: parse_label(&service.label),
        })
        .into_alien_error()
        .context(service_error("Failed to start service"))?;
    output::success("alien-operator service started");
    Ok(())
}

fn stop_label(manager: &dyn ServiceManager, label: &str) -> Result<()> {
    manager
        .stop(ServiceStopCtx {
            label: parse_label(label),
        })
        .into_alien_error()
        .context(service_error("Failed to stop service"))?;
    output::success("alien-operator service stopped");
    Ok(())
}

fn stop(selector: &ServiceSelector) -> Result<()> {
    let services = discover_services();
    let service = select_service(&services, selector.name.as_deref())?;
    let manager = get_manager()?;
    stop_label(manager.as_ref(), &service.label)
}

fn status(selector: &ServiceSelector) -> Result<()> {
    output::header("alien-operator service status");

    let services = discover_services();
    let shown: Vec<&InstalledService> = match selector.name.as_deref() {
        Some(name) => vec![select_service(&services, Some(name))?],
        None => services.iter().collect(),
    };
    if shown.is_empty() {
        output::info("  Status: not installed");
        return Ok(());
    }
    let manager = get_manager().ok();
    for service in shown {
        output::info(&format!("  Service:  {}", service.display_name()));
        output::info(&format!("  Label:    {}", service.label));
        output::info(&format!("  Data dir: {}", service.data_dir.display()));
        if let Some(command) = &service.command {
            output::info(&format!("  Binary:   {}", command.program));
        }
        output::info(&format!(
            "  Log:      {}",
            log_path(&service.data_dir).display()
        ));

        let manager_state = manager
            .as_ref()
            .and_then(|m| service_status(m.as_ref(), &service.label).ok());
        let lock_path = service.data_dir.join("operator.lock");
        let running = match manager_state {
            Some(ServiceStatus::Running) => Some(true),
            Some(ServiceStatus::Stopped(_)) => Some(false),
            _ if lock_path.exists() => Some(try_check_running(&lock_path)),
            _ => None,
        };
        match running {
            Some(true) => output::info("  Status:   running"),
            Some(false) => output::info("  Status:   stopped"),
            None => output::info("  Status:   installed, never started"),
        }

        // Show panic log if present
        let panic_log = service.data_dir.join("panic.log");
        if let Ok(content) = std::fs::read_to_string(&panic_log) {
            if let Some(last) = content.lines().last() {
                output::warn(&format!("  Last panic: {}", last));
            }
        }
    }

    Ok(())
}

fn uninstall_label(manager: &dyn ServiceManager, label: &str) -> Result<()> {
    // Stop first (ignore errors if not running)
    let _ = manager.stop(ServiceStopCtx {
        label: parse_label(label),
    });

    manager
        .uninstall(ServiceUninstallCtx {
            label: parse_label(label),
        })
        .into_alien_error()
        .context(service_error("Failed to uninstall service"))?;

    output::success("alien-operator service uninstalled");
    Ok(())
}

fn uninstall(selector: &ServiceSelector) -> Result<()> {
    let services = discover_services();
    let service = select_service(&services, selector.name.as_deref())?;
    let manager = get_manager()?;
    uninstall_label(manager.as_ref(), &service.label)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `ALIEN_OPERATOR_BINARY`, when set: an explicit override that must exist.
pub fn operator_binary_override() -> Result<Option<PathBuf>> {
    match std::env::var("ALIEN_OPERATOR_BINARY") {
        Ok(env_path) => {
            let p = PathBuf::from(&env_path);
            if p.exists() {
                Ok(Some(p))
            } else {
                Err(AlienError::new(service_error(format!(
                    "ALIEN_OPERATOR_BINARY set to '{}' but file not found",
                    env_path
                ))))
            }
        }
        Err(_) => Ok(None),
    }
}

/// Development lookups, used only when the CLI carries no download URL: PATH,
/// `./target`, `~/.alien/bin` and the usual install locations.
pub fn dev_operator_binary_lookup() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "alien-operator.exe"
    } else {
        "alien-operator"
    };
    if let Ok(path) = which::which(name) {
        return Some(path);
    }

    for profile in &["release", "debug"] {
        let local = PathBuf::from(format!("target/{}/alien-operator", profile));
        if local.exists() {
            return Some(std::fs::canonicalize(&local).unwrap_or(local));
        }
    }

    if let Some(home) = dirs::home_dir() {
        let alien_bin = home.join(".alien").join("bin").join("alien-operator");
        if alien_bin.exists() {
            return Some(alien_bin);
        }
    }

    let common_paths = if cfg!(windows) {
        vec![r"C:\Program Files\alien\alien-operator.exe"]
    } else {
        vec!["/usr/local/bin/alien-operator", "/usr/bin/alien-operator"]
    };
    common_paths
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

/// Binary for `operator install` without `--binary`: the override, then the dev lookups.
fn dev_operator_binary() -> Result<PathBuf> {
    if let Some(path) = operator_binary_override()? {
        return Ok(path);
    }
    dev_operator_binary_lookup().ok_or_else(|| {
        AlienError::new(service_error(
            "alien-operator binary not found. Set ALIEN_OPERATOR_BINARY=/path/to/alien-operator, \
             build with 'cargo build -p alien-operator', or install it first.",
        ))
    })
}

fn generate_encryption_key() -> String {
    use std::fmt::Write;
    let mut key = String::with_capacity(64);
    for _ in 0..32 {
        let byte: u8 = rand_byte();
        write!(&mut key, "{:02x}", byte).unwrap();
    }
    key
}

fn rand_byte() -> u8 {
    // Use getrandom for cryptographic randomness
    let mut buf = [0u8; 1];
    getrandom::getrandom(&mut buf).expect("failed to generate random bytes");
    buf[0]
}

#[cfg(unix)]
fn try_check_running(lock_path: &PathBuf) -> bool {
    use std::os::unix::io::AsRawFd;

    let Ok(file) = std::fs::File::open(lock_path) else {
        return false;
    };
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        // We got the lock — nobody else holds it, so operator is NOT running
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        // Couldn't get lock — operator IS running
        true
    }
}

#[cfg(windows)]
fn try_check_running(lock_path: &PathBuf) -> bool {
    use fs2::FileExt;

    let Ok(file) = std::fs::File::open(lock_path) else {
        return false;
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn test_generate_encryption_key_length() {
        let key = generate_encryption_key();
        assert_eq!(key.len(), 64, "encryption key should be 64 hex chars");
    }

    #[test]
    fn test_generate_encryption_key_is_hex() {
        let key = generate_encryption_key();
        assert!(
            key.chars().all(|c| c.is_ascii_hexdigit()),
            "encryption key should contain only hex chars"
        );
    }

    #[test]
    fn test_generate_encryption_key_unique() {
        let key1 = generate_encryption_key();
        let key2 = generate_encryption_key();
        assert_ne!(key1, key2, "two generated keys should differ");
    }

    #[test]
    fn test_resolve_encryption_key_reuses_existing_file() {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let key_path = dir.path().join("encryption-key");
        let existing_key = "a".repeat(64);
        std::fs::write(&key_path, format!("{existing_key}\n")).expect("key file should be written");

        let resolved =
            resolve_encryption_key(None, &key_path).expect("key should resolve from file");

        assert_eq!(resolved, existing_key);
    }

    #[test]
    fn test_resolve_encryption_key_prefers_explicit_key() {
        let dir = tempfile::tempdir().expect("temp dir should be created");
        let key_path = dir.path().join("encryption-key");
        std::fs::write(&key_path, "a".repeat(64)).expect("key file should be written");
        let explicit_key = "b".repeat(64);

        let resolved = resolve_encryption_key(Some(explicit_key.clone()), &key_path)
            .expect("explicit key should resolve");

        assert_eq!(resolved, explicit_key);
    }

    #[test]
    fn labels_parse() {
        for label in [LEGACY_LABEL, &layout_for("acme-cli", "prod").label] {
            assert_eq!(parse_label(label).to_string(), label);
        }
    }

    #[test]
    fn label_and_data_dir_are_per_cli_and_deployment() {
        let a = layout_for("Acme CLI", "Prod_East");
        assert_eq!(a.label, "dev.alien.operator.acme-cli-prod-east");
        assert_eq!(
            a.data_dir,
            Path::new(&default_service_data_dir()).join("acme-cli-prod-east")
        );
        // Two vendors' CLIs, or two deployments, never share a service.
        assert_ne!(a, layout_for("other", "Prod_East"));
        assert_ne!(a, layout_for("Acme CLI", "staging"));
    }

    #[test]
    fn long_and_odd_names_stay_unique_and_safe() {
        let long_a = layout_for("acme", &"x".repeat(80));
        let long_b = layout_for("acme", &format!("{}y", "x".repeat(80)));
        assert!(long_a.label.len() <= LABEL_PREFIX.len() + MAX_SLUG_LEN);
        assert_ne!(long_a, long_b);
        let odd = service_slug("../..", "a/b\\c");
        assert!(odd.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert_eq!(service_slug("", ""), "operator");
    }

    #[test]
    fn layout_without_a_deployment_is_the_legacy_one() {
        assert_eq!(resolve_layout(None, None, None), legacy_layout());
        let custom = resolve_layout(Some("c"), Some("d"), Some("/tmp/x"));
        assert_eq!(custom.label, "dev.alien.operator.c-d");
        assert_eq!(custom.data_dir, PathBuf::from("/tmp/x"));
    }

    #[test]
    fn unsupported_hosts_get_a_clear_error() {
        for (os, arch) in [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "aarch64"),
        ] {
            assert!(check_local_host_supported_for(os, arch).is_ok());
        }
        let intel_mac = check_local_host_supported_for("macos", "x86_64").unwrap_err();
        assert!(intel_mac.to_string().contains(
            "The Local platform supports macOS on Apple Silicon and Linux x64/arm64; this machine is macos/x86_64."
        ));
        assert!(check_local_host_supported_for("windows", "x86_64")
            .unwrap_err()
            .to_string()
            .contains("this machine is windows/x86_64"));
    }

    #[test]
    fn root_hint_names_sudo_and_hides_secrets() {
        let message = root_required_message(&strings(&[
            "/usr/local/bin/acme-cli",
            "deploy",
            "--token",
            "ax_secret",
            "--sync-token=ax_other",
            "--platform",
            "local",
        ]));
        assert!(message.starts_with(
            "Installing the operator as a system service needs root. Re-run with sudo: sudo -E acme-cli deploy"
        ));
        assert!(message.contains("--platform local"));
        assert!(!message.contains("ax_secret") && !message.contains("ax_other"));
    }

    fn installed(label: &str, deployment_id: &str, data_dir: &str) -> InstalledService {
        InstalledService {
            label: label.to_string(),
            data_dir: PathBuf::from(data_dir),
            command: Some(DefinitionCommand {
                program: "/x/alien-operator".into(),
                args: strings(&["--data-dir", data_dir, "--deployment-id", deployment_id]),
            }),
        }
    }

    #[test]
    fn only_the_install_of_the_same_deployment_is_replaced() {
        let legacy = installed(LEGACY_LABEL, "dep_1", "/var/lib/alien-operator");
        let other = installed(
            "dev.alien.operator.acme-b",
            "dep_2",
            "/var/lib/alien-operator/acme-b",
        );
        let services = vec![legacy.clone(), other.clone()];
        let new_label = "dev.alien.operator.acme-a";
        assert_eq!(
            replaced_install_for("dep_1", new_label, &services),
            Some(legacy)
        );
        // A redeploy of another deployment leaves the old install alone.
        assert_eq!(replaced_install_for("dep_9", new_label, &services), None);
        // An install of the same deployment under another per-deployment label
        // (for example from a differently named CLI) is replaced too.
        assert_eq!(
            replaced_install_for("dep_2", new_label, &services),
            Some(other.clone())
        );
        // The same label is updated in place, not replaced.
        assert_eq!(
            replaced_install_for("dep_2", "dev.alien.operator.acme-b", &services),
            None
        );
    }

    #[test]
    fn redeploy_without_data_dir_keeps_the_installed_dir() {
        let custom = installed("dev.alien.operator.acme-a", "dep_1", "/srv/operator-a");
        let legacy = installed(LEGACY_LABEL, "dep_2", "/var/lib/alien-operator");
        let services = vec![custom, legacy];
        let kept = plan_layout(Some("acme"), "a", Some("dep_1"), None, &services);
        assert_eq!(kept.data_dir, PathBuf::from("/srv/operator-a"));
        // An explicit directory wins.
        let explicit = plan_layout(Some("acme"), "a", Some("dep_1"), Some("/srv/x"), &services);
        assert_eq!(explicit.data_dir, PathBuf::from("/srv/x"));
        // A legacy install moves to the default per-deployment directory.
        let migrated = plan_layout(Some("acme"), "b", Some("dep_2"), None, &services);
        assert_eq!(
            migrated.data_dir,
            PathBuf::from("/var/lib/alien-operator/acme-b")
        );
        // A deployment with no install gets the default.
        let fresh = plan_layout(Some("acme"), "c", Some("dep_3"), None, &services);
        assert_eq!(
            fresh.data_dir,
            PathBuf::from("/var/lib/alien-operator/acme-c")
        );
    }

    #[test]
    fn systemd_unit_roundtrips_and_logs_to_a_file() {
        let args = os_args(&[
            "--service",
            "--operator-name",
            "my deploy",
            "--deployment-id",
            "dep_1",
        ]);
        let unit = systemd_unit(
            "dev.alien.operator.acme-x",
            Path::new("/var/lib/alien-operator/acme-x/bin/abc/alien-operator"),
            &args,
            Path::new("/var/lib/alien-operator/acme-x/logs/operator.log"),
        );
        assert!(
            unit.contains("StandardOutput=append:/var/lib/alien-operator/acme-x/logs/operator.log")
        );
        assert!(unit.contains("StandardError=append:"));
        assert!(unit.contains("UMask=0077"));
        let command = parse_definition_command(&unit).unwrap();
        assert_eq!(
            command.program,
            "/var/lib/alien-operator/acme-x/bin/abc/alien-operator"
        );
        assert_eq!(
            arg_value(&command.args, "--operator-name"),
            Some("my deploy")
        );
        assert!(definition_targets_deployment(&command, "dep_1"));
        assert!(!definition_targets_deployment(&command, "dep_2"));
    }

    #[test]
    fn launchd_plist_roundtrips_and_logs_to_a_file() {
        let args = os_args(&[
            "--service",
            "--data-dir",
            "/var/lib/alien-operator/acme-x",
            "--deployment-id",
            "dep_1",
        ]);
        let plist = launchd_plist(
            "dev.alien.operator.acme-x",
            Path::new("/var/lib/alien-operator/acme-x/bin/abc/alien-operator"),
            &args,
            Path::new("/var/lib/alien-operator/acme-x/logs/operator.log"),
        );
        assert!(plist.contains("<key>StandardOutPath</key>"));
        assert!(plist.contains("<key>StandardErrorPath</key>"));
        let command = parse_definition_command(&plist).unwrap();
        assert_eq!(
            command.program,
            "/var/lib/alien-operator/acme-x/bin/abc/alien-operator"
        );
        assert_eq!(
            arg_value(&command.args, "--data-dir"),
            Some("/var/lib/alien-operator/acme-x")
        );
        assert!(definition_targets_deployment(&command, "dep_1"));
    }

    #[test]
    fn old_style_unit_without_logging_is_still_read() {
        let unit = "[Unit]\nDescription=alien-operator\n[Service]\nExecStart=/usr/local/bin/alien-operator --service --data-dir /var/lib/alien-operator --deployment-id dep_1\nRestart=on-failure\n";
        let command = parse_definition_command(unit).unwrap();
        assert_eq!(command.program, "/usr/local/bin/alien-operator");
        assert!(definition_targets_deployment(&command, "dep_1"));
    }

    #[test]
    fn discovery_finds_old_and_new_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let old_unit = "[Service]\nExecStart=/b/alien-operator --data-dir /var/lib/alien-operator --deployment-id dep_1\n";
        let new_unit = "[Service]\nExecStart=/b/alien-operator --data-dir /var/lib/alien-operator/acme-two --deployment-id dep_2\n";
        std::fs::write(dir.path().join("alien-operator.service"), old_unit).unwrap();
        std::fs::write(dir.path().join("alien-operator.acme-two.service"), new_unit).unwrap();
        std::fs::write(dir.path().join("unrelated.service"), new_unit).unwrap();
        let found = discover_in(dir.path(), DefinitionKind::Systemd);
        let labels: Vec<_> = found.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            ["dev.alien.operator", "dev.alien.operator.acme-two"]
        );
        assert_eq!(
            found[1].data_dir,
            PathBuf::from("/var/lib/alien-operator/acme-two")
        );

        let plist_dir = tempfile::tempdir().unwrap();
        for label in [
            LEGACY_LABEL,
            "dev.alien.operator.acme-two",
            "com.other.thing",
        ] {
            std::fs::write(plist_dir.path().join(format!("{label}.plist")), "").unwrap();
        }
        let found = discover_in(plist_dir.path(), DefinitionKind::Launchd);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|s| s.is_legacy()));
    }

    #[test]
    fn service_selection() {
        let services = vec![
            installed(LEGACY_LABEL, "dep_1", "/var/lib/alien-operator"),
            installed(
                "dev.alien.operator.acme-prod",
                "dep_2",
                "/var/lib/alien-operator/acme-prod",
            ),
        ];
        assert!(select_service(&[], None).is_err());
        assert_eq!(
            select_service(&services[..1], None).unwrap().label,
            LEGACY_LABEL
        );
        // Several installed: a name is required.
        assert!(select_service(&services, None).is_err());
        assert_eq!(
            select_service(&services, Some("prod")).unwrap().label,
            "dev.alien.operator.acme-prod"
        );
        assert_eq!(
            select_service(&services, Some("dep_1")).unwrap().label,
            LEGACY_LABEL
        );
        assert!(select_service(&services, Some("nope")).is_err());
    }

    #[test]
    fn migration_moves_only_the_old_installs_own_state() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("alien-operator");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("encryption-key"), "k").unwrap();
        std::fs::write(from.join("operator.db"), "db").unwrap();
        // Another deployment's service lives under the same root.
        let other = from.join("acme-other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("operator.db"), "other").unwrap();

        let to = from.join("acme-prod");
        move_legacy_state(&from, &to, &[other.clone()]).unwrap();

        assert_eq!(
            std::fs::read_to_string(to.join("encryption-key")).unwrap(),
            "k"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("operator.db")).unwrap(),
            "db"
        );
        assert!(!from.join("encryption-key").exists());
        // The other service's directory is untouched and not nested into ours.
        assert_eq!(
            std::fs::read_to_string(other.join("operator.db")).unwrap(),
            "other"
        );
        assert!(!to.join("acme-other").exists());
        // A second run changes nothing.
        move_legacy_state(&from, &to, &[other]).unwrap();
        assert!(to.join("operator.db").exists());
    }

    #[test]
    fn interrupted_migration_continues_and_never_overwrites() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("alien-operator");
        let to = from.join("acme-prod");
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("encryption-key"), "moved").unwrap();
        std::fs::write(from.join("encryption-key"), "stale").unwrap();
        std::fs::write(from.join("operator.db"), "db").unwrap();
        move_legacy_state(&from, &to, &[]).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.join("encryption-key")).unwrap(),
            "moved"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("operator.db")).unwrap(),
            "db"
        );
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private_and_rotated() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = prepare_log_file(dir.path()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.set_len(MAX_LOG_BYTES + 1).unwrap();
        let path = prepare_log_file(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert!(path.parent().unwrap().join("operator.log.1").exists());
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail_lines("a\nb", 10), "a\nb");
    }

    #[test]
    fn a_partial_move_is_finished_by_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("root");
        let to = from.join("acme-a");
        std::fs::create_dir_all(&to).unwrap();
        // The earlier run moved the key, then stopped.
        std::fs::write(to.join("encryption-key"), "k").unwrap();
        std::fs::write(from.join("operator.db"), "db").unwrap();
        std::fs::write(from.join("sync-token"), "t").unwrap();
        // The old service still exists: the install migrates it, so this step leaves it alone.
        let legacy = installed(LEGACY_LABEL, "dep_1", from.to_str().unwrap());
        finish_interrupted_move(&from, &to, "dep_1", &[legacy]).unwrap();
        assert!(from.join("operator.db").exists());
        // The old service is gone: the rest moves, the key already there stays.
        std::fs::write(from.join("encryption-key"), "stale").unwrap();
        finish_interrupted_move(&from, &to, "dep_1", &[]).unwrap();
        for f in ["operator.db", "sync-token"] {
            assert!(to.join(f).exists() && !from.join(f).exists());
        }
        assert_eq!(
            std::fs::read_to_string(to.join("encryption-key")).unwrap(),
            "k"
        );
        // A rerun with nothing left does nothing.
        finish_interrupted_move(&from, &to, "dep_1", &[]).unwrap();
    }

    #[test]
    fn a_fresh_deployment_does_not_take_stray_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("root");
        let to = from.join("acme-b");
        std::fs::create_dir_all(&from).unwrap();
        for f in ["operator.db", "encryption-key", "sync-token"] {
            std::fs::write(from.join(f), "other").unwrap();
        }
        finish_interrupted_move(&from, &to, "dep_2", &[]).unwrap();
        for f in ["operator.db", "encryption-key", "sync-token"] {
            assert!(from.join(f).exists());
            assert!(!to.join(f).exists());
        }
    }
}
