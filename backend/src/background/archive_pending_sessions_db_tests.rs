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
        let eligible: Vec<Uuid> = crate::background::load_archive_eligible(&mut *conn, cutoff, 100)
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
