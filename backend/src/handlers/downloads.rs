//! Download handlers for serving the portal binary and install script

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, Method, StatusCode},
    response::Response,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tracing::warn;

use crate::errors::AppError;
use crate::AppState;

#[derive(Deserialize)]
pub struct InstallScriptParams {
    /// Backend URL (WebSocket URL for runtime connection)
    backend_url: Option<String>,
}

/// Serve the install script that downloads and sets up the portal
pub async fn install_script(
    State(app_state): State<Arc<AppState>>,
    Query(params): Query<InstallScriptParams>,
) -> Result<Response<Body>, AppError> {
    // Use provided backend_url or derive from public_url (http->ws lives in
    // shared::urls so every scheme swap stays identical).
    let backend_url = params
        .backend_url
        .unwrap_or_else(|| shared::urls::http_to_ws(&app_state.public_url));

    let script = format!(
        r##"#!/bin/bash
# Agent Portal Installer
# Downloads and installs the agent-portal binary and configures backend URL.

set -e

CONFIG_DIR="${{HOME}}/.config/agent-portal"
BIN_NAME="agent-portal"
BIN_PATH="${{CONFIG_DIR}}/${{BIN_NAME}}"
CONFIG_FILE="${{CONFIG_DIR}}/launcher.json"
GITHUB_RELEASE_URL="https://github.com/meawoppl/agent-portal/releases/download/latest"
BACKEND_URL="{backend_url}"

echo "Agent Portal Installer"
echo "============================"
echo ""

# Create config directory
mkdir -p "${{CONFIG_DIR}}"

# Check if binary already exists (has auto-update, skip download)
if [ -x "${{BIN_PATH}}" ]; then
    echo "agent-portal already installed at: ${{BIN_PATH}}"
    echo "Skipping download (launcher has auto-update built in)"
    echo ""
else
    # Detect OS and architecture
    OS="$(uname -s)"
    ARCH="$(uname -m)"

    case "${{OS}}" in
        Linux)
            case "${{ARCH}}" in
                x86_64|amd64)
                    BINARY_NAME="agent-portal-linux-x86_64"
                    ;;
                aarch64|arm64)
                    BINARY_NAME="agent-portal-linux-aarch64"
                    ;;
                *)
                    echo "Error: Unsupported Linux architecture: ${{ARCH}}"
                    echo "Supported: x86_64, aarch64"
                    exit 1
                    ;;
            esac
            ;;
        Darwin)
            case "${{ARCH}}" in
                arm64|aarch64)
                    BINARY_NAME="agent-portal-darwin-aarch64"
                    ;;
                x86_64)
                    BINARY_NAME="agent-portal-darwin-x86_64"
                    ;;
                *)
                    echo "Error: Unsupported macOS architecture: ${{ARCH}}"
                    echo "Supported: arm64 (Apple Silicon), x86_64 (Intel)"
                    exit 1
                    ;;
            esac
            ;;
        *)
            echo "Error: Unsupported operating system: ${{OS}}"
            echo "Supported: Linux, Darwin (macOS)"
            echo "For Windows, download manually from:"
            echo "  ${{GITHUB_RELEASE_URL}}/agent-portal-windows-x86_64.exe"
            exit 1
            ;;
    esac

    DOWNLOAD_URL="${{GITHUB_RELEASE_URL}}/${{BINARY_NAME}}"

    echo "Detected: ${{OS}} ${{ARCH}}"
    echo "Binary: ${{BINARY_NAME}}"
    echo "Installing to: ${{BIN_PATH}}"
    echo ""

    # Download the binary to a temp file first (allows replacing running binary)
    TEMP_BIN="${{BIN_PATH}}.new.$$"
    echo "Downloading agent-portal from GitHub releases..."
    if command -v curl &> /dev/null; then
        curl -fsSL "${{DOWNLOAD_URL}}" -o "${{TEMP_BIN}}"
    elif command -v wget &> /dev/null; then
        wget -q "${{DOWNLOAD_URL}}" -O "${{TEMP_BIN}}"
    else
        echo "Error: curl or wget required"
        exit 1
    fi

    # Make executable
    chmod +x "${{TEMP_BIN}}"

    # Atomic replace (works even if binary is running)
    mv -f "${{TEMP_BIN}}" "${{BIN_PATH}}"

    # macOS: Remove quarantine attribute if present
    if [ "${{OS}}" = "Darwin" ]; then
        xattr -d com.apple.quarantine "${{BIN_PATH}}" 2>/dev/null || true
    fi

    echo "Binary installed successfully!"
    echo ""
fi

# Write config with backend URL (preserve existing config if present)
if [ -f "${{CONFIG_FILE}}" ]; then
    # Config exists — update backend_url if not already set
    if ! grep -q "backend_url" "${{CONFIG_FILE}}" 2>/dev/null; then
        # Inject backend_url into existing JSON
        TMP_FILE="${{CONFIG_FILE}}.tmp"
        if command -v python3 >/dev/null 2>&1; then
            python3 -c "
import json, sys
with open('${{CONFIG_FILE}}') as f: cfg = json.load(f)
cfg['backend_url'] = '${{BACKEND_URL}}'
with open('${{TMP_FILE}}', 'w') as f: json.dump(cfg, f, indent=2)
" && mv "${{TMP_FILE}}" "${{CONFIG_FILE}}"
            echo "Added backend_url to existing config"
        else
            echo "Warning: python3 not found, cannot update config"
        fi
    else
        echo "Config already exists with backend_url, skipping"
    fi
else
    echo "Configuring backend URL: ${{BACKEND_URL}}"
    cat > "${{CONFIG_FILE}}" << EOF
{{
  "backend_url": "${{BACKEND_URL}}"
}}
EOF
fi
echo ""

# Add to PATH in shell rc files
add_to_path() {{
    local rc_file="$1"
    local path_line="export PATH=\"\$PATH:${{CONFIG_DIR}}\""

    if [ -f "${{rc_file}}" ]; then
        if ! grep -q "agent-portal" "${{rc_file}}" 2>/dev/null; then
            echo "" >> "${{rc_file}}"
            echo "# Agent Launcher binary path" >> "${{rc_file}}"
            echo "${{path_line}}" >> "${{rc_file}}"
            echo "Updated: ${{rc_file}}"
            return 0
        fi
    fi
    return 1
}}

echo "Adding to PATH..."

# Try common shell rc files
UPDATED_FILE=""
if add_to_path "${{HOME}}/.bashrc"; then UPDATED_FILE="${{HOME}}/.bashrc"; fi
if add_to_path "${{HOME}}/.zshrc"; then UPDATED_FILE="${{HOME}}/.zshrc"; fi
if add_to_path "${{HOME}}/.profile"; then UPDATED_FILE="${{HOME}}/.profile"; fi

if [ -n "${{UPDATED_FILE}}" ]; then
    echo ""
    echo "PATH updated! Restart your shell or run: source ${{UPDATED_FILE}}"
else
    echo "PATH already configured or no rc files found."
fi

echo ""

echo "Installation complete!"
echo ""
echo "Next steps:"
echo "  1. Log in:             agent-portal login"
echo "  2. Install as service: agent-portal service install"
echo ""
echo "Or run directly:         agent-portal"
"##
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/x-shellscript")
        .header(
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"install.sh\"",
        )
        .body(Body::from(script))
        .map_err(|e| AppError::Internal(format!("Failed to build install script response: {e}")))
}

/// Resolve the path to the portal binary
fn resolve_binary_path(dev_mode: bool) -> Result<std::path::PathBuf, AppError> {
    if dev_mode {
        // Try release first, then debug
        let release_path = std::path::Path::new("target/release/claude-portal");
        let debug_path = std::path::Path::new("target/debug/claude-portal");

        if release_path.exists() {
            Ok(release_path.to_path_buf())
        } else if debug_path.exists() {
            Ok(debug_path.to_path_buf())
        } else {
            warn!(
                "Portal binary not found in dev mode; run 'cargo build -p claude-portal --release'"
            );
            Err(AppError::NotFound("Portal binary not found"))
        }
    } else {
        // Production: use env var or default location
        let path = std::env::var("PROXY_BINARY_PATH")
            .unwrap_or_else(|_| "/app/bin/claude-portal".to_string());
        let path = std::path::PathBuf::from(path);

        if !path.exists() {
            warn!("Portal binary not found at: {:?}", path);
            Err(AppError::NotFound("Portal binary not found"))
        } else {
            Ok(path)
        }
    }
}

/// Compute the checksum and length using a fixed-size buffer.
async fn binary_checksum(file: &mut tokio::fs::File) -> Result<(String, u64), AppError> {
    let mut hasher = Sha256::new();
    let mut length = 0;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|e| AppError::Internal(format!("Failed to read binary: {e}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        length += read as u64;
    }
    Ok((hex::encode(hasher.finalize()), length))
}

/// Serve the portal binary (GET) or return hash info (HEAD).
pub async fn proxy_binary(
    method: Method,
    State(app_state): State<Arc<AppState>>,
) -> Result<Response<Body>, AppError> {
    let binary_path = resolve_binary_path(app_state.dev_mode)?;
    let file = tokio::fs::File::open(binary_path)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to open binary: {e}")))?;
    binary_response(method, file).await
}

async fn binary_response(
    method: Method,
    mut file: tokio::fs::File,
) -> Result<Response<Body>, AppError> {
    // Keep the same handle for hashing and streaming, even if a deployment
    // atomically replaces the path while the request is in flight.
    let (sha256_hash, length) = binary_checksum(&mut file).await?;
    let response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, length)
        .header("X-Binary-SHA256", sha256_hash);
    let response = if method == Method::HEAD {
        response.body(Body::empty())
    } else {
        file.rewind()
            .await
            .map_err(|e| AppError::Internal(format!("Failed to rewind binary: {e}")))?;
        response
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"claude-portal\"",
            )
            .body(Body::from_stream(ReaderStream::new(file)))
    };
    response.map_err(|e| AppError::Internal(format!("Failed to build binary response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_and_head_report_checksum_and_length_of_open_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-portal");
        let binary = vec![42; 600_000];
        tokio::fs::write(&path, &binary).await.unwrap();

        let get = tokio::fs::File::open(&path).await.unwrap();
        let head = tokio::fs::File::open(&path).await.unwrap();
        tokio::fs::rename(&path, dir.path().join("old-binary"))
            .await
            .unwrap();
        tokio::fs::write(&path, b"replacement").await.unwrap();

        let checksum = hex::encode(Sha256::digest(&binary));
        for (method, file) in [(Method::GET, get), (Method::HEAD, head)] {
            let response = binary_response(method.clone(), file).await.unwrap();
            assert_eq!(response.headers()["X-Binary-SHA256"], checksum);
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "600000");
            let body = axum::body::to_bytes(response.into_body(), binary.len())
                .await
                .unwrap();
            if method == Method::HEAD {
                assert!(body.is_empty());
            } else {
                assert_eq!(body.as_ref(), binary);
            }
        }
    }
}
