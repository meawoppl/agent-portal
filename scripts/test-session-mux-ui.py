#!/usr/bin/env python3
"""Verify session views multiplexed over the portal's user socket.

Against a backend that acknowledges `session-subscriptions.v1`, the open
session must subscribe over the one user `/ws/client` socket rather than open
its own. Replay and live frames that carry the same persisted row must render
it once, in either order. Input goes out inside the subscription envelope, a
reconnect resubscribes under a fresh id, and frames addressed to a finished
subscription are ignored. Against a backend that does not acknowledge the
capability (a mixed release), the view falls back to its own registered socket.

Run after trunk build with Python Playwright and Chromium/WebKit installed.
All API and websocket traffic is intercepted; no real sessions are changed.
"""
import argparse
import asyncio
import functools
import http.server
import json
import threading
from pathlib import Path
from urllib.parse import urlparse

from playwright.async_api import async_playwright, expect

ROOT = Path(__file__).resolve().parents[1]
USER, A = [f'00000000-0000-4000-8000-{i:012d}' for i in range(1, 3)]
AT = '2026-10-01T12:00:00'
MUX = 'session-subscriptions.v1'


class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path == '/dashboard':
            self.path = '/index.html'
        super().do_GET()

    def log_message(self, *_):
        pass


def reply(text, second):
    """A persisted assistant row and its server timestamp."""
    content = dict(type='assistant', session_id=A, uuid=f'row-{second}', message=dict(
        id=f'msg_{second}', role='assistant', model='claude-sonnet-4-5', stop_reason='end_turn',
        content=[dict(type='text', text=text)]))
    return content, dict(created_at=f'{AT}.{second:06d}')


def live(row):
    content, meta = row
    return dict(type='ClaudeOutput', content=content, agent_type='claude', meta=meta)


def replay(*rows):
    return dict(type='HistoryBatch', entries=[dict(content=c, meta=m) for c, m in rows],
                last_created_at=rows[-1][1]['created_at'] + 'Z')


class Fixture:
    def __init__(self, page, multiplexed):
        self.page, self.multiplexed = page, multiplexed
        self.errors, self.sockets, self.frames = [], [], []
        self.history_reads = 0
        self.arrived = asyncio.Condition()
        page.on('pageerror', lambda error: self.errors.append(str(error)))

    async def install(self):
        session = dict(id=A, user_id=USER, session_key=A, session_name='Muxed',
                       working_directory='/work/project', status='active', paused=False,
                       hostname='test-host', agent_type='claude', my_role='owner',
                       last_activity=AT, created_at=AT, updated_at=AT)

        async def api(route):
            path = urlparse(route.request.url).path
            if path == '/api/sessions':
                data = dict(sessions=[session])
            elif path == '/api/config':
                data = dict(app_title='Agent Portal', server_version='2.15.1822', protocol_version=1)
            elif path == '/api/auth/me':
                data = dict(id=USER, email='test@example.invalid', name='Test', is_admin=False)
            elif path == '/api/portal-connections':
                data = dict(connections=[])
            elif path.endswith('/messages'):
                self.history_reads += 1
                data = dict(messages=[], total=0)
            elif path.endswith('/turn-metrics') or path == '/api/metrics/recent':
                data = dict(metrics=[], latest_by_session=[])
            elif path.endswith('/edit-stack'):
                data = dict(items=[])
            elif path == '/api/session-attention':
                data = dict(sessions=[])
            elif path.endswith('/attention'):
                await route.fulfill(status=204)
                return
            elif path in ('/api/launchers',):
                data = []
            else:
                data = {}
            await route.fulfill(content_type='application/json', body=json.dumps(data))

        async def ws(route):
            self.sockets.append(route)

            def receive(raw):
                frame = json.loads(raw)
                if frame['type'] == 'Hello':
                    caps = [MUX] if self.multiplexed and MUX in frame.get('capabilities', []) else []
                    route.send(json.dumps(dict(type='HelloAck', protocol_version=1, success=True,
                                               capabilities=caps)))
                self.frames.append((route, frame))
                asyncio.ensure_future(self.notify())
            route.on_message(receive)

        await self.page.route('**/api/**', api)
        await self.page.route_web_socket('**/ws/**', ws)

    async def notify(self):
        async with self.arrived:
            self.arrived.notify_all()

    async def expect_frame(self, match, after=0, timeout=30):
        """The first frame after index `after` for which `match` holds."""
        async def found():
            async with self.arrived:
                while True:
                    for index, (route, frame) in enumerate(self.frames[after:], after):
                        if match(frame):
                            return index, route, frame
                    await self.arrived.wait()
        return await asyncio.wait_for(found(), timeout)


def wrapped(subscription_id, message):
    return json.dumps(dict(type='Session', subscription_id=subscription_id, message=message))


async def multiplexed(browser, base, name):
    context = await browser.new_context(viewport=dict(width=1440, height=900), service_workers='block')
    page = await context.new_page()
    fx = Fixture(page, multiplexed=True)
    await fx.install()
    text = lambda t: page.locator('.assistant-text').filter(has_text=t)
    await page.goto(f'{base}/dashboard?session={A}')

    index, user, subscribe = await fx.expect_frame(lambda f: f['type'] == 'Subscribe')
    assert subscribe['session_id'] == A, subscribe
    assert not subscribe.get('resuming'), subscribe
    first = subscribe['subscription_id']
    user.send(json.dumps(dict(type='Subscribed', subscription_id=first)))

    # Replay, then the newest replayed row again live: rendered once.
    early, overlap = reply('Replayed before the overlap', 1), reply('Overlapping reply', 2)
    user.send(wrapped(first, replay(early, overlap)))
    user.send(wrapped(first, live(overlap)))
    # Live first, then the same row inside a replay batch: rendered once.
    racing = reply('Live before its replay', 3)
    user.send(wrapped(first, live(racing)))
    user.send(wrapped(first, replay(overlap, racing)))
    for t in ('Replayed before the overlap', 'Overlapping reply', 'Live before its replay'):
        await expect(text(t)).to_have_count(1, timeout=30000)

    # An overlap larger than the render budget: rows trimmed from view must
    # not come back, after newer rows, when the replay carries them again.
    burst = [reply(f'Burst row {n:03d}', 1000 + n) for n in range(300)]
    for row in burst:
        user.send(wrapped(first, live(row)))
    await expect(text('Burst row 299')).to_have_count(1, timeout=30000)
    user.send(wrapped(first, replay(*burst, reply('After the burst', 2000))))
    await expect(text('After the burst')).to_have_count(1, timeout=30000)
    await expect(text('Burst row 299')).to_have_count(1)
    for n in (0, 150):
        await expect(text(f'Burst row {n:03d}')).to_have_count(0)

    # A truncated replay is an authoritative replacement window: it may
    # rebuild from rows seen live before, and what it omits is gone.
    user.send(wrapped(first, replay(*burst[:5]) | dict(truncated=True)))
    await expect(text('Burst row 000')).to_have_count(1, timeout=10000)
    await expect(text('Burst row 004')).to_have_count(1)
    await expect(text('Burst row 299')).to_have_count(0)
    await expect(text('After the burst')).to_have_count(0)

    # The session view has no socket of its own.
    assert len(fx.sockets) == 1, f'{len(fx.sockets)} sockets for one portal'
    assert not any(f['type'] == 'Register' for _, f in fx.frames), 'registered a per-session socket'

    composer = page.locator('textarea.message-input')
    await expect(composer).to_be_enabled(timeout=10000)
    await composer.fill('Sent through the envelope')
    await composer.press('Enter')
    _, route, sent = await fx.expect_frame(lambda f: f['type'] == 'Session', after=index)
    assert route is user, 'input left on another socket'
    assert sent['subscription_id'] == first, sent
    assert sent['message']['type'] == 'ClaudeInput', sent

    # Reconnect: a fresh subscription that resumes after the newest row.
    mark = len(fx.frames)
    await user.close(code=1001, reason='fixture disconnect')
    _, user, again = await fx.expect_frame(lambda f: f['type'] == 'Subscribe', after=mark)
    second = again['subscription_id']
    assert second != first, 'resubscribed under the old id'
    assert again['session_id'] == A and again.get('resuming'), again
    assert again.get('replay_after'), again
    user.send(json.dumps(dict(type='Subscribed', subscription_id=second)))

    # Frames for the finished subscription are not routed into the view.
    user.send(wrapped(first, live(reply('Addressed to a closed subscription', 9))))
    user.send(wrapped(second, live(reply('After the reconnect', 10))))
    await expect(text('After the reconnect')).to_have_count(1, timeout=10000)
    await expect(text('Addressed to a closed subscription')).to_have_count(0)
    assert len(fx.sockets) == 2, f'{len(fx.sockets)} sockets after one reconnect'
    assert not fx.errors, fx.errors
    await context.close()
    print(f'PASS {name}: one socket, overlap rendered once, enveloped input, fresh resubscribe, isolation')


async def mixed_release(browser, base, name):
    context = await browser.new_context(viewport=dict(width=1440, height=900), service_workers='block')
    page = await context.new_page()
    fx = Fixture(page, multiplexed=False)
    await fx.install()
    await page.goto(f'{base}/dashboard?session={A}')

    _, own, register = await fx.expect_frame(lambda f: f['type'] == 'Register')
    assert register['session_id'] == A, register
    own.send(json.dumps(live(reply('Over the per-session socket', 1))))
    await expect(page.locator('.assistant-text').filter(has_text='Over the per-session socket')) \
        .to_have_count(1, timeout=30000)
    assert not any(f['type'] == 'Subscribe' for _, f in fx.frames), 'subscribed without the capability'
    assert len(fx.sockets) == 2, f'{len(fx.sockets)} sockets: want the user socket plus one session socket'
    assert not fx.errors, fx.errors
    await context.close()
    print(f'PASS {name}: falls back to a per-session socket without the capability')


async def suspended_tab(browser, base, name, mux):
    context = await browser.new_context(service_workers='block')
    page = await context.new_page()
    fx = Fixture(page, multiplexed=mux)
    await fx.install()
    await page.goto(f'{base}/dashboard?session={A}')
    command = 'Subscribe' if mux else 'Register'
    _, socket, sub = await fx.expect_frame(lambda f: f['type'] == command)
    if mux:
        socket.send(json.dumps(dict(type='Subscribed', subscription_id=sub['subscription_id'])))
    row = live(reply('Before the browser slept', 1))
    socket.send(wrapped(sub['subscription_id'], row) if mux else json.dumps(row))
    text = page.locator('.assistant-text').filter(has_text='Before the browser slept')
    await expect(text).to_have_count(1)
    draft = page.locator('textarea.message-input')
    await draft.fill('Unsent draft')
    for delay, long_sleep in [(60_000, False), (600_000, True)]:
        mark = len(fx.frames)
        reads = fx.history_reads
        # Leave the socket open: no error/close event to trigger normal retries.
        await page.evaluate("""delay => {
            window.dispatchEvent(new Event('pagehide'));
            const before = Date.now.bind(Date);
            Date.now = () => before() + delay;
            window.dispatchEvent(new Event('pageshow'));
            window.dispatchEvent(new Event('focus'));
        }""", delay)
        _, replacement, sub = await fx.expect_frame(lambda f: f['type'] == command, after=mark)
        assert replacement is not socket
        socket = replacement
        if mux:
            socket.send(json.dumps(dict(type='Subscribed', subscription_id=sub['subscription_id'])))
        assert fx.history_reads == reads + int(long_sleep)
        assert bool(sub.get('replay_after')) != long_sleep
        await expect(text).to_have_count(0 if long_sleep else 1)
        await expect(draft).to_have_value('Unsent draft')
    assert not fx.errors, fx.errors
    await context.close()
    print(f'PASS {name}: short and long suspended-tab recovery, mux={mux}')


async def main(selected):
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Handler, directory=str(ROOT/'frontend/dist')))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        async with async_playwright() as p:
            for name, engine in [('chromium', p.chromium), ('webkit', p.webkit)]:
                if selected not in ('all', name):
                    continue
                browser = await engine.launch()
                base = f'http://127.0.0.1:{server.server_port}'
                await multiplexed(browser, base, name)
                await mixed_release(browser, base, name)
                for mux in (True, False):
                    await suspended_tab(browser, base, name, mux)
                await browser.close()
    finally:
        server.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--browser', choices=['all', 'chromium', 'webkit'], default='all')
    asyncio.run(main(parser.parse_args().browser))
