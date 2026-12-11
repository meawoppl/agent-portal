#!/usr/bin/env python3
"""Exercise the built UI with cross-session API fixtures in Chromium and WebKit.

Run after `trunk build` with Playwright installed. No real sessions are mutated.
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
USER = '00000000-0000-4000-8000-000000000001'
A = '00000000-0000-4000-8000-000000000002'
B = '00000000-0000-4000-8000-000000000003'
C = '00000000-0000-4000-8000-000000000004'
REPLY = '00000000-0000-4000-8000-000000000005'
RETAINED_REPLY = '00000000-0000-4000-8000-000000000006'
NEWER_REPLY = '00000000-0000-4000-8000-000000000007'
AT = '2026-10-31T19:00:00.000001'

class Handler(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path in ('/dashboard', '/settings'):
            self.path = '/index.html'
        super().do_GET()
    def log_message(self, *_):
        pass

async def exercise(browser, base, device, name, groups_only):
    context = await browser.new_context(**device, service_workers='block')
    page = await context.new_page()
    errors, fetched, updates = [], [], []
    pruned = False
    fail_ack = False
    replace_before_ack = False
    page.on('pageerror', lambda error: errors.append(f'{error}\n{error.stack}'))
    sessions = [dict(id=id, user_id=USER, session_key=id, session_name=label,
                     working_directory='/work/project', status='active', paused=False,
                     hostname='test-host', agent_type='codex', my_role='owner',
                     last_activity=AT, created_at=AT, updated_at=AT)
                for id, label in [(A, 'Portal dev'), (B, 'AstroPIC'), (C, 'Alignment Tools')]]
    rows = {id: dict(session_id=id, reply_id=None, reply_at=None, preview='', unread=False,
                    needs_approval=False, working=False, connected=True, muted=False)
            for id in (A, B, C)}
    rows[A]['working'] = groups_only
    rows[B].update(working=not groups_only, needs_approval=groups_only)
    rows[C].update(needs_approval=True)
    async def api(route):
        nonlocal replace_before_ack
        path = urlparse(route.request.url).path
        if path == '/api/session-attention':
            data = dict(sessions=list(rows.values()))
        elif path.endswith('/attention'):
            id = path.split('/')[3]
            req = route.request.post_data_json
            updates.append((id, req))
            if req.get('seen_reply_id') and not req.get('viewing'):
                if fail_ack:
                    await route.fulfill(status=500, body='Temporary failure')
                    return
                if replace_before_ack:
                    rows[id].update(reply_id=NEWER_REPLY, unread=True, preview='A newer response needs attention.')
                    replace_before_ack = False
            if req.get('seen_reply_id') == rows[id]['reply_id'] and req.get('seen_reply_id'):
                rows[id]['unread'] = False
            if req.get('muted') is not None:
                rows[id]['muted'] = req['muted']
            await route.fulfill(status=204)
            return
        elif path == '/api/sessions':
            data = dict(sessions=sessions)
        elif path == '/api/groups':
            data = dict(groups=[
                dict(id='00000000-0000-4000-8000-000000000009', name='Zeta team', lanes=[]),
                dict(id='00000000-0000-4000-8000-000000000008', name='alpha team', lanes=[
                    dict(session_id=A, role='lead'),
                    dict(session_id=B, role='worker'),
                ]),
            ] if groups_only else [])
        elif path == '/api/config':
            data = dict(app_title='Agent Portal', server_version='2.15.1822', protocol_version=1)
        elif path == '/api/auth/me':
            data = dict(id=USER, email='test@example.invalid', name='Test', is_admin=False)
        elif path == '/api/portal-connections':
            data = dict(connections=[])
        elif path == '/api/agent/sessions':
            data = dict(sessions=[])
        elif path.endswith('/messages'):
            id = path.split('/')[3]
            fetched.append(id)
            messages = []
            if id == B and rows[B]['reply_id'] and not pruned:
                messages = [dict(role='unknown', created_at=AT,
                                content=json.dumps(dict(type='turn.completed', usage=dict(input_tokens=1, output_tokens=1, cached_input_tokens=0))),
                                meta=dict(created_at=AT))]
            data = dict(messages=messages, total=len(messages))
        elif path.endswith('/turn-metrics') or path == '/api/metrics/recent':
            data = dict(metrics=[], latest_by_session=[])
        elif path.endswith('/edit-stack'):
            data = dict(items=[])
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
            packet = json.loads(raw)
            if packet['type'] == 'Hello':
                route.send(json.dumps(dict(type='HelloAck', protocol_version=1, success=True)))
        route.on_message(receive)
    await page.route('**/api/**', api)
    await page.route_web_socket('**/ws/**', ws)
    if groups_only:
        await page.add_init_script("localStorage.setItem('claude-portal-working-groups', 'true')")
    await page.goto(f'{base}/dashboard?session={A}')
    if groups_only:
        current = page.locator('.ready-current')
        await expect(current).to_contain_text('Portal dev', timeout=60000)
        await current.tap()
        sheet = page.get_by_role('dialog', name='Sessions')
        pills = sheet.locator('.ready-group-pill')
        await expect(pills).to_have_count(2)
        await expect(sheet.locator('.ready-group-pill.session-working')).to_contain_text('alpha team')
        assert await pills.first.evaluate("el => getComputedStyle(el, '::after').animationName") == 'session-working-pulse'
        assert await pills.last.evaluate("el => getComputedStyle(el, '::after').animationName") == 'none'
        await expect(sheet.locator('.ready-open').nth(0)).to_contain_text('alpha team')
        await expect(sheet.locator('.ready-open').nth(1)).to_contain_text('Zeta team')
        await expect(sheet.locator('.ready-open')).to_have_count(3)
        await expect(sheet.locator('.ready-open').nth(2)).to_contain_text('Alignment Tools')
        search = sheet.get_by_role('textbox', name='Find a group or session')
        await search.fill('AstroPIC')
        await expect(sheet.locator('.ready-open')).to_have_count(1)
        await expect(sheet.locator('.ready-open')).to_contain_text('AstroPIC')
        await search.clear()
        await sheet.get_by_role('button', name='Ready · 2', exact=True).tap()
        await expect(pills).to_have_count(0)
        await expect(sheet.locator('.ready-open').filter(has_text='AstroPIC')).to_be_visible()
        await sheet.get_by_role('button', name='All', exact=True).tap()
        assert await pills.first.evaluate('(node) => node.getBoundingClientRect().height >= 44')
        await pills.first.tap()
        await expect(sheet).to_have_count(0)
        await expect(current).to_contain_text('alpha team')
        await expect(current).to_be_focused()
        await expect(page.locator('.session-view-wrapper.group-lead')).to_be_visible()
        await expect(page.locator('.worker-card')).to_contain_text('AstroPIC')
        assert await page.evaluate('document.documentElement.scrollWidth <= innerWidth')
        await page.get_by_role('button', name='Close group').tap()
        await expect(current).to_contain_text('Portal dev')
        await current.tap()
        await pills.nth(1).tap()
        await expect(current).to_contain_text('Zeta team')
        await expect(page.locator('.group-cards')).to_be_visible()
        await expect(page.locator('.session-view-wrapper.group-lead')).to_have_count(0)
        await page.get_by_role('button', name='Close group').tap()
        await expect(current).to_contain_text('Portal dev')
        await current.tap()
        await pills.first.tap()
        await page.locator('.worker-card').tap()
        await expect(current).to_contain_text('AstroPIC')
        await expect(page.locator('.group-cards')).to_have_count(0)
        assert not errors, errors
        await context.close()
        print(f'PASS {name}: alphabetical group pills, touch targets, lead and leadless opening, close and worker navigation')
        return
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible(timeout=60000)
    # Mobile Chromium can include overflowing content in innerWidth
    # while CSS still matches the phone viewport. A keyboard-height resize
    # must not replace the mobile session controls with the desktop rail or
    # start loading background transcripts.
    await page.evaluate("""() => {
        const overflow = document.createElement('div');
        overflow.id = 'viewport-overflow-fixture';
        overflow.style.width = '1400px';
        overflow.textContent = 'Oversized content';
        document.body.append(overflow);
    }""")
    await page.set_viewport_size(dict(width=device['viewport']['width'], height=600))
    await page.evaluate('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))')
    assert await page.evaluate('matchMedia("(max-width: 768px)").matches')
    if name == 'android':
        assert await page.evaluate('innerWidth > 768'), 'fixture must reproduce the Chromium mismatch'
    await expect(page.locator('.mobile-ready-bar')).to_be_visible()
    await expect(page.locator('.session-rail')).to_have_count(0)
    assert B not in fetched and C not in fetched, 'overflow must not activate desktop hydration'
    (ROOT/'builds').mkdir(exist_ok=True)
    await page.screenshot(path=str(ROOT/'builds'/f'mobile-viewport-{name}.png'))
    await page.locator('#viewport-overflow-fixture').evaluate('(el) => el.remove()')
    await page.set_viewport_size(device['viewport'])
    textarea = page.locator('.session-view-wrapper.focused textarea').first
    await expect(textarea).to_be_enabled()
    await textarea.fill('Keep this unsent draft')
    # Complete an unopened session. No transcript subscription is required.
    rows[B].update(working=False, unread=True, reply_id=REPLY, reply_at=AT+'Z', preview='The CAD changes are ready for review.')
    await expect(page.get_by_role('button', name='Ready sessions: 2', exact=True)).to_be_visible(timeout=12000)
    assert B not in fetched, 'background transcript must stay unloaded'
    await expect(page.locator('.ready-toast')).to_contain_text('AstroPIC')
    await expect(textarea).to_have_value('Keep this unsent draft')
    await page.get_by_role('button', name='Ready sessions: 2', exact=True).click()
    dialog = page.get_by_role('dialog', name='Sessions', exact=True)
    await expect(dialog.get_by_text('Needs approval', exact=True)).to_be_visible()
    await expect(dialog.get_by_text('New reply', exact=True)).to_be_visible()
    await expect(dialog.get_by_text('The CAD changes are ready for review.', exact=True)).to_be_visible()
    assert await dialog.evaluate('(e) => e.getBoundingClientRect().width <= innerWidth')
    assert await page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    # Opening the sheet alone must not acknowledge either session.
    assert not any(id == B and req.get('seen_reply_id') for id, req in updates)
    await dialog.get_by_role('button', name='Mute notifications for AstroPIC').click()
    await expect(dialog.get_by_role('button', name='Unmute notifications for AstroPIC')).to_be_visible(timeout=12000)
    (ROOT/'builds').mkdir(exist_ok=True)
    await page.screenshot(path=str(ROOT/'builds'/f'mobile-ready-{name}.png'))
    await dialog.locator('.ready-open').filter(has_text='AstroPIC').click()
    await expect(page.locator('.ready-current')).to_contain_text('AstroPIC')
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible(timeout=15000)
    assert any(id == B and req.get('seen_reply_id') == REPLY for id,req in updates)
    # Unresolved approvals remain in the queue after viewing.
    await page.get_by_role('button', name='Next ready session').click()
    await expect(page.locator('.ready-current')).to_contain_text('Alignment Tools')
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible()
    await expect(page.get_by_role('button', name='Next ready session')).to_be_disabled()
    await page.locator('.ready-current').click()
    await page.get_by_role('dialog').locator('.ready-open').filter(has_text='Portal dev').click()
    await expect(page.locator('.session-view-wrapper.focused textarea').first).to_have_value('Keep this unsent draft')
    # The sheet's settings entry must preserve the document, session and draft.
    await page.evaluate('window.readyDraftDocument = true')
    await page.locator('.ready-current').click()
    await page.get_by_role('button', name='Notification settings', exact=True).click()
    await expect(page.get_by_role('heading', name='Settings', exact=True)).to_be_visible()
    await page.get_by_role('button', name='< Back', exact=True).click()
    await expect(page.get_by_role('dialog', name='Sessions', exact=True)).not_to_be_visible()
    await expect(page.locator('.ready-current')).to_contain_text('Portal dev')
    await expect(page.locator('.session-view-wrapper.focused textarea').first).to_have_value('Keep this unsent draft')
    assert await page.evaluate('window.readyDraftDocument === true'), 'settings must not reload the document'
    # Exercise the page side of the worker's MessageChannel protocol. Native
    # notification tray/window focus is covered separately by the worker
    # tests; Playwright cannot reproduce Android's installed WebAPK shell.
    async def notification_message(message):
        return await page.evaluate('''message => new Promise(resolve => {
            const channel = new MessageChannel();
            const timer = setTimeout(() => finish(null), 1500);
            function finish(reply) {
                clearTimeout(timer);
                channel.port1.close(); channel.port2.close();
                resolve(reply);
            }
            channel.port1.onmessage = event => finish(event.data);
            navigator.serviceWorker.dispatchEvent(new MessageEvent('message', {
                data: message, ports: [channel.port2]
            }));
        })''', message)
    assert await notification_message({'type': 'portal-notification-client'}) is False
    await page.get_by_role('button', name='Settings', exact=True).click()
    await expect(page.get_by_role('heading', name='Settings', exact=True)).to_be_visible()
    for session, label in [(B, 'AstroPIC'), (A, 'Portal dev'), (C, 'Alignment Tools'), (A, 'Portal dev')]:
        assert await notification_message({'type': 'portal-open-session', 'session_id': session}) is True
        await expect(page.get_by_role('heading', name='Settings', exact=True)).not_to_be_visible()
        await expect(page.locator('.ready-current')).to_contain_text(label)
        await expect(page.locator('.session-rail')).to_have_count(0)
        await expect(page.locator('.mobile-ready-bar')).to_be_visible()
        await expect(page).to_have_url(f'{base}/dashboard')
        assert await page.evaluate('window.readyDraftDocument === true'), 'notification must not reload the document'
    await expect(page.locator('.session-view-wrapper.focused textarea').first).to_have_value('Keep this unsent draft')
    assert await notification_message({'type': 'portal-open-session', 'session_id': 'invalid-id'}) is None
    await expect(page.locator('.ready-current')).to_contain_text('Portal dev')
    # Receipt survives reload; queue is not reconstructed from every idle session.
    # Observe the new page's lease, not the previous page's final heartbeat.
    updates.clear()
    await page.reload()
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible(timeout=15000)
    await page.set_viewport_size(dict(width=320,height=520))
    await expect(page.locator('.mobile-ready-bar')).to_be_visible()
    assert await page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    # A fresh mobile page starts without a selected transcript.
    await page.locator('.ready-current').click()
    await page.get_by_role('dialog').locator('.ready-open').filter(has_text='Portal dev').click()
    # Settings covers the transcript, so it must release the viewing lease.
    for _ in range(80):
        if updates and updates[-1][1].get('viewing'):
            break
        await asyncio.sleep(0.1)
    assert updates and updates[-1][1].get('viewing'), 'visible conversation should renew its lease'
    await page.get_by_role('button', name='Settings', exact=True).click()
    for _ in range(80):
        if not updates[-1][1].get('viewing'):
            break
        await asyncio.sleep(0.1)
    assert not updates[-1][1].get('viewing'), 'settings overlay must not silence phone pushes'
    await page.get_by_text('Notifications', exact=True).first.click()
    await expect(page.get_by_text('Android:', exact=False) if name=='android' else page.get_by_text('iPhone/iPad:', exact=False)).to_be_visible()
    await page.get_by_role('button', name='< Back', exact=True).click()
    await page.set_viewport_size(dict(width=device['viewport']['width'], height=device['viewport']['height']))
    # Persistent approvals must not trap Next between the first two sessions.
    for row in rows.values():
        row.update(working=False, needs_approval=True)
    await expect(page.get_by_role('button', name='Ready sessions: 3', exact=True)).to_be_visible(timeout=12000)
    sequence = []
    for _ in range(4):
        previous = await page.locator('.ready-current').inner_text()
        await page.get_by_role('button', name='Next ready session').click()
        await expect(page.locator('.ready-current')).not_to_have_text(previous)
        sequence.append(await page.locator('.ready-current').inner_text())
    assert len(set(sequence[:3])) == 3 and sequence[0] == sequence[3], sequence
    # Retained snapshots have no terminal message in the loaded transcript.
    pruned = True
    for row in rows.values():
        row.update(needs_approval=False)
    rows[B].update(unread=True, reply_id=RETAINED_REPLY, reply_at='2026-10-31T19:10:00Z')
    rows[C].update(unread=True, reply_id=REPLY, reply_at=AT+'Z', needs_approval=True)
    await expect(page.get_by_role('button', name='Ready sessions: 2', exact=True)).to_be_visible(timeout=12000)
    await page.locator('.ready-current').click()
    await page.get_by_role('dialog').locator('.ready-open').filter(has_text='AstroPIC').click()
    updates.clear()
    for _ in range(80):
        if any(id == B and req.get('viewing') for id, req in updates):
            break
        await asyncio.sleep(0.1)
    assert any(id == B and req.get('viewing') for id, req in updates)
    assert not any(req.get('seen_reply_id') for _, req in updates), 'absent transcripts must not auto-ack'
    await page.get_by_role('button', name='Ready sessions: 2', exact=True).click()
    dialog = page.get_by_role('dialog', name='Sessions', exact=True)
    mark_b = dialog.get_by_role('button', name='Mark reply read for AstroPIC', exact=True)
    # A failed save is visible and leaves the reply available to retry.
    await page.set_viewport_size(dict(width=320, height=520))
    assert await page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    fail_ack = True
    await mark_b.click()
    await expect(dialog.get_by_role('alert')).to_contain_text('Could not save')
    assert rows[B]['unread']
    fail_ack = False
    # A newer completion arriving after the click cannot be cleared by that click.
    replace_before_ack = True
    await mark_b.click()
    await expect(dialog.get_by_role('alert')).not_to_be_visible()
    assert rows[B]['unread'] and rows[B]['reply_id'] == NEWER_REPLY
    assert any(id == B and req.get('seen_reply_id') == RETAINED_REPLY for id, req in updates)
    # Wait for the next feed to deliver the new ID, then acknowledge it explicitly.
    await expect(dialog.get_by_text('A newer response needs attention.', exact=True)).to_be_visible(timeout=12000)
    await mark_b.click()
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible(timeout=12000)
    assert not rows[B]['unread']
    # Reading a reply never resolves a pending approval.
    await dialog.get_by_role('button', name='Mark reply read for Alignment Tools', exact=True).click()
    await expect(dialog.get_by_role('button', name='Mark reply read for Alignment Tools', exact=True)).not_to_be_visible(timeout=12000)
    await expect(dialog.get_by_text('Needs approval', exact=True)).to_be_visible()
    await expect(page.get_by_role('button', name='Ready sessions: 1', exact=True)).to_be_visible()
    assert not rows[C]['unread'] and rows[C]['needs_approval']
    # The new row actions fit the narrowest supported phone viewport.
    await page.set_viewport_size(dict(width=320, height=520))
    assert await page.evaluate('document.documentElement.scrollWidth <= innerWidth')
    # Each row's ⋯ opens the rail's session menu as a bottom action sheet:
    # it covers the sheet, stays on screen, scrolls to its last action (stop
    # and close come last) on a short phone, and a tap outside dismisses only
    # the menu.
    await dialog.get_by_role('button', name='Session actions for Alignment Tools', exact=True).click()
    menu = page.locator('.ready-sheet .pill-dropdown.open')
    await expect(menu).to_be_visible()
    assert await menu.evaluate('(m) => { const r = m.getBoundingClientRect(); return r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth; }')
    last = menu.locator('.pill-menu-option').last
    await last.scroll_into_view_if_needed()
    await expect(last).to_be_in_viewport()
    assert await menu.evaluate('(m) => { const r = m.getBoundingClientRect(); return m.contains(document.elementFromPoint(r.left + r.width / 2, r.top + 10)); }')
    await page.mouse.click(10, 10)
    await expect(menu).to_have_count(0)
    await expect(dialog).to_be_visible()
    # Escape closes the sheet and drops its open menu with it: reopening the
    # sheet must not bring the menu back.
    await dialog.get_by_role('button', name='Session actions for Alignment Tools', exact=True).click()
    await expect(menu).to_be_visible()
    await page.keyboard.press('Escape')
    await expect(dialog).to_have_count(0)
    await page.locator('.ready-current').click()
    await expect(dialog).to_be_visible()
    await expect(menu).to_have_count(0)
    # Real breakpoint changes still replace the controls in both directions.
    await page.keyboard.press('Escape')
    await page.set_viewport_size(dict(width=769, height=900))
    await expect(page.locator('.session-rail')).to_be_visible()
    await expect(page.locator('.mobile-ready-bar')).to_have_count(0)
    await page.set_viewport_size(dict(width=768, height=900))
    await expect(page.locator('.mobile-ready-bar')).to_be_visible()
    await expect(page.locator('.session-rail')).to_have_count(0)
    assert not errors, errors
    await context.close()
    print(f'PASS {name}: notification routing without reload, overflow-safe mobile layout, breakpoint changes, background completion, queue, approval, mute, precise receipt, draft, reload, narrow viewport, settings releases presence, setup guidance, settings draft, round-robin Next, retained reply acknowledgment, stale acknowledgment, retry, session menu')

async def main(selected, groups_only):
    server = http.server.ThreadingHTTPServer(('127.0.0.1',0),functools.partial(Handler,directory=str(ROOT/'frontend/dist')))
    threading.Thread(target=server.serve_forever,daemon=True).start()
    try:
        async with async_playwright() as p:
            for name, engine, device in [('android', p.chromium, 'Pixel 7'), ('iphone', p.webkit, 'iPhone 13')]:
                if selected not in ('all', name):
                    continue
                browser = await engine.launch()
                await exercise(browser, f'http://127.0.0.1:{server.server_port}', p.devices[device], name, groups_only)
                await browser.close()
    finally:
        server.shutdown()

if __name__=='__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--browser', choices=['all', 'android', 'iphone'], default='all')
    parser.add_argument('--groups-only', action='store_true')
    args = parser.parse_args()
    asyncio.run(main(args.browser, args.groups_only))
