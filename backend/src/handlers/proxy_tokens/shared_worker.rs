//! A cluster worker can act only as the proxy for its assigned session.
//! Its opaque bearer is intentionally incompatible with legacy account JWTs.
use super::*;
use crate::schema::{sessions, users};

pub(crate) const WORKER_PREFIX: &str = "ap_worker_";
const SCOPE: &str = "shared_worker";

pub(crate) fn issue_shared_worker_token(
    conn: &mut diesel::PgConnection,
    user: Uuid,
    session: Uuid,
) -> Result<IssuedProxyToken, AppError> {
    let user_email = sessions::table
        .inner_join(users::table)
        .filter(sessions::id.eq(session))
        .filter(sessions::user_id.eq(user))
        .filter(users::disabled.eq(false))
        .select(users::email)
        .first::<String>(conn)
        .optional()?
        .ok_or(AppError::Forbidden)?;
    let token = format!("{WORKER_PREFIX}{}", Uuid::new_v4().simple());
    let expires_at = chrono::Utc::now() + chrono::Duration::hours(24);
    let row_id = diesel::insert_into(proxy_auth_tokens::table)
        .values((
            proxy_auth_tokens::user_id.eq(user),
            proxy_auth_tokens::session_id.eq(session),
            proxy_auth_tokens::name.eq("Shared launcher worker"),
            proxy_auth_tokens::scope.eq(SCOPE),
            proxy_auth_tokens::token_hash.eq(hash_token(&token)),
            proxy_auth_tokens::expires_at.eq(expires_at.naive_utc()),
        ))
        .returning(proxy_auth_tokens::id)
        .get_result(conn)?;
    Ok(IssuedProxyToken {
        row_id,
        token,
        expires_at: Some(expires_at),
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
        .filter(proxy_auth_tokens::token_hash.eq(hash_token(bearer)))
        .filter(proxy_auth_tokens::scope.eq(SCOPE))
        .filter(proxy_auth_tokens::session_id.eq(session))
        .filter(proxy_auth_tokens::expires_at.gt(chrono::Utc::now().naive_utc()))
        .filter(proxy_auth_tokens::revoked.eq(false))
        .filter(users::disabled.eq(false))
        .select(users::id)
        .first::<Uuid>(conn)
        .optional()
        .map_err(|_| AppError::ServiceUnavailable("worker verification unavailable"))?
        .ok_or(AppError::Unauthorized)
}
