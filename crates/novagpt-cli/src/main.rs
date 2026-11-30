//! Independent NovaGPT command-line entrypoint.
mod chrome;
mod clipboard;
mod connection;
mod driver;
mod i18n;
mod logging;
mod ngrok_install;
mod provisioning_cli;
mod sessions;
mod settings;
mod token;
mod tui;
mod tunnel;

#[cfg(windows)]
use clap::ValueEnum;
use clap::{Parser, Subcommand};
use novagpt_agents::{AgentManager, ChatGptBackend};
use novagpt_browser::{BrowserBridge, ChatGptBrowser};
use novagpt_core::WorkspaceRegistry;
use novagpt_mcp::NovaExtras;
#[cfg(windows)]
use novagpt_vm::windows_direct::GuestCredential;
#[cfg(windows)]
use novagpt_vm::windows_hyperv::{HostGuestOs, HostIsoRequest};
use novagpt_vm::{
    VmCreate, VmManager, image_promotion::VmPromoteRequest, windows_guest::WindowsGuestExecRequest,
    windows_unattend::WindowsInstallRequest,
};
use settings::LocalSettings;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

#[derive(Parser)]
#[command(
    name = "novagpt",
    version,
    about = "NovaGPT — independent Rust MCP coding server"
)]
struct Cli {
    /// Workspace directory (defaults to the current working directory).
    #[arg(long, default_value = ".")]
    root: PathBuf,
    /// Launch interactive Ratatui setup for the selected workspace.
    #[arg(long)]
    setup: bool,
    /// Optional read-only NovaGPT workspace folder to import connection settings from.
    #[arg(long)]
    novagpt_source: Option<PathBuf>,
    /// Extra explicitly approved workspace root; repeatable.
    #[arg(long = "allow-root")]
    allow_root: Vec<PathBuf>,
    /// Explicit NovaGPT VM storage path; overrides local settings.
    #[arg(long)]
    vm_home: Option<PathBuf>,
    /// Dedicated Chrome executable; otherwise detect Google Chrome automatically.
    #[arg(long)]
    chatgpt_chrome: Option<PathBuf>,
    /// Dedicated browser profile path; never reuse a personal browser profile.
    #[arg(long)]
    chatgpt_profile: Option<PathBuf>,
    /// Optionally restrict local browser navigation to this exact HTTP origin.
    /// Without it, localhost, 127.0.0.1 and [::1] work on any port.
    #[arg(long)]
    browser_dev_origin: Option<String>,
    /// Opt in to an already-running, separate local Chrome CDP endpoint; never uses the ChatGPT subagent Chrome.
    #[arg(long, requires = "browser_bridge_origin")]
    browser_bridge_port: Option<u16>,
    /// Explicit HTTPS origin authorized for read-only tab access; never permits other origins.
    #[arg(long, requires = "browser_bridge_port")]
    browser_bridge_origin: Option<String>,
    /// Diagnostic text style on stderr: human or compact LLM-readable text. Never JSON.
    #[arg(long, value_parser = ["human", "llm"], default_value = "human")]
    log_format: String,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open ordinary Chrome for manual ChatGPT login using NovaGPT's own profile.
    /// No CDP or automation flags are enabled. Close Chrome before starting agents.
    BrowserLogin,
    /// Inspect safe workspace information and enabled configuration without launching optional services.
    Doctor {
        /// Emit machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Summarize a bounded and guarded workspace file inventory.
    Inspect {
        #[arg(long, default_value_t = 300)]
        max_entries: usize,
        #[arg(long)]
        json: bool,
    },
    /// Verify an authenticated MCP initialize against the local loopback HTTP endpoint.
    ConnectionTest {
        /// Explicit HTTP port, otherwise the configured workspace port.
        #[arg(long)]
        port: Option<u16>,
        /// Emit bounded machine-readable result.
        #[arg(long)]
        json: bool,
    },
    #[cfg(all(debug_assertions, any(unix, windows)))]
    /// Explicitly request a rebuild/restart of the supervised development server.
    /// Uses authenticated loopback MCP, not the supervisor socket directly.
    DebugRestart {
        /// Explicit HTTP port, otherwise the configured workspace port.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Show safe Git status without a raw diff or a repository write.
    Review {
        #[arg(long)]
        json: bool,
    },
    /// Run the MCP server over stdin/stdout (for MCP clients).
    Stdio,
    /// Start a token-protected Streamable HTTP MCP server on loopback.
    Http {
        /// Explicit port overrides the workspace's saved port.
        #[arg(long)]
        port: Option<u16>,
        /// Explicitly expose token-protected MCP HTTP through an owned ngrok process.
        #[arg(long, conflicts_with = "no_ngrok")]
        ngrok: bool,
        /// Disable ngrok even if imported workspace settings enable it.
        #[arg(long)]
        no_ngrok: bool,
        /// Optional stable ngrok hostname (must already be available to your account).
        #[arg(long, requires = "ngrok")]
        ngrok_domain: Option<String>,
    },
    /// Explicitly reveal the protected ChatGPT connector URL of a running ngrok tunnel.
    /// Never copies to clipboard or writes it to a log.
    ConnectorUrl {
        #[arg(long)]
        port: Option<u16>,
    },
    /// Manage NovaGPT's native Chrome and ChromeDriver runtime.
    ChromeDriver {
        #[command(subcommand)]
        action: DriverCommand,
    },
    /// Manage the shared per-user MCP HTTP token.
    Token {
        #[command(subcommand)]
        action: TokenCommand,
    },
    /// Inspect the per-workspace persistent metadata-only audit without opening a server.
    Logs {
        #[command(subcommand)]
        action: LogsCommand,
    },
    /// Read the private, metadata-only usage profiler report.
    Usage {
        #[command(subcommand)]
        action: UsageCommand,
    },
    /// Save an explicitly chosen NovaGPT-owned VM store for future MCP and TUI sessions.
    VmSetHome {
        #[arg(long)]
        path: PathBuf,
    },
    /// Import an approved qcow2/VHDX disk to NovaGPT's owned VM image store.
    VmImport {
        #[arg(long)]
        name: String,
        #[arg(long)]
        source: PathBuf,
        #[arg(long, default_value_t = 2)]
        cpus: u8,
        #[arg(long, default_value_t = 4096)]
        memory_mb: u32,
        /// Use Linux UEFI firmware for a compatible cloud or installed image.
        #[arg(long)]
        uefi: bool,
    },
    /// Generate validated installer answer files into a new private local directory.
    VmRenderProfile {
        #[arg(long, value_enum)]
        os: provisioning_cli::InstallerOs,
        #[arg(long, default_value = "nova")]
        username: String,
        #[arg(long, default_value = "novagpt-guest")]
        hostname: String,
        #[arg(long, value_enum)]
        erase_guest_disk: Option<provisioning_cli::Disk>,
        #[arg(long)]
        password_hash_file: Option<PathBuf>,
        #[arg(long)]
        ssh_public_key: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Prepare a unique NoCloud seed ISO for a trusted preinstalled cloud image.
    VmCloudSeed {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "nova")]
        username: String,
        #[arg(long, default_value = "novagpt-cloud")]
        hostname: String,
        #[arg(long)]
        ssh_public_key: PathBuf,
    },
    /// Remaster a trusted Ubuntu Server 24.04+ installer ISO on Linux.
    #[cfg(target_os = "linux")]
    VmPrepareUbuntu {
        #[arg(long)]
        name: String,
        #[arg(long)]
        iso: PathBuf,
        #[arg(long, default_value = "nova")]
        username: String,
        #[arg(long)]
        password_hash_file: PathBuf,
    },
    /// Copy a human-approved local ISO into NovaGPT's isolated boot media registry.
    VmImportIso {
        #[arg(long)]
        name: String,
        #[arg(long)]
        source: PathBuf,
    },
    /// Generate a fresh, human-approved sparse qcow2 blank installation base.
    VmInitBase {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 80)]
        disk_gib: u32,
        #[arg(long, default_value_t = 4)]
        cpus: u8,
        #[arg(long, default_value_t = 8192)]
        memory_mb: u32,
        /// Use legacy BIOS instead of default Linux UEFI.
        #[arg(long)]
        legacy: bool,
    },
    /// Flatten a powered-off ISO installer into a separate reusable approved base.
    VmPromoteIso {
        #[arg(long)]
        installer: String,
        #[arg(long)]
        image: String,
        /// On Hyper-V, wait up to this many seconds for a graceful guest shutdown.
        #[cfg(windows)]
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=7200))]
        wait_secs: u64,
    },
    /// Start a disposable copy-on-write fork from an approved base image.
    VmFork {
        #[arg(long)]
        image: String,
        #[arg(long)]
        cpus: Option<u8>,
        #[arg(long)]
        memory_mb: Option<u32>,
        /// QEMU NIC: nat, none, listen:SEGMENT or connect:SEGMENT (repeatable).
        #[arg(long = "network")]
        networks: Vec<String>,
        /// Enable private guest VNC display socket.
        #[arg(long)]
        display: bool,
        /// Disable virtio guest-agent channel for this fork.
        #[arg(long)]
        no_guest_agent: bool,
        /// Optional human-approved ISO name to boot in the disposable fork.
        #[arg(long)]
        installer_iso: Option<String>,
    },
    /// Start a previously stopped disposable fork.
    VmForkStart {
        #[arg(long)]
        id: String,
    },
    /// Stop only a disposable fork owned by the active server process.
    VmForkStop {
        #[arg(long)]
        id: String,
        /// Explicitly terminate a guest that does not power off through ACPI.
        #[arg(long)]
        force: bool,
    },
    /// Detach installer ISO after installing an OS; the fork must be stopped.
    VmForkEjectIso {
        #[arg(long)]
        id: String,
    },
    /// Create/list/restore/delete/promote offline test-environment snapshots.
    VmForkSnapshot {
        #[arg(long)]
        id: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        name: Option<String>,
        /// New immutable approved base image when action=promote.
        #[arg(long)]
        image: Option<String>,
    },
    /// List owned VM forks and registered persistent guests with current state.
    VmList,
    /// Read the status of an owned disposable fork.
    VmForkStatus {
        #[arg(long)]
        id: String,
    },
    /// Remove only an owned disposable fork and its writable disk.
    VmForkDestroy {
        #[arg(long)]
        id: String,
    },
    /// Provision a disposable Windows 11 guest from a local installer ISO.
    VmInstallWindows {
        #[arg(long)]
        name: String,
        #[arg(long)]
        iso: PathBuf,
        #[arg(long, default_value = "AceTester")]
        username: String,
        #[arg(long, default_value_t = 4)]
        cpus: u8,
        #[arg(long, default_value_t = 16_384)]
        memory_mb: u32,
        #[arg(long, default_value_t = 80)]
        disk_gib: u32,
    },
    /// Execute inside an owned Hyper-V Windows fork using an ephemeral
    /// credential from the NOVAGPT_VM_PASSWORD environment variable.
    #[cfg(windows)]
    VmGuestExec {
        #[arg(long)]
        id: String,
        #[arg(long)]
        username: String,
        #[arg(long)]
        program: String,
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long, default_value_t = 30_000)]
        timeout_ms: u64,
    },
    /// Attach NAT networking to an owned Windows installer after offline OOBE.
    VmEnableWindowsNetwork {
        #[arg(long)]
        name: String,
    },
    /// Create a checkpoint of a powered-off Windows test guest.
    VmSnapshotWindows {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "baseline")]
        snapshot: String,
    },
    /// Provision an isolated Hyper-V guest (Windows/Ubuntu unattended, Linux manual).
    #[cfg(windows)]
    VmInstallIso {
        #[arg(long)]
        name: String,
        #[arg(long)]
        iso: PathBuf,
        #[arg(long, value_enum)]
        os: VmIsoOs,
        /// Local console username; Ubuntu defaults to nova.
        #[arg(long)]
        username: Option<String>,
        #[arg(long, default_value_t = 4)]
        cpus: u8,
        #[arg(long, default_value_t = 8192)]
        memory_mb: u32,
        #[arg(long, default_value_t = 80)]
        disk_gib: u32,
    },
    /// Inspect an owned Hyper-V ISO guest.
    #[cfg(windows)]
    VmIsoStatus {
        #[arg(long)]
        name: String,
    },
    /// Boot an owned powered-off installer; DVD boot may erase the guest disk.
    #[cfg(windows)]
    VmIsoBoot {
        #[arg(long)]
        name: String,
        /// Explicitly reinstall from the recorded DVD; otherwise boot disk only.
        #[arg(long)]
        retry_install: bool,
        /// Explicit trusted replacement ISO for legacy or ejected installation media.
        #[arg(long, requires = "retry_install")]
        iso: Option<PathBuf>,
    },
    /// Checkpoint an owned, powered-off Hyper-V ISO guest.
    #[cfg(windows)]
    VmIsoSnapshot {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "baseline")]
        snapshot: String,
    },
    /// Execute a program inside an owned Linux-hosted Windows guest through QEMU Guest Agent.
    VmExecWindows {
        #[arg(long)]
        name: String,
        /// Absolute path to executable inside the Windows guest.
        #[arg(long)]
        program: String,
        /// Repeat --arg for each argument; does not use a host shell.
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
    },
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, ValueEnum)]
enum VmIsoOs {
    Windows,
    Linux,
    Ubuntu,
}

#[derive(Subcommand)]
enum DriverCommand {
    /// Report the installed ChromeDriver without downloading anything.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Download, verify and patch a ChromeDriver matching the installed Chrome.
    Install {
        /// Optional Chrome milestone (for example 156); defaults to the installed Chrome.
        #[arg(long)]
        milestone: Option<u32>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Reveal the active token to the invoking terminal (handle as a password).
    Show,
    /// Print the local token-file path without revealing the token.
    Path,
    /// Persist a chosen shared token without putting it in the command line.
    Set {
        /// Intentionally replace the already stored shared token.
        #[arg(long)]
        replace: bool,
        /// Read the secret from piped standard input instead of a hidden terminal prompt.
        #[arg(long)]
        stdin: bool,
    },
}

#[derive(Subcommand)]
enum UsageCommand {
    /// Show provider versus locally estimated token usage and per-tool calls.
    Report {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum LogsCommand {
    /// Display the private per-workspace log directory (no token is accessed).
    Path,
    /// Show the latest retained private audit events as English text.
    Tail {
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Write sanitized audit metadata into a shareable zstd archive.
    Export {
        /// New path; never overwrite an existing file.
        #[arg(long)]
        output: PathBuf,
    },
}

/// Register shutdown before creating public tunnel resources. The same future
/// is later moved into the HTTP service to avoid losing a signal at handoff.
async fn http_stop_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut break_event) = tokio::signal::windows::ctrl_break() {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = break_event.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// On Windows the main executable thread reserves only 1 MiB of stack. Clap's
// generated command tree exceeds that budget in debug builds, even for --help.
// Parse on a short-lived thread instead of increasing the stack of every
// NovaGPT thread or changing the command-line interface.
fn parse_cli() -> Result<Cli, Box<dyn std::error::Error>> {
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("novagpt-cli-parser".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(Cli::parse)?
            .join()
            .map_err(|_| "NovaGPT command-line parser panicked".into())
    }
    #[cfg(not(windows))]
    {
        Ok(Cli::parse())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_cli()?;
    if cli.setup && cli.command.is_some() {
        return Err("--setup cannot be combined with a server subcommand".into());
    }
    // A user-wide token can be managed from any directory without loading
    // workspace configuration or requiring a valid --root.
    if let Some(Command::ChromeDriver { action }) = &cli.command {
        let action = match action {
            DriverCommand::Status { json } => driver::DriverAction::Status { json: *json },
            DriverCommand::Install { milestone, json } => driver::DriverAction::Install {
                milestone: *milestone,
                json: *json,
            },
        };
        return driver::run(action, cli.chatgpt_chrome.as_deref()).await;
    }
    if let Some(Command::Token { action }) = &cli.command {
        match action {
            TokenCommand::Show => {
                let resolved = token::resolve()?;
                if let Some(warning) = resolved.rotation_warning() {
                    eprintln!("{warning}");
                }
                println!("{}", resolved.value);
            }
            TokenCommand::Path => println!("{}", token::path()?.display()),
            TokenCommand::Set { replace, stdin } => {
                let value = if *stdin {
                    token::read_from_stdin()?
                } else {
                    token::prompt_secret()?
                };
                token::set(&value, *replace)?;
                println!(
                    "Shared token saved (hidden). Restart all NovaGPT HTTP servers and update connections if the token changed."
                );
                if std::env::var_os("NOVAGPT_HTTP_TOKEN").is_some() {
                    eprintln!("Warning: NOVAGPT_HTTP_TOKEN overrides the stored token.");
                }
            }
        }
        return Ok(());
    }
    let root = std::fs::canonicalize(&cli.root)?;
    if !root.is_dir() {
        return Err("workspace root must be an existing directory".into());
    }
    let local = LocalSettings::load()?;
    if let Some(Command::Usage { action }) = &cli.command {
        let directory = logging::audit_directory(&root)?;
        let report = tokio::task::spawn_blocking(move || {
            novagpt_mcp::UsageProfiler::persisted_report(&directory)
        })
        .await??;
        match action {
            UsageCommand::Report { json: true } => {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            UsageCommand::Report { json: false } => {
                let totals = &report.totals;
                println!("NovaGPT usage (private metadata, last 30 days)");
                println!(
                    "Calls: {} | Errors: {} | Unavailable: {}",
                    totals.calls, totals.errors, totals.unavailable_calls
                );
                println!(
                    "Provider tokens: input={} output={} cached input={} reasoning output={}",
                    totals.provider_input,
                    totals.provider_output,
                    totals.cached_input,
                    totals.reasoning_output
                );
                println!(
                    "Local estimates: input={} output={} (NOT provider-billed tokens)",
                    totals.estimated_input, totals.estimated_output
                );
                for (currency, micros) in &totals.provider_cost_micros {
                    println!(
                        "Provider cost: {currency} {}.{:06}",
                        micros / 1_000_000,
                        micros % 1_000_000
                    );
                }
                if totals.provider_cost_micros.is_empty() {
                    println!("Provider cost: unavailable");
                }
                for (tool, usage) in &report.by_stage {
                    println!("  {tool}: {} calls, {} errors", usage.calls, usage.errors);
                }
            }
        }
        return Ok(());
    }
    if let Some(Command::Logs { action }) = &cli.command {
        let directory = logging::audit_directory(&root)?;
        match action {
            LogsCommand::Path => println!("{}", directory.display()),
            LogsCommand::Export { output } => {
                let destination = output.clone();
                let (count, path) = tokio::task::spawn_blocking(move || {
                    novagpt_mcp::AuditTrail::export_compressed(&directory, &destination)
                        .map(|count| (count, destination))
                })
                .await??;
                println!("Exported {count} audit events to {}.", path.display());
            }
            LogsCommand::Tail { lines } => {
                let count = (*lines).clamp(1, 20_000);
                let snapshot = tokio::task::spawn_blocking(move || {
                    novagpt_mcp::AuditTrail::persisted_snapshot(&directory, count)
                })
                .await??;
                for line in &snapshot.human {
                    println!("{line}");
                }
                if snapshot.returned_events == 0 {
                    println!("No persisted audit events.");
                }
                if snapshot.dropped_events > 0 || snapshot.write_errors > 0 {
                    println!(
                        "Audit diagnostics: {} dropped events, {} write errors.",
                        snapshot.dropped_events, snapshot.write_errors
                    );
                }
            }
        }
        return Ok(());
    }
    if let Some(action) = &cli.command {
        match action {
            Command::BrowserLogin => {
                let env_chrome = std::env::var_os("NOVAGPT_CHROME_PATH").map(PathBuf::from);
                let chosen = cli
                    .chatgpt_chrome
                    .as_deref()
                    .or(env_chrome.as_deref())
                    .or(local.chrome_executable.as_deref());
                let executable = chrome::discover(chosen)?;
                let profile = cli.chatgpt_profile.clone().unwrap_or_else(|| {
                    settings::global_dir()
                        .expect("user state directory required")
                        .join("browser")
                });
                println!("Opening dedicated NovaGPT Chrome for manual authentication.");
                println!("Complete any login/verification yourself, then close the Chrome window.");
                ChatGptBrowser::manual_login(executable, profile).await?;
                println!(
                    "Manual Chrome closed. Start NovaGPT normally to use the authorized profile."
                );
                return Ok(());
            }
            Command::ConnectorUrl { port } => {
                let port = port.unwrap_or(local.port);
                let resolved = token::resolve()?;
                connection::probe(port, &resolved.value).await?;
                let endpoint = tunnel::NgrokTunnel::discover_endpoint(port, None)
                    .await
                    .ok_or("No ngrok tunnel active on this port")?;
                // Secret revealed only by an explicit user command. No clipboard automation.
                println!("{}", tunnel::connector_url(&endpoint, &resolved.value)?);
                return Ok(());
            }
            #[cfg(all(debug_assertions, any(unix, windows)))]
            Command::DebugRestart { port } => {
                let token = token::resolve()?.value;
                match connection::restart(port.unwrap_or(local.port), &token).await? {
                    connection::RestartStatus::Scheduled => println!(
                        "Development rebuild and graceful restart scheduled. The MCP connection will briefly disconnect."
                    ),
                    connection::RestartStatus::AlreadyPending => {
                        println!("A development rebuild is already scheduled.")
                    }
                }
                return Ok(());
            }
            Command::ConnectionTest { port, json } => {
                let token = token::resolve()?.value;
                let result = connection::probe(port.unwrap_or(local.port), &token).await?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!("Authenticated NovaGPT MCP HTTP is ready on loopback");
                }
                return Ok(());
            }
            Command::Doctor { json } => {
                let registry = WorkspaceRegistry::new(&root, &local.allowed_roots)?;
                let current = registry.default_workspace();
                let report = serde_json::json!({
                    "workspace_id": current.workspace_id,
                    "root": current.root,
                    "allowed_extra_roots": local.allowed_roots.len(),
                    "vm_configured": local.vm_enabled || cli.vm_home.is_some(),
                    "browser_configured": local.browser_enabled ||
                        (cli.chatgpt_chrome.is_some() && cli.chatgpt_profile.is_some()),
                    "http_listen_address": "127.0.0.1",
                    "verified_remote_mcp": false,
                    "feature_parity": "INITIAL",
                });
                if *json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "NovaGPT doctor\nWorkspace: {}\nID: {}\nFeature parity: INITIAL\nVM configured: {}\nBrowser configured: {}",
                        current.root,
                        current.workspace_id,
                        report["vm_configured"],
                        report["browser_configured"]
                    );
                }
                return Ok(());
            }
            Command::Inspect { max_entries, json } => {
                let registry = WorkspaceRegistry::new(&root, &local.allowed_roots)?;
                let report = registry.inspect_workspace(None, *max_entries)?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "Workspace: {}\nFiles: {}\nDirectories: {}\nEntries limited: {}\nTest files: {}",
                        report.root,
                        report.files,
                        report.directories,
                        report.truncated,
                        report.test_files
                    );
                }
                return Ok(());
            }
            Command::Review { json } => {
                let registry = WorkspaceRegistry::new(&root, &local.allowed_roots)?;
                let status = registry
                    .git_operation(novagpt_core::GitRequest {
                        action: "status".into(),
                        ..Default::default()
                    })
                    .await?;
                if *json {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!("Git status:\n{}", status.stdout);
                }
                return Ok(());
            }
            _ => {}
        }
    }
    if let Some(Command::VmRenderProfile {
        os,
        username,
        hostname,
        erase_guest_disk,
        password_hash_file,
        ssh_public_key,
        output,
    }) = &cli.command
    {
        return provisioning_cli::render(provisioning_cli::Request {
            os: *os,
            username,
            hostname,
            disk: *erase_guest_disk,
            password_hash_file: password_hash_file.as_deref(),
            ssh_public_key: ssh_public_key.as_deref(),
            output,
        });
    }
    if let Some(Command::VmSetHome { path }) = &cli.command {
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("VM home must be an absolute path without parent traversal".into());
        }
        // Initialize only an empty or current owned store, never migrate legacy data.
        let manager = VmManager::new(path)?;
        let canonical = manager.root().to_path_buf();
        let mut saved = LocalSettings::load()?;
        saved.vm_home = Some(canonical.clone());
        saved.vm_enabled = true;
        saved.save()?;
        println!(
            "Configured NovaGPT VM home: {}. Restart the MCP server to use it.",
            canonical.display()
        );
        return Ok(());
    }
    if cli.setup || cli.command.is_none() {
        let mut local = local;
        if let Some(path) = cli.vm_home {
            local.vm_home = Some(path);
            local.vm_enabled = true;
            local.validate()?;
        }
        let mut profiles = Vec::new();
        if let Some(folder) = cli.novagpt_source.as_deref() {
            let imported = settings::discover_novagpt_workspace(folder)?;
            profiles.push(imported);
        }
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || tui::run(root, local, cli.setup, profiles, handle))
            .await??;
        return Ok(());
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "novagpt=info".into());
    let diagnostics = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter);
    if cli.log_format == "llm" {
        diagnostics.compact().init();
    } else {
        diagnostics.init();
    }

    let mut approved_roots = local.allowed_roots.clone();
    approved_roots.extend(cli.allow_root);
    let workspaces = WorkspaceRegistry::new(&root, &approved_roots)?;
    // Explicit local VM commands opt in to VM access without enabling the MCP capability.
    let local_vm_command = matches!(
        &cli.command,
        Some(
            Command::VmImport { .. }
                | Command::VmImportIso { .. }
                | Command::VmInitBase { .. }
                | Command::VmPromoteIso { .. }
                | Command::VmFork { .. }
                | Command::VmForkStart { .. }
                | Command::VmForkStop { .. }
                | Command::VmForkEjectIso { .. }
                | Command::VmForkSnapshot { .. }
                | Command::VmForkStatus { .. }
                | Command::VmForkDestroy { .. }
                | Command::VmList
                | Command::VmCloudSeed { .. }
                | Command::VmInstallWindows { .. }
                | Command::VmEnableWindowsNetwork { .. }
                | Command::VmSnapshotWindows { .. }
                | Command::VmExecWindows { .. }
        )
    );
    #[cfg(windows)]
    let local_vm_command = local_vm_command
        || matches!(
            &cli.command,
            Some(
                Command::VmInstallIso { .. }
                    | Command::VmIsoStatus { .. }
                    | Command::VmIsoBoot { .. }
                    | Command::VmIsoSnapshot { .. }
                    | Command::VmGuestExec { .. }
            )
        );
    #[cfg(target_os = "linux")]
    let local_vm_command =
        local_vm_command || matches!(&cli.command, Some(Command::VmPrepareUbuntu { .. }));
    let vm_home = match cli.vm_home {
        Some(dir) => Some(dir),
        None if local.vm_enabled || local_vm_command => Some(local.vm_directory()?),
        None => None,
    };
    #[cfg(windows)]
    let installer_admin = if matches!(
        &cli.command,
        Some(
            Command::VmInstallIso { .. }
                | Command::VmIsoStatus { .. }
                | Command::VmIsoBoot { .. }
                | Command::VmIsoSnapshot { .. }
                | Command::VmPromoteIso { .. }
                | Command::VmInstallWindows { .. }
                | Command::VmSnapshotWindows { .. }
        )
    ) {
        Some(novagpt_vm::LocalInstallerAdmin::new(
            vm_home
                .as_ref()
                .ok_or("--vm-home or local VM configuration required")?,
        )?)
    } else {
        None
    };
    #[cfg(windows)]
    let vm = if installer_admin.is_some() {
        None
    } else {
        vm_home.map(VmManager::new).transpose()?
    };
    #[cfg(not(windows))]
    let vm = vm_home.map(VmManager::new).transpose()?;
    // Local VM commands must not acquire browser, agent-history or audit ownership.
    let serving = matches!(&cli.command, Some(Command::Stdio | Command::Http { .. }));
    let browser_enabled = serving && local.browser_enabled;
    let requested_browser = serving
        && (browser_enabled
            || cli.chatgpt_chrome.is_some()
            || cli.chatgpt_profile.is_some()
            || cli.browser_dev_origin.is_some());
    let configured_chrome = cli
        .chatgpt_chrome
        .or_else(|| std::env::var_os("NOVAGPT_CHROME_PATH").map(PathBuf::from))
        .or(local.chrome_executable);
    let chrome = if requested_browser {
        Some(chrome::discover(configured_chrome.as_deref())?)
    } else {
        None
    };
    let profile = match cli.chatgpt_profile.filter(|_| serving) {
        Some(path) => Some(path),
        // Reuse the profile from `browser-login` even when Chrome was enabled
        // by an explicit --chatgpt-chrome flag rather than local settings.
        None if requested_browser => Some(settings::global_dir()?.join("browser")),
        None => None,
    };
    let browser = match (chrome, profile) {
        (Some(executable), Some(profile)) => {
            let browser = ChatGptBrowser::new(executable, profile)?;
            let browser = match cli.browser_dev_origin.as_deref() {
                Some(origin) => browser.with_dev_origin(origin)?,
                None => browser,
            };
            browser
                .set_project_url(local.chatgpt_project_url.as_deref())
                .map_err(|_| "Invalid ChatGPT project URL in saved settings")?;
            Some(browser)
        }
        (None, None) => None,
        _ => return Err("--chatgpt-chrome and --chatgpt-profile must be supplied together".into()),
    };
    let audit_dir = logging::audit_directory(&root)?;
    let audit = if serving {
        novagpt_mcp::AuditTrail::persistent(audit_dir.clone())?
    } else {
        novagpt_mcp::AuditTrail::default()
    };
    let usage = if serving && local.usage_profiler_enabled {
        novagpt_mcp::UsageProfiler::persistent(audit_dir.clone())?
    } else {
        novagpt_mcp::UsageProfiler::disabled()
    };
    let agents = browser
        .as_ref()
        .map(|browser| -> std::io::Result<_> {
            let agent_audit = audit.clone();
            let agent_usage = usage.clone();
            let session_runtime = tokio::runtime::Handle::current();
            Ok(AgentManager::new(
                workspaces.clone(),
                Arc::new(ChatGptBackend::new(browser.clone())),
            )
            .with_history(audit_dir.join("agent-history.json"))?
            .with_diagnostic_reporter(move |id, stage| {
                agent_audit.record_agent(stage.audit_name(), stage.is_failure(), id);
            })
            .with_usage_reporter(
                move |id, repository_id, input_chars, output_chars, failed| {
                    agent_usage.observe_model_turn(
                        id,
                        repository_id,
                        input_chars,
                        output_chars,
                        failed,
                    );
                },
            )
            .with_conversation_recorder(move |id, url| {
                // Owner-private index only: no prompt or reply is written here.
                let id = id.to_owned();
                let url = url.to_owned();
                session_runtime.spawn_blocking(move || {
                    if let Ok(store) = sessions::SessionStore::open_default() {
                        let _ = store.record(sessions::SessionKind::Subagent, &id, &url, None);
                    }
                });
            }))
        })
        .transpose()?;
    let agents = agents.map(|manager| match &vm {
        Some(vm_manager) => manager.with_vm_manager(vm_manager.clone()),
        None => manager,
    });
    let browser_bridge = match (
        cli.browser_bridge_port,
        cli.browser_bridge_origin.as_deref(),
    ) {
        (Some(port), Some(origin)) => Some(BrowserBridge::new(port, origin)?),
        (None, None) => None,
        _ => {
            return Err(
                "Browser Bridge requires --browser-bridge-port and --browser-bridge-origin".into(),
            );
        }
    };
    let mut extras = NovaExtras {
        vm,
        agents,
        browser,
        browser_bridge,
        output_store: novagpt_mcp::OutputStore::default(),
        audit,
        usage,
        http_public_hostname: None,
    };
    match cli.command {
        Some(Command::Stdio) => novagpt_mcp::run_stdio_with(workspaces, extras).await?,
        Some(Command::Http {
            port,
            ngrok,
            no_ngrok,
            ngrok_domain,
        }) => {
            let port = port.unwrap_or(local.port);
            let ngrok = !no_ngrok && (ngrok || local.ngrok_enabled);
            let ngrok_domain = ngrok_domain.or_else(|| local.ngrok_domain.clone());
            let resolved = token::resolve()?;
            if let Some(warning) = resolved.rotation_warning() {
                eprintln!("{warning}");
            }
            let token = resolved.value;
            let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            if ngrok {
                let mut shutdown = Box::pin(http_stop_signal());
                // Own the loopback socket BEFORE starting a public tunnel.
                let audit = extras.audit.clone();
                let listener = match tokio::net::TcpListener::bind(address).await {
                    Ok(listener) => listener,
                    Err(_) => {
                        audit.record("http_bind_failed", true);
                        audit.flush().await;
                        return Err(
                            "MCP port is occupied: refusing to start ngrok for another process"
                                .into(),
                        );
                    }
                };
                let mut tunnel = match tokio::select! {
                    biased;
                    _ = &mut shutdown => {
                        audit.flush().await;
                        return Ok(());
                    }
                    result = tunnel::NgrokTunnel::start(port, ngrok_domain) => result,
                } {
                    Ok(tunnel) => tunnel,
                    Err(_) => {
                        audit.record("http_tunnel_start_failed", true);
                        audit.flush().await;
                        return Err("Unable to start ngrok".into());
                    }
                };
                let hostname = match tokio::select! {
                    biased;
                    _ = &mut shutdown => {
                        tunnel.stop().await;
                        audit.flush().await;
                        return Ok(());
                    }
                    hostname = tunnel.public_hostname() => hostname,
                } {
                    Ok(host) => host,
                    Err(reason) => {
                        audit.record(reason.audit_event(), true);
                        tunnel.stop().await;
                        audit.flush().await;
                        return Err(reason.message().into());
                    }
                };
                // Trust only the hostname returned by the locally controlled ngrok
                // agent for the exact loopback port, not a wildcard or forwarded header.
                extras.http_public_hostname = Some(hostname);
                let server = novagpt_mcp::run_http_on_listener_with_shutdown(
                    workspaces, listener, token, extras, shutdown,
                );
                tokio::pin!(server);
                let mut published = false;
                loop {
                    tokio::select! {
                        result = &mut server => {
                            tunnel.stop().await;
                            result?;
                            break;
                        }
                        result = tunnel.child.wait() => {
                            let _ = result?;
                            audit.record("http_tunnel_stopped", true);
                            audit.flush().await;
                            return Err("ngrok terminated; public MCP endpoint unavailable".into());
                        }
                        () = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                    }
                    if !published && let Some(endpoint) = tunnel.endpoint().await {
                        audit.record("http_tunnel_ready", false);
                        // URL is from the local ngrok API and matched to the configured port.
                        // This does not establish that a real ChatGPT remote MCP client works.
                        eprintln!(
                            "ngrok MCP endpoint ready: {endpoint} (use connector-url --port {port} to reveal the private URL; ChatGPT connection not yet verified)"
                        );
                        published = true;
                    }
                }
            } else {
                novagpt_mcp::run_http_with(workspaces, address, token, extras).await?;
            }
        }
        Some(Command::VmCloudSeed {
            name,
            username,
            hostname,
            ssh_public_key,
        }) => {
            let vm = extras.vm.ok_or("VM manager unavailable")?;
            let identity = novagpt_vm::provisioning::Identity::new(&username, &hostname)?;
            let key = provisioning_cli::key(&ssh_public_key)?;
            let iso = vm.create_cloud_seed(&name, identity, key).await?;
            println!("{}", serde_json::to_string_pretty(&iso)?);
        }
        #[cfg(target_os = "linux")]
        Some(Command::VmPrepareUbuntu {
            name,
            iso,
            username,
            password_hash_file,
        }) => {
            let vm = extras.vm.ok_or("VM manager unavailable")?;
            let hash = provisioning_cli::hash(&password_hash_file)?;
            let approved = vm.prepare_ubuntu_iso(&name, &iso, &username, &hash).await?;
            println!("{}", serde_json::to_string_pretty(&approved)?);
        }
        Some(Command::VmImportIso { name, source }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let approved = vm.import_iso(&name, &source)?;
            println!("{}", serde_json::to_string_pretty(&approved)?);
        }
        Some(Command::VmInitBase {
            name,
            disk_gib,
            cpus,
            memory_mb,
            legacy,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let approved = vm
                .create_blank_image(
                    &name,
                    disk_gib,
                    cpus,
                    memory_mb,
                    if legacy {
                        novagpt_vm::VmBootProfile::Legacy
                    } else {
                        novagpt_vm::VmBootProfile::LinuxUefi
                    },
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&approved)?);
        }
        Some(Command::VmPromoteIso {
            installer,
            image,
            #[cfg(windows)]
            wait_secs,
        }) => {
            #[cfg(windows)]
            if wait_secs > 0 {
                println!(
                    "Waiting for owned installer {installer} to power off (up to {wait_secs} seconds)..."
                );
                installer_admin
                    .as_ref()
                    .ok_or("installer admin unavailable")?
                    .wait_until_off(&installer, wait_secs)
                    .await?;
            }
            #[cfg(windows)]
            let registered = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?
                .promote(VmPromoteRequest { installer, image })
                .await?;
            #[cfg(not(windows))]
            let registered = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?
                .promote_iso(VmPromoteRequest { installer, image })
                .await?;
            println!(
                "Registered immutable base {} ({} bytes, {:?}). Installer VM preserved.",
                registered.name, registered.bytes, registered.boot_profile
            );
        }
        Some(Command::VmFork {
            image,
            cpus,
            memory_mb,
            networks,
            display,
            no_guest_agent,
            installer_iso,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let fork = vm
                .create(VmCreate {
                    image,
                    cpus,
                    memory_mb,
                    linux_options: if networks.is_empty() && !display && !no_guest_agent {
                        None
                    } else {
                        Some(novagpt_vm::linux_qemu::LinuxVmOptions::from_network_specs(
                            if networks.is_empty() {
                                None
                            } else {
                                Some(&networks)
                            },
                            display,
                            !no_guest_agent,
                        )?)
                    },
                    installer_iso,
                })
                .await?;
            println!("{}", serde_json::to_string_pretty(&fork)?);
        }
        Some(Command::VmForkStart { id }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            println!("{}", serde_json::to_string_pretty(&vm.start(&id).await?)?);
        }
        Some(Command::VmForkStop { id, force }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let result = if force {
                vm.stop(&id).await?
            } else {
                vm.graceful_stop(&id).await?
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Some(Command::VmForkEjectIso { id }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            println!(
                "{}",
                serde_json::to_string_pretty(&vm.eject_iso(&id).await?)?
            );
        }
        Some(Command::VmForkSnapshot {
            id,
            action,
            name,
            image,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let name = name.as_deref().unwrap_or("");
            let result = match action.as_str() {
                "create" => vm.snapshot_create(&id, name).await?,
                "list" => vm.snapshot_list(&id).await?,
                "restore" => vm.snapshot_restore(&id, name).await?,
                "delete" => vm.snapshot_delete(&id, name).await?,
                "promote" => {
                    let image = image
                        .as_deref()
                        .ok_or("image is required for snapshot promotion")?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &vm.snapshot_promote(&id, name, image).await?
                        )?
                    );
                    return Ok(());
                }
                _ => {
                    return Err(
                        "snapshot action must be create, list, restore, delete or promote".into(),
                    );
                }
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Some(Command::VmList) => {
            let vm = extras.vm.ok_or("VM manager unavailable")?;
            println!("{}", serde_json::to_string_pretty(&vm.instances().await?)?);
        }
        Some(Command::VmForkStatus { id }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            println!("{}", serde_json::to_string_pretty(&vm.status(&id).await?)?);
        }
        #[cfg(windows)]
        Some(Command::VmGuestExec {
            id,
            username,
            program,
            args,
            timeout_ms,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            // The password is never accepted as a CLI flag or written to logs.
            let password = std::env::var("NOVAGPT_VM_PASSWORD")
                .map_err(|_| "Set NOVAGPT_VM_PASSWORD in the invoking process environment")?;
            let result = vm
                .exec_windows_fork(
                    &id,
                    &GuestCredential { username, password },
                    &program,
                    &args,
                    timeout_ms,
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            if result.exit_code != 0 {
                return Err(format!("Guest program exited with {}", result.exit_code).into());
            }
        }
        Some(Command::VmForkDestroy { id }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            println!("{}", serde_json::to_string_pretty(&vm.destroy(&id).await?)?);
        }
        Some(Command::VmImport {
            name,
            source,
            cpus,
            memory_mb,
            uefi,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let profile = if uefi {
                novagpt_vm::VmBootProfile::LinuxUefi
            } else {
                novagpt_vm::VmBootProfile::Legacy
            };
            let image = vm.import_image_with_profile(&name, &source, cpus, memory_mb, profile)?;
            println!(
                "Imported approved {} VM image {} ({} bytes)",
                match image.backend {
                    novagpt_vm::VmBackend::Hyperv => "Hyper-V",
                    novagpt_vm::VmBackend::Qemu => "QEMU",
                },
                image.name,
                image.bytes
            );
        }
        #[cfg(windows)]
        Some(Command::VmInstallIso {
            name,
            iso,
            os,
            username,
            cpus,
            memory_mb,
            disk_gib,
        }) => {
            let vm = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?;
            let result = vm
                .install(HostIsoRequest {
                    name: name.clone(),
                    iso,
                    os: match os {
                        VmIsoOs::Windows => HostGuestOs::Windows,
                        VmIsoOs::Linux => HostGuestOs::Linux,
                        VmIsoOs::Ubuntu => HostGuestOs::Ubuntu,
                    },
                    username,
                    cpus,
                    memory_mb,
                    disk_gib,
                })
                .await?;
            println!(
                "Created Hyper-V ISO guest: {} ({} CPU, {} MiB RAM, {} GiB VHDX, unattended={})",
                result.domain, result.cpus, result.memory_mb, result.disk_gib, result.unattended
            );
            if matches!(os, VmIsoOs::Ubuntu) {
                println!(
                    "Ubuntu installation started; completion is unverified. It should power off when finished."
                );
                println!(
                    "DPAPI credential file: {}",
                    vm.root()
                        .join("installers")
                        .join(&name)
                        .join("ubuntu-console.dpapi")
                        .display()
                );
                println!(
                    "Inspect with vm-iso-status --name {name}; use vm-iso-boot --name {name} to boot disk only."
                );
            }
        }
        #[cfg(windows)]
        Some(Command::VmIsoStatus { name }) => {
            let vm = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?;
            println!("{}", vm.status(&name).await?);
        }
        #[cfg(windows)]
        Some(Command::VmIsoBoot {
            name,
            retry_install,
            iso,
        }) => {
            let vm = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?;
            vm.boot(&name, retry_install, iso.as_deref()).await?;
            println!(
                "Started owned installer {name} from {}",
                if retry_install { "DVD" } else { "disk only" }
            );
        }
        #[cfg(windows)]
        Some(Command::VmIsoSnapshot { name, snapshot }) => {
            let vm = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?;
            vm.snapshot(&name, &snapshot).await?;
            println!("Created powered-off checkpoint {snapshot} for NovaGPT-install-{name}");
        }
        Some(Command::VmInstallWindows {
            name,
            iso,
            username,
            cpus,
            memory_mb,
            disk_gib,
        }) => {
            #[cfg(windows)]
            let vm = installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?;
            #[cfg(not(windows))]
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let request = WindowsInstallRequest {
                name,
                iso,
                username,
                cpus,
                memory_mb,
                disk_gib,
            };
            #[cfg(windows)]
            let result = vm.install_windows(request).await?;
            #[cfg(not(windows))]
            let result = vm.install_windows_iso(request).await?;
            println!(
                "Created Windows installer VM: {} ({} vCPU, {} MiB RAM, {} GiB disk, unattended={})",
                result.domain, result.cpus, result.memory_mb, result.disk_gib, result.unattended
            );
        }
        Some(Command::VmEnableWindowsNetwork { name }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            vm.enable_windows_installer_network(&name).await?;
            println!("Enabled NAT networking for novagpt-install-{name}");
        }
        Some(Command::VmSnapshotWindows { name, snapshot }) => {
            #[cfg(windows)]
            installer_admin
                .as_ref()
                .ok_or("installer admin unavailable")?
                .snapshot(&name, &snapshot)
                .await?;
            #[cfg(not(windows))]
            extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?
                .snapshot_windows_installer(&name, &snapshot)
                .await?;
            println!("Created stopped-guest snapshot {snapshot} for novagpt-install-{name}");
        }
        Some(Command::VmExecWindows {
            name,
            program,
            args,
            timeout_secs,
        }) => {
            let vm = extras
                .vm
                .ok_or("--vm-home or local VM configuration required")?;
            let result = vm
                .exec_windows_installer_guest(WindowsGuestExecRequest {
                    name,
                    program,
                    args,
                    timeout_secs,
                })
                .await?;
            print!("{}", result.stdout);
            eprint!("{}", result.stderr);
            if result.truncated {
                eprintln!("[guest output truncated]");
            }
            println!("\nGuest process exited with code {}", result.exit_code);
            if result.exit_code != 0 {
                return Err(
                    format!("Guest process failed with exit code {}", result.exit_code).into(),
                );
            }
        }
        Some(
            Command::Token { .. }
            | Command::Logs { .. }
            | Command::Usage { .. }
            | Command::ChromeDriver { .. },
        ) => {
            unreachable!("local commands handled above")
        }
        Some(
            Command::VmSetHome { .. }
            | Command::VmRenderProfile { .. }
            | Command::Doctor { .. }
            | Command::Inspect { .. }
            | Command::Review { .. }
            | Command::ConnectionTest { .. }
            | Command::ConnectorUrl { .. }
            | Command::BrowserLogin,
        ) => {
            unreachable!("read-only commands handled above")
        }
        #[cfg(all(debug_assertions, any(unix, windows)))]
        Some(Command::DebugRestart { .. }) => {
            unreachable!("debug restart was handled above")
        }
        None => unreachable!("TUI was handled before server startup"),
    }
    Ok(())
}
