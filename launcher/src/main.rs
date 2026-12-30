pub(crate) const BUILD_INFO: shared::build_info::BuildInfo = shared::build_info!();

mod config;
mod connection;
mod forward;
mod group;
mod history_restore;
mod imports;
mod login_registry;
mod managed_forward;
mod media;
mod message;
mod pastebin;
mod path_policy;
mod plugin;
mod plugin_detect;
mod plugin_policy;
mod plugin_preview;
mod plugin_rpc;
mod plugin_validate;
mod process_manager;
mod progress;
mod scheduled_report;
mod scheduler;
mod secret;
mod seppuku;
mod service;
mod session_cgroups;
mod session_plugins;
mod session_spawn;
mod summarize;
mod work_queue;
// Worker pods run Linux; the worker relies on Unix signals.
#[cfg(unix)]
mod worker;
mod worktree;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

fn init_tracing(secret_command: bool) {
    let env_filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());

    // Explicit value reads own stdout byte-for-byte, including on the first
    // launch when legacy config migration emits diagnostic messages.
    if secret_command {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .init();
        return;
    }

    #[cfg(target_os = "linux")]
    {
        // A journald layer preserves tracing levels as journal PRIORITY values
        // and exposes structured fields to journalctl. Keep stdout formatting
        // when the journal socket is unavailable (for example in a container).
        let journald = tracing_journald::layer().ok();
        tracing_subscriber::registry()
            .with(env_filter)
            .with(journald.is_none().then(tracing_subscriber::fmt::layer))
            .with(journald)
            .init();
    }

    #[cfg(not(target_os = "linux"))]
    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer())
        .init();
}

#[derive(Parser, Debug)]
#[command(name = "agent-portal")]
#[command(about = "Persistent daemon that launches claude-portal sessions as in-process tasks")]
#[command(
    after_help = "Source & issues: https://github.com/meawoppl/agent-portal\n  \
                  Report bugs / file issues: https://github.com/meawoppl/agent-portal/issues"
)]
struct Args {
    /// Print portal version and build information, then exit (before a subcommand).
    // Secret read/bind use --version for an immutable secret version. A global
    // bool with the same ID overwrites their i32 matches and panics in clap.
    #[arg(long)]
    version: bool,

    /// Backend WebSocket URL (default: wss://txcl.io in release, ws://localhost:3000 in debug)
    #[arg(long)]
    backend_url: Option<String>,

    /// JWT auth token for the launcher
    #[arg(long, env = "LAUNCHER_AUTH_TOKEN")]
    auth_token: Option<String>,

    /// Human-readable name for this launcher (default: hostname)
    #[arg(long)]
    name: Option<String>,

    /// Maximum concurrent sessions. Each session spawns a Claude CLI child
    /// process with its own memory and CPU footprint, so unbounded concurrency
    /// can exhaust system resources and degrade performance for every session.
    /// The default of 20 is a conservative starting point for a typical
    /// developer machine; tune upward on larger hosts if needed.
    #[arg(long, default_value_t = 20)]
    max_sessions: usize,

    /// Development mode (no auth required)
    #[arg(long)]
    dev: bool,

    /// Skip the automatic update check on startup
    #[arg(long)]
    no_update: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Request and use explicitly approved secrets inside an agent session.
    Secret {
        #[command(subcommand)]
        action: secret::Action,
    },
    /// Create and manage policy-gated child sessions.
    Session {
        #[command(subcommand)]
        action: session_spawn::Action,
    },
    /// Authenticate with the backend server via browser
    Login,
    /// Update agent-portal to the latest version (restarts service if running)
    Update,
    /// Manage the launcher system service
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Shorthand for message send
    Msg {
        agent_id: String,
        #[arg(long, value_name = "FILE")]
        attach: Vec<PathBuf>,
        message: String,
    },
    /// Message your other agent sessions
    Message {
        #[command(subcommand)]
        action: MessageAction,
    },
    /// View or add durable work queue items for your sessions.
    #[command(name = "work-queue", alias = "queue")]
    WorkQueue {
        #[command(subcommand)]
        action: WorkQueueAction,
    },
    /// Display an image, video, audio file, or Markdown document in this session's transcript.
    ///
    /// A Markdown file (.md, .markdown) is rendered as a document card. The
    /// file goes straight to the portal; only a one-line confirmation is
    /// printed, so its text never enters the agent's context.
    #[command(alias = "display")]
    Show {
        /// Path to the file (png, jpg, gif, webp, svg, mp4, webm, mp3, wav, ogg,
        /// opus, m4a, aac, flac, weba, md, markdown).
        file: String,
        /// Heading for a Markdown document, shown instead of its file name.
        #[arg(long)]
        title: Option<String>,
        /// Start a Markdown document folded to its header.
        #[arg(long)]
        collapsed: bool,
    },
    /// View and edit shared recurring tasks, or report this run's outcome.
    Schedule {
        #[command(subcommand)]
        action: scheduled_report::ScheduleCommand,
    },
    /// Browse working groups or update the calling session's lane.
    Group {
        #[command(subcommand)]
        action: group::GroupCommand,
    },
    /// Show or update a live progress bar in this session's web view.
    ///
    /// VALUE is a number out of --max (default 100), a percentage like `37%`,
    /// or a fraction like `3/12`. Omit it for an indeterminate bar. Bars are
    /// live status only (not part of the transcript), expire after 10 minutes
    /// without an update, and a session may show up to 8 at once, told apart
    /// by --id. Call it in a loop to animate a long-running job.
    Progress {
        /// Current progress: `42`, `42%`, or `3/12`.
        #[arg(conflicts_with = "done")]
        value: Option<String>,
        /// Text shown beside the bar.
        #[arg(short, long, conflicts_with = "done")]
        label: Option<String>,
        /// What a bare VALUE is measured against.
        #[arg(long, default_value_t = 100.0)]
        max: f64,
        /// Bar name, for running several at once.
        #[arg(long)]
        id: Option<String>,
        /// Remove the bar.
        #[arg(long)]
        done: bool,
    },
    /// Expose a local HTTP port through the portal for the user's browser.
    ///
    /// A session forwards one port at a time (front multiple services behind
    /// your own reverse proxy). `forward <port>` sets it and prints the URL,
    /// replacing any current forward; `forward list` shows it; `forward close`
    /// revokes it.
    Forward {
        /// A port number, `run`, `list`, or `close`.
        target: String,
        /// Executable start script for `forward run`; receives PORTAL_PORT and PORT.
        script: Option<std::path::PathBuf>,
        /// HTTP readiness path for a managed service.
        #[arg(long, default_value = "/")]
        health_path: String,
        /// Script arguments after --; {port} expands to the allocated service port.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Install and run local Portal plugins.
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Close this agent session, archiving its history when configured.
    Seppuku,
    /// Run exactly one session with a session-scoped credential, then exit.
    /// The entrypoint of a shared-host worker pod; not for interactive use.
    #[cfg(unix)]
    #[command(hide = true)]
    Worker(worker::WorkerArgs),
}

#[derive(Subcommand, Debug)]
enum PluginAction {
    /// List installed plugins
    List,
    /// Install a plugin from GitHub, Git, or a local path
    Install {
        /// Source, e.g. github:meawoppl/agent-portal-plugins//kicad-pcb
        source: String,
        /// Override install name. Must match the manifest name.
        #[arg(long)]
        name: Option<String>,
        /// Git ref to fetch/checkout.
        #[arg(long = "ref")]
        reference: Option<String>,
        /// Replace an existing install (or a non-plugin directory) of the same name.
        #[arg(long)]
        force: bool,
    },
    /// Check a plugin directory's manifest without installing or running it
    Validate {
        /// Plugin directory containing agent-portal-plugin.toml
        path: PathBuf,
        /// Print a JSON report
        #[arg(long)]
        json: bool,
    },
    /// Show what Portal will display for a plugin directory
    Preview {
        /// Plugin directory containing agent-portal-plugin.toml
        path: PathBuf,
        /// Report whether the project explicitly lists this plugin
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Re-fetch an installed plugin from its source and re-run setup
    Update {
        /// Plugin name
        name: String,
        /// Only report whether the source has a newer revision
        #[arg(long)]
        check: bool,
    },
    /// Show plugin metadata
    Info {
        /// Plugin name
        name: String,
    },
    /// Show resolved plugin runtime context
    Runtime {
        /// Plugin name
        name: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// List skills provided by installed plugins
    Skills {
        /// Optional plugin name
        name: Option<String>,
    },
    /// List managed toolchains declared by a plugin
    Toolchains {
        /// Plugin name
        name: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Run plugin setup, or setup a named managed toolchain
    Setup {
        /// Plugin name
        name: String,
        /// Optional managed toolchain name
        toolchain: Option<String>,
    },
    /// Run the plugin's doctor command
    Doctor {
        /// Plugin name
        name: String,
    },
    /// Start the plugin surface without opening/forwarding it
    Start {
        /// Plugin name
        name: String,
    },
    /// Stop a running plugin surface
    Stop {
        /// Plugin name
        name: String,
    },
    /// Stop the plugin surface (if running) and start it again
    Restart {
        /// Plugin name
        name: String,
    },
    /// Show plugin surface status
    Status {
        /// Plugin name
        name: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Start the plugin surface and forward it to this session
    Open {
        /// Plugin name
        name: String,
    },
    /// Remove an installed plugin
    Remove {
        /// Plugin name
        name: String,
    },
    /// Enable an installed plugin
    Enable {
        /// Plugin name
        name: String,
    },
    /// Disable an installed plugin
    Disable {
        /// Plugin name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum MessageAction {
    /// List your sessions (agents) you can message
    List,
    /// Send a message into another session's agent
    Send {
        /// Target session: id, unique id prefix, or exact session name
        agent_id: String,
        /// Files to deliver to the target workspace before the message
        #[arg(long, value_name = "FILE")]
        attach: Vec<PathBuf>,
        /// Message text
        message: String,
    },
    /// Follow peer activity with resumable cursors (read-only)
    Follow {
        /// Target session: id, unique id prefix, or exact session name
        agent_id: String,
        #[command(flatten)]
        options: message::follow::Options,
    },
    /// Peek at a session's recent activity (read-only, one line per message)
    Peek {
        /// Target session: id, unique id prefix, or exact session name
        agent_id: String,
        /// Number of recent messages to show (1–50)
        #[arg(short = 'n', long = "count", default_value_t = 10)]
        count: i64,
        /// Follow activity instead of taking a snapshot
        #[arg(long)]
        follow: bool,
        #[command(flatten)]
        options: message::follow::Options,
    },
    /// Download a session's complete known transcript as NDJSON
    History {
        /// Target session id (a unique prefix works)
        agent_id: String,
        /// Destination path (defaults to <session-id>.history.ndjson)
        #[arg(short, long, conflicts_with = "stdout")]
        output: Option<PathBuf>,
        /// Write NDJSON to stdout instead of a file
        #[arg(long, conflicts_with = "output")]
        stdout: bool,
        /// Replace an existing destination file
        #[arg(long, conflicts_with = "stdout")]
        force: bool,
        /// Follow cursor; return only the gap after it
        #[arg(long)]
        since: Option<String>,
        /// Return only the last N rows of the selected history
        #[arg(long)]
        tail: Option<usize>,
    },
}

#[derive(Subcommand, Debug)]
enum WorkQueueAction {
    /// List queued work. With no target, shows a summary across sessions.
    List {
        /// Target session: id, unique id prefix, or exact session name
        agent_id: Option<String>,
        /// Include sent and dismissed items, not just pending work
        #[arg(long)]
        all: bool,
        /// Print raw JSON
        #[arg(long)]
        json: bool,
    },
    /// Add a text work item to another session's queue
    Add {
        /// Target session: id, unique id prefix, or exact session name
        agent_id: String,
        /// Work item body
        message: String,
        /// Human-readable item title
        #[arg(short, long)]
        title: Option<String>,
        /// Plugin/view context. JSON is preserved; non-JSON is stored as text.
        #[arg(long)]
        context: Option<String>,
        /// Source metadata. JSON is preserved; non-JSON is stored as text.
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum ServiceAction {
    /// Install and start the launcher as a persistent service
    Install,
    /// Stop and remove the launcher service
    Uninstall,
    /// Show the current service status
    Status,
    /// Start the launcher service
    Start,
    /// Stop the launcher service
    Stop,
    /// Restart the launcher service
    Restart,
    /// Show service logs
    Logs {
        /// Number of lines to show
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: u32,
        /// Follow log output
        #[arg(short, long)]
        follow: bool,
    },
    /// Upload system info, build info, and logs to an unlisted paste
    Pastebin,
}

pub(crate) const BINARY_PREFIX: &str = "agent-portal";

fn print_version() {
    println!(
        "{} {} ({}; built {})",
        BINARY_PREFIX,
        crate::BUILD_INFO.version,
        crate::BUILD_INFO.git_hash,
        crate::BUILD_INFO.build_time
    );
}

fn resolve_backend_url(args_url: Option<String>, config_url: Option<String>) -> String {
    args_url
        .or(config_url)
        .unwrap_or_else(|| shared::default_backend_url().to_string())
}

/// True when some PATH entry contains an *executable* regular file named
/// `name` — the same contract a child's `execvp` will apply. A stale
/// non-executable file (e.g. a half-finished copy in `~/.local/bin`) must not
/// count as resolvable, or we'd skip the fix and spawned agents would hit
/// exec/permission errors anyway.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn path_has_executable(path: &str, name: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.split(':')
        .filter(|dir| shared::strings::is_non_empty(dir))
        .any(|dir| {
            std::path::Path::new(dir)
                .join(name)
                .metadata()
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Make sure `agent-portal` resolves on this process's PATH, prepending the
/// running binary's own directory when it doesn't. Spawned agents inherit the
/// fixed PATH. Leaves PATH alone when some `agent-portal` already resolves —
/// deliberate installs (e.g. a symlink in `~/.local/bin`) keep winning.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure_self_on_path() {
    let path = std::env::var("PATH").unwrap_or_default();
    if path_has_executable(&path, BINARY_PREFIX) {
        return;
    }
    let Ok(exe) = service::current_exe_path() else {
        return;
    };
    let Some(dir) = std::path::Path::new(&exe)
        .parent()
        .map(|d| d.to_string_lossy().to_string())
    else {
        return;
    };
    let fixed = service::path_with_dir(&path, &dir);
    if fixed != path {
        // Racy in theory on a multithreaded runtime, but nothing reads PATH
        // concurrently during startup and children only inherit it at spawn.
        std::env::set_var("PATH", &fixed);
        info!("agent-portal not on PATH; prepended own directory {}", dir);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ensure_self_on_path() {}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod path_tests {
    use super::{path_has_executable, Args};
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn child_cli_requires_a_brief_and_accepts_explicit_retry() {
        assert!(
            Args::try_parse_from(["agent-portal", "session", "start", "--dir", "/tmp"]).is_err()
        );
        assert!(Args::try_parse_from([
            "agent-portal",
            "session",
            "start",
            "--dir",
            "/tmp",
            "--prompt",
            "Review parser",
            "--json",
            "--worktree",
            "scratch",
            "--request-id",
            "00000000-0000-0000-0000-000000000001"
        ])
        .is_ok());
        assert!(Args::try_parse_from([
            "agent-portal",
            "session",
            "start",
            "--dir",
            "/tmp",
            "--prompt",
            "x",
            "--prompt-file",
            "brief.txt"
        ])
        .is_err());
        assert!(Args::try_parse_from(["agent-portal", "session", "list", "--json"]).is_ok());
        assert!(Args::try_parse_from(["agent-portal", "session", "stop", "not-a-uuid"]).is_err());
    }

    #[test]
    fn managed_forward_cli_accepts_script_health_path_and_literal_arguments() {
        let parsed = Args::try_parse_from([
            "agent-portal",
            "forward",
            "run",
            "./serve.sh",
            "--health-path",
            "/healthz",
            "--",
            "--port",
            "{port}",
        ])
        .unwrap();
        assert!(
            matches!(parsed.command, Some(super::Command::Forward {target, script:Some(_), health_path, args}) if target == "run" && health_path == "/healthz" && args == ["--port", "{port}"])
        );
        assert!(Args::try_parse_from(["agent-portal", "forward", "3000"]).is_ok());
    }

    #[test]
    fn non_executable_file_is_not_resolvable() {
        let dir = std::env::temp_dir().join(format!("ap-exec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agent-portal");
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            !path_has_executable(&dir.to_string_lossy(), "agent-portal"),
            "non-executable file must not count as resolvable"
        );

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(path_has_executable(&dir.to_string_lossy(), "agent-portal"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_and_empty_entries_are_skipped() {
        assert!(!path_has_executable("", "agent-portal"));
        assert!(!path_has_executable(
            "/nonexistent-dir::/also-missing",
            "agent-portal"
        ));
    }

    #[test]
    fn version_flag_parses_without_subcommand() {
        let args = Args::parse_from(["agent-portal", "--version"]);
        assert!(args.version);
        assert!(args.command.is_none());
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    shared::build_info::register(BUILD_INFO)
        .map_err(|_| anyhow::anyhow!("Conflicting process build identity"))?;
    // `install_default` fails only when another provider is already set;
    // report it through main's `anyhow::Result` instead of panicking.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("Failed to install rustls crypto provider"))?;

    let args = Args::parse();

    if args.version {
        print_version();
        return Ok(());
    }

    init_tracing(matches!(&args.command, Some(Command::Secret { .. })));

    // Reconcile the pre-#1591 config location (macOS/Windows `ProjectDirs`)
    // onto the standardized `~/.config/agent-portal` before anything reads
    // config, so existing devices keep their auth token instead of logging out.
    session_lib::paths::migrate_legacy_config_dir();

    // Handle subcommands before the daemon startup path
    match args.command {
        Some(Command::Secret { action }) => {
            return secret::run(action, args.backend_url, args.dev).await;
        }
        #[cfg(unix)]
        Some(Command::Worker(worker_args)) => {
            let code = worker::run(worker_args).await?;
            std::process::exit(code);
        }
        Some(Command::Login) => return cmd_login(&args).await,
        Some(Command::Update) => return cmd_update().await,
        Some(Command::Service { action }) => {
            return match action {
                ServiceAction::Install => service::install(),
                ServiceAction::Uninstall => service::uninstall(),
                ServiceAction::Status => service::status(),
                ServiceAction::Start => service::start(),
                ServiceAction::Stop => service::stop(),
                ServiceAction::Restart => service::restart(),
                ServiceAction::Logs { lines, follow } => service::logs(lines, follow),
                ServiceAction::Pastebin => pastebin::upload_diagnostics().await,
            };
        }
        Some(Command::Session { action }) => return session_spawn::run(action).await,
        Some(Command::Msg {
            agent_id,
            message,
            attach,
        }) => return message::send(&agent_id, &message, &attach).await,
        Some(Command::Message { action }) => {
            return match action {
                MessageAction::List => message::list().await,
                MessageAction::Send {
                    agent_id,
                    message,
                    attach,
                } => message::send(&agent_id, &message, &attach).await,
                MessageAction::Follow { agent_id, options } => {
                    message::follow::run(&agent_id, options).await
                }
                MessageAction::Peek {
                    agent_id,
                    count,
                    follow,
                    options,
                } => {
                    if follow {
                        message::follow::run(&agent_id, options).await
                    } else {
                        message::peek(&agent_id, count, options.json).await
                    }
                }
                MessageAction::History {
                    agent_id,
                    output,
                    stdout,
                    force,
                    since,
                    tail,
                } => {
                    message::history(
                        &agent_id,
                        output.as_deref(),
                        stdout,
                        force,
                        since.as_deref(),
                        tail,
                    )
                    .await
                }
            };
        }
        Some(Command::WorkQueue { action }) => {
            return match action {
                WorkQueueAction::List {
                    agent_id,
                    all,
                    json,
                } => work_queue::list(agent_id.as_deref(), all, json).await,
                WorkQueueAction::Add {
                    agent_id,
                    message,
                    title,
                    context,
                    source,
                } => {
                    work_queue::add(
                        &agent_id,
                        &message,
                        title.as_deref(),
                        context.as_deref(),
                        source.as_deref(),
                    )
                    .await
                }
            };
        }
        Some(Command::Show {
            file,
            title,
            collapsed,
        }) => {
            return media::show(&file, title, collapsed).await;
        }
        Some(Command::Schedule { action }) => return scheduled_report::run(action).await,
        Some(Command::Group { action }) => return group::run(action).await,
        Some(Command::Progress {
            value,
            label,
            max,
            id,
            done,
        }) => {
            return progress::run(value.as_deref(), label.as_deref(), max, id.as_deref(), done)
                .await;
        }
        Some(Command::Forward {
            target,
            script,
            health_path,
            args,
        }) => {
            if target != "run" && (script.is_some() || !args.is_empty() || health_path != "/") {
                anyhow::bail!("script, arguments and health-path require `forward run`");
            }
            return match target.as_str() {
                "run" => managed_forward::run_script(&script.ok_or_else(|| anyhow::anyhow!("usage: agent-portal forward run ./start.sh [--health-path /healthz] -- [args including {{port}}]"))?, args, health_path).await,
                "list" => forward::list().await,
                "connections" => forward::connections().await,
                "close" => forward::close().await,
                other => match other.parse::<u16>() {
                    Ok(p) => forward::open(p).await,
                    Err(_) => Err(anyhow::anyhow!(
                        "expected a port number, `list`, `connections`, or `close`, got `{other}`"
                    )),
                },
            };
        }
        Some(Command::Plugin { action }) => {
            let result = match action {
                PluginAction::List => plugin::list(),
                PluginAction::Install {
                    source,
                    name,
                    reference,
                    force,
                } => plugin::install(&source, name.as_deref(), reference.as_deref(), force),
                PluginAction::Validate { path, json } => plugin_validate::validate(&path, json),
                PluginAction::Preview { path, cwd, json } => {
                    plugin_preview::preview(&path, cwd.as_deref(), json)
                }
                PluginAction::Update { name, check } => plugin::update(&name, check),
                PluginAction::Info { name } => plugin::info(&name),
                PluginAction::Runtime { name, json } => plugin::runtime(&name, json),
                PluginAction::Skills { name } => plugin::skills(name.as_deref()),
                PluginAction::Toolchains { name, json } => plugin::toolchains(&name, json),
                PluginAction::Setup { name, toolchain } => {
                    plugin::setup(&name, toolchain.as_deref())
                }
                PluginAction::Doctor { name } => plugin::doctor(&name),
                PluginAction::Start { name } => plugin::start(&name).await.map(|_| ()),
                PluginAction::Stop { name } => plugin::stop(&name),
                PluginAction::Restart { name } => plugin::restart(&name).await.map(|_| ()),
                PluginAction::Status { name, json } => plugin::status(&name, json).await,
                PluginAction::Open { name } => plugin::open(&name).await,
                PluginAction::Remove { name } => plugin::remove(&name),
                PluginAction::Enable { name } => plugin::set_enabled(&name, true),
                PluginAction::Disable { name } => plugin::set_enabled(&name, false),
            };
            // Plugin failures are user-facing (bad source, failed setup), so
            // print the error chain without the backtrace that returning it
            // from main would add under RUST_BACKTRACE=1.
            if let Err(err) = result {
                eprintln!("Error: {err:#}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Some(Command::Seppuku) => return seppuku::run().await,
        None => {}
    }

    // --- Daemon startup path ---

    // First, so a config that doesn't parse stops the launcher before it
    // touches the service unit, updates itself, or opens a connection.
    let config = config::load_config_checked()?;

    if let Err(e) = service::sync_on_startup() {
        warn!("Service unit sync failed: {e}");
    }

    // Agents this daemon spawns shell out to `agent-portal` (messaging, port
    // forwarding) and inherit our environment. Under systemd/launchd the
    // service PATH often doesn't cover wherever this binary actually lives, so
    // if `agent-portal` doesn't resolve, prepend our own directory. The unit
    // generator bakes the same directory into `Environment=PATH` (self-heals
    // via `service::sync` after updates); this covers the running process and
    // units that predate that.
    ensure_self_on_path();
    session_cgroups::initialize();

    // Check if running as a system service; suggest installing if not
    if !args.no_update && !service::is_installed() {
        eprintln!();
        eprintln!("  Tip: Install agent-portal as a system service for persistent operation:");
        eprintln!("    agent-portal service install");
        eprintln!();
    }

    // Apply pending updates, then auto-update on startup unless disabled by
    // `--no-update` or `"auto_update": false`. The installed service runs this
    // check too, so any restart (reboot, crash, dashboard Restart) picks up a
    // newer release.
    let auto_update = !args.no_update && config.auto_update.unwrap_or(true);
    match portal_update::startup_auto_update(BINARY_PREFIX, crate::BUILD_INFO.version, auto_update)
        .await
    {
        Ok(true) => {
            info!("Launcher updated; restarting into the new binary");
            match service::restart_launcher() {
                service::RestartOutcome::Requested => service::await_replacement().await,
                service::RestartOutcome::Failed => {
                    warn!("Could not restart after updating; continuing with the running version")
                }
            }
        }
        Ok(false) => {}
        Err(e) => {
            warn!(
                "Update check failed: {}. Continuing with current version.",
                e
            );
        }
    }

    // CLI args override config file, which overrides the compile-time default
    let backend_url = resolve_backend_url(args.backend_url, config.backend_url);

    // A CLI/env-supplied token pins auth for this run; otherwise the
    // connection loop re-reads launcher.json on every attempt so a parked
    // launcher picks up `agent-portal login` without a restart (#1237).
    // Bootstrap the device flow when neither source has a token.
    if args.auth_token.is_none() && config.auth_token.is_none() && !args.dev {
        tracing::info!("No auth token found, starting device flow authentication");
        let result = portal_auth::device_flow_login(&backend_url, None).await?;
        // Persist the resolved backend_url alongside the token: the token is
        // only valid against the server that minted it, so a plain restart or
        // the installed service (no --backend-url on its command line) must
        // reconnect to the same host.
        if let Err(e) = config::save_credentials(&backend_url, &result.access_token) {
            tracing::warn!("Failed to save credentials to config: {}", e);
        }
    }
    let launcher_name = args
        .name
        .or(config.name)
        .unwrap_or_else(session_lib::proxy_session::hostname_or_unknown);

    let launcher_id = config::persistent_launcher_id();

    tracing::info!(
        "Starting launcher '{}' (id: {})",
        launcher_name,
        launcher_id
    );
    tracing::info!("Backend URL: {}", backend_url);
    tracing::debug!("Max sessions: {}", args.max_sessions);

    if !config.sessions.is_empty() {
        tracing::info!(
            "Discarding {} launcher-local expected session(s); backend DB is authoritative",
            config.sessions.len()
        );
        if let Err(e) = config::clear_sessions() {
            tracing::warn!("Failed to clear launcher-local expected sessions: {}", e);
        }
    }

    let (process_manager, exit_rx) =
        process_manager::ProcessManager::new(backend_url.clone(), args.max_sessions);

    connection::run_launcher_loop(
        &backend_url,
        launcher_id,
        &launcher_name,
        args.auth_token,
        process_manager,
        exit_rx,
    )
    .await
}

/// `agent-portal login` — authenticate via device flow and save the token
async fn cmd_login(args: &Args) -> anyhow::Result<()> {
    let config = config::load_config_checked()?;
    let backend_url = resolve_backend_url(args.backend_url.clone(), config.backend_url);

    println!("Authenticating with {}...", backend_url);
    let result = portal_auth::device_flow_login(&backend_url, None).await?;
    // Store the resolved backend_url with the token so switching servers
    // (e.g. `login --backend-url wss://newhost`) sticks — a token minted by
    // one server won't authenticate against another.
    config::save_credentials(&backend_url, &result.access_token)?;
    println!();
    println!("Logged in as {}", result.user_email);
    println!(
        "Credentials for {} saved to {}",
        backend_url,
        config::config_path_display()
    );
    Ok(())
}

/// `agent-portal update` — update binary and restart service if running
async fn cmd_update() -> anyhow::Result<()> {
    match portal_update::startup_auto_update(BINARY_PREFIX, crate::BUILD_INFO.version, true).await {
        Ok(true) => {
            println!("agent-portal updated successfully.");
            // Restart the service if it's installed and running
            if service::is_installed() {
                service::sync()?;
                println!("Restarting system service...");
                service::restart()?;
                println!("Service restarted.");
            }
        }
        Ok(false) => {
            println!("agent-portal is already up to date.");
        }
        Err(e) => {
            anyhow::bail!("Update failed: {}", e);
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod worker_argv_tests {
    use super::{Args, Command};
    use clap::Parser;

    /// The exact argv a shared-host controller gives a worker pod
    /// (`shared-host-controller/src/pods.rs`) parses, whatever the
    /// user-chosen session name looks like.
    #[test]
    fn controller_argv_parses_with_hyphenated_session_names() {
        for name in ["-rf", "--resume", "-- spaced -x", "plain"] {
            let argv = [
                "agent-portal".to_owned(),
                "worker".to_owned(),
                "--session-id".to_owned(),
                "00000000-0000-0000-0000-000000000001".to_owned(),
                "--agent".to_owned(),
                "codex".to_owned(),
                format!("--session-name={name}"),
                "--backend-url".to_owned(),
                "wss://portal.example".to_owned(),
            ];
            let args = Args::try_parse_from(&argv).unwrap_or_else(|e| panic!("{name}: {e}"));
            let Some(Command::Worker(worker)) = args.command else {
                panic!("{name}: not the worker command");
            };
            assert_eq!(worker.session_name.as_deref(), Some(name));
            assert!(!worker.resume, "{name}");
        }
    }
}
