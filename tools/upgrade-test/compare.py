"""The comparison used by check-upgrade.py: what the 3.8.6 API showed against what another build shows."""
import json, re

# Differences made on purpose in 4.0 (POST /api/v1/test): reported as known, not as failures.
KNOWN = ('/match/facebook|tip|',           # facebook is no alert platform any more: 400
         '/match/tips|tip|',               # tips is accepted now
         '/match/youtube|platform_gift|')  # YouTube jewels sample added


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


def compare(want, got, known=KNOWN):
    """Returns a dict: changed, missing, added (known ones taken out), known (how many were),
    order_ok (same alert rule ids in the same order)."""
    want, got = norm(want), norm(got)
    want.pop('notes', None); got.pop('notes', None)
    changed, missing, added = [], [], []
    diff(want, got, '', changed, missing, added)
    is_known = lambda item: item[0].startswith(tuple(known))
    n_known = sum(1 for item in changed + missing + added if is_known(item))
    return {
        'changed': [i for i in changed if not is_known(i)],
        'missing': [i for i in missing if not is_known(i)],
        'added': [i for i in added if not is_known(i)],
        'known': n_known,
        'order_ok': [r['id'] for r in want.get('alert_rules', [])] == [r['id'] for r in got.get('alert_rules', [])],
    }
