//! `agent-portal plugin` subcommands.
//!
//! This is intentionally launcher-local: plugins install into a user-owned
//! checkout directory, run on the same host as the agent session, and reuse the
//! existing `agent-portal forward` path for session surfaces.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use shared::plugin_manifest::InstallSection;
use shared::plugin_manifest::{RuntimeManifest, ToolchainSection};

use crate::config::{self, InstalledPlugin};

mod process;
use process::{log_tail, stop_surface_process, surface_alive, PluginProcess};
#[cfg(test)]
use process::{plugin_command_env, prepare_plugin_home};

pub(crate) const MANIFEST: &str = "agent-portal-plugin.toml";
const SURFACE_STATE_FILE: &str = "surface.json";
const SURFACE_LOG_FILE: &str = "surface.log";
const SURFACE_LOG_TAIL_LINES: usize = 40;
const SURFACE_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

type PluginManifest = RuntimeManifest<toml::Value>;

struct PluginRuntime {
    name: String,
    root: PathBuf,
    installed: InstalledPlugin,
    manifest: PluginManifest,
    dirs: PluginRuntimeDirs,
}

struct PluginRuntimeDirs {
    portal: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    toolchains: PathBuf,
    surfaces: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SurfaceState {
    plugin: String,
    port: u16,
    pid: Option<u32>,
    /// `pid` leads its own process group, so stopping signals the whole
    /// group. Records written before surfaces got their own group lack this.
    #[serde(default)]
    process_group: bool,
    #[serde(default)]
    managed: Option<uuid::Uuid>,
    command: String,
    cwd: String,
    session_id: String,
    health_path: Option<String>,
    started_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
struct RuntimeJson {
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    path: PathBuf,
    enabled: bool,
    plugin_home: PathBuf,
    toolchain_root: PathBuf,
    surface: Option<RuntimeSurfaceJson>,
    skills: Vec<RuntimeSkillJson>,
    commands: Vec<RuntimeCommandJson>,
    toolchains: Vec<RuntimeToolchainJson>,
    capabilities: std::collections::BTreeMap<String, toml::Value>,
}

#[derive(Debug, Serialize)]
struct RuntimeSurfaceJson {
    default_title: Option<String>,
    health_path: Option<String>,
    default_width_percent: Option<u8>,
    has_start: bool,
    has_stop: bool,
}

#[derive(Debug, Serialize)]
struct RuntimeSkillJson {
    name: String,
    path: PathBuf,
    agents: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RuntimeCommandJson {
    name: String,
    description: Option<String>,
    run: String,
}

#[derive(Debug, Serialize)]
struct RuntimeToolchainJson {
    name: String,
    description: Option<String>,
    home: PathBuf,
    has_install: bool,
    has_doctor: bool,
    env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SurfaceHealth {
    Stopped,
    Healthy,
    Unhealthy,
    Exited,
}

impl SurfaceHealth {
    fn label(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
            Self::Exited => "exited",
        }
    }
}

#[derive(Debug, Serialize)]
struct SurfaceStatusJson {
    plugin: String,
    state: SurfaceHealth,
    surface: Option<SurfaceState>,
    healthy: bool,
    log_tail: Vec<String>,
}

#[derive(Debug)]
struct SourceSpec {
    original: String,
    fetch: SourceFetch,
    subdir: PathBuf,
}

#[derive(Debug)]
enum SourceFetch {
    Git(String),
    Local(PathBuf),
}

pub fn list() -> Result<()> {
    let config = config::load_config();
    if config.plugins.is_empty() {
        println!("No plugins installed.");
        return Ok(());
    }
    for (name, installed) in &config.plugins {
        let state = if installed.enabled {
            "enabled"
        } else {
            "disabled"
        };
        println!("{name}\t{state}\t{}", installed.path);
    }
    Ok(())
}

pub fn info(name: &str) -> Result<()> {
    let runtime = load_runtime(name)?;
    let manifest = &runtime.manifest;
    println!(
        "{} ({name})",
        manifest.display_name.as_deref().unwrap_or(&runtime.name)
    );
    if let Some(description) = &manifest.description {
        println!("{description}");
    }
    if let Some(homepage) = &manifest.homepage {
        println!("homepage: {homepage}");
    }
    println!("path: {}", runtime.installed.path);
    println!("source: {}", runtime.installed.source);
    println!(
        "source_subdir: {}",
        runtime.installed.source_subdir.as_deref().unwrap_or(".")
    );
    println!(
        "status: {}",
        if runtime.installed.enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    println!("plugin_home: {}", runtime.dirs.portal.display());
    if !manifest.skills.is_empty() {
        println!("skills:");
        for skill in &manifest.skills {
            println!(
                "  - {} [{}] {}",
                skill.name,
                if skill.agents.is_empty() {
                    "all".to_string()
                } else {
                    skill.agents.join(",")
                },
                skill.path.display()
            );
        }
    }
    if !manifest.prompts.is_empty() {
        println!("prompts:");
        for prompt in &manifest.prompts {
            println!("  - {} {}", prompt.name, prompt.path.display());
        }
    }
    if !manifest.commands.is_empty() {
        println!("commands:");
        for command in &manifest.commands {
            println!(
                "  - {} {}",
                command.name,
                command
                    .description
                    .as_deref()
                    .map(|value| format!("— {value}"))
                    .unwrap_or_default()
            );
        }
    }
    if !manifest.toolchains.is_empty() {
        println!("toolchains:");
        for toolchain in &manifest.toolchains {
            println!(
                "  - {} {}",
                toolchain.name,
                toolchain
                    .description
                    .as_deref()
                    .map(|value| format!("— {value}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

pub fn runtime(name: &str, json: bool) -> Result<()> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    if json {
        let value = RuntimeJson {
            name: runtime.name.clone(),
            display_name: runtime.manifest.display_name.clone(),
            description: runtime.manifest.description.clone(),
            path: runtime.root.clone(),
            enabled: runtime.installed.enabled,
            plugin_home: runtime.dirs.portal.clone(),
            toolchain_root: runtime.dirs.toolchains.clone(),
            surface: runtime
                .manifest
                .surface
                .as_ref()
                .map(|surface| RuntimeSurfaceJson {
                    default_title: surface.default_title.clone(),
                    health_path: surface.health_path.clone(),
                    default_width_percent: surface.default_width_percent,
                    has_start: surface.start.is_some(),
                    has_stop: surface.stop.is_some(),
                }),
            skills: runtime
                .manifest
                .skills
                .iter()
                .map(|skill| RuntimeSkillJson {
                    name: skill.name.clone(),
                    path: runtime.root.join(&skill.path),
                    agents: skill.agents.clone(),
                })
                .collect(),
            commands: runtime
                .manifest
                .commands
                .iter()
                .map(|command| RuntimeCommandJson {
                    name: command.name.clone(),
                    description: command.description.clone(),
                    run: command.run.clone(),
                })
                .collect(),
            toolchains: runtime
                .manifest
                .toolchains
                .iter()
                .map(|toolchain| RuntimeToolchainJson {
                    name: toolchain.name.clone(),
                    description: toolchain.description.clone(),
                    home: toolchain_home(&runtime, toolchain),
                    has_install: toolchain.install.is_some(),
                    has_doctor: toolchain.doctor.is_some(),
                    env: toolchain.env.clone(),
                })
                .collect(),
            capabilities: runtime.manifest.capabilities.clone(),
        };
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        info(name)?;
        if let Some(surface) = &runtime.manifest.surface {
            println!("surface:");
            println!(
                "  title: {}",
                surface
                    .default_title
                    .as_deref()
                    .or(runtime.manifest.display_name.as_deref())
                    .unwrap_or(&runtime.name)
            );
            println!("  width: {}%", surface.default_width_percent.unwrap_or(50));
            println!(
                "  health: {}",
                surface.health_path.as_deref().unwrap_or("/")
            );
        }
    }
    Ok(())
}

pub fn skills(name: Option<&str>) -> Result<()> {
    let config = config::load_config();
    let mut rows = Vec::new();
    for (plugin_name, installed) in config.plugins {
        if let Some(name) = name {
            if plugin_name != name {
                continue;
            }
        }
        if !installed.enabled {
            continue;
        }
        let root = PathBuf::from(&installed.path);
        let manifest = load_manifest(&root)?;
        for skill in manifest.skills {
            let path = root.join(&skill.path);
            rows.push((
                plugin_name.clone(),
                skill.name,
                skill.agents,
                path.display().to_string(),
            ));
        }
    }
    if rows.is_empty() {
        println!("No plugin skills found.");
        return Ok(());
    }
    for (plugin, skill, agents, path) in rows {
        let agents = if agents.is_empty() {
            "all".to_string()
        } else {
            agents.join(",")
        };
        println!("{plugin}:{skill}\t{agents}\t{path}");
    }
    Ok(())
}

pub fn toolchains(name: &str, json: bool) -> Result<()> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    if json {
        let value = runtime
            .manifest
            .toolchains
            .iter()
            .map(|toolchain| RuntimeToolchainJson {
                name: toolchain.name.clone(),
                description: toolchain.description.clone(),
                home: toolchain_home(&runtime, toolchain),
                has_install: toolchain.install.is_some(),
                has_doctor: toolchain.doctor.is_some(),
                env: toolchain.env.clone(),
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if runtime.manifest.toolchains.is_empty() {
        println!("plugin `{name}` declares no managed toolchains.");
        return Ok(());
    }
    for toolchain in &runtime.manifest.toolchains {
        println!(
            "{}\t{}\t{}",
            toolchain.name,
            toolchain
                .description
                .as_deref()
                .unwrap_or("managed plugin toolchain"),
            toolchain_home(&runtime, toolchain).display()
        );
    }
    Ok(())
}

pub fn setup(name: &str, toolchain_name: Option<&str>) -> Result<()> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    if let Some(toolchain_name) = toolchain_name {
        let toolchain = runtime
            .manifest
            .toolchains
            .iter()
            .find(|candidate| candidate.name == toolchain_name)
            .ok_or_else(|| {
                anyhow!("plugin `{name}` does not declare toolchain `{toolchain_name}`")
            })?;
        let Some(command) = toolchain.install.as_deref() else {
            bail!("toolchain `{toolchain_name}` does not declare an install command");
        };
        let home = toolchain_home(&runtime, toolchain);
        PluginProcess::new(&runtime).run(
            command,
            Some(&[
                ("toolchain", toolchain.name.clone()),
                ("toolchain_home", home.display().to_string()),
            ]),
        )
    } else if let Some(command) = runtime.manifest.install.setup.as_deref() {
        PluginProcess::new(&runtime).run(command, None)
    } else {
        bail!("plugin `{name}` does not declare install.setup")
    }
}

mod install;
pub use install::{install, remove, update};

pub fn set_enabled(name: &str, enabled: bool) -> Result<()> {
    config::set_plugin_enabled(name, enabled)?;
    println!("{name} {}", if enabled { "enabled" } else { "disabled" });
    Ok(())
}

pub fn doctor(name: &str) -> Result<()> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    let Some(command) = runtime.manifest.install.doctor.as_deref() else {
        bail!("plugin `{name}` does not declare an install.doctor command");
    };
    PluginProcess::new(&runtime).run(command, None)
}

mod surface;
use surface::halt_surface_quietly;
pub(crate) use surface::surface_action;
pub use surface::{open, restart, start, status, stop};

/// One `[[commands]]` entry resolved for a session (#2161).
pub(crate) struct CommandInvocation {
    /// What Portal runs: the plugin's environment, from the plugin's
    /// directory, as for its other commands.
    pub command: Command,
    /// The exact command line, shown for approval and kept as provenance.
    pub line: String,
    /// A stale-preview check over the request, the resolved line, its
    /// environment and the manifest bytes (not the contents of files the
    /// line runs), so approving one preview runs nothing if any of those
    /// changed before the run. Not an authorization token: the backend's
    /// owner check is the security boundary.
    pub fingerprint: String,
}

/// Resolve a plugin command. `{cwd}` and `{session_id}` come from the
/// session; `args` are shell-quoted onto `run`, and only for a command that
/// accepts them.
pub(crate) fn command_invocation(
    name: &str,
    command: &str,
    args: &[String],
    session_id: &str,
    cwd: &Path,
) -> Result<CommandInvocation> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    let entry = runtime
        .manifest
        .commands
        .iter()
        .find(|c| c.name == command)
        .ok_or_else(|| anyhow!("plugin `{name}` has no command `{command}`"))?;
    if !args.is_empty() && !entry.accepts_args {
        bail!("`{name}:{command}` takes no arguments");
    }
    let process = PluginProcess::new(&runtime);
    let mut line = process.expand(
        &entry.run,
        Some(&[
            ("session_id", session_id.to_string()),
            ("cwd", cwd.display().to_string()),
        ]),
    );
    for arg in args {
        line.push(' ');
        line.push_str(&process::shell_quote(arg));
    }
    let fingerprint = {
        use std::hash::{BuildHasher, Hash, Hasher};
        // Seeded per launcher process, so a preview from before a restart
        // never matches. Not a cryptographic MAC.
        static KEY: std::sync::OnceLock<std::collections::hash_map::RandomState> =
            std::sync::OnceLock::new();
        let mut hasher = KEY.get_or_init(Default::default).build_hasher();
        (name, command, args, session_id, cwd, &line).hash(&mut hasher);
        process::plugin_command_env(&runtime).hash(&mut hasher);
        runtime.root.hash(&mut hasher);
        std::fs::read(runtime.root.join(MANIFEST))
            .with_context(|| format!("failed to read `{name}`'s manifest"))?
            .hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    let command = process.command(&line)?;
    Ok(CommandInvocation {
        command,
        line,
        fingerprint,
    })
}

fn installed_plugin(name: &str) -> Result<InstalledPlugin> {
    config::load_config()
        .plugins
        .get(name)
        .cloned()
        .ok_or_else(|| anyhow!("plugin `{name}` is not installed"))
}

fn load_runtime(name: &str) -> Result<PluginRuntime> {
    let installed = installed_plugin(name)?;
    let root = PathBuf::from(&installed.path);
    let manifest = load_manifest(&root)?;
    let dirs = PluginRuntimeDirs::new(&root);
    Ok(PluginRuntime {
        name: name.to_string(),
        root,
        installed,
        manifest,
        dirs,
    })
}

impl PluginRuntimeDirs {
    fn new(root: &Path) -> Self {
        let portal = root.join(".portal");
        Self {
            home: portal.join("home"),
            cache: portal.join("cache"),
            config: portal.join("config"),
            data: portal.join("data"),
            state: portal.join("state"),
            toolchains: portal.join("toolchains"),
            surfaces: portal.join("state").join("surfaces"),
            portal,
        }
    }
}

fn ensure_enabled(name: &str, plugin: &InstalledPlugin) -> Result<()> {
    if plugin.enabled {
        Ok(())
    } else {
        bail!("plugin `{name}` is disabled")
    }
}

pub(crate) fn load_manifest(root: &Path) -> Result<PluginManifest> {
    let path = root.join(MANIFEST);
    let body = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    toml::from_str(&body).with_context(|| format!("failed to parse {}", path.display()))
}

fn validate_plugin_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(())
    } else {
        bail!("invalid plugin name `{name}`; use lowercase letters, digits, and hyphens")
    }
}

fn parse_source(source: &str) -> Result<SourceSpec> {
    let (base, subdir) = split_subdir(source);
    let subdir = subdir
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let fetch = if let Some(repo) = base.strip_prefix("github:") {
        SourceFetch::Git(format!("https://github.com/{repo}.git"))
    } else if base.starts_with("https://") || base.starts_with("git@") {
        SourceFetch::Git(base.to_string())
    } else {
        SourceFetch::Local(PathBuf::from(base))
    };
    Ok(SourceSpec {
        original: source.to_string(),
        fetch,
        subdir,
    })
}

fn split_subdir(source: &str) -> (&str, Option<&str>) {
    if let Some(rest) = source.strip_prefix("github:") {
        if let Some((repo, subdir)) = rest.split_once("//") {
            let base_len = "github:".len() + repo.len();
            return (&source[..base_len], Some(subdir.trim_start_matches('/')));
        }
        return (source, None);
    }
    if let Some((base, subdir)) = source.split_once(".git//") {
        let base_len = base.len() + ".git".len();
        return (&source[..base_len], Some(subdir.trim_start_matches('/')));
    }
    if let Some((base, subdir)) = source.rsplit_once("//") {
        if base.starts_with('.') || base.starts_with('/') {
            return (base, Some(subdir.trim_start_matches('/')));
        }
    }
    (source, None)
}

/// A fetched plugin source in a temp directory, deleted on drop.
struct StagingDir(PathBuf);

impl StagingDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn materialize_source(spec: &SourceSpec, reference: Option<&str>) -> Result<StagingDir> {
    let dir = StagingDir(std::env::temp_dir().join(format!(
        "agent-portal-plugin-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    )));
    match &spec.fetch {
        SourceFetch::Git(url) => {
            run_cmd(
                Path::new("."),
                "git",
                &[
                    OsStr::new("clone"),
                    OsStr::new("--depth"),
                    OsStr::new("1"),
                    OsStr::new(url),
                    dir.path().as_os_str(),
                ],
            )?;
            if let Some(reference) = reference {
                run_cmd(
                    dir.path(),
                    "git",
                    &[
                        OsStr::new("fetch"),
                        OsStr::new("origin"),
                        OsStr::new(reference),
                    ],
                )?;
                run_cmd(
                    dir.path(),
                    "git",
                    &[OsStr::new("checkout"), OsStr::new(reference)],
                )?;
            }
        }
        SourceFetch::Local(path) => {
            let path = path
                .canonicalize()
                .with_context(|| format!("failed to resolve {}", path.display()))?;
            copy_dir(&path, dir.path())?;
        }
    }
    Ok(dir)
}

/// Full commit of a git checkout, if `dir` is one.
fn git_revision(dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|rev| shared::strings::is_non_empty(rev))
}

/// Whether the recorded git source has moved past the installed revision.
/// `None` when the source is not git or the remote cannot be reached.
pub(crate) fn update_available(installed: &InstalledPlugin) -> Option<bool> {
    let installed_rev = installed.revision.as_deref()?;
    let SourceFetch::Git(url) = parse_source(&installed.source).ok()?.fetch else {
        return None;
    };
    let reference = installed.reference.as_deref().unwrap_or("HEAD");
    let output = Command::new("git")
        .args(["ls-remote", &url, reference])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let remote = stdout.split_whitespace().next()?;
    Some(remote != installed_rev)
}

fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    if !src.is_dir() {
        bail!("{} is not a directory", src.display());
    }
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        if ty.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            copy_dir(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
            let perms = std::fs::metadata(&from)?.permissions();
            std::fs::set_permissions(&to, perms)?;
        }
    }
    Ok(())
}

fn run_manifest_command(root: &Path, command: &str) -> Result<()> {
    let runtime = PluginRuntime {
        name: root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("plugin")
            .to_string(),
        root: root.to_path_buf(),
        installed: InstalledPlugin {
            path: root.display().to_string(),
            source: "manifest-command".to_string(),
            source_subdir: None,
            reference: None,
            enabled: true,
            installed_at: chrono::Utc::now(),
            revision: None,
        },
        manifest: load_manifest(root)?,
        dirs: PluginRuntimeDirs::new(root),
    };
    PluginProcess::new(&runtime).run(command, None)
}

fn surface_log_path(runtime: &PluginRuntime) -> PathBuf {
    runtime.dirs.surfaces.join(SURFACE_LOG_FILE)
}

fn toolchain_home(runtime: &PluginRuntime, toolchain: &ToolchainSection) -> PathBuf {
    toolchain
        .home
        .as_ref()
        .map(|home| {
            if home.is_absolute() {
                home.clone()
            } else {
                runtime.root.join(home)
            }
        })
        .unwrap_or_else(|| runtime.dirs.toolchains.join(&toolchain.name))
}

fn current_session_id() -> String {
    std::env::var("PORTAL_SESSION_ID")
        .or_else(|_| std::env::var("CLAUDE_CODE_SESSION_ID"))
        .or_else(|_| std::env::var("CODEX_THREAD_ID"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn surface_state_path(runtime: &PluginRuntime) -> PathBuf {
    runtime.dirs.surfaces.join(SURFACE_STATE_FILE)
}

fn surface_state(runtime: &PluginRuntime) -> Result<Option<SurfaceState>> {
    let path = surface_state_path(runtime);
    if !path.is_file() {
        return Ok(None);
    }
    let body = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(Some(serde_json::from_str(&body).with_context(|| {
        format!("failed to parse {}", path.display())
    })?))
}

fn write_surface_state(runtime: &PluginRuntime, state: &SurfaceState) -> Result<()> {
    std::fs::create_dir_all(&runtime.dirs.surfaces)?;
    let path = surface_state_path(runtime);
    std::fs::write(&path, serde_json::to_string_pretty(state)?)
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Health probes get a per-request timeout so a server that accepts the TCP
/// connection but never answers cannot stall startup past its deadline.
fn health_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap_or_default()
}

async fn surface_healthy(state: &SurfaceState) -> bool {
    let path = state.health_path.as_deref().unwrap_or("/");
    let url = format!("http://127.0.0.1:{}{}", state.port, path);
    health_client()
        .get(url)
        .send()
        .await
        .map(|resp| resp.status().is_success())
        .unwrap_or(false)
}

fn run_cmd(cwd: &Path, program: &str, args: &[&OsStr]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .status()
        .with_context(|| format!("failed to run {program}"))?;
    if status.success() {
        Ok(())
    } else {
        bail!("{program} exited with {status}")
    }
}

fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

async fn wait_for_health(
    exited: &std::sync::OnceLock<std::process::ExitStatus>,
    port: u16,
    health_path: Option<&str>,
) -> Result<()> {
    let path = health_path.unwrap_or("/");
    let url = format!("http://127.0.0.1:{port}{path}");
    let client = health_client();
    let deadline = std::time::Instant::now() + SURFACE_HEALTH_TIMEOUT;
    loop {
        if let Some(status) = exited.get() {
            bail!("plugin surface exited with {status} before becoming healthy");
        }
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                return Ok(());
            }
        }
        if std::time::Instant::now() >= deadline {
            bail!(
                "plugin surface did not become healthy at {url} within {}s",
                SURFACE_HEALTH_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn path_display(path: &Path) -> String {
    if path.as_os_str().is_empty() || path == Path::new(".") {
        ".".to_string()
    } else {
        path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_runtime(root: PathBuf) -> PluginRuntime {
        PluginRuntime {
            name: "kicad-pcb".to_string(),
            root: root.clone(),
            installed: InstalledPlugin {
                path: root.display().to_string(),
                source: "test".to_string(),
                source_subdir: None,
                reference: None,
                enabled: true,
                installed_at: chrono::Utc::now(),
                revision: None,
            },
            manifest: PluginManifest {
                name: "kicad-pcb".to_string(),
                display_name: None,
                description: None,
                homepage: None,
                install: InstallSection::default(),
                surface: None,
                skills: Vec::new(),
                prompts: Vec::new(),
                commands: Vec::new(),
                toolchains: Vec::new(),
                capabilities: std::collections::BTreeMap::new(),
            },
            dirs: PluginRuntimeDirs::new(&root),
        }
    }

    #[test]
    fn plugin_commands_use_plugin_local_home_and_xdg_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kicad-pcb");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = test_runtime(root.clone());

        prepare_plugin_home(&root).unwrap();

        for name in ["home", "cache", "config", "data", "state", "toolchains"] {
            assert!(root.join(".portal").join(name).is_dir());
        }
        assert!(root.join(".portal/state/surfaces").is_dir());

        let env = plugin_command_env(&runtime);
        let get = |key: &str| {
            env.iter()
                .find_map(|(k, v)| (*k == key).then_some(v.as_str()))
                .unwrap()
        };

        assert_eq!(get("AGENT_PORTAL_PLUGIN_DIR"), root.display().to_string());
        assert_eq!(
            get("AGENT_PORTAL_PLUGIN_HOME"),
            root.join(".portal").display().to_string()
        );
        assert_eq!(
            get("AGENT_PORTAL_PLUGIN_TOOLCHAIN_ROOT"),
            root.join(".portal/toolchains").display().to_string()
        );
        assert_eq!(get("HOME"), root.join(".portal/home").display().to_string());
        assert_eq!(
            get("XDG_CACHE_HOME"),
            root.join(".portal/cache").display().to_string()
        );
        assert_eq!(
            get("XDG_CONFIG_HOME"),
            root.join(".portal/config").display().to_string()
        );
        assert_eq!(
            get("XDG_DATA_HOME"),
            root.join(".portal/data").display().to_string()
        );
        assert_eq!(
            get("XDG_STATE_HOME"),
            root.join(".portal/state").display().to_string()
        );
    }

    #[test]
    #[cfg(unix)]
    fn synchronous_and_surface_commands_share_cwd_and_environment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin with ' quotes");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = test_runtime(root.clone());
        let process = PluginProcess::new(&runtime);
        process
            .run(
                "printf '%s\\n' \"$PWD\" \"$HOME\" > {plugin_dir}/context.txt",
                None,
            )
            .unwrap();
        let log = root.join("surface.log");
        let mut child = process
            .spawn_surface("printf '%s\\n' \"$PWD\" \"$HOME\"", &log)
            .unwrap();
        assert!(child.wait().unwrap().success());
        let expected = format!(
            "{}\n{}\n",
            root.display(),
            root.join(".portal/home").display()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("context.txt")).unwrap(),
            expected
        );
        assert_eq!(std::fs::read_to_string(log).unwrap(), expected);
        let error = process.run("exit 127", None).unwrap_err().to_string();
        assert!(error.contains("not found on PATH"));
    }

    #[test]
    fn toolchain_placeholder_expands_to_managed_home() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kicad-pcb");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = test_runtime(root.clone());
        let toolchain = ToolchainSection {
            name: "kicad".to_string(),
            description: None,
            home: None,
            install: None,
            doctor: None,
            env: std::collections::BTreeMap::new(),
        };

        let command = PluginProcess::new(&runtime).expand(
            "echo {toolchain_home} {toolchain_root}",
            Some(&[(
                "toolchain_home",
                toolchain_home(&runtime, &toolchain).display().to_string(),
            )]),
        );

        assert_eq!(
            command,
            format!(
                "echo '{}' '{}'",
                root.join(".portal/toolchains/kicad").display(),
                root.join(".portal/toolchains").display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn stopping_a_surface_reaps_children_of_the_sh_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("kicad-pcb");
        std::fs::create_dir_all(&root).unwrap();
        let runtime = test_runtime(root.clone());
        let log = root.join("surface.log");
        // The `sh -c` wrapper stays the parent of its server, which is the
        // shape that orphaned servers when only the wrapper was killed. The
        // child also ignores SIGTERM and outlives the leader, so the stop has
        // to keep probing the group and escalate to SIGKILL.
        let mut child = PluginProcess::new(&runtime)
            .spawn_surface("(trap '' TERM; exec sleep 300) & echo booted; wait", &log)
            .unwrap();
        let pid = child.id();
        let state = SurfaceState {
            plugin: "kicad-pcb".to_string(),
            port: 0,
            pid: Some(pid),
            process_group: true,
            managed: None,
            command: String::new(),
            cwd: String::new(),
            session_id: String::new(),
            health_path: None,
            started_at: chrono::Utc::now(),
        };
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while log_tail(&log, 5).is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(surface_alive(&state));

        stop_surface_process(&state).unwrap();

        assert!(!surface_alive(&state), "the surface process group survived");
        assert_eq!(log_tail(&log, 5), vec!["booted".to_string()]);
    }

    #[test]
    fn log_tail_returns_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("surface.log");
        assert!(log_tail(&path, 3).is_empty());
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();
        assert_eq!(log_tail(&path, 2), vec!["c".to_string(), "d".to_string()]);
        assert_eq!(log_tail(&path, 10).len(), 4);
    }
}
