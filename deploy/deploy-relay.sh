#!/usr/bin/env bash
# Builds the relay image, ships it to the server and (re)starts it behind its own
# Cloudflare Tunnel. Nothing else on the server is touched.
#
#   deploy/deploy-relay.sh [ssh-host]
#
# Secrets come from ../secrets/relay.env next to the repo (never committed):
#   RELAY_HOST=...            ssh host (or ~/.ssh/config alias) of the server; an
#                             argument overrides it
#   TUNNEL_TOKEN=...          from Cloudflare → Networking → Tunnels → ferrocast-relay
#   KICK_CLIENT_ID=...        from kick.com → Settings → Developer (optional until then)
#   KICK_CLIENT_SECRET=...
# Razorpay and Paddle keys for Ferrocast Pro are NOT here: they're typed on the server with
# razorpay-keys.sh and paddle-keys.sh (see deploy/README.md), and this script keeps them as
# they are. Same for
# the vault key (RELAY_VAULT_KEY), made on the server by vault-key.sh, and the Ferrocast
# voices key and cap (GOOGLE_TTS_KEY, TTS_GLOBAL_MONTHLY_CHARS) and the Ferrocast bot's
# Discord app (DISCORD_APP_ID, DISCORD_BOT_TOKEN, DISCORD_PUBLIC_KEY, DISCORD_CLIENT_SECRET),
# and the weekly email's Brevo key (BREVO_API_KEY, plus MAIL_FROM / MAIL_TOKEN_KEY /
# MAIL_DAILY_BUDGET if set by hand), and the cloud bot's Twitch app (TWITCH_CLOUD_CLIENT_ID, TWITCH_CLOUD_CLIENT_SECRET,
# TWITCH_CLOUD_EVENTSUB_SECRET), the custom tip addresses' Cloudflare for SaaS token and
# zone (CF_SAAS_TOKEN, CF_ZONE_ID), and the cloud bot's Google client (YOUTUBE_CLOUD_CLIENT_ID,
# YOUTUBE_CLOUD_CLIENT_SECRET, plus YOUTUBE_CLOUD_DAILY_UNITS / _PER_SUB / _DESKTOP_CLIENT_ID /
# _TIMER_GAP_MIN if
# set by hand), typed on the server with pro-keys.sh, and the Control Center's admin-stats
# token (RELAY_ADMIN_TOKEN), made on the server by control-center-key.sh, and Google sign-in
# for accounts (RELAY_GOOGLE_CLIENT_ID, RELAY_GOOGLE_CLIENT_SECRET, pro-keys.sh --google) and
# RELAY_REMOTE_LOGIN if set by hand, and the Pro smart features' free-tier model
# (CLOUDFLARE_AI_ACCOUNT_ID, CLOUDFLARE_AI_TOKEN or GEMINI_API_KEY, pro-keys.sh --ai, plus
# SMART_DAILY_CALLS / SMART_MODEL / SMART_GEMINI_MODEL if set by hand).
#
# Pro "Dashboard anywhere": the dashboard build phones get (../ferrocast-web/dist/dashboard,
# run `pnpm build:embed` there first) goes to $dir/dashboard/releases/<date> and the
# `current` link inside switches to it (dashboard-swap.sh). $dir/dashboard is mounted
# read-only at /dashboard and never renamed (a bind mount would keep the old folder);
# RELAY_DASHBOARD_DIR=/dashboard/current. The page lives at RELAY_REMOTE_URL. Without a build
# the copy is skipped and the server keeps the one it has.
# shellcheck disable=SC2029 # $dir is meant to expand here, before ssh sends the command.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
secrets="$repo/../secrets/relay.env"
dir=/opt/ferrocast-relay

if [[ ! -f "$secrets" ]]; then
  echo "Missing $secrets (needs TUNNEL_TOKEN, and KICK_CLIENT_ID/KICK_CLIENT_SECRET once the Kick app exists)." >&2
  exit 1
fi
# Read as plain KEY=value lines, never executed (a pasted command must not run).
value() { sed -n "s/^$1=//p" "$secrets" | tail -n 1; }
host="${1:-$(value RELAY_HOST)}"
if [[ -z "$host" ]]; then
  echo "No server given: pass the ssh host as an argument, or set RELAY_HOST in $secrets." >&2
  exit 1
fi
TUNNEL_TOKEN="$(value TUNNEL_TOKEN)"
KICK_CLIENT_ID="$(value KICK_CLIENT_ID)"
KICK_CLIENT_SECRET="$(value KICK_CLIENT_SECRET)"
# The dashboard's copy button gives a whole command ("docker run ... --token eyJ..."); keep
# only the token.
TUNNEL_TOKEN="${TUNNEL_TOKEN##* }"
if [[ -z "${TUNNEL_TOKEN:-}" ]]; then
  echo "TUNNEL_TOKEN is empty in $secrets." >&2
  exit 1
fi

# Once GitHub Actions deploys the relay ("🚀 Deploy relay"), this script only updates the
# config and secrets and keeps the version that is live; it never swaps in a local build.
live="$(ssh "$host" "sudo cat $dir/state/current 2>/dev/null || true")"
if [[ -n "$live" && ! "$live" =~ ^1\.0\.[0-9]{6}-[0-9a-f]{7}$ ]]; then
  echo "Unexpected live version '$live' in $dir/state/current; fix it on the server first." >&2
  exit 1
fi
if [[ -n "$live" ]]; then
  echo "GitHub Actions deploys the relay now (live: $live): updating config and secrets only."
  image_env="RELAY_IMAGE=ghcr.io/arshpunisher/ferrocast-relay RELAY_TAG=$live"
else
  echo "Building the relay image..."
  docker build -q -f "$repo/deploy/relay.Dockerfile" -t ferrocast-relay:latest "$repo" >/dev/null
  echo "Sending it to $host..."
  docker save ferrocast-relay:latest | gzip | ssh "$host" 'sudo docker load' >/dev/null
  image_env="RELAY_IMAGE=ferrocast-relay RELAY_TAG=latest"
fi
# The files belong to the server's `deploy` user once deploys come from GitHub Actions.
owner="$(ssh "$host" "id deploy >/dev/null 2>&1 && test -f $dir/deploy.sh && echo deploy || echo root")"

echo "Writing the config..."
# Secrets go straight to their final, root-owned 0600 files through `sudo install` reading
# stdin: nothing passes through a guessable /tmp path another user could pre-create.
ssh "$host" "sudo mkdir -p $dir && sudo chmod 755 $dir"
ssh "$host" "sudo install -m 644 -o $owner -g $owner /dev/stdin $dir/docker-compose.yml" < "$repo/deploy/docker-compose.yml"
# Pro's Razorpay, Paddle and Dodo settings (RAZORPAY_*, PADDLE_*, DODO_*, PRO_SALES_OPEN, PRO_EMAIL_KEY), the vault key
# (RELAY_VAULT_KEY) and the Ferrocast voices key and cap (GOOGLE_TTS_KEY,
# TTS_GLOBAL_MONTHLY_CHARS) and the Facebook app keys (FACEBOOK_APP_ID, FACEBOOK_APP_SECRET:
# the app secret never leaves the relay) live only on the server, written there by
# razorpay-keys.sh, paddle-keys.sh, vault-key.sh or by hand: they're carried over from the current relay.env on the server
# itself, so they never travel to this Mac and a config update can't wipe them.
{
  printf 'RELAY_PUBLIC_URL=https://ferrocast-relay.clearcraftlabs.com\n'
  printf 'RELAY_TIP_URL=https://tip.clearcraftlabs.com\n'
  # The web host (sign-in, the dashboard's data); the website that serves the dashboard and
  # sign-in pages (one address, ferrocast-web plan §9); older web hosts kept during the move.
  # Set them in ../secrets/relay.env.
  remote_url="$(value RELAY_REMOTE_URL)"
  printf 'RELAY_REMOTE_URL=%s\n' "${remote_url:-https://api.clearcraftlabs.com}"
  printf 'RELAY_WEB_URL=%s\n' "$(value RELAY_WEB_URL)"
  printf 'RELAY_REMOTE_ALIASES=%s\n' "$(value RELAY_REMOTE_ALIASES)"
  printf 'RELAY_DASHBOARD_DIR=/dashboard/current\n'
  printf 'RELAY_OVERLAYS_DIR=/overlays/current\n'
  # Guest cameras through TURN (Cloudflare Realtime › TURN, free tier): set both in
  # ../secrets/relay.env; empty leaves guests on STUN only.
  printf 'RELAY_TURN_KEY_ID=%s\n' "$(value RELAY_TURN_KEY_ID)"
  printf 'RELAY_TURN_KEY_TOKEN=%s\n' "$(value RELAY_TURN_KEY_TOKEN)"
  printf 'KICK_CLIENT_ID=%s\n' "${KICK_CLIENT_ID:-}"
  printf 'KICK_CLIENT_SECRET=%s\n' "${KICK_CLIENT_SECRET:-}"
  printf 'RUST_LOG=info\n'
} | ssh "$host" "sudo sh -c 'umask 077 && cat > $dir/relay.env.new &&
    { grep -E \"^(RAZORPAY_[A-Z_]+|PADDLE_[A-Z_]+|DODO_[A-Z_]+|PRO_SALES_OPEN|PRO_EMAIL_KEY|RELAY_VAULT_KEY|RELAY_REMOTE_PEPPER|GOOGLE_TTS_KEY|TTS_GLOBAL_MONTHLY_CHARS|DISCORD_[A-Z_]+|BREVO_API_KEY|MAIL_FROM|MAIL_TOKEN_KEY|MAIL_DAILY_BUDGET|TWITCH_CLOUD_[A-Z_]+|YOUTUBE_CLOUD_[A-Z_]+|CF_SAAS_TOKEN|CF_ZONE_ID|RELAY_ADMIN_TOKEN|RELAY_GOOGLE_CLIENT_ID|RELAY_GOOGLE_CLIENT_SECRET|RELAY_REMOTE_LOGIN|CLOUDFLARE_AI_ACCOUNT_ID|CLOUDFLARE_AI_TOKEN|GEMINI_API_KEY|SMART_[A-Z_]+|FACEBOOK_APP_ID|FACEBOOK_APP_SECRET|HEALTH_GITHUB_COUNTS)=\" $dir/relay.env 2>/dev/null || true; } >> $dir/relay.env.new &&
    chown $owner:$owner $dir/relay.env.new && chmod 600 $dir/relay.env.new && mv $dir/relay.env.new $dir/relay.env'"
# Builds go up as dated releases and switch with one rename (dashboard-swap.sh).
release="$(date -u +%Y%m%d%H%M%S)"
ssh "$host" "sudo install -m 755 -o root -g root /dev/stdin $dir/dashboard-swap.sh" < "$repo/deploy/dashboard-swap.sh"
dashboard="$repo/../ferrocast-web/dist/dashboard"
if [[ -f "$dashboard/index.html" ]]; then
  echo "Copying the phone dashboard (Dashboard anywhere)..."
  # Unpacked in full as a new release inside the mounted folder, then the `current` link
  # switches with one rename, so phones never see half a build (dashboard-swap.sh).
  COPYFILE_DISABLE=1 tar --no-xattrs -C "$dashboard" -czf - . | ssh "$host" "sudo bash $dir/dashboard-swap.sh $dir/dashboard $release $owner"
else
  echo "No dashboard build at $dashboard (run 'pnpm build:embed' in ferrocast-web): phones keep the copy the server has."
fi
# Cloud mode's overlay pages (CLOUD.md §3): the same overlay build OBS gets from the app,
# swapped in the same way into $dir/overlays (mounted read-only at /overlays).
overlays="$repo/../ferrocast-web/dist/overlays"
if [[ -f "$overlays/index.html" ]]; then
  echo "Copying the overlay pages (cloud mode)..."
  COPYFILE_DISABLE=1 tar --no-xattrs -C "$overlays" -czf - . | ssh "$host" "sudo bash $dir/dashboard-swap.sh $dir/overlays $release $owner"
else
  echo "No overlay build at $overlays (run 'pnpm build:embed' in ferrocast-web): cloud overlays keep the copy the server has."
fi
printf 'TUNNEL_TOKEN=%s\n' "$TUNNEL_TOKEN" | ssh "$host" "sudo install -m 600 -o $owner -g $owner /dev/stdin $dir/tunnel.env"

ssh "$host" "set -e
  cd $dir && sudo env $image_env docker compose up -d --remove-orphans
  if [ -x $dir/dashboard-swap.sh ]; then sudo bash $dir/dashboard-swap.sh --tidy $dir/dashboard; fi
  if [ -x $dir/dashboard-swap.sh ] && [ -d $dir/overlays ]; then sudo bash $dir/dashboard-swap.sh --tidy $dir/overlays; fi
  sleep 5
  sudo docker ps --filter name=ferrocast --format '{{.Names}}: {{.Status}}'"

echo "Checking it from the internet..."
for _ in 1 2 3 4 5 6; do
  if curl -fsS https://ferrocast-relay.clearcraftlabs.com/health 2>/dev/null | grep -q ok; then
    echo "The relay answers at https://ferrocast-relay.clearcraftlabs.com"
    exit 0
  fi
  sleep 5
done
echo "Started, but https://ferrocast-relay.clearcraftlabs.com/health doesn't answer yet. Check the tunnel's public hostname in Cloudflare." >&2
exit 1
