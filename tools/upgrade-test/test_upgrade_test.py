#!/usr/bin/env python3
"""Unit tests for the upgrade test's own logic (no engine needed): the comparison, the mock relay and
the checked-in fixture. Run: python3 -m unittest discover -s tools/upgrade-test"""
import json, os, re, stat, sys, tempfile, time, unittest, urllib.request, zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from compare import compare, KNOWN, relay_put_after, zip_media_sha256
from mock_relay import MockRelay
from fc386 import run_markers, RUN_MARKERS, Engine


def snap(**kw):
    base = {'alert_rules': [{'id': 'a', 'platforms': ['twitch']}, {'id': 'b', 'platforms': []}],
            'overlays': [{'id': 'o', 'url': 'http://127.0.0.1:1111/o/t/'}],
            'match': {'twitch|follow|None': {'rule': 'a', 'variation': 'a-default'}}}
    base.update(kw)
    return base


class CompareTests(unittest.TestCase):
    def test_same_snapshot_has_no_differences(self):
        r = compare(snap(), snap())
        self.assertEqual((r['changed'], r['missing'], r['added'], r['known']), ([], [], [], 0))
        self.assertTrue(r['order_ok'])

    def test_the_local_port_is_not_a_difference(self):
        got = snap(overlays=[{'id': 'o', 'url': 'http://127.0.0.1:2222/o/t/'}])
        self.assertEqual(compare(snap(), got)['changed'], [])

    def test_a_changed_rule_pick_is_reported_with_its_path(self):
        got = snap(match={'twitch|follow|None': {'rule': 'b', 'variation': 'a-default'}})
        r = compare(snap(), got)
        self.assertEqual(r['changed'], [('/match/twitch|follow|None/rule', 'a', 'b')])

    def test_a_lost_value_and_a_new_field(self):
        got = snap(match={'twitch|follow|None': {'rule': 'a', 'extra': 1}})
        r = compare(snap(), got)
        self.assertEqual([m[0] for m in r['missing']], ['/match/twitch|follow|None/variation'])
        self.assertEqual([a[0] for a in r['added']], ['/match/twitch|follow|None/extra'])

    def test_rule_order_change_is_caught(self):
        got = snap(alert_rules=list(reversed(snap()['alert_rules'])))
        r = compare(snap(), got)
        self.assertFalse(r['order_ok'])
        self.assertTrue(r['changed'])  # the ids moved places

    def test_a_list_that_got_shorter_is_a_change(self):
        got = snap(alert_rules=snap()['alert_rules'][:1])
        self.assertIn(('/alert_rules (length)', 2, 1), compare(snap(), got)['changed'])

    def test_a_number_that_became_a_string_is_a_change(self):
        r = compare({'x': 200}, {'x': '200'})
        self.assertEqual(r['changed'], [('/x', 200, '200')])

    def test_known_cells_are_checked_for_their_4_0_answer_not_skipped(self):
        base = {'twitch|tip|1': {'rule': 'tip', 'variation': 'tip-default'}}
        want = {'match': {**base, 'facebook|tip|1': {'rule': 'tip'}}}
        got = {'match': {'twitch|tip|1': {'rule': 'other', 'variation': 'x'}, 'facebook|tip|1': {'refused': 400}}}
        r = compare(want, got)
        self.assertEqual([c[0] for c in r['changed']], ['/match/twitch|tip|1/rule', '/match/twitch|tip|1/variation'])
        self.assertEqual(r['known'], 1)
        self.assertEqual(r['missing'] + r['added'], [])
        self.assertIn('/match/tips|tip|', KNOWN)

    def test_a_known_cell_that_is_missing_or_wrong_still_fails(self):
        tip = {'rule': 'tip', 'variation': 'tip-default'}
        gift = {'rule': 'bits', 'variation': 'bits-default'}
        want = {'match': {'twitch|tip|1': tip, 'twitch|platform_gift|1': gift, 'facebook|tip|1': tip,
                          'tips|tip|1': {'refused': 400}, 'youtube|platform_gift|1': {'refused': 400}}}
        good = {'twitch|tip|1': tip, 'twitch|platform_gift|1': gift, 'facebook|tip|1': {'refused': 400},
                'tips|tip|1': tip, 'youtube|platform_gift|1': gift}
        self.assertEqual(compare(want, {'match': good})['changed'], [])
        # missing cell
        r = compare(want, {'match': {k: v for k, v in good.items() if k != 'facebook|tip|1'}})
        self.assertEqual([m[0] for m in r['missing']], ['/match/facebook|tip|1'])
        # each of these is wrong: the old answer, an error, no alert, a null rule, a wrong rule, a wrong look
        for key, bad in [('facebook|tip|1', tip), ('facebook|tip|1', {'refused': 500}),
                         ('youtube|platform_gift|1', {'no_alert': True}), ('tips|tip|1', {'rule': None}),
                         ('tips|tip|1', {'rule': 'wrong-rule', 'variation': 'tip-default'}),
                         ('youtube|platform_gift|1', {'rule': 'bits', 'variation': 'other'})]:
            with self.subTest(key=key, bad=bad):
                r = compare(want, {'match': {**good, key: bad}})
                self.assertIn(f'/match/{key}', [c[0] for c in r['changed']])

    def test_notes_are_ignored(self):
        self.assertEqual(compare(snap(notes=['a']), snap(notes=['b']))['changed'], [])


class UpgradeEvidenceTests(unittest.TestCase):
    def test_the_tips_resave_must_reach_the_relay(self):
        before = ['POST /v1/installs']
        self.assertFalse(relay_put_after(before, before))
        self.assertFalse(relay_put_after(before, before + ['GET /v1/link']))
        self.assertTrue(relay_put_after(before, before + ['PUT /v1/tips/config']))
        # An earlier PUT (before the re-save) does not count.
        old = before + ['PUT /v1/tips/config']
        self.assertFalse(relay_put_after(old, old))

    def test_the_media_bytes_come_from_the_3_8_6_home_and_match_its_list(self):
        got = zip_media_sha256(os.path.join(HERE, 'home-3.8.6.zip'))
        want = json.load(open(os.path.join(HERE, 'expected.json')))
        self.assertEqual(sorted(got), sorted(m['id'] for m in want['media']))
        self.assertTrue(all(re.fullmatch(r'[0-9a-f]{64}', h) for h in got.values()))
        # Lost or changed bytes are a difference to the comparison.
        r = compare({'media_sha256': got}, {'media_sha256': {k: 'unreadable: 404' for k in got}})
        self.assertEqual(len(r['changed']), len(got))


class MockRelayTests(unittest.TestCase):
    def setUp(self):
        self.relay = MockRelay()
        self.addCleanup(self.relay.stop)

    def call(self, method, path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(self.relay.url + path, data=data, method=method)
        if data: req.add_header('content-type', 'application/json')
        with urllib.request.urlopen(req, timeout=10) as res:
            raw = res.read()
            return res.status, json.loads(raw) if raw else None

    def test_install_and_tips_config(self):
        status, v = self.call('POST', '/v1/installs')
        self.assertEqual((status, v['install_id']), (200, 'mock-install-0001'))
        _, v = self.call('PUT', '/v1/tips/config', {'handle': 'h', 'kofi': {'page_url': 'https://ko-fi.com/h', 'secret': 'x'}})
        self.assertEqual(v['config']['kofi']['has_secret'], True)
        self.assertNotIn('"secret"', json.dumps(v))
        self.assertTrue(v['page_url'].endswith('/t/h'))
        self.assertEqual(self.call('DELETE', '/v1/tips/config')[0], 204)
        self.assertEqual(self.relay.unexpected, [])

    def test_anything_else_is_404_and_remembered(self):
        with self.assertRaises(urllib.error.HTTPError) as cm:
            self.call('GET', '/v1/nothing')
        self.assertEqual(cm.exception.code, 404)
        self.assertEqual(self.relay.unexpected, ['GET /v1/nothing'])


class EngineStartTests(unittest.TestCase):
    """The engine helper against a fake engine (a script), so a start that goes wrong is seen to
    clean up after itself."""

    def fake(self, body):
        d = tempfile.mkdtemp(prefix='fake-engine-')
        self.addCleanup(lambda: __import__('shutil').rmtree(d, ignore_errors=True))
        path = os.path.join(d, 'engine.py')
        open(path, 'w').write('#!%s\nimport os, sys, time\nopen(%r, "w").write(str(os.getpid()))\n%s' % (sys.executable, os.path.join(d, 'pid'), body))
        os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
        return path, os.path.join(d, 'pid'), os.path.join(d, 'log')

    def alive(self, pidfile):
        time.sleep(0.2)
        pid = int(open(pidfile).read())
        try:
            os.kill(pid, 0)
        except OSError:
            return False
        # a child that was stopped but not yet reaped by the test is not "running"
        return os.popen('ps -o stat= -p %d' % pid).read().strip()[:1] not in ('', 'Z')

    def test_an_engine_that_goes_quiet_before_the_pairing_line_times_out_and_is_stopped(self):
        binary, pid, log = self.fake('print("Ferrocast is running at http://127.0.0.1:1", flush=True)\ntime.sleep(60)\n')
        t = time.time()
        with self.assertRaises(RuntimeError) as cm:
            Engine(binary, os.path.dirname(pid), 1, log, startup_timeout=1)
        self.assertLess(time.time() - t, 20)
        self.assertIn(log, str(cm.exception))
        self.assertFalse(self.alive(pid), 'the child must not be left running')

    def test_a_pairing_request_that_fails_stops_the_engine_before_raising(self):
        # Nothing listens on the printed address, so the pairing call raises.
        binary, pid, log = self.fake(
            'print("Ferrocast is running at http://127.0.0.1:9", flush=True)\n'
            'print("  http://127.0.0.1:9/app/#pair=abc", flush=True)\ntime.sleep(60)\n')
        with self.assertRaises(Exception):
            Engine(binary, os.path.dirname(pid), 9, log)
        self.assertFalse(self.alive(pid), 'the child must not be left running')


class FixtureTests(unittest.TestCase):
    def test_zip_and_expected_json_belong_together(self):
        names = zipfile.ZipFile(os.path.join(HERE, 'home-3.8.6.zip')).namelist()
        self.assertIn('ferrocast.db', names)
        want = json.load(open(os.path.join(HERE, 'expected.json')))
        self.assertEqual(len(want['alert_rules']), 13)
        self.assertEqual(len(want['overlays']), 5)
        self.assertEqual(len(want['match']), 200)
        self.assertEqual(want['tips']['handle'], 'seed-streamer')

    def test_the_zip_has_no_run_notes_that_the_engine_would_read_as_a_crash(self):
        # running.json (and its .bak) left in a data folder make the next start offer Safe Mode:
        # the fixture would start in it, and a headless run could not get past that screen.
        names = zipfile.ZipFile(os.path.join(HERE, 'home-3.8.6.zip')).namelist()
        self.assertEqual(run_markers(names), [])

    def test_the_run_note_check_sees_them_at_any_depth(self):
        self.assertEqual(RUN_MARKERS, ('running.json', 'running.json.bak'))
        names = ['ferrocast.db', 'running.json', 'sub/running.json.bak', 'media/running.jsonx']
        self.assertEqual(run_markers(names), ['running.json', 'sub/running.json.bak'])

    def test_the_generator_leaves_the_run_notes_out(self):
        src = open(os.path.join(HERE, 'make-386-home.py')).read()
        self.assertIn('RUN_MARKERS', src)
        self.assertIn('if f in RUN_MARKERS: continue', src)

    def test_nothing_in_it_looks_like_a_real_secret_or_a_personal_path(self):
        z = zipfile.ZipFile(os.path.join(HERE, 'home-3.8.6.zip'))
        texts = [open(os.path.join(HERE, f), errors='replace').read()
                 for f in os.listdir(HERE) if f.endswith(('.py', '.md', '.json')) and f != os.path.basename(__file__)]
        texts += [z.read(n).decode('latin-1') for n in z.namelist()]
        pattern = re.compile(r'(whsec_[A-Za-z0-9]{16,}|sk_(live|test)_[A-Za-z0-9]{8,}|rk_live_|AKIA[0-9A-Z]{12,}|ghp_[A-Za-z0-9]{20,}'
                             r'|xox[bap]-|-----BEGIN [A-Z ]*PRIVATE KEY|/Users/[a-z])')
        for t in texts:
            self.assertIsNone(pattern.search(t), pattern.search(t) and pattern.search(t).group(0))


if __name__ == '__main__':
    unittest.main()
