pub(super) const LINKED_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Only outbound reads may reuse successful authorization. Incoming commands
/// always validate freshly, and the idle timer forces validation even under load.
#[derive(Default)]
pub(super) struct OutboundAuthorization {
    last_success: Option<std::time::Instant>,
}

impl OutboundAuthorization {
    pub(super) fn check<E>(
        &mut self,
        now: std::time::Instant,
        force: bool,
        validate: impl FnOnce() -> Result<(), E>,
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
        validate()?;
        self.last_success = Some(now);
        Ok(())
    }
}
