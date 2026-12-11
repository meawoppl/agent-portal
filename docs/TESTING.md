# End-to-End Testing Guide (Updated)

Test the complete system including OAuth device flow.

## Quick Test (Dev Mode - No OAuth)

```bash
# Terminal 1: Start database
docker-compose up -d db
sleep 5

# Run migrations
export DATABASE_URL="postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal"
cd backend && diesel migration run && cd ..

# Terminal 2: Build frontend
cd frontend && trunk build --release && cd ..

# Terminal 3: Run backend in dev mode
cargo run -p backend -- --dev-mode

# Terminal 4: Run proxy
cargo run -p proxy -- --backend-url ws://localhost:3000

# Open browser: http://localhost:3000/
```

## Full Test (With OAuth Device Flow)

### Prerequisites

1. **Get Google OAuth credentials**:
   - Go to https://console.cloud.google.com/apis/credentials
   - Create OAuth 2.0 Client ID
   - Add redirect URI: `http://localhost:3000/api/auth/google/callback`
   - Copy client ID and secret

2. **Configure .env**:
   ```bash
   cp .env.example .env
   # Edit .env with your OAuth credentials
   ```

### Step 1: Start Services

```bash
# Terminal 1: Database
docker-compose up -d db
sleep 5

# Run migrations
export DATABASE_URL="postgresql://claude_portal:dev_password_change_in_production@localhost:5432/claude_portal"
cd backend && diesel migration run && cd ..
```

### Step 2: Build Frontend

```bash
# Terminal 2
cd frontend
trunk build --release
cd ..
```

### Step 3: Run Backend

```bash
# Terminal 3
source .env  # Load OAuth credentials
cargo run -p backend

# You should see:
# Listening on 0.0.0.0:3000
# Serving embedded frontend assets
```

### Step 4: Run Proxy (First Time)

```bash
# Terminal 4
cd ~/test-project  # Use any directory
cargo run -p proxy -- --backend-url ws://localhost:3000

# You'll see:
╔═══════════════════════════════════════════════════════╗
║           🔐 Authentication Required                  ║
╚═══════════════════════════════════════════════════════╝

  To authenticate this machine, please visit:

    http://localhost:3000/api/auth/device

  And enter the code:

    ABC-123

  ⏳ Waiting for authentication...
```

### Step 5: Authenticate in Browser

1. Open http://localhost:3000/api/auth/device?user_code=ABC-123
2. You'll be redirected to Google OAuth
3. Sign in with your Google account
4. Grant permissions
5. You'll be redirected back with "Authentication successful"

### Step 6: Verify in Terminal

Terminal 4 should show:
```
  ✓ Authentication successful!
  Logged in as: your.email@gmail.com

  Session registered with backend
  Claude CLI process spawned
```

### Step 7: Test Web Interface

1. Open http://localhost:3000/
2. Click "Sign in with Google"
3. Log in with same Google account
4. You should see your session portal on the dashboard
5. Click the portal to open terminal interface

## Test Config Persistence

```bash
# Check config file was created
cat ~/.config/agent-portal/config.json

# Should show:
{
  "sessions": {
    "/path/to/test-project": {
      "user_id": "...",
      "auth_token": "eyJhbGciOiJIUzI1NiIs...",
      "user_email": "your.email@gmail.com",
      "last_used": "...",
      "backend_url": "ws://localhost:3000"
    }
  },
  "preferences": {
    "default_backend_url": null,
    "auto_open_browser": false
  }
}
```

## Test Cached Authentication

```bash
# Stop proxy (Ctrl+C in Terminal 4)

# Run again - should use cached auth
cargo run -p proxy -- --backend-url ws://localhost:3000

# Should connect immediately without OAuth prompt!
```

## Test Different Accounts

```bash
# Logout from current directory
cargo run -p proxy -- --logout

# Run again to authenticate with different account
cargo run -p proxy

# Authenticate with a different Google account
```

## Test Multiple Projects

```bash
# Terminal 5: Another project
cd ~/different-project
cargo run -p proxy

# If you haven't authenticated this directory yet, you'll get OAuth flow
# After auth, both sessions should appear in web dashboard
```

## Verification Checklist

- [ ] Database migrations applied
- [ ] Frontend builds successfully
- [ ] Backend serves frontend at `/`
- [ ] Proxy shows OAuth device flow on first run
- [ ] Can open device URL and complete OAuth
- [ ] Proxy receives auth token after OAuth
- [ ] Config file created at `~/.config/agent-portal/config.json`
- [ ] Config contains auth token
- [ ] Second run uses cached auth (no OAuth prompt)
- [ ] Web UI shows login with Google
- [ ] Web UI OAuth login works
- [ ] Dashboard shows active proxy session
- [ ] Can open terminal interface
- [ ] Messages flow between web UI and proxy
- [ ] `--logout` flag removes cached auth
- [ ] `--reauth` flag forces new OAuth flow
- [ ] Multiple directories can have different accounts

## Troubleshooting

### OAuth redirect mismatch

Make sure your Google OAuth redirect URI exactly matches:
```
http://localhost:3000/api/auth/google/callback
```

### Device code not found

The code expires after 15 minutes. Get a new one by running the proxy again.

### Config file not created

Check permissions on `~/.config/` directory:
```bash
mkdir -p ~/.config/agent-portal
chmod 700 ~/.config/agent-portal
```

### Token not working

Delete config and re-authenticate:
```bash
rm ~/.config/agent-portal/config.json
cargo run -p proxy
```

## Clean Up

```bash
# Stop all services (Ctrl+C in each terminal)

# Remove database
docker-compose down -v

# Remove config (optional)
rm -rf ~/.config/agent-portal
```

### Migration structural roundtrip

The `Migration Roundtrip` CI job uses PostgreSQL 16 and pinned `diesel_cli`
2.3.11. `scripts/check-migration-roundtrip.py` creates its own randomly named
`ap_migration_check_*` database, applies every migration, checks Diesel's
printed schema against `backend/src/schema.rs`, reverts every migration, and
reapplies them. It compares both generated Rust schema and a full schema-only
PostgreSQL dump before/after, including indexes, constraints and functions.
The script never rewrites `schema.rs` or edits the migration registry itself.

To reproduce, install that Diesel CLI with PostgreSQL support, PostgreSQL
client tools, and the pinned toolchain's `rustfmt` component (Diesel uses it to
format generated schema), then run:

```sh
DATABASE_URL=postgresql://localhost/postgres python3 scripts/check-migration-roundtrip.py
python3 scripts/test_migration_roundtrip.py
```

`DATABASE_URL` is only the maintenance connection for creating/dropping the
owned test database; its existing database is never migrated or reverted. The
role needs `CREATEDB`; `dbname` query overrides are rejected. Cleanup drops only the database successfully created by
this run, including after migration/comparison failures, Ctrl-C or SIGTERM.
Cancellation while `createdb` itself is running can leave the newly named test
database behind: ownership is only recorded after successful creation, so a
failed creation never drops a database it cannot prove it created. SIGKILL also
cannot run cleanup; CI tears down its disposable service regardless. Use a local test
PostgreSQL instance, as CI does.

This checks structural reversibility on a fresh database, not restoration of
production data. Irreversible cleanups/backfills intentionally use `SELECT 1`
in their down migration: a comments-only file is rejected as an empty query by
PostgreSQL. Data-bearing upgrade fixtures and recovery testing remain separate.

## Long-transcript browser measurements

`scripts/benchmark-transcript.py` serves a built WASM bundle with deterministic
HTTP/WebSocket fixtures. It makes no model calls and writes no live session data.
Build the bundle you intend to compare (release is preferred for performance), then:

```bash
uv run --with playwright python scripts/benchmark-transcript.py \
  --build-profile release --label "release, current commit" --repeat 3
uv run --with playwright python scripts/benchmark-transcript.py \
  --build-profile release --label "release, current commit, narrow viewport" --width 390 --repeat 3 \
  --output builds/transcript-benchmark-mobile.json
```

Use `--dist PATH` to compare an existing artifact without rebuilding. Install the
Playwright Chromium browser first if it is not available. Compare the same build
profile, browser, hardware, viewport and fixture settings; a debug bundle is a
functional smoke test, not a production latency measurement.

The two default fixtures contain 100 counted messages, either alone or with 5,000
bodyless thinking-token markers inside that retained window. The server fixture
advertises a 100,000-row history but honors the dashboard's `render_limit=100`
contract: measuring an oversized REST response would test an unrealistic path.
A second batch arrives through the real history-replay renderer. Assertions verify
that the newest messages appear, old visible messages leave the render window,
and the page raises no JavaScript errors. Fixture version 2 asserts all 50 user
and 50 assistant bodies use typed renderers (no raw-JSON fallback), all 100
message sentinels remain, and the thinking chip exposes the expected token
estimate.

The hydration timer starts immediately before fulfilling the intercepted history
HTTP response, after the WASM app has loaded and requested it. Replay timing
starts immediately before injecting a `HistoryBatch` into the existing socket.
Both stop two animation frames after the newest sentinel enters the DOM. They
include local fixture serialization/transport and initial layout, not app
bootstrap, a disconnect/reconnect handshake, or completion of count-up animations.

The JSON report records these wall times, final whole-page DOM node count,
individual samples, medians, browser version and fixture version. Timing is deliberately not a CI pass/fail threshold: host contention and
browser instrumentation affect it. Record a baseline before changing retention,
grouping, or windowing, and compare both ordinary and marker-heavy transcripts.
This harness does not measure backend database query time or the archive viewer.

The initial release-bundle baseline is in
[`benchmarks/transcript-6228fe55.json`](benchmarks/transcript-6228fe55.json).
On the shared Linux build host, median desktop hydration/replay was 167/81 ms
for 100 ordinary messages and 509/341 ms with 5,000 markers. The narrow viewport
was 158/83 ms and 500/342 ms respectively. The marker burst adds processing
cost without thousands of extra DOM nodes. These measurements include fixture
serialization/transport and two animation frames, without isolating other host
activity; they establish a reproducible workload, not a production responsiveness
claim.


### Current-main smoke baseline (2026-11-11)

Fixture version 3 supplies the current `/api/config` response and completes the
Hello/HelloAck handshake before replay. `--build-profile` is required to avoid
silently comparing dev and release measurements. `--text-repeat 512` exercises
16 times the default message text (about 16.5 KiB per message). Each sample uses
a fresh browser context; replay reuses that hydrated page. The measurements
exclude WASM download/bootstrap, so this is not a cold-load benchmark.

At source revision `f007f10116fe0449db552ddebbc05c1883391bcf`, a dev bundle at
1440 x 1000 passed all typed-rendering, retained-window, thinking-group and
history replacement assertions in three repetitions per case:

| Text per message | Thinking markers | Median hydration | Median replay |
| --- | ---: | ---: | ---: |
| ~1 KiB (32 repeats) | 0 | 306 ms | 197 ms |
| ~1 KiB (32 repeats) | 5,000 | 1,270 ms | 1,053 ms |
| ~16.5 KiB (512 repeats) | 0 | 1,264 ms | 1,591 ms |
| ~16.5 KiB (512 repeats) | 5,000 | 2,794 ms | 2,371 ms |

Samples and browser/environment metadata:
[`ordinary`](benchmarks/transcript-f007f101-dev.json),
[`long text`](benchmarks/transcript-f007f101-dev-long.json).
The shared Linux host was not isolated (other builds/browser activity were
present). These dev-profile results cannot establish a regression against the
older release baseline or a production latency budget. No rendering rewrite is
justified by this smoke run. Before choosing virtualization, repeat on matching
release builds with host contention controlled, then profile parsing versus
layout. This harness does not assert focus/caret preservation or scroll anchoring.

Reproduce the long-text case after building the intended bundle:

```bash
uv run --with playwright python scripts/benchmark-transcript.py \
  --build-profile dev --label "current dev, long text" --text-repeat 512 \
  --repeat 3 --output builds/transcript-benchmark-long.json
```

### December 9 long-text and replay measurements

Fixture version 4 checks the focused composer, its unsent draft and selected text after a full window replacement. It also checks that a view initially at the tail returns to the bottom after replay. The typed row, grouping and retained-window checks run on both batches.

Both development builds ran in Chromium 159.0.8154.6 at 1440 × 1000 on the same shared Linux x86-64 host. Each sample used a fresh browser context for hydration and the same page for replay. Each of the 100 messages contained 512 repetitions of the text fixture. Values are medians of three samples in milliseconds.

| Build | Thinking markers | Hydration | Replay | DOM nodes |
|---|---:|---:|---:|---:|
| 95f9f89a | 0 | 1600 | 2470 | 968 |
| 95f9f89a | 5000 | 2069 | 2064 | 972 |
| 769e9fed | 0 | 1341 | 1644 | 968 |
| 769e9fed | 5000 | 2027 | 1943 | 972 |

Five thousand markers add four nodes to the retained transcript. All twelve samples passed the behavior checks. The measured node counts support keeping the existing grouping and 100-message window. Host activity overlapped the measurements, and these development-build timings do not isolate a rendering change or establish production latency. [Baseline samples](benchmarks/transcript-95f9f89a-dev-long.json) · [Main samples](benchmarks/transcript-769e9fed-dev-long.json)
