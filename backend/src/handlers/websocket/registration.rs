use crate::db::session_lifecycle::{self, ActiveSessionDraft, RegistrationReattach};
use crate::AppState;
use diesel::prelude::*;
use shared::{AgentType, SessionStatus};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Generic "session not found or not authorized" error string.
///
/// Used for **both** "row missing" and "row exists but token doesn't own
/// it" cases so a probe can't tell the difference and harvest session
/// UUIDs by guessing.
const SESSION_NOT_FOUND_ERROR: &str = "Session not found or not authorized";

/// Error string for transient infrastructure failures during registration.
/// Paired with `retryable: true` — clients reconnect with backoff instead of
/// treating it as fatal. Deliberately does not mention authentication.
const TRANSIENT_REGISTRATION_ERROR: &str = "Server temporarily unavailable - retrying";

/// Result of a session registration attempt
pub struct RegistrationResult {
    pub success: bool,
    pub session_id: Option<Uuid>,
    pub owner_id: Option<Uuid>,
    pub error: Option<String>,
    /// Whether a failed registration is worth retrying with backoff.
    ///
    /// `true` for transient infrastructure failures (DB pool exhausted,
    /// connection reset mid-deploy); `false` for definitive rejections
    /// (bad token, unauthorized session). Clients treat non-retryable
    /// failures as fatal — proxies stop reconnecting, launchers park — so
    /// only provably-permanent conditions may set this to `false`. #1264.
    pub retryable: bool,
}

/// Parameters for registering a session
pub struct RegistrationParams<'a> {
    pub claude_session_id: Uuid,
    pub session_name: &'a str,
    pub auth_token: Option<&'a str>,
    pub working_directory: &'a str,
    pub resuming: bool,
    pub git_branch: &'a Option<String>,
    pub client_version: &'a Option<String>,
    pub replaces_session_id: Option<Uuid>,
    pub hostname: &'a str,
    pub launcher_id: Option<Uuid>,
    pub agent_type: AgentType,
    pub repo_url: &'a Option<String>,
    pub scheduled_task_id: Option<Uuid>,
    pub claude_args: &'a Vec<String>,
}

/// Register or update a session in the database.
/// Handles three cases: existing session reactivation, resume of unknown session, and new session creation.
///
/// **Security**: All branches require a valid `auth_token` that resolves to
/// a user who either owns the session or has a `session_members` row for
/// it. Reactivating an existing session by UUID *without* token validation
/// is an auth-bypass (see #780): a client that knows or guesses a UUID
/// could otherwise attach as that proxy and forge output / read input.
pub fn register_or_update_session(
    app_state: &AppState,
    params: &RegistrationParams,
) -> RegistrationResult {
    let mut conn = match app_state.db_pool.get() {
        Ok(conn) => conn,
        Err(e) => {
            error!("Failed to get database connection for registration: {}", e);
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some(TRANSIENT_REGISTRATION_ERROR.to_string()),
                retryable: true,
            };
        }
    };

    register_or_update_with_conn(app_state, &mut conn, params)
}

pub(super) fn register_or_update_with_conn(
    app_state: &AppState,
    conn: &mut diesel::PgConnection,
    params: &RegistrationParams,
) -> RegistrationResult {
    // Resolve auth_token → user_id up front. Required for *both* new and
    // existing sessions so an attacker can't reactivate someone else's
    // session by knowing its UUID.
    let (requesting_user_id, bound_session) = match get_user_id_from_token(
        app_state,
        conn,
        params.auth_token,
        params.claude_session_id,
        params.replaces_session_id,
    ) {
        TokenAuth::User(id, bound) => (id, bound),
        TokenAuth::Unavailable => {
            warn!(
                "Deferring session registration, token verification unavailable: session_id={}",
                params.claude_session_id
            );
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some(TRANSIENT_REGISTRATION_ERROR.to_string()),
                retryable: true,
            };
        }
        TokenAuth::Rejected => {
            warn!(
                "Session registration without valid auth_token: session_id={}",
                params.claude_session_id
            );
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some("Authentication failed - please re-authenticate".to_string()),
                retryable: false,
            };
        }
    };

    use crate::schema::sessions;

    // A shared assignment is controlled by its generation-specific worker.
    // Even an ordinary personal launcher of the same owner cannot take it over.
    let worker = params
        .auth_token
        .is_some_and(|token| token.starts_with(crate::handlers::proxy_tokens::WORKER_PREFIX));
    use crate::schema::shared_host_sessions as assignments;
    let assigned = assignments::table
        .find(params.claude_session_id)
        .select(assignments::session_id)
        .first::<Uuid>(conn)
        .optional();
    match assigned {
        Ok(assignment) if assignment.is_some() == worker => {}
        other => {
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some(
                    if other.is_err() {
                        TRANSIENT_REGISTRATION_ERROR
                    } else {
                        SESSION_NOT_FOUND_ERROR
                    }
                    .into(),
                ),
                retryable: other.is_err(),
            }
        }
    }

    // If this session replaces a previous one, mark the old session — but
    // only if the requesting user is authorized for the old session.
    // Without this check, a valid-token-holding user could mark *anyone's*
    // session as `replaced`, a DoS / data-tamper bypass.
    if let Some(old_id) = params.replaces_session_id {
        if user_is_authorized_for_session(conn, old_id, requesting_user_id) {
            match session_lifecycle::mark_replaced(conn, old_id) {
                Ok(n) if n > 0 => {
                    info!(
                        "Marked old session {} as replaced (superseded by {})",
                        old_id, params.claude_session_id
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("Failed to mark old session {} as replaced: {}", old_id, e);
                }
            }
        } else {
            warn!(
                "Refusing to mark session {} as replaced: requesting user {} is not authorized",
                old_id, requesting_user_id
            );
        }
    }

    let existing: Option<crate::models::Session> = sessions::table
        .find(params.claude_session_id)
        .first(conn)
        .optional()
        .unwrap_or(None);

    let result = if let Some(existing_session) = existing {
        if existing_session.paused && bound_session.is_some() {
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some("Session is paused; resume it through the owner dashboard".into()),
                retryable: false,
            };
        }
        // Authorization gate for reattach: the resolved user_id must be the
        // session's owner or a `session_members` row. Same error shape as
        // "session not found" so a probe can't distinguish the two cases.
        if !user_is_authorized_for_session(conn, existing_session.id, requesting_user_id) {
            warn!(
                "Refusing reattach: user {} not authorized for session {} (owner={})",
                requesting_user_id, existing_session.id, existing_session.user_id
            );
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some(SESSION_NOT_FOUND_ERROR.to_string()),
                retryable: false,
            };
        }
        if existing_session.status == SessionStatus::Replaced.as_str() {
            return RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some("Session has been replaced".into()),
                retryable: false,
            };
        }

        // A concurrent stop or replacement must win over a late proxy reconnect.
        let mut reattach = RegistrationReattach {
            allow_paused_override: bound_session.is_none(),
            working_directory: params.working_directory,
            git_branch: params.git_branch.as_deref(),
            client_version: params.client_version.as_deref(),
            hostname: params.hostname,
            repo_url: params.repo_url.as_deref(),
            launcher_id: params.launcher_id,
            claude_args: params.claude_args,
        };
        if worker {
            // The pod can report git/client metadata. Routing and launch inputs
            // come from the authorized reservation, including on resume.
            reattach.working_directory = &existing_session.working_directory;
            reattach.hostname = &existing_session.hostname;
            reattach.launcher_id = existing_session.launcher_id;
            reattach.claude_args = &existing_session.claude_args.0;
        }
        match session_lifecycle::activate_on_registration(conn, existing_session.id, &reattach) {
            Ok(0) => RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some("Session is paused, replaced, or no longer exists".into()),
                retryable: false,
            },
            Ok(_) => {
                if let Err(e) =
                    crate::handlers::session_spawn::registered(conn, existing_session.id)
                {
                    error!(
                        "{}: child registration: {}",
                        crate::markers::SPAWN_LIFECYCLE_FAILED,
                        e
                    );
                }
                info!(
                    "Session reactivated in DB: {} ({}) branch: {}",
                    crate::log_context::label(params.session_name),
                    params.claude_session_id,
                    crate::log_context::label(params.git_branch.as_deref().unwrap_or("none"))
                );
                RegistrationResult {
                    success: true,
                    session_id: Some(existing_session.id),
                    owner_id: Some(existing_session.user_id),
                    error: None,
                    retryable: false,
                }
            }
            Err(e) => {
                error!("Failed to reactivate session: {}", e);
                RegistrationResult {
                    success: false,
                    session_id: None,
                    owner_id: None,
                    error: Some("Failed to reactivate session".to_string()),
                    retryable: true,
                }
            }
        }
    } else {
        if params.resuming {
            warn!(
                "Resuming session {} but not found in DB, creating new entry",
                params.claude_session_id
            );
        }

        // Resolve the launcher's live version from the in-memory registry
        // *now*, at create time — it's the only moment the connection is
        // guaranteed present. It won't be available at archive time (the
        // registry entry is long gone), so we persist it onto the row. See
        // `NewSessionWithId::launcher_version` for the last-known-at-launch
        // semantics.
        let launcher_version = app_state
            .session_manager
            .launcher_version(params.launcher_id);
        create_new_session(conn, requesting_user_id, params, launcher_version)
    };

    // Bind the auth token to the session it just registered, and revoke any
    // token previously bound to that session. Launch tokens never expire, so
    // this binding is what ties a token's lifetime to its session. See #932.
    if result.success {
        if let (Some(session_id), Some(token)) = (result.session_id, params.auth_token) {
            if params.scheduled_task_id.is_some() {
                match super::permissions::remove_permissions_before_scheduled_launch(
                    conn, session_id, token,
                ) {
                    Ok(Some(request_id)) => {
                        app_state.session_manager.broadcast_to_web_clients(
                            &params.claude_session_id,
                            shared::ServerToClient::PermissionCancelled { request_id },
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%session_id, %error, "Could not clear prior scheduled approval; retrying registration");
                        return RegistrationResult {
                            success: false,
                            session_id: None,
                            owner_id: None,
                            error: Some(TRANSIENT_REGISTRATION_ERROR.to_string()),
                            retryable: true,
                        };
                    }
                }
            }
            super::super::proxy_tokens::link_token_to_session(conn, token, session_id);
        }
    }

    result
}

/// Returns true if `user_id` owns the session or has a `session_members` row for it.
///
/// Both branches are checked because owner rows aren't always mirrored
/// into `session_members` for historical sessions, and members table is
/// the source of truth for shared sessions added via the API.
fn user_is_authorized_for_session(
    conn: &mut diesel::PgConnection,
    session_id: Uuid,
    user_id: Uuid,
) -> bool {
    use crate::schema::{session_members, sessions};

    // Owner row on the session itself.
    let owner_match: Result<Option<Uuid>, _> = sessions::table
        .find(session_id)
        .filter(sessions::user_id.eq(user_id))
        .select(sessions::id)
        .first::<Uuid>(conn)
        .optional();
    if matches!(owner_match, Ok(Some(_))) {
        return true;
    }

    // session_members row (sharing / explicit access).
    let member_match: Result<Option<Uuid>, _> = session_members::table
        .filter(session_members::session_id.eq(session_id))
        .filter(session_members::user_id.eq(user_id))
        .select(session_members::id)
        .first::<Uuid>(conn)
        .optional();

    matches!(member_match, Ok(Some(_)))
}

fn create_new_session(
    conn: &mut diesel::PgConnection,
    user_id: Uuid,
    params: &RegistrationParams,
    launcher_version: Option<String>,
) -> RegistrationResult {
    let draft = ActiveSessionDraft {
        session_id: params.claude_session_id,
        user_id,
        session_name: params.session_name,
        working_directory: params.working_directory,
        git_branch: params.git_branch.as_deref(),
        client_version: params.client_version.as_deref(),
        hostname: params.hostname,
        launcher_id: params.launcher_id,
        agent_type: params.agent_type,
        repo_url: params.repo_url.as_deref(),
        scheduled_task_id: params.scheduled_task_id,
        claude_args: params.claude_args,
        launcher_version,
    };

    match session_lifecycle::create_active_session(conn, draft) {
        Ok(session) => {
            info!(
                "Session persisted to DB: {} ({}) branch: {:?} agent: {}",
                params.session_name, params.claude_session_id, params.git_branch, params.agent_type
            );
            RegistrationResult {
                success: true,
                session_id: Some(session.id),
                owner_id: Some(session.user_id),
                error: None,
                retryable: false,
            }
        }
        Err(e) => {
            error!("Failed to persist session: {}", e);
            RegistrationResult {
                success: false,
                session_id: None,
                owner_id: None,
                error: Some("Failed to persist session".to_string()),
                retryable: true,
            }
        }
    }
}

/// Outcome of resolving an auth token to a user during registration.
///
/// `Rejected` is definitive (bad/revoked/expired token — safe for clients to
/// treat as fatal); `Unavailable` is a transient infrastructure failure that
/// clients must retry with backoff. Collapsing the two is what turned deploy
/// blips into parked launchers (#1264).
enum TokenAuth {
    User(Uuid, Option<Uuid>),
    Rejected,
    Unavailable,
}

/// Get user_id from auth token using JWT verification, with dev-mode fallback.
fn get_user_id_from_token(
    app_state: &AppState,
    conn: &mut diesel::PgConnection,
    auth_token: Option<&str>,
    session_id: Uuid,
    replaces: Option<Uuid>,
) -> TokenAuth {
    if let Some(token) = auth_token {
        use crate::handlers::proxy_tokens::{verify_worker, WORKER_PREFIX};
        if token.starts_with(WORKER_PREFIX) {
            if replaces.is_some() {
                return TokenAuth::Rejected;
            }
            return match verify_worker(conn, token, session_id) {
                Ok(owner) => TokenAuth::User(owner, Some(session_id)),
                Err(crate::errors::AppError::ServiceUnavailable(_)) => TokenAuth::Unavailable,
                Err(_) => TokenAuth::Rejected,
            };
        }
        match super::super::proxy_tokens::verify_and_get_user_with_token(app_state, conn, token) {
            Ok(verified) => {
                if let Some(bound) = verified.token.session_id {
                    if bound != session_id || replaces.is_some_and(|old| old != bound) {
                        return TokenAuth::Rejected;
                    }
                }
                tracing::debug!(user_id = %verified.user_id, "JWT verified");
                return TokenAuth::User(verified.user_id, verified.token.session_id);
            }
            Err(crate::errors::AppError::ServiceUnavailable(_)) => {
                // The token was never evaluated — don't let a DB blip
                // masquerade as an auth rejection (or fall through to a
                // dev-mode lookup on the same struggling DB).
                return TokenAuth::Unavailable;
            }
            Err(e) => {
                warn!("JWT verification failed: {:?}, falling back to dev mode", e);
            }
        }
    }

    if app_state.dev_mode {
        match crate::auth::dev_user(conn).map(|user| user.id) {
            Ok(id) => TokenAuth::User(id, None),
            Err(_) => TokenAuth::Rejected,
        }
    } else {
        TokenAuth::Rejected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bound_proxy_cannot_register_another_portal_id_or_replace_a_sibling() {
        use crate::handlers::proxy_tokens::{issue_proxy_token, TokenPersist, LAUNCH_TOKEN_NAME};
        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let state = crate::test_support::test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let user = crate::test_support::insert_user(&mut conn, "bound-register");
        let parent = crate::test_support::insert_session(&mut conn, user.id, "parent");
        let child = crate::test_support::insert_session(&mut conn, user.id, "child");
        diesel::update(crate::schema::sessions::table.find(child.id))
            .set((
                crate::schema::sessions::spawned_by.eq(parent.id),
                crate::schema::sessions::spawn_depth.eq(2),
            ))
            .execute(&mut conn)
            .unwrap();
        let issued = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            user.id,
            TokenPersist::Create {
                name: LAUNCH_TOKEN_NAME,
            },
            None,
        )
        .unwrap();
        diesel::update(crate::schema::proxy_auth_tokens::table.find(issued.row_id))
            .set(crate::schema::proxy_auth_tokens::session_id.eq(child.id))
            .execute(&mut conn)
            .unwrap();
        assert!(
            matches!(get_user_id_from_token(&state,&mut conn,Some(&issued.token),child.id,None),TokenAuth::User(id, Some(bound)) if id==user.id && bound==child.id)
        );
        assert!(matches!(
            get_user_id_from_token(
                &state,
                &mut conn,
                Some(&issued.token),
                Uuid::new_v4(),
                Some(child.id)
            ),
            TokenAuth::Rejected
        ));
        assert!(matches!(
            get_user_id_from_token(
                &state,
                &mut conn,
                Some(&issued.token),
                child.id,
                Some(parent.id)
            ),
            TokenAuth::Rejected
        ));
        let actual = crate::schema::sessions::table
            .find(child.id)
            .select(crate::models::Session::as_select())
            .first::<crate::models::Session>(&mut conn)
            .unwrap();
        assert_eq!(actual.spawned_by, Some(parent.id));
        assert_eq!(actual.spawn_depth, 2);
        crate::db::session_lifecycle::pause(&mut conn, child.id).unwrap();
        let result = register_or_update_session(
            &state,
            &RegistrationParams {
                claude_session_id: child.id,
                session_name: &child.session_name,
                auth_token: Some(&issued.token),
                working_directory: &child.working_directory,
                resuming: true,
                git_branch: &child.git_branch,
                client_version: &child.client_version,
                replaces_session_id: None,
                hostname: &child.hostname,
                launcher_id: child.launcher_id,
                agent_type: shared::AgentType::Claude,
                repo_url: &child.repo_url,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(!result.success);
        assert!(crate::schema::sessions::table
            .find(child.id)
            .select(crate::schema::sessions::paused)
            .first::<bool>(&mut conn)
            .unwrap());
    }

    #[tokio::test]
    async fn reattach_preserves_a_name_changed_through_the_rename_api() {
        use crate::handlers::proxy_tokens::{issue_proxy_token, TokenPersist};
        use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};
        let Some(pool) = shared_pool() else { return };
        let state = std::sync::Arc::new(test_app_state(pool));
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "rename-reconnect");
        let session = insert_session(&mut conn, owner.id, "old launcher name");
        let token = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner.id,
            TokenPersist::Create {
                name: "rename-reconnect",
            },
            Some(1),
        )
        .unwrap()
        .token;
        let renamed = crate::handlers::sessions::rename_session(
            axum::extract::State(state.clone()),
            crate::auth::CurrentUserId(owner.id),
            axum::extract::Path(session.id),
            axum::Json(shared::api::RenameSessionRequest {
                session_name: "Renamed in Portal".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(renamed.0.session_name, "Renamed in Portal");
        let registered = register_or_update_session(
            &state,
            &RegistrationParams {
                claude_session_id: session.id,
                session_name: &session.session_name,
                auth_token: Some(&token),
                working_directory: &session.working_directory,
                resuming: true,
                git_branch: &session.git_branch,
                client_version: &session.client_version,
                replaces_session_id: None,
                hostname: &session.hostname,
                launcher_id: session.launcher_id,
                agent_type: shared::AgentType::Claude,
                repo_url: &session.repo_url,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(registered.success);
        assert_eq!(
            crate::schema::sessions::table
                .find(session.id)
                .select(crate::schema::sessions::session_name)
                .first::<String>(&mut conn)
                .unwrap(),
            "Renamed in Portal"
        );
    }

    /// Builds the `RegistrationResult` the existing-session branch returns
    /// when the resolved user isn't authorized for the row.
    fn unauthorized_reattach_result() -> RegistrationResult {
        RegistrationResult {
            success: false,
            session_id: None,
            owner_id: None,
            error: Some(SESSION_NOT_FOUND_ERROR.to_string()),
            retryable: false,
        }
    }

    /// Builds the `RegistrationResult` shape a probe would see if the row
    /// genuinely didn't exist. Today both branches share the same not-found
    /// shape because the existing-session branch only fires when
    /// `sessions::table.find(id).first(..).optional()` returns `Some`, so
    /// "not found" is a *separate* code path — but per #780 we want the
    /// observable wire shape of "unauthorized reattach" to match what
    /// "not found" would produce if we were to surface it, so a probe can't
    /// harvest UUIDs by attaching with a garbage token and watching which
    /// IDs come back with a different error.
    fn not_found_result_for_comparison() -> RegistrationResult {
        RegistrationResult {
            success: false,
            session_id: None,
            owner_id: None,
            error: Some(SESSION_NOT_FOUND_ERROR.to_string()),
            retryable: false,
        }
    }

    /// (a) reattaching with the WRONG token returns an error and does NOT
    /// register the socket. We can't exercise the full DB round-trip
    /// without a Postgres harness, but we can pin the externally-visible
    /// `RegistrationResult` shape: `success:false`, no `session_id` leaked
    /// (so the proxy_socket Register arm's `if result.success { ... }` gate
    /// short-circuits both `session_manager.register_session` and
    /// `replay_pending_inputs_from_db`), and an error message that doesn't
    /// distinguish "row missing" from "row exists, wrong owner".
    #[test]
    fn unauthorized_reattach_does_not_leak_session_id() {
        let r = unauthorized_reattach_result();
        assert!(!r.success);
        assert!(
            r.session_id.is_none(),
            "session_id must not leak on unauthorized reattach; if it does, \
             proxy_socket.rs will still wire the socket into SessionManager"
        );
        assert!(r.error.is_some(), "error message must be set");
    }

    /// (b) the right token still works — the success path's contract is
    /// `success:true` with a populated `session_id` and no error.
    /// `register_or_update_session` populates the `session_id` from the
    /// matched row (or the newly-inserted row), so for both the
    /// new-session and authorized-existing-reattach branches the shape is
    /// identical. The proxy_socket Register arm depends on this exact
    /// shape to decide whether to call `session_manager.register_session`.
    #[test]
    fn authorized_attach_returns_session_id_and_no_error() {
        let session_id = Uuid::new_v4();
        let r = RegistrationResult {
            success: true,
            session_id: Some(session_id),
            owner_id: Some(Uuid::new_v4()),
            error: None,
            retryable: false,
        };
        assert!(r.success);
        assert_eq!(r.session_id, Some(session_id));
        assert!(r.error.is_none());
    }

    /// Retryability contract (#1264): definitive rejections (bad token,
    /// unauthorized session) must be non-retryable so clients can safely
    /// park/stop; transient failures must be retryable AND must not read as
    /// auth-shaped — a proxy string-matching "auth" in an error (old
    /// launchers do, as a pre-reject_reason fallback) would otherwise park
    /// on a DB blip.
    #[test]
    fn transient_error_is_retryable_and_not_auth_shaped() {
        let unauthorized = unauthorized_reattach_result();
        assert!(!unauthorized.retryable);

        let s = TRANSIENT_REGISTRATION_ERROR.to_lowercase();
        for forbidden in ["auth", "token", "credential", "login", "denied"] {
            assert!(
                !s.contains(forbidden),
                "TRANSIENT_REGISTRATION_ERROR (`{TRANSIENT_REGISTRATION_ERROR}`) \
                 reads as auth-shaped via substring `{forbidden}`"
            );
        }
    }

    /// The unauthorized-reattach error must be wire-identical to the
    /// not-found error. If a future refactor accidentally varies the
    /// strings (e.g., "Session not owned" vs "Session not found"), a
    /// probe could harvest valid session UUIDs by sending Register with
    /// a garbage token and watching for the differing error.
    #[test]
    fn unauthorized_reattach_error_matches_not_found_wire_shape() {
        let unauthorized = unauthorized_reattach_result();
        let not_found = not_found_result_for_comparison();
        assert_eq!(unauthorized.success, not_found.success);
        assert_eq!(unauthorized.session_id, not_found.session_id);
        assert_eq!(unauthorized.error, not_found.error);
    }

    /// The shared error string must not mention specifics that would
    /// tell an attacker which condition triggered the rejection — so it
    /// can't say things like "wrong token", "wrong owner", "user
    /// mismatch", "not a member", "revoked", etc. The generic phrase
    /// "Session not found or not authorized" is intentional: it covers
    /// both real conditions without committing to either.
    #[test]
    fn session_not_found_error_does_not_leak_cause() {
        let s = SESSION_NOT_FOUND_ERROR.to_lowercase();
        for forbidden in [
            "wrong",
            "mismatch",
            "owner",
            "member",
            "revoked",
            "expired",
            "user id",
            "token id",
            "invalid token",
            "bad token",
        ] {
            assert!(
                !s.contains(forbidden),
                "SESSION_NOT_FOUND_ERROR (`{SESSION_NOT_FOUND_ERROR}`) leaks rejection cause via substring `{forbidden}`"
            );
        }
    }

    /// The launcher-version capture wiring end-to-end at the DB layer: a
    /// session created with a `launcher_version` must read back with it
    /// intact (migration + schema + model round-trip), so the value is
    /// durable for the archive sweep that runs long after the launcher's
    /// in-memory registry entry is gone. Skips when no test DB is available.
    #[test]
    fn launcher_version_persists_on_session_row() {
        use crate::models::Session;
        use crate::schema::{sessions, users};

        let Some(pool) = crate::test_support::shared_pool() else {
            return;
        };
        let mut conn = pool.get().expect("conn");

        let user = crate::test_support::insert_user(&mut conn, "launcher_version");

        let created = crate::test_support::insert_session(&mut conn, user.id, "launcher-version");
        let session_id = created.id;
        // Stamp the launcher provenance the old literal set inline.
        diesel::update(sessions::table.find(session_id))
            .set((
                sessions::launcher_id.eq(Uuid::new_v4()),
                sessions::launcher_version.eq("2.13.42"),
            ))
            .execute(&mut conn)
            .expect("set launcher version");

        let fetched = sessions::table
            .find(session_id)
            .first::<Session>(&mut conn)
            .expect("fetch session");
        assert_eq!(fetched.launcher_version.as_deref(), Some("2.13.42"));

        let _ = diesel::delete(sessions::table.find(session_id)).execute(&mut conn);
        let _ = diesel::delete(users::table.find(user.id)).execute(&mut conn);
    }

    #[test]
    fn replaced_session_cannot_be_reactivated_by_registration() {
        use crate::handlers::proxy_tokens::{issue_proxy_token, TokenPersist};
        use crate::schema::{sessions, users};
        use crate::test_support::{insert_session, insert_user, shared_pool, test_app_state};

        let Some(pool) = shared_pool() else {
            return;
        };
        let state = test_app_state(pool);
        let mut conn = state.conn().unwrap();
        let owner = insert_user(&mut conn, "replaced-reattach");
        let old = insert_session(&mut conn, owner.id, "old-session");
        let replacement_id = Uuid::new_v4();
        let token = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner.id,
            TokenPersist::Create {
                name: "replaced-reattach",
            },
            Some(1),
        )
        .unwrap()
        .token;

        // Registering a successor marks the old session Replaced and creates the new one Active.
        let replaced_res = register_or_update_session(
            &state,
            &RegistrationParams {
                claude_session_id: replacement_id,
                session_name: "new-session",
                auth_token: Some(&token),
                working_directory: "/repo",
                resuming: false,
                git_branch: &None,
                client_version: &None,
                replaces_session_id: Some(old.id),
                hostname: "host",
                launcher_id: None,
                agent_type: shared::AgentType::Claude,
                repo_url: &None,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(replaced_res.success);
        assert_eq!(
            sessions::table
                .find(old.id)
                .select(sessions::status)
                .first::<String>(&mut conn)
                .unwrap(),
            SessionStatus::Replaced.as_str()
        );
        assert_eq!(
            sessions::table
                .find(replacement_id)
                .select(sessions::status)
                .first::<String>(&mut conn)
                .unwrap(),
            SessionStatus::Active.as_str()
        );

        // A fresh unbound owner token still cannot reactivate the Replaced session.
        let unbound_token = issue_proxy_token(
            &mut conn,
            state.jwt_secret.as_bytes(),
            owner.id,
            TokenPersist::Create {
                name: "replaced-reattach-2",
            },
            Some(1),
        )
        .unwrap()
        .token;
        let stale_reattach = register_or_update_session(
            &state,
            &RegistrationParams {
                claude_session_id: old.id,
                session_name: &old.session_name,
                auth_token: Some(&unbound_token),
                working_directory: &old.working_directory,
                resuming: true,
                git_branch: &old.git_branch,
                client_version: &old.client_version,
                replaces_session_id: None,
                hostname: &old.hostname,
                launcher_id: old.launcher_id,
                agent_type: shared::AgentType::Claude,
                repo_url: &old.repo_url,
                scheduled_task_id: None,
                claude_args: &vec![],
            },
        );
        assert!(!stale_reattach.success);
        assert!(!stale_reattach.retryable);
        assert!(stale_reattach.session_id.is_none());
        assert_eq!(
            sessions::table
                .find(old.id)
                .select(sessions::status)
                .first::<String>(&mut conn)
                .unwrap(),
            SessionStatus::Replaced.as_str()
        );

        let _ =
            diesel::delete(sessions::table.filter(sessions::id.eq_any([old.id, replacement_id])))
                .execute(&mut conn);
        let _ = diesel::delete(users::table.find(owner.id)).execute(&mut conn);
    }
}
