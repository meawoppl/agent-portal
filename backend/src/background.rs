//! Background maintenance tasks: periodic cleanup loops and the one-shot
//! stale-session sweep that runs after the proxy reconnect grace period.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::db::DbPool;
use crate::handlers;
use crate::handlers::websocket::SessionManager;
use crate::markers::{ARCHIVE_SWEEP_FAILED, RETENTION_TRIM_HELD, SESSION_ARCHIVE_FAILED};
use crate::models;
use crate::schema;
use crate::AppState;

/// Spawn a tokio task that runs `f` on a fixed interval forever.
///
/// `name` is the human-readable task description used in the startup log
/// line (`"Started {name}"`).
pub fn spawn_periodic<F, Fut>(name: &str, period: Duration, state: Arc<AppState>, f: F)
where
    F: Fn(Arc<AppState>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let name = name.to_string();
    tracing::info!("Started {name}");
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        loop {
            interval.tick().await;
            // Run each tick in its own task so a panic surfaces as a JoinError
            // we log and recover from, rather than aborting this loop for the
            // rest of the process lifetime (#1487). Without this, one panicking
            // tick silently retires a maintenance loop — no error line, and
            // /api/health stays 200.
            if let Err(e) = tokio::spawn(f(state.clone())).await {
                tracing::error!("Background task '{name}' tick panicked: {e}");
            }
        }
    });
}

/// Deferred stale session cleanup: wait for proxies to reconnect before
/// marking unreconnected sessions as disconnected. Without this grace
/// period, a backend restart would immediately hide all sessions from the
/// frontend (which only shows status="active") and users would have to
/// restart launchers to get sessions back.
pub fn spawn_stale_session_cleanup(
    pool: DbPool,
    manager: SessionManager,
    notifications: crate::push::NotificationSender,
) {
    tokio::spawn(async move {
        const RECONNECT_GRACE_SECS: u64 = shared::protocol::MAX_RECONNECT_BACKOFF_SECS * 2;
        tracing::info!(
            "Waiting {}s for proxies to reconnect before cleaning stale sessions",
            RECONNECT_GRACE_SECS
        );
        tokio::time::sleep(std::time::Duration::from_secs(RECONNECT_GRACE_SECS)).await;

        let connected_keys: std::collections::HashSet<String> = manager
            .registered_session_keys()
            .into_iter()
            .map(|k| k.to_string())
            .collect();

        let Ok(mut conn) = pool.get() else {
            tracing::error!("Failed to get DB connection for stale session cleanup");
            return;
        };

        use diesel::prelude::*;
        use schema::sessions;

        let active_sessions: Vec<(uuid::Uuid, String)> = match sessions::table
            .filter(sessions::status.eq(shared::SessionStatus::Active.as_str()))
            .select((sessions::id, sessions::session_name))
            .load(&mut conn)
        {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to query active sessions for cleanup: {}", e);
                return;
            }
        };

        // These were ACTIVE and lost their proxy across the grace period.
        // Dispatch filters these candidates for unfinished work and deduplicates
        // by accepted input. Keep the names to fill the notification payload.
        let stale: Vec<(uuid::Uuid, String)> = active_sessions
            .into_iter()
            .filter(|(id, _)| !connected_keys.contains(&id.to_string()))
            .collect();

        // Re-read the live set right before the write and drop anything that
        // reconnected during the query window. Registration is the only writer
        // that sets Active, and it is one-shot — so a proxy that registered
        // between the snapshot above and this UPDATE would otherwise have its
        // Active write clobbered back to Disconnected permanently (#1605). The
        // `status.eq(Active)` guard on the UPDATE closes the remaining sliver:
        // a row a concurrent registration flips can't be demoted here.
        let reconnected: std::collections::HashSet<String> = manager
            .registered_session_keys()
            .into_iter()
            .map(|k| k.to_string())
            .collect();
        let stale: Vec<(uuid::Uuid, String)> = stale
            .into_iter()
            .filter(|(id, _)| !reconnected.contains(&id.to_string()))
            .collect();

        if stale.is_empty() {
            tracing::info!("No stale sessions to clean up after reconnect grace period");
            return;
        }

        let stale_ids: Vec<uuid::Uuid> = stale.iter().map(|(id, _)| *id).collect();

        match diesel::update(
            sessions::table
                .filter(sessions::id.eq_any(&stale_ids))
                .filter(sessions::status.eq(shared::SessionStatus::Active.as_str())),
        )
        .set(sessions::status.eq(shared::SessionStatus::Disconnected.as_str()))
        .execute(&mut conn)
        {
            Ok(updated) => {
                tracing::info!(
                    "Marked {} stale sessions as disconnected ({}s grace period elapsed)",
                    updated,
                    RECONNECT_GRACE_SECS
                );
                for (session_id, session_name) in stale {
                    notifications.emit(crate::push::NotificationEvent::SessionDisconnected {
                        session_id,
                        session_name,
                    });
                }
            }
            Err(e) => {
                tracing::error!("Failed to mark stale sessions as disconnected: {}", e);
            }
        }
    });
}

/// Periodically heal the `sessions.status` column against live truth (#1605).
///
/// `status` is written to `Disconnected` by five paths but back to `Active`
/// only on proxy registration, which is one-shot — so a single spurious
/// `Disconnected` write (a lost sweep race, a backend restart the proxy
/// outran) strands a live session as greyed-out forever, since nothing sets it
/// back. `SessionManager` holds the authoritative live set, so promote any row
/// it says is connected but the column calls `Disconnected` back to `Active`.
///
/// Promote-only by design: the demote direction (Active → Disconnected) is
/// already handled correctly by the generation-guarded socket teardown and the
/// startup sweep, and running it on a tick would both race those paths and
/// re-fire `SessionDisconnected` pushes. This side only ever moves a
/// demonstrably-live session toward `Active`, so it cannot disturb `Replaced`
/// or a genuinely-gone session.
pub async fn reconcile_session_status(app_state: Arc<AppState>) {
    let live: Vec<uuid::Uuid> = app_state
        .session_manager
        .registered_session_keys()
        .into_iter()
        .filter_map(|k| uuid::Uuid::parse_str(&k.to_string()).ok())
        .collect();
    if live.is_empty() {
        return;
    }

    let pool = app_state.db_pool.clone();
    let result = tokio::task::spawn_blocking(move || {
        use diesel::prelude::*;
        use schema::sessions;

        let mut conn = pool.get()?;
        let updated = diesel::update(
            sessions::table
                .filter(sessions::status.eq(shared::SessionStatus::Disconnected.as_str()))
                .filter(sessions::id.eq_any(&live)),
        )
        .set((
            sessions::status.eq(shared::SessionStatus::Active.as_str()),
            sessions::updated_at.eq(diesel::dsl::now),
        ))
        .execute(&mut conn)?;
        anyhow::Ok(updated)
    })
    .await;

    match result {
        Ok(Ok(n)) if n > 0 => {
            tracing::info!("Reconciled {n} live session(s) from disconnected back to active");
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::error!("session status reconcile failed: {e}"),
        Err(e) => tracing::error!("session status reconcile task panicked: {e}"),
    }
}

// Pure decision helper extracted from ensure_session_archived so the
// fresh-archive guard stays unit-testable without I/O. The DB update
// remains the source of truth; this mirrors the `archived_at >= last_activity` check.

/// Whether a session's archive is fresh (covers `last_activity`).
/// Mirrors the guard in `ensure_session_archived`.
pub(crate) fn is_archive_fresh(
    archived_at: Option<chrono::NaiveDateTime>,
    last_activity: chrono::NaiveDateTime,
) -> bool {
    archived_at.is_some_and(|a| a >= last_activity)
}

pub(crate) fn load_archive_eligible(
    conn: &mut diesel::PgConnection,
    cutoff: chrono::NaiveDateTime,
    limit: i64,
) -> diesel::QueryResult<Vec<models::Session>> {
    use diesel::prelude::*;
    use schema::sessions;
    sessions::table
        .filter(sessions::status.ne(shared::SessionStatus::Active.as_str()))
        .filter(sessions::last_activity.lt(cutoff))
        .filter(
            sessions::archived_at
                .is_null()
                .or(sessions::archived_at.lt(sessions::last_activity.nullable())),
        )
        .order(sessions::last_activity.asc())
        .limit(limit)
        .load(conn)
}

/// Archive terminal sessions to long-term storage (#1258 phase 1).
///
/// Selection is idempotent: a session is eligible when it is not active,
/// has been idle past the grace window, and has never been archived — or
/// its `last_activity` advanced past its `archived_at` (it reactivated
/// after archival; deterministic keys make the re-archive an overwrite).
/// DB + file IO run on the blocking pool.
pub async fn run_archive_sweep(app_state: Arc<AppState>) {
    let Some(runtime) = app_state.archive.clone() else {
        return;
    };
    crate::operational_metrics::archive_ran();
    let db_pool = app_state.db_pool.clone();
    match tokio::task::spawn_blocking(move || archive_pending_sessions(&db_pool, &runtime)).await {
        Ok(Ok((archived, failed))) => {
            crate::operational_metrics::archive_result(Some((archived, failed)));
            if archived > 0 || failed > 0 {
                tracing::info!(
                    "Archive sweep: {} session(s) archived, {} failed",
                    archived,
                    failed
                );
            }
            if archived > 0 {
                // `put_session_archive` has exactly one production call site —
                // the path above — so this sweep is the only thing that changes
                // what `/api/history` reads. Refreshing here *is* the freshness
                // mechanism; `HISTORY_SCAN_SELF_HEAL` only covers writers this
                // process can't see (another instance, or the bucket edited
                // out of band).
                if let Some(runtime) = app_state.archive.as_ref() {
                    runtime.warm_scan_cache();
                }
            }
        }
        Ok(Err(e)) => {
            crate::operational_metrics::archive_result(None);
            tracing::error!("{ARCHIVE_SWEEP_FAILED}: {e}");
        }
        Err(e) => {
            crate::operational_metrics::archive_result(None);
            tracing::error!("archive sweep task panicked: {e}");
        }
    }
}

/// Public for the integration harness (`backend/tests/harness.rs`), which
/// drives it against a real Postgres.
pub fn archive_pending_sessions(
    pool: &DbPool,
    runtime: &crate::archive::ArchiveRuntime,
) -> anyhow::Result<(usize, usize)> {
    let mut conn = pool.get()?;
    let cutoff = chrono::Utc::now().naive_utc()
        - chrono::Duration::seconds(crate::archive::ARCHIVE_IDLE_SECS);

    let eligible: Vec<models::Session> =
        load_archive_eligible(&mut conn, cutoff, crate::archive::ARCHIVE_SWEEP_BATCH)?;

    let mut archived = 0;
    let mut failed = 0;
    for session in eligible {
        if ensure_session_archived(&mut conn, runtime, &session) {
            archived += 1;
        } else {
            failed += 1;
        }
    }
    Ok((archived, failed))
}

fn archive_one_session(
    conn: &mut diesel::PgConnection,
    runtime: &crate::archive::ArchiveRuntime,
    session: &models::Session,
) -> anyhow::Result<()> {
    use diesel::Connection;
    conn.transaction(|conn| {
        crate::secrets::expunge::archive_session_lock(conn, session.id)
            .map_err(|_| anyhow::anyhow!("Archive fencing unavailable"))?;
        archive_one_session_inner(conn, runtime, session)?;
        // Publish the archive watermark before releasing its per-session fence.
        use diesel::prelude::*;
        use schema::sessions;
        diesel::update(sessions::table.find(session.id))
            .set(sessions::archived_at.eq(session.last_activity))
            .execute(conn)?;
        Ok(())
    })
}

fn archive_one_session_inner(
    conn: &mut diesel::PgConnection,
    runtime: &crate::archive::ArchiveRuntime,
    session: &models::Session,
) -> anyhow::Result<()> {
    use crate::archive::{
        transcript_key, ArchiveMemberEntry, ArchiveMessageLine, ArchiveTokenTotals,
        ArchiveTranscriptInfo, ArchiveTurnStats, SessionArchiveManifest, ARCHIVE_SCHEMA_VERSION,
    };
    use diesel::prelude::*;
    use schema::{messages, session_members, turn_metrics, users};
    use std::collections::BTreeMap;

    let redactor = crate::secrets::redaction::snapshot_for_user(conn, session.user_id)
        .map_err(|_| anyhow::anyhow!("Archive held until secret rules refresh"))?;

    let (owner_email, owner_nickname, owner_name): (String, Option<String>, Option<String>) =
        users::table
            .find(session.user_id)
            .select((users::email, users::nickname, users::name))
            .first(conn)?;
    // Bake the display label (nickname preferred) into the manifest so the
    // history browser attributes the owner the same way live views do (#1485).
    let owner_name =
        crate::handlers::helpers::preferred_name(owner_nickname.as_deref(), owner_name.as_deref());

    // Membership snapshot for the manifest: visibility ("shared with me")
    // must survive the eventual deletion of the hot DB rows, so the archive
    // is the durable record. Refreshed on every re-archive.
    let member_rows: Vec<(uuid::Uuid, String, String)> = session_members::table
        .inner_join(users::table.on(users::id.eq(session_members::user_id)))
        .filter(session_members::session_id.eq(session.id))
        .select((
            session_members::user_id,
            users::email,
            session_members::role,
        ))
        .load(conn)?;
    let members = if member_rows.is_empty() {
        None
    } else {
        Some(
            member_rows
                .into_iter()
                .map(|(user_id, email, role)| ArchiveMemberEntry {
                    user_id,
                    email,
                    role,
                })
                .collect(),
        )
    };

    // Keep record bodies off the heap: libpq's default loading mode buffers a
    // whole result even for load_iter, so explicitly request row-by-row mode.
    use std::io::Write;
    let hot_ids: Vec<uuid::Uuid> = messages::table
        .filter(messages::session_id.eq(session.id))
        .select(messages::id)
        .load(conn)?;
    let hot_id_set: std::collections::HashSet<_> = hot_ids.iter().copied().collect();
    let rows = messages::table
        .filter(messages::id.eq_any(&hot_ids))
        .order((messages::created_at.asc(), messages::id.asc()))
        .select((
            messages::id,
            messages::role,
            messages::content,
            messages::created_at,
            messages::agent_type,
            messages::source_created_at,
        ))
        .load_iter::<(
            uuid::Uuid,
            String,
            String,
            chrono::NaiveDateTime,
            String,
            Option<chrono::NaiveDateTime>,
        ), diesel::pg::PgRowByRowLoadingMode>(conn)?;
    let current = rows.map(|row| {
        let (id, role, content, created_at, agent_type, source_created_at) =
            row.map_err(std::io::Error::other)?;
        if content.len() > 4 * 1024 * 1024 {
            return Err(std::io::Error::other("Archive record exceeds safe budget"));
        }
        if content.starts_with('{') || content.starts_with('[') {
            crate::secrets::redaction::validate_json_budget(content.as_bytes())
                .map_err(|_| std::io::Error::other("Archive record exceeds JSON budget"))?;
        }
        let content = serde_json::from_str(&content).unwrap_or(serde_json::Value::String(content));
        Ok(ArchiveMessageLine {
            source_created_at: source_created_at.map(|time| time.and_utc()),
            id,
            role,
            content,
            created_at,
            agent_type,
        })
    });
    let mut existing_reader = runtime
        .store
        .transcript_reader(session.user_id, session.id)?;
    let existing = std::iter::from_fn(move || {
        match crate::secrets::expunge::bounded_line(existing_reader.as_mut()) {
            Ok(Some(bytes)) => Some(Ok(bytes)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    })
    .filter_map(|line| match line {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => None,
        line => Some(line.and_then(|bytes| {
            crate::secrets::redaction::validate_json_budget(&bytes)
                .map_err(|_| std::io::Error::other("Archive record exceeds JSON budget"))?;
            serde_json::from_slice::<ArchiveMessageLine>(&bytes).map_err(std::io::Error::other)
        })),
    });
    let mut compressed = tempfile::tempfile()?;
    let mut encoder = zstd::Encoder::new(&mut compressed, 9)?;
    let mut message_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut user_message_count = 0i64;
    let mut message_count = 0i64;
    let mut transcript_bytes = 0u64;
    let mut media_entries = BTreeMap::new();
    archive_format::stream_merge_transcript(existing, current, &hot_id_set, |line| {
        let mut sanitized_line = line.clone();
        redactor.redact_agent_json(&mut sanitized_line.content);
        let line = &sanitized_line;
        *message_counts.entry(line.role.clone()).or_default() += 1;
        message_count += 1;
        if line.role == "user" && shared::user_messages::is_substantive_user_record(&line.content) {
            user_message_count += 1;
        }
        if let Some(entries) = collect_session_media(
            runtime,
            session.user_id,
            session.id,
            std::slice::from_ref(line),
        ) {
            for entry in entries {
                media_entries.entry(entry.media_id).or_insert(entry);
            }
        }
        if runtime.config.transcripts {
            // Only one record's serialization is live at a time.
            let bytes = serde_json::to_vec(line)?;
            encoder.write_all(&bytes)?;
            encoder.write_all(b"\n")?;
            transcript_bytes += bytes.len() as u64 + 1;
        }
        Ok(())
    })?;
    encoder.finish()?;

    // Turn aggregates for the manifest (analytics reads these, never the
    // transcript body).
    type TurnAggRow = (
        Option<String>,
        Option<String>,
        bool,
        i64,
        i64,
        Option<String>,
        i32,
        i32,
        Option<i64>,
    );
    let turn_rows: Vec<TurnAggRow> = turn_metrics::table
        .filter(turn_metrics::session_id.eq(session.id))
        .select((
            turn_metrics::model,
            turn_metrics::stop_reason,
            turn_metrics::is_error,
            turn_metrics::thinking_tokens,
            turn_metrics::subagent_tokens,
            turn_metrics::service_tier,
            turn_metrics::tool_call_count,
            turn_metrics::stream_restarts,
            turn_metrics::total_duration_ms,
        ))
        .load(conn)?;

    let mut turns = ArchiveTurnStats {
        count: turn_rows.len() as i64,
        ..Default::default()
    };
    let mut thinking = 0i64;
    let mut subagent = 0i64;
    let mut models_seen = std::collections::BTreeSet::new();
    for (model, stop_reason, is_error, t, s, tier, tool_calls, restarts, duration_ms) in &turn_rows
    {
        if *is_error {
            turns.errored += 1;
        }
        if let Some(reason) = stop_reason {
            *turns.stop_reasons.entry(reason.clone()).or_default() += 1;
        }
        if let Some(model) = model {
            models_seen.insert(model.clone());
        }
        if let Some(tier) = tier {
            *turns.service_tiers.entry(tier.clone()).or_default() += 1;
        }
        turns.tool_calls += i64::from(*tool_calls);
        turns.stream_restarts += i64::from(*restarts);
        turns.total_duration_ms += duration_ms.unwrap_or(0);
        thinking += t;
        subagent += s;
    }
    turns.models = models_seen.into_iter().collect();

    // Media section: which write-through blobs survive in the archive for this
    // session (#1450 durability). Best-effort and truthful — it lists only
    // blobs whose archive sidecar is present, so a media whose write-through
    // failed (or predates the feature) is simply omitted and the sweep never
    // fails on it. `None` when media archiving is disabled or none survived.
    let media = (!media_entries.is_empty()).then(|| media_entries.into_values().collect());
    let archived_at = chrono::Utc::now().naive_utc();
    let transcripts_enabled = runtime.config.transcripts && message_count > 0;
    let transcript_info = transcripts_enabled.then(|| ArchiveTranscriptInfo {
        object_key: transcript_key(session.user_id, session.id),
        compression: crate::archive::TRANSCRIPT_COMPRESSION.to_string(),
        message_count,
        bytes: transcript_bytes,
    });
    let manifest = SessionArchiveManifest {
        schema_version: ARCHIVE_SCHEMA_VERSION,
        session_id: session.id,
        user_id: session.user_id,
        owner_email,
        owner_name,
        session_name: session.session_name.clone(),
        agent_type: session.agent_type.clone(),
        status: session.status.clone(),
        working_directory: session.working_directory.clone(),
        hostname: session.hostname.clone(),
        git_branch: session.git_branch.clone(),
        repo_url: session.repo_url.clone(),
        pr_url: session.pr_url.clone(),
        client_version: session.client_version.clone(),
        created_at: session.created_at,
        last_activity: session.last_activity,
        archived_at,
        message_counts,
        user_message_count: Some(user_message_count),
        tokens: ArchiveTokenTotals {
            input: session.input_tokens,
            output: session.output_tokens,
            cache_creation: session.cache_creation_tokens,
            cache_read: session.cache_read_tokens,
            thinking,
            subagent,
        },
        total_cost_usd: session.total_cost_usd,
        turns,
        transcript: transcript_info,
        media,
        launcher_id: session.launcher_id,
        launcher_version: session.launcher_version.clone(),
        forked_from_session_id: session.forked_from_session_id,
        fork_point_turn_id: session.fork_point_turn_id.clone(),
        scheduled_task_id: session.scheduled_task_id,
        claude_args: session.claude_args.0.clone(),
        // Per-write provenance: whichever backend runs this sweep stamps
        // its own version, so a re-archive reflects the newer writer.
        archived_by_version: Some(crate::BUILD_INFO.version.to_string()),
        members,
    };
    let mut manifest = manifest;
    redactor.redact_manifest(&mut manifest);
    crate::secrets::redaction::lock_generation(conn)
        .map_err(|_| anyhow::anyhow!("Archive redaction fence unavailable"))?;
    if crate::secrets::redaction::snapshot(conn)
        .map_err(|_| anyhow::anyhow!("Archive redaction rules unavailable"))?
        .generation
        != redactor.generation
    {
        anyhow::bail!("Archive held because secret rules changed during preparation");
    }
    runtime
        .store
        .put_session_archive_file(&manifest, transcripts_enabled.then_some(&mut compressed))?;
    runtime.stats.record_success(transcript_bytes);
    Ok(())
}

/// Build the manifest's media section by scanning the transcript for
/// `agent-portal show` blobs and keeping those that survive in the archive.
///
/// The media_id → session mapping has no dedicated table — #1450 embeds the
/// served URL (`/api/images/{id}` / `/api/media/{id}`) in the portal transcript
/// row — so the transcript *is* the source of truth for what the session
/// referenced. For each referenced blob we consult the archive's sidecar
/// ([`ArchivedMediaMeta`]): present means the write-through succeeded and the
/// bytes are durable, so we emit an authoritative [`MediaEntry`] from it;
/// absent means we omit it (write-through failed, was disabled, or the blob
/// predates the feature). Returns `None` when media archiving is off or nothing
/// survived, so the manifest field stays absent in those cases.
fn collect_session_media(
    runtime: &crate::archive::ArchiveRuntime,
    user_id: uuid::Uuid,
    session_id: uuid::Uuid,
    lines: &[crate::archive::ArchiveMessageLine],
) -> Option<Vec<crate::archive::MediaEntry>> {
    use crate::archive::{media_key, MediaEntry};
    use shared::{PortalContent, PortalMessage};

    if !runtime.config.media {
        return None;
    }

    // Preserve first-seen order while de-duplicating repeated references.
    let mut seen: std::collections::HashSet<uuid::Uuid> = std::collections::HashSet::new();
    let mut entries: Vec<MediaEntry> = Vec::new();

    for line in lines {
        let Ok(portal) = serde_json::from_value::<PortalMessage>(line.content.clone()) else {
            continue;
        };
        for content in &portal.content {
            let (kind, data) = match content {
                PortalContent::Image { data, .. } => ("image", data),
                PortalContent::Video { data, .. } => ("video", data),
                PortalContent::Audio { data, .. } => ("audio", data),
                PortalContent::Figure { data, .. } => ("figure", data),
                _ => continue,
            };
            let Some(media_id) = parse_media_id(data, kind) else {
                continue;
            };
            if !seen.insert(media_id) {
                continue;
            }
            // Include only blobs the archive actually holds (sidecar present).
            match runtime.store.get_media_meta(user_id, session_id, media_id) {
                Ok(Some(meta)) => entries.push(MediaEntry {
                    media_id,
                    kind: meta.kind,
                    content_type: meta.content_type,
                    bytes: meta.bytes,
                    object_key: media_key(user_id, session_id, media_id),
                    uploaded_at: meta.uploaded_at,
                }),
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    "Archive media manifest: sidecar read failed for {media_id}: {e}"
                ),
            }
        }
    }

    (!entries.is_empty()).then_some(entries)
}

/// Extract the media id from a served URL (`/api/images/{id}` for `kind`
/// `"image"`, `/api/media/{id}` for `"video"` or `"figure"`); `None` if it isn't a served-url
/// reference of that kind.
fn parse_media_id(data: &str, kind: &str) -> Option<uuid::Uuid> {
    let prefix = match kind {
        "image" => "/api/images/",
        "video" | "audio" | "figure" => "/api/media/",
        _ => return None,
    };
    data.strip_prefix(prefix)?.parse().ok()
}

/// Archive every session whose messages the retention trim is about to
/// touch (#1258 phase 2): sessions holding messages older than the age
/// cutoff, plus sessions over the per-session count cap. Unlike the idle
/// sweep, this deliberately ignores idle/status eligibility — an ACTIVE
/// long-running session gets its history captured before it's trimmed,
/// and merge-on-rearchive folds later messages in.
///
/// Returns the set of session ids whose archive attempt FAILED this cycle.
/// Archive-first is the invariant: the caller holds the trim for these
/// sessions (excludes them from both delete paths) so an archive outage that
/// coincides with a retention cycle can never lose the unarchived delta — the
/// trim is retried next cycle once the archive succeeds. Sessions with a
/// fresh/successful archive are absent from the set and trim normally.
struct RetentionArchives {
    held: std::collections::HashSet<uuid::Uuid>,
    count_candidates: Vec<uuid::Uuid>,
    age_candidates: Vec<uuid::Uuid>,
    next_age_cursor: Option<handlers::retention::AgeCursor>,
}

fn archive_retention_candidates(
    conn: &mut diesel::PgConnection,
    runtime: &crate::archive::ArchiveRuntime,
    config: &handlers::retention::RetentionConfig,
    pending: &[uuid::Uuid],
    age_cursor: Option<handlers::retention::AgeCursor>,
) -> diesel::QueryResult<RetentionArchives> {
    use diesel::prelude::*;
    use schema::sessions;

    use handlers::retention::{
        old_message_candidates, with_cleanup_timeout, MAX_DELETES_PER_CYCLE,
    };

    let age_rows = with_cleanup_timeout(conn, |conn| {
        old_message_candidates(
            conn,
            *config,
            MAX_DELETES_PER_CYCLE,
            &Default::default(),
            age_cursor,
        )
    })
    .unwrap_or_else(|error| {
        tracing::error!("Failed to select age-retention candidates: {error}");
        Vec::new()
    });
    // If an old session cannot be archived, advance the scan past it so
    // unrelated age trims can proceed; the end of the scan wraps to the head.
    let next_age_cursor = age_rows
        .last()
        .filter(|_| age_rows.len() == MAX_DELETES_PER_CYCLE)
        .map(|(id, _, timestamp)| (*timestamp, *id));
    let (affected, count_candidates) = with_cleanup_timeout(conn, |conn| {
        let mut affected: std::collections::HashSet<_> =
            age_rows.iter().map(|(_, session, _)| *session).collect();
        let mut count_candidates = Vec::new();
        for &session in pending {
            if handlers::retention::session_over_limit(
                conn,
                session,
                config.max_messages_per_session,
            )? {
                affected.insert(session);
                count_candidates.push(session);
            }
        }
        Ok::<_, diesel::result::Error>((affected, count_candidates))
    })?;

    if affected.is_empty() {
        return Ok(RetentionArchives {
            held: affected,
            count_candidates,
            age_candidates: Vec::new(),
            next_age_cursor,
        });
    }

    let candidates: Vec<models::Session> = with_cleanup_timeout(conn, |conn| {
        sessions::table
            .filter(sessions::id.eq_any(affected.iter().copied().collect::<Vec<_>>()))
            .load::<models::Session>(conn)
    })?;

    let mut archived = 0;
    let mut failed: std::collections::HashSet<uuid::Uuid> = std::collections::HashSet::new();
    for session in &candidates {
        if ensure_session_archived(conn, runtime, session) {
            archived += 1;
        } else {
            failed.insert(session.id);
        }
    }
    if archived > 0 {
        tracing::info!(
            "Pre-retention archive: {} of {} candidate session(s) captured",
            archived,
            candidates.len()
        );
    }
    let age_candidates = age_rows
        .into_iter()
        .filter_map(|(id, session, _)| (!failed.contains(&session)).then_some(id))
        .collect();
    Ok(RetentionArchives {
        held: failed,
        count_candidates,
        age_candidates,
        next_age_cursor,
    })
}

/// Archive `session` if its archive is missing or stale, updating
/// `archived_at` on success. Returns whether the session now has a fresh
/// archive. Shared by the sweep, the retention gates (#1258 phase 2), and
/// the close-session handler's final pre-delete archive.
pub(crate) fn ensure_session_archived(
    conn: &mut diesel::PgConnection,
    runtime: &crate::archive::ArchiveRuntime,
    session: &models::Session,
) -> bool {
    use diesel::prelude::*;
    use schema::sessions;

    // One whole archive job at a time bounds process-wide working memory and
    // prevents retention/sweep/close from reading and overwriting stale archives.
    let _writer = runtime
        .manifest_write_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session = match sessions::table
        .find(session.id)
        .first::<models::Session>(conn)
    {
        Ok(session) => session,
        Err(e) => {
            tracing::error!("{SESSION_ARCHIVE_FAILED} session={}: {e}", session.id);
            return false;
        }
    };
    if is_archive_fresh(session.archived_at, session.last_activity) {
        return true;
    }
    match archive_one_session(conn, runtime, &session) {
        Ok(()) => true,
        Err(e) => {
            runtime.stats.record_failure(&e.to_string());
            tracing::error!("{SESSION_ARCHIVE_FAILED} session={}: {e}", session.id);
            false
        }
    }
}

/// Evict proxy/launcher connections that have gone silent past their
/// liveness deadline (see `session_manager/liveness.rs`, #1256). The
/// eviction cancels each stale connection's socket task, so the client's
/// reconnect logic recovers automatically.
pub async fn run_liveness_sweep(app_state: Arc<AppState>) {
    if let Err(e) = crate::handlers::session_spawn::sweep(app_state.clone()).await {
        tracing::error!("{}: {:?}", crate::markers::SPAWN_LIFECYCLE_FAILED, e);
    }
    use crate::handlers::websocket::{
        LAUNCHER_LIVENESS_DEADLINE_SECS, PROXY_LIVENESS_DEADLINE_SECS,
    };

    let expired = app_state.session_manager.sweep_expired_pending_messages();
    if expired > 0 {
        tracing::info!("Expired {expired} queued messages for disconnected proxies");
    }
    let (proxies, launchers) = app_state.session_manager.sweep_stale_connections(
        PROXY_LIVENESS_DEADLINE_SECS,
        LAUNCHER_LIVENESS_DEADLINE_SECS,
    );
    if proxies > 0 || launchers > 0 {
        tracing::warn!(
            "Liveness sweep evicted {} proxy and {} launcher connection(s)",
            proxies,
            launchers
        );
    }
    app_state
        .session_manager
        .sweep_stale_agent_progress(crate::handlers::websocket::PROGRESS_BAR_TTL);
}

/// Query user spend from DB and broadcast to all connected web clients
pub async fn broadcast_user_spend_updates(app_state: Arc<AppState>) {
    use diesel::prelude::*;
    use shared::{ServerToClient, SessionCost};

    if !app_state.session_manager.has_any_user_clients() {
        return;
    }

    let connected_user_ids = app_state.session_manager.get_all_user_ids();
    if connected_user_ids.is_empty() {
        return;
    }

    let Ok(mut conn) = app_state.db_pool.get() else {
        tracing::error!("Failed to get DB connection for spend broadcast");
        return;
    };

    // Single query: fetch all sessions with cost > 0 for all connected users
    type CostRow = (uuid::Uuid, uuid::Uuid, f64, i64, i64, i64, i64);
    let all_sessions: Vec<CostRow> = match schema::sessions::table
        .filter(schema::sessions::user_id.eq_any(&connected_user_ids))
        .filter(schema::sessions::total_cost_usd.gt(0.0))
        .select((
            schema::sessions::user_id,
            schema::sessions::id,
            schema::sessions::total_cost_usd,
            schema::sessions::input_tokens,
            schema::sessions::output_tokens,
            schema::sessions::cache_creation_tokens,
            schema::sessions::cache_read_tokens,
        ))
        .load(&mut conn)
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Failed to query session costs for spend broadcast: {}", e);
            return;
        }
    };

    // Single query: fetch deleted session costs for all connected users
    let deleted_costs: Vec<(uuid::Uuid, f64)> = schema::deleted_session_costs::table
        .filter(schema::deleted_session_costs::user_id.eq_any(&connected_user_ids))
        .filter(schema::deleted_session_costs::cost_usd.gt(0.0))
        .select((
            schema::deleted_session_costs::user_id,
            schema::deleted_session_costs::cost_usd,
        ))
        .load(&mut conn)
        .unwrap_or_default();

    // Build a map of user_id -> deleted cost
    let deleted_cost_map: std::collections::HashMap<uuid::Uuid, f64> =
        deleted_costs.into_iter().collect();

    // Group sessions by user_id
    let mut user_sessions: std::collections::HashMap<uuid::Uuid, Vec<SessionCost>> =
        std::collections::HashMap::new();
    let mut user_active_cost: std::collections::HashMap<uuid::Uuid, f64> =
        std::collections::HashMap::new();

    for (uid, sid, cost, inp, outp, cache_create, cache_read) in all_sessions {
        *user_active_cost.entry(uid).or_default() += cost;
        user_sessions.entry(uid).or_default().push(SessionCost {
            session_id: sid,
            total_cost_usd: cost,
            input_tokens: inp,
            output_tokens: outp,
            cache_creation_tokens: cache_create,
            cache_read_tokens: cache_read,
        });
    }

    // Broadcast to each connected user
    for uid in &connected_user_ids {
        let active_cost = user_active_cost.get(uid).copied().unwrap_or(0.0);
        let deleted_cost = deleted_cost_map.get(uid).copied().unwrap_or(0.0);
        let total_spend = active_cost + deleted_cost;
        let session_costs = user_sessions.remove(uid).unwrap_or_default();

        if total_spend > 0.0 || !session_costs.is_empty() {
            app_state.session_manager.broadcast_to_user(
                uid,
                ServerToClient::UserSpendUpdate {
                    total_spend_usd: total_spend,
                    session_costs,
                },
            );
        }
    }
}

/// Check the durable session list once for all connected accounts. Only the
/// account whose list changed receives an invalidation, and the existing
/// authorized REST endpoint is the source of the list itself.
pub async fn watch_session_lists(state: Arc<AppState>) {
    use std::collections::HashMap;

    let mut previous = HashMap::new();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let users = state.session_manager.get_all_user_ids();
        if users.is_empty() {
            previous.clear();
            continue;
        }
        let pool = state.db_pool.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            Ok::<_, anyhow::Error>(session_list_revisions(&mut conn, users)?)
        })
        .await;
        match result {
            Ok(Ok(current)) => {
                for (user, revision) in &current {
                    if previous.get(user) != Some(revision) {
                        state
                            .session_manager
                            .broadcast_to_user(user, shared::ServerToClient::SessionListChanged);
                    }
                }
                previous = current;
            }
            Ok(Err(error)) => tracing::warn!(
                "{}: revision query failed: {error}",
                crate::markers::SESSION_LIST_WATCH_FAILED
            ),
            Err(error) => tracing::error!(
                "{}: worker failed: {error}",
                crate::markers::SESSION_LIST_WATCH_FAILED
            ),
        }
    }
}

fn session_list_revisions(
    conn: &mut diesel::PgConnection,
    users: Vec<uuid::Uuid>,
) -> diesel::QueryResult<std::collections::HashMap<uuid::Uuid, String>> {
    use diesel::prelude::*;
    use diesel::sql_types::{Array, Text, Uuid as SqlUuid};

    #[derive(QueryableByName)]
    struct Revision {
        #[diesel(sql_type = SqlUuid)]
        user_id: uuid::Uuid,
        #[diesel(sql_type = Text)]
        digest: String,
    }

    // Leave frame-level activity and accounting out of the revision. The
    // rail orders by last_messaged_at and gets metrics/spend on separate
    // channels. A slow fallback refreshes other fields and older servers.
    let revisions = diesel::sql_query(
        "SELECT u.user_id,
                md5(g.generation::text || ':' || COALESCE(
                    string_agg(md5(ROW(s.id, s.user_id, s.session_name, s.session_key,
                        s.working_directory, s.status, s.last_messaged_at, s.created_at,
                        s.git_branch, m.role, s.hostname, s.launcher_id, s.pr_url,
                        s.repo_url, s.open_prs, s.agent_type, s.client_version,
                        s.scheduled_task_id, s.paused, s.claude_args, s.last_model,
                        s.spawned_by, s.spawn_depth, s.forked_from_session_id,
                        s.fork_point_turn_id)::text), '' ORDER BY s.id)
                    FILTER (WHERE s.id IS NOT NULL), '')) AS digest
         FROM unnest($1::uuid[]) AS u(user_id)
         CROSS JOIN secrets_generation g
         LEFT JOIN session_members m ON m.user_id = u.user_id
         LEFT JOIN sessions s ON s.id = m.session_id AND s.status <> $2
         WHERE g.id = 1
         GROUP BY u.user_id, g.generation",
    )
    .bind::<Array<SqlUuid>, _>(users)
    .bind::<Text, _>(shared::SessionStatus::Replaced.as_str())
    .load::<Revision>(conn)?;
    Ok(revisions
        .into_iter()
        .map(|row| (row.user_id, row.digest))
        .collect())
}

#[cfg(test)]
#[test]
fn session_list_revision_tracks_membership_and_ignores_output_recency() {
    use crate::schema::{session_members, sessions};
    use diesel::prelude::*;

    let Some(pool) = crate::test_support::shared_pool() else {
        return;
    };
    pool.get()
        .unwrap()
        .test_transaction::<_, diesel::result::Error, _>(|conn| {
            let owner = crate::test_support::insert_user(conn, "session-list-owner");
            let viewer = crate::test_support::insert_user(conn, "session-list-viewer");
            let session = crate::test_support::insert_session(conn, owner.id, "watch list");
            let revision = |conn: &mut diesel::PgConnection| {
                session_list_revisions(conn, vec![owner.id, viewer.id]).unwrap()
            };
            let before = revision(conn);
            diesel::insert_into(session_members::table)
                .values((
                    session_members::session_id.eq(session.id),
                    session_members::user_id.eq(viewer.id),
                    session_members::role.eq("viewer"),
                ))
                .execute(conn)?;
            let joined = revision(conn);
            assert_eq!(joined[&owner.id], before[&owner.id]);
            assert_ne!(joined[&viewer.id], before[&viewer.id]);

            diesel::update(sessions::table.find(session.id))
                .set(sessions::last_activity.eq(diesel::dsl::now))
                .execute(conn)?;
            assert_eq!(revision(conn), joined);
            diesel::update(sessions::table.find(session.id))
                .set(sessions::session_name.eq("renamed"))
                .execute(conn)?;
            assert_ne!(revision(conn)[&viewer.id], joined[&viewer.id]);
            diesel::delete(
                session_members::table.filter(session_members::session_id.eq(session.id)),
            )
            .execute(conn)?;
            assert_eq!(revision(conn), before);
            Ok(())
        });
}

/// Purge expired device flow codes from the in-memory store
pub async fn purge_expired_device_codes(app_state: Arc<AppState>) {
    let Some(store) = &app_state.device_flow_store else {
        return;
    };
    let mut map = store.write().await;
    let before = map.len();
    map.retain(|_, state| state.expires_at > std::time::SystemTime::now());
    let removed = before - map.len();
    if removed > 0 {
        tracing::debug!("Purged {} expired device flow codes", removed);
    }
}

/// Run retention cleanup: delete old messages and truncate per-session counts
pub async fn run_retention_cleanup(app_state: Arc<AppState>) {
    crate::operational_metrics::retention_ran();
    use handlers::retention::RetentionConfig;

    let cleanup_manager = app_state.session_manager.clone();
    let age_cursor = cleanup_manager.retention_age_cursor();
    let db_pool = app_state.db_pool.clone();
    let archive = app_state.archive.clone();
    let config = RetentionConfig::new(
        app_state.message_retention_count,
        app_state.message_retention_days,
    );

    // Everything below is blocking work — synchronous Diesel queries plus, with
    // an object-store archive, `block_on` reads inside
    // archive_retention_candidates. It MUST run on the blocking pool: those
    // reads panic ("Cannot start a runtime from within a runtime") when driven
    // from an async runtime worker, which silently killed this loop before
    // #1487 (the sweep at run_archive_sweep already uses spawn_blocking).
    let result = tokio::task::spawn_blocking(move || {
        use handlers::retention::{
            count_candidates, finish_count_candidates, with_cleanup_timeout,
        };

        let mut conn = db_pool.get()?;
        let dirty = with_cleanup_timeout(&mut conn, |conn| count_candidates(conn, config))?;
        let session_ids = dirty
            .iter()
            .map(|candidate| candidate.session_id)
            .collect::<Vec<_>>();

        // #1258 phase 2: capture messages into the archive BEFORE the trim
        // deletes them from the hot DB. Archive-first is the invariant — a
        // session whose pre-trim archive FAILS this cycle has its trim HELD
        // (excluded from both delete paths below) and retried next cycle, so an
        // archive outage that coincides with a retention cycle never loses the
        // unarchived delta. Trade-off: the hot DB keeps growing for those
        // sessions until the archive recovers, which is the correct failure
        // mode (data preserved over a bounded space cost). This mirrors the
        // held semantics of run_session_age_cleanup. When archiving is DISABLED
        // the held set is empty and trims run exactly as before — running
        // retention without an archive is the operator's explicit choice.
        let (held_ids, count_candidates, age_candidates) = match &archive {
            Some(runtime) => {
                let plan = archive_retention_candidates(
                    &mut conn,
                    runtime,
                    &config,
                    &session_ids,
                    age_cursor,
                )?;
                cleanup_manager.set_retention_age_cursor(plan.next_age_cursor);
                (plan.held, plan.count_candidates, Some(plan.age_candidates))
            }
            None => (std::collections::HashSet::new(), session_ids, None),
        };
        if !held_ids.is_empty() {
            // Stable marker aligned with SESSION_ARCHIVE_FAILED: alert on this
            // to catch an archive outage that is silently blocking retention.
            tracing::warn!(
                "{RETENTION_TRIM_HELD} {} sessions pending archive",
                held_ids.len()
            );
        }

        let (age_deleted, count_deleted, retry) = handlers::retention::run_retention_cleanup(
            &mut conn,
            count_candidates,
            config,
            &held_ids,
            age_candidates.as_deref(),
        );
        with_cleanup_timeout(&mut conn, |conn| {
            finish_count_candidates(conn, dirty, &retry)
        })?;
        Ok::<_, anyhow::Error>((age_deleted, count_deleted, retry.len()))
    })
    .await;

    match result {
        Ok(Ok((age_deleted, count_deleted, retries))) => {
            crate::operational_metrics::retention_result(Some((
                age_deleted + count_deleted,
                retries,
            )));
            if age_deleted > 0 || count_deleted > 0 {
                tracing::info!(
                    "Retention cleanup complete: {} old, {} over-limit",
                    age_deleted,
                    count_deleted
                );
            }
        }
        Ok(Err(e)) => {
            crate::operational_metrics::retention_result(None);
            tracing::error!("Retention cleanup failed: {e}");
        }
        Err(e) => {
            crate::operational_metrics::retention_result(None);
            tracing::error!("Retention cleanup task panicked: {e}");
        }
    }
}

/// Delete sessions whose last_activity is older than SESSION_MAX_AGE_DAYS
pub async fn run_session_age_cleanup(app_state: Arc<AppState>) {
    let max_days = app_state.session_max_age_days;
    if max_days == 0 {
        return;
    }
    let db_pool = app_state.db_pool.clone();
    let archive = app_state.archive.clone();
    let manager = app_state.session_manager.clone();

    // Blocking work on the blocking pool: Diesel queries plus, with an
    // object-store archive, the same `block_on` reads inside
    // ensure_session_archived that would panic on an async runtime worker
    // (#1487, the twin of the retention path above).
    let result = tokio::task::spawn_blocking(move || {
        use diesel::prelude::*;
        use handlers::helpers::delete_session_rows;

        let mut conn = db_pool.get()?;

        let cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(i64::from(max_days));
        let old_sessions: Vec<models::Session> =
            handlers::retention::with_cleanup_timeout(&mut conn, |conn| {
                schema::sessions::table
                    .filter(schema::sessions::last_activity.lt(cutoff))
                    .load::<models::Session>(conn)
            })?;

        let mut deleted = 0;
        let mut held = 0;
        for session in &old_sessions {
            // #1258 phase 2: when archiving is enabled, an eligible session is
            // only deleted once it has a fresh archive; on archive failure the
            // deletion is HELD (retried next cycle) and the failure recorded —
            // retention can never silently destroy the last copy.
            if let Some(runtime) = &archive {
                if !ensure_session_archived(&mut conn, runtime, session) {
                    held += 1;
                    continue;
                }
            }
            match handlers::retention::with_cleanup_timeout(&mut conn, |conn| {
                delete_session_rows(conn, session, true)
            }) {
                Ok(_) => {
                    manager.forget_deleted_session(session.id, &session.session_key);
                    deleted += 1;
                }
                Err(e) => tracing::error!("Failed to delete old session {}: {:?}", session.id, e),
            }
        }
        Ok::<(usize, usize), anyhow::Error>((deleted, held))
    })
    .await;

    match result {
        Ok(Ok((deleted, held))) => {
            if deleted > 0 || held > 0 {
                tracing::info!(
                    "Session age cleanup: deleted {} sessions older than {} days{}",
                    deleted,
                    max_days,
                    if held > 0 {
                        format!(" ({held} held pending archive)")
                    } else {
                        String::new()
                    }
                );
            }
        }
        Ok(Err(e)) => tracing::error!("Session age cleanup query failed: {e}"),
        Err(e) => tracing::error!("Session age cleanup task panicked: {e}"),
    }
}

/// Delete proxy auth tokens whose expiration is more than 7 days in the past.
pub async fn run_expired_token_cleanup(app_state: Arc<AppState>) {
    let db_pool = app_state.db_pool.clone();
    match tokio::task::spawn_blocking(move || {
        let mut conn = db_pool.get()?;
        handlers::retention::with_cleanup_timeout(&mut conn, delete_expired_tokens)?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::error!("Token cleanup failed: {error}"),
        Err(error) => tracing::error!("Token cleanup task panicked: {error}"),
    }
}

fn delete_expired_tokens(conn: &mut diesel::PgConnection) -> diesel::QueryResult<()> {
    use diesel::prelude::*;

    let token_cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::days(7);
    let expired = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(schema::proxy_auth_tokens::expires_at.lt(token_cutoff)),
    )
    .execute(conn)?;

    // Delete revoked credentials past the same window. Neither pass around this
    // one collects them: launcher-spawned tokens carry no expiry, and
    // `expires_at < cutoff` is never true for NULL, so every session that ever
    // ran left a revoked row behind forever — June credentials were still
    // listed in late August. A revoked token cannot authenticate, so it is kept
    // only long enough to stay visible in the UI after the fact.
    //
    // Aged on `created_at` because there is no `revoked_at` column. A token
    // revoked long after it was minted is therefore collected sooner than seven
    // days, which is harmless for a credential that can no longer be used — and
    // `created_at` is NOT NULL, so this cannot repeat the NULL-comparison bug it
    // exists to fix.
    let revoked = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(schema::proxy_auth_tokens::revoked.eq(true))
            .filter(schema::proxy_auth_tokens::created_at.lt(token_cutoff)),
    )
    .execute(conn)?;

    // Delete leaked launcher-spawned tokens (#1045). These are minted per
    // launch and only ever bound to a session on a *successful* proxy
    // registration; a launch whose proxy never registers leaves a
    // never-expiring, never-bound, never-revoked token behind. A legitimate
    // launch token is bound within seconds, so any still unbound an hour after
    // creation belongs to a failed launch and is safe to delete.
    let leak_cutoff = chrono::Utc::now().naive_utc() - chrono::Duration::hours(1);
    let leaked = diesel::delete(
        schema::proxy_auth_tokens::table
            .filter(
                schema::proxy_auth_tokens::name
                    .eq(crate::handlers::proxy_tokens::LAUNCH_TOKEN_NAME),
            )
            .filter(schema::proxy_auth_tokens::session_id.is_null())
            .filter(schema::proxy_auth_tokens::created_at.lt(leak_cutoff)),
    )
    .execute(conn)?;
    if expired + revoked + leaked > 0 {
        tracing::info!("Token cleanup: {expired} expired, {revoked} revoked, {leaked} leaked");
    }
    Ok(())
}

#[cfg(test)]
mod background_decision_tests {
    use super::is_archive_fresh;
    use chrono::{NaiveDate, NaiveDateTime};

    fn dt(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
    }

    #[test]
    fn is_archive_fresh_matches_ensure_guard() {
        let last = dt(2026, 1, 9, 10);
        assert!(!is_archive_fresh(None, last));
        assert!(!is_archive_fresh(Some(dt(2026, 1, 8, 0)), last));
        assert!(is_archive_fresh(Some(last), last));
        assert!(is_archive_fresh(Some(dt(2026, 1, 10, 0)), last));
    }
}

#[cfg(test)]
mod archive_pending_sessions_db_tests {
    use crate::schema::sessions;
    use chrono::NaiveDateTime;
    use diesel::prelude::*;
    use uuid::Uuid;

    fn insert_session(
        conn: &mut diesel::PgConnection,
        user_id: Uuid,
        status: &str,
        last_activity: NaiveDateTime,
        archived_at: Option<NaiveDateTime>,
    ) -> Uuid {
        let session = crate::test_support::insert_session(conn, user_id, "test-archive-pending");
        let id = session.id;
        // Override the helper defaults (status) and DB defaults (timestamps)
        // to the exact values for the predicate.
        diesel::update(sessions::table.find(id))
            .set((
                sessions::status.eq(status.to_string()),
                sessions::last_activity.eq(last_activity),
                sessions::archived_at.eq(archived_at),
                sessions::updated_at.eq(last_activity),
            ))
            .execute(conn)
            .expect("set timestamps");
        id
    }

    #[test]
    fn archive_pending_selects_only_eligible_via_real_diesel_filter() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(&mut *conn, "archive-eligible");

            // Cutoff is now - ARCHIVE_IDLE_SECS (3600s). Use wide margins so the test
            // is not flaky around the second the query captures `now`.
            let now = chrono::Utc::now().naive_utc();
            let idle = now - chrono::Duration::hours(2);
            let recent = now - chrono::Duration::minutes(30);
            let stale_archived = idle - chrono::Duration::hours(1);
            let fresh_archived = idle + chrono::Duration::minutes(10);
            let cutoff_exact = now - chrono::Duration::seconds(crate::archive::ARCHIVE_IDLE_SECS);

            // Seven cases spanning the predicate.
            let active_never = insert_session(&mut *conn, user.id, "active", idle, None);
            let recent_inactive = insert_session(&mut *conn, user.id, "disconnected", recent, None);
            let never_archived = insert_session(&mut *conn, user.id, "disconnected", idle, None);
            let stale = insert_session(
                &mut *conn,
                user.id,
                "disconnected",
                idle,
                Some(stale_archived),
            );
            let fresh = insert_session(
                &mut *conn,
                user.id,
                "disconnected",
                idle,
                Some(fresh_archived),
            );
            let boundary = insert_session(&mut *conn, user.id, "disconnected", cutoff_exact, None);
            let unknown_status = insert_session(&mut *conn, user.id, "paused", idle, None);

            // Use the SAME shared fn as production — filter drift cannot escape the test.
            let cutoff = now - chrono::Duration::seconds(crate::archive::ARCHIVE_IDLE_SECS);
            let eligible: Vec<Uuid> =
                crate::background::load_archive_eligible(&mut *conn, cutoff, 100)
                    .expect("query eligible")
                    .into_iter()
                    .map(|s| s.id)
                    .filter(|id| {
                        [
                            active_never,
                            recent_inactive,
                            never_archived,
                            stale,
                            fresh,
                            boundary,
                            unknown_status,
                        ]
                        .contains(id)
                    })
                    .collect();

            assert!(!eligible.contains(&active_never), "active never eligible");
            assert!(
                !eligible.contains(&recent_inactive),
                "recent (< cutoff) not eligible"
            );
            assert!(
                eligible.contains(&never_archived),
                "never-archived idle should be eligible"
            );
            assert!(eligible.contains(&stale), "stale should be eligible");
            assert!(!eligible.contains(&fresh), "fresh should not be eligible");
            assert!(
                !eligible.contains(&boundary),
                "==cutoff is exclusive (lt), not eligible"
            );
            assert!(
                eligible.contains(&unknown_status),
                "unknown non-active status follows inactive path"
            );
            assert_eq!(
                eligible.len(),
                3,
                "exactly never+stale+unknown should be selected"
            );
            Ok(())
        });
    }
}

#[cfg(test)]
mod retention_archive_hold_tests {
    use crate::archive::{ArchiveConfig, ArchiveRuntime};
    use crate::handlers::retention::RetentionConfig;
    use crate::schema::{messages, sessions};
    use diesel::prelude::*;
    use uuid::Uuid;

    fn make_session(conn: &mut diesel::PgConnection, user_id: Uuid) -> Uuid {
        let session = crate::test_support::insert_session(conn, user_id, "test-retention");
        let id = session.id;
        // Stamp the non-default columns the old literal set inline.
        diesel::update(sessions::table.find(id))
            .set((
                sessions::status.eq("disconnected"),
                sessions::hostname.eq("h"),
            ))
            .execute(conn)
            .expect("set session status");
        id
    }

    fn insert_old_message(
        conn: &mut diesel::PgConnection,
        session_id: Uuid,
        user_id: Uuid,
        created_at: chrono::NaiveDateTime,
    ) -> Uuid {
        let mid = Uuid::new_v4();
        diesel::insert_into(messages::table)
            .values((
                messages::id.eq(mid),
                messages::session_id.eq(session_id),
                messages::role.eq("user"),
                messages::content.eq("hello"),
                messages::created_at.eq(created_at),
                messages::user_id.eq(user_id),
                messages::agent_type.eq("claude"),
            ))
            .execute(conn)
            .expect("insert message");
        mid
    }

    #[test]
    fn retention_archive_disabled_holds_nothing_and_allows_trim() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(&mut *conn, "retention-disabled");
            let sid = make_session(&mut *conn, user.id);
            let old = chrono::Utc::now().naive_utc() - chrono::Duration::days(40);
            insert_old_message(&mut *conn, sid, user.id, old);

            let config = RetentionConfig::new(100, 30);
            // Archive disabled -> held set empty per `run_retention_cleanup` None branch.
            let held: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
            // Verify the candidate would be trimmed if not held. The global
            // count includes other tests' rows, so check this session's own.
            crate::handlers::retention::run_retention_cleanup(
                &mut *conn,
                vec![],
                config,
                &held,
                None,
            );
            let remaining: i64 = messages::table
                .filter(messages::session_id.eq(sid))
                .count()
                .get_result(&mut *conn)?;
            assert_eq!(remaining, 0, "with no held, old message should be deleted");
            Ok(())
        });
    }

    #[test]
    fn retention_pre_archive_success_allows_trim_via_local_backend() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(&mut *conn, "retention-local-ok");
            let sid = make_session(&mut *conn, user.id);
            let old = chrono::Utc::now().naive_utc() - chrono::Duration::days(40);
            let mid = insert_old_message(&mut *conn, sid, user.id, old);
            let native = chrono::DateTime::from_timestamp_millis(1_700_000_003_200).unwrap();
            diesel::update(messages::table.find(mid))
                .set(messages::source_created_at.eq(Some(native.naive_utc())))
                .execute(conn)?;

            let tmp = tempfile::tempdir().expect("tmp");
            let cfg = ArchiveConfig {
                backend: crate::archive::ArchiveBackendConfig::Local {
                    root: tmp.path().to_path_buf(),
                },
                transcripts: true,
                media: true,
            };
            let runtime = ArchiveRuntime::new(cfg).expect("runtime");

            let config = RetentionConfig::new(100, 30);
            let held = crate::background::archive_retention_candidates(
                &mut *conn,
                &runtime,
                &config,
                &[],
                None,
            )
            .unwrap()
            .held;
            assert!(
                held.is_empty(),
                "successful local archive should not hold trim, got {held:?}"
            );
            let archived = runtime
                .store
                .read_transcript_lines(user.id, sid)
                .unwrap()
                .unwrap();
            assert_eq!(archived[0].source_created_at, Some(native));
            assert_eq!(
                archived[0].created_at.and_utc().timestamp_micros(),
                old.and_utc().timestamp_micros()
            );
            Ok(())
        });
    }

    #[test]
    fn retention_pre_archive_failure_holds_trim() {
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = crate::test_support::insert_user(&mut *conn, "retention-fail");
            let sid = make_session(&mut *conn, user.id);
            let old = chrono::Utc::now().naive_utc() - chrono::Duration::days(40);
            let seeded = insert_old_message(&mut *conn, sid, user.id, old);

            // Unwritable / invalid local path should make archive_one_session fail.
            // When running as root, permission bits are ignored, so use a file as the
            // path — LocalArchiveStore will fail to create a directory there.
            let tmp_file = tempfile::NamedTempFile::new().expect("tmp file");
            let cfg = ArchiveConfig {
                backend: crate::archive::ArchiveBackendConfig::Local {
                    root: tmp_file.path().to_path_buf(),
                },
                transcripts: true,
                media: true,
            };
            let runtime = match ArchiveRuntime::new(cfg) {
                Ok(r) => r,
                Err(e) => panic!("ArchiveRuntime::new failed for file-as-dir: {e}"),
            };

            let config = RetentionConfig::new(100, 30);
            let held = crate::background::archive_retention_candidates(
                &mut *conn,
                &runtime,
                &config,
                &[],
                None,
            )
            .unwrap()
            .held;
            // File-as-dir fails ENOTDIR for any user including root (not a permission check),
            // unlike chmod which root bypasses — so this holds reliably.
            assert!(held.contains(&sid), "failed archive should hold {sid}");
            // The cleanup is global, so its counts include other tests' rows
            // that this transaction can see; judge only this session's own
            // seeded row. The transaction rolls back whatever it deletes.
            crate::handlers::retention::run_retention_cleanup(
                &mut *conn,
                vec![],
                config,
                &held,
                None,
            );
            let remaining: Vec<(Uuid, String)> = messages::table
                .filter(messages::session_id.eq(sid))
                .select((messages::id, messages::content))
                .load(&mut *conn)?;
            assert_eq!(
                remaining,
                [(seeded, "hello".to_string())],
                "held session must not be trimmed"
            );
            Ok(())
        });
    }
}
