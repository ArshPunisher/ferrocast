#!/usr/bin/env bash
# Ferrocast Pro's Dodo Payments settings on the relay server (Pro paid outside India, in US
# dollars), typed on the server only: the keys never pass through a chat, a command line, the
# Mac or GitHub. Installed as /opt/ferrocast-relay/dodo-keys.sh by deploy/relay-ci-setup.sh.
# From your Mac:
#
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/dodo-keys.sh'            set the keys & products
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/dodo-keys.sh --status'   what's set (no secrets)
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/dodo-keys.sh --disable'  switch Dodo off
#
# It asks for the mode (test or live), the API key and the webhook secret (both hidden). It
# checks Dodo accepts the key, finds or creates the two recurring USD products ("Ferrocast Pro
# monthly" at US$13, "Ferrocast Pro yearly" at US$129; never editing a product whose price is
# wrong), backs up relay.env, saves the settings, restarts the relay, and prints what to set
# in Dodo. Anything failing puts relay.env back as it was.
#
# The relay keeps Dodo off when the mode and key don't match (a test key with DODO_MODE=live,
# say), so a mix-up can't charge anyone. The sales switch is the same one as for Razorpay
# (razorpay-keys.sh --sales open|closed): Pro is not sold until you open it.
set -euo pipefail

DIR="${RELAY_DIR:-/opt/ferrocast-relay}"
ENV_FILE="$DIR/relay.env"
STATE_DIR="$DIR/state"
# Overridable for tests only (the base address of the Dodo API, no trailing slash).
DODO_API="${DODO_API:-}"
NO_RESTART="${NO_RESTART:-0}"
WEBHOOK_URL="https://ferrocast-relay.clearcraftlabs.com/billing/dodo/webhook"
RETURN_URL="https://ferrocast.clearcraftlabs.com/checkout/"
EVENTS="subscription.active, subscription.renewed, subscription.updated, subscription.on_hold,
              subscription.paused, subscription.unpaused, subscription.past_due, subscription.cancelled,
              subscription.expired, subscription.failed, subscription.plan_changed, payment.succeeded,
              refund.succeeded, dispute.opened, dispute.lost"
MONTHLY_NAME="Ferrocast Pro monthly"
YEARLY_NAME="Ferrocast Pro yearly"
MONTHLY_CENTS=1300
YEARLY_CENTS=12900

die() {
  echo "$*" >&2
  exit 1
}

# `sudo -u deploy` keeps the caller's working directory, which deploy may not read.
cd "$DIR" 2>/dev/null || die "No $DIR: install the relay first (deploy/deploy-relay.sh)."
[[ -f "$ENV_FILE" ]] || die "No $ENV_FILE: install the relay first (deploy/deploy-relay.sh)."
[[ -w "$ENV_FILE" ]] || die "Can't write $ENV_FILE: run this as deploy (sudo -u deploy …)."
umask 077
mkdir -p "$STATE_DIR"
# One change at a time, and never during a deploy (both restart the relay).
if command -v flock >/dev/null; then
  exec 9>"$STATE_DIR/deploy.lock"
  flock -n 9 || die "A relay deploy is running; try again when it finishes."
fi

# Read as plain KEY=value lines, never executed.
value() { grep -E "^$1=" "$ENV_FILE" | tail -n 1 | cut -d= -f2- || true; }
# The backup taken before relay.env is changed, whether a write to it is under way, the
# temporary copy being written, and curl's credentials folder.
BACKUP=""
TX_ACTIVE=0
RESTARTING=0
TMP=""
work=""
# Any exit in the middle of changing relay.env or restarting the relay (a failed write, a
# signal) puts the backup back, so relay.env is never left partial or out of sync. relay.env
# is rewritten in place, not replaced by a rename: its folder belongs to root, so deploy
# can't make files there.
on_exit() {
  local code=$?
  # The new contents and curl's file hold the keys: never leave them lying around.
  [[ -n "$TMP" ]] && rm -f "$TMP"
  [[ -n "$work" ]] && rm -rf "$work"
  if [[ "$TX_ACTIVE" == 1 && -n "$BACKUP" ]]; then
    local was_restarting=$RESTARTING
    TX_ACTIVE=0
    RESTARTING=0
    trap '' INT TERM HUP
    if cp "$BACKUP" "$ENV_FILE" 2>/dev/null; then
      chmod 600 "$ENV_FILE" 2>/dev/null || true
      [[ "$was_restarting" == 1 ]] && { restart || true; }
      echo "Writing relay.env failed; it was put back as it was." >&2
    else
      echo "Writing relay.env failed and it couldn't be put back: copy ${BACKUP#"$DIR"/} over it by hand." >&2
    fi
    exit 1
  fi
  exit "$code"
}
trap on_exit EXIT
trap 'exit 1' INT TERM HUP

commit_env() {
  # Same file (same owner and 0600), new contents.
  cat "$TMP" >"$ENV_FILE"
  rm -f "$TMP"
  TMP=""
  chmod 600 "$ENV_FILE"
}

# setv <name> <value>: the value reaches awk through its environment, never its arguments
# (which any user on the server can see in `ps`). Needs a backup first.
setv() {
  [[ -n "$BACKUP" ]] || die "Internal error: no backup before changing relay.env. Nothing was changed."
  # $DIR belongs to root; the state folder is deploy's.
  TMP="$(mktemp "$STATE_DIR/env.XXXXXX")"
  K="$1" V="$2" awk 'BEGIN { k = ENVIRON["K"]; v = ENVIRON["V"]; done = 0 }
    index($0, k "=") == 1 { if (!done) print k "=" v; done = 1; next } { print }
    END { if (!done) print k "=" v }' "$ENV_FILE" >"$TMP"
  commit_env
}

# drop_dodo: removes every DODO_* line from relay.env. Needs a backup first.
drop_dodo() {
  [[ -n "$BACKUP" ]] || die "Internal error: no backup before changing relay.env. Nothing was changed."
  TMP="$(mktemp "$STATE_DIR/env.XXXXXX")"
  awk '!/^DODO_[A-Z0-9_]+=/' "$ENV_FILE" >"$TMP"
  commit_env
}

# backup: copies relay.env into the state folder, sets $BACKUP, and starts a rollback transaction.
backup() {
  BACKUP="$STATE_DIR/env-backup-$(date +%y%m%d%H%M%S)"
  cp "$ENV_FILE" "$BACKUP"
  chmod 600 "$BACKUP"
  TX_ACTIVE=1
}

# restart: recreate the relay container with the live version, wait until it's healthy.
restart() {
  [[ "$NO_RESTART" == 1 ]] && { echo "(restart skipped)"; return 0; }
  local image=ferrocast-relay tag=latest live
  live="$(cat "$STATE_DIR/current" 2>/dev/null || true)"
  if [[ -n "$live" ]]; then image=ghcr.io/arshpunisher/ferrocast-relay tag="$live"; fi
  RELAY_IMAGE="$image" RELAY_TAG="$tag" docker compose -f "$DIR/docker-compose.yml" --project-directory "$DIR" \
    up -d --no-deps --force-recreate relay >/dev/null 2>&1 || return 1
  local deadline=$((SECONDS + 90)) health
  while ((SECONDS < deadline)); do
    health="$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{end}}' ferrocast-relay 2>/dev/null || true)"
    [[ "$health" == healthy ]] && return 0
    sleep 3
  done
  return 1
}
# put_back <backup> <why>: undo, restart on the old settings, and fail.
put_back() {
  TX_ACTIVE=0
  RESTARTING=0
  if cp "$1" "$ENV_FILE" 2>/dev/null; then
    chmod 600 "$ENV_FILE" 2>/dev/null || true
    restart || true
    die "$2 relay.env was put back as it was."
  else
    die "$2 Couldn't put relay.env back: copy ${1#"$DIR"/} over it by hand."
  fi
}

# set_or_missing <name>: never the value.
set_or_missing() { [[ -n "$(value "$1")" ]] && echo set || echo missing; }

key_status() {
  case "$1" in
    "") echo missing ;;
    dodo_test_*) echo "set (dodo_test_…)" ;;
    dodo_live_*) echo "set (dodo_live_…)" ;;
    *) echo "set (unknown prefix)" ;;
  esac
}

status() {
  local mode key ret consistent=yes
  mode="$(value DODO_MODE)"
  key="$(value DODO_API_KEY)"
  ret="$(value DODO_RETURN_URL)"
  echo "Dodo mode:       ${mode:-off (DODO_MODE not set)}"
  echo "API key:         $(key_status "$key")"
  echo "Webhook secret:  $(set_or_missing DODO_WEBHOOK_SECRET)"
  echo "Monthly product: $(value DODO_PRODUCT_MONTHLY)"
  echo "Yearly product:  $(value DODO_PRODUCT_YEARLY)"
  [[ -n "$ret" ]] && echo "Return URL:      $ret"
  case "$mode" in
    test) [[ "$key" == dodo_test_* || -z "$key" ]] || consistent=no ;;
    live) [[ "$key" == dodo_live_* || -z "$key" ]] || consistent=no ;;
    "") ;;
    *) consistent=no ;;
  esac
  echo "Mode matches key: $consistent"
  echo "Email hash key:  $(set_or_missing PRO_EMAIL_KEY)"
  echo "Pro on sale:     $(value PRO_SALES_OPEN)"
}

case "${1:-}" in
  --status)
    status
    exit 0
    ;;
  --disable)
    grep -qE '^DODO_[A-Z0-9_]+=' "$ENV_FILE" || { echo "Dodo is already off."; exit 0; }
    backup
    drop_dodo
    RESTARTING=1
    restart || put_back "$BACKUP" "The relay didn't come back healthy."
    TX_ACTIVE=0
    RESTARTING=0
    echo "✓ Dodo is off (DODO_* settings removed), relay restarted."
    exit 0
    ;;
  "") ;;
  *) die "Unknown option '$1'. Use no option, --status, or --disable." ;;
esac

read -r -p "Dodo mode (test or live): " MODE
MODE="$(printf '%s' "$MODE" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')"
case "$MODE" in
  test)
    KEY_PREFIX=dodo_test_
    API="${DODO_API:-https://test.dodopayments.com}"
    ;;
  live)
    KEY_PREFIX=dodo_live_
    API="${DODO_API:-https://live.dodopayments.com}"
    ;;
  *) die "Type test or live. Nothing was changed." ;;
esac
API="${API%/}"

read -r -s -p "API key (${KEY_PREFIX}…, hidden): " API_KEY
echo
API_KEY="$(printf '%s' "$API_KEY" | tr -d '[:space:]')"
[[ "$API_KEY" == "$KEY_PREFIX"* && "$API_KEY" =~ ^dodo_(test|live)_[A-Za-z0-9._-]{8,200}$ ]] ||
  die "That isn't a $MODE-mode Dodo API key (it starts ${KEY_PREFIX}). Nothing was changed."

read -r -s -p "Webhook secret (whsec_…, hidden): " WEBHOOK_SECRET
echo
WEBHOOK_SECRET="$(printf '%s' "$WEBHOOK_SECRET" | tr -d '[:space:]')"
[[ "$WEBHOOK_SECRET" == whsec_* ]] ||
  die "That doesn't look like a Dodo webhook secret (whsec_…). Nothing was changed."
# Validate via stdin so the secret never appears in argv / ps.
printf '%s' "$WEBHOOK_SECRET" | python3 -I -c 'import base64, sys
s = sys.stdin.read()
try:
    b = base64.b64decode(s[6:], validate=True)
except Exception:
    sys.exit(1)
sys.exit(0 if len(b) > 0 else 1)' ||
  die "That webhook secret isn't valid base64 after whsec_. Nothing was changed."

# The key goes to curl in a private file (0600, removed on exit), never on a command line.
work="$(mktemp -d "$STATE_DIR/dodo.XXXXXX")"
printf 'header = "Authorization: Bearer %s"\n' "$API_KEY" >"$work/auth"
chmod 600 "$work/auth"

dodo_api() { # <method> <path> [json body on stdin] -> body in $work/out, prints the HTTP status
  local method=$1 path=$2
  if [[ "$method" == POST ]]; then
    curl -s -o "$work/out" -w '%{http_code}' -m 30 -K "$work/auth" -X POST \
      -H 'Content-Type: application/json' --data-binary @- "$API$path" || echo 000
  else
    curl -s -o "$work/out" -w '%{http_code}' -m 30 -K "$work/auth" "$API$path" </dev/null || echo 000
  fi
}

# Fetch products (page_size=100; paginate only if a full page comes back).
: >"$work/pages.jsonl"
page=0
complete=0
while ((page < 50)); do
  if ((page == 0)); then
    code="$(dodo_api GET '/products?page_size=100')"
  else
    code="$(dodo_api GET "/products?page_size=100&page_number=$page")"
  fi
  case "$code" in
    200) ;;
    401 | 403) die "Dodo rejected this API key (wrong key or the other mode's key). Nothing was changed." ;;
    *) die "Couldn't reach Dodo to check the key (HTTP $code). Nothing was changed; try again." ;;
  esac
  count="$(python3 -I -c 'import json, sys
try:
    d = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(2)
items = d.get("items") if isinstance(d, dict) else None
if not isinstance(items, list):
    sys.exit(2)
with open(sys.argv[2], "a") as out:
    for item in items:
        out.write(json.dumps(item) + "\n")
print(len(items))' "$work/out" "$work/pages.jsonl" 2>/dev/null)" ||
    die "Dodo returned an unreadable product list. Nothing was changed."
  if ((count < 100)); then
    complete=1
    break
  fi
  page=$((page + 1))
done
((complete == 1)) ||
  die "Dodo returned more than 5,000 products; stopped before searching all pages. Nothing was changed."

# If Dodo's list view omits payment_frequency_interval on a candidate, fetch GET /products/{id}.
need_details="$(python3 -I -c 'import json, re, sys
wants = {sys.argv[2], sys.argv[3]}
for line in open(sys.argv[1]):
    p = json.loads(line)
    if p.get("archived") is True or p.get("name") not in wants:
        continue
    if p.get("is_recurring") is False:
        continue
    pr = p.get("price") if isinstance(p.get("price"), dict) else (p.get("price_detail") if isinstance(p.get("price_detail"), dict) else {})
    if pr.get("type") == "one_time_price":
        continue
    if pr.get("payment_frequency_interval") is None:
        pid = p.get("product_id", "")
        if isinstance(pid, str) and re.fullmatch(r"[A-Za-z0-9_-]{1,128}", pid):
            print(pid)' "$work/pages.jsonl" "$MONTHLY_NAME" "$YEARLY_NAME")"

mkdir -p "$work/details"
if [[ -n "$need_details" ]]; then
  while IFS= read -r pid; do
    [[ -n "$pid" ]] || continue
    code="$(dodo_api GET "/products/$pid")"
    case "$code" in
      200) cp "$work/out" "$work/details/$pid.json" ;;
      401 | 403) die "Dodo rejected inspecting product $pid (HTTP $code). Nothing was changed." ;;
      *) die "Couldn't reach Dodo to inspect product $pid (HTTP $code). Nothing was changed; try again." ;;
    esac
  done <<<"$need_details"
fi

# Inspect both products BEFORE creating anything or touching relay.env.
lookup="$(python3 -I -c 'import json, os, re, sys

def load_detail(details_dir, pid):
    path = os.path.join(details_dir, pid + ".json")
    if os.path.isfile(path):
        try:
            return json.load(open(path))
        except Exception:
            pass
    return None

def check_product(p, details_dir, want_cents, want_interval):
    pid = p.get("product_id")
    if not isinstance(pid, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", pid):
        return False, "missing or invalid product_id"
    detail = load_detail(details_dir, pid)
    src = detail if isinstance(detail, dict) else p
    if src.get("is_recurring") is False:
        return False, "it is not recurring"
    pr = src.get("price") if isinstance(src.get("price"), dict) else None
    pd = src.get("price_detail") if isinstance(src.get("price_detail"), dict) else None
    pr_obj = pr or pd or {}
    ptype = pr_obj.get("type")
    if ptype is not None and ptype != "recurring_price":
        return False, f"price type is {ptype}, not recurring_price"
    amount = pr_obj.get("price") if "price" in pr_obj else src.get("price")
    currency = pr_obj.get("currency") if pr_obj.get("currency") is not None else src.get("currency")
    interval = pr_obj.get("payment_frequency_interval")
    freq_count = pr_obj.get("payment_frequency_count")
    discount = pr_obj.get("discount")
    discount_bps = pr_obj.get("discount_bps")
    ppp = pr_obj.get("purchasing_power_parity")
    tax_inc = pr_obj.get("tax_inclusive") if "tax_inclusive" in pr_obj else src.get("tax_inclusive")
    term_count = pr_obj.get("subscription_period_count")
    term_unit = pr_obj.get("subscription_period_interval")
    errs = []
    # Dodo ends a subscription after its term: one as short as a single payment would never renew.
    months = {"day": 1 / 30, "week": 7 / 30, "month": 1, "year": 12}
    if term_count is not None or term_unit is not None:
        unit = months.get(str(term_unit).lower()) if isinstance(term_unit, str) else None
        if isinstance(term_count, bool) or not isinstance(term_count, int) or unit is None or term_count * unit < 24:
            errs.append(f"subscription term is {term_count} {term_unit}, shorter than 2 years (it would stop renewing)")
    if isinstance(amount, bool) or not isinstance(amount, int) or amount != want_cents:
        errs.append(f"costs {amount} cents, not {want_cents}")
    if currency != "USD":
        errs.append(f"currency is {currency}, not USD")
    if not isinstance(interval, str) or interval.lower() != want_interval.lower():
        errs.append(f"interval is {interval}, not {want_interval}")
    if freq_count is not None and (isinstance(freq_count, bool) or freq_count != 1):
        errs.append(f"frequency count is {freq_count}, not 1")
    if discount is not None and (isinstance(discount, bool) or discount != 0):
        errs.append(f"discount is {discount}, not 0")
    if discount_bps is not None and (isinstance(discount_bps, bool) or discount_bps != 0):
        errs.append(f"discount_bps is {discount_bps}, not 0")
    if ppp is not None and ppp is not False:
        errs.append("purchasing_power_parity is enabled")
    if tax_inc is True:
        errs.append("tax_inclusive is enabled")
    if errs:
        return False, "; ".join(errs)
    return True, pid

items = [json.loads(line) for line in open(sys.argv[1]) if line.strip()]
details_dir = sys.argv[2]
specs = [
    (sys.argv[3], int(sys.argv[4]), "Month"),
    (sys.argv[5], int(sys.argv[6]), "Year"),
]
results = []
for name, cents, interval in specs:
    cands = [p for p in items if p.get("archived") is not True and p.get("name") == name]
    if not cands:
        results.append("")
        continue
    matched = None
    bad_msgs = []
    for p in cands:
        ok, info = check_product(p, details_dir, cents, interval)
        if ok:
            matched = info
            break
        pid = p.get("product_id", "?")
        bad_msgs.append(f"{pid}: {info}")
    if matched is None:
        print(f"Product \"{name}\" already exists in Dodo with the wrong price ({bad_msgs[0]}). Fix or archive it in Dodo (never edited by this script). Nothing was changed.", file=sys.stderr)
        sys.exit(1)
    results.append(matched)

print(results[0])
print(results[1])' "$work/pages.jsonl" "$work/details" "$MONTHLY_NAME" "$MONTHLY_CENTS" "$YEARLY_NAME" "$YEARLY_CENTS")" || exit 1

PRODUCT_MONTHLY="$(printf '%s\n' "$lookup" | sed -n '1p')"
PRODUCT_YEARLY="$(printf '%s\n' "$lookup" | sed -n '2p')"

create_product() { # <name> <cents> <interval: Month|Year> -> prints product_id
  local name=$1 cents=$2 interval=$3 body code pid
  body="$(python3 -I -c 'import json, sys
print(json.dumps({
    "name": sys.argv[1],
    "tax_category": "saas",
    "price": {
        "type": "recurring_price",
        "currency": "USD",
        "price": int(sys.argv[2]),
        "discount": 0,
        "purchasing_power_parity": False,
        "tax_inclusive": False,
        "payment_frequency_count": 1,
        "payment_frequency_interval": sys.argv[3],
        "subscription_period_count": 10,
        "subscription_period_interval": "Year",
    },
}))' "$name" "$cents" "$interval")"
  code="$(printf '%s' "$body" | dodo_api POST /products)"
  case "$code" in
    200 | 201) ;;
    401 | 403) die "Dodo rejected creating '$name' (key lacks product write permission, HTTP $code). Nothing was changed." ;;
    *) die "Dodo couldn't create '$name' (HTTP $code). Nothing was changed; try again." ;;
  esac
  pid="$(python3 -I -c 'import json, re, sys
d = json.load(open(sys.argv[1]))
pid = d.get("product_id", "")
if not isinstance(pid, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", pid):
    sys.exit(1)
pr = d.get("price") if isinstance(d.get("price"), dict) else (d.get("price_detail") if isinstance(d.get("price_detail"), dict) else {})
if pr:
    amt = pr.get("price")
    cur = pr.get("currency")
    itv = pr.get("payment_frequency_interval")
    if amt is not None and amt != int(sys.argv[2]): sys.exit(1)
    if cur is not None and cur != "USD": sys.exit(1)
    if itv is not None and str(itv).lower() != sys.argv[3].lower(): sys.exit(1)
print(pid)' "$work/out" "$cents" "$interval" 2>/dev/null || true)"
  [[ -n "$pid" ]] || die "Dodo created '$name' but returned an unexpected product payload. Nothing was changed."
  echo "$pid"
}

if [[ -n "$PRODUCT_MONTHLY" ]]; then
  monthly_state="reused $PRODUCT_MONTHLY"
else
  PRODUCT_MONTHLY="$(create_product "$MONTHLY_NAME" "$MONTHLY_CENTS" Month)"
  monthly_state="created $PRODUCT_MONTHLY"
fi

if [[ -n "$PRODUCT_YEARLY" ]]; then
  yearly_state="reused $PRODUCT_YEARLY"
else
  PRODUCT_YEARLY="$(create_product "$YEARLY_NAME" "$YEARLY_CENTS" Year)"
  yearly_state="created $PRODUCT_YEARLY"
fi

[[ "$PRODUCT_MONTHLY" != "$PRODUCT_YEARLY" ]] ||
  die "Monthly and yearly resolved to the same product id ($PRODUCT_MONTHLY). Nothing was changed."

echo "✓ Dodo accepted the $MODE key; products ready (monthly: $monthly_state; yearly: $yearly_state)."

backup
b="$BACKUP"
echo "✓ Backed up relay.env to ${b#"$DIR"/}"
setv DODO_MODE "$MODE"
setv DODO_API_KEY "$API_KEY"
setv DODO_WEBHOOK_SECRET "$WEBHOOK_SECRET"
setv DODO_PRODUCT_MONTHLY "$PRODUCT_MONTHLY"
setv DODO_PRODUCT_YEARLY "$PRODUCT_YEARLY"
[[ -n "$(value PRO_SALES_OPEN)" ]] || setv PRO_SALES_OPEN false
# Keys the stored email hashes: the same key Razorpay and Paddle use, made once and never
# changed (changing it would stop Restore from matching existing subscriptions).
if [[ -z "$(value PRO_EMAIL_KEY)" ]]; then
  setv PRO_EMAIL_KEY "$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
fi

echo "Restarting the relay so it reads them…"
RESTARTING=1
restart || put_back "$b" "The relay didn't come back healthy with the new settings."
TX_ACTIVE=0
RESTARTING=0
echo "✓ Relay restarted. Dodo: $MODE. Pro on sale: $(value PRO_SALES_OPEN)."

cat <<EOT

Now in Dodo ($MODE mode):
  Developer → Webhooks → Add Webhook (the whsec_… secret you typed above belongs to it):
    URL    : $WEBHOOK_URL
    Events : $EVENTS

Default return URL is $RETURN_URL (set DODO_RETURN_URL only to override).
Check with --status. Switch Dodo off again with --disable.
EOT
