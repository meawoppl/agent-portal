#!/usr/bin/env python3
"""Exercise settings reorganization against the built WASM app and API fixtures.

Run after `cd frontend && trunk build` with Python Playwright and Chromium.
No real sessions are mutated.
"""
import asyncio
import functools
import http.server
import json
from pathlib import Path
import threading
from urllib.parse import urlparse
from playwright.async_api import async_playwright, expect

ROOT = Path(__file__).resolve().parents[1]
USER = "00000000-0000-4000-8000-000000000001"
SESSION = "00000000-0000-4000-8000-000000000002"
SECOND = "00000000-0000-4000-8000-000000000003"


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path in ("/dashboard", "/admin", "/history", "/settings"):
            self.path = "/index.html"
        super().do_GET()

    def log_message(self, *_args):
        pass


async def main():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=str(ROOT / "frontend/dist")))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    session = dict(id=SESSION, user_id=USER, session_key=SESSION, session_name="Build site",
                   working_directory="/home/test/site", status="active", paused=False,
                   hostname="test-host", agent_type="codex", my_role="owner",
                   last_activity="2026-10-21T00:00:00", created_at="2026-10-21T00:00:00", updated_at="2026-10-21T00:00:00")
    other = dict(session, id=SECOND, session_key=SECOND, session_name="No forward", working_directory="/home/test/other")
    viewer = dict(session, id="00000000-0000-4000-8000-000000000004",
                  session_name="Read-only session", working_directory="/home/test/viewer", my_role="viewer")
    scheduled = dict(session, id="00000000-0000-4000-8000-000000000005",
                     session_name="Scheduled run", working_directory="/home/test/scheduled", scheduled_task_id=SECOND)
    forward = dict(session_id=SESSION, session_name="Build site", port=8080, url="https://example.invalid/", public=False,
                   connections=[dict(stream_id=SECOND, port=8080, transport="binary", opened_at="2026-10-21T00:00:00Z")])
    state = dict(fail_patch=False, fail_fetch=False)
    requests = []
    webhook = dict(enabled=False, target_session_id=None, webhook_url=None,
                   last_test_at=None, last_delivery_at=None, last_error=None)
    pebble_url = f"{base}/api/hooks/pebble/fixture"

    async def api(route):
        path = urlparse(route.request.url).path
        requests.append((route.request.method, path))
        if route.request.method == "PATCH":
            assert path == f"/api/sessions/{SESSION}/forwards/public"
            if state["fail_patch"]:
                await route.fulfill(status=500, body="Failed")
                return
            forward["public"] = route.request.post_data_json["public"]
            await route.fulfill(status=204)
            return
        if path == "/api/auth/me":
            data = dict(id=USER, email="test@example.invalid", name="Test user", is_admin=True)
        elif path == "/api/config":
            data = dict(app_title="Portal", server_version="test", archive_enabled=True)
        elif path == "/api/history/sessions":
            data = dict(sessions=[dict(user_id=USER, session_id=SESSION, session_name="Saved transcript",
                                       agent_type="codex", hostname="fixture", working_directory="/fixture")],
                        is_admin=True, total=1)
        elif path == "/api/pebble":
            issued = None
            if route.request.method == "PUT":
                body = route.request.post_data_json
                assert body["target_session_id"] in (SESSION, SECOND)
                if not webhook["webhook_url"]:
                    issued = "fixture-secret"
                webhook.update(**body, webhook_url=pebble_url)
            data = dict(webhook, signing_secret=issued)
        elif path == "/api/pebble/rotate":
            assert route.request.method == "POST"
            data = dict(webhook, signing_secret="rotated-secret")
        elif path == "/api/sessions":
            data = dict(sessions=[session, other, viewer, scheduled])
        elif path == "/api/forwards":
            if state["fail_fetch"]:
                await route.fulfill(status=500, body="Unavailable")
                return
            data = dict(forwards=[forward])
        elif path == "/api/settings/identities":
            data = dict(identities=[])
        elif path == "/api/portal-connections":
            data = dict(connections=[])
        else:
            data = {}
        await route.fulfill(content_type="application/json", body=json.dumps(data))

    try:
        async with async_playwright() as p:
            browser = await p.chromium.launch(headless=True)
            for width in (1440, 820, 390):
                forward["public"] = False
                state.update(fail_patch=False, fail_fetch=False)
                page = await browser.new_page(viewport=dict(width=width, height=1000))
                errors = []
                page.on("pageerror", lambda e: errors.append(str(e)))
                await page.route("**/api/**", api)
                await page.goto(f"{base}/settings")
                tabs = page.get_by_role("navigation", name="Settings", exact=True)
                picker = tabs.get_by_role("combobox", name="Settings section")
                groups = ["Personal", "Workspace", "Connections", "Access"]
                if width <= 768:
                    await expect(picker).to_be_visible()
                    assert await picker.locator("optgroup").evaluate_all("(items) => items.map(i => i.label)") == groups
                else:
                    await expect(tabs.get_by_role("heading")).to_have_text(groups)
                    await expect(tabs.get_by_role("link")).to_have_count(12)
                async def choose(label):
                    if width <= 768:
                        slug = label.lower().replace(" ", "-")
                        await picker.select_option(slug)
                    else:
                        await tabs.get_by_role("link", name=label).click()
                async def expect_themed_field(field):
                    await expect(field).to_be_visible()
                    style = await field.evaluate("""el => {
                        const css = getComputedStyle(el);
                        const sample = document.createElement('span');
                        el.parentNode.append(sample);
                        sample.style.color = 'var(--bg-darker)';
                        const surface = getComputedStyle(sample).color;
                        sample.style.color = 'var(--text-primary)';
                        const text = getComputedStyle(sample).color;
                        sample.remove();
                        return [css.backgroundColor === surface, css.color === text];
                    }""")
                    assert all(style), f"Unthemed settings field at {width}px: {style}"
                await choose("Linked portals")
                await expect_themed_field(page.get_by_label("Portal origin"))
                # Pebble settings use the same destination in the sidebar and phone picker.
                if width <= 768:
                    await picker.select_option("pebble")
                else:
                    await choose("Pebble Index")
                target = page.get_by_label("Target session")
                enable = page.get_by_role("button", name="Enable webhook")
                await expect_themed_field(target)
                await expect(enable).to_be_disabled()
                await expect(target.locator("option").filter(has_text="Read-only session")).to_have_count(0)
                await expect(target.locator("option").filter(has_text="Scheduled run")).to_have_count(0)
                await target.select_option(SESSION)
                await enable.click()
                await expect(page.get_by_label("Webhook URL", exact=True)).to_have_value(pebble_url)
                await expect(page.locator("#pebble-secret")).to_have_value("fixture-secret")
                await expect_themed_field(page.get_by_label("Webhook URL", exact=True))
                await expect_themed_field(page.locator("#pebble-secret"))
                await page.get_by_role("button", name="Show", exact=True).click()
                await expect(page.locator("#pebble-secret")).to_have_attribute("type", "text")
                await page.get_by_role("button", name="Hide", exact=True).click()
                await target.select_option(SECOND)
                await page.get_by_role("button", name="Save target").click()
                await expect(page.get_by_role("button", name="Save target")).to_have_count(0)
                assert webhook["target_session_id"] == SECOND
                await page.get_by_role("button", name="Replace signing secret").click()
                await page.get_by_role("button", name="Replace secret", exact=True).click()
                await expect(page.locator("#pebble-secret")).to_have_value("rotated-secret")
                await page.reload()
                await expect(target).to_have_value(SECOND)
                await expect(page.locator("#pebble-secret")).to_have_count(0)
                await page.get_by_role("button", name="Disable webhook").click()
                await expect(enable).to_be_visible()
                assert not webhook["enabled"] and webhook["target_session_id"] == SECOND
                webhook.update(enabled=False, target_session_id=None, webhook_url=None)
                for removed in ("Sounds", "Forwarding", "Health Timer"):
                    await expect(tabs.get_by_role("link", name=removed, exact=True)).to_have_count(0)
                await choose("Sessions")
                await expect(page.get_by_role("columnheader", name="Forwards", exact=True)).to_be_visible()
                row = page.locator(".session-row").filter(has_text="/home/test/site")
                await expect(row.locator(".forwarding-url")).to_have_attribute("href", forward["url"])
                await expect(page.locator(".session-row").filter(has_text="/home/test/other").locator(".session-forwards")).to_have_text("—")
                toggle = row.get_by_role("checkbox", name="Public forward for Build site")
                await toggle.click()
                await expect(toggle).to_be_checked()
                await expect(row.locator(".forwarding-badge")).to_have_text("Public")
                state["fail_patch"] = True
                await toggle.click()
                await expect(row.get_by_role("alert")).to_contain_text("Could not change")
                await expect(toggle).to_be_checked()
                await row.locator("summary").click()
                await expect(row.locator(".forwarding-connections li")).to_contain_text("binary")
                state["fail_fetch"] = True
                await page.get_by_role("button", name="Refresh sessions and forwards").click()
                await expect(page.get_by_role("alert").filter(has_text="Could not refresh")).to_be_visible()
                state.update(fail_patch=False, fail_fetch=False)
                await page.get_by_role("button", name="Refresh sessions and forwards").click()
                await expect(page.get_by_role("alert")).to_have_count(0)
                await row.locator(".session-forwards").scroll_into_view_if_needed()
                await page.screenshot(path=str(ROOT / f"builds/settings-sessions-{width}.png"))
                await choose("Appearance")
                await expect(page.get_by_role("heading", name="Health timer", exact=True)).to_be_visible()
                interval = page.get_by_label("Reminder interval")
                await interval.fill("45")
                await interval.press("Tab")
                await page.get_by_label("Reminder message").fill("Stretch and rest your eyes")
                timer = page.locator(".health-settings-section")
                await timer.get_by_role("button", name="Disabled").click()
                await expect(timer.get_by_role("button", name="Enabled")).to_have_attribute("aria-pressed", "true")
                await page.reload()
                assert urlparse(page.url).query == "tab=appearance"
                await expect(page.get_by_role("heading", name="Appearance", exact=True)).to_be_visible()
                await page.go_back()
                await expect(page.get_by_role("columnheader", name="Forwards", exact=True)).to_be_visible()
                if width <= 768:
                    await expect(picker).to_have_value("sessions")
                await page.go_forward()
                if width <= 768:
                    await expect(picker).to_have_value("appearance")
                await expect(page.get_by_label("Reminder interval")).to_have_value("45")
                await expect(page.get_by_label("Reminder message")).to_have_value("Stretch and rest your eyes")
                await expect(page.locator(".health-settings-section button")).to_have_attribute("aria-pressed", "true")
                await page.locator(".health-settings-section").scroll_into_view_if_needed()
                await page.screenshot(path=str(ROOT / f"builds/settings-appearance-{width}.png"))
                await page.goto(f"{base}/settings?tab=plugins")
                if width <= 768:
                    await expect(picker).to_have_value("plugins")
                else:
                    await expect(tabs.get_by_role("link", name="Plugins")).to_have_attribute("aria-current", "page")
                await page.goto(f"{base}/settings?tab=unknown")
                await expect(page.get_by_role("heading", name="Login methods")).to_be_visible()
                assert not errors, errors
                await page.close()
            page = await browser.new_page(viewport=dict(width=1440, height=900))
            await page.route("**/api/**", api)
            await page.goto(f"{base}/dashboard")
            settings = page.get_by_role("button", name="Settings", exact=True)
            await expect(settings).to_be_visible()
            await settings.evaluate("(button) => window.originalSettingsButton = button")
            await settings.click()
            await expect(page).to_have_url(f"{base}/settings")
            await page.get_by_role("link", name="Appearance").click()
            await page.go_back()
            await expect(page.get_by_role("link", name="Account")).to_have_attribute("aria-current", "page")
            await page.go_back()
            await expect(page).to_have_url(f"{base}/dashboard")
            await page.go_forward()
            await page.go_forward()
            await expect(page.get_by_role("link", name="Appearance")).to_have_attribute("aria-current", "page")
            await page.get_by_role("button", name="< Back", exact=True).click()
            await expect(page).to_have_url(f"{base}/dashboard")
            await page.get_by_role("button", name="History", exact=True).click()
            await page.get_by_role("link", name="Saved transcript").click()
            await expect(page).to_have_url(f"{base}/history/{USER}/{SESSION}")
            await page.go_back()
            await expect(page.get_by_role("link", name="Saved transcript")).to_be_visible()
            await page.go_back()
            await page.get_by_role("button", name="Admin", exact=True).click()
            await page.get_by_role("button", name="Audit log").click()
            await expect(page).to_have_url(f"{base}/admin?tab=audit")
            await page.go_back()
            await expect(page.get_by_role("button", name="Overview")).to_have_class("tab-btn active")
            await page.go_back()
            assert await settings.evaluate("(button) => window.originalSettingsButton === button")
            await page.close()
            await browser.close()
        assert not any(path == "/api/settings/sound" for _, path in requests)
        print("PASS: settings navigation, forward controls/errors, connection details, and persisted health timer at desktop/phone widths")
    finally:
        server.shutdown()


if __name__ == "__main__":
    (ROOT / "builds").mkdir(exist_ok=True)
    asyncio.run(main())
