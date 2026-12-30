# =============================================================================
# Dockerfile for Claude Code Portal Backend
# Uses pre-built binaries from CI (faster builds with caching)
# =============================================================================

# Base must provide a glibc at least as new as the CI build runner's
# (container.yml pins runs-on: ubuntu-24.04) — the backend binary is built
# there and copied in below. Keep these two in lockstep.
FROM ubuntu:24.04

WORKDIR /app

# Install runtime dependencies
RUN apt-get update && \
    apt-get install -y \
    ca-certificates \
    libpq5 \
    libssl3t64 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Copy pre-built backend binary from CI (frontend assets are embedded)
COPY build-output/backend /app/backend

# Create non-root user. /data/archive must exist and belong to it in the image:
# an empty named volume mounted there copies this ownership on first use, so
# the local session archive is writable without a root init step.
RUN useradd -m -u 1001 -s /bin/bash appuser && \
    mkdir -p /data/archive && \
    chown -R appuser:appuser /app /data

USER appuser

# Expose port
EXPOSE 3000

# =============================================================================
# Environment variable reference (pass via -e or docker-compose environment:)
# =============================================================================
#
# Required:
#   DATABASE_URL          PostgreSQL connection string
#                         e.g. postgresql://user:pass@host:5432/dbname
#
# Authentication (required in production, omit for --dev-mode):
#   GOOGLE_CLIENT_ID      Google OAuth client ID
#   GOOGLE_CLIENT_SECRET  Google OAuth client secret
#   GOOGLE_REDIRECT_URI   OAuth callback URL (e.g. https://example.com/api/auth/callback)
#   SESSION_SECRET        Signs session cookies and, by default, proxy/launcher JWTs (64+ bytes)
#   LAUNCHER_JWT_SECRET / LAUNCHER_JWT_SECRET_FILE  Optional separate JWT signing key
#   SESSION_SECRET_FILE   Alternative to SESSION_SECRET: path to a file holding it
#                         (e.g. a read-only bind mount at /run/secrets/session.key).
#                         One trailing newline is stripped. Set exactly one of the
#                         two. A missing/empty/unsafe file fails startup; a file
#                         must be owned by root or uid 1001 and not group/world
#                         writable. Production requires one source. Only dev mode
#                         can generate an ephemeral key. Rotating a shared key
#                         invalidates both browser cookies and launcher tokens.
#
# Optional:
#   APP_TITLE             Text shown in the dashboard header (default: "Agent Portal")
#   ALLOWED_EMAIL_DOMAIN  Restrict login to one email domain (e.g. "company.com")
#   ALLOWED_EMAILS        Comma-separated list of allowed emails (e.g. "a@b.com,c@d.com")
#   PORTAL_MAX_IMAGE_MB   Max image size proxies will inline in MB (default: 10)
#   PORTAL_HEAP_PROFILE_DIR  Write heap profiles here when the heap spikes (mount a
#                            volume so they survive a container restart)
#   PORTAL_HEAP_PROFILE_THRESHOLD_MB  Live heap that triggers the first profile (default: 700)
#   HOST                  Bind address (default: 0.0.0.0)
#   PORT                  Listen port (default: 3000)
#   RUST_LOG              Log level, e.g. "info" or "debug" (default: "info")
#
# Proxy/launcher-side (read by claude-portal / agent-portal, not the backend):
#   PORTAL_REMINDER_FILE  Path to a markdown file that overrides the bundled
#                         "portal features reminder" injected at session start
#                         and after each context compaction. Falls back to the
#                         compiled-in default if the path is missing/unreadable.
# =============================================================================

# Health check
# Keep the fast startup probe in the image: older Watchtower versions omit
# StartInterval when recreating containers, and Docker backfills it from here.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --start-interval=1s --retries=3 \
    CMD curl -f "http://localhost:${PORT:-3000}/api/health" || exit 1

# Run the backend (expects environment variables to be passed in)
CMD ["/app/backend"]
