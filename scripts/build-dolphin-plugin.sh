#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Drive Native contributors
# SPDX-License-Identifier: MIT
#
# Build the Drive Native Dolphin (KDE Plasma 6 / KF6) overlay-icon plugin.
#
# Usage:
#   scripts/build-dolphin-plugin.sh <absolute-output-directory>
#
# Output contract (consumed by scripts/stage-linux.sh and the RPM spec):
#   <out>/libdrive_native_dolphin.so      <- exactly this name, in <out> root
#   <out>/build/                          <- CMake build tree (intermediate)
#   <out>/tests/dolphin_overlay_harness   <- verification only, NOT packaged
#
# The plugin is installed by the packaging step (not by this script) to
#   /usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so
# It embeds Q_PLUGIN_METADATA IID org.kde.overlayicon.drivenative and needs no
# companion .json/.desktop file (Dolphin discovers bare .so files in
# kf6/overlayicon with KPluginMetaData::AllowEmptyMetaData).
#
# Execution modes:
#   host   - cmake + KF6 development headers are available in the current
#            environment.  This is what the build pipeline uses inside its
#            Fedora builder container (no nested podman):
#              podman run --userns=keep-id \
#                  -v <repo>:/src:ro,Z -v <out>:/out:Z \
#                  dn-builder-f40 bash /src/scripts/build-dolphin-plugin.sh /out
#   podman - self-contained bootstrap on a Fedora host that has only podman
#            (used for standalone verification on cao-emhd):
#              windows:  -v "$REPO_ROOT":/src:ro,Z -v "$OUT_DIR":/out:Z
#              container: persistent, name DRIVE_NATIVE_DOLPHIN_CONTAINER
#
# Mode selection: DRIVE_NATIVE_DOLPHIN_ENGINE=auto (default) uses host mode
# when cmake + /usr/include/KF6/KIOCore/KOverlayIconPlugin exist, otherwise
# podman mode.  Inside a builder container this means "never call podman".
#
# Environment variables:
#   DRIVE_NATIVE_DOLPHIN_ENGINE      auto (default) | host | podman
#   DRIVE_NATIVE_DOLPHIN_IMAGE       container image (default fedora:40)
#   DRIVE_NATIVE_DOLPHIN_CONTAINER   persistent container name
#                                    (default drive-native-dolphin-build)
#   DRIVE_NATIVE_DOLPHIN_BUILD_TYPE  Release (default) | Debug | RelWithDebInfo
#   DRIVE_NATIVE_DOLPHIN_TESTS       ON (default) | OFF - build the harness
#   DRIVE_NATIVE_DOLPHIN_STRIP       1 = strip the .so (default: leave as-is;
#                                    rpmbuild's brp-strip handles RPM builds)
#   DRIVE_NATIVE_DOLPHIN_JOBS        parallel build jobs (default: nproc)
#   DRIVE_NATIVE_DOLPHIN_CLEAN       1 = remove the build tree before building
#   DRIVE_NATIVE_DOLPHIN_PACKAGES    space separated dnf packages to install in
#                                    podman mode (default list below)
#
# Required Fedora packages:
#   cmake gcc-c++ make qt6-qtbase-devel kf6-kio-devel kf6-kcoreaddons-devel
#   extra-cmake-modules
# extra-cmake-modules is required on Fedora because the multi-component
# find_package(KF6 COMPONENTS ...) resolves through ECM's FindKF6.cmake.
#
# The script prints the build result on stdout as KEY=VALUE lines:
#   OUTPUT_PLUGIN=..., OUTPUT_SIZE=..., OUTPUT_SHA256=..., OUTPUT_HARNESS=...,
#   OUTPUT_GLIBC_MAX=...
# All progress/diagnostics go to stderr.

set -euo pipefail

die() {
    echo "build-dolphin-plugin: error: $*" >&2
    exit 1
}
log() {
    echo "build-dolphin-plugin: $*" >&2
}

[ $# -eq 1 ] || die "usage: $0 <absolute-output-directory>  (see header for details)"
OUT_DIR="$1"
case "$OUT_DIR" in
    /*) ;;
    *) die "output directory must be an absolute path: $OUT_DIR" ;;
esac

SCRIPT_PATH="$(readlink -f "${BASH_SOURCE[0]}")"
REPO_ROOT="$(cd "$(dirname "$SCRIPT_PATH")/.." && pwd)"
SRC_DIR="$REPO_ROOT/desktop/dolphin"
[ -f "$SRC_DIR/CMakeLists.txt" ] || die "missing $SRC_DIR/CMakeLists.txt (repo root: $REPO_ROOT)"
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd -P)"

BUILD_TYPE="${DRIVE_NATIVE_DOLPHIN_BUILD_TYPE:-Release}"
TESTS="${DRIVE_NATIVE_DOLPHIN_TESTS:-ON}"
STRIP="${DRIVE_NATIVE_DOLPHIN_STRIP:-0}"
CLEAN="${DRIVE_NATIVE_DOLPHIN_CLEAN:-0}"
JOBS="${DRIVE_NATIVE_DOLPHIN_JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)}"
ENGINE="${DRIVE_NATIVE_DOLPHIN_ENGINE:-auto}"
IMAGE="${DRIVE_NATIVE_DOLPHIN_IMAGE:-registry.fedoraproject.org/fedora:40}"
CONTAINER="${DRIVE_NATIVE_DOLPHIN_CONTAINER:-drive-native-dolphin-build}"
DEFAULT_PACKAGES="cmake gcc-c++ make qt6-qtbase-devel kf6-kio-devel kf6-kcoreaddons-devel extra-cmake-modules"
read -r -a PACKAGES <<<"${DRIVE_NATIVE_DOLPHIN_PACKAGES:-$DEFAULT_PACKAGES}"

case "$BUILD_TYPE" in
    Release | Debug | RelWithDebInfo | MinSizeRel) ;;
    *) die "invalid DRIVE_NATIVE_DOLPHIN_BUILD_TYPE=$BUILD_TYPE" ;;
esac
case "$TESTS" in
    ON | OFF) ;;
    *) die "invalid DRIVE_NATIVE_DOLPHIN_TESTS=$TESTS (ON|OFF)" ;;
esac
case "$JOBS" in
    '' | *[!0-9]*) die "invalid DRIVE_NATIVE_DOLPHIN_JOBS=$JOBS" ;;
esac
case "$ENGINE" in
    auto | host | podman) ;;
    *) die "invalid DRIVE_NATIVE_DOLPHIN_ENGINE=$ENGINE (auto|host|podman)" ;;
esac

CMAKE_ARGS=(
    -DCMAKE_BUILD_TYPE="$BUILD_TYPE"
    -DDRIVE_NATIVE_DOLPHIN_TESTS="$TESTS"
)

host_capable() {
    command -v cmake >/dev/null 2>&1 \
        && command -v c++ >/dev/null 2>&1 \
        && [ -f /usr/include/KF6/KIOCore/KOverlayIconPlugin ]
}

# Collect the artifacts from the CMake build tree into the output contract and
# print the KEY=VALUE summary.
finish_build() {
    local build_dir="$1"
    local built_plugin=""
    local candidate
    for candidate in \
        "$build_dir/libdrive_native_dolphin.so" \
        "$build_dir/desktop/dolphin/libdrive_native_dolphin.so"; do
        if [ -f "$candidate" ]; then
            built_plugin="$candidate"
            break
        fi
    done
    if [ -z "$built_plugin" ]; then
        built_plugin="$(find "$build_dir" -name 'libdrive_native_dolphin.so' -type f -print -quit)"
    fi
    [ -n "$built_plugin" ] || die "libdrive_native_dolphin.so was not produced under $build_dir"

    cp -f "$built_plugin" "$OUT_DIR/libdrive_native_dolphin.so"
    if [ "$STRIP" = "1" ]; then
        local strip_tool=""
        for candidate in llvm-strip strip; do
            if command -v "$candidate" >/dev/null 2>&1; then
                strip_tool="$candidate"
                break
            fi
        done
        [ -n "$strip_tool" ] || die "DRIVE_NATIVE_DOLPHIN_STRIP=1 but no strip tool found"
        "$strip_tool" --strip-unneeded "$OUT_DIR/libdrive_native_dolphin.so"
        log "stripped: $OUT_DIR/libdrive_native_dolphin.so"
    fi

    local harness_out=""
    local built_harness
    built_harness="$(find "$build_dir" -maxdepth 2 -name dolphin_overlay_harness -type f -print -quit || true)"
    if [ -n "$built_harness" ]; then
        mkdir -p "$OUT_DIR/tests"
        cp -f "$built_harness" "$OUT_DIR/tests/dolphin_overlay_harness"
        chmod +x "$OUT_DIR/tests/dolphin_overlay_harness"
        harness_out="$OUT_DIR/tests/dolphin_overlay_harness"
    fi

    local plugin="$OUT_DIR/libdrive_native_dolphin.so"
    local size sha256 glibc_max
    size="$(stat -c '%s' "$plugin")"
    sha256="$(sha256sum "$plugin" | awk '{print $1}')"
    if command -v objdump >/dev/null 2>&1; then
        glibc_max="$(objdump -T "$plugin" 2>/dev/null \
            | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1 || true)"
    fi
    [ -n "${glibc_max:-}" ] || glibc_max="unknown"

    log "built plugin: $plugin"
    if command -v file >/dev/null 2>&1; then
        file -b "$plugin" >&2 || true
    fi
    log "size=$size sha256=$sha256 glibc_max=$glibc_max"
    if command -v objdump >/dev/null 2>&1; then
        log "NEEDED: $(objdump -p "$plugin" 2>/dev/null | awk '/NEEDED/{printf "%s ", $2}')"
    fi

    echo "OUTPUT_PLUGIN=$plugin"
    echo "OUTPUT_SIZE=$size"
    echo "OUTPUT_SHA256=$sha256"
    echo "OUTPUT_HARNESS=$harness_out"
    echo "OUTPUT_GLIBC_MAX=$glibc_max"
}

build_in_host() {
    local build_dir="$OUT_DIR/build"
    [ "$CLEAN" = "1" ] && rm -rf "$build_dir"
    log "engine=host source=$SRC_DIR build=$build_dir type=$BUILD_TYPE tests=$TESTS jobs=$JOBS"
    cmake -S "$SRC_DIR" -B "$build_dir" "${CMAKE_ARGS[@]}"
    cmake --build "$build_dir" --parallel "$JOBS"
    finish_build "$build_dir"
}

ensure_container() {
    command -v podman >/dev/null 2>&1 || die "podman not available and KF6 development headers are absent (host mode impossible)"
    if ! podman image exists "$IMAGE"; then
        log "pulling container image $IMAGE"
        podman pull "$IMAGE"
    fi
    if podman container exists "$CONTAINER"; then
        local mounts
        mounts="$(podman inspect -f '{{range .Mounts}}{{.Source}}:{{.Destination}} {{end}}' "$CONTAINER" 2>/dev/null || true)"
        case "$mounts" in
            *"$REPO_ROOT:/src"*) ;;
            *) die "existing container '$CONTAINER' does not mount $REPO_ROOT at /src (mounts: $mounts); remove it with: podman rm -f $CONTAINER" ;;
        esac
        case "$mounts" in
            *"$OUT_DIR:/out"*) ;;
            *) die "existing container '$CONTAINER' does not mount $OUT_DIR at /out (mounts: $mounts); remove it with: podman rm -f $CONTAINER" ;;
        esac
        podman start "$CONTAINER" >/dev/null 2>&1 || true
    else
        log "creating container $CONTAINER from $IMAGE"
        podman run -d --name "$CONTAINER" \
            -v "$REPO_ROOT":/src:ro,Z \
            -v "$OUT_DIR":/out:Z \
            "$IMAGE" sleep infinity >/dev/null
    fi
}

build_in_podman() {
    ensure_container
    if ! podman exec "$CONTAINER" bash -lc \
        'command -v cmake >/dev/null 2>&1 && command -v c++ >/dev/null 2>&1 && test -f /usr/include/KF6/KIOCore/KOverlayIconPlugin'; then
        log "installing build dependencies in $CONTAINER: ${PACKAGES[*]}"
        podman exec "$CONTAINER" dnf install -y "${PACKAGES[@]}"
    else
        log "build dependencies already present in $CONTAINER"
    fi
    if [ "$CLEAN" = "1" ]; then
        podman exec "$CONTAINER" rm -rf /out/build
    fi
    log "engine=podman image=$IMAGE container=$CONTAINER build=/out/build type=$BUILD_TYPE tests=$TESTS jobs=$JOBS"
    podman exec "$CONTAINER" bash -lc \
        "cmake -S /src/desktop/dolphin -B /out/build -DCMAKE_BUILD_TYPE=$BUILD_TYPE -DDRIVE_NATIVE_DOLPHIN_TESTS=$TESTS && cmake --build /out/build --parallel $JOBS"
    finish_build "$OUT_DIR/build"
}

case "$ENGINE" in
    host)
        host_capable || die "DRIVE_NATIVE_DOLPHIN_ENGINE=host but cmake/KF6 development headers are missing"
        build_in_host
        ;;
    podman)
        build_in_podman
        ;;
    auto)
        if host_capable; then
            build_in_host
        else
            log "cmake/KF6 headers not found locally; falling back to podman"
            build_in_podman
        fi
        ;;
esac
