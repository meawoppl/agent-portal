//! A cluster worker can act only as the proxy for its assigned session.
//! Its opaque bearer is intentionally incompatible with legacy account JWTs.
use super::*;
use crate::schema::{sessions, shared_host_sessions as workers, users};

pub(crate) const WORKER_PREFIX: &str = "ap_worker_";
const SCOPE: &str = "shared_worker";

pub(crate) fn issue_shared_worker_token(
    conn: &mut diesel::PgConnection,
    user: Uuid,
    session: Uuid,
    candidate: &str,
) -> Result<IssuedProxyToken, AppError> {
    let valid = candidate
        .strip_prefix(WORKER_PREFIX)
        .and_then(|raw| Uuid::parse_str(raw).ok().map(|id| (id, raw)))
        .is_some_and(|(id, raw)| id.get_version_num() == 4 && id.simple().to_string() == raw);
    if !valid {
        return Err(AppError::BadRequest("Invalid worker credential format"));
    }
    let user_email = sessions::table
        .inner_join(users::table)
        .filter(sessions::id.eq(session))
        .filter(sessions::user_id.eq(user))
        .filter(users::disabled.eq(false))
        .select(users::email)
        .first::<String>(conn)
        .optional()?
        .ok_or(AppError::Forbidden)?;
    let token = candidate.to_owned();
    let row_id = diesel::insert_into(proxy_auth_tokens::table)
        .values((
            proxy_auth_tokens::user_id.eq(user),
            proxy_auth_tokens::session_id.eq(session),
            proxy_auth_tokens::name.eq("Shared launcher worker"),
            proxy_auth_tokens::scope.eq(SCOPE),
            proxy_auth_tokens::token_hash.eq(hash_token(&token)),
            proxy_auth_tokens::expires_at.eq(None::<chrono::NaiveDateTime>),
        ))
        .on_conflict(proxy_auth_tokens::token_hash)
        .do_nothing()
        .returning(proxy_auth_tokens::id)
        .get_result(conn)
        .optional()?
        .ok_or(AppError::Conflict(
            "This worker credential is already bound to another generation",
        ))?;
    Ok(IssuedProxyToken {
        row_id,
        token,
        expires_at: None,
        user_email,
    })
}

/// Caller supplies its real operation target, never a session asserted by the bearer.
pub(crate) fn verify_worker(
    conn: &mut diesel::PgConnection,
    bearer: &str,
    session: Uuid,
) -> Result<Uuid, AppError> {
    if !bearer.starts_with(WORKER_PREFIX) {
        return Err(AppError::Unauthorized);
    }
    proxy_auth_tokens::table
        .inner_join(users::table)
        .filter(diesel::dsl::exists(
            workers::table
                .filter(workers::session_id.eq(session))
                .filter(workers::desired_running.eq(true))
                .filter(workers::token_id.eq(proxy_auth_tokens::id.nullable())),
        ))
        .filter(proxy_auth_tokens::token_hash.eq(hash_token(bearer)))
        .filter(proxy_auth_tokens::scope.eq(SCOPE))
        .filter(proxy_auth_tokens::session_id.eq(session))
        .filter(
            proxy_auth_tokens::expires_at
                .is_null()
                .or(proxy_auth_tokens::expires_at.gt(chrono::Utc::now().naive_utc())),
        )
        .filter(proxy_auth_tokens::revoked.eq(false))
        .filter(users::disabled.eq(false))
        .select(users::id)
        .first::<Uuid>(conn)
        .optional()
        .map_err(|_| AppError::ServiceUnavailable("worker verification unavailable"))?
        .ok_or(AppError::Unauthorized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

    #[test]
    fn worker_is_bound_to_one_session_and_never_authenticates_as_an_account() {
        let Some(pool) = shared_pool() else {
            return;
        };
        let state = test_app_state(pool.clone());
        let mut conn = pool.get().unwrap();
        let owner = insert_user(&mut conn, "cluster-worker");
        let other = insert_user(&mut conn, "cluster-tenant");
        let worker = insert_session(&mut conn, owner.id, "running");
        let sibling = insert_session(&mut conn, owner.id, "private");
        let candidate = format!("{WORKER_PREFIX}{}", Uuid::new_v4().simple());
        assert!(issue_shared_worker_token(&mut conn, owner.id, worker.id, "invalid").is_err());
        assert!(issue_shared_worker_token(&mut conn, other.id, worker.id, &candidate).is_err());
        let issued = issue_shared_worker_token(&mut conn, owner.id, worker.id, &candidate).unwrap();
        assert!(issued.expires_at.is_none());
        // A minted credential is useless until dispatch commits it as the
        // active credential for this generation.
        assert!(verify_worker(&mut conn, &issued.token, worker.id).is_err());
        let host = Uuid::new_v4();
        diesel::sql_query("INSERT INTO shared_hosts(id,name,owner_user_id,max_sessions) VALUES ($1,'Worker fixture',$2,2)")
            .bind::<diesel::sql_types::Uuid,_>(host).bind::<diesel::sql_types::Uuid,_>(owner.id).execute(&mut conn).unwrap();
        diesel::insert_into(workers::table)
            .values((
                workers::session_id.eq(worker.id),
                workers::host_id.eq(host),
                workers::token_id.eq(issued.row_id),
            ))
            .execute(&mut conn)
            .unwrap();
        assert_eq!(
            verify_worker(&mut conn, &issued.token, worker.id).unwrap(),
            owner.id
        );
        assert!(verify_worker(&mut conn, &issued.token, sibling.id).is_err());
        assert!(verify_and_get_user_with_token(&state, &mut conn, &issued.token).is_err());
        diesel::update(proxy_auth_tokens::table.find(issued.row_id))
            .set(proxy_auth_tokens::revoked.eq(true))
            .execute(&mut conn)
            .unwrap();
        assert!(verify_worker(&mut conn, &issued.token, worker.id).is_err());
    }
}
