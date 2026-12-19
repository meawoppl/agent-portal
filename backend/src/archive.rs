//! Long-term session archive storage (#1258).
//!
//! Completed sessions are archived outside the hot Postgres tables so
//! message/session retention can stay bounded without losing audit or
//! usage history. Backends: local filesystem and S3-compatible object
//! storage (via `object_store`). Reading/analytics happens in a separate
//! viewer tool — this module only writes (and re-reads for the
//! merge-on-rearchive invariant).
//!
//! ## Object layout (schema v1)
//!
//! ```text
//! v1/users/{user_id}/sessions/{session_id}/manifest.json
//! v1/users/{user_id}/sessions/{session_id}/messages.ndjson.zst
//! ```
//!
//! Transcripts are always zstd-compressed — they are text-heavy NDJSON
//! and shrink dramatically; there is deliberately no plaintext option.
//! Manifests stay plain JSON so external tools can list/scan them cheaply.
//!
//! Keys are deterministic (stable ids only, no user-controlled segments),
//! so re-archiving a session overwrites in place — the sweep re-archives
//! whenever `sessions.last_activity` advances past `sessions.archived_at`,
//! making the whole pipeline idempotent.
//!
//! ## Trust model
//!
//! The archive backend is operator-controlled infrastructure: anyone with
//! access to the root path (or, later, the bucket) already holds
//! deployment-level access. Raw message bodies are archived deliberately —
//! the feature exists to make provider-bound content auditable — but
//! transport/auth material (tokens, cookies, secrets) is never part of
//! session content and must never be added to manifests.

// ---------------------------------------------------------------------------
// Format + store layer — moved to the `archive-format` crate (#1288) so the
// standalone archive viewer reads archives without linking the backend.
// Re-exported here so every existing `crate::archive::X` path keeps working.
// ---------------------------------------------------------------------------

pub use archive_format::{
    archive_config_from_env, decode_transcript, manifest_key, media_key, media_meta_key,
    merge_transcript_lines, read_transcript, scan, transcript_key, zstd_decode, zstd_encode,
    ArchiveBackendConfig, ArchiveConfig, ArchiveMemberEntry, ArchiveMessageLine, ArchiveStore,
    ArchiveTokenTotals, ArchiveTranscriptInfo, ArchiveTurnStats, ArchivedMediaMeta,
    LocalArchiveStore, MediaEntry, ObjectArchiveStore, SessionArchiveBundle,
    SessionArchiveManifest, ARCHIVE_SCHEMA_VERSION, TRANSCRIPT_COMPRESSION,
};

/// How often the archival sweep runs.
pub const ARCHIVE_SWEEP_INTERVAL_SECS: u64 = 300;

/// A session must have been idle this long before it's archived, so a
/// briefly-disconnected session isn't archived mid-flap (reconnects are
/// routine; see the #1256 lifecycle work).
pub const ARCHIVE_IDLE_SECS: i64 = 3600;

/// Sessions archived per sweep tick, so one sweep can't monopolize the DB.
pub const ARCHIVE_SWEEP_BATCH: i64 = 25;

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// How long a `/api/history` scan may sit unrefreshed before a read kicks a
/// background rescan. **Not a cache lifetime** — the cache is never evicted,
/// and never expires out from under a request.
///
/// Refresh is normally *event-driven*: `put_session_archive` has exactly one
/// production call site, the archive sweep, so the sweep refreshing the cache
/// after it archives something is the complete story for a single backend
/// process. This interval exists only for the changes that process cannot
/// observe — another instance sharing the archive, or an out-of-band write to
/// the bucket — which would otherwise be invisible until a restart.
///
/// It is deliberately long and read-triggered: an idle deployment does no
/// scanning at all, and an active one pays at most one background scan per
/// interval. Aligned with [`ARCHIVE_SWEEP_INTERVAL_SECS`] because that is the
/// cadence at which the data can actually change.
pub const HISTORY_SCAN_SELF_HEAL: std::time::Duration =
    std::time::Duration::from_secs(ARCHIVE_SWEEP_INTERVAL_SECS);

/// Store plus the settings the archival sweep needs at write time.
pub struct ArchiveRuntime {
    // Ephemeral HMAC key for cleanup coverage; never persist a value-derived
    // bare hash. A restart deliberately treats the inventory as cold.
    pub(crate) cleanup_cache_key: [u8; 32],
    pub(crate) read_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Durable cleanup tombstones are restored from SQL before reuse. Suppress
    /// delayed media write-through tasks so deletion cannot resurrect a blob.
    pub media_db_pool: std::sync::RwLock<Option<crate::db::DbPool>>,
    pub suppressed_media: std::sync::RwLock<std::collections::HashSet<uuid::Uuid>>,
    pub store: ArchiveStore,
    pub config: ArchiveConfig,
    pub stats: ArchiveStats,
    /// `/api/history` scan cache: the flattened manifest rows and when they
    /// were collected. Shared across requests, and never evicted — see
    /// [`HISTORY_SCAN_SELF_HEAL`].
    scan_cache: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<Vec<scan::FlatRow>>)>>,
    /// Set while a background rescan is in flight, so a burst of requests
    /// against an expired cache triggers one scan rather than one per request.
    scan_refreshing: std::sync::atomic::AtomicBool,
    /// Serializes whole-manifest writers: the archive sweep
    /// (`put_session_archive`) and the history backfill both read-modify-write
    /// the same manifest object, and an unserialized backfill could clobber a
    /// concurrently re-archived (newer) manifest with its stale copy. An
    /// in-process lock suffices — this backend process is the only writer.
    /// Held across blocking store IO, so take it only on the blocking pool.
    pub manifest_write_lock: std::sync::Mutex<()>,
}

impl ArchiveRuntime {
    /// Build the runtime, constructing the backing store. Fails fast on
    /// malformed S3 configuration (invalid bucket name, missing region,
    /// no runtime) — but bucket reachability and credential validity are
    /// only proven by the first write; watch `SESSION_ARCHIVE_FAILED`
    /// after enabling.
    pub fn new(config: ArchiveConfig) -> Result<Self, String> {
        Ok(Self {
            cleanup_cache_key: rand::random(),
            read_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
            media_db_pool: std::sync::RwLock::new(None),
            suppressed_media: std::sync::RwLock::new(std::collections::HashSet::new()),
            store: ArchiveStore::from_config(&config)?,
            config,
            stats: ArchiveStats::default(),
            scan_cache: std::sync::Mutex::new(None),
            scan_refreshing: std::sync::atomic::AtomicBool::new(false),
            manifest_write_lock: std::sync::Mutex::new(()),
        })
    }

    /// Return the flattened manifest rows, rescanning if the cache is empty
    /// or older than [`HISTORY_SCAN_SELF_HEAL`]. **Blocking** (the S3 backend
    /// blocks on its captured runtime handle) — call on the blocking pool.
    pub fn scan_rows(&self) -> std::io::Result<std::sync::Arc<Vec<scan::FlatRow>>> {
        // A poisoned lock reads as a cold cache: rescan below instead of
        // panicking the history request.
        let cached = self.scan_cache.lock().ok().and_then(|guard| guard.clone());
        if let Some((at, rows)) = cached {
            if at.elapsed() < HISTORY_SCAN_SELF_HEAL {
                return Ok(rows);
            }
        }
        self.rescan()
    }

    /// Scan and replace the cache **unconditionally**.
    ///
    /// Separate from [`Self::scan_rows`] because that one short-circuits on a
    /// fresh cache, which is the wrong answer for a refresh triggered by an
    /// actual archive write: the sweep runs far more often than
    /// [`HISTORY_SCAN_SELF_HEAL`], so routing the post-archive refresh through
    /// the freshness check made it a no-op in exactly the case it exists for —
    /// newly archived sessions would not appear until the self-heal window
    /// elapsed, defeating the point of publishing the change.
    fn rescan(&self) -> std::io::Result<std::sync::Arc<Vec<scan::FlatRow>>> {
        let rows = std::sync::Arc::new(scan::collect_rows(&self.store, &mut |w| {
            tracing::warn!("history archive scan: {w}");
        })?);
        // A poisoned lock skips the cache update; the fresh rows still return.
        if let Ok(mut guard) = self.scan_cache.lock() {
            *guard = Some((std::time::Instant::now(), rows.clone()));
        }
        Ok(rows)
    }

    /// The rows to answer a `/api/history` request with, **without making the
    /// caller wait for a rescan**.
    ///
    /// `/api/history` used to call [`Self::scan_rows`] directly, so every
    /// request that happened to land on an expired cache paid a full archive
    /// scan — a list plus a GET per manifest on S3 — before a single row could
    /// render. With a short window and a user clicking through pages and
    /// filters, that is a large fraction of requests, and it is why the first
    /// paint took seconds.
    ///
    /// Serve the previous scan immediately and refresh behind the request
    /// instead. Only a genuinely cold cache blocks, which after
    /// [`Self::warm_scan_cache`] means only a request that beats startup.
    pub fn scan_rows_cached(
        self: &std::sync::Arc<Self>,
    ) -> std::io::Result<std::sync::Arc<Vec<scan::FlatRow>>> {
        // A poisoned lock reads as a cold cache: fall through to `scan_rows`
        // instead of panicking the history request.
        let cached = self.scan_cache.lock().ok().and_then(|guard| guard.clone());

        match cached {
            Some((at, rows)) => {
                if at.elapsed() >= HISTORY_SCAN_SELF_HEAL {
                    self.spawn_scan_refresh();
                }
                Ok(rows)
            }
            // Nothing to serve stale: this one has to block.
            None => self.scan_rows(),
        }
    }

    /// Rescan on the blocking pool, at most one at a time.
    fn spawn_scan_refresh(self: &std::sync::Arc<Self>) {
        let _ = self.spawn_scan_refresh_with(Self::rescan);
    }

    fn spawn_scan_refresh_with<F>(
        self: &std::sync::Arc<Self>,
        work: F,
    ) -> Option<tokio::task::JoinHandle<()>>
    where
        F: FnOnce(&Self) -> std::io::Result<std::sync::Arc<Vec<scan::FlatRow>>> + Send + 'static,
    {
        use std::sync::atomic::Ordering;
        if self
            .scan_refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None; // a refresh is already running
        }
        let runtime = self.clone();
        Some(tokio::task::spawn_blocking(move || {
            struct RefreshGuard<'a>(&'a std::sync::atomic::AtomicBool);
            impl Drop for RefreshGuard<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = RefreshGuard(&runtime.scan_refreshing);
            if let Err(e) = work(&runtime) {
                // Keep serving the stale rows; the next request retries.
                tracing::warn!("history archive scan refresh failed: {e}");
            }
        }))
    }

    /// Populate the cache off the request path at startup, so the first user to
    /// open history doesn't pay the cold scan.
    pub fn warm_scan_cache(self: &std::sync::Arc<Self>) {
        self.spawn_scan_refresh();
    }
}

/// Process-lifetime archival counters (#1258 phase 2 observability).
/// Logged by the sweep; a later phase surfaces them on an admin endpoint.
#[derive(Default)]
pub struct ArchiveStats {
    pub archived_total: std::sync::atomic::AtomicU64,
    pub failed_total: std::sync::atomic::AtomicU64,
    pub bytes_written: std::sync::atomic::AtomicU64,
    pub last_error: std::sync::Mutex<Option<String>>,
}

impl ArchiveStats {
    pub fn record_success(&self, bytes: u64) {
        use std::sync::atomic::Ordering;
        self.archived_total.fetch_add(1, Ordering::Relaxed);
        self.bytes_written.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn record_failure(&self, error: &str) {
        use std::sync::atomic::Ordering;
        self.failed_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some(error.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_runtime(root: &Path) -> std::sync::Arc<ArchiveRuntime> {
        std::sync::Arc::new(
            ArchiveRuntime::new(ArchiveConfig {
                backend: ArchiveBackendConfig::Local {
                    root: root.to_path_buf(),
                },
                transcripts: true,
                media: false,
            })
            .expect("local archive runtime"),
        )
    }

    /// The whole point of `scan_rows_cached`: an expired cache must not make
    /// the caller wait. `/api/history` used to call `scan_rows` directly, so a
    /// request landing on an expired cache paid a full archive scan — a list
    /// plus a GET per manifest on S3 — before rendering a single row.
    ///
    /// Asserts the stale rows come back *identically* (same `Arc`), which is
    /// only possible if no rescan happened inline.
    #[tokio::test]
    async fn an_expired_cache_is_served_stale_rather_than_rescanned_inline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = local_runtime(dir.path());

        let first = runtime.scan_rows().expect("cold scan");

        // Force expiry without waiting out the TTL.
        {
            let mut cache = runtime.scan_cache.lock().expect("lock");
            let (_, rows) = cache.take().expect("primed");
            *cache = Some((
                std::time::Instant::now()
                    - HISTORY_SCAN_SELF_HEAL
                    - std::time::Duration::from_secs(1),
                rows,
            ));
        }

        let served = runtime.scan_rows_cached().expect("served");
        assert!(
            std::sync::Arc::ptr_eq(&first, &served),
            "an expired cache must serve the previous scan, not rescan inline"
        );
    }

    #[tokio::test]
    async fn panicking_scan_refresh_releases_the_in_flight_flag() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = local_runtime(dir.path());

        let panicked = runtime
            .spawn_scan_refresh_with(|_| panic!("simulated archive rescan panic"))
            .expect("first refresh should start")
            .await;
        assert!(panicked.expect_err("task should panic").is_panic());
        assert!(
            !runtime.scan_refreshing.load(Ordering::Acquire),
            "RAII guard must clear scan_refreshing when rescan panics"
        );

        // Subsequent refreshes must still be allowed to run and populate the cache.
        runtime
            .spawn_scan_refresh_with(ArchiveRuntime::rescan)
            .expect("refresh after panic must not be permanently wedged")
            .await
            .expect("follow-up rescan should complete");
        assert!(!runtime.scan_refreshing.load(Ordering::Acquire));
        assert!(runtime.scan_cache.lock().expect("lock").is_some());
    }

    /// Archiving is what makes history change, so it must publish the change:
    /// the sweep's refresh is the freshness mechanism, not the self-heal timer.
    #[tokio::test]
    async fn archiving_refreshes_the_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = local_runtime(dir.path());
        runtime.scan_rows().expect("prime");

        let before = runtime
            .scan_cache
            .lock()
            .expect("lock")
            .as_ref()
            .map(|(at, _)| *at)
            .expect("primed");

        runtime.warm_scan_cache();
        // `warm_scan_cache` hands off to the blocking pool; wait for it to land.
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let at = runtime
                .scan_cache
                .lock()
                .expect("lock")
                .as_ref()
                .map(|(at, _)| *at)
                .expect("still primed");
            if at > before {
                return;
            }
        }
        panic!("archiving did not refresh the scan cache");
    }

    /// A cold cache has nothing to serve, so it is the one case that blocks.
    #[tokio::test]
    async fn a_cold_cache_still_populates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = local_runtime(dir.path());
        assert!(runtime.scan_cache.lock().expect("lock").is_none());

        runtime.scan_rows_cached().expect("cold scan");

        assert!(
            runtime.scan_cache.lock().expect("lock").is_some(),
            "a cold call must leave the cache primed for everyone after it"
        );
    }

    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    fn manifest(user_id: Uuid, session_id: Uuid) -> SessionArchiveManifest {
        let t = chrono::NaiveDate::from_ymd_opt(2026, 7, 11)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        SessionArchiveManifest {
            schema_version: ARCHIVE_SCHEMA_VERSION,
            session_id,
            user_id,
            owner_email: "t@t".into(),
            owner_name: None,
            session_name: "s".into(),
            agent_type: "claude".into(),
            status: shared::SessionStatus::Disconnected.as_str().into(),
            working_directory: "/w".into(),
            hostname: "h".into(),
            git_branch: None,
            repo_url: None,
            pr_url: None,
            client_version: None,
            created_at: t,
            last_activity: t,
            archived_at: t,
            message_counts: BTreeMap::from([("user".into(), 2)]),
            user_message_count: None,
            tokens: ArchiveTokenTotals::default(),
            total_cost_usd: 0.5,
            turns: ArchiveTurnStats::default(),
            transcript: None,
            media: None,
            launcher_id: None,
            launcher_version: None,
            forked_from_session_id: None,
            fork_point_turn_id: None,
            scheduled_task_id: None,
            claude_args: Vec::new(),
            archived_by_version: None,
            members: None,
        }
    }

    #[test]
    fn keys_are_deterministic_and_partitioned() {
        let u = Uuid::from_u128(1);
        let s = Uuid::from_u128(2);
        assert_eq!(
            manifest_key(u, s),
            format!("v1/users/{u}/sessions/{s}/manifest.json")
        );
        assert_eq!(
            transcript_key(u, s),
            format!("v1/users/{u}/sessions/{s}/messages.ndjson.zst")
        );
    }

    fn bundle_with_one_line(u: Uuid, s: Uuid) -> (SessionArchiveManifest, SessionArchiveBundle) {
        let line = ArchiveMessageLine {
            source_created_at: None,
            id: Uuid::from_u128(11),
            role: "user".into(),
            created_at: chrono::NaiveDate::from_ymd_opt(2026, 7, 11)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
            agent_type: "claude".into(),
            content: serde_json::json!({"type": "user", "text": "hello"}),
        };
        let ndjson = format!("{}\n", serde_json::to_string(&line).unwrap()).into_bytes();

        let mut m = manifest(u, s);
        m.transcript = Some(ArchiveTranscriptInfo {
            object_key: transcript_key(u, s),
            compression: TRANSCRIPT_COMPRESSION.into(),
            message_count: 1,
            bytes: ndjson.len() as u64,
        });
        let bundle = SessionArchiveBundle {
            manifest: m.clone(),
            transcript_ndjson: Some(ndjson),
        };
        (m, bundle)
    }

    #[test]
    fn local_roundtrip_and_idempotent_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArchiveStore::Local(LocalArchiveStore::new(tmp.path().to_path_buf()));
        let (u, s) = (Uuid::from_u128(7), Uuid::from_u128(9));
        let (m, bundle) = bundle_with_one_line(u, s);

        store.put_session_archive(&bundle).unwrap();
        // Overwrite with the same deterministic keys must succeed.
        store.put_session_archive(&bundle).unwrap();

        let got = store.get_session_manifest(u, s).unwrap().expect("manifest");
        assert_eq!(got, m);

        let lines = read_transcript(tmp.path(), u, s).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].content["text"], "hello");

        // The on-disk transcript must actually be zstd, not plaintext.
        let raw = std::fs::read(tmp.path().join(transcript_key(u, s))).unwrap();
        assert_eq!(&raw[..4], &[0x28, 0xb5, 0x2f, 0xfd], "zstd magic bytes");

        // No temp files left behind (write_atomic names them `.{name}.tmp`).
        let leftovers: Vec<_> = walk(tmp.path())
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(".tmp"))
            })
            .collect();
        assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
    }

    /// The `Object` (S3) backend, exercised via `object_store`'s in-memory
    /// implementation from a plain thread — same block-on-handle path the
    /// blocking sweep uses in production.
    #[test]
    fn object_store_roundtrip_and_missing_reads() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let store = ArchiveStore::Object(ObjectArchiveStore::new(
            std::sync::Arc::new(object_store::memory::InMemory::new()),
            Some("portal-archive".into()),
            rt.handle().clone(),
        ));
        let (u, s) = (Uuid::from_u128(7), Uuid::from_u128(9));

        assert!(store.get_session_manifest(u, s).unwrap().is_none());
        assert!(store.read_transcript_lines(u, s).unwrap().is_none());

        let (m, bundle) = bundle_with_one_line(u, s);
        store.put_session_archive(&bundle).unwrap();
        // Deterministic-key overwrite must succeed (re-archive path).
        store.put_session_archive(&bundle).unwrap();

        let got = store.get_session_manifest(u, s).unwrap().expect("manifest");
        assert_eq!(got, m);

        let lines = store
            .read_transcript_lines(u, s)
            .unwrap()
            .expect("transcript");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].content["text"], "hello");
    }

    /// #1258 phase 2: the merge is a union by message id, ordered by
    /// (created_at, id), with current DB rows winning id collisions — a
    /// re-archive can only grow a transcript, never shrink it.
    #[test]
    fn merge_never_shrinks_and_orders_deterministically() {
        let t0 = chrono::NaiveDate::from_ymd_opt(2026, 7, 11)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let line = |id: u128, secs: u32, text: &str| ArchiveMessageLine {
            source_created_at: None,
            id: Uuid::from_u128(id),
            role: "user".into(),
            created_at: t0 + chrono::Duration::seconds(secs as i64),
            agent_type: "claude".into(),
            content: serde_json::json!({ "text": text }),
        };

        // Archive holds 1,2 (retention later trimmed them from the DB);
        // DB holds 2 (fresher serialization) and 3 (new).
        let existing = vec![line(1, 0, "one"), line(2, 10, "two-old")];
        let current = vec![line(2, 10, "two-new"), line(3, 20, "three")];

        let merged = merge_transcript_lines(existing, current);
        let texts: Vec<&str> = merged
            .iter()
            .map(|l| l.content["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, vec!["one", "two-new", "three"]);

        // Idempotent: merging the result with itself changes nothing.
        let again = merge_transcript_lines(
            merged.iter().map(clone_line).collect(),
            merged.iter().map(clone_line).collect(),
        );
        assert_eq!(again.len(), merged.len());
    }

    fn clone_line(l: &ArchiveMessageLine) -> ArchiveMessageLine {
        ArchiveMessageLine {
            source_created_at: l.source_created_at,
            id: l.id,
            role: l.role.clone(),
            created_at: l.created_at,
            agent_type: l.agent_type.clone(),
            content: l.content.clone(),
        }
    }

    #[test]
    fn missing_manifest_reads_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArchiveStore::Local(LocalArchiveStore::new(tmp.path().to_path_buf()));
        assert!(store
            .get_session_manifest(Uuid::from_u128(1), Uuid::from_u128(2))
            .unwrap()
            .is_none());
    }

    #[test]
    fn config_parses_and_fails_fast() {
        // NOTE: env-var tests mutate process state; keep them in ONE test
        // so parallel test threads can't race each other.
        let clear = || {
            for k in [
                "PORTAL_SESSION_ARCHIVE_BACKEND",
                "PORTAL_SESSION_ARCHIVE_LOCAL_ROOT",
                "PORTAL_SESSION_ARCHIVE_COMPRESS",
                "PORTAL_SESSION_ARCHIVE_TRANSCRIPTS",
                "PORTAL_SESSION_ARCHIVE_MEDIA",
                "PORTAL_SESSION_ARCHIVE_S3_BUCKET",
                "PORTAL_SESSION_ARCHIVE_S3_PREFIX",
            ] {
                std::env::remove_var(k);
            }
        };

        clear();
        assert!(archive_config_from_env().unwrap().is_none(), "default off");

        std::env::set_var("PORTAL_SESSION_ARCHIVE_BACKEND", "local");
        assert!(
            archive_config_from_env().is_err(),
            "local without root must fail fast"
        );

        std::env::set_var("PORTAL_SESSION_ARCHIVE_LOCAL_ROOT", "/tmp/a");
        let cfg = archive_config_from_env().unwrap().expect("enabled");
        assert!(
            matches!(cfg.backend, ArchiveBackendConfig::Local { .. }),
            "local backend"
        );
        assert!(cfg.transcripts, "transcripts default on when enabled");
        assert!(cfg.media, "media write-through defaults on when enabled");

        // The media knob must be a strict bool, not silently coerced.
        std::env::set_var("PORTAL_SESSION_ARCHIVE_MEDIA", "false");
        assert!(
            !archive_config_from_env().unwrap().unwrap().media,
            "media=false disables write-through"
        );
        std::env::set_var("PORTAL_SESSION_ARCHIVE_MEDIA", "bogus");
        assert!(
            archive_config_from_env().is_err(),
            "non-bool media knob fails fast"
        );
        std::env::remove_var("PORTAL_SESSION_ARCHIVE_MEDIA");

        // The removed compression knob must be rejected, not ignored.
        std::env::set_var("PORTAL_SESSION_ARCHIVE_COMPRESS", "none");
        assert!(
            archive_config_from_env().is_err(),
            "removed COMPRESS knob fails fast"
        );
        std::env::remove_var("PORTAL_SESSION_ARCHIVE_COMPRESS");

        std::env::set_var("PORTAL_SESSION_ARCHIVE_BACKEND", "s3");
        assert!(
            archive_config_from_env().is_err(),
            "s3 without bucket must fail fast"
        );

        std::env::set_var("PORTAL_SESSION_ARCHIVE_S3_BUCKET", "my-bucket");
        std::env::set_var("PORTAL_SESSION_ARCHIVE_S3_PREFIX", "/portal/archive/");
        let cfg = archive_config_from_env().unwrap().expect("enabled");
        match cfg.backend {
            ArchiveBackendConfig::S3 { bucket, prefix } => {
                assert_eq!(bucket, "my-bucket");
                assert_eq!(prefix.as_deref(), Some("portal/archive"), "slashes trimmed");
            }
            other => panic!("expected S3 backend, got {other:?}"),
        }

        std::env::set_var("PORTAL_SESSION_ARCHIVE_BACKEND", "bogus");
        assert!(archive_config_from_env().is_err());
        clear();
    }

    fn media_meta(media_id: Uuid) -> ArchivedMediaMeta {
        ArchivedMediaMeta {
            media_id,
            kind: "image".into(),
            content_type: "image/png".into(),
            filename: Some("plot.png".into()),
            bytes: 5,
            uploaded_at: chrono::NaiveDate::from_ymd_opt(2026, 7, 11)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
        }
    }

    #[test]
    fn media_roundtrip_local_and_object() {
        // Local backend.
        let tmp = tempfile::tempdir().unwrap();
        let local = ArchiveStore::Local(LocalArchiveStore::new(tmp.path().to_path_buf()));
        // Object (S3) backend via the in-memory store.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let object = ArchiveStore::Object(ObjectArchiveStore::new(
            std::sync::Arc::new(object_store::memory::InMemory::new()),
            Some("portal-archive".into()),
            rt.handle().clone(),
        ));

        for store in [&local, &object] {
            let (u, s, m) = (Uuid::from_u128(7), Uuid::from_u128(9), Uuid::from_u128(42));
            // Missing reads before any write.
            assert!(store.get_media_meta(u, s, m).unwrap().is_none());
            assert!(store.get_media_bytes(u, s, m).unwrap().is_none());

            let meta = media_meta(m);
            store.put_media(u, s, &meta, b"hello").unwrap();
            // Idempotent overwrite with deterministic key.
            store.put_media(u, s, &meta, b"hello").unwrap();

            assert_eq!(store.get_media_bytes(u, s, m).unwrap().unwrap(), b"hello");
            assert_eq!(store.get_media_meta(u, s, m).unwrap().unwrap(), meta);
        }
    }

    #[test]
    fn manifest_media_section_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArchiveStore::Local(LocalArchiveStore::new(tmp.path().to_path_buf()));
        let (u, s) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let m = Uuid::from_u128(3);
        let mut manifest = manifest(u, s);
        manifest.media = Some(vec![MediaEntry {
            media_id: m,
            kind: "video".into(),
            content_type: "video/mp4".into(),
            bytes: 123,
            object_key: media_key(u, s, m),
            uploaded_at: manifest.created_at,
        }]);
        let bundle = SessionArchiveBundle {
            manifest: manifest.clone(),
            transcript_ndjson: None,
        };
        store.put_session_archive(&bundle).unwrap();
        let got = store.get_session_manifest(u, s).unwrap().expect("manifest");
        assert_eq!(got, manifest);
        assert_eq!(got.media.unwrap().len(), 1);
    }

    #[test]
    fn old_manifest_without_media_field_parses() {
        // A manifest serialized before the `media` field existed must still
        // deserialize (additive optional field → defaults to None), and a
        // media-less manifest must not emit the key (byte-compat).
        let u = Uuid::from_u128(1);
        let s = Uuid::from_u128(2);
        let m = manifest(u, s);
        let json = serde_json::to_string(&m).unwrap();
        assert!(
            !json.contains("\"media\""),
            "media-less manifest must omit the key: {json}"
        );

        // Hand-build a manifest JSON object with the `media` key entirely
        // absent (simulating an old writer) and confirm it round-trips.
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.as_object_mut().unwrap().remove("media").is_none());
        let parsed: SessionArchiveManifest = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.media, None);
    }

    #[test]
    fn manifest_provenance_fields_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ArchiveStore::Local(LocalArchiveStore::new(tmp.path().to_path_buf()));
        let (u, s) = (Uuid::from_u128(4), Uuid::from_u128(5));
        let mut manifest = manifest(u, s);
        manifest.launcher_id = Some(Uuid::from_u128(6));
        manifest.launcher_version = Some("2.13.42".into());
        manifest.scheduled_task_id = Some(Uuid::from_u128(7));
        manifest.claude_args = vec!["--model".into(), "opus".into()];
        manifest.archived_by_version = Some("2.13.99".into());
        let bundle = SessionArchiveBundle {
            manifest: manifest.clone(),
            transcript_ndjson: None,
        };
        store.put_session_archive(&bundle).unwrap();
        let got = store.get_session_manifest(u, s).unwrap().expect("manifest");
        assert_eq!(got, manifest);
    }

    #[test]
    fn old_manifest_without_provenance_fields_parses() {
        // A manifest written before the provenance fields existed must still
        // deserialize (each is additive/optional → empty default), and a
        // manifest with none of them set must omit every key (byte-compat).
        let u = Uuid::from_u128(1);
        let s = Uuid::from_u128(2);
        let m = manifest(u, s);
        let json = serde_json::to_string(&m).unwrap();
        for key in [
            "launcher_id",
            "launcher_version",
            "scheduled_task_id",
            "claude_args",
            "archived_by_version",
        ] {
            assert!(
                !json.contains(&format!("\"{key}\"")),
                "provenance-less manifest must omit `{key}`: {json}"
            );
        }

        // Simulate an old writer: strip the keys entirely and confirm the
        // manifest still round-trips to empty defaults.
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let obj = value.as_object_mut().unwrap();
        for key in [
            "launcher_id",
            "launcher_version",
            "scheduled_task_id",
            "claude_args",
            "archived_by_version",
        ] {
            assert!(obj.remove(key).is_none());
        }
        let parsed: SessionArchiveManifest = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.launcher_id, None);
        assert_eq!(parsed.launcher_version, None);
        assert_eq!(parsed.scheduled_task_id, None);
        assert!(parsed.claude_args.is_empty());
        assert_eq!(parsed.archived_by_version, None);
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p);
                }
            }
        }
        out
    }
}
