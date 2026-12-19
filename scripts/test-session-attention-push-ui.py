#!/usr/bin/env python3
"""Verify pushed attention snapshots against the built dashboard.

The fixture's user socket pushes `SessionAttention` snapshots, while
`GET /api/session-attention` answers with deliberately stale rows. The page
must show the pushed state, must not poll while the socket is live, must fall
back to polling once the socket drops, and must take a fresh snapshot after it
reconnects.

Run after trunk build with Python Playwright and Chromium/WebKit installed.
All API and websocket traffic is intercepted; no real sessions are changed.
"""
import argparse
import asyncio
import functools
import http.server
import json
import re
import threading
from pathlib import Path
from urllib.parse import urlparse

from playwright.async_api import async_playwright, expect

ROOT = Path(__file__).resolve().parents[1]
USER, A, B, C, REPLY = [f'00000000-0000-4000-8000-{i:012d}' for i in range(1, 6)]
AT = '2026-10-01T12:00:00.000001'
AWAITING = re.compile(r'\bawaiting\b')
CAPABILITY = 'session-attention.push.v1'


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path == '/dashboard':
            self.path = '/index.html'
        super().do_GET()

    def log_message(self, *_):
        pass


def row(id, **changes):
    return dict(session_id=id, reply_id=None, reply_at=None, preview='', unread=False,
                needs_approval=False, working=False, connected=True, muted=False) | changes


async def exercise(browser, base, name):
    context = await browser.new_context(viewport=dict(width=1440, height=900), service_workers='block')
    page = await context.new_page()
    errors, polls, user_sockets = [], [], []
    hellos = asyncio.Event()
    # Cleared to hold back the snapshot a reconnecting socket would get.
    snapshot_on_hello = [True]
    page.on('pageerror', lambda error: errors.append(str(error)))
    sessions = [dict(id=id, user_id=USER, session_key=id, session_name=label,
                     working_directory='/work/project', status='active', paused=False,
                     hostname='test-host', agent_type='codex', my_role='owner',
                     last_activity=AT, created_at=AT, updated_at=AT)
                for id, label in [(A, 'Current work'), (B, 'Second'), (C, 'Has a reply')]]
    # What the socket pushes. The REST feed always says nothing needs anyone.
    pushed = {A: row(A), B: row(B), C: row(C, reply_id=REPLY, reply_at=AT + 'Z',
                                              preview='Done', unread=True)}

    async def api(route):
        path = urlparse(route.request.url).path
        if path == '/api/session-attention':
            polls.append(path)
            data = dict(sessions=[row(id) for id in (A, B, C)])
        elif path.endswith('/attention'):
            await route.fulfill(status=204)
            return
        elif path == '/api/sessions':
            data = dict(sessions=sessions)
        elif path == '/api/config':
            data = dict(app_title='Agent Portal', server_version='2.15.1822', protocol_version=1)
        elif path == '/api/auth/me':
            data = dict(id=USER, email='test@example.invalid', name='Test', is_admin=False)
        elif path == '/api/portal-connections':
            data = dict(connections=[])
        elif path == '/api/agent/sessions':
            data = dict(sessions=[])
        elif path.endswith('/messages'):
            data = dict(messages=[], total=0)
        elif path.endswith('/turn-metrics') or path == '/api/metrics/recent':
            data = dict(metrics=[], latest_by_session=[])
        elif path.endswith('/edit-stack'):
            data = dict(items=[])
        elif path == '/api/launchers':
            data = []
        else:
            data = {}
        await route.fulfill(content_type='application/json', body=json.dumps(data))

    def snapshot():
        return json.dumps(dict(type='SessionAttention', sessions=list(pushed.values())))

    async def ws(route):
        def receive(raw):
            message = json.loads(raw)
            if message['type'] != 'Hello':
                return
            route.send(json.dumps(dict(type='HelloAck', protocol_version=1, success=True)))
            if CAPABILITY in message.get('capabilities', []):
                user_sockets.append(route)
                if snapshot_on_hello[0]:
                    route.send(snapshot())
                hellos.set()
        route.on_message(receive)

    await page.route('**/api/**', api)
    await page.route_web_socket('**/ws/**', ws)
    pill = lambda id: page.locator(f'.session-pill[data-session-key="0/{id}"]')
    await page.goto(f'{base}/dashboard?session={A}')
    await expect(page.locator('.session-pill')).to_have_count(3, timeout=60000)

    # The snapshot sent after Hello wins over the stale REST feed.
    await asyncio.wait_for(hellos.wait(), timeout=30)
    await expect(pill(C)).to_have_class(AWAITING, timeout=10000)
    await expect(pill(B)).not_to_have_class(AWAITING)

    # While the socket is live, nothing polls. Two 3 s ticks would show up.
    settled = len(polls)
    await page.wait_for_timeout(7000)
    assert len(polls) == settled, f'polled {len(polls) - settled} times while live'
    await expect(pill(C)).to_have_class(AWAITING)

    # A change arrives as a push, without waiting for a poll.
    pushed[B] = row(B, needs_approval=True)
    user_sockets[-1].send(snapshot())
    await expect(pill(B)).to_have_class(AWAITING, timeout=2000)

    # Dropping the socket drops its snapshot, so the page polls the (stale)
    # REST feed until the reconnected socket sends a new one ...
    hellos.clear()
    snapshot_on_hello[0] = False
    await user_sockets[-1].close(code=1001, reason='fixture disconnect')
    await asyncio.wait_for(hellos.wait(), timeout=30)
    await expect(pill(C)).not_to_have_class(AWAITING, timeout=15000)
    assert len(polls) > settled, 'a socket without a snapshot must fall back to polling'

    # ... and once it does, the pushed state is restored and polling stops.
    user_sockets[-1].send(snapshot())
    await expect(pill(C)).to_have_class(AWAITING, timeout=2000)
    await expect(pill(B)).to_have_class(AWAITING)
    assert not errors, errors
    await context.close()
    print(f'PASS {name}: snapshot on hello, no polling while live, live change, fallback, resync')


async def main(selected):
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Handler, directory=str(ROOT/'frontend/dist')))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        async with async_playwright() as p:
            for name, engine in [('chromium', p.chromium), ('webkit', p.webkit)]:
                if selected not in ('all', name):
                    continue
                browser = await engine.launch()
                await exercise(browser, f'http://127.0.0.1:{server.server_port}', name)
                await browser.close()
    finally:
        server.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--browser', choices=['all', 'chromium', 'webkit'], default='all')
    asyncio.run(main(parser.parse_args().browser))
