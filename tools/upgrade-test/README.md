# 3.8.6 -> 4.0 upgrade test

A Ferrocast **3.8.6** data home, made through the 3.8.6 HTTP API (not by hand) on a new empty folder, and a
script that opens it with another build and checks nothing was lost. No real data: names, secrets and links
are made up (the Stripe/Ko-fi "secrets" are short fixture words; the relay is a local mock).

## Run it against a build
```
cargo build -p ferrocast-headless            # the build to test (4.0 or later)
python3 tools/upgrade-test/check-upgrade.py target/debug/ferrocast-headless --relay
```
- Unpacks `home-3.8.6.zip` into a new temp folder (the fixture is never touched), starts the headless engine on it,
  and compares what its API shows with `expected.json`: overlays, designs, the alert design in use, alert rules and
  their order, tips settings, media, themes, every overlay's browser-source URL, and which alert rule and look answers a
  test alert for each of 200 (platform, kind, amount) cells.
- `--relay` also starts `mock_relay.py` and gives it to the engine as `FERROCAST_RELAY_URL`, and saves the tips settings
  again through it. `--log <file>` keeps the engine log (default: a temp file). `--fixture <dir>` uses another fixture.
- Prints CHANGED / MISSING (a failure), ADDED (new fields, listed only), the log's ERROR/WARN lines, and exits 1 on a
  change, a loss, a different rule order or a log ERROR. About a minute.
- Known 4.0 differences are in `compare.py` (`KNOWN`): POST /api/v1/test with `facebook` + `tip` now 400, `tips` + `tip`
  accepted, `youtube` + `platform_gift` fires a Jewels sample. Each such cell is checked for its expected 4.0 answer (a missing
  cell, a 500 or the old answer fails). Add a line there for a difference made on purpose; never to hide a real one.
- The migrated picture's bytes are compared with the file in the 3.8.6 home, and with `--relay` the tips re-save must
  reach the mock relay (`PUT /v1/tips/config`).

## Unit tests (no engine needed)
```
python3 -m unittest discover -s tools/upgrade-test
```
They cover the comparison, the mock relay and the fixture itself (zip and expected.json belong together, nothing in
them looks like a real key or a personal path). They are not run by CI (like `tools/test_store_add.py`).

## What is inside the home
- Media: 1 picture (1x1 png).
- Designs: 3 own designs: alert design "My molten alerts" (the alert design in use), scene "BRB screen", theme
  "Night stream theme" (2 screens, with the alert design above).
- Overlays (5): "Main 1080p" (starter widgets + text, image, latest-follower label), "Vertical 1080x1920" (alerts, chat
  for Twitch only, text, image), "Alerts for combo rules" (alerts widget limited to rules `combo`, `sub-tiers`,
  `yt-money`), "Chat only", and one made from the scene design (carries a design reference).
- Alert rules (13, in this order): the 8 starter rules `follow sub gift bits superchat tip raid redeem`, then
  `combo` (follow + raid on Twitch + Kick), `sub-tiers` (5 looks with conditions: months >= 12, tier >= 3,
  any(gifted, message), all(months >= 6, message), a weight), `yt-money` (tip + paid_message on YouTube, amount >= 500 INR),
  `raid-twitch` (disabled, interrupt on), `redeem-kick-twitch`. The starter rules were narrowed to platforms
  (follow: youtube; sub: youtube+kick; raid: youtube+kick+facebook; tip: twitch+kick+tips+facebook; superchat:
  twitch+kick+facebook; redeem: kick), so overlapping rules decide by order.
- Tips settings: saved through `mock_relay.py`: handle `seed-streamer`, Razorpay (page id, test mode), Ko-fi and Stripe
  pages; the relay keeps secrets, the home keeps only `has_secret`; page/webhook links hold the mock's old port (ignored
  by the check).
- Not covered: a real relay, the dashboard UI, and the clone-platform route.

## Make the fixture again (only when the 3.8.6 shape must change; it is a record of 3.8.6)
Stand in the root of a **3.8.6** checkout (branch obs-parity) with its `ferrocast-headless` built, and give the path of
this script from the 4.0 tree:
```
python3 <path to>/tools/upgrade-test/make-386-home.py target/debug/ferrocast-headless <out dir>
```
It writes `home-3.8.6.zip` and `expected.json` (and an `engine-386.log`, which git ignores) into `<out dir>`. It uses the
example designs in `crates/core/fixtures/designs` of the folder you stand in (or set `FC_FIXTURES`).

Files: `fc386.py` (start headless on a data folder, pair, call the API, list the 200 cells), `mock_relay.py`,
`compare.py`, `check-upgrade.py`, `make-386-home.py`, `test_upgrade_test.py`.
