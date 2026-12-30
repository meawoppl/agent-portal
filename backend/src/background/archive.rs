//! Long-term session archiving sweeps and pre-retention archive capture.

use std::sync::Arc;

use crate::db::DbPool;
use crate::handlers;
use crate::markers::{ARCHIVE_SWEEP_FAILED, SESSION_ARCHIVE_FAILED};
use crate::models;
use crate::schema;
use crate::AppState;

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
pub(super) struct RetentionArchives {
    pub(super) held: std::collections::HashSet<uuid::Uuid>,
    pub(super) count_candidates: Vec<uuid::Uuid>,
    pub(super) age_candidates: Vec<uuid::Uuid>,
    pub(super) next_age_cursor: Option<handlers::retention::AgeCursor>,
}

pub(super) fn archive_retention_candidates(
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
