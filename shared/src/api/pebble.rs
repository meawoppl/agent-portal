//! Configuration of one account's Pebble Index recording webhook.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct PebbleConfig {
    pub enabled: bool,
    pub target_session_id: Option<Uuid>,
    pub webhook_url: Option<String>,
    pub last_test_at: Option<String>,
    pub last_delivery_at: Option<String>,
    pub last_error: Option<String>,
    /// Issued only on creation or rotation, never required to read delivery status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdatePebbleConfig {
    pub enabled: bool,
    pub target_session_id: Option<Uuid>,
}
