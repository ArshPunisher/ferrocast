#!/bin/sh
# Installs Ferrocast on Linux like any other app: menu entry, icon, updates.
#   curl -fsSL https://raw.githubusercontent.com/ArshPunisher/ferrocast/main/packaging/linux/install.sh | sh
# To remove it (your settings stay):
#   curl -fsSL .../install.sh | sh -s -- --uninstall
# It installs the AppImage, for this user only, with no password; the app then updates itself.
# Options (environment):
#   FERROCAST_VERSION=v4.3.0      install that release instead of the newest stable one
#   FERROCAST_RELEASE_BASE=...    download from another base URL (tests)
# The download is checked against the release's SHA256SUMS.txt before anything is installed.
#
# The places and the menu entry are the same as the app's own "Add to apps"
# (apps/desktop/src/app_menu.rs); test-install.sh holds the entry to
# ferrocast.desktop, which the app embeds.
set -eu

repo="ArshPunisher/ferrocast"
releases="https://github.com/$repo/releases"
say() { printf '%s\n' "ferrocast: $*"; }
die() { printf '%s\n' "ferrocast: $*" >&2; exit 1; }

refresh_menu() {
  # Optional caches: desktops also notice new files by themselves.
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "$data/applications" 2>/dev/null || true
  fi
  if [ -f "$data/icons/hicolor/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f "$data/icons/hicolor" 2>/dev/null || true
  fi
}

uninstall() {
  if [ ! -e "$app" ] && [ ! -e "$entry" ]; then
    die "there's no copy installed by this script. If you installed a .deb or .rpm, remove it in your software centre."
  fi
  if [ "$(readlink "$link" 2>/dev/null)" = "$app" ]; then rm -f "$link"; fi
  # Start at login, only if it starts this copy.
  login="${XDG_CONFIG_HOME:-$HOME/.config}/autostart/Ferrocast.desktop"
  if [ -f "$login" ] && grep -qF "$app" "$login"; then rm -f "$login"; fi
  # The ferrocast:// handler the app writes at each start.
  handler="$data/applications/ferrocast-handler.desktop"
  if [ -f "$handler" ] && grep -qF "$app" "$handler"; then rm -f "$handler"; fi
  rm -f "$app" "$entry" \
    "$data/icons/hicolor/128x128/apps/ferrocast.png" \
    "$data/icons/hicolor/256x256/apps/ferrocast.png"
  rmdir "$dir" 2>/dev/null || true
  refresh_menu
  say "removed. If Ferrocast is still open, quit it. Your settings were kept."
}

# $1 = file name in the release. Leaves it, checked, in $tmp.
fetch() {
  say "downloading Ferrocast $version"
  curl -fL --progress-bar "$base/$1" -o "$tmp/$1" || die "couldn't download $1. Check your connection, or see $releases"
  curl -fsSL "$base/SHA256SUMS.txt" -o "$tmp/SHA256SUMS.txt" || die "couldn't download SHA256SUMS.txt."
  want=$(awk -v f="$1" '$2 == f || $2 == "*"f {print $1}' "$tmp/SHA256SUMS.txt")
  [ -n "$want" ] || die "SHA256SUMS.txt has no entry for $1."
  got=$(sha256sum "$tmp/$1" | awk '{print $1}')
  [ "$got" = "$want" ] || die "the download is corrupted or was changed (SHA-256 mismatch). Nothing was installed."
}

install_appimage() {
  # Two copies would mean two menu entries and two updaters.
  other=$(command -v ferrocast 2>/dev/null || true)
  if [ -n "$other" ] && [ "$(readlink -f "$other")" != "$(readlink -f "$app")" ]; then
    die "Ferrocast is already installed ($other). Update it the way you installed it, or remove it first."
  fi
  # What the AppImage needs to start (it has no --version to try it with).
  glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
  if [ -z "$glibc" ] || [ "$(printf '%s\n' 2.35 "$glibc" | sort -V | head -n 1)" != 2.35 ]; then
    die "this system is too old for Ferrocast. It needs Ubuntu 22.04, Debian 12, Fedora 36 or anything newer."
  fi
  command -v fusermount3 >/dev/null 2>&1 || command -v fusermount >/dev/null 2>&1 ||
    die "your system is missing FUSE, which AppImages need. Install the \"fuse3\" package, then run this again."
  asset="Ferrocast_${version}_amd64.AppImage"
  fetch "$asset"

  # Next to its final place, so the last step is one rename: a failure before it
  # leaves an installed copy untouched, and a running copy keeps its own file.
  mkdir -p "$dir"
  cp "$tmp/$asset" "$new"
  chmod 755 "$new"
  (cd "$tmp" && "$new" --appimage-extract 'usr/share/icons/hicolor/*' >/dev/null 2>&1) || true
  icons="$tmp/squashfs-root/usr/share/icons/hicolor"
  if [ ! -f "$icons/128x128/apps/ferrocast.png" ] || [ ! -f "$icons/256x256@2/apps/ferrocast.png" ]; then
    die "the download doesn't contain Ferrocast's icons."
  fi

  mkdir -p "$data/applications" "$data/icons/hicolor/128x128/apps" "$data/icons/hicolor/256x256/apps" "$HOME/.local/bin"
  cp "$icons/128x128/apps/ferrocast.png" "$data/icons/hicolor/128x128/apps/ferrocast.png"
  cp "$icons/256x256@2/apps/ferrocast.png" "$data/icons/hicolor/256x256/apps/ferrocast.png"
  mv -f "$new" "$app"
  # Quoted for Exec=, then escaped again as a desktop-file string.
  # shellcheck disable=SC2016 # the $ is a character to escape, not a variable
  exec_path=$(printf '%s' "$app" | sed -e 's/[\\"`$]/\\&/g' -e 's/\\/\\\\/g' -e 's/%/%%/g')
  cat > "$entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=Ferrocast
GenericName=Streaming Studio
Comment=Stream, alerts, overlays, chat and moderation for Twitch, YouTube and Kick
Exec="$exec_path" %U
Icon=ferrocast
Terminal=false
StartupNotify=true
StartupWMClass=ferrocast
Categories=AudioVideo;Video;Recorder;
Keywords=stream;streaming;live;twitch;youtube;kick;overlay;alerts;
MimeType=x-scheme-handler/ferrocast;
ENTRY
  # For the terminal; someone else's file there is left alone.
  if [ -L "$link" ] || [ ! -e "$link" ]; then ln -sf "$app" "$link"; fi
  refresh_menu
  say "installed Ferrocast $version. Open it from your apps menu. If it was open, restart it."
}

# In a function, so a download of this script that's cut short runs nothing.
main() {
  [ "$(uname -s)" = Linux ] || die "this installer is for Linux. See $releases for other systems."
  [ "$(id -u)" -ne 0 ] || die "run this as yourself, without sudo."
  [ -n "${HOME:-}" ] || die "HOME isn't set."
  data=${XDG_DATA_HOME:-$HOME/.local/share}
  dir="$HOME/.local/lib/ferrocast"
  app="$dir/Ferrocast.AppImage"
  new="$dir/.Ferrocast.AppImage.new"
  link="$HOME/.local/bin/ferrocast"
  entry="$data/applications/ferrocast.desktop"

  case "${1:-}" in
    "") ;;
    --uninstall) uninstall; return ;;
    *) die "unknown option $1. The only one is --uninstall." ;;
  esac

  for tool in curl sha256sum awk sed; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is missing. Install it, then run this again."
  done
  if [ -n "${FERROCAST_VERSION:-}" ]; then
    tag=$FERROCAST_VERSION
  else
    # The newest stable release: GitHub redirects /latest to its tag.
    tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$releases/latest") || die "couldn't reach GitHub. Check your connection, or see $releases"
    tag=${tag##*/}
    case "$tag" in v[0-9]*) ;; *) die "couldn't find a release. See $releases" ;; esac
  fi
  version=${tag#v}
  base=${FERROCAST_RELEASE_BASE:-$releases/download/$tag}
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"; rm -f "$new"' EXIT

  # Wayland screen capture reads the screen through GStreamer's PipeWire plugin: warn, don't stop.
  if [ -n "${WAYLAND_DISPLAY:-}" ] || [ "${XDG_SESSION_TYPE:-}" = wayland ]; then
    if ! command -v gst-launch-1.0 >/dev/null 2>&1 || ! gst-inspect-1.0 --exists pipewiresrc >/dev/null 2>&1; then
      echo "Note: on Wayland, screen capture needs GStreamer's PipeWire plugin (Debian/Ubuntu: gstreamer1.0-tools gstreamer1.0-pipewire; Fedora: gstreamer1 pipewire-gstreamer)." >&2
    fi
  fi

  case "$(uname -m)" in
    x86_64 | amd64) install_appimage ;;
    *) die "there's no Ferrocast for this processor ($(uname -m)) on Linux yet. It needs x64." ;;
  esac
}

main "$@"
