#!/bin/sh
# Tests install.sh against a fake local release and a throwaway home: install,
# upgrade, removal, and the bad downloads that must change nothing.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
rel="$work/release"; bin="$work/bin"
# A home with every character the menu entry has to escape.
home="$work/ho me\$x%y\"z"
mkdir -p "$rel" "$bin" "$home"
asset=Ferrocast_9.9.9_amd64.AppImage
app="$home/.local/lib/ferrocast/Ferrocast.AppImage"
entry="$home/.local/share/applications/ferrocast.desktop"
link="$home/.local/bin/ferrocast"
fail() { echo "FAIL: $*" >&2; exit 1; }

sums() { (cd "$rel" && sha256sum Ferrocast_* > SHA256SUMS.txt); }
make_release() { # $1 = content marker
  cat > "$rel/$asset" <<APP
#!/bin/sh
case "\$1" in
  --version) echo "ferrocast $1" ;;
  --appimage-extract)
    for s in 128x128 256x256@2; do
      mkdir -p "squashfs-root/usr/share/icons/hicolor/\$s/apps"
      echo icon > "squashfs-root/usr/share/icons/hicolor/\$s/apps/ferrocast.png"
    done ;;
esac
APP
  sums
}
# Fakes: the processor and the C library.
cat > "$bin/uname" <<'FAKE'
#!/bin/sh
case "$1" in -m) echo "${FAKE_ARCH:-x86_64}" ;; *) echo Linux ;; esac
FAKE
cat > "$bin/getconf" <<'FAKE'
#!/bin/sh
echo "glibc ${FAKE_GLIBC:-2.35}"
FAKE
printf '#!/bin/sh\n' > "$bin/fusermount3"
chmod +x "$bin"/*

run() {
  env -u XDG_DATA_HOME -u XDG_CONFIG_HOME HOME="$home" PATH="$bin:/usr/bin:/bin" \
    FERROCAST_RELEASE_BASE="file://$rel" FERROCAST_VERSION=v9.9.9 sh "$here/install.sh" "$@"
}
refused() { # $1 = expected message, $2 = what it was
  if run >/dev/null 2>"$work/err"; then fail "$2 was installed"; fi
  grep -q "$1" "$work/err" || fail "unclear message for $2: $(cat "$work/err")"
  [ ! -e "$home/.local/lib/ferrocast/.Ferrocast.AppImage.new" ] || fail "$2 left a file behind"
}

make_release good
run >/dev/null 2>&1 || fail "happy path"
"$app" --version | grep -q good || fail "wrong app installed"
[ "$("$link" --version)" = "ferrocast good" ] || fail "no command in ~/.local/bin"
[ -f "$home/.local/share/icons/hicolor/256x256/apps/ferrocast.png" ] || fail "no icon"
# The entry is the app's own template, with this path escaped (the app's tests
# check the same escaping in Rust).
grep -v '^Exec=' "$entry" > "$work/got"
grep -v '^Exec=' "$here/ferrocast.desktop" > "$work/want"
cmp -s "$work/got" "$work/want" || fail "the menu entry differs from ferrocast.desktop"
want_exec="Exec=\"$work/ho me\\\\\$x%%y\\\\\"z/.local/lib/ferrocast/Ferrocast.AppImage\" %U"
[ "$(grep '^Exec=' "$entry")" = "$want_exec" ] || fail "bad escaping: $(grep '^Exec=' "$entry")"
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$entry" || fail "invalid menu entry"
fi

make_release newer
run >/dev/null 2>&1 || fail "upgrade"
"$app" --version | grep -q newer || fail "upgrade kept the old app"

# None of these may change the installed app.
printf 'x' >> "$rel/$asset"
refused "SHA-256 mismatch" "a corrupted download"
make_release missing; echo "0000  something-else" > "$rel/SHA256SUMS.txt"
refused "no entry" "a download without a checksum"
printf '#!/bin/sh\nexit 1\n' > "$rel/$asset"; sums
refused "icons" "a broken app"
make_release old
FAKE_GLIBC=2.31 refused "too old" "an app on an old system"
FAKE_GLIBC=2.4 refused "too old" "an app on a very old system"
"$app" --version | grep -q newer || fail "a refused download touched the installed app"

# Another copy (a .deb, say) is never doubled.
printf '#!/bin/sh\n' > "$bin/ferrocast"; chmod +x "$bin/ferrocast"
make_release second
refused "already installed" "a second copy"
rm "$bin/ferrocast"

# Removal takes the app, its entry and its login item, and keeps the data.
mkdir -p "$home/.local/share/Ferrocast" "$home/.config/autostart"
echo list > "$home/.local/share/Ferrocast/ferrocast.db"
echo "Exec=$app --minimized" > "$home/.config/autostart/Ferrocast.desktop"
printf 'Exec="%s" %%%%u\n' "$app" > "$home/.local/share/applications/ferrocast-handler.desktop"
run --uninstall >/dev/null || fail "uninstall"
for f in "$app" "$entry" "$link" "$home/.config/autostart/Ferrocast.desktop" "$home/.local/share/applications/ferrocast-handler.desktop"; do
  if [ -e "$f" ] || [ -L "$f" ]; then fail "uninstall left $f"; fi
done
[ -f "$home/.local/share/Ferrocast/ferrocast.db" ] || fail "uninstall deleted the download list"
if run --uninstall >/dev/null 2>&1; then fail "uninstalled twice"; fi

# No build for other processors.
if FAKE_ARCH=aarch64 run >/dev/null 2>&1; then fail "installed on arm64"; fi

echo "install.sh: all cases passed"
