# Troubleshooting Guide

Common issues and solutions for agent-portal development.

## diesel CLI Installation Issues

### Error: "diesel_cli 2.2.12 supports rustc 1.78.0"

**Problem:** Your Rust version is too old for the latest diesel CLI.

**Solution 1: Update Rust (Recommended)**
```bash
# Update Rust to latest stable
./scripts/update-rust.sh

# Or manually:
rustup update stable
rustup default stable

# Verify version
rustc --version  # Should be >= 1.78.0

# Now install diesel
cargo install diesel_cli --no-default-features --features postgres
```

**Solution 2: Install older diesel CLI**
```bash
cargo install diesel_cli --version 2.1.0 --no-default-features --features postgres
```

**Solution 3: Use pre-built binary (macOS only)**
```bash
brew install diesel
```

### Error: "linking with `cc` failed" or "cannot find -lpq"

**Problem:** PostgreSQL development libraries not installed.

**Solution:**
```bash
# Ubuntu/Debian
sudo apt-get update
sudo apt-get install libpq-dev build-essential

# macOS
brew install postgresql

# Fedora/RHEL
sudo dnf install libpq-devel

# Arch Linux
sudo pacman -S postgresql-libs
```

Then try installing diesel again:
```bash
cargo install diesel_cli --no-default-features --features postgres
```

## trunk Installation Issues

### Error: trunk installation fails

**Solution:**
```bash
# Use --locked flag
cargo install --locked trunk

# Or download pre-built binary
# Linux/macOS:
wget -qO- https://github.com/trunk-rs/trunk/releases/download/v0.18.3/trunk-x86_64-unknown-linux-gnu.tar.gz | tar -xzf-
sudo mv trunk /usr/local/bin/

# Or use your package manager
# macOS:
brew install trunk
```

## Database Issues

### Error: "connection to server on socket failed"

**Problem:** PostgreSQL not running or connection refused.

**Solution:**
```bash
# Check if container is running
docker ps | grep agent-portal

# Start database
docker-compose -f docker-compose.test.yml up -d db

# Check logs
docker-compose -f docker-compose.test.yml logs db

# Test connection
psql postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal -c "SELECT 1"
```

### Error: "Port 5432 already in use"

**Problem:** Another PostgreSQL instance is using the port.

**Solution 1: Stop other PostgreSQL**
```bash
# Find what's using the port
sudo lsof -i :5432

# Stop system PostgreSQL (varies by OS)
sudo systemctl stop postgresql
# or
brew services stop postgresql
```

**Solution 2: Use different port**
Edit `docker-compose.test.yml`:
```yaml
ports:
  - "5433:5432"  # Use 5433 instead
```

Then update DATABASE_URL:
```bash
export DATABASE_URL="postgresql://claude_portal:dev_password_change_in_production@localhost:5433/claude_portal"
```

## Frontend Build Issues

### Error: "wasm-opt: command not found"

**Solution:**
```bash
# Install binaryen (contains wasm-opt)
# Ubuntu/Debian:
sudo apt-get install binaryen

# macOS:
brew install binaryen

# Or let trunk download it:
trunk build --release  # Will auto-download wasm-opt
```

### Error: "rustup target add wasm32-unknown-unknown"

**Solution:**
```bash
rustup target add wasm32-unknown-unknown
cd frontend && trunk build --release
```

## Backend Issues

### Error: "GOOGLE_CLIENT_ID must be set"

**Problem:** Running without dev mode and OAuth not configured.

**Solution 1: Use dev mode**
```bash
./scripts/dev.sh start  # Uses dev mode automatically
```

**Solution 2: Configure OAuth**
```bash
cp .env.example .env
# Edit .env with your Google OAuth credentials
./scripts/test-oauth.sh
```

### Error: "Port 3000 already in use"

**Solution:**
```bash
# Find process
lsof -i :3000

# Kill it
kill -9 <PID>

# Or use a different port
export PORT=8080
cargo run -p backend -- --dev-mode
```

## Proxy Issues

### Error: "Failed to connect to backend"

**Solution:**
```bash
# Check if backend is running
curl http://localhost:3000/

# Check backend logs
tail -f /tmp/claude-portal-backend.log

# Verify WebSocket endpoint
wscat -c ws://localhost:3000/ws/session
```

### Error: "claude: command not found"

**Problem:** Claude CLI not in PATH.

**Solution:**
```bash
# Check if claude is installed
which claude

# If not installed, install it:
# (varies by platform - see Claude CLI docs)

# Or specify full path
cargo run -p proxy -- \
  --backend-url ws://localhost:3000 \
  /full/path/to/claude
```

## Docker Issues

### Error: "docker: command not found"

**Solution:**
```bash
# Install Docker: https://docs.docker.com/get-docker/

# Verify installation
docker --version
docker compose version
```

### Error: "permission denied while trying to connect to Docker daemon"

**Solution:**
```bash
# Add user to docker group (Linux)
sudo usermod -aG docker $USER
newgrp docker

# Or run with sudo (not recommended)
sudo docker-compose up
```

## Script Issues

### Error: "Permission denied" when running scripts

**Solution:**
```bash
chmod +x scripts/*.sh
./scripts/dev.sh start
```

## General Tips

### Clean slate

If everything is broken, try a full cleanup:
```bash
./scripts/clean.sh
# Remove cached auth/config only — NOT the whole dir, which on an installed
# machine also holds the `agent-portal` binary (#1591).
rm -f ~/.config/agent-portal/launcher.json ~/.config/agent-portal/config.json
cargo clean
cd frontend && trunk clean && cd ..
./scripts/install-deps.sh
./scripts/dev.sh start
```

### Check system requirements

```bash
# Rust version
rustc --version  # Should be >= 1.78.0

# Cargo
cargo --version

# Docker
docker --version
docker compose version

# PostgreSQL libraries (Linux)
dpkg -l | grep libpq-dev

# PostgreSQL libraries (macOS)
brew list | grep postgresql
```

### Enable debug logging

```bash
# Backend
RUST_LOG=debug cargo run -p backend -- --dev-mode

# Proxy
RUST_LOG=debug cargo run -p proxy

# View all logs
tail -f /tmp/agent-portal-*.log
```

### Test database connection manually

```bash
export DATABASE_URL="postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal"

# Using psql
psql $DATABASE_URL -c "SELECT version()"

# Using diesel
cd backend
diesel migration run
diesel migration revert
diesel migration run
```

## Agent Credential Issues

### "Failed to authenticate: OAuth session expired and could not be refreshed"

Sessions in the portal stop working and every turn comes back with this text,
while running `claude` yourself in a terminal on the same machine works fine.

**This message does not come from agent-portal.** It is emitted by the `claude`
binary itself:

```bash
grep -a "Failed to authenticate" ~/.local/share/claude/versions/<version>
```

It is about the agent's **Anthropic** OAuth credentials, and has nothing to do
with the portal's own Google login or the `cc_session` cookie. Do not go looking
in `backend/src/handlers/auth.rs` for it.

**Cause: credential rotation under long-lived agent processes.**

The launcher spawns one long-running `claude --print` process per session, and
each reads its OAuth credentials **once, at spawn time**. On macOS those live
only in the login keychain (service `Claude Code-credentials`); there is usually
no `~/.claude/.credentials.json`.

Running `/login` — in a terminal, in any Claude Code session, anywhere on that
machine — mints a new token pair and **rotates the refresh token**. Processes
spawned before that rotation are still holding the superseded refresh token in
memory. When their access token ages out they try to refresh with it, the server
rejects it as already-rotated, and the CLI reports exactly this message. It then
**keeps running** rather than exiting, so nothing relaunches it and nothing
re-reads the keychain. The session stays broken until something restarts it.

A terminal `claude` is unaffected because every invocation is a fresh process
reading the current keychain entry.

**Confirming it on macOS:**

```bash
# When were the credentials last written? (mdat = last modified, UTC)
security find-generic-password -s "Claude Code-credentials" | grep mdat

# When were the portal's agent processes started?
ps -eo pid,ppid,lstart,etime,command | grep "[c]laude --print"
```

Agent processes older than that `mdat` timestamp are holding stale credentials.
The error frame also lands in the session transcript, so you can find affected
sessions directly:

```bash
grep -rl "OAuth session expired" ~/.claude/projects/
```

**Fix — restart the launcher so it respawns agents with current credentials:**

```bash
agent-portal service restart
```

The launcher command delegates to the configured service manager (`systemd`
on Linux and `launchd` on macOS), so callers do not need to reproduce its
platform-specific service name.

Verify recovery by watching for turns finalizing with `is_error=false`:

```bash
tail -f ~/Library/Logs/agent-portal/stdout.log | grep turn_metrics
```

**This recurs after every `/login`** while portal sessions are long-lived — the
rotation invalidates every already-running agent's copy. Restarting the launcher
after re-authenticating avoids it.

**The wire shape**, if you are writing detection for this: the CLI streams it as
a synthetic assistant frame followed by a `Result` with `is_error: true` — the
same shape as the upstream-429 turn that `RATE_LIMIT_TEXT_PREFIX` keys on in
`claude-session-lib/src/io_task.rs`.

```json
{"type":"assistant","isApiErrorMessage":true,
 "message":{"role":"assistant","model":"<synthetic>",
   "content":[{"type":"text",
     "text":"Failed to authenticate: OAuth session expired and could not be refreshed"}]}}
```

Note the `"<synthetic>"` model, which already excludes the frame from context
accounting via `can_anchor_context`.

**Related but distinct:** `SESSION_LAUNCH_CRASHLOOP_PAUSED` covers the case
where the agent host is genuinely logged *out* — launches fail immediately and
repeatedly, and reconcile parks the session. That path already recovers by
relaunching. The rotation case above is nastier precisely because the process
does **not** exit, so no relaunch is ever triggered.

## Getting Help

If you're still stuck:

1. Check the logs:
   ```bash
   tail -f /tmp/claude-portal-backend.log
   ```

2. Enable verbose output:
   ```bash
   RUST_LOG=debug ./scripts/dev.sh start
   ```

3. Try running components individually:
   ```bash
   # Start just the database
   docker-compose -f docker-compose.test.yml up db

   # In separate terminals:
   cargo run -p backend -- --dev-mode
   cargo run -p proxy
   ```

4. Check system resources:
   ```bash
   df -h     # Disk space
   free -h   # Memory (Linux)
   top       # CPU usage
   ```

5. File an issue with:
   - Your OS and version
   - Rust version (`rustc --version`)
   - Full error message
   - Output of `./scripts/install-deps.sh`

### Launcher service updates

The installed service checks GitHub for a newer release each time it starts,
and on finding one installs it and restarts into it. A reboot, crash, `agent-portal
service restart` or the dashboard's Restart all pick up the latest release. A
daemon that never restarts stays on its version; run `agent-portal update` to
update and restart it immediately. The check gives up on a stalled connection
(15 s to connect, 30 s without data), so an unreachable GitHub delays startup
rather than blocking it.

To keep a locally built binary, set `"auto_update": false` in `launcher.json`.
The unit and plist are regenerated from a fixed template, so a flag added to
them by hand does not survive.

### macOS service restart recovery

`agent-portal service restart` reloads the installed plist using a separate
launchd recovery job. The worker survives unloading the launcher, retries
bootstrap while the old job drains, and records the outcome in
`~/Library/Logs/agent-portal/restart-status.txt`. `agent-portal service status`
prints that status even when the launcher is offline. Command diagnostics are
in `restart.log` beside it. If recovery fails, inspect that log and run
`agent-portal service start` after correcting the reported error.

The service restarts after clean as well as unsuccessful exits. Stop it with
`agent-portal service stop`, which unloads it. Service sync preserves the PATH
in the installed plist; shell PATH changes do not silently rewrite it. First
install includes the launcher directory, `~/.local/bin`, `~/.cargo/bin`,
Homebrew and the standard system directories. Add any custom tool directory
to the plist's `EnvironmentVariables.PATH` and restart to load it.

### Per-session memory containment (Linux)

The systemd user service delegates the cgroup v2 memory controller. At daemon
startup the launcher moves into its own leaf, and each Claude, Codex or Muse
run receives a sibling cgroup. The agent executable joins before starting, so
its build tools inherit that group. Stopping the session kills its remaining
cgroup descendants without touching other sessions.

Optional `launcher.json` settings apply to new session launches (bytes):

```json
"session_memory": {
  "high_bytes": 8589934592,
  "max_bytes": 12884901888
}
```

`high_bytes` applies memory reclaim pressure; `max_bytes` is a RAM ceiling.
There is no default cap. Without a cap, host-wide kernel memory exhaustion can
still kill processes in other groups. Swap is not capped. See the
[kernel memory controller documentation](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory).

A rising kernel `memory.events` `oom_kill` counter produces a durable Portal
message in the affected session, even if the agent is idle or about to exit.
Exit 137 alone is never called OOM. Userspace kills (including systemd-oomd
SIGKILLs) need not increment that kernel counter and cannot be reliably
attributed by this notice.

Upgrades may require one service restart for delegation to take effect. If
memory control is missing or inaccessible, the daemon logs that it is using
ordinary process groups; limits and OOM notices are unavailable in that mode.
On supported hosts, an invalid or unwritable configured limit fails the session
launch rather than silently ignoring the cap. A prepared wrapper that cannot
join its cgroup also refuses to start the agent.
macOS, Windows, standalone proxies and Antigravity's external IDE retain their
existing process management. This is resource containment, not a security
sandbox: a process with permission to start its own systemd unit can leave the
session's cgroup.

### Launcher scheduler delivery interrupted

`LAUNCHER_DELIVERY_AMBIGUOUS` means a scheduled launch, prompt, continuation,
or exit report hit a socket send error. A send failure cannot prove whether the
hub accepted that operation. The launcher reconnects and preserves later,
untouched operations. Queued scheduled work waits for a fresh authoritative
schedule/continuation snapshot after reconnect; removed, disabled or edited
work is discarded. The launcher does not replay the uncertain operation or send its
remaining frames (for example, `ContinuationFired` after an uncertain injection).
Check the named session/task and its transcript before scheduling a replacement.

Continuation IDs remain claimed across reconnect snapshots until the hub's
pending snapshot removes them. These claims and the untouched-operation queue
live only in the daemon process. They are not a durable delivery protocol:
daemon crashes and application acknowledgments still need backend deduplication
and explicit delivery identities. Successful WebSocket writes alone do not
prove execution.

### Reading server log context

Request and connection logs carry readable labels **alongside** stable IDs:
`user` is the database name and email, `session_name` is the registered session,
`computer` is its hostname, and `owner` distinguishes the session owner from an
editor viewing it. IDs remain useful when labels collide or change. Socket
labels are a registration-time snapshot, refreshed on reconnect; heartbeat and
output events do not query the database for names. Liveness evictions retain
that socket context even though the sweep runs in a background task.

HTTP context includes `method`, `route` (the route template, not raw paths or queries), `peer_ip` and
`user_agent`. `peer_ip` is the actual TCP peer and may be the reverse proxy.
`reported_forwarded_for` is the bounded, untrusted header value, not proof of
client identity and never an authorization input. Missing addresses print
`unknown`, not Rust's `Some(...)` / `None` representation.

A `Bearer token rejected` warning includes its reason and, when the exact
presented token hash still matches a database row, the token owner's name/email (not proof of who presented it),
`token_name`, token row ID, and any bound session/computer. This lookup does not
accept the token or trust an unsigned/expired JWT's claims. A deleted token or
unavailable database yields an explicit unknown/unavailable identity instead.
Forwarded application paths are redacted. Use the request route, user agent and reported address to locate a retrying
client; an unbound token cannot by itself identify the physical computer.

Credentials, token hashes, cookies, query strings and request bodies are not
added to log context. Labels are bounded and control characters stripped.

Expected credential rejections are now `WARN Bearer token rejected`, replacing
`ERROR JWT verification failed` and the old revoked/expired-token messages.
Database verification failures remain errors. Update alert rules that matched
the old authentication severity or text; the rejection is still visible.

### Operational counters

Administrators can read `GET /api/admin/operations` using their ordinary admin session. The response reports the pool checkout backlog and counts pending input rows up to 10,000. When more exist, `pending_input_rows_truncated` is true. The remaining counters are local to each backend process and reset when it restarts. Scraping this endpoint does not reset them.

`proxy_resumes_total` counts successful registrations marked as resuming. `proxy_registration_failures_total` counts failed registrations. Archive counters distinguish individual session failures from a failed sweep. Retention reports deleted messages, sessions requeued for another pass (including budget exhaustion), and failed passes. The archive and retention start timestamps are Unix seconds, with zero meaning the sweep has not started in this process.
