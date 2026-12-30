//! Stable, operationally-alertable log markers.
//!
//! Some failures are deliberately **logged-and-continued** rather than
//! propagated: dropping a durable message or crashing a background sweep would
//! be worse than the failure itself. To stay observable, each such site emits a
//! **stable SCREAMING_SNAKE marker** as the first token of its log line so
//! operators can alert on the substring (e.g. a Loki/CloudWatch match).
//!
//! This module is the **single source of truth** for those markers. Rules:
//!
//! - Every alertable marker is a `pub const &str` here whose **value equals its
//!   name**. Emit sites reference the const (never a bare string literal) so a
//!   rename is a compile-time, repo-wide change — and so the value stays
//!   byte-identical to whatever existing alerts already match on.
//! - Each const carries a doc comment covering (a) **what emits it and when**,
//!   (b) what a **recurring burst vs a one-off** indicates, and (c) the
//!   **operator action**.
//! - Adding a new logged-and-continue failure on a durable-loss path? Add a
//!   const here (with the doc treatment) *and* a row to the marker table in
//!   `AGENTS.md` ("Operational log markers"). The `markers` unit test enforces
//!   uniqueness and naming.

/// Audit observations or retention could not persist. Recurring failures mean
/// DB/schema trouble; restore storage and inspect the resulting coverage gap.
pub const AUDIT_PERSIST_FAILED: &str = "AUDIT_PERSIST_FAILED";

/// Redaction before input/output persistence or fanout could not use current
/// rules. A burst indicates stale rules or unavailable key provider; restore
/// key-provider health and verify refresh. Content is rejected/held, not leaked.
pub const SECRET_REDACTION_FAILED: &str = "SECRET_REDACTION_FAILED";

/// Browser socket redaction reached its database deadline. Check database
/// health and pool pressure. The waiting frame was never sent or dispatched.
pub const REDACTION_DB_POOL_BUSY: &str = "REDACTION_DB_POOL_BUSY";

/// Proposal expiry worker could not remove staged ciphertext. Recurring failures
/// mean database trouble; restore DB access and verify overdue proposals clear.
pub const SECRET_PROPOSAL_EXPIRY_FAILED: &str = "SECRET_PROPOSAL_EXPIRY_FAILED";

/// Cleanup worker failed before saving its receipt. Bursts indicate database,
/// archive or worker failure; inspect job status and storage/key reachability.
pub const SECRET_EXPUNGE_FAILED: &str = "SECRET_EXPUNGE_FAILED";

/// Redaction refresh failed on startup or after a rule change. A burst means
/// Encryption or database access is unhealthy; restore access and check generation
/// refresh. Protected content is held while a current snapshot is unavailable.
pub const SECRETS_REDACTION_REFRESH_FAILED: &str = "SECRETS_REDACTION_REFRESH_FAILED";

/// Claude result accounting failed. The output transaction rolls back and
/// the proxy retries the result on reconnect after database recovery.
pub const COST_ACCOUNTING_PERSIST_FAILED: &str = "COST_ACCOUNTING_PERSIST_FAILED";

/// A turn metric and its optional native Codex cost could not commit. Bursts
/// indicate database/schema failures; inspect DB health and retained billing
/// evidence before reconciliation. Reports are best effort, not a durable outbox.
pub const TURN_METRICS_PERSIST_FAILED: &str = "TURN_METRICS_PERSIST_FAILED";
/// A definitely-unsent input could not be removed from the durable queue.
/// Repeated failures indicate DB/schema trouble; the rejected prompt can replay
/// on reconnect. Restore DB health and remove the identified session/sequence
/// before retrying the user's prompt. A single failure can be transient.
pub const INPUT_REJECTION_PERSIST_FAILED: &str = "INPUT_REJECTION_PERSIST_FAILED";

/// Emitted when a browser/agent input could **not be persisted** to the
/// `pending_inputs` table — either the INSERT failed or no DB connection was
/// available to attempt it. The message may still reach a live proxy, but the
/// durable copy that replays on proxy reconnect is missing, so an input sent
/// while the proxy is bouncing can be silently lost.
///
/// - **Recurring burst right after a deploy:** almost always schema drift — a
///   migration recorded in `__diesel_schema_migrations` but not physically
///   applied (see AGENTS.md "Migration hygiene"). Every INSERT fails until the
///   column is reconciled.
/// - **One-off:** a transient DB blip (pool exhaustion, failover). Self-heals.
/// - **Action:** on a burst, diff the live schema against the latest migration
///   (`\d pending_inputs`) and apply any missing column with
///   `ALTER TABLE … ADD COLUMN IF NOT EXISTS …`; the migrations table already
///   records it, so restarts stay consistent.
pub const PENDING_INPUT_PERSIST_FAILED: &str = "PENDING_INPUT_PERSIST_FAILED";

/// Emitted when bumping a session's monotonic `input_seq` fails; the enqueue
/// falls back to sequence `1`. A wrong/duplicate sequence number can corrupt
/// replay ordering on the affected session, so this shares the durable-input
/// blast radius with [`PENDING_INPUT_PERSIST_FAILED`].
///
/// - **Recurring:** same schema-drift / DB-degradation signals as
///   `PENDING_INPUT_PERSIST_FAILED`, scoped to the `sessions` table's
///   `input_seq` column; ordering for those sessions is unreliable until fixed.
/// - **One-off:** a transient DB blip on a single enqueue. Tolerable.
/// - **Action:** same as `PENDING_INPUT_PERSIST_FAILED` — reconcile schema
///   drift; otherwise investigate DB health.
pub const INPUT_SEQ_BUMP_FAILED: &str = "INPUT_SEQ_BUMP_FAILED";

/// Emitted by the push dispatcher (`push/dispatcher.rs`) for every real
/// delivery-path failure it swallows: resolving the recipient, loading
/// subscriptions, delivering to an endpoint, or recording delivery state. A
/// missed push is intentionally never fatal to the request that triggered it.
///
/// - **Recurring burst:** a systemic push fault — VAPID/APNs/FCM
///   misconfiguration or credential expiry, or a DB problem resolving
///   recipients. Users stop receiving notifications while it persists.
/// - **One-off:** a single dead/rotated endpoint or a transient network error;
///   dead endpoints are auto-disabled and expected in small numbers.
/// - **Action:** on a burst, verify push credentials
///   (`PORTAL_VAPID_*`, `PORTAL_APNS_*`, `PORTAL_FCM_*`) and DB health; a low
///   trickle needs no action.
pub const PUSH_DISPATCH_FAILED: &str = "PUSH_DISPATCH_FAILED";

/// Emitted when archiving a single eligible session fails during the archive
/// sweep (`background.rs`). Archive-first is the retention invariant, so a
/// failure here also **holds** that session's retention trim (see
/// [`RETENTION_TRIM_HELD`]) — the hot DB keeps its data rather than losing the
/// unarchived delta.
///
/// - **Recurring burst:** the archive backend is unhealthy — bad
///   `PORTAL_SESSION_ARCHIVE_*` config, S3 credential/permission failure, or a
///   full/unwritable local root. Retention is blocked for those sessions and
///   the hot DB grows until it recovers.
/// - **One-off:** a transient backend hiccup on a single session; retried next
///   sweep.
/// - **Action:** on a burst, check archive-backend reachability and
///   credentials/permissions and the `PORTAL_SESSION_ARCHIVE_*` settings.
pub const SESSION_ARCHIVE_FAILED: &str = "SESSION_ARCHIVE_FAILED";

/// Emitted when the whole archive sweep task returns an error before it can
/// process sessions (e.g. it could not get a DB connection). Distinct from
/// [`SESSION_ARCHIVE_FAILED`], which is per-session; this means the sweep as a
/// whole did no useful work this cycle.
///
/// - **Recurring:** a persistent problem reaching the DB or the archive
///   subsystem; no sessions are being archived, so retention is globally held.
/// - **One-off:** a transient DB-pool checkout failure for one cycle; the next
///   scheduled sweep retries.
/// - **Action:** on a burst, check DB-pool health and the archive backend; the
///   sweep is idempotent and self-recovers once the dependency is healthy.
pub const ARCHIVE_SWEEP_FAILED: &str = "ARCHIVE_SWEEP_FAILED";

/// Emitted when the retention cleanup cycle **holds** one or more sessions'
/// trims because their pre-trim archive did not succeed this cycle (archive-first
/// invariant). Held sessions are excluded from both delete paths and retried
/// next cycle, so no unarchived data is lost — but their hot-DB rows keep
/// growing until the archive recovers.
///
/// - **Recurring/growing count:** an archive outage is silently blocking
///   retention; expect this alongside [`SESSION_ARCHIVE_FAILED`] /
///   [`ARCHIVE_SWEEP_FAILED`], and watch hot-DB size.
/// - **One-off / small count:** a session or two briefly behind the archive;
///   clears on its own next cycle.
/// - **Action:** treat a sustained/rising count as an archive-backend incident —
///   restore the backend; retention drains automatically once archiving
///   succeeds. (An empty held set when archiving is disabled is normal.)
pub const RETENTION_TRIM_HELD: &str = "RETENTION_TRIM_HELD";

/// Emitted when writing an `agent-portal show` media blob through to the
/// session archive fails (`handlers/media_archive.rs`). Write-through is
/// best-effort and deliberately never fails the upload itself — the blob is
/// still stored in the live (TTL/size-bounded) served store and shown now — so
/// the only durable consequence is that this blob will read as "media expired"
/// once the served copy is evicted and the session is backed up.
///
/// - **Recurring burst:** the archive backend is unhealthy (bad
///   `PORTAL_SESSION_ARCHIVE_*` config, S3 creds/permissions, full/unwritable
///   local root) — the same fault class as [`SESSION_ARCHIVE_FAILED`], seen
///   here first because write-through runs at upload time, well ahead of the
///   sweep. Media uploaded during the outage won't survive in backups.
/// - **One-off:** a transient backend hiccup on a single upload.
/// - **Action:** on a burst, check archive-backend reachability, credentials/
///   permissions, and the `PORTAL_SESSION_ARCHIVE_*` settings (same triage as
///   `SESSION_ARCHIVE_FAILED`).
pub const MEDIA_ARCHIVE_FAILED: &str = "MEDIA_ARCHIVE_FAILED";

/// Emitted when a session is **auto-paused after crash-looping** — it failed to
/// launch `LAUNCH_CRASHLOOP_GIVEUP` times in a row, so reconcile gives up
/// relaunching it (sets `paused = true`) instead of retrying forever. The most
/// common cause is invalid/expired agent credentials on the launcher host (a
/// `401 Invalid authentication credentials` from the `claude` binary), which
/// makes every launch fail in seconds.
///
/// - **Recurring / many distinct sessions:** a host-wide credential or config
///   problem (expired Claude login, wrong env) — every session on that launcher
///   will park.
/// - **One-off:** a single mis-provisioned session; it stays paused until a
///   human fixes the cause and resumes it.
/// - **Action:** fix the credentials/config on the launcher host, then resume
///   the paused session(s). Until then, auto-pause is the desired outcome — it
///   is what stops the log/DB flood.
pub const SESSION_LAUNCH_CRASHLOOP_PAUSED: &str = "SESSION_LAUNCH_CRASHLOOP_PAUSED";

/// Reconciliation could not decode a restored session's durable launch recipe.
/// The session is held rather than launched with empty context. Repeated lines
/// indicate incompatible deployed code or damaged metadata; a single line may
/// occur during a rolling rollback. Inspect `sessions.history_restore` and run
/// a compatible backend. Preserve the recipe and source archive when repairing.
pub const HISTORY_RESTORE_INVALID: &str = "HISTORY_RESTORE_INVALID";

/// A withdrawn permission prompt could not be removed from replay storage.
/// A burst indicates DB/pool failure; a one-off may be transient. Check DB
/// health and remove the named stale pending request if it is replayed.
pub const PERMISSION_CANCEL_PERSIST_FAILED: &str = "PERMISSION_CANCEL_PERSIST_FAILED";

/// The broker could not save a checkpoint and withheld the prompt.
pub const PERMISSION_REQUEST_PERSIST_FAILED: &str = "PERMISSION_REQUEST_PERSIST_FAILED";

/// Child lifecycle persistence/sweep failure. Repeated events mean database
/// failure or schema drift; inspect migration state and database health. The
/// periodic sweep retries automatically; do not manually delete request rows.
pub const SPAWN_LIFECYCLE_FAILED: &str = "SPAWN_LIFECYCLE_FAILED";

/// A session stopped running (a failed launch, or its proxy disconnected),
/// but its members could not be looked up to tell their dashboards
/// (`handlers/websocket/member_status.rs`). Nobody is told beyond the owner's
/// own launch result: the fan-out fails closed rather than broadcast wider.
///
/// - **Recurring:** DB/pool failure or schema drift on `session_members`;
///   members' session lists show stale "running" status until they refresh.
/// - **One-off:** a transient DB blip; only that change is missed.
/// - **Action:** check DB health and the `session_members` schema.
pub const MEMBER_STATUS_FANOUT_FAILED: &str = "MEMBER_STATUS_FANOUT_FAILED";

/// A plugin command the user approved ran on its launcher
/// (`handlers/plugins.rs`), but its card could not be written to the session
/// transcript. The run is not repeated: the result still goes back to the
/// user, flagged as unrecorded, so the transcript is missing that provenance.
///
/// - **Recurring:** DB/pool failure or schema drift on `messages`.
/// - **One-off:** a transient DB blip; only that run's card is missing.
/// - **Action:** check DB health and the `messages` schema; the log line names
///   the session, plugin command and line that ran.
pub const PLUGIN_COMMAND_RECORD_FAILED: &str = "PLUGIN_COMMAND_RECORD_FAILED";

/// The backend's live heap reached the heap-profile threshold and the watchdog
/// (`heap_profile.rs`) tried to write a profile to `PORTAL_HEAP_PROFILE_DIR`; the
/// line says whether it was written. A burst at rising sizes is a memory spike
/// in progress. Collect the profiles and read them with `go tool pprof -top`.
pub const HEAP_PROFILE_CAPTURED: &str = "HEAP_PROFILE_CAPTURED";

/// A shared-host deletion could not finish after worker teardown. It remains
/// queued for the controller's next reconcile. Check database and archive health.
pub const SHARED_HOST_DELETE_FAILED: &str = "SHARED_HOST_DELETE_FAILED";

/// The session list revision query or worker failed. Clients fall back to
/// timed REST refresh until the next successful invalidation sweep.
pub const SESSION_LIST_WATCH_FAILED: &str = "SESSION_LIST_WATCH_FAILED";

/// The attention watcher could not read connected users' attention rows.
/// Browsers keep their last pushed snapshot, so unread and approval badges go
/// stale until a sweep succeeds. A burst means DB trouble; check DB health and
/// the attention query. Owed reconnect snapshots are retried on the next sweep.
pub const SESSION_ATTENTION_WATCH_FAILED: &str = "SESSION_ATTENTION_WATCH_FAILED";

/// A committed assistant reply contained a scheduled outcome whose receipt could not be written.
/// Restore DB access and inspect the run transcript for the reported outcome.
pub const SCHEDULED_REPORT_PERSIST_FAILED: &str = "SCHEDULED_REPORT_PERSIST_FAILED";

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry of every stable marker. New markers MUST be added here so
    /// the tests below can enforce uniqueness, naming, and that each is wired to
    /// a real emit site.
    const ALL_MARKERS: &[&str] = &[
        AUDIT_PERSIST_FAILED,
        SECRET_REDACTION_FAILED,
        REDACTION_DB_POOL_BUSY,
        SECRET_EXPUNGE_FAILED,
        SECRET_PROPOSAL_EXPIRY_FAILED,
        SECRETS_REDACTION_REFRESH_FAILED,
        COST_ACCOUNTING_PERSIST_FAILED,
        TURN_METRICS_PERSIST_FAILED,
        INPUT_REJECTION_PERSIST_FAILED,
        SPAWN_LIFECYCLE_FAILED,
        PENDING_INPUT_PERSIST_FAILED,
        INPUT_SEQ_BUMP_FAILED,
        PUSH_DISPATCH_FAILED,
        SESSION_ARCHIVE_FAILED,
        ARCHIVE_SWEEP_FAILED,
        RETENTION_TRIM_HELD,
        MEDIA_ARCHIVE_FAILED,
        SESSION_LAUNCH_CRASHLOOP_PAUSED,
        HISTORY_RESTORE_INVALID,
        PERMISSION_CANCEL_PERSIST_FAILED,
        PERMISSION_REQUEST_PERSIST_FAILED,
        PLUGIN_COMMAND_RECORD_FAILED,
        MEMBER_STATUS_FANOUT_FAILED,
        SHARED_HOST_DELETE_FAILED,
        SESSION_LIST_WATCH_FAILED,
        SESSION_ATTENTION_WATCH_FAILED,
        SCHEDULED_REPORT_PERSIST_FAILED,
        HEAP_PROFILE_CAPTURED,
    ];

    #[test]
    fn every_marker_constant_is_registered() {
        let declared: std::collections::BTreeSet<_> = include_str!("markers.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("pub const "))
            .filter_map(|declaration| declaration.split_once(':').map(|(name, _)| name.trim()))
            .collect();
        let registered: std::collections::BTreeSet<_> = ALL_MARKERS.iter().copied().collect();
        assert_eq!(
            declared, registered,
            "Every public marker must be named exactly as its value and included in the registry"
        );
    }

    #[test]
    fn markers_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for m in ALL_MARKERS {
            assert!(seen.insert(*m), "duplicate marker value: {m}");
        }
    }

    #[test]
    fn markers_are_screaming_snake() {
        for m in ALL_MARKERS {
            assert!(!m.is_empty(), "empty marker");
            assert!(
                m.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
                "marker not SCREAMING_SNAKE: {m}"
            );
            assert!(
                m.starts_with(|c: char| c.is_ascii_uppercase()),
                "marker must start with an uppercase letter: {m}"
            );
            assert!(!m.contains("__"), "marker has doubled underscore: {m}");
            assert!(
                !m.starts_with('_') && !m.ends_with('_'),
                "marker has leading/trailing underscore: {m}"
            );
        }
    }

    /// Guards against a marker defined but never wired to an emit site: every
    /// const's value must appear somewhere in a known emit-site source other
    /// than its own definition in this module. Uses `include_str!` on sibling
    /// files so no build hacks are required.
    #[test]
    fn every_marker_is_referenced_by_an_emit_site() {
        let sources: &[&str] = &[
            include_str!("audit.rs"),
            include_str!("background.rs"),
            include_str!("background/archive.rs"),
            include_str!("background/liveness.rs"),
            include_str!("background/retention.rs"),
            include_str!("background/session_attention.rs"),
            include_str!("background/session_lists.rs"),
            include_str!("heap_profile.rs"),
            include_str!("lib.rs"),
            include_str!("secrets/mod.rs"),
            include_str!("secrets/redaction.rs"),
            include_str!("secrets/expunge.rs"),
            include_str!("handlers/websocket/message_handlers.rs"),
            include_str!("handlers/websocket/turn_metrics.rs"),
            include_str!("handlers/websocket/proxy_socket.rs"),
            include_str!("handlers/websocket/web_client_socket.rs"),
            include_str!("handlers/websocket/permissions.rs"),
            include_str!("push/dispatcher.rs"),
            include_str!("handlers/websocket/session_manager/input_queue.rs"),
            include_str!("handlers/media_archive.rs"),
            include_str!("handlers/shared_host_deletion.rs"),
            include_str!("handlers/shared_dispatch.rs"),
            include_str!("handlers/websocket/launcher_socket.rs"),
            include_str!("handlers/websocket/launcher_socket/backoff.rs"),
            include_str!("handlers/websocket/launcher_socket/messages.rs"),
            include_str!("handlers/websocket/launcher_socket/reconcile.rs"),
            include_str!("handlers/plugins.rs"),
            include_str!("handlers/secrets/deposits.rs"),
            include_str!("handlers/websocket/member_status.rs"),
        ];
        for m in ALL_MARKERS {
            let referenced = sources.iter().any(|s| s.contains(m));
            assert!(
                referenced,
                "marker {m} is not referenced by any known emit-site source; \
                 wire it up or remove it"
            );
        }
    }
}
