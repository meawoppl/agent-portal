use super::*;

const LAUNCHER_TOKEN_TTL_DAYS: u32 = 30;
const TOKEN_REFRESH_GRACE_MINUTES: i64 = 10;
const TOKEN_REFRESH_MINT_COOLDOWN_HOURS: i64 = 1;

pub(super) struct PendingTokenRefresh {
    pub(super) old_token_id: Uuid,
    pub(super) auth_token: String,
}

pub(super) fn launcher_token_needs_refresh(
    created_at: chrono::NaiveDateTime,
    expires_at: Option<chrono::NaiveDateTime>,
    now: chrono::NaiveDateTime,
) -> bool {
    let Some(expires_at) = expires_at else {
        return true;
    };

    let lifetime_secs = expires_at.signed_duration_since(created_at).num_seconds();
    if lifetime_secs <= 0 {
        return true;
    }

    let age_secs = now.signed_duration_since(created_at).num_seconds().max(0);
    age_secs >= lifetime_secs / 2
}

pub(super) fn token_grace_expires_at(now: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    now + chrono::Duration::minutes(TOKEN_REFRESH_GRACE_MINUTES)
}

pub(super) fn recent_refresh_cutoff(now: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    now - chrono::Duration::hours(TOKEN_REFRESH_MINT_COOLDOWN_HOURS)
}

pub(super) fn maybe_issue_launcher_token_refresh(
    app_state: &AppState,
    conn: &mut diesel::PgConnection,
    verified: &VerifiedProxyToken,
) -> Option<PendingTokenRefresh> {
    let now = chrono::Utc::now().naive_utc();
    if !launcher_token_needs_refresh(verified.token.created_at, verified.token.expires_at, now) {
        return None;
    }

    match launcher_recently_minted_same_name_token(conn, verified, now) {
        Ok(true) => {
            info!(
                "Skipping launcher token refresh for user {} token {}: same-name token minted within {}h",
                verified.user_id,
                verified.token.id,
                TOKEN_REFRESH_MINT_COOLDOWN_HOURS
            );
            return None;
        }
        Ok(false) => {}
        Err(e) => {
            warn!(
                "Could not check launcher token refresh cooldown for user {} token {}: {}",
                verified.user_id, verified.token.id, e
            );
            return None;
        }
    }

    match issue_proxy_token(
        conn,
        app_state.jwt_secret.as_bytes(),
        verified.user_id,
        TokenPersist::Create {
            name: &verified.token.name,
        },
        Some(LAUNCHER_TOKEN_TTL_DAYS),
    ) {
        Ok(issued) => {
            info!(
                "Issued refreshed launcher token row {} for user {} (old row {})",
                issued.row_id, verified.user_id, verified.token.id
            );
            Some(PendingTokenRefresh {
                old_token_id: verified.token.id,
                auth_token: issued.token,
            })
        }
        Err(e) => {
            warn!(
                "Launcher token refresh skipped for user {} token {}: {:?}",
                verified.user_id, verified.token.id, e
            );
            None
        }
    }
}

fn launcher_recently_minted_same_name_token(
    conn: &mut diesel::PgConnection,
    verified: &VerifiedProxyToken,
    now: chrono::NaiveDateTime,
) -> Result<bool, diesel::result::Error> {
    let cutoff = recent_refresh_cutoff(now);
    proxy_auth_tokens::table
        .filter(proxy_auth_tokens::user_id.eq(verified.user_id))
        .filter(proxy_auth_tokens::name.eq(&verified.token.name))
        .filter(proxy_auth_tokens::revoked.eq(false))
        .filter(proxy_auth_tokens::id.ne(verified.token.id))
        .filter(proxy_auth_tokens::created_at.ge(cutoff))
        .select(proxy_auth_tokens::id)
        .first::<Uuid>(conn)
        .optional()
        .map(|row| row.is_some())
}

/// Outcome of the synchronous half of launcher registration; the async half
/// sends the matching `LauncherRegisterAck`.
enum LauncherAuth {
    Verified(Uuid, Option<PendingTokenRefresh>),
    /// A session or launch token tried to register a launcher.
    SessionCredential,
    /// The DB failed while checking the token; retryable.
    Unavailable,
    /// Dev mode accepts any token as the dev user, if one exists.
    DevFallback(Option<Uuid>),
    Rejected,
    /// No pooled connection; retryable.
    DatabaseError,
}

pub(super) fn grace_old_launcher_token(app_state: &AppState, token_id: Uuid) {
    let Ok(mut conn) = app_state.db_pool.get() else {
        warn!(
            "Could not grace old launcher token {}: database pool unavailable",
            token_id
        );
        return;
    };
    let expires_at = token_grace_expires_at(chrono::Utc::now().naive_utc());
    match diesel::update(
        proxy_auth_tokens::table
            .filter(proxy_auth_tokens::id.eq(token_id))
            .filter(proxy_auth_tokens::revoked.eq(false)),
    )
    .set(proxy_auth_tokens::expires_at.eq(Some(expires_at)))
    .execute(&mut conn)
    {
        Ok(0) => warn!(
            "Launcher token refresh ack referenced unknown/revoked token {}",
            token_id
        ),
        Ok(_) => info!(
            "Old launcher token {} now expires after {} minute grace",
            token_id, TOKEN_REFRESH_GRACE_MINUTES
        ),
        Err(e) => warn!("Failed to grace old launcher token {}: {}", token_id, e),
    }
}
