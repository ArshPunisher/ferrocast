#!/usr/bin/env python3
"""Opens the 3.8.6 home with another engine build and compares what its API shows.

  python3 tools/upgrade-test/check-upgrade.py <ferrocast-headless binary to test> [--fixture <dir>] [--log out.log] [--relay]

--fixture   the folder with home-3.8.6.zip and expected.json (default: this folder)
--relay     starts the local mock relay and gives its address to the engine (FERROCAST_RELAY_URL), so the
            engine runs as it does with a relay, and the saved tips settings are saved again through it

The zip is unpacked into a NEW temp folder each time (the fixture is never touched). Prints every
difference as CHANGED / MISSING / ADDED with its JSON path; exit 1 if a value changed or went missing,
the alert rule order changed, or the log holds an ERROR. New fields (ADDED) are listed, not failures.
Known 4.0 differences (compare.KNOWN) are not skipped: each such cell must give its expected 4.0 answer.
"""
import hashlib, json, os, re, shutil, sys, tempfile, urllib.request, zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from compare import compare, relay_put_after, zip_media_sha256
from fc386 import Engine, snapshot, match_matrix
from mock_relay import MockRelay

def opt(name, default=None):
    return sys.argv[sys.argv.index(name) + 1] if name in sys.argv else default

binary = sys.argv[1]
fix = opt('--fixture', HERE)
log = opt('--log', os.path.join(tempfile.gettempdir(), 'ferrocast-upgrade-engine.log'))
home = tempfile.mkdtemp(prefix='ferrocast-upgrade-')
zipfile.ZipFile(os.path.join(fix, 'home-3.8.6.zip')).extractall(home)
want = json.load(open(os.path.join(fix, 'expected.json')))
want['overlay_pages'] = {o['id']: 200 for o in want['overlays']}

relay = MockRelay() if '--relay' in sys.argv else None
e = Engine(binary, home, 47953, log, relay_url=relay.url if relay else None)
try:
    got = snapshot(e)
    got['match'] = match_matrix(e)
    # Every overlay's own browser-source URL (its secret token) must still open.
    got['overlay_pages'] = {}
    for o in got['overlays']:
        try: code = urllib.request.urlopen(o['url'], timeout=30).status
        except Exception as ex: code = str(ex)
        got['overlay_pages'][o['id']] = code
    # The pictures themselves, not only their list entries, must have come through the upgrade.
    got['media_sha256'] = {}
    for m in got['media']:
        try:
            req = urllib.request.Request(e.base + m['url'], headers={'authorization': 'Bearer ' + e.token})
            got['media_sha256'][m['id']] = hashlib.sha256(urllib.request.urlopen(req, timeout=30).read()).hexdigest()
        except Exception as ex:
            got['media_sha256'][m['id']] = f'unreadable: {ex}'
    want['media_sha256'] = zip_media_sha256(os.path.join(fix, 'home-3.8.6.zip'))
    if relay:
        t = got['tips']
        seen_before = list(relay.seen)
        again = e.call('PUT', '/api/v1/tips', {'handle': t['handle'], 'display_name': t['display_name'], 'message': t['message'],
                                               'razorpay': {'page_url': t['razorpay']['page_url'], 'page_id': t['razorpay']['page_id'], 'test_mode': True}})
        got['tips_saved_again'] = {k: again[k] for k in ('handle', 'display_name', 'message')}
        # The answer alone could come from local settings: the relay itself must have been sent the config.
        got['tips_relay_put'] = relay_put_after(seen_before, relay.seen)
        want['tips_relay_put'] = True
        want['tips_saved_again'] = {k: want['tips'][k] for k in ('handle', 'display_name', 'message')}
finally:
    e.stop(); shutil.rmtree(home)
    if relay: relay.stop()

r = compare(want, got)
trunc = lambda v: (json.dumps(v)[:140] + '...') if len(json.dumps(v)) > 140 else json.dumps(v)
if relay: print('mock relay saw:', relay.seen, 'unexpected:', relay.unexpected)
print(f'rule order unchanged: {r["order_ok"]}')
print(f'known 4.0 cells checked for their 4.0 answer: {r["known"]}')
print(f'cells compared: {len(want["match"])}')
for p, a, b in r['changed']: print('CHANGED', p, '|', trunc(a), '->', trunc(b))
for p, a in r['missing']: print('MISSING', p, '|', trunc(a))
for p, b in r['added']: print('ADDED  ', p, '|', trunc(b))
strip = lambda l: re.sub(r'\x1b\[[0-9;]*m', '', l)
bad_log = [strip(l) for l in open(log) if re.search(r'\b(ERROR|WARN)\b', strip(l))]
print(f'log ERROR/WARN lines: {len(bad_log)}')
for l in bad_log[:20]: print('  LOG', l.strip()[:300])
sys.exit(1 if r['changed'] or r['missing'] or not r['order_ok'] or any(re.search(r'\bERROR\b', l) for l in bad_log) else 0)
