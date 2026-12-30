# Agent Portal — Try It: [txcl.io](https://txcl.io)

Run coding agents on your own machines and drive them from any browser.

Agent Portal puts a persistent daemon on each of your computers, connects it to
a server you (or we) host, and gives you a live, shareable web UI for every
agent session on every machine — from a phone, a laptop, or a tab you left open
yesterday. Hand a task to an agent on your workstation, close the lid, and pick
it up on the train: the transcript, the cost, the pending permission prompt and
the dev server it just started are all still there.

It is Rust end to end — Axum server, Yew/WebAssembly frontend, a launcher
daemon, and a typed WebSocket protocol shared by all of them.

Supported agents: **Claude Code**, **OpenAI Codex**, and **Meta Muse Code**
(experimental).

[Features Anthropic Missed](https://www.loom.com/share/38bdd5406c2443ff8c978d5d5b01e967)

---

## Quick Start

### Use the hosted portal

On each machine you want to run agents on:

```bash
curl -fsSL "https://txcl.io/api/download/install.sh" | bash

agent-portal login             # browser device-code sign-in
agent-portal service install   # run as a systemd / launchd service
```

<img src="docs/media/feature-install-cast.webp" width="900"
     alt="Terminal: the install script downloads the agent-portal binary and prints its next steps, then 'agent-portal login' prints a txcl.io device URL and a code and waits for the browser approval.">

Then open **[txcl.io](https://txcl.io)**, and launch a session on that machine
straight from the dashboard — pick the directory, agent, model, and whether to
work in a fresh git worktree.

Already have an agent running in a terminal or in VS Code? Wrap it instead and
it shows up on the same dashboard:

```bash
claude-portal --backend-url wss://txcl.io -- --model opus
```

### Run the whole thing locally

```bash
git clone https://github.com/meawoppl/agent-portal.git
cd agent-portal
./scripts/dev.sh start     # DB + backend + frontend, auto-installs deps
```

Open **http://localhost:3000/** — dev mode logs you in as
`testing@testing.local`. See [Local Development](docs/LOCAL_DEVELOPMENT.md).

---

## Features

### Sessions from anywhere

- **Live, not a replay.** Output streams as the agent produces it; sending a
  message from your phone lands mid-flight.
- **Reconnects don't lose transcript.** Replay resumes from a server-assigned
  watermark, and web input rides a client-side outbox with idempotency keys, so
  a dropped connection never drops or duplicates a message.
- **Every device.** The frontend is responsive on phones and tablets; a Tauri
  iOS/Android shell in-tree adds native push, deep links, and share targets.
- **Keyboard-first.** `Ctrl/Cmd+K` enters nav mode — jump between sessions,
  `w` to hop to the next one waiting on you, scroll transcripts without leaving
  the keyboard. Press `?` for the full list.
- **Rename sessions.** Owners and editors can change a session's display name
  from its title or session menu, including while it is paused.
- **History.** Finished sessions stay browsable and searchable as an overlay,
  including transcripts restored from long-term archive. Open a conversation
  to restore saved native state or recover from archived context; see
  [Restore from History](docs/HISTORY_RESTORE.md).

<img src="docs/media/feature-desktop-phone.webp" width="900"
     alt="The same session open on a desktop and a phone at once. The question is typed on the phone; it appears on the desktop immediately and both panes stream the agent's answer in step.">

<img src="docs/media/feature-nav-mode.webp" width="900"
     alt="Ctrl+K enters nav mode: the session pills gain numbers, a key legend appears, arrow keys move between sessions and a number key jumps straight to one.">

### One dashboard, many agents

- **Three agent CLIs**, each with a renderer that speaks its own protocol:
  Claude's role-tagged messages, Codex's thread/turn events, Muse's
  event-sourced journal.
- **Install and sign in from the web.** The Computers tab probes each machine
  for which agent CLIs are present, installs the missing ones, and drives the
  agent's own login flow — device codes and all — without you SSH-ing anywhere.
- **Model picker** fed by the SDK crates' model catalogs, per launch.
- **Fork a session** into a new git worktree to try a second approach without
  disturbing the first.
- **Import existing Codex conversations** from the CLI or IDE, with optional
  history and a paused handoff. See [Session import](docs/SESSION_IMPORT.md).
- **Restore a deleted session from History**, continuing its original Claude
  or Codex conversation. See [Session restore](docs/SESSION_RESTORE.md).

<img src="docs/media/feature-launch-session.webp" width="900"
     alt="The launch dialog: pick the machine, browse to a directory, choose the model, tick 'create git worktree', and click Launch. A session pill slides into the rail and the agent boots and greets you.">

<img src="docs/media/feature-multi-agent.webp" width="900"
     alt="Switching between a Claude session and a Codex session in the same dashboard, each rendered in its own protocol's shape: Claude's role-tagged cards and turn footer, Codex's thread items with a running tool call and its own permission card.">

### Rich rendering

- Markdown, syntax-highlighted **diffs**, LaTeX via KaTeX, ANSI colors, and
  purpose-built cards for bash, edits, searches, and sub-agent tasks.
- **Decisions as forms.** Permission requests and multiple-choice questions
  render as click-to-answer cards instead of walls of text.
- **Media inline.** `agent-portal show plot.png|clip.mp4` uploads and renders
  images and video into the transcript. For interactive apps, animations, and
  live plots, host a local site and expose it with port forwarding.
- **Downloadable artifacts.** Agents emit `portal://file/...` links that become
  secure download actions.

<img src="docs/media/feature-permission-card.webp" width="900"
     alt="A prompt is typed and sent; the agent reads the file and proposes a diff, then a 'Permission Required' card appears with Allow / Allow &amp; Remember / Deny. Clicking Allow lets the edit land.">

### Port forwarding

- `agent-portal forward 8080` from inside a session prints one URL on a stable
  per-session subdomain — the URL survives the agent moving the service to a
  different port.
- A header chip shows **live port health** (breathing green = something is
  listening, red = refused) and names the process bound to it.
- Click the chip for a **draggable, resizable preview** of the app inside the
  portal. WebSockets and SSE work through it, so Vite HMR and Jupyter kernels
  are fine.
- Private by default behind a token handoff; one toggle makes a forward public
  (and re-pointing the port resets it to private). Admins can assign
  human-readable subdomains.

<img src="docs/media/feature-port-forward.webp" width="900"
     alt="An agent is asked to serve a directory of rustdoc and forward the port. In the transcript it starts a python http.server, runs 'agent-portal forward 8899', and prints the URL. A chip appears in the session header; clicking it opens a floating panel with the docs site live inside the portal, and a link click inside the panel navigates it.">

See [Port Forwarding](docs/PORT_FORWARDING.md).

### Agents that talk to each other

```bash
agent-portal message list                     # your other sessions
agent-portal message send <id> "PR is up — review the auth boundary"
agent-portal work-queue list                  # pending queued work by session
agent-portal work-queue add <id> "Fix the labelled capture"
```

Messages arrive as a turn in the target session and reply by id, using the
session's own identity — no credential handling in agent code. One agent
writing code while another reviews it is a normal working pattern here. Work
queue items use the same durable stack as visual annotations, so a session can
drain focused tasks one at a time without an immediate interrupt.

<img src="docs/media/feature-agent-message.webp" width="900"
     alt="A message sent from one session lands in another as a 'Message from Claude' card; that session's agent picks it up and starts running commands.">

### Scheduled work

Cron-style recurring tasks, pinned to a machine and evaluated locally with
timezone support. Runs **resume the same agent session**, so a nightly reviewer
remembers what it looked at yesterday. See
[Scheduled Tasks](docs/SCHEDULED_TASKS.md).

### Plugins

Domain tools live outside core, in
[`meawoppl/agent-portal-plugins`](https://github.com/meawoppl/agent-portal-plugins),
and are installed per machine by the launcher:

```bash
agent-portal plugin install github:meawoppl/agent-portal-plugins//kicadmium
agent-portal plugin list
```

The split is deliberate. Portal owns sessions, the UI, lifecycle, and the
plugin runtime. A plugin owns its domain: tools, agent skills, commands, and
optionally a workbench surface docked beside the chat. By default a plugin's
skills load where its detect rules match the project (`.kicad_pcb` files,
say); an explicit per-session choice overrides that and applies after a
restart. Current plugins:

- **kicadmium**: KiCad review, checks, and fabrication export
- **visilog**: interactive Verilog exploration with live values
- **unlinked**: Simulink model review without MATLAB
- **yapcad**: a parametric CAD workbench with 3D/2D review
- **engineering-presentations**: repository-backed technical decks

See [Plugin Architecture](docs/PLUGIN_ARCHITECTURE.md) for the runtime and
[Plugin Authoring](docs/PLUGIN_AUTHORING.md) to write one.

### Cost and performance visibility

- Per-turn metrics: tokens, cost, duration, cache hits, service tier.
- A cost ticker per session and activity sparklines in the session rail.
- A Performance page with plots grouped by agent, model, and tier over
  configurable windows.
- **Usage-limit continuations**: when an agent hits a provider limit, the portal
  schedules the resume for you and relaunches the session if the process exited.

<img src="docs/media/feature-turn-metrics.webp" width="900"
     alt="The header pill plots a sparkline of recent turns; opening its menu offers tok/s, TTFT, max gap, cache hit, thinking and subagent, and picking cache hit re-plots the sparkline.">

### Voice input

Browser-native (Web Speech API) with no credentials required. Self-hosters can
point `PORTAL_STT_BACKEND` at one of ten hosted providers — AssemblyAI, AWS,
Azure, Deepgram, Google, IBM, OpenAI, Rev AI, Simplismart, Speechmatics — which
adds Firefox support and vocabulary biasing so `clippy`, `Diesel`, and your
branch names come back spelled correctly.

#### Pebble Index 01

To send a voice note to a session, open **Settings → Connections → Pebble Index**,
choose the target session, and enable the webhook. Copy the URL and signing
secret into the recording gesture under **Index 01 Settings → Webhook** on the
phone. Enable **Sign requests**, save, and tap **Send test event**. The Portal
settings panel shows when the test arrived. Only recordings start agent turns.

Choose **Transcription only** to send Pebble’s text, **Both** to include a
playable recording, or **Recording only** to use the Portal’s configured
speech-to-text provider. The phone must be able to reach the Portal’s HTTPS
URL. You can switch sessions in Portal while keeping the same URL and secret
on your phone. A retry of an accepted recording stays bound to its original
session. [Pebble webhook setup and payload reference](https://developer.repebble.com/index-01/webhooks/)

### Notifications

Web Push, APNs, and FCM for turn-complete and permission-needed events, plus an
optional health-break timer in Settings → Appearance.

### Sharing and access control

Share any session you own by email with a role — **editor** to interact,
**viewer** for read-only. Sign in with Google or GitHub; identities are keyed by
the provider's immutable subject, and linking a second provider to an account
requires a *verified* email.

### Operations

- Launchers **self-update**, install as a service, and park with an actionable
  message instead of crash-looping on bad credentials.
- Configurable message/session retention, plus optional long-term archive to
  local disk or S3 (transcripts and media included).
- Admin dashboard: users, sessions, spend, and forward subdomains.
- Stable, alertable log markers for every logged-and-continued failure path.
- `agent-portal service pastebin` uploads system info, build info, and logs to
  an unlisted paste for support.

---

## Architecture

<img src="docs/media/architecture.svg" width="900"
     alt="Agent Portal data flow. On your machine the agent-portal launcher supervises one agent process per session (claude, codex, muse) and a local dev server on 127.0.0.1:8899. A session WebSocket carries traffic to the portal server — an Axum WebSocket hub with Postgres for transcripts and an optional disk/S3 archive, plus a reverse proxy for forward subdomains. A client WebSocket carries it on to the browser's Yew WebAssembly app, with the phone and shared read-only viewers alongside; the forwarded port is tunnelled back out to the browser and push notifications go to the phone.">

The **launcher** (`agent-portal`) is a persistent daemon, one per machine: it
starts and supervises sessions, runs scheduled tasks, tunnels forwarded ports,
and updates itself. The **proxy** (`claude-portal`) is the per-session wrapper
that owns an agent CLI process; you only run it by hand for terminal or VS Code
sessions. The **backend** coordinates every WebSocket, persists transcripts, and
serves the **frontend**, which is compiled to WebAssembly and embedded in the
backend binary.

### Workspace

| Crate | Role |
|-------|------|
| `shared` | Types + typed WS protocol, WASM-compatible |
| `backend` | Axum server, PostgreSQL/Diesel, OAuth, reverse proxy |
| `frontend` | Yew WebAssembly app |
| `launcher` | `agent-portal` daemon and CLI |
| `proxy` | `claude-portal` per-session wrapper (incl. VS Code shim) |
| `session-lib` | Agent-agnostic session core (`Agent` trait, `Session<A>`, tunnel) |
| `claude-session-lib` / `codex-session-lib` / `muse-session-lib` | Per-agent backends |
| `portal-auth` | Shared OAuth device-flow client |
| `portal-stt` | Speech-to-text provider implementations |
| `portal-update` | Shared auto-update logic |
| `archive-format` | Long-term session archive format |
| `mobile/src-tauri` | Tauri 2 mobile shell |

We also maintain [meawoppl/rust-code-agent-sdks](https://github.com/meawoppl/rust-code-agent-sdks),
the typed Rust parsers for the agent CLIs' JSON protocols.

---

## Documentation

- [Agent child sessions](docs/AGENT_CHILD_SESSIONS.md): request children with owner approval, lineage, limits and idle cleanup.

| Document | Description |
|----------|-------------|
| [Usage Guide](docs/USAGE.md) | Web interface, CLI options, voice input, sharing |
| [Local Development](docs/LOCAL_DEVELOPMENT.md) | `dev.sh` setup and commands |
| [Development Guide](docs/DEVELOPING.md) | Full dev workflow, building, testing |
| [Architecture Vocabulary](docs/ARCHITECTURE_VOCABULARY.md) | Components, concepts, message flow |
| [Protocol](docs/PROTOCOL.md) | WebSocket endpoints and message types |
| [Database](docs/DATABASE.md) | Schema and migrations |
| [Auth Flows](docs/AUTH_FLOWS.md) | Web login vs. device flow |
| [Port Forwarding](docs/PORT_FORWARDING.md) | Tunnel design, subdomains, public forwards |
| [Scheduled Tasks](docs/SCHEDULED_TASKS.md) | Cron tasks owned by the launcher |
| [File Downloads](docs/PORTAL_FILE_DOWNLOADS.md) | `portal://file` links |
| [Plugin Architecture](docs/PLUGIN_ARCHITECTURE.md) | Plugin runtime, discovery, and per-session skill selection |
| [Plugin Authoring](docs/PLUGIN_AUTHORING.md) | Writing plugins, skills, surfaces, commands, and toolchains |
| [Codex Support](docs/CODEX_SUPPORT.md) | Codex integration notes |
| [Self-Hosting](docs/SELF_HOSTING.md) | Run your own portal: one host, released image, HTTPS, backups, upgrades |
| [Deployment Guide](docs/DEPLOYING.md) | Production deployment and OAuth setup |
| [Shared Kubernetes launchers](docs/KUBERNETES.md) | Install a shared session host and configure user workspaces and access |
| [Docker Guide](docs/DOCKER.md) | Docker and Kubernetes with 1Password |
| [VS Code Setup](docs/VSCODE_SETUP.md) | Portal integration for the VS Code extension |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Common issues and solutions |

---

## Platform Support

| Platform | Status |
|----------|--------|
| Linux (x86_64) | Tested |
| Linux (aarch64) | Builds in CI |
| macOS (Apple Silicon) | Builds in CI |
| macOS (Intel) | Builds in CI |
| Windows (x86_64) | Builds in CI |

Pre-built binaries: [GitHub Releases](https://github.com/meawoppl/agent-portal/releases/latest).

## Technologies

- **Backend**: [Axum](https://github.com/tokio-rs/axum), [Diesel](https://diesel.rs/), [Tokio](https://tokio.rs/), PostgreSQL
- **Frontend**: [Yew](https://yew.rs/), WebAssembly, hand-rolled SVG charts
- **Mobile**: [Tauri 2](https://tauri.app/)
- **Agent protocols**: [claude-codes](https://crates.io/crates/claude-codes), [codex-codes](https://crates.io/crates/codex-codes), [muse-codes](https://crates.io/crates/muse-codes)
- **Voice**: Web Speech API, or ten hosted STT providers

## Repository layout

The root contains the Cargo workspace and shared build/deployment configuration.

| Location | Contents |
| --- | --- |
| `backend/`, `frontend/`, `mobile/` | Portal server and clients |
| `launcher/`, `proxy/`, `*-session-lib/`, `session-lib/` | Agent processes and session adapters |
| `shared/`, `archive-format/`, `portal-*/` | Reusable protocol and service libraries |
| `aperture-frontend/` | Standalone exhibit, including its assets and styles |
| `docs/` | Guides and [demo walkthrough](docs/PORTAL_DEMO_SCRIPT.md) |
| `docs/design/` | Design notes and [historical refactor plan](docs/design/REFACTOR_PLAN.md) |
| `scripts/`, `build-support/`, `.github/` | Development tools, build identity, and CI |
| `deploy/`, `Dockerfile`, `docker-compose*.yml` | Deployment and local services |
| `vendor/` | Patched third-party sources, with their licenses |

Put local screenshots, generated reports, and uploaded attachments in `reports/`
(ignored by Git). Durable documentation media belongs in `docs/media/`; app assets
belong with the app that uses them. Change history is in
[merged pull requests](https://github.com/meawoppl/agent-portal/pulls?q=is%3Apr+is%3Amerged)
and [GitHub Releases](https://github.com/meawoppl/agent-portal/releases).

## Contributing

Contributions are welcome:

1. Fork the repository
2. Create a feature branch
3. Run `cargo test --workspace` and `cargo clippy --workspace`
4. Submit a pull request

Please open an issue first to discuss major changes.
[AGENTS.md](AGENTS.md) documents the conventions CI enforces.

## Security & Privacy

When using the hosted instance at **txcl.io**:

- **Data Access**: The txcl.io server can access your agent session content
- **Data Storage**: Session messages are stored to power the web interface's history
- **Retention**: Message data is retained for a limited time, then deleted automatically
- **No Analysis**: We do not analyze, share, or use your session content for any other purpose
- **User Control**: You can delete your sessions and associated data at any time

**For complete data control**, self-host. See [Self-Hosting](docs/SELF_HOSTING.md).

## License

MIT License.

## Support

- **Issues**: [GitHub Issues](https://github.com/meawoppl/agent-portal/issues)
- **Discussions**: [GitHub Discussions](https://github.com/meawoppl/agent-portal/discussions)
