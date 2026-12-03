"""The comparison used by check-upgrade.py: what the 3.8.6 API showed against what another build shows."""
import hashlib, json, re, zipfile

# Differences made on purpose in 4.0 (POST /api/v1/test). A cell with a known difference is not
# skipped: its 4.0 answer is checked, so a missing cell, a 500, a wrong rule or a wrong look still
# fails. Key: the cell's prefix. Value: (what 4.0 should answer, the cell prefix of 3.8.6's own answer
# that 4.0 must now give too; None when 4.0 refuses with 400).
KNOWN = {
    '/match/facebook|tip|': ('refused with 400 (facebook is no alert platform any more)', None),
    '/match/tips|tip|': ('the rule and look a Twitch tip gets (tips is accepted now)', 'twitch|tip|'),
    '/match/youtube|platform_gift|': ('the rule and look a Twitch Bits gift gets (the jewels sample was added)', 'twitch|platform_gift|'),
}


def norm(x):
    """JSON copy of x with the local server port made the same everywhere."""
    s = json.dumps(x, sort_keys=True)
    return json.loads(re.sub(r'http://127\.0\.0\.1:\d+', 'http://HOST', s))


def diff(a, b, path, changed, missing, added):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in a:
            if k not in b: missing.append((f'{path}/{k}', a[k]))
            else: diff(a[k], b[k], f'{path}/{k}', changed, missing, added)
        for k in b:
            if k not in a: added.append((f'{path}/{k}', b[k]))
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b): changed.append((path + ' (length)', len(a), len(b)))
        for i, (x, y) in enumerate(zip(a, b)):
            ident = x['id'] if isinstance(x, dict) and 'id' in x else i
            diff(x, y, f'{path}[{ident}]', changed, missing, added)
    elif a != b or type(a) is not type(b):
        changed.append((path, a, b))


def _known_ok(answer, key, prefix, baseline, wm):
    if baseline is None:
        return answer == {'refused': 400}
    if not isinstance(answer, dict):
        return False
    # The cell has the same amount as this one in the baseline platform's cells.
    base = wm.get(baseline + key.split('|')[-1])
    return bool(base) and isinstance(answer.get('rule'), str) and (
        (answer.get('rule'), answer.get('variation')) == (base.get('rule'), base.get('variation')))


def compare(want, got, known=KNOWN):
    """Returns a dict: changed, missing, added, known (how many cells had their known 4.0 answer
    checked), order_ok (same alert rule ids in the same order). A known cell that is missing, or whose
    answer is not the expected 4.0 one, is reported in `missing` or `changed` like any other."""
    want, got = norm(want), norm(got)
    want.pop('notes', None); got.pop('notes', None)
    changed, missing, added = [], [], []
    n_known = 0
    wm, gm = want.get('match', {}), got.get('match', {})
    for key in [k for k in wm if any(f'/match/{k}'.startswith(p) for p in known)]:
        prefix = next(p for p in known if f'/match/{key}'.startswith(p))
        meaning, baseline = known[prefix]
        n_known += 1
        if key not in gm:
            missing.append((f'/match/{key}', wm[key]))
        elif not _known_ok(gm[key], key, prefix, baseline, wm):
            changed.append((f'/match/{key}', f'4.0 should: {meaning}', gm[key]))
        wm.pop(key); gm.pop(key, None)
    diff(want, got, '', changed, missing, added)
    return {
        'changed': changed,
        'missing': missing,
        'added': added,
        'known': n_known,
        'order_ok': [r['id'] for r in want.get('alert_rules', [])] == [r['id'] for r in got.get('alert_rules', [])],
    }


def relay_put_after(before, after):
    """Whether the calls the mock relay saw between two looks include the tips config being sent."""
    return any(c.split('?')[0] == 'PUT /v1/tips/config' for c in after[len(before):])


def zip_media_sha256(zip_path):
    """sha256 of every media file in the 3.8.6 home, by media id: what the upgrade has to keep."""
    z = zipfile.ZipFile(zip_path)
    return {n.split('/', 1)[1]: hashlib.sha256(z.read(n)).hexdigest()
            for n in z.namelist() if n.startswith('media/') and not n.endswith('/')}
