# Authentication Flows - Complete Reference

This document provides exhaustive detail on every authentication pathway in agent-portal. There are **TWO COMPLETELY SEPARATE** authentication systems that share some infrastructure but serve different purposes.

---

## Table of Contents

1. [Overview](#overview)
2. [Web Browser Login](#1-web-browser-login)
3. [Device Flow (CLI Authentication)](#2-device-flow-cli-authentication)
4. [Shared Infrastructure](#shared-infrastructure)
5. [State Management](#state-management)
6. [Error Handling](#error-handling)
7. [Security Considerations](#security-considerations)

---

## Overview

| Authentication Type | Purpose | Initiator | Result | Primary Endpoint |
|---------------------|---------|-----------|--------|------------------|
| Web Browser Login | User accesses web dashboard | Browser | Session cookie | `/api/auth/google` |
| Device Flow | CLI tool gets API access | CLI binary | JWT token | `/api/auth/device/code` |

**Critical Rule**: These flows use different endpoints and should NEVER be confused. The OAuth callback distinguishes them by checking if the `state` parameter starts with `device:`.

---

## 1. Web Browser Login

### Purpose
Allow users to authenticate via their browser to access the web dashboard at `/dashboard`.

### Endpoints Involved

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/api/auth/google` | GET | Initiate OAuth flow |
| `/api/auth/google/callback` | GET | Handle OAuth callback |
| `/api/auth/dev-login` | GET | Dev mode auto-login |
| `/api/auth/me` | GET | Get current user info |
| `/api/auth/logout` | GET | Clear session |

### Production Flow (Google OAuth)

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                         WEB BROWSER LOGIN - PRODUCTION                       │
└─────────────────────────────────────────────────────────────────────────────┘

Step 1: User clicks "Login" button in browser
        ↓
        Browser navigates to: GET /api/auth/google

Step 2: Backend handler (auth.rs:login)
        ├── Check: Is OAuth client configured?
        │   ├── YES → Continue to Step 3
        │   └── NO  → Redirect to /api/auth/dev-login (dev mode)
        ↓
        Generate OAuth URL with:
        ├── Random CSRF token (CsrfToken::new_random)
        ├── Scopes: openid, email, profile
        └── Redirect URI: /api/auth/google/callback

Step 3: Browser redirects to Google OAuth consent screen
        ├── URL: https://accounts.google.com/o/oauth2/v2/auth?...
        ├── Parameters:
        │   ├── client_id=<GOOGLE_CLIENT_ID>
        │   ├── redirect_uri=<GOOGLE_REDIRECT_URI>
        │   ├── scope=openid+email+profile
        │   ├── state=<random_csrf_token>  ← NOT prefixed with "device:"
        │   └── response_type=code
        ↓
        User sees Google login page, enters credentials

Step 4: User grants permission
        ↓
        Google redirects to: /api/auth/google/callback?code=<auth_code>&state=<csrf_token>

Step 5: Backend handler (auth.rs:callback)
        ├── Exchange auth code for access token with Google
        ├── Fetch user info from Google API (sub, email, name, picture)
        ├── Check email allowlist (if configured)
        │   └── FAIL → Redirect to /access-denied
        ├── Create or update user in database
        ├── Check if user is banned
        │   └── BANNED → Redirect to /banned?reason=<encoded_reason>
        │
        │   (Note: Callback also handles device flow, but web login
        │    uses random CSRF token that won't match "device:" prefix)
        ↓
        Set session cookie:
        ├── Name: "cc_session"
        ├── Value: <user_uuid>.<issued_at_unix_seconds>
        ├── Path: "/"
        ├── HttpOnly: true
        ├── Secure: true (false in dev mode)
        ├── SameSite: Lax
        └── Signed with app_state.cookie_key

Step 6: Redirect to /dashboard
        ↓
        SUCCESS: User is now logged in with valid session cookie
```

### Dev Mode Flow (No OAuth)

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                         WEB BROWSER LOGIN - DEV MODE                         │
└─────────────────────────────────────────────────────────────────────────────┘

Step 1: User clicks "Login" button in browser
        ↓
        Browser navigates to: GET /api/auth/google

Step 2: Backend handler (auth.rs:login)
        ├── Check: Is OAuth client configured?
        │   └── NO (dev mode) → Redirect to /api/auth/dev-login
        ↓

Step 3: Backend handler (auth.rs:dev_login)
        ├── Query database for user with email "testing@testing.local"
        │   └── FAIL → Return 500 Internal Server Error
        ├── Check if user is banned
        │   └── BANNED → Redirect to /banned?reason=<encoded_reason>
        ↓
        Set session cookie (same as production)

Step 4: Redirect to /dashboard
        ↓
        SUCCESS: User is logged in as testing@testing.local
```

### Success Criteria
- User lands on `/dashboard`
- Valid `cc_session` cookie is set
- Cookie is signed and HttpOnly

### Failure Cases

| Failure | Cause | User Sees |
|---------|-------|-----------|
| OAuth client not configured (prod) | Missing GOOGLE_CLIENT_ID env | 503 Service Unavailable |
| Test user not found (dev) | Database not seeded | 500 Internal Server Error |
| Google OAuth denied | User clicked "Deny" | Google error page |
| Email not in allowlist | ALLOWED_EMAILS/ALLOWED_EMAIL_DOMAIN set | `/access-denied` page |
| User is banned | user.disabled = true | `/banned?reason=...` page |
| Token exchange failed | Network error to Google | 500 Internal Server Error |

### Code Locations

| File | Function | Purpose |
|------|----------|---------|
| `backend/src/handlers/auth.rs` | `login()` | Initiate OAuth |
| `backend/src/handlers/auth.rs` | `callback()` | Handle OAuth callback |
| `backend/src/handlers/auth.rs` | `dev_login()` | Dev mode auto-login |
| `backend/src/handlers/auth.rs` | `me()` | Get current user |
| `backend/src/handlers/auth.rs` | `logout()` | Clear session |
| `backend/src/handlers/auth.rs` | `check_email_allowed()` | Validate email allowlist |

---

## 2. Device Flow (CLI Authentication)

### Purpose
Allow the CLI tool (proxy binary) to authenticate without requiring a browser on the same machine. The user authorizes the CLI from any browser, potentially on a different device.

### Why Device Flow?
- CLI runs in terminal, can't open browser directly
- User might be SSH'd into a remote server
- Follows RFC 8628 (OAuth 2.0 Device Authorization Grant) pattern

### Endpoints Involved

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/api/auth/device/code` | POST | CLI requests device code |
| `/api/auth/device` | GET | User verification page |
| `/api/auth/device-login` | GET | Device-specific OAuth (if not logged in) |
| `/api/auth/device/approve` | POST | User approves device |
| `/api/auth/device/deny` | POST | User denies device |
| `/api/auth/device/poll` | POST | CLI polls for completion |
| `/api/auth/device/error` | GET | Error display page |

### Complete Production Flow

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                         DEVICE FLOW - COMPLETE SEQUENCE                      │
└─────────────────────────────────────────────────────────────────────────────┘

=== PHASE 1: CLI Requests Device Code ===

Step 1.1: User runs CLI command that requires authentication
          Example: claude-portal --backend-url wss://example.com
          ↓
          CLI checks for cached token in ~/.config/agent-portal/config.json
          ├── Token exists and valid → Use it, skip device flow
          └── No token or expired → Start device flow

Step 1.2: CLI sends POST /api/auth/device/code
          Request body (JSON):
          {
            "hostname": "users-macbook.local",      // gethostname()
            "working_directory": "/home/user/project"  // current working dir
          }

Step 1.3: Backend handler (device_flow.rs:device_code)
          ├── Check: Is device flow store configured?
          │   └── NO → Return 503 "Device flow not available"
          ├── Generate device_code: 32 random alphanumeric chars
          │   Example: "xK9mN2pQ8rT1vZ3wY5aB7cD0eF2gH4iJ"
          ├── Generate user_code: 6 chars formatted as XXX-XXX
          │   Example: "ABC-123"
          ├── Create DeviceFlowState:
          │   {
          │     device_code: "xK9mN2pQ8rT1vZ...",
          │     user_code: "ABC-123",
          │     user_id: None,
          │     access_token: None,
          │     expires_at: now + 15 minutes,
          │     status: Pending,
          │     hostname: Some("users-macbook.local"),
          │     working_directory: Some("/home/user/project")
          │   }
          └── Store in device_flow_store (in-memory HashMap)

Step 1.4: Backend returns response to CLI
          Response (JSON):
          {
            "device_code": "xK9mN2pQ8rT1vZ3wY5aB7cD0eF2gH4iJ",
            "user_code": "ABC-123",
            "verification_uri": "https://example.com/api/auth/device",
            "expires_in": 900,
            "interval": 5
          }

Step 1.5: CLI displays message to user
          ┌────────────────────────────────────────────────┐
          │ To authenticate, visit:                        │
          │ https://example.com/api/auth/device            │
          │                                                │
          │ And enter code: ABC-123                        │
          │                                                │
          │ Waiting for authorization...                   │
          └────────────────────────────────────────────────┘


=== PHASE 2: User Verifies in Browser ===

Step 2.1: User opens browser and navigates to verification_uri
          GET /api/auth/device
          OR
          GET /api/auth/device?user_code=ABC-123 (if code in URL)

Step 2.2: Backend handler (device_flow.rs:device_verify_page)
          ├── Check: Is user_code provided in query string?
          │   └── NO → Show HTML form to enter code manually
          │            (DEVICE_CODE_FORM_HTML constant)
          ├── Look up user_code in device_flow_store
          │   └── NOT FOUND or EXPIRED → Redirect to /api/auth/device/error?message=Invalid+or+expired+code
          ├── Extract hostname and working_directory from state
          ├── Check: Is user logged in? (session cookie)
          │   ├── YES → Show approval page (Step 2.4)
          │   └── NO  → Redirect to device-login (Step 2.3)
          ↓

Step 2.3: User not logged in - redirect to device-specific OAuth
          Redirect to: /api/auth/device-login?device_user_code=ABC-123

Step 2.3a: Backend handler (auth.rs:device_login)
           ├── Check: Is OAuth client configured?
           │   ├── YES → Generate OAuth URL with state="device:ABC-123"
           │   │         Redirect to Google OAuth
           │   └── NO (dev mode) → Auto-login as testing@testing.local
           │                       Set session cookie
           │                       Redirect to /api/auth/device?user_code=ABC-123
           ↓

Step 2.3b: (Production only) User completes Google OAuth
           Google redirects to: /api/auth/google/callback?code=...&state=device:ABC-123

Step 2.3c: Backend handler (auth.rs:callback)
           ├── Exchange code for token, fetch user info (same as web login)
           ├── Create/update user, check banned status
           ├── Check state parameter:
           │   └── state.starts_with("device:") → YES!
           │       Extract user_code: "ABC-123"
           ├── Set session cookie (user is now logged in)
           └── Redirect to /api/auth/device?user_code=ABC-123

Step 2.4: User is now logged in, show approval page
          Backend returns HTML (render_approval_page function):
          ┌────────────────────────────────────────────────────────────┐
          │              Authorize Device Access                        │
          │                                                            │
          │  A device is requesting access to your account:            │
          │                                                            │
          │  ┌──────────────────────────────────────────────────────┐  │
          │  │ Hostname: users-macbook.local                        │  │
          │  │ Directory: /home/user/project                        │  │
          │  │ Code: ABC-123                                        │  │
          │  └──────────────────────────────────────────────────────┘  │
          │                                                            │
          │  [  Deny  ]                    [  Approve  ]               │
          │                                                            │
          └────────────────────────────────────────────────────────────┘


=== PHASE 3: User Approves or Denies ===

Step 3a: User clicks "Approve"
         Browser sends: POST /api/auth/device/approve
         Request body: { "user_code": "ABC-123" }

Step 3a.1: Backend handler (device_flow.rs:device_approve)
           ├── Verify user is logged in (session cookie)
           │   └── NOT LOGGED IN → Return 401 Unauthorized
           ├── Parse user_id from session cookie
           ├── Look up user_code in device_flow_store
           │   └── NOT FOUND → Return 404 "Code not found"
           ├── Check state.status == Pending
           │   └── NOT PENDING → Return 400 "Already processed"
           ├── Create JWT token for CLI:
           │   {
           │     "sub": "<user_uuid>.<issued_at_unix_seconds>",
           │     "iat": <issued_at_timestamp>,
           │     "exp": <expiry_timestamp>  // 30 days
           │   }
           ├── Hash token and store in proxy_auth_tokens table
           ├── Update device flow state:
           │   {
           │     status: Complete,
           │     user_id: Some(<user_uuid>.<issued_at_unix_seconds>),
           │     access_token: Some("<jwt_token>")
           │   }
           └── Return success response

         --- OR ---

Step 3b: User clicks "Deny"
         Browser sends: POST /api/auth/device/deny
         Request body: { "user_code": "ABC-123" }

Step 3b.1: Backend handler (device_flow.rs:device_deny)
           ├── Verify user is logged in
           ├── Look up user_code in device_flow_store
           ├── Update state: status = Denied
           └── Return success response


=== PHASE 4: CLI Polls for Result ===

Step 4.1: CLI has been polling every 5 seconds since Step 1.5
          POST /api/auth/device/poll
          Request body: { "device_code": "xK9mN2pQ8rT1vZ3wY5aB7cD0eF2gH4iJ" }

Step 4.2: Backend handler (device_flow.rs:device_poll)
          ├── Look up device_code in device_flow_store
          │   └── NOT FOUND → Return 404
          ├── Check expiration
          │   └── EXPIRED → Update status to Expired, return "expired"
          ├── Check status:
          │   ├── Pending → Return { "status": "authorization_pending" }
          │   ├── Complete → Return { "status": "complete", "access_token": "...", "user_id": "...", "user_email": "..." }
          │   ├── Denied → Return { "status": "denied" }
          │   └── Expired → Return { "status": "expired" }

Step 4.3: CLI receives "complete" response
          {
            "status": "complete",
            "access_token": "eyJhbGciOiJIUzI1NiIs...",
            "user_id": "550e8400-e29b-41d4-a716-446655440000",
            "user_email": "user@example.com"
          }

Step 4.4: CLI stores credentials
          Write to ~/.config/agent-portal/config.json:
          {
            "backend_url": "wss://example.com",
            "auth_token": "eyJhbGciOiJIUzI1NiIs...",
            "user_id": "550e8400-e29b-41d4-a716-446655440000",
            "user_email": "user@example.com"
          }

Step 4.5: SUCCESS - CLI can now connect to backend with JWT token
          CLI uses auth_token in WebSocket connection header
```

### Dev Mode Flow

In dev mode, Step 2.3a short-circuits:

```
Step 2.3a (DEV MODE): Backend handler (auth.rs:device_login)
          ├── Check: Is OAuth client configured?
          │   └── NO (dev mode detected)
          ├── Query database for "testing@testing.local"
          ├── Check if user is banned
          │   └── BANNED → Redirect to /banned
          ├── Set session cookie
          └── Redirect to /api/auth/device?user_code=ABC-123

          (Skips Google OAuth entirely)
```

### User Code Format

- Format: `XXX-XXX` (e.g., "ABC-123")
- Characters: Uppercase alphanumeric only
- Generated by `generate_user_code()` in device_flow.rs
- Easy to read aloud and type manually

### Device Code Format

- Format: 32 random alphanumeric characters
- Example: `xK9mN2pQ8rT1vZ3wY5aB7cD0eF2gH4iJ`
- Never shown to user, only used by CLI
- Generated by `generate_device_code()` in device_flow.rs

### Success Criteria
- CLI receives valid JWT token
- Token stored in config file
- CLI can establish WebSocket connection to backend

### Failure Cases

| Phase | Failure | Cause | CLI/User Sees |
|-------|---------|-------|---------------|
| 1 | Device flow unavailable | Server in wrong mode | CLI: 503 error |
| 2 | Invalid code | Typo or expired | Browser: "Invalid or expired code" |
| 2 | Not logged in | No session | Browser: Redirect to OAuth |
| 3 | User denies | Clicked "Deny" | CLI: Poll returns "denied" |
| 4 | Timeout | User never approved | CLI: Poll returns "expired" after 15 min |
| 4 | Network error | Connection issues | CLI: HTTP error on poll |

### State Machine

```
                    ┌─────────┐
                    │ PENDING │ ← Initial state
                    └────┬────┘
                         │
         ┌───────────────┼───────────────┐
         │               │               │
         ▼               ▼               ▼
    ┌─────────┐    ┌──────────┐    ┌─────────┐
    │ COMPLETE│    │  DENIED  │    │ EXPIRED │
    └─────────┘    └──────────┘    └─────────┘
    (user approved) (user denied)  (15 min timeout)
```

### Code Locations

| File | Function | Purpose |
|------|----------|---------|
| `backend/src/handlers/device_flow.rs` | `device_code()` | Generate device/user codes |
| `backend/src/handlers/device_flow.rs` | `device_verify_page()` | Show verification UI |
| `backend/src/handlers/device_flow.rs` | `device_approve()` | Handle approval |
| `backend/src/handlers/device_flow.rs` | `device_deny()` | Handle denial |
| `backend/src/handlers/device_flow.rs` | `device_poll()` | CLI polling endpoint |
| `backend/src/handlers/device_flow.rs` | `render_approval_page()` | Generate approval HTML |
| `backend/src/handlers/device_flow.rs` | `generate_user_code()` | Create XXX-XXX code |
| `backend/src/handlers/device_flow.rs` | `generate_device_code()` | Create 32-char code |
| `backend/src/handlers/auth.rs` | `device_login()` | Device-specific OAuth |
| `backend/src/jwt.rs` | `create_proxy_token()` | Generate JWT |
| `portal-auth/src/lib.rs` | `device_flow_login()` | CLI device flow logic (shared crate) |

---

## Shared Infrastructure

**Important**: Both flows share a single OAuth callback endpoint (`/api/auth/google/callback`). The callback uses the `state` parameter to determine which flow initiated the request:
- Random CSRF token → Web login → Redirect to `/dashboard`
- `device:XXX-XXX` → Device flow → Redirect to `/api/auth/device?user_code=XXX-XXX`

### Session Cookie

Both flows use the same session cookie format:

```rust
Cookie {
    name: "cc_session",
    value: "<user_uuid>.<issued_at_unix_seconds>",
    path: "/",
    http_only: true,
    secure: !dev_mode,  // true in production
    same_site: SameSite::Lax,
    signed: true  // Using app_state.cookie_key
}
```

### Database Tables

| Table | Used By | Purpose |
|-------|---------|---------|
| `users` | Both | Store user info (google_id, email, etc.) |
| `proxy_auth_tokens` | Device Flow | Store hashed JWT tokens |

### In-Memory Stores

| Store | Type | Purpose |
|-------|------|---------|
| `device_flow_store` | `Arc<RwLock<HashMap<String, DeviceFlowState>>>` | Active device flow sessions |

---

## State Management

### How OAuth Callback Distinguishes Flows

The OAuth callback (`/api/auth/google/callback`) receives a `state` parameter from Google. This is how it knows which flow to complete:

```rust
// In auth.rs:callback()

if let Some(ref state) = query.state {
    if let Some(device_user_code) = state.strip_prefix("device:") {
        // This is a device flow!
        // state = "device:ABC-123"
        // device_user_code = "ABC-123"
        // → Redirect to /api/auth/device?user_code=ABC-123
    }
}
// Otherwise, this is a regular web login
// → Redirect to /dashboard
```

### State Parameter Values

| Flow | State Value | Example |
|------|-------------|---------|
| Web Login | Random CSRF token | `f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2` |
| Device Flow | `device:` + user_code | `device:ABC-123` |

**CRITICAL**: The `device:` prefix is what distinguishes the flows. Regular OAuth CSRF tokens are long random strings that will never start with `device:`.

---

## Error Handling

### Error Pages

| URL | When Shown |
|-----|------------|
| `/access-denied` | Email not in allowlist |
| `/banned?reason=...` | User is disabled |
| `/api/auth/device/error?message=...` | Invalid/expired device code |

### HTTP Status Codes

| Code | Meaning |
|------|---------|
| 200 | Success |
| 302 | Redirect (most auth responses) |
| 400 | Bad request (invalid input) |
| 401 | Unauthorized (not logged in) |
| 404 | Not found (invalid code) |
| 500 | Internal server error |
| 503 | Service unavailable (OAuth/device flow not configured) |

---

## Security Considerations

### Cookie Security

- **HttpOnly**: Prevents JavaScript access (XSS protection)
- **Secure**: Only sent over HTTPS (disabled in dev mode)
- **SameSite=Lax**: Protects against CSRF while allowing top-level navigation
- **Signed**: Tamper-proof using server secret

### Token Security

- **JWT tokens** for device flow are signed with server secret
- **Token hash** stored in database, not the actual token
- **Expiration**: 30 days for proxy tokens

### Device Flow Security

- **User codes** expire after 15 minutes
- **Hostname/directory** shown to user for verification
- **Explicit approval** required (not automatic)
- **Denial option** available

### OAuth Security

- **CSRF token** in state parameter (random for web, prefixed for device)
- **PKCE** could be added for additional security (not currently implemented)

---

## Quick Reference

### Web Login Endpoints

```
GET  /api/auth/google           → Start OAuth
GET  /api/auth/google/callback  → OAuth callback → /dashboard
GET  /api/auth/dev-login        → Dev mode login → /dashboard
GET  /api/auth/me               → Get current user
GET  /api/auth/logout           → Clear session
```

### Device Flow Endpoints

```
POST /api/auth/device/code      → Get device code
GET  /api/auth/device           → Verification page
GET  /api/auth/device-login     → Device OAuth (if not logged in)
POST /api/auth/device/approve   → Approve device
POST /api/auth/device/deny      → Deny device
POST /api/auth/device/poll      → Poll for result
GET  /api/auth/device/error     → Error page
```

### Environment Variables

| Variable | Required | Purpose |
|----------|----------|---------|
| `GOOGLE_CLIENT_ID` | Production | OAuth client ID |
| `GOOGLE_CLIENT_SECRET` | Production | OAuth client secret |
| `GOOGLE_REDIRECT_URI` | Production | OAuth callback URL |
| `SESSION_SECRET` | Production | Cookie signing key and default proxy/launcher JWT secret (required outside dev mode) |
| `LAUNCHER_JWT_SECRET` / `LAUNCHER_JWT_SECRET_FILE` | Optional | Independent proxy/launcher JWT key, using the same safe-file checks. See [rotation](DOCKER.md#session-secret) |
| `SESSION_SECRET_FILE` | Alternative | Path to a file holding `SESSION_SECRET` (one trailing newline stripped). Mutually exclusive with `SESSION_SECRET`; a missing/empty/unsafe file fails startup. See [DOCKER.md](DOCKER.md#session-secret) |
| `ALLOWED_EMAIL_DOMAIN` | Optional | Restrict to email domain |
| `ALLOWED_EMAILS` | Optional | Restrict to specific emails |
| `--dev-mode` (CLI flag) | Development | Enable dev mode (not an env var) |

Rotating the session secret signs browsers out. Proxy and launcher JWTs also require reauthentication when they use the default shared key. An independently configured launcher JWT key has its own rotation schedule.

### Authentication and session authorization boundaries

| Boundary | Enforcement and regression evidence |
|---|---|
| Provider linking | A recognized provider subject keeps its account when its email changes. Linking another provider by email requires a verified address. The identity tests cover changed, verified and unverified addresses and subject collisions across providers. |
| Web and device callbacks | Signed CSRF state binds the browser callback to its nonce and, for device approval, the user code. OAuth state tests cover malformed and legacy values. Login, callback and device endpoints retain their rate limits. |
| Browser sessions | Every signed-cookie consumer checks the issue time against a 30-day lifetime. Tests in `auth::web_session` cover the expiry boundary, future timestamps, altered signatures and legacy values. Existing UUID-only cookies require one new browser sign-in after upgrade. |
| Device codes | Verification, approval, denial and polling enforce the code deadline. Approval consumes a pending code once and commits token issuance and the approval audit together. The deadline regression exercises duplicate approval and expiry without a preceding poll. |
| Bearer credentials | JWT signature and expiry checks complement stored credential revocation. CLI credentials can have no scheduled expiry. The mobile refresh tests exercise rotation after half-life and the old token’s grace period. |
| Session roles | Session readers can inspect shared sessions. Owner/editor checks protect message, media and document writes, including agent-facing HTTP routes. Owner-only operations include membership changes. Session-access database tests and the WebSocket demotion tests exercise these boundaries. |
| Active connections | Browser authentication occurs at the WebSocket handshake. An established connection can outlive its cookie. Session mutation checks continue to enforce membership. Logging out clears the browser cookie. |
| Managed Codex checkpoints | Fresh human decision matching is tracked separately in [#2396](https://github.com/meawoppl/agent-portal/issues/2396). This authentication change preserves the disabled default. |

### Linked portals (federation)

Linked portal credentials are separate from CLI/mobile JWTs. Administrators set
`GET/PUT /api/admin/federation-policy` to `off` (the default), an origin allowlist,
or `any`, with an explicit maximum `read` or `write` scope. Discovery advertises
implemented capabilities, not permission to bypass that policy.

A client on the approved home origin requests `/api/auth/linked/code` with its
origin and requested scope. The user approves on the **remote portal**, using
its native login cookie. The approval page names the account, requesting origin,
device and scope; a signed CSRF cookie and same-origin POST protect the decision.
The client polls `/api/auth/linked/poll`. Approval can be consumed once, yielding
an opaque access token plus the remote instance/account/grant identifiers.
Accounts on different portals are never linked by matching email addresses.

Codes expire after ten minutes, grants after thirty days and tokens after one
hour. `POST /api/linked-grants/refresh` rotates an unrevoked linked bearer (including an expired access token) within its
original grant, invalidating the old token without increasing scope or extending
grant expiry. Native users list grants with `GET /api/linked-grants` and revoke
owned grants with `DELETE /api/linked-grants/{id}`. A linked bearer can revoke
only its own grant and cannot list grants, manage policy, or mint legacy tokens.
All linked requests require an Origin matching the grant, live policy and an
enabled account, in addition to the existing session-role checks. Origin is a
browser constraint, not proof of native-client identity.
Direct native-shell origins such as `tauri://localhost` are not accepted by
this browser-linking contract; native federation needs a separately defined
client-origin and consent flow.

For a browser socket, `POST /api/ws-ticket` exchanges the linked bearer for a
30-second, one-use opaque ticket. Connect to `/ws/client?ticket=...` with the same
Origin. The server atomically consumes the ticket, even on a failed presentation, then
rechecks token/grant/policy,
and retains the authorization ceiling throughout the socket's life. Invalid
tickets never fall back to cookie or development-mode authentication. Every incoming command rechecks authorization. Outbound frames reuse a
per-socket success for at most two seconds; an idle timer also forces validation
every two seconds. Revocation of outbound access therefore has a bounded window
subject to runtime scheduling. Token rotation invalidates existing sockets bound to the old token, so
a client must acquire a new ticket and reconnect after refresh.

Only hashes of access tokens, device secrets and socket tickets are persisted.
Credential responses disable caching. Do not enable query-string logging for
`/ws/client` in a reverse proxy: the ticket is short-lived, but is still a secret
until consumed. Forwarded-app handoffs remain unavailable to linked credentials;
clients should open the session on its native portal instead.

### Browser account binding

Session-scoped `PortalClient` REST requests carry `X-Portal-Account`, and home
WebSocket upgrades carry `?account=<uuid>`. Both only narrow the authenticated
cookie identity: a mismatch is rejected. This prevents a background tab from
reconnecting or replaying input as another account after a cookie switch.
Tickets already bind linked sockets to their grant's user; combining a ticket
and account hint is rejected. Legacy clients without a hint retain cookie auth.

Home settings and other legacy `utils`/raw-request call sites do not yet carry
this binding. Do not assume a new mutation is protected merely because it is
home-only; use `PortalClient` for account-bound requests.


## Inline session verification for Secrets

Protected browser actions offer **Verify Portal session**. The button sends a
same-origin POST to `/api/secrets/verification/check`, shows a local spinner,
and becomes a stable verified status on success. There is no redirect, popup,
page reload or automatic approval. The user still explicitly approves the action.

The server requires the signed Portal browser cookie, rejects bearer tokens,
checks CSRF, checks that the user is active, and re-evaluates the login allow-list
against a linked provider's stored verified email assertion. It never links a new
identity. Secret ACLs, owner-only approvals and process-bound execution policies
are still checked separately when the protected operation runs.

This checks **Portal's session and current account policy**, not the current
Google/GitHub session. Portal discards provider access tokens after ordinary
login; this change does not retain them, contact the provider, revalidate a
Google ID token, or claim a new password/MFA challenge. A fresh provider check
would require a separate credential-retention design or another login.

Success sets the existing signed HttpOnly verification cookie, bound to the
browser context. Ordinary login and logout clear that context. The UI does not
poll a successful result back to an earlier state; server authorization remains
authoritative on every protected action. Request and CLI enrollment expirations
are unchanged. Legacy OAuth verification routes remain available for already
loaded older clients; the new UI never invokes them.
