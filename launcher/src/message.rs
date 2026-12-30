//! `agent-portal message` subcommands: list your sessions and send a message
//! into one. A thin client over the backend's `/api/agent/*` endpoints,
//! authenticated with the launcher's stored proxy token (`launcher.json`) — so
//! an agent can just shell out to `agent-portal message send …` with no extra
//! credentials. The message is delivered to the target session's agent as an
//! input turn, attributed with the sender's session id.

mod attachments;
pub mod follow;

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use shared::api::{
    AgentSessionsResponse, HistorySessionSummary, HistorySessionsResponse, PeekMessagesResponse,
    SendAgentMessageRequest, SendAgentMessageResponse,
};

/// The calling agent's own portal session id, read from whatever the agent
/// already exposes:
///
/// - `PORTAL_SESSION_ID` is the explicit portal-side override and therefore
///   always wins. In particular, Claude keeps its process environment across
///   `/clear`, so `CLAUDE_CODE_SESSION_ID` can still name the pre-clear
///   conversation while a caller deliberately supplies the current portal id.
/// - Claude Code sets `CLAUDE_CODE_SESSION_ID` to the id we spawn it with. It
///   is a useful fallback, but is only a spawn-time value.
/// - Codex sets `CODEX_THREAD_ID`, which is *not* the portal id, so we reverse
///   it through the launcher's `codex_threads.json` map to the portal session.
///
/// Returns `None` when none apply (e.g. a human shell), in which case the
/// recipient falls back to user attribution.
pub(crate) fn sender_session_id(
    sessions: &[shared::api::AgentSessionInfo],
) -> Result<Option<String>> {
    let env = |key: &str| {
        std::env::var(key)
            .ok()
            .filter(|v| shared::strings::is_non_empty(v))
    };

    if let Some(id) = env("PORTAL_SESSION_ID") {
        return Ok(Some(id));
    }
    if let Some(thread_id) = env("CODEX_THREAD_ID") {
        return Ok(
            crate::process_manager::session_id_for_codex_thread(&thread_id)
                .map(|id| id.to_string()),
        );
    }
    let Some(claude_id) = env("CLAUDE_CODE_SESSION_ID") else {
        return Ok(None);
    };
    let cwd = std::env::current_dir()
        .context("could not determine the current working directory")?
        .to_string_lossy()
        .into_owned();
    let hostname = session_lib::proxy_session::hostname_or_unknown();
    resolve_claude_session_id(&claude_id, &cwd, &hostname, sessions).map(Some)
}

/// Validate Claude's spawn-time id against the authenticated session list. If
/// `/clear` replaced it, recover only when the caller's host + working
/// directory identify exactly one live Claude session. Refusing ambiguity is
/// important: guessing could mutate or attribute output to another session.
fn resolve_claude_session_id(
    claude_id: &str,
    cwd: &str,
    hostname: &str,
    sessions: &[shared::api::AgentSessionInfo],
) -> Result<String> {
    if sessions
        .iter()
        .any(|session| session.id.to_string() == claude_id)
    {
        return Ok(claude_id.to_string());
    }
    let candidates: Vec<_> = sessions
        .iter()
        .filter(|session| {
            session.agent_type == "claude"
                && session.status == shared::SessionStatus::Active.as_str()
                && session.working_directory == cwd
                && session.hostname == hostname
        })
        .collect();
    match candidates.as_slice() {
        [session] => Ok(session.id.to_string()),
        [] => Err(anyhow!(
            "Claude's session id {claude_id} is stale and no active portal session matches this host and working directory; set PORTAL_SESSION_ID explicitly"
        )),
        _ => Err(anyhow!(
            "Claude's session id {claude_id} is stale and {} active portal sessions match this host and working directory; set PORTAL_SESSION_ID explicitly",
            candidates.len()
        )),
    }
}

pub(crate) async fn current_session_id(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> Result<String> {
    if let Some(id) = std::env::var("PORTAL_SESSION_ID")
        .ok()
        .filter(|v| shared::strings::is_non_empty(v))
    {
        return Ok(id);
    }
    let sessions = fetch_sessions(client, base, token).await?;
    sender_session_id(&sessions.sessions)?.ok_or_else(|| {
        anyhow!("run this from inside an agent session (no portal session id found)")
    })
}

/// Resolve the HTTP API base URL and auth token from the launcher config.
pub(crate) fn api_base() -> Result<(String, String)> {
    let config = crate::config::load_config();
    let token = config
        .auth_token
        .filter(|t| shared::strings::is_non_empty(t))
        .ok_or_else(|| anyhow!("Not authenticated — run `agent-portal login` first"))?;
    let ws_url = config
        .backend_url
        .unwrap_or_else(|| shared::default_backend_url().to_string());
    // The config stores the WebSocket URL; the HTTP API shares the host
    // (ws->http lives in shared::urls so every scheme swap stays identical).
    let http = shared::urls::ws_to_http(&ws_url);
    Ok((http.trim_end_matches('/').to_string(), token))
}

/// Max HTTP attempts (1 initial + retries) for the agent-messaging calls.
const MAX_ATTEMPTS: u32 = 4;
/// Base backoff before the first retry; doubles each attempt.
const BASE_BACKOFF_MS: u64 = 200;

/// Whether a failed attempt is worth retrying (#1388). Kept as a pure function,
/// separate from the async loop, so the classification is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryDecision {
    Retry,
    Stop,
}

/// Classify an HTTP status for retry.
///
/// `idempotent` gates 5xx retries: a GET (session list) is safe to replay on a
/// server error, but a POST that may already have delivered the message is not,
/// so a send only replays on the pre-delivery transient (a 404 from a stale
/// session index / read-after-write race, where the server found nothing and
/// did nothing) — never a 5xx that might double-send.
///
/// 400/401/403 are permanent (validation / auth / permission) and stop
/// immediately; retrying them just hides the real error behind a delay.
fn classify_status(status: reqwest::StatusCode, idempotent: bool) -> RetryDecision {
    if status.is_success() {
        return RetryDecision::Stop;
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return RetryDecision::Retry;
    }
    if status.is_server_error() && idempotent {
        return RetryDecision::Retry;
    }
    RetryDecision::Stop
}

/// Small non-cryptographic jitter in `0..=max` ms, seeded from the wall clock —
/// enough to spread concurrent agents' retries, no `rand` dependency needed.
fn jitter_ms(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    nanos % (max + 1)
}

/// User-facing error for a non-success backend HTTP response: the status plus
/// the trimmed response body.
pub(crate) fn backend_http_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    anyhow!("backend returned {status}: {}", body.trim())
}

/// Turn a permanent (non-retried) HTTP status into a user-facing error, with
/// login/permission guidance for auth failures.
fn permanent_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    use reqwest::StatusCode;
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => anyhow!(
            "not authorized ({status}) — run `agent-portal login`, or check you own the target session"
        ),
        _ => backend_http_error(status, body),
    }
}

/// Run `build` (which builds and sends a fresh request each call) with bounded
/// exponential backoff + jitter, retrying transient failures (transport errors,
/// 404, and — when `idempotent` — 5xx). Returns the successful response, or a
/// concise error including the attempt count and last status/body once retries
/// are exhausted or a permanent status is hit.
pub(crate) async fn request_with_retry<F, Fut>(
    idempotent: bool,
    mut build: F,
) -> Result<reqwest::Response>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    let mut attempt = 1;
    loop {
        match build().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                if classify_status(status, idempotent) == RetryDecision::Stop {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(permanent_error(status, &body));
                }
                if attempt >= MAX_ATTEMPTS {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(anyhow!(
                        "backend returned {status} after {attempt} attempts: {}",
                        body.trim()
                    ));
                }
            }
            Err(e) => {
                // A transport error usually means the request never completed;
                // replay it up to the bound.
                if attempt >= MAX_ATTEMPTS {
                    return Err(anyhow::Error::new(e).context(format!(
                        "request to backend failed after {attempt} attempts"
                    )));
                }
            }
        }
        let base = BASE_BACKOFF_MS * (1u64 << (attempt - 1));
        tokio::time::sleep(std::time::Duration::from_millis(base + jitter_ms(base / 2))).await;
        attempt += 1;
    }
}

/// `agent-portal message list` — print the caller's sessions (agents).
pub async fn list() -> Result<()> {
    let (base, token) = api_base()?;
    let client = reqwest::Client::new();
    let data = fetch_sessions(&client, &base, &token).await?;
    if data.sessions.is_empty() {
        println!("No sessions found.");
        return Ok(());
    }
    // Self-marking is cosmetic; a stale/ambiguous caller must still be able to
    // inspect the session list and use an explicit id.
    let self_id = sender_session_id(&data.sessions).unwrap_or_else(|error| {
        eprintln!("warning: could not identify this session: {error}");
        None
    });
    for s in &data.sessions {
        println!(
            "{}",
            format_session_row(s, &data.sessions, self_id.as_deref())
        );
    }
    Ok(())
}

fn format_session_row(
    session: &shared::api::AgentSessionInfo,
    all_sessions: &[shared::api::AgentSessionInfo],
    self_id: Option<&str>,
) -> String {
    let marker = if self_id == Some(&session.id.to_string()) {
        " (this session)"
    } else {
        ""
    };
    format!(
        "{}  {} / {} / {}  {}  {}  {}{}",
        display_session_id(session, all_sessions),
        full_agent_name(session),
        if session_is_connected(session) {
            "connected"
        } else {
            "disconnected"
        },
        session_activity_label(session),
        session.hostname,
        session.session_name,
        session.working_directory,
        marker
    )
}

pub(crate) fn full_agent_name(session: &shared::api::AgentSessionInfo) -> String {
    let Some(model) = session
        .model
        .as_deref()
        .filter(|model| shared::strings::is_non_empty(model))
    else {
        return session.agent_type.clone();
    };
    if model.starts_with(&session.agent_type) {
        model.to_string()
    } else {
        format!("{}-{model}", session.agent_type)
    }
}

pub(crate) fn session_activity_label(session: &shared::api::AgentSessionInfo) -> &'static str {
    session.state.map_or_else(
        || {
            if session.busy.unwrap_or(false) {
                "busy"
            } else {
                "idle"
            }
        },
        |state| state.as_str(),
    )
}

/// New backends report live proxy presence explicitly. Falling back to the
/// legacy status keeps a newly-updated CLI useful against an older backend
/// during rolling deploys.
pub(crate) fn session_is_connected(session: &shared::api::AgentSessionInfo) -> bool {
    session
        .connected
        .unwrap_or_else(|| session.status == shared::SessionStatus::Active.as_str())
}

pub(crate) async fn fetch_sessions(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> Result<AgentSessionsResponse> {
    // Idempotent GET: safe to replay on transport errors, 404 (stale session
    // index), and 5xx.
    let resp = request_with_retry(true, || {
        client
            .get(format!("{base}/api/agent/sessions"))
            .bearer_auth(token)
            .send()
    })
    .await?;
    resp.json().await.context("malformed response")
}

/// `agent-portal message send <agent-id> <message>` — deliver a message into a
/// session as an input turn.
pub async fn send(agent_id: &str, message: &str, attachments: &[PathBuf]) -> Result<()> {
    let (base, token) = api_base()?;
    let client = reqwest::Client::new();
    let sessions = fetch_sessions(&client, &base, &token).await?;
    let resolved_agent_id = resolve_session_id(agent_id, &sessions.sessions)?;
    // Sender attribution is best-effort and must not block delivery when more
    // than one live session shares this host and working directory. But it
    // must never degrade SILENTLY: an unattributed agent send falls back to
    // the backend's plain "[portal message from <user>]" string and renders
    // in the recipient's transcript as if the human typed it.
    let from = match sender_session_id(&sessions.sessions) {
        Ok(Some(id)) => Some(id),
        Ok(None) => {
            eprintln!(
                "warning: sender session not identified (no PORTAL_SESSION_ID or \
                 recognized agent env) — this message will be attributed to your \
                 user account, not to this agent session"
            );
            None
        }
        Err(error) => {
            eprintln!("warning: could not attribute sender session: {error}");
            None
        }
    };
    // Non-idempotent POST: retry the pre-delivery transient (404 target lookup
    // against a stale session index) and transport errors, but NOT 5xx — the
    // server may already have delivered, and a replay would double-send.
    if message.trim().is_empty() {
        return Err(anyhow!("message is empty"));
    }
    let mut files = Vec::new();
    for path in attachments {
        files.push(attachments::upload(&client, &base, &token, resolved_agent_id, path).await?);
    }
    let text = if files.is_empty() {
        message.to_string()
    } else {
        shared::upload_notice::build_upload_message(message, &files)
    };
    let post = || {
        client
            .post(format!(
                "{base}/api/agent/sessions/{resolved_agent_id}/message"
            ))
            .bearer_auth(&token)
            .json(&SendAgentMessageRequest {
                message: text.clone(),
                from: from.clone(),
            })
            .send()
    };
    let resp = if attachments.is_empty() {
        request_with_retry(false, post).await?
    } else {
        post().await?.error_for_status()?
    };
    let data: SendAgentMessageResponse = resp.json().await.context("malformed response")?;
    if data.delivered {
        println!("Delivered (seq {}).", data.seq);
    } else {
        println!("Queued for the session's reconnect (seq {}).", data.seq);
    }
    if !data.persisted {
        println!("warning: message was not durably persisted for reconnect replay");
    }
    println!("Recipient pending input backlog: {}.", data.pending_inputs);
    Ok(())
}

/// `agent-portal message peek <agent-id>` — a read-only glance at another
/// session's recent activity. Summaries come pre-capped from the backend
/// (one line per message), so the output is safe to drop into an agent's
/// context window.
pub async fn peek(agent_id: &str, count: i64, json: bool) -> Result<()> {
    let (base, token) = api_base()?;
    let client = reqwest::Client::new();
    let sessions = fetch_sessions(&client, &base, &token).await?;
    let resolved_agent_id = resolve_session_id(agent_id, &sessions.sessions)?;
    let limit = count.clamp(1, 50);
    // Idempotent GET: safe to replay on transport errors, 404, and 5xx.
    let resp = request_with_retry(true, || {
        client
            .get(format!(
                "{base}/api/agent/sessions/{resolved_agent_id}/messages"
            ))
            .query(&[("limit", limit)])
            .bearer_auth(&token)
            .send()
    })
    .await?;
    if json {
        println!("{}", resp.text().await.context("malformed response")?);
        return Ok(());
    }
    let data: PeekMessagesResponse = resp.json().await.context("malformed response")?;
    println!("{}", format_peek(&data, chrono::Utc::now()));
    Ok(())
}

/// `agent-portal message history <agent-id>` — download the full known raw
/// transcript without injecting it into the caller's context by default.
pub async fn history(
    agent_id: &str,
    output: Option<&Path>,
    stdout: bool,
    force: bool,
    since: Option<&str>,
    tail: Option<usize>,
) -> Result<()> {
    let (base, token) = api_base()?;
    let client = reqwest::Client::new();
    let sessions = fetch_sessions(&client, &base, &token).await?;
    let prefix = normalize_session_id_prefix(agent_id)?;
    let live_matches: Vec<_> = sessions
        .sessions
        .iter()
        .filter(|session| shared::uuid_matches_prefix(&session.id, &prefix))
        .collect();
    let (resolved, archived_match) = match live_matches.as_slice() {
        [session] => (session.id, None),
        [] => {
            let archives = fetch_archived_sessions(&client, &base, &token).await?;
            let archived = resolve_archived_session(agent_id, &archives)?.clone();
            let id = Uuid::parse_str(&archived.session_id)
                .context("backend returned an invalid archived session id")?;
            (id, Some(archived))
        }
        _ => {
            return Err(anyhow!(
                "session id prefix `{}` is ambiguous; use more characters or a full id",
                agent_id.trim()
            ));
        }
    };
    let request_url = archived_match.as_ref().map_or_else(
        || format!("{base}/api/agent/sessions/{resolved}/history"),
        |archived| {
            format!(
                "{base}/api/history/sessions/{}/{}/messages",
                archived.user_id, archived.session_id
            )
        },
    );
    if archived_match.is_some() && (since.is_some() || tail.is_some()) {
        anyhow::bail!("incremental history requires a retained session index; download the full archive instead");
    }
    let mut query = Vec::new();
    if let Some(since) = since {
        query.push(("since", since.to_owned()));
    }
    if let Some(tail) = tail {
        query.push(("tail", tail.to_string()));
    }
    let mut resp = request_with_retry(true, || {
        client
            .get(&request_url)
            .query(&query)
            .bearer_auth(&token)
            .send()
    })
    .await?;
    if let Some(cursor) = resp
        .headers()
        .get("x-portal-history-cursor")
        .and_then(|h| h.to_str().ok())
    {
        eprintln!("After consuming this history, resume follow with --since {cursor}");
    }
    let (complete, count) = archived_match.as_ref().map_or_else(
        || {
            (
                resp.headers()
                    .get("x-portal-history-complete")
                    .and_then(|value| value.to_str().ok())
                    == Some("true"),
                resp.headers()
                    .get("x-portal-history-messages")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("unknown")
                    .to_string(),
            )
        },
        |archived| {
            (
                archived.transcript_available,
                archived.message_count.to_string(),
            )
        },
    );

    if stdout {
        let mut destination = tokio::io::stdout();
        while let Some(chunk) = resp.chunk().await.context("history download failed")? {
            destination.write_all(&chunk).await?;
        }
        destination.flush().await?;
    } else {
        let destination = output
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(format!("{resolved}.history.ndjson")));
        write_history_atomically(&mut resp, &destination, force).await?;
        println!("Downloaded {count} messages to {}.", destination.display());
    }
    if !complete {
        eprintln!(
            "warning: no durable transcript archive exists for this session; the download contains all retained messages, but older retention-trimmed rows may be unavailable"
        );
    }
    Ok(())
}

async fn fetch_archived_sessions(
    client: &reqwest::Client,
    base: &str,
    token: &str,
) -> Result<Vec<HistorySessionSummary>> {
    let mut sessions = Vec::new();
    let mut offset = 0usize;
    loop {
        let resp = request_with_retry(true, || {
            client
                .get(format!("{base}/api/history/sessions"))
                .query(&[
                    ("limit", shared::api::MAX_HISTORY_PAGE_SIZE),
                    ("offset", offset),
                ])
                .bearer_auth(token)
                .send()
        })
        .await?;
        let page: HistorySessionsResponse = resp.json().await.context("malformed response")?;
        let fetched = page.sessions.len();
        sessions.extend(page.sessions);
        offset += fetched;
        if fetched == 0 || offset >= page.total.max(0) as usize {
            break;
        }
    }
    Ok(sessions)
}

fn resolve_archived_session<'a>(
    input: &str,
    sessions: &'a [HistorySessionSummary],
) -> Result<&'a HistorySessionSummary> {
    let prefix = normalize_session_id_prefix(input)?;
    let matches: Vec<_> = sessions
        .iter()
        .filter(|session| session.session_id.replace('-', "").starts_with(&prefix))
        .collect();
    match matches.as_slice() {
        [session] => Ok(session),
        [] => Err(anyhow!(
            "no live or archived session id matches `{}`",
            input.trim()
        )),
        _ => Err(anyhow!(
            "archived session id prefix `{}` is ambiguous; use more characters or a full id",
            input.trim()
        )),
    }
}

async fn write_history_atomically(
    response: &mut reqwest::Response,
    destination: &Path,
    force: bool,
) -> Result<()> {
    if destination.exists() && !force {
        return Err(anyhow!(
            "{} already exists; choose --output or pass --force",
            destination.display()
        ));
    }
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("destination must have a UTF-8 file name"))?;
    let temporary = parent.join(format!(".{file_name}.{}.part", std::process::id()));
    let result = async {
        let mut file = tokio::fs::File::create(&temporary)
            .await
            .with_context(|| format!("could not create {}", temporary.display()))?;
        while let Some(chunk) = response.chunk().await.context("history download failed")? {
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        if force && destination.exists() {
            tokio::fs::remove_file(destination)
                .await
                .with_context(|| format!("could not replace {}", destination.display()))?;
        }
        tokio::fs::rename(&temporary, destination)
            .await
            .with_context(|| format!("could not finalize {}", destination.display()))?;
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    result
}

/// Render a peek response: a one-line status header, then one line per
/// message (oldest first) with a relative age, the coarse kind, and the
/// backend's capped summary.
fn format_peek(data: &PeekMessagesResponse, now: chrono::DateTime<chrono::Utc>) -> String {
    let s = &data.session;
    let mut out = format!(
        "{}  {} / {} / {}{}  {}  {}  {}\n",
        shared::short_uuid(&s.id),
        full_agent_name(s),
        if session_is_connected(s) {
            "connected"
        } else {
            "disconnected"
        },
        session_activity_label(s),
        match data.pending_tool_name.as_deref() {
            Some(tool) => format!(" / awaiting permission: {tool}"),
            None if s.awaiting_permission => " / awaiting permission".to_string(),
            None => String::new(),
        },
        s.hostname,
        s.session_name,
        s.working_directory
    );
    if data.messages.is_empty() {
        out.push_str("No messages.");
        return out;
    }
    out.push_str(&format!(
        "Last {} entries of {} messages (oldest first; thinking bursts are one entry):\n",
        data.messages.len(),
        data.total_messages
    ));
    for m in &data.messages {
        out.push_str(&format!(
            "  [{:>7}] {:<11} {}\n",
            relative_age(&m.created_at, now),
            m.kind,
            m.summary
        ));
    }
    out.pop();
    out
}

/// Compact relative age (`12s`, `5m`, `3h`, `2d`) for a backend RFC3339
/// timestamp; the raw timestamp when it doesn't parse.
pub(crate) fn relative_age(rfc3339: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(then) = chrono::DateTime::parse_from_rfc3339(rfc3339) else {
        return rfc3339.to_string();
    };
    let secs = (now - then.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

pub(crate) fn display_session_id(
    session: &shared::api::AgentSessionInfo,
    sessions: &[shared::api::AgentSessionInfo],
) -> String {
    let short = shared::short_uuid(&session.id);
    let collision = sessions
        .iter()
        .filter(|candidate| shared::short_uuid(&candidate.id) == short)
        .count()
        > 1;
    if collision {
        session.id.to_string()
    } else {
        short
    }
}

/// Resolve a target session from an id, a unique id prefix, or (when no id
/// matches) its exact session name, compared case-insensitively.
pub(crate) fn resolve_session_id(
    input: &str,
    sessions: &[shared::api::AgentSessionInfo],
) -> Result<uuid::Uuid> {
    let id_matches = match normalize_session_id_prefix(input) {
        Ok(prefix) => sessions
            .iter()
            .filter(|session| shared::uuid_matches_prefix(&session.id, &prefix))
            .collect::<Vec<_>>(),
        Err(_) if !input.trim().is_empty() => Vec::new(),
        Err(error) => return Err(error),
    };
    let matches = if id_matches.is_empty() {
        sessions
            .iter()
            .filter(|session| session.session_name.eq_ignore_ascii_case(input.trim()))
            .collect()
    } else {
        id_matches
    };

    match matches.as_slice() {
        [session] => Ok(session.id),
        [] => Err(anyhow!(
            "no session id or name matches `{}`; run `agent-portal message list` to see your sessions",
            input.trim()
        )),
        matches => {
            let ids = matches
                .iter()
                .map(|session| session.id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow!(
                "`{}` is ambiguous; use a longer id prefix or a full id (matches: {})",
                input.trim(),
                ids
            ))
        }
    }
}

fn normalize_session_id_prefix(input: &str) -> Result<String> {
    let trimmed = input.trim();
    shared::normalize_uuid_prefix(input).ok_or_else(|| {
        if trimmed.replace('-', "").is_empty() {
            anyhow!("session id prefix cannot be empty")
        } else {
            anyhow!("session id prefix `{trimmed}` must contain only hex digits")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::api::{AgentSessionInfo, SessionActivityState};
    use uuid::Uuid;

    fn session(id: &str) -> AgentSessionInfo {
        AgentSessionInfo {
            id: Uuid::parse_str(id).expect("valid uuid"),
            session_name: "session".to_string(),
            working_directory: "/repo".to_string(),
            agent_type: "claude".to_string(),
            status: "active".to_string(),
            hostname: "host".to_string(),
            model: None,
            connected: Some(true),
            state: None,
            busy: Some(false),
            awaiting_permission: false,
            last_activity: String::new(),
        }
    }

    fn archived_session(id: &str) -> HistorySessionSummary {
        serde_json::from_str(&format!(
            r#"{{"session_id":"{id}","user_id":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","transcript_available":true}}"#
        ))
        .expect("valid archived session")
    }

    #[test]
    fn archived_session_resolution_accepts_unique_prefix_and_rejects_ambiguity() {
        let sessions = vec![
            archived_session("12345678-0000-0000-0000-000000000000"),
            archived_session("abcdef12-0000-0000-0000-000000000000"),
        ];
        assert_eq!(
            resolve_archived_session("12345678", &sessions)
                .expect("unique archive")
                .session_id,
            "12345678-0000-0000-0000-000000000000"
        );

        let colliding = vec![
            archived_session("12345678-0000-0000-0000-000000000000"),
            archived_session("12345678-1111-0000-0000-000000000000"),
        ];
        assert!(resolve_archived_session("12345678", &colliding).is_err());
    }

    #[test]
    fn peek_rendering_shows_status_header_and_aged_summaries() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-07T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&chrono::Utc);
        let mut s = session("0c24805b-0000-0000-0000-000000000000");
        s.busy = Some(true);
        s.awaiting_permission = true;
        let data = PeekMessagesResponse {
            session: s,
            pending_tool_name: Some("Bash".to_string()),
            messages: vec![
                shared::api::PeekMessage {
                    id: Uuid::nil(),
                    role: "user".to_string(),
                    created_at: "2026-09-07T11:55:00Z".to_string(),
                    summary: "fix the bug".to_string(),
                    kind: "text".to_string(),
                },
                shared::api::PeekMessage {
                    id: Uuid::nil(),
                    role: "assistant".to_string(),
                    created_at: "2026-09-07T11:59:48Z".to_string(),
                    summary: "Bash: cargo test".to_string(),
                    kind: "tool_use".to_string(),
                },
            ],
            total_messages: 42,
        };
        let out = format_peek(&data, now);
        assert!(out.starts_with(
            "0c24805b  claude / connected / busy / awaiting permission: Bash  host  session  /repo"
        ));
        assert!(out.contains("Last 2 entries of 42 messages (oldest first"));
        assert!(out.contains("[     5m] text        fix the bug"));
        assert!(out.contains("[    12s] tool_use    Bash: cargo test"));
    }

    #[test]
    fn session_activity_prefers_explicit_state() {
        let mut s = session("0c24805b-0000-0000-0000-000000000000");
        s.state = Some(SessionActivityState::Throttled);
        s.busy = Some(false);
        assert_eq!(session_activity_label(&s), "throttled");

        s.state = None;
        s.busy = Some(true);
        assert_eq!(session_activity_label(&s), "busy");
    }

    #[test]
    fn relative_age_buckets_and_tolerates_garbage() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-07T12:00:00Z")
            .expect("valid timestamp")
            .with_timezone(&chrono::Utc);
        assert_eq!(relative_age("2026-09-07T11:59:30Z", now), "30s");
        assert_eq!(relative_age("2026-09-07T09:00:00Z", now), "3h");
        assert_eq!(relative_age("2026-09-01T12:00:00Z", now), "6d");
        // Clock skew (future timestamps) clamps to zero rather than going
        // negative, and unparseable input passes through verbatim.
        assert_eq!(relative_age("2026-09-07T12:05:00Z", now), "0s");
        assert_eq!(relative_age("not-a-time", now), "not-a-time");
    }

    #[test]
    fn session_list_row_includes_hostname_before_name_and_directory() {
        let item = session("0c24805b-0000-0000-0000-000000000000");

        assert_eq!(
            format_session_row(
                &item,
                std::slice::from_ref(&item),
                Some(&item.id.to_string())
            ),
            "0c24805b  claude / connected / idle  host  session  /repo (this session)"
        );
    }

    #[test]
    fn stale_claude_id_resolves_to_unique_live_session_on_same_host_and_cwd() {
        let sessions = vec![session("0c24805b-0000-0000-0000-000000000000")];
        assert_eq!(
            resolve_claude_session_id(
                "80740e1d-0000-0000-0000-000000000000",
                "/repo",
                "host",
                &sessions
            )
            .expect("unique replacement"),
            sessions[0].id.to_string()
        );
    }

    #[test]
    fn existing_claude_id_wins_without_inference() {
        let sessions = vec![session("80740e1d-0000-0000-0000-000000000000")];
        assert_eq!(
            resolve_claude_session_id(&sessions[0].id.to_string(), "/other", "other", &sessions)
                .expect("existing id"),
            sessions[0].id.to_string()
        );
    }

    #[test]
    fn stale_claude_id_refuses_ambiguous_live_sessions() {
        let sessions = vec![
            session("0c24805b-0000-0000-0000-000000000000"),
            session("1c24805b-0000-0000-0000-000000000000"),
        ];
        let error = resolve_claude_session_id(
            "80740e1d-0000-0000-0000-000000000000",
            "/repo",
            "host",
            &sessions,
        )
        .expect_err("ambiguous sessions must not be guessed");
        assert!(error.to_string().contains("2 active portal sessions"));
    }

    #[test]
    fn display_session_id_uses_short_prefix_without_collision() {
        let sessions = vec![
            session("12345678-0000-0000-0000-000000000000"),
            session("abcdef12-0000-0000-0000-000000000000"),
        ];

        assert_eq!(display_session_id(&sessions[0], &sessions), "12345678");
    }

    #[test]
    fn full_agent_name_keeps_full_model_and_avoids_duplicate_prefix() {
        let mut codex = session("12345678-0000-0000-0000-000000000000");
        codex.agent_type = "codex".to_string();
        codex.model = Some("gpt-5.4-sol".to_string());
        assert_eq!(full_agent_name(&codex), "codex-gpt-5.4-sol");

        let mut claude = codex;
        claude.agent_type = "claude".to_string();
        claude.model = Some("claude-opus-4-8".to_string());
        assert_eq!(full_agent_name(&claude), "claude-opus-4-8");
    }

    #[test]
    fn connection_presence_falls_back_to_legacy_status() {
        let mut old_wire = session("12345678-0000-0000-0000-000000000000");
        old_wire.connected = None;
        assert!(session_is_connected(&old_wire));
        old_wire.status = "disconnected".to_string();
        assert!(!session_is_connected(&old_wire));
    }

    #[test]
    fn backend_http_error_reports_status_with_trimmed_body() {
        let err = backend_http_error(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "  boom\n");
        assert_eq!(
            err.to_string(),
            "backend returned 500 Internal Server Error: boom"
        );
    }

    #[test]
    fn display_session_id_uses_full_uuid_for_short_prefix_collision() {
        let sessions = vec![
            session("12345678-0000-0000-0000-000000000000"),
            session("12345678-ffff-0000-0000-000000000000"),
        ];

        assert_eq!(
            display_session_id(&sessions[0], &sessions),
            "12345678-0000-0000-0000-000000000000"
        );
    }

    #[test]
    fn resolve_session_id_accepts_unique_short_prefix() {
        let sessions = vec![
            session("12345678-0000-0000-0000-000000000000"),
            session("abcdef12-0000-0000-0000-000000000000"),
        ];

        assert_eq!(
            resolve_session_id("12345678", &sessions).expect("resolved"),
            sessions[0].id
        );
    }

    #[test]
    fn resolve_session_id_accepts_full_uuid() {
        let sessions = vec![session("12345678-0000-0000-0000-000000000000")];

        assert_eq!(
            resolve_session_id("12345678-0000-0000-0000-000000000000", &sessions)
                .expect("resolved"),
            sessions[0].id
        );
    }

    #[test]
    fn resolve_session_id_accepts_uppercase_prefix() {
        let sessions = vec![
            session("abcdef12-0000-0000-0000-000000000000"),
            session("12345678-0000-0000-0000-000000000000"),
        ];

        assert_eq!(
            resolve_session_id("ABCDEF12", &sessions).expect("resolved"),
            sessions[0].id
        );
    }

    #[test]
    fn classify_status_retries_transient_for_idempotent_get() {
        use reqwest::StatusCode;
        // Stale index / read-after-write races and server errors are retryable
        // for a safe-to-replay GET.
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, true),
            RetryDecision::Retry
        );
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR, true),
            RetryDecision::Retry
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY, true),
            RetryDecision::Retry
        );
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE, true),
            RetryDecision::Retry
        );
    }

    #[test]
    fn classify_status_does_not_replay_5xx_for_non_idempotent_send() {
        use reqwest::StatusCode;
        // A POST that may already have delivered must not replay a 5xx…
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR, false),
            RetryDecision::Stop
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY, false),
            RetryDecision::Stop
        );
        // …but a pre-delivery 404 target lookup is still safe to retry.
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, false),
            RetryDecision::Retry
        );
    }

    #[test]
    fn classify_status_stops_on_permanent_and_success() {
        use reqwest::StatusCode;
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::OK,
        ] {
            assert_eq!(classify_status(status, true), RetryDecision::Stop);
            assert_eq!(classify_status(status, false), RetryDecision::Stop);
        }
    }

    #[test]
    fn resolve_session_id_falls_back_to_an_exact_session_name() {
        let mut lead = session("12345678-0000-0000-0000-000000000000");
        lead.session_name = "p9-lead".into();
        let mut worker = session("abcdef12-0000-0000-0000-000000000000");
        worker.session_name = "ap-codex".into();
        let sessions = vec![lead, worker];

        assert_eq!(
            resolve_session_id("P9-Lead", &sessions).expect("resolved by name"),
            sessions[0].id
        );
        // Hex-looking input still means an id prefix first.
        assert_eq!(
            resolve_session_id("abc", &sessions).expect("resolved by id"),
            sessions[1].id
        );
        let err = resolve_session_id("p9", &sessions)
            .expect_err("names must match exactly")
            .to_string();
        assert!(err.contains("agent-portal message list"), "{err}");
    }

    #[test]
    fn resolve_session_id_rejects_ambiguous_names() {
        let mut first = session("12345678-0000-0000-0000-000000000000");
        first.session_name = "worker".into();
        let mut second = session("abcdef12-0000-0000-0000-000000000000");
        second.session_name = "worker".into();
        let err = resolve_session_id("worker", &[first, second])
            .expect_err("two sessions share the name")
            .to_string();
        assert!(err.contains("ambiguous"), "{err}");
    }

    #[test]
    fn resolve_session_id_rejects_ambiguous_prefix() {
        let sessions = vec![
            session("12345678-0000-0000-0000-000000000000"),
            session("12345678-ffff-0000-0000-000000000000"),
        ];

        let err = resolve_session_id("12345678", &sessions)
            .expect_err("ambiguous prefix should fail")
            .to_string();
        assert!(err.contains("ambiguous"));
        assert!(err.contains("12345678-0000-0000-0000-000000000000"));
        assert!(err.contains("12345678-ffff-0000-0000-000000000000"));
    }
}
