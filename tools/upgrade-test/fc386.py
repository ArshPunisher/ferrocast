"""Small helpers shared by make-386-home.py and check-upgrade.py: run a headless engine on a data
home that is NOT the owner's, pair with it, and call its HTTP API."""
import json, os, re, signal, subprocess, threading, time, urllib.request, urllib.error

# The engine's "I am running" notes. A data folder that still has them is read as a crash by the next
# start (Safe Mode), so they never go into the fixture, and the generator leaves them out.
RUN_MARKERS = ('running.json', 'running.json.bak')


def run_markers(names):
    """The run notes among zip entry names (at any depth)."""
    return [n for n in names if os.path.basename(n) in RUN_MARKERS]


class Engine:
    def __init__(self, binary, home, port, log_path, relay_url=None, startup_timeout=120):
        self.log_path = log_path
        self.proc = subprocess.Popen(
            [binary, '--data', home, '--port', str(port)],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            env={**os.environ, 'RUST_LOG': 'info', 'FERROCAST_HOME': home, **({'FERROCAST_RELAY_URL': relay_url} if relay_url else {})},
        )
        self.base = None
        self.token = None
        self.log = open(log_path, 'w')   # the engine's tracing log goes to stdout; keep all of it
        # Any failure from here on stops the child before it is raised: a child left running holds the
        # port and blocks the next run.
        try:
            self._start(startup_timeout)
        except BaseException:
            self.stop()
            raise

    def _start(self, startup_timeout):
        code = None
        ready = threading.Event()
        found = {}

        def read():
            # The only place that waits on the engine's output, so a silent engine cannot block the
            # constructor: it waits on `ready` with a time limit instead.
            for line in self.proc.stdout:
                self.log.write(line); self.log.flush()
                if 'ready' in found: continue
                m = re.search(r'running at (http://\S+)', line)
                if m: found['base'] = m.group(1)
                m = re.search(r'#pair=(\S+)', line)
                if m and 'base' in found:
                    found['code'] = m.group(1); found['ready'] = True; ready.set()
            ready.set()   # the output ended (the engine exited)
        threading.Thread(target=read, daemon=True).start()
        if not ready.wait(startup_timeout) or not found.get('ready'):
            raise RuntimeError('engine did not start, see ' + self.log_path)
        self.base, code = found['base'], found['code']
        self.token = self.call('POST', '/api/v1/session/pair', {'code': code}, auth=False)['token']

    def call(self, method, path, body=None, auth=True, raw=None, ctype=None, ok404=False):
        data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
        req = urllib.request.Request(self.base + path, data=data, method=method)
        if data is not None: req.add_header('content-type', ctype or 'application/json')
        if auth: req.add_header('authorization', 'Bearer ' + self.token)
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                b = r.read()
                return json.loads(b) if b else None
        except urllib.error.HTTPError as e:
            b = e.read().decode(errors='replace')
            if ok404 and e.code in (400, 404): return {'_status': e.code, '_body': b[:200]}
            raise RuntimeError(f'{method} {path} -> {e.code}: {b[:400]}')

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            try: self.proc.wait(30)
            except subprocess.TimeoutExpired: self.proc.kill()

PLATFORMS = ['twitch', 'youtube', 'kick', 'facebook', 'tips']
KINDS = ['follow', 'subscription', 'gift_batch', 'platform_gift', 'paid_message', 'tip', 'raid', 'reward_redemption']
AMOUNTS = [None, 1, 12, 100, 1000]

def snapshot(e):
    """Everything the upgrade must keep, as the API shows it."""
    g = lambda p: e.call('GET', p)
    return {
        'overlays': g('/api/v1/overlays'),
        # Built-in designs come with the build (4.0 lists them first); only the streamer's own are theirs to keep.
        'designs': [d for d in g('/api/v1/designs') if not d.get('built_in')],
        'active_alert_design': g('/api/v1/designs/active-alert'),
        'alert_rules': g('/api/v1/alert-rules'),
        'tips': g('/api/v1/tips'),
        'media': g('/api/v1/media'),
        'themes': g('/api/v1/themes'),
    }

def match_matrix(e):
    """For every (platform, kind, amount): which rule and look the engine picks for a test alert."""
    out = {}
    seen = set()
    for p in PLATFORMS:
        for k in KINDS:
            for a in AMOUNTS:
                key = f'{p}|{k}|{a}'
                e.call('POST', '/api/v1/queue/clear'); e.call('POST', '/api/v1/queue/skip')
                body = {'kind': k, 'platform': p}
                if a is not None: body['amount'] = a
                r = e.call('POST', '/api/v1/test', body, ok404=True)
                if r and '_status' in r:
                    out[key] = {'refused': r['_status']}; continue
                got = None
                for _ in range(60):
                    q = e.call('GET', '/api/v1/queue')
                    cands = ([q['playing']['alert']] if q.get('playing') else []) + [w['alert'] for w in q['waiting']]
                    cands = [c for c in cands if c['alert_id'] not in seen]
                    if cands: got = cands[0]; break
                    time.sleep(0.05)
                if got:
                    seen.add(got['alert_id'])
                    out[key] = {'rule': got['rule_id'], 'variation': got['variation_id'], 'title': got['title'],
                                'sound': got['sound'], 'layout': got['layout']}
                else:
                    out[key] = {'no_alert': True}
    e.call('POST', '/api/v1/queue/clear'); e.call('POST', '/api/v1/queue/skip')
    return out
