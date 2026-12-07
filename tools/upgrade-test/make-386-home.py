#!/usr/bin/env python3
"""Makes the Ferrocast 3.8.6 data home used to test the upgrade to 4.0.

  (from the root of a 3.8.6 checkout, with its ferrocast-headless built)
  python3 tools/upgrade-test/make-386-home.py <ferrocast-headless 3.8.6 binary> <out dir>

Starts that headless engine on a NEW empty data folder (never the owner's), fills it through the
3.8.6 HTTP API, stops it cleanly, and writes into <out dir>:
  home-3.8.6.zip   the data folder (database, media, files)
  expected.json    what the 3.8.6 API shows for it, and which rule/look each test alert picks
  engine-386.log   the engine's log while it was filled
"""
import base64, json, os, shutil, sys, tempfile, uuid, zipfile
from fc386 import Engine, snapshot, match_matrix, RUN_MARKERS
from mock_relay import MockRelay

binary, out = sys.argv[1], sys.argv[2]
os.makedirs(out, exist_ok=True)
home = tempfile.mkdtemp(prefix='ferrocast-386-home-')
# Run from the root of a 3.8.6 checkout (its example designs are used), or set FC_FIXTURES.
CORE_FIXTURES = os.environ.get('FC_FIXTURES', os.path.join(os.getcwd(), 'crates', 'core', 'fixtures', 'designs'))
PNG = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==')

relay = MockRelay()   # stands in for the relay, only so the tips settings can be saved
e = Engine(binary, home, 47952, os.path.join(out, 'engine-386.log'), relay_url=relay.url)
try:
    notes = []
    # -- media: one picture
    b = uuid.uuid4().hex
    body = (f'--{b}\r\nContent-Disposition: form-data; name="file"; filename="logo.png"\r\nContent-Type: image/png\r\n\r\n').encode() + PNG + f'\r\n--{b}--\r\n'.encode()
    media = e.call('POST', '/api/v1/media', raw=body, ctype=f'multipart/form-data; boundary={b}')

    # -- designs: a custom alert design in use, a scene, and a theme that goes with them
    alert = json.load(open(f'{CORE_FIXTURES}/alert-design.json')); alert['name'] = 'My molten alerts'
    alert = e.call('POST', '/api/v1/designs', alert)
    e.call('PUT', '/api/v1/designs/active-alert', {'design_id': alert['id']})
    scene = json.load(open(f'{CORE_FIXTURES}/scene-design.json')); scene['name'] = 'BRB screen'
    scene = e.call('POST', '/api/v1/designs', scene)
    theme = {'schema': 1, 'id': 'x', 'name': 'Night stream theme', 'description': 'Two screens and the alerts', 'tags': {'style': 'bold', 'motion': 'smooth'},
             'pro': False, 'built_in': False, 'branded': False, 'origin': {'type': 'scratch', 'from': None}, 'kind': 'theme',
             'content': {'alert_design': alert['id'], 'scenes': [
                 {'key': 'in_game', 'name': 'In game', 'width': 1920, 'height': 1080, 'background': None, 'layers': [
                     {'id': 'cam', 'kind': 'layer', 'x': 40, 'y': 700, 'w': 480, 'h': 300, 'config': {'type': 'frame', 'variant': 'glass'}}]},
                 {'key': 'brb', 'name': 'Be right back', 'width': 1920, 'height': 1080, 'background': '#0a0b0d', 'layers': [
                     {'id': 'msg', 'kind': 'layer', 'x': 160, 'y': 440, 'w': 1600, 'h': 200, 'config': {'type': 'text', 'text': 'Back in a minute'}}]}]},
             'created_at': 0, 'updated_at': 0}
    theme = e.call('POST', '/api/v1/designs', theme)

    # -- alert rules (created after the 8 starter rules: that is their order)
    rules = {r['id']: r for r in e.call('GET', '/api/v1/alert-rules')}
    def clone(base, **kw):
        r = json.loads(json.dumps(rules[base])); r.update(kw); return r
    def var(base, vid, name, title, cond, prio, **kw):
        v = json.loads(json.dumps(rules[base]['variations'][0])); v.update(id=vid, name=name, title=title, condition=cond, priority=prio); v.update(kw); return v
    combo = clone('follow', id='combo', name='Follows and raids (Twitch + Kick)', kinds=['follow', 'raid'], platforms=['twitch', 'kick'])
    combo['variations'] = [var('follow', 'combo-default', 'Default', 'Thanks {name}!', None, 0)]
    tiers = clone('sub', id='sub-tiers', name='Subs by length and tier')
    tiers['variations'] = [
        var('sub', 'tiers-default', 'Default', '{name} subscribed', None, 0),
        var('sub', 'tiers-year', 'A year or more', '{name}: a whole year!', {'type': 'months_at_least', 'months': 12}, 20),
        var('sub', 'tiers-t3', 'Tier 3', 'Tier 3 from {name}!', {'type': 'tier_at_least', 'tier': 3}, 30),
        var('sub', 'tiers-any', 'Gift or message', 'A gift or a note from {name}', {'type': 'any', 'of': [{'type': 'is_gifted'}, {'type': 'has_message'}]}, 10),
        var('sub', 'tiers-all', 'Long and loud', 'Loyal {name}', {'type': 'all', 'of': [{'type': 'months_at_least', 'months': 6}, {'type': 'has_message'}]}, 15, weight=3),
    ]
    yt = clone('tip', id='yt-money', name='YouTube money', kinds=['tip', 'paid_message'], platforms=['youtube'])
    yt['variations'] = [var('tip', 'yt-default', 'Default', '{name} sent {amount}', None, 0),
                        var('tip', 'yt-big', 'Big', 'Big support from {name}!', {'type': 'amount_at_least', 'value': 500, 'currency': 'INR'}, 10)]
    bigraid = clone('raid', id='raid-twitch', name='Twitch raids', platforms=['twitch'], enabled=False, interrupt=True)
    custom = clone('redeem', id='redeem-kick-twitch', name='Rewards on Twitch', platforms=['twitch'])
    for r in (combo, tiers, yt, bigraid, custom): e.call('POST', '/api/v1/alert-rules', r)
    # The starter rules answer every platform, so they would always win. The streamer narrowed them,
    # which is what makes the rules above (and their conditions) the ones that answer on Twitch etc.
    narrowed = {'follow': ['youtube'], 'sub': ['youtube', 'kick'], 'raid': ['youtube', 'kick', 'facebook'],
                'tip': ['twitch', 'kick', 'tips', 'facebook'], 'superchat': ['twitch', 'kick', 'facebook'],
                'redeem': ['kick']}
    for rid, plats in narrowed.items():
        r = json.loads(json.dumps(rules[rid])); r['platforms'] = plats
        e.call('PUT', f'/api/v1/alert-rules/{rid}', r)

    # -- overlays
    land = e.call('POST', '/api/v1/overlays', {'name': 'Main 1080p', 'preset': 'starter'})
    land['widgets'] += [
        {'id': 'title', 'kind': 'layer', 'x': 40, 'y': 30, 'w': 700, 'h': 100, 'config': {'type': 'text', 'text': 'Welcome to the stream', 'color': '#ffffff'}},
        {'id': 'logo', 'kind': 'layer', 'x': 1700, 'y': 900, 'w': 160, 'h': 160, 'config': {'type': 'image', 'media': media['id']}},
        {'id': 'who', 'kind': 'label', 'x': 40, 'y': 140, 'w': 420, 'h': 64, 'config': {'source': 'latest_follower', 'template': 'Latest: {value}', 'theme': 'molten'}},
    ]
    e.call('PUT', f"/api/v1/overlays/{land['id']}", land)
    vert = e.call('POST', '/api/v1/overlays', {'name': 'Vertical 1080x1920', 'preset': 'blank'})
    vert.update(width=1080, height=1920)
    vert['widgets'] = [
        {'id': 'alerts', 'kind': 'alerts', 'x': 40, 'y': 120, 'w': 1000, 'h': 500, 'config': {'rule_ids': None, 'theme': 'molten'}},
        {'id': 'chat', 'kind': 'chat', 'x': 40, 'y': 1100, 'w': 1000, 'h': 700, 'config': {'fade_after_s': None, 'font_size': 28, 'hide_bots': True, 'hide_commands': True, 'max_messages': 20, 'platforms': ['twitch'], 'show_badges': True, 'show_platform': True, 'theme': 'molten'}},
        {'id': 'tag', 'kind': 'layer', 'x': 40, 'y': 40, 'w': 600, 'h': 80, 'config': {'type': 'text', 'text': 'LIVE'}},
        {'id': 'pic', 'kind': 'layer', 'x': 880, 'y': 40, 'w': 160, 'h': 160, 'config': {'type': 'image', 'media': media['id']}},
    ]
    e.call('PUT', f"/api/v1/overlays/{vert['id']}", vert)
    named = e.call('POST', '/api/v1/overlays', {'name': 'Alerts for combo rules', 'preset': 'alerts_only'})
    named['widgets'][0]['config']['rule_ids'] = ['combo', 'sub-tiers', 'yt-money']
    e.call('PUT', f"/api/v1/overlays/{named['id']}", named)
    e.call('POST', '/api/v1/overlays', {'name': 'Chat only', 'preset': 'chat_only'})
    e.call('POST', f"/api/v1/designs/{scene['id']}/use", {})  # an overlay made from a scene (carries a design ref)

    # -- tips: saved through the mock relay (made-up names and test-looking secrets, nothing real)
    e.call('PUT', '/api/v1/tips', {
        'handle': 'seed-streamer', 'display_name': 'Seed Streamer', 'message': 'Thanks for the support!',
        'razorpay': {'page_url': 'https://rzp.io/l/seedstreamer', 'page_id': 'plink_TestSeed0001', 'test_mode': True},
        'kofi': {'page_url': 'https://ko-fi.com/seedstreamer', 'secret': 'kofi-fixture'},
        'stripe': {'page_url': 'https://buy.stripe.com/test_seedstreamer', 'secret': 'whsec_fixture'},
    })

    snap = snapshot(e)
    snap['match'] = match_matrix(e)
    notes.append('relay calls: ' + ', '.join(relay.seen[:6]))
    snap['notes'] = notes
    json.dump(snap, open(os.path.join(out, 'expected.json'), 'w'), indent=1, sort_keys=True)
finally:
    e.stop(); relay.stop()

# Fold the write-ahead log into the database so the zip holds one consistent file.
import sqlite3
db = sqlite3.connect(os.path.join(home, 'ferrocast.db'))
db.execute('PRAGMA wal_checkpoint(TRUNCATE)'); db.close()
for extra in ('ferrocast.db-wal', 'ferrocast.db-shm'):
    p = os.path.join(home, extra)
    if os.path.exists(p) and os.path.getsize(p) == 0: os.remove(p)

zp = os.path.join(out, 'home-3.8.6.zip')
with zipfile.ZipFile(zp, 'w', zipfile.ZIP_DEFLATED) as z:
    for dp, _, fs in os.walk(home):
        for f in fs:
            if f in RUN_MARKERS: continue  # the engine was stopped hard: its run notes would read as a crash
            full = os.path.join(dp, f)
            z.write(full, os.path.relpath(full, home))
shutil.rmtree(home)
print('wrote', zp, 'notes:', notes)
