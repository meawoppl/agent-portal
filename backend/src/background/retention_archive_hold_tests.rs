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
        crate::handlers::retention::run_retention_cleanup(&mut *conn, vec![], config, &held, None);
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
        crate::handlers::retention::run_retention_cleanup(&mut *conn, vec![], config, &held, None);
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
