#!/usr/bin/env bash
# Ferrocast Pro's Paddle Billing settings on the relay server (Pro paid outside India, in US
# dollars), typed on the server only: the keys never pass through a chat, a command line, the
# Mac or GitHub. Installed as /opt/ferrocast-relay/paddle-keys.sh by deploy/relay-ci-setup.sh.
# From your Mac:
#
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/paddle-keys.sh'            set the keys and prices
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/paddle-keys.sh --status'   what's set (no secrets)
#   ssh -t <server> 'sudo -u deploy /opt/ferrocast-relay/paddle-keys.sh --disable'  switch Paddle off
#
# It asks for the mode (sandbox or live), the API key and the webhook secret (both hidden), the
# client-side token, and the Pro product and its two prices (US$13 a month, US$129 a year,
# made by hand in Paddle). It checks Paddle accepts the key and that both prices are what
# Ferrocast sells, backs up relay.env, saves the settings, restarts the relay, and prints what
# to set in Paddle. Anything failing puts relay.env back as it was.
#
# The relay keeps Paddle off when the mode and the key or token don't match (a sandbox key
# with PADDLE_ENV=live, say), so a mix-up can't charge anyone. The sales switch is the same one
# as for Razorpay (razorpay-keys.sh --sales open|closed): Pro is not sold until you open it.
set -euo pipefail

DIR="${RELAY_DIR:-/opt/ferrocast-relay}"
ENV_FILE="$DIR/relay.env"
STATE_DIR="$DIR/state"
# Overridable for tests only (the base address of the Paddle API, no trailing slash).
PADDLE_API="${PADDLE_API:-}"
NO_RESTART="${NO_RESTART:-0}"
WEBHOOK_URL="https://ferrocast-relay.clearcraftlabs.com/billing/paddle/webhook"
CHECKOUT_URL="https://ferrocast.clearcraftlabs.com/checkout/"
EVENTS="transaction.completed, subscription.created, subscription.activated, subscription.updated,
              subscription.past_due, subscription.paused, subscription.resumed, subscription.canceled,
              adjustment.created, adjustment.updated"
# Pro's international prices in US cents. The relay refuses checkout when the Paddle price it
# reads doesn't match (crates/relay/src/billing/access.rs).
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
WRITING=0
TMP=""
work=""
# Any exit in the middle of rewriting relay.env (a failed write, a signal) puts the backup
# back, so relay.env is never left cut short. relay.env is rewritten in place, not replaced
# by a rename: its folder belongs to root, so deploy can't make files there.
on_exit() {
  local code=$?
  # The new contents and curl's file hold the keys: never leave them lying around.
  [[ -n "$TMP" ]] && rm -f "$TMP"
  [[ -n "$work" ]] && rm -rf "$work"
  if [[ "$WRITING" == 1 && -n "$BACKUP" ]]; then
    if cp "$BACKUP" "$ENV_FILE" 2>/dev/null; then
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
# setv <name> <value>: the value reaches awk through its environment, never its arguments
# (which any user on the server can see in `ps`). Needs a backup first. An empty <value> as
# the third argument "drop" removes the line instead.
setv() {
  [[ -n "$BACKUP" ]] || die "Internal error: no backup before changing relay.env. Nothing was changed."
  # $DIR belongs to root; the state folder is deploy's.
  TMP="$(mktemp "$STATE_DIR/env.XXXXXX")"
  K="$1" V="$2" D="${3:-}" awk 'BEGIN { k = ENVIRON["K"]; v = ENVIRON["V"]; drop = ENVIRON["D"] == "drop"; done = 0 }
    index($0, k "=") == 1 { if (!done && !drop) print k "=" v; done = 1; next } { print }
    END { if (!done && !drop) print k "=" v }' "$ENV_FILE" >"$TMP"
  # Same file (same owner and 0600), new contents.
  WRITING=1
  cat "$TMP" >"$ENV_FILE"
  WRITING=0
  rm -f "$TMP"
  TMP=""
  chmod 600 "$ENV_FILE"
}
# backup: copies relay.env into the state folder and sets $BACKUP.
backup() {
  BACKUP="$STATE_DIR/env-backup-$(date +%y%m%d%H%M%S)"
  cp "$ENV_FILE" "$BACKUP"
  chmod 600 "$BACKUP"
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
  WRITING=1
  cp "$1" "$ENV_FILE"
  WRITING=0
  restart || true
  die "$2 relay.env was put back as it was."
}

# set_or_missing <name>: never the value.
set_or_missing() { [[ -n "$(value "$1")" ]] && echo set || echo missing; }

status() {
  local mode key token consistent=yes
  mode="$(value PADDLE_ENV)"
  key="$(value PADDLE_API_KEY)"
  token="$(value PADDLE_CLIENT_TOKEN)"
  echo "Paddle mode:     ${mode:-off (PADDLE_ENV not set)}"
  echo "API key:         $(set_or_missing PADDLE_API_KEY)"
  echo "Webhook secret:  $(set_or_missing PADDLE_WEBHOOK_SECRET)"
  echo "Client token:    $(set_or_missing PADDLE_CLIENT_TOKEN)"
  echo "Product:         $(value PADDLE_PRODUCT_ID)"
  echo "Monthly price:   $(value PADDLE_PRICE_MONTHLY)"
  echo "Yearly price:    $(value PADDLE_PRICE_YEARLY)"
  case "$mode" in
    sandbox) [[ "$key" == pdl_sdbx_apikey_* || -z "$key" ]] || consistent=no
             [[ "$token" == test_* || -z "$token" ]] || consistent=no ;;
    live) [[ "$key" == pdl_live_apikey_* || -z "$key" ]] || consistent=no
          [[ "$token" == live_* || -z "$token" ]] || consistent=no ;;
    "") ;;
    *) consistent=no ;;
  esac
  echo "Mode matches keys: $consistent"
  echo "Email hash key:  $(set_or_missing PRO_EMAIL_KEY)"
  echo "Pro on sale:     $(value PRO_SALES_OPEN)"
}

case "${1:-}" in
  --status)
    status
    exit 0
    ;;
  --disable)
    [[ -n "$(value PADDLE_ENV)" ]] || { echo "Paddle is already off."; exit 0; }
    backup
    setv PADDLE_ENV "" drop
    restart || put_back "$BACKUP" "The relay didn't come back healthy."
    echo "✓ Paddle is off (PADDLE_ENV removed, the other Paddle settings kept), relay restarted."
    exit 0
    ;;
  "") ;;
  *) die "Unknown option '$1'. Use no option, --status, or --disable." ;;
esac

read -r -p "Paddle mode (sandbox or live): " MODE
MODE="$(printf '%s' "$MODE" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')"
case "$MODE" in
  sandbox)
    KEY_PREFIX=pdl_sdbx_apikey_
    TOKEN_PREFIX=test_
    API="${PADDLE_API:-https://sandbox-api.paddle.com}"
    ;;
  live)
    KEY_PREFIX=pdl_live_apikey_
    TOKEN_PREFIX=live_
    API="${PADDLE_API:-https://api.paddle.com}"
    ;;
  *) die "Type sandbox or live. Nothing was changed." ;;
esac
read -r -s -p "API key (${KEY_PREFIX}…, hidden): " API_KEY
echo
API_KEY="$(printf '%s' "$API_KEY" | tr -d '[:space:]')"
[[ "$API_KEY" == "$KEY_PREFIX"* && "$API_KEY" =~ ^pdl_(sdbx|live)_apikey_[A-Za-z0-9_]{16,120}$ ]] ||
  die "That isn't a $MODE-mode Paddle API key (it starts ${KEY_PREFIX}). Nothing was changed."
read -r -s -p "Webhook secret (pdl_ntfset_…, hidden): " WEBHOOK_SECRET
echo
WEBHOOK_SECRET="$(printf '%s' "$WEBHOOK_SECRET" | tr -d '[:space:]')"
[[ "$WEBHOOK_SECRET" =~ ^pdl_ntfset_[A-Za-z0-9_]{10,120}$ ]] ||
  die "That doesn't look like a Paddle webhook secret (pdl_ntfset_…). Nothing was changed."
read -r -p "Client-side token (${TOKEN_PREFIX}…): " CLIENT_TOKEN
CLIENT_TOKEN="$(printf '%s' "$CLIENT_TOKEN" | tr -d '[:space:]')"
[[ "$CLIENT_TOKEN" == "$TOKEN_PREFIX"* && "$CLIENT_TOKEN" =~ ^(test|live)_[A-Za-z0-9]{16,80}$ ]] ||
  die "That isn't a $MODE-mode client-side token (it starts ${TOKEN_PREFIX}). Nothing was changed."
read -r -p "Product id of Ferrocast Pro (pro_01…): " PRODUCT_ID
PRODUCT_ID="$(printf '%s' "$PRODUCT_ID" | tr -d '[:space:]')"
[[ "$PRODUCT_ID" =~ ^pro_[0-9a-z]{16,40}$ ]] || die "That doesn't look like a Paddle product id. Nothing was changed."
read -r -p "Price id of US\$13 a month (pri_01…): " PRICE_MONTHLY
PRICE_MONTHLY="$(printf '%s' "$PRICE_MONTHLY" | tr -d '[:space:]')"
[[ "$PRICE_MONTHLY" =~ ^pri_[0-9a-z]{16,40}$ ]] || die "That doesn't look like a Paddle price id. Nothing was changed."
read -r -p "Price id of US\$129 a year (pri_01…): " PRICE_YEARLY
PRICE_YEARLY="$(printf '%s' "$PRICE_YEARLY" | tr -d '[:space:]')"
[[ "$PRICE_YEARLY" =~ ^pri_[0-9a-z]{16,40}$ ]] || die "That doesn't look like a Paddle price id. Nothing was changed."
[[ "$PRICE_MONTHLY" != "$PRICE_YEARLY" ]] || die "The monthly and yearly prices are the same id. Nothing was changed."

# The key goes to curl in a private file (0600, removed on exit), never on a command line.
work="$(mktemp -d "$STATE_DIR/pdl.XXXXXX")"
printf 'header = "Authorization: Bearer %s"\nheader = "Paddle-Version: 1"\n' "$API_KEY" >"$work/auth"
# paddle_get <path> → the body in $work/out, prints the HTTP status
paddle_get() {
  curl -s -o "$work/out" -w '%{http_code}' -m 30 -K "$work/auth" "$API$1" </dev/null || echo 000
}
# check_price <price id> <period: month|year> <cents>: Paddle says it is Pro's active USD price.
check_price() {
  local code
  code="$(paddle_get "/prices/$1")"
  case "$code" in
    200) ;;
    401 | 403) die "Paddle rejected this API key for $1 (wrong key, the other mode's key, or it lacks price.read). Nothing was changed." ;;
    404) die "Paddle has no price $1 in $MODE mode. Nothing was changed." ;;
    *) die "Couldn't reach Paddle to check $1. Nothing was changed; try again." ;;
  esac
  python3 -I -c 'import json, sys
d = json.load(open(sys.argv[1])).get("data") or {}
cycle = d.get("billing_cycle") or {}
price = d.get("unit_price") or {}
bad = []
if d.get("id") != sys.argv[2]: bad.append("a different price came back")
if d.get("product_id") != sys.argv[3]: bad.append("it belongs to another product")
if d.get("status") != "active": bad.append("it is not active")
if cycle.get("interval") != sys.argv[4] or cycle.get("frequency") != 1: bad.append("it does not bill every " + sys.argv[4])
if price.get("currency_code") != "USD": bad.append("it is not in US dollars")
if str(price.get("amount")) != sys.argv[5]: bad.append("it costs " + str(price.get("amount")) + " cents, not " + sys.argv[5])
if bad:
    print("; ".join(bad)); sys.exit(1)' "$work/out" "$1" "$PRODUCT_ID" "$2" "$3" ||
    die "Price $1 isn't Ferrocast Pro's $2 price (see above). Nothing was changed."
}
check_price "$PRICE_MONTHLY" month "$MONTHLY_CENTS"
check_price "$PRICE_YEARLY" year "$YEARLY_CENTS"
echo "✓ Paddle accepted the $MODE key; both prices are Pro's (US\$13 a month, US\$129 a year)."

backup
b="$BACKUP"
echo "✓ Backed up relay.env to ${b#"$DIR"/}"
setv PADDLE_ENV "$MODE"
setv PADDLE_API_KEY "$API_KEY"
setv PADDLE_WEBHOOK_SECRET "$WEBHOOK_SECRET"
setv PADDLE_CLIENT_TOKEN "$CLIENT_TOKEN"
setv PADDLE_PRODUCT_ID "$PRODUCT_ID"
setv PADDLE_PRICE_MONTHLY "$PRICE_MONTHLY"
setv PADDLE_PRICE_YEARLY "$PRICE_YEARLY"
[[ -n "$(value PRO_SALES_OPEN)" ]] || setv PRO_SALES_OPEN false
# Keys the stored email hashes: the same key Razorpay uses, made once and never changed
# (changing it would stop Restore from matching existing subscriptions).
if [[ -z "$(value PRO_EMAIL_KEY)" ]]; then
  setv PRO_EMAIL_KEY "$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
fi

echo "Restarting the relay so it reads them…"
restart || put_back "$b" "The relay didn't come back healthy with the new settings."
echo "✓ Relay restarted. Paddle: $MODE. Pro on sale: $(value PRO_SALES_OPEN)."

cat <<EOT

Now in Paddle ($MODE mode):
  Checkout → Checkout settings → Default payment link : $CHECKOUT_URL
  Developer tools → Notifications → the destination (the secret you typed above belongs to it):
    URL    : $WEBHOOK_URL
    Events : $EVENTS

The website must already serve $CHECKOUT_URL, and Paddle must have approved the domain.
Check with --status. Switch Paddle off again with --disable.
EOT
