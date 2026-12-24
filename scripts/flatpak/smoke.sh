#!/usr/bin/env bash
# Exercise the exported PC bundle without installing it or using a real headset.
set -euo pipefail
id=io.github.sunryze_git.KestrelVR.Dashboard
work=$(mktemp -d build/flatpak/test.XXXXXXXX)
trap 'python3 -c "import shutil, sys; shutil.rmtree(sys.argv[1])" "$work"' EXIT
ostree init --repo="$work/repo" --mode=archive
flatpak build-import-bundle "$work/repo" "build/flatpak/$id.flatpak"
ostree checkout -U --repo="$work/repo" "app/$id/x86_64/stable" "$work/pc"
timeout 45 flatpak build --runtime --readonly "$work/pc" dbus-run-session -- sh -s <<'TEST'
set -eu
export HOME=/tmp/test XDG_DATA_HOME=/tmp/test/data XDG_CONFIG_HOME=/tmp/test/config
export HOST_XDG_CONFIG_HOME=/tmp/test/host KESTREL_SESSION=/bin/false
export FLATPAK_ID=io.github.sunryze_git.KestrelVR.Dashboard
export GDK_BACKEND=broadway BROADWAY_DISPLAY=:12 GTK_A11Y=none GSK_RENDERER=cairo
mkdir -p "$HOME"
gtk4-broadwayd --address=127.0.0.1 :12 &
display=$!
trap 'kill "$display"' EXIT
sleep .4
owner() {
    dbus-send --session --print-reply --dest=org.freedesktop.DBus / \
        org.freedesktop.DBus.GetConnectionUnixProcessID string:io.github.sunryze_git.KestrelVR |
        awk '/uint32/{print $2}'
}
for attempt in 1 2; do
    kestrel-dashboard &
    dashboard=$!
    gdbus wait --session --timeout 6 io.github.sunryze_git.KestrelVR
    gdbus wait --session --timeout 6 "$FLATPAK_ID"
    if [ "$attempt" = 1 ]; then pid=$(owner); test -n "$pid"; fi
    kestrel start
    test "$pid" = "$(owner)"
    gapplication action "$FLATPAK_ID" quit
    wait "$dashboard"
    test "$pid" = "$(owner)"
    echo "Dashboard $attempt closed, server $pid still running"
done
kestrel runtime make-default
test -e /tmp/test/host/openxr/1/active_runtime.json
kestrel runtime restore
test ! -e /tmp/test/host/openxr/1/active_runtime.json
kestrel-dashboard &
dashboard=$!
gdbus wait --session --timeout 6 "$FLATPAK_ID"
# Let the dashboard finish connecting before stopping its server.
sleep 1
kill "$pid"
sleep 1
if gdbus wait --session --timeout 2 io.github.sunryze_git.KestrelVR; then
    echo "The dashboard restarted a stopped server" >&2
    exit 1
fi
kestrel start &
first=$!
kestrel start &
second=$!
wait "$first"
wait "$second"
pid=$(owner)
test -n "$pid"
echo "Concurrent starts succeeded with server $pid"
gapplication action "$FLATPAK_ID" quit
wait "$dashboard"
kill "$pid"
# Let the server leave the bus, so that the next one starts.
sleep 1
# A host start: the server finds a desktop entry, and the stand-in for
# flatpak-spawn records the command. The stand-in session only reports that it
# waits for a headset.
mkdir -p /tmp/test/bin "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/test-vr.desktop" <<'ENTRY'
[Desktop Entry]
Type=Application
Name=Test VR App
Exec=test-vr-app --openxr
Categories=X-WiVRn-VR;
ENTRY
printf '#!/bin/sh\necho "$@" > /tmp/test/spawned\n' > /tmp/test/bin/flatpak-spawn
printf '#!/bin/bash\necho "{\\"type\\":\\"waiting\\"}" >&"$KESTREL_LINK_FD"\nexec sleep 30\n' > /tmp/test/bin/session
chmod +x /tmp/test/bin/*
export PATH=/tmp/test/bin:$PATH KESTREL_SESSION=/tmp/test/bin/session
kestrel start
# A server on this PC may hold the default port.
kestrel config set listen 127.0.0.1:0
sleep 1
kestrel apps | grep 'Test VR App.*desktop:test-vr'
kestrel apps start desktop:test-vr
sleep 1
cat /tmp/test/spawned
grep -q -- '^--host .*--env=XR_RUNTIME_JSON=/tmp/test/data/kestrelvr/openxr_kestrel.json test-vr-app --openxr$' /tmp/test/spawned
kill "$(owner)"
TEST
