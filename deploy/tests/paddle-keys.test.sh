#!/usr/bin/env bash
# Tests deploy/paddle-keys.sh against a fake Paddle (deploy/tests/fake_paddle.py), in a
# temporary relay folder, without Docker:
#   deploy/tests/paddle-keys.test.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/../paddle-keys.sh"
fails=0
ok() { printf '  ok   %s\n' "$1"; }
bad() { printf '  FAIL %s\n' "$1"; fails=$((fails + 1)); }
is() { if [[ "$2" == "$3" ]]; then ok "$1"; else bad "$1: got '$2'"; fi; }
has() { if grep -q -- "$3" <<<"$2"; then ok "$1"; else bad "$1: no '$3' in: $2"; fi; }
hasnt() { if grep -q -- "$3" <<<"$2"; then bad "$1: found '$3'"; else ok "$1"; fi; }

tmp="$(mktemp -d)"
pids=()
cleanup() {
  for p in "${pids[@]}"; do
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  done
  rm -rf "$tmp"
}
trap cleanup EXIT

start_fake() { # [ENV=1 …] → sets $api
  env "$@" python3 -I "$here/fake_paddle.py" >"$tmp/port" &
  pids+=($!)
  for _ in $(seq 50); do [[ -s "$tmp/port" ]] && break; sleep 0.1; done
  api="http://127.0.0.1:$(cat "$tmp/port")"
  rm -f "$tmp/port"
}
fresh_relay() {
  rm -rf "$tmp/relay"
  mkdir -p "$tmp/relay/state"
  printf 'RELAY_PUBLIC_URL=https://ferrocast-relay.clearcraftlabs.com\nKICK_CLIENT_ID=kid\nKICK_CLIENT_SECRET=ksecret\nRAZORPAY_KEY_ID=rzp_live_keep\n' >"$tmp/relay/relay.env"
  chmod 600 "$tmp/relay/relay.env"
}
run() { # <stdin> [args…] → output in $out, status in $code
  local input=$1
  shift
  set +e
  out="$(printf '%b' "$input" | RELAY_DIR="$tmp/relay" PADDLE_API="$api" NO_RESTART=1 "$script" "$@" 2>&1)"
  code=$?
  set -e
}
v() { grep -E "^$1=" "$tmp/relay/relay.env" | tail -n 1 | cut -d= -f2-; }
API_KEY=pdl_sdbx_apikey_FakeKeyForTestsOnly000001
WEBHOOK=pdl_ntfset_FakeWebhookSecretForTests01
TOKEN=test_fakeclienttoken0000000001
PRODUCT=pro_01fakeproduct00000000001
MONTHLY=pri_01fakemonthly0000000001
YEARLY=pri_01fakeyearly00000000002
good="sandbox\n$API_KEY\n$WEBHOOK\n$TOKEN\n$PRODUCT\n$MONTHLY\n$YEARLY\n"

echo "paddle-keys.sh"
start_fake A=1
fresh_relay
run "staging\n"
is "refuses an unknown mode" "$code" 1
has "says nothing changed" "$out" "Nothing was changed"
run "live\n$API_KEY\n"
is "refuses a sandbox key in live mode" "$code" 1
has "explains the mismatch" "$out" "isn't a live-mode"
run "sandbox\nnot-a-key\n"
is "refuses a malformed key" "$code" 1
run "sandbox\n$API_KEY\nwrong\n"
is "refuses a malformed webhook secret" "$code" 1
run "sandbox\n$API_KEY\n$WEBHOOK\nlive_fakeclienttoken0000000001\n"
is "refuses a live token in sandbox mode" "$code" 1
run "sandbox\n$API_KEY\n$WEBHOOK\n$TOKEN\n$PRODUCT\n$MONTHLY\n$MONTHLY\n"
is "refuses one price id twice" "$code" 1
run "sandbox\npdl_sdbx_apikey_WrongKeyWrongKeyWrong0001\n$WEBHOOK\n$TOKEN\n$PRODUCT\n$MONTHLY\n$YEARLY\n"
is "refuses a key Paddle rejects" "$code" 1
has "explains the rejection" "$out" "rejected this API key"
run "sandbox\n$API_KEY\n$WEBHOOK\n$TOKEN\n$PRODUCT\npri_01nosuchprice000000009\n$YEARLY\n"
is "refuses a price Paddle doesn't have" "$code" 1
has "says Paddle has no such price" "$out" "has no price"
is "relay.env untouched after the refusals" "$(v PADDLE_ENV)" ""

run "$good"
is "saves good settings" "$code" 0
is "mode saved" "$(v PADDLE_ENV)" sandbox
is "api key saved" "$(v PADDLE_API_KEY)" "$API_KEY"
is "webhook secret saved" "$(v PADDLE_WEBHOOK_SECRET)" "$WEBHOOK"
is "client token saved" "$(v PADDLE_CLIENT_TOKEN)" "$TOKEN"
is "product saved" "$(v PADDLE_PRODUCT_ID)" "$PRODUCT"
is "monthly price saved" "$(v PADDLE_PRICE_MONTHLY)" "$MONTHLY"
is "yearly price saved" "$(v PADDLE_PRICE_YEARLY)" "$YEARLY"
is "sales stay closed" "$(v PRO_SALES_OPEN)" false
is "other settings kept" "$(v KICK_CLIENT_SECRET)" ksecret
is "Razorpay's settings kept" "$(v RAZORPAY_KEY_ID)" rzp_live_keep
emailkey="$(v PRO_EMAIL_KEY)"
is "an email hash key (64 hex digits)" "$(grep -cE '^[0-9a-f]{64}$' <<<"$emailkey")" 1
hasnt "never prints the API key" "$out" "$API_KEY"
hasnt "never prints the webhook secret" "$out" "$WEBHOOK"
hasnt "never prints the email key" "$out" "$emailkey"
has "prints the webhook URL" "$out" "https://ferrocast-relay.clearcraftlabs.com/billing/paddle/webhook"
has "prints the default payment link" "$out" "https://ferrocast.clearcraftlabs.com/checkout/"
has "lists the adjustment events" "$out" "adjustment.updated"
is "relay.env stays 0600" "$(stat -c %a "$tmp/relay/relay.env" 2>/dev/null || stat -f %Lp "$tmp/relay/relay.env")" 600
is "a backup was taken" "$(find "$tmp/relay/state" -name 'env-backup-*' | wc -l | tr -d ' ')" 1
is "no duplicate lines" "$(grep -c '^PADDLE_API_KEY=' "$tmp/relay/relay.env")" 1
is "no curl credentials are left" "$(find "$tmp/relay/state" -name 'pdl.*' | wc -l | tr -d ' ')" 0

run "$good"
is "the same settings again work" "$code" 0
is "the email key never changes" "$(v PRO_EMAIL_KEY)" "$emailkey"
is "still one line each" "$(grep -c '^PADDLE_ENV=' "$tmp/relay/relay.env")" 1

run "" --status
is "status works" "$code" 0
has "status shows the mode" "$out" "sandbox"
has "status shows the keys agree with the mode" "$out" "Mode matches keys: yes"
has "status shows the monthly price id" "$out" "$MONTHLY"
hasnt "status hides the API key" "$out" "$API_KEY"
hasnt "status hides the webhook secret" "$out" "$WEBHOOK"
hasnt "status hides the client token" "$out" "$TOKEN"

# A relay.env someone edited by hand to a mixed-up mode is flagged.
sed -i.bak 's/^PADDLE_ENV=.*/PADDLE_ENV=live/' "$tmp/relay/relay.env"
rm -f "$tmp/relay/relay.env.bak"
run "" --status
has "status flags a mode that doesn't match the keys" "$out" "Mode matches keys: no"

run "" --disable
is "disable works" "$code" 0
is "PADDLE_ENV removed" "$(grep -c '^PADDLE_ENV=' "$tmp/relay/relay.env" || true)" 0
is "the other Paddle settings stay" "$(v PADDLE_PRODUCT_ID)" "$PRODUCT"
is "Razorpay's settings still kept" "$(v RAZORPAY_KEY_ID)" rzp_live_keep
run "" --disable
has "disable twice says it is already off" "$out" "already off"
run "" --frobnicate
is "refuses an unknown option" "$code" 1

# A price with the wrong amount is refused, and nothing is written.
start_fake WRONG_AMOUNT=1
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
run "$good"
is "refuses a monthly price of the wrong amount" "$code" 1
has "says what it costs" "$out" "costs 500 cents, not 1300"
is "relay.env untouched" "$(cat "$tmp/relay/relay.env")" "$before"
start_fake OTHER_PRODUCT=1
run "$good"
is "refuses prices of another product" "$code" 1
has "says it belongs to another product" "$out" "another product"
is "relay.env untouched (other product)" "$(cat "$tmp/relay/relay.env")" "$before"

# A write to relay.env that fails halfway (disk full): the shell has already emptied the
# file when `cat` fails, so the script must put the backup back.
start_fake A=1
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
mkdir -p "$tmp/bin"
# shellcheck disable=SC2016 # the stub's own $1 and $@, expanded when it runs
printf '#!/bin/sh\ncase "$1" in */state/env.*) exit 1 ;; esac\nexec /bin/cat "$@"\n' >"$tmp/bin/cat"
chmod +x "$tmp/bin/cat"
set +e
out="$(printf '%b' "$good" | PATH="$tmp/bin:$PATH" RELAY_DIR="$tmp/relay" PADDLE_API="$api" NO_RESTART=1 "$script" 2>&1)"
code=$?
set -e
is "a failed write fails the run" "$code" 1
has "says relay.env was put back" "$out" "put back as it was"
is "relay.env is exactly as before (after a failed write)" "$(cat "$tmp/relay/relay.env")" "$before"
is "no temporary copy (it holds the keys) is left" "$(find "$tmp/relay/state" -name 'env.*' | wc -l | tr -d ' ')" 0
is "no curl credentials are left" "$(find "$tmp/relay/state" -name 'pdl.*' | wc -l | tr -d ' ')" 0
rm -rf "${tmp:?}/bin"

if ((fails)); then
  echo "$fails failed"
  exit 1
fi
echo "All paddle-keys.sh tests passed."
