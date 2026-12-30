use crate::errors::AppError;
use crate::handlers::federation::LinkedAuth;
use crate::AppState;
use shared::api::TokenScope;

pub(super) const LINKED_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Only outbound reads may reuse successful authorization. Incoming commands
/// always validate freshly, and the idle timer forces validation even under load.
#[derive(Default)]
pub(super) struct OutboundAuthorization {
    last_success: Option<std::time::Instant>,
}

impl OutboundAuthorization {
    pub(super) async fn check<E, F: std::future::Future<Output = Result<(), E>>>(
        &mut self,
        now: std::time::Instant,
        force: bool,
        validate: impl FnOnce() -> F,
    ) -> Result<(), E> {
        if !force
            && self
                .last_success
                .is_some_and(|last| now.duration_since(last) < LINKED_RECHECK_INTERVAL)
        {
            return Ok(());
        }
        // Never retain a success across a failed forced check.
        self.last_success = None;
        validate().await?;
        self.last_success = Some(now);
        Ok(())
    }
}

pub(super) async fn authorize_linked_outbound(
    auth: Option<&LinkedAuth>,
    state: &AppState,
    cache: &mut OutboundAuthorization,
    force: bool,
) -> Result<(), AppError> {
    if let Some(auth) = auth {
        cache
            .check(std::time::Instant::now(), force, || {
                auth.authorize_off_thread(state, TokenScope::Read)
            })
            .await?;
    }
    Ok(())
}
