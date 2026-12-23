#!/usr/bin/env bash
# Tests deploy/dodo-keys.sh against a fake Dodo (deploy/tests/fake_dodo.py), in a temporary
# relay folder, without Docker:
#   deploy/tests/dodo-keys.test.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/../dodo-keys.sh"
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

start_fake() { # [ENV=val …] → sets $api
  env "$@" python3 -I "$here/fake_dodo.py" >"$tmp/port" &
  pids+=($!)
  for _ in $(seq 50); do [[ -s "$tmp/port" ]] && break; sleep 0.1; done
  api="http://127.0.0.1:$(cat "$tmp/port")"
  rm -f "$tmp/port"
}
fresh_relay() {
  rm -rf "$tmp/relay"
  mkdir -p "$tmp/relay/state"
  printf 'RELAY_PUBLIC_URL=https://ferrocast-relay.clearcraftlabs.com\nKICK_CLIENT_ID=kid\nKICK_CLIENT_SECRET=ksecret\nRAZORPAY_KEY_ID=rzp_live_keep\nPADDLE_ENV=sandbox\n' >"$tmp/relay/relay.env"
  chmod 600 "$tmp/relay/relay.env"
}
run() { # <stdin> [args…] → output in $out, status in $code
  local input=$1
  shift
  set +e
  out="$(printf '%b' "$input" | RELAY_DIR="$tmp/relay" DODO_API="$api" NO_RESTART=1 "$script" "$@" 2>&1)"
  code=$?
  set -e
}
v() { grep -E "^$1=" "$tmp/relay/relay.env" | tail -n 1 | cut -d= -f2-; }

API_KEY=dodo_test_FakeKeyForTestsOnly000001
WEBHOOK='whsec_ZG9kby10ZXN0LXdlYmhvb2sta2V5LTMyYnl0ZXMhISE='
good="test\n$API_KEY\n$WEBHOOK\n"

echo "dodo-keys.sh"
start_fake SEED=empty
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
run "staging\n"
is "refuses an unknown mode" "$code" 1
has "says nothing changed" "$out" "Nothing was changed"
run "live\n$API_KEY\n"
is "refuses a test key in live mode" "$code" 1
has "explains the live mismatch" "$out" "isn't a live-mode"
run "test\ndodo_live_FakeKeyForTestsOnly000001\n"
is "refuses a live key in test mode" "$code" 1
has "explains the test mismatch" "$out" "isn't a test-mode"
run "test\nnot-a-key\n"
is "refuses a malformed key" "$code" 1
run "test\n$API_KEY\nwrong\n"
is "refuses a webhook secret without whsec_" "$code" 1
run "test\n$API_KEY\nwhsec_not*base64!\n"
is "refuses a non-base64 webhook secret" "$code" 1
run "test\ndodo_test_WrongKeyWrongKeyWrong0001\n$WEBHOOK\n"
is "refuses a key Dodo rejects (401)" "$code" 1
has "explains the rejection" "$out" "rejected this API key"
is "relay.env untouched after the refusals" "$(cat "$tmp/relay/relay.env")" "$before"

# Creates both products when missing, writes DODO_* and shared settings, never leaks secrets.
run "$good"
is "creates products and saves settings" "$code" 0
is "mode saved" "$(v DODO_MODE)" test
is "api key saved" "$(v DODO_API_KEY)" "$API_KEY"
is "webhook secret saved" "$(v DODO_WEBHOOK_SECRET)" "$WEBHOOK"
is "monthly product saved" "$(v DODO_PRODUCT_MONTHLY)" pdt_Fake000001
is "yearly product saved" "$(v DODO_PRODUCT_YEARLY)" pdt_Fake000002
is "sales stay closed" "$(v PRO_SALES_OPEN)" false
is "other settings kept" "$(v KICK_CLIENT_SECRET)" ksecret
is "Razorpay's settings kept" "$(v RAZORPAY_KEY_ID)" rzp_live_keep
is "Paddle's settings kept" "$(v PADDLE_ENV)" sandbox
emailkey="$(v PRO_EMAIL_KEY)"
is "an email hash key (64 hex digits)" "$(grep -cE '^[0-9a-f]{64}$' <<<"$emailkey")" 1
hasnt "never prints the API key" "$out" "$API_KEY"
hasnt "never prints the webhook secret" "$out" "$WEBHOOK"
hasnt "never prints the email key" "$out" "$emailkey"
has "prints the webhook URL" "$out" "https://ferrocast-relay.clearcraftlabs.com/billing/dodo/webhook"
has "lists subscription.active" "$out" "subscription.active"
has "lists subscription.plan_changed" "$out" "subscription.plan_changed"
has "lists payment.succeeded" "$out" "payment.succeeded"
has "lists refund.succeeded" "$out" "refund.succeeded"
has "lists dispute.opened" "$out" "dispute.opened"
has "lists dispute.lost" "$out" "dispute.lost"
is "relay.env stays 0600" "$(stat -c %a "$tmp/relay/relay.env" 2>/dev/null || stat -f %Lp "$tmp/relay/relay.env")" 600
is "a backup was taken" "$(find "$tmp/relay/state" -name 'env-backup-*' | wc -l | tr -d ' ')" 1
is "no duplicate lines" "$(grep -c '^DODO_API_KEY=' "$tmp/relay/relay.env")" 1
is "no curl credentials are left" "$(find "$tmp/relay/state" -name 'dodo.*' | wc -l | tr -d ' ')" 0

# Re-running against the same server reuses the created products and keeps PRO_EMAIL_KEY.
run "$good"
is "running again reuses products" "$code" 0
is "still monthly pdt_Fake000001" "$(v DODO_PRODUCT_MONTHLY)" pdt_Fake000001
is "still yearly pdt_Fake000002" "$(v DODO_PRODUCT_YEARLY)" pdt_Fake000002
is "the email key never changes" "$(v PRO_EMAIL_KEY)" "$emailkey"
is "still one line each" "$(grep -c '^DODO_MODE=' "$tmp/relay/relay.env")" 1

# A bad key (401) when DODO_* is already configured leaves existing relay.env intact.
before_bad_auth="$(cat "$tmp/relay/relay.env")"
run "test\ndodo_test_WrongKeyWrongKeyWrong0001\n$WEBHOOK\n"
is "bad key (401) refused with existing config" "$code" 1
is "existing relay.env untouched/restored on 401" "$(cat "$tmp/relay/relay.env")" "$before_bad_auth"

# --status prints mode, key prefix only, and product ids, never any secret.
run "" --status
is "status works" "$code" 0
has "status shows the mode" "$out" "test"
has "status shows key prefix only" "$out" "dodo_test_…"
has "status shows monthly product" "$out" "pdt_Fake000001"
has "status shows yearly product" "$out" "pdt_Fake000002"
has "status shows the key agrees with the mode" "$out" "Mode matches key: yes"
hasnt "status hides the API key" "$out" "$API_KEY"
hasnt "status hides the webhook secret" "$out" "$WEBHOOK"
hasnt "status hides the email key" "$out" "$emailkey"

# A relay.env edited by hand to a mixed-up mode is flagged.
sed -i.bak 's/^DODO_MODE=.*/DODO_MODE=live/' "$tmp/relay/relay.env"
rm -f "$tmp/relay/relay.env.bak"
run "" --status
has "status flags a mode that doesn't match the key" "$out" "Mode matches key: no"

# --disable removes all DODO_* lines (including DODO_RETURN_URL if set) and keeps everything else.
printf 'DODO_RETURN_URL=https://example.com/ret\n' >>"$tmp/relay/relay.env"
run "" --disable
is "disable works" "$code" 0
is "all DODO_* lines removed" "$(grep -c '^DODO_' "$tmp/relay/relay.env" || true)" 0
is "other settings kept after disable" "$(v KICK_CLIENT_SECRET)" ksecret
is "Razorpay's settings kept after disable" "$(v RAZORPAY_KEY_ID)" rzp_live_keep
is "Paddle's settings kept after disable" "$(v PADDLE_ENV)" sandbox
is "email key kept after disable" "$(v PRO_EMAIL_KEY)" "$emailkey"
run "" --status
has "status after disable says off" "$out" "off"
run "" --disable
is "disable twice exits 0" "$code" 0
has "disable twice says it is already off" "$out" "already off"
run "" --frobnicate
is "refuses an unknown option" "$code" 1

# Reusing pre-existing products never calls POST /products (proven with FAIL_CREATE=1).
start_fake SEED=existing FAIL_CREATE=1
fresh_relay
run "$good"
is "reuses existing products without POST /products" "$code" 0
is "reused monthly product id saved" "$(v DODO_PRODUCT_MONTHLY)" pdt_ExistingMonthly01
is "reused yearly product id saved" "$(v DODO_PRODUCT_YEARLY)" pdt_ExistingYearly02

# Partial catalog: reuses existing monthly and creates missing yearly.
start_fake SEED=partial
fresh_relay
run "$good"
is "partial catalog reuses monthly and creates yearly" "$code" 0
is "partial kept monthly product" "$(v DODO_PRODUCT_MONTHLY)" pdt_ExistingMonthly01
is "partial created yearly product" "$(v DODO_PRODUCT_YEARLY)" pdt_Fake000001

# List view with integer price + price_detail (missing interval) falls back to GET /products/{id}.
start_fake SEED=list_detail FAIL_CREATE=1
fresh_relay
run "$good"
is "list_detail fallback reuses products via detail endpoint" "$code" 0
is "list_detail monthly product id saved" "$(v DODO_PRODUCT_MONTHLY)" pdt_DetailMonthly01
is "list_detail yearly product id saved" "$(v DODO_PRODUCT_YEARLY)" pdt_DetailYearly02

# Real Dodo API keys can contain dots (e.g. dodo_test_AbCd.EfGh).
DOT_KEY="dodo_test_AbCd1234.EfGh5678"
start_fake SEED=existing DODO_TEST_KEY="$DOT_KEY"
fresh_relay
run "test\n$DOT_KEY\n$WEBHOOK\n"
is "accepts Dodo API keys containing dots" "$code" 0
is "dotted API key saved" "$(v DODO_API_KEY)" "$DOT_KEY"

# Products with wrong price, currency, interval, or non-recurring type are refused (never edited).
for case_info in \
  "wrong_price:costs 500 cents, not 1300" \
  "wrong_currency:currency is EUR, not USD" \
  "wrong_interval:interval is Month, not Year" \
  "one_cycle:subscription term is 1 Month, shorter than 2 years" \
  "one_time:one_time_price" \
  "wrong_discount:discount is 50, not 0" \
  "ppp_enabled:purchasing_power_parity is enabled" \
  "tax_inclusive:tax_inclusive is enabled" \
  "truncated:stopped before searching all pages"; do
  seed="${case_info%%:*}"
  expect="${case_info#*:}"
  start_fake SEED="$seed"
  fresh_relay
  before="$(cat "$tmp/relay/relay.env")"
  run "$good"
  is "refuses $seed product" "$code" 1
  has "explains $seed failure" "$out" "$expect"
  is "relay.env untouched ($seed)" "$(cat "$tmp/relay/relay.env")" "$before"
done

# Product creation failure (500) leaves relay.env untouched.
start_fake SEED=empty FAIL_CREATE=1
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
run "$good"
is "refuses when POST /products fails" "$code" 1
is "relay.env untouched after POST failure" "$(cat "$tmp/relay/relay.env")" "$before"

# A write to relay.env that fails halfway (disk full): the shell has already emptied the
# file when `cat` fails, so the script must put the backup back.
start_fake SEED=existing
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
mkdir -p "$tmp/bin"
# shellcheck disable=SC2016 # the stub's own $1 and $@, expanded when it runs
printf '#!/bin/sh\ncase "$1" in */state/env.*) exit 1 ;; esac\nexec /bin/cat "$@"\n' >"$tmp/bin/cat"
chmod +x "$tmp/bin/cat"
set +e
out="$(printf '%b' "$good" | PATH="$tmp/bin:$PATH" RELAY_DIR="$tmp/relay" DODO_API="$api" NO_RESTART=1 "$script" 2>&1)"
code=$?
set -e
is "a failed write fails the run" "$code" 1
has "says relay.env was put back" "$out" "put back as it was"
is "relay.env is exactly as before (after a failed write)" "$(cat "$tmp/relay/relay.env")" "$before"
is "no temporary copy (it holds the keys) is left" "$(find "$tmp/relay/state" -name 'env.*' | wc -l | tr -d ' ')" 0
is "no curl credentials are left" "$(find "$tmp/relay/state" -name 'dodo.*' | wc -l | tr -d ' ')" 0
rm -rf "${tmp:?}/bin"

# Failure mid-transaction (after DODO_MODE is written, before DODO_API_KEY write even runs):
# awk fails on the second call, so the transaction rollback must still restore the backup.
start_fake SEED=existing
fresh_relay
before="$(cat "$tmp/relay/relay.env")"
real_awk="$(command -v awk)"
mkdir -p "$tmp/bin"
# shellcheck disable=SC2016 # the stub's own $K and $@, expanded when it runs
printf '#!/bin/sh\nif [ "${K:-}" = "DODO_API_KEY" ]; then exit 1; fi\nexec "%s" "$@"\n' "$real_awk" >"$tmp/bin/awk"
chmod +x "$tmp/bin/awk"
set +e
out="$(printf '%b' "$good" | PATH="$tmp/bin:$PATH" RELAY_DIR="$tmp/relay" DODO_API="$api" NO_RESTART=1 "$script" 2>&1)"
code=$?
set -e
is "mid-transaction failure fails the run" "$code" 1
has "mid-transaction failure restores relay.env" "$out" "put back as it was"
is "relay.env is exactly as before (mid-transaction failure)" "$(cat "$tmp/relay/relay.env")" "$before"
rm -rf "${tmp:?}/bin"

if ((fails)); then
  echo "$fails failed"
  exit 1
fi
echo "All dodo-keys.sh tests passed."
