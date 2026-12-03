#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Drive Native contributors
# SPDX-License-Identifier: MIT
#
# Offline test suite for the Drive Native Dolphin overlay plugin.
#
# Usage:
#   desktop/dolphin/tests/run-tests.sh <path-to-libdrive_native_dolphin.so> [harness]
#
# The harness defaults to <plugin-dir>/dolphin_overlay_harness or
# <plugin-dir>/tests/dolphin_overlay_harness (the build script copies it there).
#
# Requirements: dbus-run-session, python3 with python3-dbus and python3-gobject
# (both installed in the Fedora build container).  No real daemon, no real
# session bus and no real user files are touched: every D-Bus test runs inside
# a throw-away `dbus-run-session` bus with a fake org.drivenative.Client1.
#
# Exit code 0 = all tests passed, 1 = at least one failure, 2 = setup problem.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

die() {
    echo "run-tests: error: $*" >&2
    exit 2
}

[ $# -ge 1 ] || die "usage: $0 <plugin.so> [harness]"
PLUGIN="$1"
HARNESS="${2:-}"

if [ -z "$HARNESS" ]; then
    for candidate in \
        "$(dirname "$PLUGIN")/dolphin_overlay_harness" \
        "$(dirname "$PLUGIN")/tests/dolphin_overlay_harness" \
        "$(dirname "$PLUGIN")/build/dolphin_overlay_harness"; do
        if [ -x "$candidate" ]; then
            HARNESS="$candidate"
            break
        fi
    done
fi

[ -f "$PLUGIN" ] || die "plugin not found: $PLUGIN"
[ -x "$HARNESS" ] || die "harness not found (pass it as the second argument)"
PLUGIN="$(readlink -f "$PLUGIN")"
HARNESS="$(readlink -f "$HARNESS")"
PYTHON="${PYTHON:-python3}"
command -v dbus-run-session >/dev/null 2>&1 || die "dbus-run-session is required (dbus-daemon/dbus-tools)"
command -v "$PYTHON" >/dev/null 2>&1 || die "python3 is required"

TMPROOT="$(mktemp -d "${TMPDIR:-/tmp}/drive-native-dolphin-tests.XXXXXX")"
export TMPROOT SCRIPT_DIR PLUGIN HARNESS PYTHON
cleanup() { rm -rf "$TMPROOT"; }
trap cleanup EXIT

PASS=0
FAIL=0
run() {
    local name="$1"
    shift
    printf '\n=== %s\n' "$name"
    if "$@"; then
        PASS=$((PASS + 1))
        printf -- '--- PASS: %s\n' "$name"
    else
        FAIL=$((FAIL + 1))
        printf -- '--- FAIL: %s\n' "$name"
    fi
}

# ---------------------------------------------------------------------------
# 0. Icon-name collision guard.
#
# Qt's icon lookup falls back to a less specific name at each dash (the
# Icon Theme Specification rule that Qt implements for non-MimeTypes
# contexts).  "drive-native-local" therefore resolves to Breeze's generic
# "drive" icon inside a real KDE session, which made Dolphin draw the wrong
# badge.  The plugin must only emit names under the project-unique
# "drivenative-" prefix, and no legacy "drive-native-*" name may survive.
# ---------------------------------------------------------------------------
if command -v strings >/dev/null 2>&1; then
    run "icon names use the collision-free drivenative- prefix" \
        bash -c '
            so=$1
            names=$(strings -el "$so" | grep -E "^drivenative-" || true)
            [ -n "$names" ] || { echo "no drivenative-* icon names embedded" >&2; exit 1; }
            if strings -el "$so" | grep -qE "^drive-native-"; then
                echo "legacy collision-prone drive-native-* icon names found" >&2
                exit 1
            fi
            while IFS= read -r name; do
                [ "${name%%-*}" = "drivenative" ] || {
                    echo "icon name does not use drivenative- prefix: $name" >&2
                    exit 1
                }
            done <<< "$names"
        ' _ "$PLUGIN"
else
    echo "note: strings(1) not available; skipping icon-name collision guard"
fi

# ---------------------------------------------------------------------------
# 1. Load, metadata, cast, and complete inertness without a session bus.
# ---------------------------------------------------------------------------
run "load+metadata+cast and inert without a session bus" \
    env -u DBUS_SESSION_BUS_ADDRESS -u XDG_RUNTIME_DIR "$HARNESS" "$PLUGIN"

# ---------------------------------------------------------------------------
# 2. Icon theme check (only meaningful when the main package is installed).
# ---------------------------------------------------------------------------
if [ -f /usr/share/icons/hicolor/scalable/emblems/drivenative-local.svg ]; then
    run "drive-native emblems resolve in the installed icon theme" \
        "$HARNESS" "$PLUGIN" --check-icons --require-icons
else
    echo "note: drive-native emblems are not installed here; skipping icon-theme check"
fi

# ---------------------------------------------------------------------------
# 3. Empty session bus: the plugin must stay inert and must not crash.
# ---------------------------------------------------------------------------
run "empty session bus: no daemon, no crash, empty overlays" \
    dbus-run-session -- "$HARNESS" "$PLUGIN"

# ---------------------------------------------------------------------------
# 4. Status -> emblem mapping against one fake daemon.
# ---------------------------------------------------------------------------
cat >"$TMPROOT/mapping.sh" <<'EOS'
set -uo pipefail
mkdir -p "$TMPROOT/mount-a"
"$PYTHON" "$SCRIPT_DIR/fake_fsd.py" org.drivenative.Client1 "$TMPROOT/mount-a" \
    2>"$TMPROOT/fake-a.log" &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
sleep 0.6

fail=0
expect_icon() { # expect_icon <label> <path> <icon>
    printf -- '  -- %s\n' "$1"
    "$HARNESS" "$PLUGIN" --path "$2" --expect "$3" --wait-ms 6000 || fail=1
}
expect_none() { # expect_none <label> <path>
    printf -- '  -- %s\n' "$1"
    "$HARNESS" "$PLUGIN" --path "$2" --expect-empty --wait-ms 1500 || fail=1
}

expect_icon "local_complete -> local"  "$TMPROOT/mount-a/file-local"    drivenative-local
expect_icon "pinned_complete -> pinned" "$TMPROOT/mount-a/file-pinned"  drivenative-pinned
expect_icon "online_only -> online"    "$TMPROOT/mount-a/file-online"   drivenative-online
expect_icon "mixed -> online"          "$TMPROOT/mount-a/file-mixed"    drivenative-online
expect_icon "downloading -> sync"      "$TMPROOT/mount-a/file-sync"     drivenative-sync
expect_icon "updating -> sync"         "$TMPROOT/mount-a/file-updating" drivenative-sync
expect_icon "pending_upload -> pending" "$TMPROOT/mount-a/file-pending" drivenative-pending
expect_icon "initializing -> pending"  "$TMPROOT/mount-a/file-init"     drivenative-pending
expect_icon "download_retry -> pending" "$TMPROOT/mount-a/file-retry"   drivenative-pending
expect_icon "download_failed -> error" "$TMPROOT/mount-a/file-error"    drivenative-error
expect_icon "conflict -> error"        "$TMPROOT/mount-a/file-conflict" drivenative-error
expect_icon "unknown status -> error"  "$TMPROOT/mount-a/file-unknown"  drivenative-error
expect_icon "path missing in reply -> error" "$TMPROOT/mount-a/file-missing" drivenative-error
expect_none "path outside every mount root" "$TMPROOT/outside"
exit "$fail"
EOS
run "fake daemon: status -> emblem mapping; outside path inert" \
    dbus-run-session -- bash "$TMPROOT/mapping.sh"

# ---------------------------------------------------------------------------
# 5. StatusChanged propagation (async overlay refresh).
# ---------------------------------------------------------------------------
cat >"$TMPROOT/flip.sh" <<'EOS'
set -uo pipefail
mkdir -p "$TMPROOT/mount-flip"
"$PYTHON" "$SCRIPT_DIR/fake_fsd.py" \
    org.drivenative.Client1.i0123456789abcdef0123456789abcdef \
    "$TMPROOT/mount-flip" --flip-after 2.5 2>"$TMPROOT/fake-flip.log" &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
sleep 0.6
"$HARNESS" "$PLUGIN" --path "$TMPROOT/mount-flip/file-flip" \
    --expect-first "" \
    --expect-sequence "drivenative-sync;drivenative-local" \
    --wait-ms 9000
EOS
run "fake daemon: StatusChanged refreshes sync -> local" \
    dbus-run-session -- bash "$TMPROOT/flip.sh"

# ---------------------------------------------------------------------------
# 6. Multi-mount: the deepest matching mount root owns the path.
# ---------------------------------------------------------------------------
cat >"$TMPROOT/multi.sh" <<'EOS'
set -uo pipefail
mkdir -p "$TMPROOT/mount-a/mount-b"
FAKE_OVERLAY_STATUS=online_only \
    "$PYTHON" "$SCRIPT_DIR/fake_fsd.py" org.drivenative.Client1 \
    "$TMPROOT/mount-a" 2>"$TMPROOT/fake-multi-a.log" &
daemon_a=$!
FAKE_OVERLAY_STATUS=local_complete \
    "$PYTHON" "$SCRIPT_DIR/fake_fsd.py" \
    org.drivenative.Client1.i11111111111111111111111111111111 \
    "$TMPROOT/mount-a/mount-b" 2>"$TMPROOT/fake-multi-b.log" &
daemon_b=$!
trap 'kill "$daemon_a" "$daemon_b" 2>/dev/null || true' EXIT
sleep 0.8

fail=0
"$HARNESS" "$PLUGIN" --path "$TMPROOT/mount-a/file-local" \
    --expect drivenative-online --wait-ms 6000 || fail=1
"$HARNESS" "$PLUGIN" --path "$TMPROOT/mount-a/mount-b/file-local" \
    --expect drivenative-local --wait-ms 6000 || fail=1
exit "$fail"
EOS
run "fake daemons: two mounts, deepest root wins" \
    dbus-run-session -- bash "$TMPROOT/multi.sh"

# ---------------------------------------------------------------------------
# 7. Broken daemon: malformed JSON never crashes and yields no/!!!error state.
# ---------------------------------------------------------------------------
cat >"$TMPROOT/broken.sh" <<'EOS'
set -uo pipefail
mkdir -p "$TMPROOT/mount-broken"
FAKE_BAD_JSON=1 "$PYTHON" "$SCRIPT_DIR/fake_fsd.py" org.drivenative.Client1 \
    "$TMPROOT/mount-broken" 2>"$TMPROOT/fake-broken.log" &
daemon=$!
trap 'kill "$daemon" 2>/dev/null || true' EXIT
sleep 0.6
# GetOverview is invalid -> no mount root -> the plugin must answer empty.
"$HARNESS" "$PLUGIN" --path "$TMPROOT/mount-broken/file-local" \
    --expect-empty --wait-ms 1500
EOS
run "fake daemon: malformed overview JSON is ignored safely" \
    dbus-run-session -- bash "$TMPROOT/broken.sh"

# ---------------------------------------------------------------------------
printf '\n=== summary: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ] || exit 1
exit 0
