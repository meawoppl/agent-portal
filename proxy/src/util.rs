//! Utility functions for JWT parsing and encoding.

use anyhow::Result;
use shared::proxy_tokens::base64_url_decode;
use shared::ProxyInitConfig;

/// Parse an init value which can be:
/// - A full URL: https://server.com/p/{base64_config}
/// - Just the base64 config part
/// - A raw JWT token
///
/// Returns (backend_url, token)
pub fn parse_init_value(value: &str) -> Result<(Option<String>, String)> {
    // Check if it's a URL
    if value.starts_with("http://") || value.starts_with("https://") {
        return parse_init_url(value);
    }

    // Check if it looks like a JWT (three base64 parts separated by dots)
    if value.contains('.') && value.split('.').count() == 3 {
        return Ok((None, value.to_string()));
    }

    // Try to decode as ProxyInitConfig
    match ProxyInitConfig::decode(value) {
        Ok(config) => Ok((None, config.token)),
        Err(_) => Ok((None, value.to_string())),
    }
}

/// Parse a full init URL
fn parse_init_url(value: &str) -> Result<(Option<String>, String)> {
    use anyhow::Context;

    let url = url::Url::parse(value).context("Invalid init URL")?;

    // WebSocket URL (convert http->ws, https->wss)
    let ws_scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    let ws_url = format!(
        "{}://{}{}",
        ws_scheme,
        url.host_str().unwrap_or("localhost"),
        url.port().map(|p| format!(":{p}")).unwrap_or_default()
    );

    // Extract config from path (expected: /p/{config})
    let path = url.path();
    if let Some(config_part) = path.strip_prefix("/p/") {
        let config = ProxyInitConfig::decode(config_part)
            .map_err(|e| anyhow::anyhow!("Failed to decode init config from URL: {e}"))?;

        return Ok((Some(ws_url), config.token));
    }

    anyhow::bail!("Invalid init URL format. Expected: https://server.com/p/{{config}}")
}

/// Extract email from JWT without verification (for display purposes only)
pub fn extract_email_from_jwt(token: &str) -> Option<String> {
    // JWT format: header.payload.signature
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }

    // Decode payload
    let decoded = base64_url_decode(parts[1]).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;

    json.get("email").and_then(|e| e.as_str()).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    // base64url of {"email":"user@example.com"}
    const PAYLOAD: &str = "eyJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20ifQ";

    #[test]
    fn test_extract_email_from_jwt() {
        let jwt = format!("header.{}.signature", PAYLOAD);
        assert_eq!(
            extract_email_from_jwt(&jwt),
            Some("user@example.com".to_string())
        );
    }

    #[test]
    fn test_extract_email_from_jwt_padded_payload() {
        let jwt = format!("header.{}==.signature", PAYLOAD);
        assert_eq!(
            extract_email_from_jwt(&jwt),
            Some("user@example.com".to_string())
        );
    }

    #[test]
    fn test_extract_email_from_jwt_invalid() {
        assert_eq!(extract_email_from_jwt("not-a-jwt"), None);
        assert_eq!(extract_email_from_jwt("a.$$$.c"), None);
    }
}
