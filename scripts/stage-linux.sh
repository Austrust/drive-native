#!/usr/bin/env bash
set -euo pipefail
build=${1:?Supply absolute build output}
stage=${2:?Supply absolute package staging directory}
case "$build:$stage" in /*:/*) ;; *) exit 2;; esac
test "$(cat "$build/gio/scope-mode.txt")" = registry
project=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project"
install -d "$stage/usr/lib/drive-native" "$stage/usr/bin"
install -m755 "$build"/native/drive-native-* "$stage/usr/lib/drive-native/"
cp -a "$build/gui-dist/drive-native-gui" "$stage/usr/lib/drive-native/gui"
printf '#!/bin/sh
exec /usr/lib/drive-native/gui/drive-native-gui "$@"
' > "$stage/usr/bin/drive-native"
chmod 755 "$stage/usr/bin/drive-native"
gio_dir=$(pkg-config --variable=giomoduledir gio-2.0)
test "$gio_dir" = /usr/lib/x86_64-linux-gnu/gio/modules
install -Dm755 "$build/gio/libdrive-native-probe.so" "$stage$gio_dir/libdrive-native-probe.so"
install -Dm644 desktop/nemo/drive_native_nemo.py "$stage/usr/share/nemo-python/extensions/drive_native_nemo.py"
install -Dm644 desktop/nautilus/drive_native_nautilus.py "$stage/usr/share/nautilus-python/extensions/drive_native_nautilus.py"
install -Dm644 desktop/filemanager/drive_native_provider.py "$stage/usr/share/drive-native/filemanager/drive_native_provider.py"

# Optional KF6 Dolphin overlay-icon plug-in. It can only be built on a host
# with a KF6 toolchain (desktop/dolphin, scripts/build-dolphin-plugin.sh) or
# supplied prebuilt, so it is staged only when its path is supplied: third
# positional argument, DRIVE_NATIVE_DOLPHIN_PLUGIN, or the conventional build
# output <build>/dolphin/libdrive_native_dolphin.so. Packaging flows that require
# the plug-in can set DRIVE_NATIVE_REQUIRE_DOLPHIN=1 to fail loudly; others
# stage the same tree without it.
dolphin_plugin=${3:-${DRIVE_NATIVE_DOLPHIN_PLUGIN:-}}
if [ -z "$dolphin_plugin" ] && [ -f "$build/dolphin/libdrive_native_dolphin.so" ]; then
    dolphin_plugin=$build/dolphin/libdrive_native_dolphin.so
fi
if [ -n "$dolphin_plugin" ]; then
    case "$dolphin_plugin" in /*) ;; *) echo "Dolphin plug-in path must be absolute: $dolphin_plugin" >&2; exit 2;; esac
    test -f "$dolphin_plugin" || { echo "Dolphin plug-in not found: $dolphin_plugin" >&2; exit 1; }
    install -Dm755 "$dolphin_plugin" "$stage/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so"
elif [ "${DRIVE_NATIVE_REQUIRE_DOLPHIN:-0}" = 1 ]; then
    echo "DRIVE_NATIVE_REQUIRE_DOLPHIN=1 but no Dolphin overlay plug-in was supplied" >&2
    echo "Pass it as the third argument or set DRIVE_NATIVE_DOLPHIN_PLUGIN=/absolute/path/libdrive_native_dolphin.so" >&2
    exit 1
fi

install -d "$stage/usr/share/icons/hicolor/scalable/emblems"
install -m644 desktop/nemo/icons/*.svg "$stage/usr/share/icons/hicolor/scalable/emblems/"
install -Dm644 desktop/nemo/icons/drivenative-sync.svg "$stage/usr/share/icons/hicolor/scalable/apps/drivenative.svg"
install -Dm644 desktop/drive-native.desktop "$stage/usr/share/applications/drive-native.desktop"
install -Dm644 desktop/drive-native-login.desktop "$stage/etc/xdg/autostart/drive-native-login.desktop"
install -Dm644 desktop/drive-native.service "$stage/usr/lib/systemd/user/drive-native.service"
install -Dm644 desktop/drive-native-unlock.service "$stage/usr/lib/systemd/user/drive-native-unlock.service"
doc="$stage/usr/share/doc/drive-native"
install -d "$doc"
install -m644 LICENSE "$doc/"
python3 scripts/stage-docs.py "$doc"
install -m644 crates/sproto/LICENSE "$doc/sproto-LICENSE"
install -m644 "$build/gui-dependencies.txt" scripts/gui-requirements.lock "$doc/"
# No giomodule.cache is shipped: maintainer scripts update the shared cache.

install -Dm644 desktop/drive-native@.service "$stage/usr/lib/systemd/user/drive-native@.service"
install -Dm644 desktop/drive-native-unlock@.service "$stage/usr/lib/systemd/user/drive-native-unlock@.service"
