# Agent Portal — Deep Reference for AI Assistants

This document holds detailed reference tables, step-by-step recipes, and subsystem notes linked from [AGENTS.md](../AGENTS.md). Keep [AGENTS.md](../AGENTS.md) concise and add deep reference material here.

## Operational Log Markers

`backend/src/markers.rs` is the single source of truth for alertable logged-and-continue failures. Every marker is a `pub const &str` whose value matches its name, each emit site references the const, and `markers::tests` enforces uniqueness, naming, and emit-site wiring. When adding a new alertable logged-and-continue failure, add a const in `backend/src/markers.rs` and a row below.

| Marker | Emitted by (when) | Recurring burst means | Action |
|--------|-------------------|-----------------------|--------|
| `AUDIT_PERSIST_FAILED` | Audit observation or retention persistence failed | DB/schema trouble; observations may be missing | Restore DB health and inspect the coverage gap; retention retries |
| `PERMISSION_REQUEST_PERSIST_FAILED` | A new permission checkpoint could not be persisted | DB or pool failure prevents presenting the request | Restore database health and reconnect the session to reissue the live request |
| `PERMISSION_CANCEL_PERSIST_FAILED` | Permission cancellation when deleting the matching replay row fails | DB/pool trouble; withdrawn prompts can replay | Check DB health and remove the named stale request if replayed |
| `SPAWN_LIFECYCLE_FAILED` | Child registration, failure or lifecycle sweep | Database failure or schema drift; cleanup may be delayed | Check database health and spawn migrations; sweep retries |
| `INPUT_REJECTION_PERSIST_FAILED` | Terminal input rejection when deleting its exact pending row fails | DB/schema trouble leaves a definitely-unsent prompt replayable on reconnect | Restore DB health and remove the identified session/sequence before retrying the prompt |
| `COST_ACCOUNTING_PERSIST_FAILED` | Claude result accounting when the result ledger or session rollup fails | DB outage or missing ledger migration holds result publication and causes output replay | Restore DB and schema health so pending results can commit on replay |
| `TURN_METRICS_PERSIST_FAILED` | Turn metric/native Codex cost transaction fails | Database/schema trouble; metrics and cost not recorded | Check DB health; reconcile retained billing evidence; reports are best effort |
| `PENDING_INPUT_PERSIST_FAILED` | Input enqueue (`input_queue.rs`) when the `pending_inputs` row can't be written — INSERT failed *or* no DB connection (web + agent paths) | Schema drift after a deploy (migration recorded-but-not-applied); every INSERT fails and inputs are rejected before forwarding | Diff live schema vs. latest migration (`\d pending_inputs`); `ALTER TABLE … ADD COLUMN IF NOT EXISTS …` the missing column |
| `INPUT_SEQ_BUMP_FAILED` | Input enqueue when bumping `sessions.input_seq` fails (rejects the input without forwarding) | Same schema-drift / DB-degradation signal, scoped to `input_seq`; the sequence and durable insert roll back together, and the sender must retry | Same as above — reconcile schema drift / check DB health |
| `PUSH_DISPATCH_FAILED` | Push dispatcher (`push/dispatcher.rs`) on any swallowed delivery-path failure | Systemic push fault — VAPID/APNs/FCM misconfig or credential expiry, or DB problem resolving recipients; users stop getting pushes | Verify push credentials (`PORTAL_VAPID_*`/`PORTAL_APNS_*`/`PORTAL_FCM_*`) + DB health; a low trickle of dead endpoints is normal |
| `SECRET_PROPOSAL_EXPIRY_FAILED` | Proposal expiry worker | Overdue staged ciphertext cannot be cleared | Restore DB access; verify expired proposal envelopes are cleared |
| `SECRET_EXPUNGE_FAILED` | Durable secret cleanup worker | Cleanup could not save progress; recurring failures indicate database/archive trouble | Inspect job receipt and restore storage/key reachability; jobs retry after recovery |
| `SECRETS_REDACTION_REFRESH_FAILED` | Secrets startup/refresh worker | The injected key or DB cannot provide current redaction rules | Restore the injected master key and restart, or restore DB access; confirm generation refresh before protected traffic resumes |
| `SECRET_REDACTION_FAILED` | Secret redaction before input/output persistence or fanout | Redaction generation is stale or key/rule refresh is unavailable; content is held/rejected rather than leaked | Restore the correct key file and restart, or restore DB health; verify rule refresh; clients/proxies replay after recovery |
| `REDACTION_DB_POOL_BUSY` | Browser WebSocket redaction did not complete its database check before the deadline | Sustained database pool pressure | Check DB health and pool usage. The waiting frame is withheld from delivery (never sent or dispatched); the socket closes and the browser reconnects and requests durable history (live-only frames are not replayed). |
| `SESSION_ARCHIVE_FAILED` | Archive sweep (`background/archive.rs`) when archiving one session fails | Archive backend unhealthy (bad `PORTAL_SESSION_ARCHIVE_*`, S3 creds/permissions, full local root); retention held, hot DB grows | Check archive-backend reachability, credentials/permissions, and config |
| `ARCHIVE_SWEEP_FAILED` | Archive sweep task returning an error before processing any sessions (e.g. no DB connection) | Persistent DB/archive-subsystem problem; nothing archived, retention globally held | Check DB-pool health + archive backend; sweep self-recovers |
| `RETENTION_TRIM_HELD` | Retention cleanup (`background/retention.rs`) when it holds sessions' trims because their pre-trim archive didn't succeed | An archive outage is silently blocking retention; watch hot-DB size (expect alongside the archive markers) | Treat a rising count as an archive incident; retention drains once archiving succeeds (empty when archive disabled — normal) |
| `MEDIA_ARCHIVE_FAILED` | Media write-through (`handlers/media_archive.rs`) when an `agent-portal show` blob can't be copied to the archive at upload time (best-effort; the upload itself still succeeds) | Archive backend unhealthy (same fault class as `SESSION_ARCHIVE_FAILED`); media uploaded during the outage won't survive in backups | Check archive-backend reachability, credentials/permissions, and `PORTAL_SESSION_ARCHIVE_*` |
| `HISTORY_RESTORE_INVALID` | Launcher reconcile cannot decode `sessions.history_restore`; holds launch rather than dropping recovered context | Incompatible backend version or damaged restoration metadata | Inspect the recipe and run compatible code; preserve the source archive and recipe during repair |
| `SESSION_LAUNCH_CRASHLOOP_PAUSED` | Launcher reconcile (`launcher_socket/backoff.rs::record_exit_for_backoff`) auto-pausing a session after `LAUNCH_CRASHLOOP_GIVEUP` consecutive failed launches (sets `paused = true` and stops relaunching) | Bad/expired agent credentials or config on a launcher host making every launch fail in seconds; many distinct sessions on one host parking points at a host-wide problem | Fix the credentials/config on that host, then resume the paused session(s); the auto-pause itself stops the relaunch/log flood |
| `PLUGIN_COMMAND_RECORD_FAILED` | Plugin command run (`handlers/plugins.rs`) when an approved command ran but its transcript card couldn't be written; the result still returns to the user, flagged unrecorded | DB/pool trouble or schema drift on `messages`; plugin command runs are missing from transcripts | Check DB health and the `messages` schema; the log line names the session and the line that ran |
| `MEMBER_STATUS_FANOUT_FAILED` | Member fan-out (`websocket/member_status.rs`) when a session stopped running (failed launch, or its proxy disconnected) but its members couldn't be loaded; fails closed, telling no one beyond the owner's own launch result | DB/pool trouble or schema drift on `session_members`; members' lists show stale running status until refresh | Check DB health and the `session_members` schema |
| `HEAP_PROFILE_CAPTURED` | Heap-profile watchdog (`heap_profile.rs`) when the backend's live heap reaches `PORTAL_HEAP_PROFILE_THRESHOLD_MB`, then each further 256 MiB; the line says whether the profile was written to `PORTAL_HEAP_PROFILE_DIR` | A memory spike in progress (bursts at rising sizes); the container's memory cap may kill the backend shortly after | Collect the `heap-*.pb.gz` files and read them with `go tool pprof -top <file>` to find the allocating code path |
| `SHARED_HOST_DELETE_FAILED` | Shared-host deletion could not finish after worker teardown | Shared session cleanup remains queued | Check database and archive health. The next controller reconcile retries deletion. |
| `SESSION_LIST_WATCH_FAILED` | User WebSocket session-list revision query or worker failed | Session-list changes fall back to periodic REST refresh | Check database health and the session-list revision query |
| `SESSION_ATTENTION_WATCH_FAILED` | Attention watcher (`background/session_attention.rs`) could not read connected users' attention rows | Pushed unread/approval badges go stale; reconnect snapshots wait for the next successful sweep | Check database health and the attention query; the watcher retries every sweep |
| `SCHEDULED_REPORT_PERSIST_FAILED` | Scheduled outcome receipt parsed from a committed assistant reply could not be saved | Database failure or missing migration | Restore DB access and inspect the run transcript for its reported outcome |

A recurring `PENDING_INPUT_PERSIST_FAILED` right after a deploy almost always means schema drift (a migration recorded-but-not-applied). A one-off of any marker is usually a transient DB/network blip.

## Environment Variables

| Variable | Purpose | Required |
|----------|---------|----------|
| `DATABASE_URL` | PostgreSQL connection | Yes |
| `GOOGLE_CLIENT_ID` | Google login | With the other two `GOOGLE_*` vars, enables Google login |
| `GOOGLE_CLIENT_SECRET` | Google login | Required if any `GOOGLE_*` var is set |
| `GOOGLE_REDIRECT_URI` | Google OAuth callback | Required if any `GOOGLE_*` var is set |
| `GITHUB_CLIENT_ID` | GitHub login | With the other two `GITHUB_*` vars, enables GitHub login |
| `GITHUB_CLIENT_SECRET` | GitHub login | Required if any `GITHUB_*` var is set |
| `GITHUB_REDIRECT_URI` | GitHub OAuth callback | Required if any `GITHUB_*` var is set |
| `SESSION_SECRET` | Cookie signing and legacy JWT secret | Required outside dev mode (or use its file) |
| `LAUNCHER_JWT_SECRET` / `LAUNCHER_JWT_SECRET_FILE` | Independent launcher/proxy JWT key, inline or from one checked file. Defaults to the session secret for existing deployments. | Optional |
| `SESSION_SECRET_FILE` | Path to a file holding `SESSION_SECRET` (one trailing newline stripped). Both set, or a missing/empty/unsafe file, fails startup | Optional (alternative to `SESSION_SECRET`) |
| `HOST` | Bind address | Optional (default: 0.0.0.0) |
| `PORT` | Listen port | Optional (default: 3000) |
| `BASE_URL` | Public URL for OAuth callbacks | Optional |
| `APP_TITLE` | Custom title in top bar | Optional (default: Agent Portal) |
| `SPLASH_TEXT` | Custom splash text on login page | Optional |
| `ALLOWED_EMAIL_DOMAIN` | Restrict to email domain | Optional |
| `ALLOWED_EMAILS` | Comma-separated allowed emails | Optional |
| `MESSAGE_RETENTION_COUNT` | Durable max messages (wire records) per session; also bounds the initial WS replay. Distinct from the frontend render budget | Optional (default: 1000) |
| `MESSAGE_RETENTION_DAYS` | Days before message deletion | Optional (default: 30) |
| `SESSION_MAX_AGE_DAYS` | Days before session deletion | Optional (default: 14) |
| `PORTAL_STT_BACKEND` | Speech-to-text provider: `disabled` or one of `assemblyai`, `aws`, `azure`, `deepgram`, `google`, `ibm`, `openai`, `revai`, `simplismart`, `speechmatics`. Unset/`disabled` keeps voice on the browser's Web Speech API | Optional (default: disabled) |
| `PORTAL_STT_API_KEY` | API key for the selected provider | Required by every provider except `google` (service account) and `aws` (`AWS_*` credentials) |
| `PORTAL_STT_MODEL` | Override the provider's default model / operating point / custom deployment | Optional |
| `PORTAL_STT_ENDPOINT` | Override the API host — self-hosted Deepgram, OpenAI-compatible gateways, a Simplismart deployment | Required for `ibm` (per-instance URL); optional elsewhere |
| `PORTAL_STT_REGION` | Cloud region | Required for `azure` and `aws` (`aws` also accepts `AWS_REGION`) |
| `PORTAL_STT_LANGUAGE` | Default BCP-47 language when the client does not send one | Optional |
| `PORTAL_STT_BUCKET` | S3 bucket used to stage audio | Required for `aws` |
| `PORTAL_STT_SERVICE_ACCOUNT_PATH` | Google service-account JSON | Required for `google` |
| `PORTAL_STT_VOCABULARY_NAME` | Pre-created custom-vocabulary resource | Optional (`aws`) |
| `PORTAL_HEAP_PROFILE_DIR` | Directory where the backend writes heap profiles when its live heap spikes (Linux; jemalloc sampled profiling is always on). Unset = no watchdog, nothing written. Mount it as a volume so profiles survive a container restart | Optional |
| `PORTAL_HEAP_PROFILE_THRESHOLD_MB` | Live-heap size that triggers the first profile; another is written at each further 256 MiB, and the newest 24 are kept | Optional (default: 700) |
| `PORTAL_MAX_AUDIO_MB` | Per-recording cap for `POST /api/stt/transcribe` | Optional (default: 25) |
| `PORTAL_MAX_IMAGE_MB` | Max image size for proxies (also the per-file cap for image `agent-portal show`) | Optional (default: 10) |
| `PORTAL_MAX_VIDEO_MB` | Per-file cap for videos and audio shown via `agent-portal show` | Optional (default: 100) |
| `PORTAL_IMAGE_STORE_MAX_MB` | Backend served-image cache total-byte cap (LRU eviction past this) | Optional (default: 256) |
| `PORTAL_MEDIA_STORE_MAX_MB` | Backend on-disk video store total-byte cap (oldest evicted past this); TTL reuses `PORTAL_IMAGE_STORE_TTL_SECS` | Optional (default: 1024) |
| `PORTAL_IMAGE_STORE_TTL_SECS` | Backend served-image per-entry TTL in seconds | Optional (default: 3600) |
| `PORTAL_REMINDER_FILE` | Path to a markdown file overriding the bundled portal-features reminder (proxy/launcher side). Falls back to default if unset/unreadable. | Optional |
| `PORTAL_SESSION_ARCHIVE_BACKEND` | Long-term session archive (#1258): `disabled`, `local`, or `s3` | Optional (default: disabled) |
| `PORTAL_SESSION_ARCHIVE_LOCAL_ROOT` | Filesystem root for the `local` archive backend | Required when backend=local |
| `PORTAL_SESSION_ARCHIVE_S3_BUCKET` | Bucket for the `s3` archive backend (region/credentials/endpoint via standard `AWS_*` vars) | Required when backend=s3 |
| `PORTAL_SESSION_ARCHIVE_S3_PREFIX` | Key prefix inside the archive bucket | Optional |
| `PORTAL_SESSION_ARCHIVE_TRANSCRIPTS` | Archive transcript bodies (always zstd-compressed), not just manifests | Optional (default: true) |
| `PORTAL_SESSION_ARCHIVE_MEDIA` | Make `agent-portal show` media durable: write blobs through to the archive at upload time (keyed `v1/users/{uid}/sessions/{sid}/media/{media_id}` + a `.meta.json` sidecar) and read them back through on a served-store miss. Only meaningful when the archive is enabled | Optional (default: true when archive enabled) |
| `PORTAL_VAPID_PRIVATE_KEY` | Optional Web Push identity override: URL-safe base64 (no padding) or PEM. When unset, startup generates or reuses the identity in PostgreSQL's `web_push_keys` table. Overrides remain outside the database. Keep the identity stable across deployments and include the table in backups. | Optional |
| `PORTAL_VAPID_PUBLIC_KEY` | Optional public half of the override; must match `PORTAL_VAPID_PRIVATE_KEY`. Otherwise derived automatically. Only the public key is served by `GET /api/push/vapid-key`. | Optional |
| `PORTAL_MOBILE_BUNDLE_ID` | Native shell bundle/package id for app-link association documents | Optional (default: `io.txcl.agentportal`) |
| `PORTAL_MOBILE_ANDROID_SHA256_CERT_FINGERPRINTS` | Comma-separated Android signing certificate SHA-256 fingerprints for `/.well-known/assetlinks.json` | Optional (placeholder served when unset) |
| `PORTAL_MOBILE_APPLE_TEAM_ID` | Apple Developer Team ID for `/.well-known/apple-app-site-association` | Optional (placeholder served when unset) |
| `PORTAL_SHELL_URL` | Build-time mobile shell URL override baked by `mobile/src-tauri/build.rs`; unset keeps `https://txcl.io` | Optional (mobile build only) |
| `PORTAL_APNS_KEY_P8_PATH` | APNs provider-token `.p8` private key path for native iOS push | Required with other `PORTAL_APNS_*` vars |
| `PORTAL_APNS_KEY_ID` | APNs provider-token key id for native iOS push | Required with other `PORTAL_APNS_*` vars |
| `PORTAL_APNS_TEAM_ID` | Apple Developer Team ID for native iOS push | Required with other `PORTAL_APNS_*` vars |
| `PORTAL_APNS_BUNDLE_ID` | App bundle id used as the APNs topic | Required with other `PORTAL_APNS_*` vars |
| `PORTAL_FCM_SERVICE_ACCOUNT_PATH` | Google service-account JSON path for FCM v1 native Android push | Optional (FCM disabled when unset) |

Note: Dev mode is enabled via the `--dev-mode` CLI flag, not an environment variable.

## Subsystem Notes

### Agent Progress Bars (`agent-portal progress`)

Live-only status an agent drives from the shell: `launcher/src/progress.rs` → `POST /api/agent/sessions/{id}/progress` → `SessionManager` in-memory store (`session_manager/agent_progress.rs`) → `ServerToClient::AgentProgress` → `render_agent_progress` above the input bar. Never persisted, so it is absent from `HistoryBatch`, the archive, and retention.

- **Full snapshots, no revision.** Every frame is the session's complete bar set, so delivery order *is* state order. Mutations broadcast **while holding the session's `agent_progress` entry**, and a connecting client is registered and sent its snapshot under that same entry (`add_web_client_with_progress`). Lock order is always `agent_progress` entry → `web_clients` shard. Don't release the entry before fanning out — two writers could then deliver snapshots out of order.
- **The rail pill fill is a second frame.** `ServerToClient::SessionProgress` carries `pill_fraction` (mean of the determinate bars) to every member's *user* channel — the same route as `TurnMetrics`, so the rail needs no per-session socket. It is sent only when the whole percent changes; members are remembered from the last post and diffed on each post so joiners get the current value and leavers get a clear even at an unchanged percent. A user client connecting gets `SessionProgressReset` followed by its sessions' values (`add_user_client_with_progress`); the frontend stores it in `ClientWsState::session_progress`.
- **Connect always sends a snapshot, empty included**, so a still-mounted view drops bars that expired while disconnected.
- **Posting needs `verify_session_mutator`** (owner/editor); a viewer must not be able to forge or clear the session UI.
- Bars expire after `PROGRESS_BAR_TTL` (10 min) via `run_liveness_sweep`; the cap is `MAX_PROGRESS_BARS`. Keep `session-lib/portal_reminder.md` in step with the CLI.

### Speech-to-Text (`portal-stt`)

Voice defaults to the browser's Web Speech API and needs no credentials. Setting `PORTAL_STT_BACKEND` switches capture to a hosted provider, which supports custom vocabulary hints and works in Firefox.

- The **`portal-stt` crate** holds providers as an **enum, not a trait object** (same reasoning as `ArchiveStore`), so adding a provider is a compile error until every arm is filled in. `http.rs` normalizes error responses, `poll.rs` drives async submit/poll jobs, and `config.rs` maps one env var per concept onto per-provider requirements.
- **Provider shapes**:
  - Single request: OpenAI, Deepgram, Azure, Google, IBM, Simplismart
  - Submit → poll → fetch: AssemblyAI, Rev AI, Speechmatics, AWS
- **Vocabulary biasing**: `SttProvider::supports_keyterms` is the single source of truth. AssemblyAI, Deepgram, Google, OpenAI, Rev AI, and Speechmatics accept per-request keyterms; Azure, IBM, and Simplismart require a trained model; AWS uses a pre-created named vocabulary. The backend skips building hints when the provider cannot use them.
- **Frontend path**: `AppConfig::stt_enabled` selects `MediaRecorder` → `POST /api/stt/transcribe` vs. Web Speech API in `frontend/src/components/voice_input.rs` (threaded `use_dashboard_bootstrap` → `page.rs` → `SessionView` → `InputBar` → `VoiceInput`). The iOS singleton/permission-race workarounds apply to the browser path only.
- **Probing real providers**: Run `cargo run -p portal-stt --bin stt-probe` to verify requests against the real API; with a deliberately wrong key, a `provider`-class error proves URL, headers, and body reached the vendor.
- **Keep optional**: Server STT must stay off unless configured, and the browser path must keep working untouched.

## Common Task Recipes

### Adding a New Database Field

1. Generate migration: `cd backend && diesel migration generate add_field_to_table`
2. Edit `up.sql` and `down.sql`.
3. Run `diesel migration run` (regenerates `backend/src/schema.rs`; never hand-edit `schema.rs`).
4. Update models in `backend/src/models.rs` (`Queryable`/`Selectable`/`Insertable`).

### Adding a New API Endpoint

1. Add handler in `backend/src/handlers/` using `State(app_state): State<Arc<AppState>>`.
2. Register the route in the appropriate domain helper in `backend/src/routes.rs`.
3. Add shared request/response structs in `shared/src/api.rs` (never `serde_json::json!`).

### Adding a Frontend Page

1. Create page component under `frontend/src/pages/`.
2. Export it in `frontend/src/pages/mod.rs`.
3. Add the route variant and `switch` arm in `frontend/src/lib.rs`.

### Modifying the WebSocket Protocol

1. Add new variants or payload structs in `shared/src/endpoints.rs` (`ProxyToServer`, `ServerToProxy`, `ClientToServer`, `ServerToClient`, `LauncherToServer`, `ServerToLauncher`).
2. Update backend handlers (`backend/src/handlers/websocket/`), proxy (`proxy/src/` / `session-lib/`), and frontend (`frontend/src/hooks/` / `frontend/src/pages/dashboard/`).
3. Test all components together.

### Running Services Locally

```bash
# All-in-one dev script
./scripts/dev.sh start | status | logs | stop | restart | build

# Manual terminals
docker-compose -f docker-compose.test.yml up db
export DATABASE_URL="postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal"
cargo run -p backend -- --dev-mode
cd frontend && trunk serve
cargo run -p claude-portal -- --backend-url ws://localhost:3000
```

**WASM builds**: Use `trunk build` for fast dev builds (skips `wasm-opt`); `trunk build --release` is slower and runs `wasm-opt`. Build order from scratch: `shared/` → `backend/` + `frontend/` + `proxy/`.

### Focus-Stable Text Inputs in Yew

A controlled `<input value={…}>` whose value round-trips through parent state on every keystroke tears down and rebuilds the DOM node, bouncing focus and the caret. Own the draft locally in a keyed sub-component and re-seed from props only on genuine external changes (see `CustomAnswerInput` in `frontend/src/pages/dashboard/permission_dialog.rs`):

```rust
#[function_component(CustomAnswerInput)]
fn custom_answer_input(props: &CustomAnswerInputProps) -> Html {
    let draft = use_state(|| props.initial.clone());
    {
        let draft = draft.clone();
        use_effect_with(props.initial.clone(), move |initial| {
            if *draft != *initial {
                draft.set(initial.clone());
            }
            || ()
        });
    }
    let oninput = {
        let draft = draft.clone();
        let on_input = props.on_input.clone();
        Callback::from(move |e: InputEvent| {
            let v = e.target_unchecked_into::<HtmlInputElement>().value();
            draft.set(v.clone());
            on_input.emit(v);
        })
    };
    html! { <input value={(*draft).clone()} {oninput} /> }
}
// Rendered with a stable key: <CustomAnswerInput key={format!("custom-{q_idx}")} .. />
```

### Common Imports & Diesel Query Patterns

```rust
// Backend handlers
use axum::{extract::{Path, Query, State}, http::StatusCode, response::IntoResponse, Json};
use diesel::prelude::*;
use std::sync::Arc;
use crate::AppState;

// Frontend components
use yew::prelude::*;
use yew_router::prelude::*;
use gloo_net::websocket::{futures::WebSocket, Message};
use shared::endpoints::{ClientToServer, ServerToClient};

// Diesel explicit table qualification (avoid `dsl::*` globs across tables)
use crate::schema::sessions;
let session = sessions::table.find(id).first::<Session>(&mut conn)?;
```

## Troubleshooting Guide

- **"WASM compilation failed: mio not supported"**: A dependency in `shared/` or `frontend/` pulled in native features (commonly `tokio`). Restrict `shared/Cargo.toml` to WASM-safe crates/features (`uuid` with `js`, `chrono` with `wasmbind`, `claude-codes` with `default-features = false, features = ["types"]`) and verify with `cargo build --target wasm32-unknown-unknown -p shared`.
- **"Type mismatch in Axum router"**: Every handler must extract `State<Arc<AppState>>` (not sub-fields like `State<DbPool>`).
- **"Diesel query ambiguous column"**: Replace `use schema::<table>::dsl::*;` with `use schema::<table>;` and qualify columns (`sessions::id`).
- **"Frontend 404 on /app/"**: Frontend assets are embedded in the backend binary at compile time (there is no `--frontend-dist` flag). Run `cd frontend && trunk build`, then rebuild `backend`.
- **"Proxy won't connect to backend"**: Verify `curl http://localhost:3000/`, use `ws://localhost:3000` (not `wss://`), inspect `/tmp/claude-portal-backend.log`, and ensure `--dev-mode` is set when testing locally without OAuth.
- **"Nothing listening on the forwarded port"**: Transient while the local service restarts or compiles. The proxy dials literal `127.0.0.1:<PORT>` (`session-lib/src/tunnel.rs`), so it is not an IPv4/IPv6 bind issue — wait for `curl -sf http://127.0.0.1:<PORT>/api/health` and reload.
- **"Failed to authenticate: OAuth session expired and could not be refreshed"**: Emitted by the `claude` CLI binary about *Anthropic* credentials (unrelated to Portal OAuth / `cc_session`). Running `/login` rotates the refresh token in the keychain while already-running agents hold the old one. Fix with `agent-portal service restart`. See [docs/TROUBLESHOOTING.md](TROUBLESHOOTING.md#agent-credential-issues).
