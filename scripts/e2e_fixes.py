"""End-to-end check, in the REAL app, of what 1.8.1 and 1.8.2 fixed.

    pnpm tauri build   (or scripts/release.sh)
    python scripts/e2e_fixes.py

Removing finished downloads with and without their files, downloads that share a name,
cookies of a page with links to other sites, schedules across a restart, quitting with
downloads waiting, "when finished" while a retry is pending or a download is added, slow
sites sent by the browser, page scanning, copied cURL commands, the log file and the
window's content policy.

It uses your real Nexdrop database, so the database is backed up first and restored
afterwards. Downloads go to a temporary folder. Close Nexdrop first.
"""
import json, os, shutil, sqlite3, subprocess, sys, tempfile, threading, time, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, 'scripts'))
import e2e_queues as q
from e2e_queues import DB, EXE, FILES, App, WS, blob, wait
from e2e_torrent import http

BACKUP = os.path.join(tempfile.gettempdir(), 'nexdrop_fixes_e2e_backup')
PORT = 9229
MB = 1024 * 1024
SEEN = []  # (host the request was for, path, Cookie header)
check, results = q.check, q.results


LOG = os.path.join(os.environ['LOCALAPPDATA'], 'Nexdrop', 'logs', 'nexdrop.log')


class Handler(q.Handler):
    def _data(self):
        if self.path.startswith('/slow_site'):
            time.sleep(5)
        SEEN.append((self.headers.get('Host', '').split(':')[0], self.path.lstrip('/'), self.headers.get('Cookie')))
        return super()._data()


def launch():
    env = dict(os.environ, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=f'--remote-debugging-port={PORT}')
    app = subprocess.Popen([EXE], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(60):
        try:
            pages = json.loads(urllib.request.urlopen(f'http://127.0.0.1:{PORT}/json', timeout=1).read())
            page = next(p for p in pages if p['type'] == 'page' and 'tauri.localhost' in p['url'])
            ws = WS(page['webSocketDebuggerUrl'])
            ws.call('Runtime.enable')
            time.sleep(2)
            return app, App(ws)
        except Exception:
            time.sleep(0.5)
    app.kill()
    raise RuntimeError('could not attach to the app window')


def main():
    try:
        urllib.request.urlopen(q.BRIDGE + '/status', timeout=1)
        print('A Nexdrop instance is already running on :18888; close it first.')
        return 2
    except Exception:
        pass
    os.makedirs(BACKUP, exist_ok=True)
    for ext in ('', '-wal', '-shm'):
        b = os.path.join(BACKUP, 'nexdrop.db' + ext)
        if os.path.exists(b):
            os.remove(b)
        if os.path.exists(DB + ext):
            shutil.copy2(DB + ext, b)
    print('database backed up', flush=True)

    FILES['keep.bin'], FILES['drop.bin'] = blob(300_000, 1), blob(300_000, 2)
    FILES['a/same_bps600000.bin'], FILES['b/same_bps600000.bin'] = blob(2 * MB, 3), blob(2 * MB, 4)
    FILES['c/twin_bps150000.bin'], FILES['d/twin_bps150000.bin'] = blob(2 * MB, 5), blob(2 * MB, 6)
    FILES['mine.zip'], FILES['theirs.zip'] = blob(200_000, 7), blob(200_000, 8)
    FILES['night_bps150000.bin'] = blob(3 * MB, 9)
    FILES['good.bin'], FILES['flaky_late.bin'] = blob(200_000, 10), blob(200_000, 11)
    FILES['running_bps100000.bin'], FILES['waiting.bin'] = blob(6 * MB, 12), blob(200_000, 13)
    FILES['slow_site.zip'], FILES['tick.bin'], FILES['late.bin'] = blob(200_000, 14), blob(1000, 15), blob(1000, 16)
    FILES['scan.zip'] = blob(1000, 17)
    FILES['page.html'] = b'<a href="scan.zip?id=1&amp;key=secret-token">file</a>'
    server = q.Server(('127.0.0.1', 0), Handler)
    server.handle_error = lambda *a: None  # connections the app closes on purpose
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    base = f'http://127.0.0.1:{port}'

    dest = tempfile.mkdtemp(prefix='nexdrop_fixes_dest_')
    marker, bat = os.path.join(dest, 'after_done_ran.txt'), os.path.join(dest, 'after_done.bat')
    open(bat, 'w').write(f'@echo off\r\necho ran> "{marker}"\r\n')

    app = None
    try:
        app, ui = launch()

        def add(name, queue='main', **extra):
            r = ui.invoke('add_download_cmd', {'req': {'url': f'{base}/{name}', 'destination_path': dest, 'connections': 2, 'queue_id': queue, **extra}})
            if not r.get('ok'):
                raise RuntimeError(f'could not add {name}: {r}')
            return r['ok']['id']

        def task(id_):
            return ui.invoke('get_download_cmd', {'id': id_}).get('ok') or {}

        def ends(id_, status='completed', timeout=30):
            return bool(wait(lambda: task(id_).get('status') == status, timeout))

        def path(t):
            return os.path.join(t['destination_path'], t['filename'])

        def exact(id_, name):
            p = path(task(id_))
            return os.path.exists(p) and open(p, 'rb').read() == FILES[name]

        def partials():
            return sorted(n for n in os.listdir(dest) if '.nexpart' in n)

        def save(**kw):
            r = ui.invoke('save_queue_cmd', {'queue': {
                'id': '', 'name': 'Test', 'schedule_enabled': False, 'days': ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'],
                'start_time': '00:00', 'stop_time': None, 'max_active': 0, 'speed_limit': 0, 'after_done': 'none',
                'after_done_program': None, 'retry_count': 0, 'retry_delay_secs': 60, 'position': 0, **kw}})
            if not r.get('ok'):
                raise RuntimeError(f'could not save the queue: {r}')
            return r['ok']['id']

        # ---- the window runs under its content policy without breaking it
        ui.ws.call('Page.enable')
        ui.ws.call('Page.addScriptToEvaluateOnNewDocument', {'source':
            "window.__csp = []; document.addEventListener('securitypolicyviolation', e => window.__csp.push(e.violatedDirective + ' ' + e.blockedURI))"})
        ui.ws.call('Page.reload')
        time.sleep(3)

        def js(expression):
            return ui.ws.call('Runtime.evaluate', {'expression': expression, 'returnByValue': True})['result']['result'].get('value')

        check('policy: the interface breaks no rule', js('JSON.stringify(window.__csp)') == '[]', js('JSON.stringify(window.__csp)'))
        check('policy: the interface is there and styled', js("document.querySelectorAll('button').length > 5 && getComputedStyle(document.body).backgroundColor !== 'rgba(0, 0, 0, 0)'"))
        js("(() => { const s = document.createElement('script'); s.textContent = 'window.__injected = 1'; document.body.append(s); })()")
        check('policy: injected scripts do not run', js('typeof window.__injected') == 'undefined')

        # ---- adding a download stops a pending "shut down" (a countdown inside the app: it ends with it)
        off = save(name='Off', after_done='shutdown')
        try:
            ends(add('tick.bin', off), timeout=10)
            time.sleep(1)
            counting = 'Shutting down in' in (js('document.body.innerText') or '')
            add('late.bin')
        finally:
            still = ui.invoke('cancel_completion_action_cmd')
        check('shut down: the countdown was running', counting)
        check('shut down: adding a download cancels it', still.get('ok') is not True, still)

        # A queue whose failed download retries after 8 s; the check on it comes last.
        late = save(name='Late', after_done='program', after_done_program=bat, retry_count=1, retry_delay_secs=8)
        flaky, good = add('flaky_late.bin', late), add('good.bin', late)
        both_seen = wait(lambda: task(flaky).get('status') == 'failed' and task(good).get('status') == 'completed', 6, 0.1)
        time.sleep(2)
        check('retry: "when finished" waits while a retry is pending', bool(both_seen) and task(flaky).get('status') == 'failed' and not os.path.exists(marker),
              (task(flaky).get('status'), task(good).get('status'), os.path.exists(marker)))

        # ---- removing finished downloads
        keep, drop = add('keep.bin'), add('drop.bin')
        ends(keep), ends(drop)
        ui.invoke('pause_download_cmd', {'id': keep})
        check('pause: a finished download stays finished', task(keep).get('status') == 'completed', task(keep).get('status'))
        kept, dropped = path(task(keep)), path(task(drop))
        ui.invoke('delete_download_cmd', {'id': keep, 'deleteFile': False})
        ui.invoke('delete_download_cmd', {'id': drop, 'deleteFile': True})
        check('remove: the file stays when not asked to delete it', os.path.exists(kept) and not task(keep))
        check('remove: the file goes when asked to', not os.path.exists(dropped) and not task(drop))

        # ---- the same name twice
        a, b = add('a/same_bps600000.bin'), add('b/same_bps600000.bin')
        check('same name: both finish', ends(a) and ends(b), (task(a).get('error_message'), task(b).get('error_message')))
        check('same name: both files are byte-exact', exact(a, 'a/same_bps600000.bin') and exact(b, 'b/same_bps600000.bin'))
        c, d = add('c/twin_bps150000.bin'), add('d/twin_bps150000.bin')
        wait(lambda: task(c).get('downloaded_bytes', 0) > 200_000 and task(d).get('downloaded_bytes', 0) > 200_000, 15)
        ui.invoke('pause_download_cmd', {'id': c})
        time.sleep(1)
        ui.invoke('delete_download_cmd', {'id': d, 'deleteFile': False})
        left = [n for n in partials() if n.startswith('twin_')]
        check('same name: removing one keeps the other\'s partial data', len(left) == 2, left)
        ui.invoke('resume_download_cmd', {'id': c})
        check('same name: the other one resumes byte-exact', ends(c) and exact(c, 'c/twin_bps150000.bin'), task(c).get('status'))
        check('partial files are all cleaned up', partials() == [], partials())

        # ---- a page's cookies, through the browser bridge and the real window
        there = f'http://localhost:{port}/theirs.zip'
        settings = ui.invoke('get_settings_cmd').get('ok') or {}
        if settings:
            ui.invoke('update_settings_cmd', {'settings': {**settings, 'default_destination': dest}})
        http('/download-many', {'urls': [f'{base}/mine.zip', there], 'mode': 'selection', 'referer': f'{base}/page.html',
                                'user_agent': 'e2e', 'cookies': 'session=secret'})
        pressed = wait(lambda: ui.ws.call('Runtime.evaluate', {'returnByValue': True, 'expression':
            "(() => { const b = [...document.querySelectorAll('button')].find(x => /^Add 2 downloads$/.test(x.textContent.trim())); if (!b || b.disabled) return false; b.click(); return true; })()"
        })['result']['result'].get('value'), 15)
        check('page links: the window lists both links', bool(pressed))
        wait(lambda: {'mine.zip', 'theirs.zip'} <= {p for _, p, _ in SEEN}, 20)
        time.sleep(3)
        mine = [ck for _, p, ck in SEEN if p == 'mine.zip']
        theirs = [ck for _, p, ck in SEEN if p == 'theirs.zip']
        check('page links: links on the same site get its cookies', bool(mine) and any(x == 'session=secret' for x in mine), mine)
        check('page links: links to another site never get them', bool(theirs) and not any(theirs), theirs)

        # ---- a site that answers slowly, sent by the browser without asking first
        if settings:
            ui.invoke('update_settings_cmd', {'settings': {**settings, 'default_destination': dest, 'browser_prompt': False}})
        t0 = time.time()
        code, body = http('/download', {'url': f'{base}/slow_site.zip'})
        took = time.time() - t0
        check('browser: a slow site is answered before the extension gives up', code == 200 and body.get('success') is True and took < 5.5, (code, body, f'{took:.1f}s'))

        def slow_ones():
            return [t for t in ui.invoke('get_all_downloads_cmd').get('ok') or [] if t['url'].endswith('/slow_site.zip')]
        check('browser: it is added once and finishes', bool(wait(lambda: [t['status'] for t in slow_ones()] == ['completed'], 50)), [t['status'] for t in slow_ones()])

        # ---- scanning a page, copying a command
        found = [l['url'] for l in ui.invoke('grab_page_links_cmd', {'url': f'{base}/page.html'}).get('ok') or []]
        check('scan: links with & come out right', found == [f'{base}/scan.zip?id=1&key=secret-token'], found)
        evil = add('scan.zip?q=$(calc)`id`')
        cmd = ui.invoke('get_curl_command_cmd', {'id': evil}).get('ok') or ''
        check('cURL: nothing in a link can run a command', cmd.startswith('curl ') and '$' not in cmd and '`' not in cmd, cmd)

        # ---- the pending retry from the start
        check('retry: the action runs once everything is really done', bool(wait(lambda: os.path.exists(marker), 25)) and task(flaky).get('status') == 'completed', task(flaky).get('status'))

        # ---- the log file
        log = open(LOG, encoding='utf-8').read() if os.path.exists(LOG) else ''
        check('log: says what started, finished and failed', 'started on' in log and ' finished (' in log and ' failed: ' in log, log[-600:])
        check('log: has no full links or file names', not any(x in log for x in ('.bin', '.zip', 'secret', base + '/')), log[-600:])

        # ---- a schedule that closes, then a restart
        now = time.localtime()
        soon = (now.tm_hour + 3) % 24
        closed = dict(schedule_enabled=True, start_time=f'{soon:02d}:00', stop_time=f'{(soon + 1) % 24:02d}:00')
        opened = dict(schedule_enabled=True, start_time=f'{(now.tm_hour - 1) % 24:02d}:00', stop_time=f'{(now.tm_hour + 2) % 24:02d}:00')
        night = save(name='Night', **opened)
        n1, n2 = add('night_bps150000.bin', night), add('night_bps150000.bin', night, filename='by_hand.bin')
        wait(lambda: task(n1).get('downloaded_bytes', 0) > 100_000 and task(n2).get('downloaded_bytes', 0) > 100_000, 15)
        ui.invoke('pause_download_cmd', {'id': n2})
        save(id=night, name='Night', **closed)
        check('schedule: closing pauses what is running', ends(n1, 'paused', 15), task(n1).get('status'))

        # ---- quitting with a download waiting
        one = save(name='One', max_active=1)
        run_id = add('running_bps100000.bin', one)
        ends(run_id, 'downloading', 10)
        wait_id = add('waiting.bin', one)
        time.sleep(1)
        before = sum(1 for _, p, _ in SEEN if p == 'waiting.bin')
        t0 = time.time()
        threading.Thread(target=lambda: ui.invoke('quit_app_cmd'), daemon=True).start()
        try:
            app.wait(timeout=20)
        except subprocess.TimeoutExpired:
            pass
        took = time.time() - t0
        check('quit: closes promptly', app.poll() is not None and took < 5, f'{took:.1f}s')
        check('quit: the waiting download did not start', sum(1 for _, p, _ in SEEN if p == 'waiting.bin') == before)
        if app.poll() is None:
            app.kill()
            app.wait()
        con = sqlite3.connect(DB)
        states = dict(con.execute('SELECT id, status FROM downloads WHERE id IN (?, ?)', (run_id, wait_id)))
        check('quit: the waiting download is still waiting', states.get(wait_id) == 'queued', states)
        # The next night: the window is open when the app starts.
        data = json.loads(con.execute('SELECT data FROM queues WHERE id = ?', (night,)).fetchone()[0])
        con.execute('UPDATE queues SET data = ? WHERE id = ?', (json.dumps({**data, **opened}), night))
        con.commit()
        con.close()

        app, ui = launch()
        check('schedule: after a restart the download goes on', bool(wait(lambda: task(n1).get('status') in ('downloading', 'completed'), 20)), task(n1).get('status'))
        check('schedule: the one paused by hand stays paused', task(n2).get('status') == 'paused', task(n2).get('status'))
        check('schedule: it finishes byte-exact', ends(n1, timeout=40) and exact(n1, 'night_bps150000.bin'), task(n1).get('status'))
    finally:
        if app and app.poll() is None:
            app.kill()
        time.sleep(1)
        for ext in ('', '-wal', '-shm'):
            try:
                os.remove(DB + ext)
            except OSError:
                pass
            b = os.path.join(BACKUP, 'nexdrop.db' + ext)
            if os.path.exists(b):
                shutil.copy2(b, DB + ext)
        shutil.rmtree(dest, ignore_errors=True)
        print('database restored', flush=True)

    failed = [n for n, passed in results if not passed]
    print(f'\n{len(results) - len(failed)}/{len(results)} checks passed')
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
