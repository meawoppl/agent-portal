use serde::{Deserialize, Serialize};

/// Which agent CLI backs a session
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum AgentType {
    #[default]
    Claude,
    Codex,
    /// Meta Muse Code (`muse` CLI) — journal-stream agent, spawn-per-turn.
    Muse,
    /// Google Antigravity (`localharness`) preview agent.
    Antigravity,
}

impl AgentType {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentType::Claude => "claude",
            AgentType::Codex => "codex",
            AgentType::Muse => "muse",
            AgentType::Antigravity => "antigravity",
        }
    }

    /// Parse a stored/transmitted agent-type string, falling back to the
    /// default (`Claude`) on unknown or garbage input. The DB keeps
    /// `agent_type` as text, so every read path needs the same tolerant
    /// decode — one helper instead of a dozen `parse().unwrap_or(_)` spells.
    pub fn parse_or_default(s: &str) -> Self {
        s.parse().unwrap_or_default()
    }

    /// Human-facing label ("Claude", "Codex", "Muse") for dropdowns, chips,
    /// and settings titles. Single source of truth so the frontend never
    /// re-matches the enum just to capitalize the wire name.
    pub fn display_name(self) -> &'static str {
        match self {
            AgentType::Claude => "Claude",
            AgentType::Codex => "Codex",
            AgentType::Muse => "Muse",
            AgentType::Antigravity => "Antigravity",
        }
    }

    /// The command that installs this agent's CLI, as structured data so the
    /// launcher (which runs it) and the frontend (which displays it for the
    /// user to confirm) agree on exactly one thing.
    ///
    /// Claude uses Anthropic's **native installer** (a standalone binary
    /// into `~/.local/bin`, which the launcher's service PATH already
    /// includes — see `launcher::service::path_with_local_bin`). It replaced
    /// `npm install -g @anthropic-ai/claude-code`, which failed on stock
    /// hosts two independent ways: the CLI requires node >= 22 (EBADENGINE
    /// on distro node), and the default global prefix `/usr/local/lib` is
    /// root-owned (EACCES for the launcher's user). The native binary
    /// bundles its runtime and installs per-user, so neither applies.
    ///
    /// Muse likewise ships only an installer script at 0.1.0 (no
    /// npm/Homebrew package, no self-update subcommand). For both, the
    /// pipeline is wrapped in `bash -c` with **static** arguments — no
    /// interpolation, no injection surface — and the confirmation modal
    /// renders the whole line via [`AgentInstallCommand::display`], so the
    /// user sees they are piping a remote script to a shell before they
    /// approve it.
    ///
    /// Codex stays on npm: OpenAI publishes no curl installer, and its npm
    /// package bundles a native binary (no node-version cliff). It installs
    /// with `--prefix ~/.local`, so the binary lands in `~/.local/bin` like
    /// Claude's: the default global prefix is root-owned on distro node, where
    /// a plain `npm install -g` fails with EACCES for the launcher's user. npm
    /// expands the leading `~/` itself, so no shell is involved and the
    /// displayed line runs as shown. Windows uses
    /// [`AgentType::windows_install_command`].
    pub fn install_command(self) -> AgentInstallCommand {
        match self {
            AgentType::Claude => AgentInstallCommand {
                program: "bash",
                args: vec!["-c", "curl -fsSL https://claude.ai/install.sh | bash"],
            },
            AgentType::Codex => AgentInstallCommand {
                program: "npm",
                args: vec!["install", "-g", "--prefix", "~/.local", "@openai/codex"],
            },
            AgentType::Muse => AgentInstallCommand {
                program: "bash",
                args: vec!["-c", "curl -fsSL https://dev.meta.ai/install.sh | bash"],
            },
            AgentType::Antigravity => AgentInstallCommand {
                program: "bash",
                args: vec![
                    "-c",
                    "set -euo pipefail; tmp=$(mktemp -d); python3 -m pip download google-antigravity --no-deps -d \"$tmp\"; mkdir -p ~/.local/bin; unzip -o -j \"$tmp\"/*.whl 'google/antigravity/bin/localharness' -d ~/.local/bin; chmod +x ~/.local/bin/localharness",
                ],
            },
        }
    }

    /// The install command on a Windows launcher. Codex keeps npm's default
    /// global prefix there: `%APPDATA%\npm` is already per-user and on PATH,
    /// whereas `~/.local` would leave `codex` off PATH (npm puts Windows
    /// shims in the prefix itself, not in `bin`).
    pub fn windows_install_command(self) -> AgentInstallCommand {
        match self {
            AgentType::Codex => AgentInstallCommand {
                program: "npm",
                args: vec!["install", "-g", "@openai/codex"],
            },
            other => other.install_command(),
        }
    }
}

/// A resolved install command: a program and its arguments, ready to spawn or
/// to render as `program args…` for a confirmation prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInstallCommand {
    pub program: &'static str,
    pub args: Vec<&'static str>,
}

impl AgentInstallCommand {
    /// The command as a single shell-style line, e.g.
    /// `npm install -g @openai/codex`. Display only — the launcher spawns
    /// `program`/`args` directly, never a shell.
    pub fn display(&self) -> String {
        let mut line = String::from(self.program);
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }
}

impl std::fmt::Display for AgentType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AgentType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(AgentType::Claude),
            "codex" => Ok(AgentType::Codex),
            "muse" => Ok(AgentType::Muse),
            "antigravity" | "localharness" => Ok(AgentType::Antigravity),
            other => Err(format!("unknown agent type: {}", other)),
        }
    }
}
