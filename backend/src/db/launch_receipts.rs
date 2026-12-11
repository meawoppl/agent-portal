//! Durable scheduler launch receipts. The launcher can resend the original
//! request and its result as long as its daemon epoch has not changed.

use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::{launcher_daemon_epochs as epochs, launcher_launch_receipts as receipts};

#[derive(Clone, Copy)]
pub(crate) struct LauncherEpoch {
    pub user: Uuid,
    pub launcher: Uuid,
    pub epoch: Uuid,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Receipt {
    Pending,
    Spawned(Uuid),
    Failed,
    Rejected,
}

pub(crate) fn expire_previous_epoch(
    conn: &mut PgConnection,
    owner: LauncherEpoch,
) -> QueryResult<usize> {
    conn.transaction(|conn| {
        diesel::insert_into(epochs::table)
            .values((
                epochs::user_id.eq(owner.user),
                epochs::launcher_id.eq(owner.launcher),
                epochs::epoch.eq(owner.epoch),
            ))
            .on_conflict((epochs::user_id, epochs::launcher_id))
            .do_update()
            .set(epochs::epoch.eq(owner.epoch))
            .execute(conn)?;
        diesel::update(
            receipts::table
                .filter(receipts::user_id.eq(owner.user))
                .filter(receipts::launcher_id.eq(owner.launcher))
                .filter(receipts::daemon_epoch.ne(owner.epoch))
                .filter(receipts::finished_at.is_null()),
        )
        .set((
            receipts::succeeded.eq(false),
            receipts::finished_at.eq(diesel::dsl::now),
        ))
        .execute(conn)
    })
}

fn lock_current_epoch(conn: &mut PgConnection, owner: LauncherEpoch) -> QueryResult<bool> {
    Ok(epochs::table
        .find((owner.user, owner.launcher))
        .select(epochs::epoch)
        .for_update()
        .first::<Uuid>(conn)
        .optional()?
        == Some(owner.epoch))
}

pub(crate) fn accept(
    conn: &mut PgConnection,
    owner: LauncherEpoch,
    id: Uuid,
    hash: &[u8],
) -> QueryResult<Receipt> {
    conn.transaction(|conn| {
        if !lock_current_epoch(conn, owner)? {
            return Ok(Receipt::Rejected);
        }
        diesel::insert_into(receipts::table)
            .values((
                receipts::id.eq(id),
                receipts::user_id.eq(owner.user),
                receipts::launcher_id.eq(owner.launcher),
                receipts::daemon_epoch.eq(owner.epoch),
                receipts::request_hash.eq(hash),
            ))
            .on_conflict_do_nothing()
            .execute(conn)?;

        state(conn, owner, id, Some(hash))
    })
}

fn state(
    conn: &mut PgConnection,
    owner: LauncherEpoch,
    id: Uuid,
    hash: Option<&[u8]>,
) -> QueryResult<Receipt> {
    let result = receipts::table
        .find(id)
        .filter(receipts::user_id.eq(owner.user))
        .filter(receipts::launcher_id.eq(owner.launcher))
        .select((
            receipts::daemon_epoch,
            receipts::request_hash,
            receipts::succeeded,
            receipts::session_id,
        ))
        .first::<(Uuid, Vec<u8>, Option<bool>, Option<Uuid>)>(conn)
        .optional()?;
    Ok(match result {
        Some((_, stored, _, _)) if hash.is_some_and(|hash| hash != stored) => Receipt::Rejected,
        Some((_, _, Some(true), Some(session))) => Receipt::Spawned(session),
        Some((_, _, Some(false), _)) => Receipt::Failed,
        Some((epoch, _, None, _)) if epoch == owner.epoch => Receipt::Pending,
        _ => Receipt::Rejected,
    })
}

pub(crate) fn finish(
    conn: &mut PgConnection,
    owner: LauncherEpoch,
    id: Uuid,
    spawned_session: Option<Uuid>,
) -> QueryResult<Receipt> {
    conn.transaction(|conn| {
        if !lock_current_epoch(conn, owner)? {
            return Ok(Receipt::Rejected);
        }
        diesel::update(
            receipts::table
                .find(id)
                .filter(receipts::user_id.eq(owner.user))
                .filter(receipts::launcher_id.eq(owner.launcher))
                .filter(receipts::daemon_epoch.eq(owner.epoch))
                .filter(receipts::finished_at.is_null()),
        )
        .set((
            receipts::succeeded.eq(spawned_session.is_some()),
            receipts::session_id.eq(spawned_session),
            receipts::finished_at.eq(diesel::dsl::now),
        ))
        .execute(conn)?;
        state(conn, owner, id, None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{insert_user, shared_pool};

    #[test]
    fn accepted_launch_is_stable_across_replay_and_daemon_replacement() {
        let Some(pool) = shared_pool() else { return };
        let mut conn = pool.get().unwrap();
        conn.test_transaction::<_, diesel::result::Error, _>(|conn| {
            let user = insert_user(conn, "durable-launch");
            let owner = LauncherEpoch {
                user: user.id,
                launcher: Uuid::new_v4(),
                epoch: Uuid::new_v4(),
            };
            assert_eq!(expire_previous_epoch(conn, owner)?, 0);
            let request = Uuid::new_v4();
            assert_eq!(accept(conn, owner, request, b"original")?, Receipt::Pending);
            assert_eq!(accept(conn, owner, request, b"changed")?, Receipt::Rejected);
            assert_eq!(accept(conn, owner, request, b"original")?, Receipt::Pending);
            let spawned = Uuid::new_v4();
            assert_eq!(
                finish(conn, owner, request, Some(spawned))?,
                Receipt::Spawned(spawned)
            );
            assert_eq!(
                finish(conn, owner, request, None)?,
                Receipt::Spawned(spawned)
            );
            assert_eq!(
                accept(conn, owner, request, b"original")?,
                Receipt::Spawned(spawned)
            );

            let interrupted = Uuid::new_v4();
            assert_eq!(
                accept(conn, owner, interrupted, b"original")?,
                Receipt::Pending
            );
            let replacement = LauncherEpoch {
                epoch: Uuid::new_v4(),
                ..owner
            };
            assert_eq!(expire_previous_epoch(conn, replacement)?, 1);
            assert_eq!(
                accept(conn, replacement, interrupted, b"original")?,
                Receipt::Failed
            );
            assert_eq!(
                finish(conn, owner, interrupted, Some(spawned))?,
                Receipt::Rejected
            );
            assert_eq!(
                accept(conn, replacement, request, b"original")?,
                Receipt::Spawned(spawned)
            );
            Ok(())
        });
    }
}
