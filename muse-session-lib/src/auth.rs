use shared::strings::is_non_blank;

/// Presence-only login probe for Muse. Environment and file credentials carry
/// a provider label rather than an account identity. The SDK cannot inspect
/// the OS keychain (Muse's default credential store), so absent file credentials
/// imply logged-out only when the host explicitly selects the file backend.
pub fn probe_login() -> shared::AgentLoginStatus {
    let via_env = std::env::var("META_API_KEY").is_ok_and(|v| is_non_blank(&v));
    muse_login_status(
        via_env,
        muse_codes::auth::credentials_present(),
        std::env::var(muse_codes::auth::CREDENTIAL_BACKEND_ENV).as_deref() == Ok("file"),
    )
}

fn muse_login_status(
    via_env: bool,
    credentials_present: bool,
    file_backend: bool,
) -> shared::AgentLoginStatus {
    if via_env {
        return shared::AgentLoginStatus::LoggedIn {
            label: Some("meta".to_string()),
            plan: None,
            via: Some("env".to_string()),
        };
    }
    if credentials_present {
        shared::AgentLoginStatus::LoggedIn {
            label: Some("meta".to_string()),
            plan: None,
            via: None,
        }
    } else if file_backend {
        shared::AgentLoginStatus::LoggedOut
    } else {
        shared::AgentLoginStatus::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presence-only login shape: muse carries a provider label, never a
    /// plan, and marks env-supplied credentials.
    #[test]
    fn muse_login_probe_shape() {
        match probe_login() {
            shared::AgentLoginStatus::LoggedIn { label, plan, via } => {
                assert_eq!(label.as_deref(), Some("meta"));
                assert_eq!(plan, None, "muse exposes no plan/subscription");
                assert!(via.is_none() || via.as_deref() == Some("env"));
            }
            shared::AgentLoginStatus::LoggedOut | shared::AgentLoginStatus::Unknown => {}
        }
    }

    #[test]
    fn muse_keychain_credentials_are_not_misreported_as_logged_out() {
        use shared::AgentLoginStatus;
        assert_eq!(
            muse_login_status(false, false, false),
            AgentLoginStatus::Unknown
        );
        assert_eq!(
            muse_login_status(false, false, true),
            AgentLoginStatus::LoggedOut
        );
        for file_backend in [false, true] {
            assert!(matches!(
                muse_login_status(false, true, file_backend),
                AgentLoginStatus::LoggedIn { via: None, .. }
            ));
            assert!(
                matches!(muse_login_status(true, false, file_backend), AgentLoginStatus::LoggedIn { via: Some(via), .. } if via == "env")
            );
        }
    }
}
