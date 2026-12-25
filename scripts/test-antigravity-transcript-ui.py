#!/usr/bin/env python3
"""Verify the Antigravity transcript against the built dashboard.

Archived turns load through the messages API and live turns stream over the
session socket, using the provider frame fixtures in
shared/tests/fixtures/provider_frames/antigravity. Each turn must show one
compact thinking row (with the turn's reasoning count once, when reported),
one collapsed card per tool call at its latest state, and a failed call's
error while collapsed, on desktop and phone layouts in Chromium and WebKit.

Run after trunk build with Python Playwright and Chromium/WebKit installed.
All API and websocket traffic is intercepted; no real sessions are changed.
Screenshots go to --screenshots (default: builds/antigravity-transcript).
"""
import argparse
import asyncio
import copy
import functools
import http.server
import json
import threading
from pathlib import Path
from urllib.parse import urlparse

from playwright.async_api import async_playwright, expect

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT/'shared/tests/fixtures/provider_frames/antigravity'
USER, SESSION = [f'00000000-0000-4000-8000-{i:012d}' for i in range(1, 3)]
AT = '2026-12-19T12:00:00'


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path == '/dashboard':
            self.path = '/index.html'
        super().do_GET()

    def log_message(self, *_):
        pass


def fixture(name):
    value = json.loads((FIXTURES/f'{name}.json').read_text())
    return value['frames'] if isinstance(value, dict) else value


def with_count(frames, tokens):
    frames = copy.deepcopy(frames)
    frames[-1]['thinking_tokens'] = tokens
    return frames


def archive_turns():
    """Thinking → reply, the tool turn, then a provider error and a failed command."""
    errors = fixture('errors')
    return (with_count(fixture('thinking_and_reply'), 1439)
            + with_count(fixture('tool_calls_and_results'), 302)
            + errors[:4] + errors[4:])


def stamped(frames, start):
    return [(frame, f'{AT}.{start + index:06d}') for index, frame in enumerate(frames)]


async def exercise(browser, base, device, name, shots):
    context = await browser.new_context(**device, service_workers='block')
    page = await context.new_page()
    errors, sockets = [], []
    registered = asyncio.Event()
    page.on('pageerror', lambda error: errors.append(str(error)))
    session = dict(id=SESSION, user_id=USER, session_key=SESSION, session_name='Antigravity parity',
                   working_directory='/tmp/agcapture', status='active', paused=False,
                   hostname='test-host', agent_type='antigravity', my_role='owner',
                   last_activity=AT, created_at=AT, updated_at=AT)
    frames = archive_turns()
    reply = next(f for f in frames if f.get('source') == 'SOURCE_MODEL'
                 and f.get('target') == 'TARGET_USER' and f.get('text'))
    reply['text'] += '\n[Download ZIP](portal://file/option_b_laser_files.zip)'
    archived = stamped(frames, 1)

    async def api(route):
        path = urlparse(route.request.url).path
        if path == f'/api/sessions/{SESSION}/files/pull':
            assert urlparse(route.request.url).query == 'path=option_b_laser_files.zip'
            await route.fulfill(content_type='application/zip', body=b'fixture bytes')
            return
        if path == '/api/sessions':
            data = dict(sessions=[session])
        elif path == '/api/config':
            data = dict(app_title='Agent Portal', server_version='2.15.1822', protocol_version=1)
        elif path == '/api/auth/me':
            data = dict(id=USER, email='test@example.invalid', name='Test', is_admin=False)
        elif path == '/api/portal-connections':
            data = dict(connections=[])
        elif path.endswith('/messages'):
            data = dict(total=len(archived), messages=[
                dict(role='assistant', content=json.dumps(frame), created_at=at + 'Z',
                     meta=dict(created_at=at)) for frame, at in archived])
        elif path.endswith('/turn-metrics') or path == '/api/metrics/recent':
            data = dict(metrics=[], latest_by_session=[])
        elif path.endswith('/edit-stack'):
            data = dict(items=[])
        elif path == '/api/session-attention':
            data = dict(sessions=[])
        elif path.endswith('/attention'):
            await route.fulfill(status=204)
            return
        elif path == '/api/push/vapid-key':
            await route.fulfill(status=404, body='Not configured')
            return
        elif path == '/api/launchers':
            data = []
        else:
            data = {}
        await route.fulfill(content_type='application/json', body=json.dumps(data))

    async def ws(route):
        def receive(raw):
            frame = json.loads(raw)
            if frame['type'] == 'Hello':
                route.send(json.dumps(dict(type='HelloAck', protocol_version=1, success=True)))
            elif frame['type'] == 'Register':
                sockets.append(route)
                registered.set()
        route.on_message(receive)

    await page.route('**/api/**', api)
    await page.route_web_socket('**/ws/**', ws)
    await page.goto(f'{base}/dashboard?session={SESSION}')

    cards = page.locator('.antigravity-tool')
    thinking = page.locator('.thinking-run, .thinking-pulse-group')
    # Archive: two turns' thinking rows each carry their reported count once.
    await expect(cards).to_have_count(5, timeout=60000)
    await expect(page.locator('[title="~1439 thinking tokens"]')).to_have_count(1)
    await expect(page.locator('[title="~302 thinking tokens"]')).to_have_count(1)
    await expect(page.locator('.thinking-run').first).to_contain_text('thinking completed')
    link = page.get_by_role('link', name='Download ZIP')
    async with page.expect_download() as event:
        await link.click()
    downloaded = await event.value
    assert downloaded.suggested_filename == 'option_b_laser_files.zip'
    assert (await downloaded.path()).read_bytes() == b'fixture bytes'
    for label, summary in [('List directory', 'file:///tmp/agcapture'), ('View file', 'data.txt'),
                           ('Run command', 'ls -la'), ('Edit file', 'main.rs')]:
        card = cards.filter(has=page.locator('.tool-name', has_text=label)).first
        await expect(card.locator('.antigravity-tool-summary')).to_contain_text(summary)
        await expect(card.locator('.codex-cmd-status')).to_have_text('\u2713completed')
        await expect(card.locator('.antigravity-tool-body')).to_be_hidden()
    failed = page.locator('.antigravity-tool.failed')
    await expect(failed).to_have_count(1)
    await expect(failed.locator('.codex-cmd-status')).to_contain_text('exit 1')
    await expect(failed.locator('.antigravity-tool-error')).to_be_visible()
    await expect(failed.locator('.antigravity-tool-error')).to_have_text('command exited with status 1')
    await expect(page.locator('.antigravity-failure')).to_have_count(1)
    await expect(page.locator('.antigravity-tool .codex-cmd-status.running')).to_have_count(0)
    # The prompt echo never renders as a reply.
    await expect(page.locator('.antigravity-text', has_text='List the files in this directory')).to_have_count(0)

    # Expanding a card shows its full arguments; output lives in the command card.
    listing = cards.filter(has=page.locator('.tool-name', has_text='List directory')).first
    group = page.locator('.antigravity-action-group').first
    await expect(group.locator(':scope > summary')).to_have_text('2 reads')
    await expect(listing).to_be_hidden()
    await group.locator(':scope > summary').click()
    await expect(listing).to_be_visible()
    await listing.locator('summary').click()
    await expect(listing.locator('.antigravity-tool-body')).to_be_visible()
    await expect(listing.locator('.antigravity-tool-body')).to_contain_text('README.md')
    await failed.locator('summary').click()
    await expect(failed.locator('.command-result-output')).to_contain_text('did not match any packages')

    # Nothing in the transcript scrolls sideways on either layout.
    overflow = await page.locator('.session-view-messages').evaluate(
        '(el) => el.scrollWidth - el.clientWidth')
    assert overflow <= 1, f'{name}: transcript overflows by {overflow}px'
    await page.screenshot(path=str(shots/f'{name}-archive.png'), full_page=False)

    # Live: a new turn streams in place over the session socket.
    await asyncio.wait_for(registered.wait(), timeout=30)
    live = stamped(fixture('tool_calls_and_results'), 500)
    trajectory = 'live-turn'

    def send(frame, at):
        frame = copy.deepcopy(frame)
        if 'trajectory_id' in frame:
            frame['trajectory_id'] = trajectory
        sockets[-1].send(json.dumps(dict(type='ClaudeOutput', content=frame, agent_type='antigravity',
                                         meta=dict(created_at=at))))

    thinking_step = copy.deepcopy(fixture('thinking_and_reply')[0])
    thinking_step['step_index'] = 0
    before = await cards.count()
    send(thinking_step, f'{AT}.000400')
    live_thinking = page.locator('.thinking-run').last
    await expect(live_thinking).to_contain_text('Analyzing Available Tools', use_inner_text=False)
    await expect(live_thinking).not_to_contain_text('thinking completed')
    active, done = live[1], live[2]
    send(*active)
    await expect(cards).to_have_count(before + 1, timeout=10000)
    await expect(cards.last.locator('.codex-cmd-status.running')).to_be_visible()
    await expect(live_thinking).to_contain_text('thinking completed')
    await page.screenshot(path=str(shots/f'{name}-live-running.png'), full_page=False)
    send(*done)
    await expect(cards).to_have_count(before + 1)
    await expect(cards.last.locator('.codex-cmd-status')).to_have_text('\u2713completed')
    send(dict(type='antigravity_turn_completed', model='gemini-3-flash-preview',
              stop_reason='STOP_REASON_END_TURN', is_error=False, thinking_tokens=121), f'{AT}.000600')
    await expect(page.locator('[title="~121 thinking tokens"]')).to_have_count(1, timeout=10000)
    await page.screenshot(path=str(shots/f'{name}-live-done.png'), full_page=False)
    assert not errors, errors
    await context.close()
    print(f'PASS {name}: archive turns, counts once, compact cards, collapsed failure, live in place')


async def main(selected, shots):
    shots.mkdir(parents=True, exist_ok=True)
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Handler, directory=str(ROOT/'frontend/dist')))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        async with async_playwright() as p:
            matrix = [
                ('chromium-desktop', p.chromium, dict(viewport=dict(width=1440, height=900))),
                ('chromium-pixel7', p.chromium, p.devices['Pixel 7']),
                ('webkit-desktop', p.webkit, dict(viewport=dict(width=1440, height=900))),
                ('webkit-iphone13', p.webkit, p.devices['iPhone 13']),
            ]
            for name, engine, device in matrix:
                if selected != 'all' and not name.startswith(selected):
                    continue
                browser = await engine.launch()
                await exercise(browser, f'http://127.0.0.1:{server.server_port}', device, name, shots)
                await browser.close()
    finally:
        server.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--browser', choices=['all', 'chromium', 'webkit'], default='all')
    parser.add_argument('--screenshots', type=Path, default=ROOT/'builds/antigravity-transcript')
    args = parser.parse_args()
    asyncio.run(main(args.browser, args.screenshots))
