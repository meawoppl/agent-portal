//! Browser sessions carry their issue time inside the signed value so every
//! consumer enforces the same lifetime as the browser's Max-Age attribute.

use crate::{errors::AppError, routes};
use shared::protocol::SESSION_COOKIE_NAME;
use tower_cookies::{cookie::SameSite, Cookie, Cookies, Key};
use uuid::Uuid;

const WEB_SESSION_TTL: chrono::Duration = chrono::Duration::days(30);

pub(crate) fn cookie(user_id: Uuid, secure: bool) -> Cookie<'static> {
    cookie_at(user_id, secure, chrono::Utc::now().timestamp())
}

fn cookie_at(user_id: Uuid, secure: bool, issued: i64) -> Cookie<'static> {
    let mut cookie = Cookie::new(SESSION_COOKIE_NAME, format!("{user_id}.{issued}"));
    cookie.set_path(routes::ROOT);
    cookie.set_http_only(true);
    cookie.set_secure(secure);
    cookie.set_same_site(SameSite::Lax);
    cookie.set_max_age(tower_cookies::cookie::time::Duration::seconds(
        WEB_SESSION_TTL.num_seconds(),
    ));
    cookie
}

pub(crate) fn user_id(cookies: &Cookies, key: &Key) -> Result<Uuid, AppError> {
    verified_at(cookies, key, chrono::Utc::now().timestamp())
        .map(|(id, _)| id)
        .ok_or(AppError::Unauthorized)
}

pub(crate) fn verified_at(cookies: &Cookies, key: &Key, now: i64) -> Option<(Uuid, i64)> {
    let cookie = cookies.signed(key).get(SESSION_COOKIE_NAME)?;
    // Legacy UUID-only cookies have no verifiable issue time. A fresh OAuth
    // login is required once when upgrading from that format.
    let (id, issued) = cookie.value().split_once('.')?;
    let issued = issued.parse::<i64>().ok()?;
    let age = now.checked_sub(issued)?;
    if !(0..WEB_SESSION_TTL.num_seconds()).contains(&age) {
        return None;
    }
    Some((
        id.parse().ok()?,
        issued.checked_add(WEB_SESSION_TTL.num_seconds())?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn user_id_at(cookies: &Cookies, key: &Key, now: i64) -> Option<Uuid> {
        verified_at(cookies, key, now).map(|(id, _)| id)
    }

    #[test]
    fn expiration_is_enforced_at_every_read_of_a_valid_signature() {
        let user = Uuid::new_v4();
        let key = Key::generate();
        let jar = Cookies::default();
        let issued = 1_700_000_000;
        jar.signed(&key).add(cookie_at(user, true, issued));
        let expires = issued + WEB_SESSION_TTL.num_seconds();
        assert_eq!(user_id_at(&jar, &key, issued), Some(user));
        assert_eq!(user_id_at(&jar, &key, expires - 1), Some(user));
        assert_eq!(user_id_at(&jar, &key, expires), None);
        assert_eq!(user_id_at(&jar, &key, issued - 1), None);
        assert_eq!(user_id_at(&jar, &Key::generate(), issued), None);
        for invalid in [user.to_string(), format!("{user}.{}", i64::MIN)] {
            jar.signed(&key)
                .add(Cookie::new(SESSION_COOKIE_NAME, invalid));
            assert_eq!(user_id_at(&jar, &key, issued), None);
        }
    }

    #[test]
    fn browser_persistence_and_security_attributes_follow_the_server_lifetime() {
        let cookie = cookie(Uuid::new_v4(), true);
        assert_eq!(
            cookie.max_age().unwrap().whole_seconds(),
            WEB_SESSION_TTL.num_seconds()
        );
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
        assert_eq!(cookie.path(), Some(routes::ROOT));
    }
}
