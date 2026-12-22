#!/usr/bin/env bash
# Build the experimental drive-native RPM (main package plus optional
# file-manager subpackages).
#
# The RPM is assembled from the same source commit and the same staging tree as
# the .deb: this script runs scripts/build-linux.sh (cargo release binaries, GIO
# module, PyInstaller GUI) and scripts/stage-linux.sh on the Ubuntu build host,
# adds the KF6 Dolphin overlay plug-in (built by scripts/build-dolphin-plugin.sh
# on a Fedora/KF6 host), then runs rpmbuild -bb on
# packaging/rpm/drive-native.spec. rpmbuild never compiles the Rust binaries or
# the GUI: the spec packages the pre-staged installation tree.
#
# The staging tree must be produced on the Ubuntu build host because
# scripts/stage-linux.sh asserts the Ubuntu multiarch GIO module path; rpmbuild
# itself is portable and runs on Fedora (optionally inside rootless podman).
# The pipeline is therefore split into phases that can run on the two hosts
# used by this project:
#
#   build host (Ubuntu 24.04, glibc 2.39 baseline)
#       prepare   cargo release bins + GIO module + PyInstaller GUI + staging
#   Fedora/KF6 host (or rootless podman container)
#       dolphin   build desktop/dolphin -> libdrive_native_dolphin.so
#       rpm       inject the plug-in, rpmbuild -bb, collect all RPMs + SHA256SUMS
#   one host
#       all       prepare + rpm (legacy direct build; default)
#
# usage:
#   GUI_PYTHON=/abs/.venv-build/bin/python \
#   DRIVE_NATIVE_SOURCE_COMMIT=$(git rev-parse HEAD) \
#   bash scripts/build-rpm.sh /absolute/output/dir [options]
#
# options:
#   --phase prepare|dolphin|rpm|all   (default: all)
#   --dolphin-plugin /abs/libdrive_native_dolphin.so
#       Use a prebuilt KF6 plug-in instead of building one in this invocation.
#   --without-dolphin
#       Do not build/require the Dolphin plug-in. Only valid when the spec has
#       no drive-native-dolphin subpackage; the spec %check fails otherwise.
#   --container-image <image>
#       Run the Fedora-side phase (dolphin/rpm) inside rootless podman. The
#       image must provide rpm-build, binutils, cpio, xz and (for the plug-in)
#       cmake/gcc-c++/qt6-qtbase-devel/kf6-kio-devel/kf6-kcoreaddons-devel/
#       extra-cmake-modules; see notes/build/containers/. The host only needs
#       podman; the project tree is mounted read-only and the output directory
#       is mounted at /out.
#   --in-container
#       Internal: the current process already runs inside the --container-image
#       step (skip the podman re-exec).
#   -h, --help
#
# environment:
#   GUI_PYTHON                    prepare/all: locked PySide6 venv python
#   DRIVE_NATIVE_SOURCE_COMMIT    prepare/all: 40-hex source commit to embed
#   DRIVE_NATIVE_DOLPHIN_PLUGIN   prebuilt plug-in path (same as the option)
#   DRIVE_NATIVE_REQUIRE_DOLPHIN  forwarded to scripts/stage-linux.sh
#   DRIVE_NATIVE_DOLPHIN_*        forwarded to scripts/build-dolphin-plugin.sh
#
# The output directory receives:
#   build/            build-linux.sh output (bins + GUI onedir + GIO module)
#   build/dolphin/    Dolphin plug-in copied next to the build output
#   stage/            installation tree handed to rpmbuild via --define _stagedir
#   rpmbuild/         rpmbuild topdir
#   dolphin/          Dolphin plug-in build output
#   rpm-build.log     complete rpmbuild log
#   <name>-<evr>.<arch>.rpm    every produced package (main + subpackages)
#   SHA256SUMS        sha256 of every produced package
#
# The output directory is the only state shared between the phases: copy
# build/ + stage/ to the Fedora host and run --phase rpm there, or run both
# phases in one output directory on a single host.
set -euo pipefail

die() {
    printf 'build-rpm: error: %s\n' "$*" >&2
    exit 1
}

log() {
    printf 'build-rpm: %s\n' "$*"
}

section() {
    printf '\n== %s ==\n' "$*"
}

usage() {
    sed -n '2,/^set -euo pipefail$/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
}

# --- command line -----------------------------------------------------------
output=""
phase="all"
container_image=""
dolphin_plugin="${DRIVE_NATIVE_DOLPHIN_PLUGIN:-}"
without_dolphin=0
in_container=0

while [ $# -gt 0 ]; do
    case "$1" in
        --phase)
            [ $# -ge 2 ] || die "--phase needs a value"
            phase=$2
            shift 2
            ;;
        --dolphin-plugin)
            [ $# -ge 2 ] || die "--dolphin-plugin needs a value"
            dolphin_plugin=$2
            shift 2
            ;;
        --without-dolphin)
            without_dolphin=1
            shift
            ;;
        --container-image)
            [ $# -ge 2 ] || die "--container-image needs a value"
            container_image=$2
            shift 2
            ;;
        --in-container)
            in_container=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        --*)
            die "unknown option: $1 (see --help)"
            ;;
        *)
            [ -z "$output" ] || die "output directory given twice: $1"
            output=$1
            shift
            ;;
    esac
done

case "$phase" in
    prepare | dolphin | rpm | all) ;;
    *) die "invalid --phase: $phase (prepare|dolphin|rpm|all)" ;;
esac

[ -n "$output" ] || die "usage: scripts/build-rpm.sh /absolute/output/dir [options] (see --help)"
case "$output" in
    /*) ;;
    *) die "output directory must be absolute: $output" ;;
esac
if [ "$output" = / ]; then
    die "refusing to use / as the output directory"
fi

project=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project"
[ -f scripts/build-linux.sh ] || die "not a drive-native source tree: $project"
[ -f packaging/rpm/drive-native.spec ] || die "missing packaging/rpm/drive-native.spec"

mkdir -p "$output"
work=$(CDPATH='' cd -- "$output" && pwd)
spec=packaging/rpm/drive-native.spec

# --- spec identity ----------------------------------------------------------
spec_version=$(awk '/^Version:[[:space:]]/ {print $2; exit}' "$spec")
spec_release=$(awk '/^Release:[[:space:]]/ {print $2; exit}' "$spec")
main_name=$(awk '/^Name:[[:space:]]/ {print $2; exit}' "$spec")
[ -n "$spec_version" ] || die "cannot read Version from $spec"
[ -n "$spec_release" ] || die "cannot read Release from $spec"
[ -n "$main_name" ] || die "cannot read Name from $spec"
version=$spec_version
release=$spec_release

spec_packages=("$main_name")
while IFS= read -r sub; do
    [ -n "$sub" ] && spec_packages+=("$sub")
done < <(awk '/^%package[[:space:]]+-n[[:space:]]+/ {print $3}' "$spec")
spec_has_dolphin=0
for pkg in "${spec_packages[@]}"; do
    [ "$pkg" = drive-native-dolphin ] && spec_has_dolphin=1
done

if [ "$spec_has_dolphin" = 1 ]; then
    require_dolphin=1
else
    require_dolphin=0
fi
if [ "$without_dolphin" = 1 ]; then
    if [ "$spec_has_dolphin" = 1 ]; then
        die "--without-dolphin is invalid: $spec defines the drive-native-dolphin subpackage and its %check requires the plug-in"
    fi
    require_dolphin=0
    dolphin_plugin=""
fi

# Plug-in paths are validated/copied inside the phases; a path that is relative
# to the (possibly mounted) output directory is accepted.
case "$dolphin_plugin" in
    '') ;;
    /*) ;;
    *) die "Dolphin plug-in path must be absolute: $dolphin_plugin" ;;
esac

# --- helpers ----------------------------------------------------------------
reset_output_dirs() {
    # Only remove directories this script owns; never the whole output dir.
    rm -rf -- "$work/build" "$work/stage" "$work/rpmbuild"
    rm -f -- "$work"/*.rpm "$work"/SHA256SUMS
}

mirror_deb_build_flags() {
    # Build-flag parity with the .deb build. debhelper injects the values of
    # `dpkg-buildflags` (and SOURCE_DATE_EPOCH from debian/changelog) into the
    # debian/rules environment, but direct cargo/build-script invocations do not
    # inherit them. Mirror every unset variable so a standalone .rpm build on the
    # Ubuntu build host uses the same Rust codegen (RUSTFLAGS), the same C/asm
    # hardening and reproducibility flags (CFLAGS/CXXFLAGS/CPPFLAGS/LDFLAGS) and
    # the same reproducible timestamp as the .deb built from the same tree.
    # Explicit environment values are never overridden; hosts without
    # dpkg-buildflags (for example Fedora/RHEL) simply skip this block.
    if command -v dpkg-buildflags >/dev/null 2>&1; then
        if [ -z "${RUSTFLAGS:-}" ]; then
            local value
            value=$(dpkg-buildflags --get RUSTFLAGS 2>/dev/null || true)
            if [ -n "$value" ]; then
                RUSTFLAGS=$value
                export RUSTFLAGS
            fi
        fi
        local var value
        for var in CFLAGS CXXFLAGS CPPFLAGS LDFLAGS; do
            if [ -z "${!var:-}" ]; then
                value=$(dpkg-buildflags --get "$var" 2>/dev/null || true)
                if [ -n "$value" ]; then
                    export "$var=$value"
                fi
            fi
        done
        if [ -z "${SOURCE_DATE_EPOCH:-}" ] && command -v dpkg-parsechangelog >/dev/null 2>&1; then
            local stamp
            stamp=$(dpkg-parsechangelog -S Timestamp 2>/dev/null || true)
            if [ -n "$stamp" ]; then
                SOURCE_DATE_EPOCH=$stamp
                export SOURCE_DATE_EPOCH
            fi
        fi
    fi
    echo "RUSTFLAGS=${RUSTFLAGS:-<unset>}"
    echo "CFLAGS=${CFLAGS:-<unset>}"
    echo "CXXFLAGS=${CXXFLAGS:-<unset>}"
    echo "CPPFLAGS=${CPPFLAGS:-<unset>}"
    echo "LDFLAGS=${LDFLAGS:-<unset>}"
    echo "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-<unset>}"
}

check_source_commit() {
    local commit=${1:-}
    case "$commit" in
        *[!0-9a-f]* | '')
            die "DRIVE_NATIVE_SOURCE_COMMIT must be lowercase 40-hex, got: '${commit}'"
            ;;
    esac
    [ "${#commit}" -eq 40 ] || die "DRIVE_NATIVE_SOURCE_COMMIT must be 40 hex characters, got ${#commit}"
}

# Resolve the prebuilt Dolphin plug-in for the current process context. Inside
# the container the host path is mounted at /out, so the caller passes the
# container path; on the host it is a plain path.
resolve_plugin() {
    local candidate=${1:-}
    if [ -z "$candidate" ]; then
        candidate=${DRIVE_NATIVE_DOLPHIN_PLUGIN:-}
    fi
    if [ -z "$candidate" ] && [ -f "$work/dolphin/libdrive_native_dolphin.so" ]; then
        candidate=$work/dolphin/libdrive_native_dolphin.so
    fi
    [ -n "$candidate" ] || return 1
    [ -f "$candidate" ] || die "Dolphin plug-in not found: $candidate"
    printf '%s' "$candidate"
}

# --- phase: prepare ---------------------------------------------------------
phase_prepare() {
    section "prepare: build-linux.sh + stage-linux.sh ($(uname -n))"
    : "${GUI_PYTHON:?Set GUI_PYTHON to the locked build venv python}"
    [ -x "$GUI_PYTHON" ] || die "GUI_PYTHON is not executable: $GUI_PYTHON"
    : "${DRIVE_NATIVE_SOURCE_COMMIT:?Set DRIVE_NATIVE_SOURCE_COMMIT to the source commit}"
    check_source_commit "$DRIVE_NATIVE_SOURCE_COMMIT"
    # Non-interactive ssh sessions do not source ~/.cargo/env; fall back to the
    # rustup standard location and fail early with a clear message.
    if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
        PATH=$HOME/.cargo/bin:$PATH
        export PATH
    fi
    command -v cargo >/dev/null 2>&1 || die "cargo not found in PATH (add ~/.cargo/bin)"

    if command -v dpkg-parsechangelog >/dev/null 2>&1; then
        changelog_version=$(dpkg-parsechangelog -S Version)
        if [ "$changelog_version" != "$version" ]; then
            die "Version mismatch: spec Version=$version but debian/changelog is $changelog_version; bump debian/changelog before building the RPM"
        fi
    fi

    log "PROJECT=$project"
    log "OUTPUT=$work"
    log "GUI_PYTHON=$GUI_PYTHON"
    log "SOURCE_COMMIT=$DRIVE_NATIVE_SOURCE_COMMIT"
    log "SPEC_VERSION=$version"
    log "SPEC_PACKAGES=${spec_packages[*]}"
    mirror_deb_build_flags

    reset_output_dirs
    build=$work/build
    stage=$work/stage

    section "[prepare 1/2] build-linux.sh (cargo release bins + GIO module + PyInstaller GUI)"
    bash scripts/build-linux.sh "$build"

    if [ "$require_dolphin" = 1 ]; then
        section "[prepare 1.5/2] Dolphin plug-in into the build output"
        plugin=$(resolve_plugin "$dolphin_plugin") || die \
            "the spec defines drive-native-dolphin, so the KF6 plug-in is required; build it first with 'scripts/build-rpm.sh <out> --phase dolphin --container-image <image>' (or the .sh on a KF6 host) and pass --dolphin-plugin <abs .so>"
        install -Dm755 "$plugin" "$build/dolphin/libdrive_native_dolphin.so"
        log "DOLPHIN_PLUGIN=$build/dolphin/libdrive_native_dolphin.so"
        log "DOLPHIN_PLUGIN_SHA256=$(sha256sum "$build/dolphin/libdrive_native_dolphin.so" | awk '{print $1}')"
        export DRIVE_NATIVE_REQUIRE_DOLPHIN=1
    fi

    section "[prepare 2/2] stage-linux.sh (shared deb/rpm installation tree)"
    bash scripts/stage-linux.sh "$build" "$stage"
    [ -d "$stage/usr" ] || die "staging tree was not created: $stage"

    if [ "$require_dolphin" = 1 ]; then
        [ -f "$stage/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so" ] || die \
            "Dolphin plug-in was not staged at /usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so"
    fi
    log "STAGED_FILES=$(find "$stage" -type f | wc -l)"
    log "STAGE=$stage"
}

# --- phase: dolphin ---------------------------------------------------------
phase_dolphin() {
    section "dolphin: build desktop/dolphin KF6 overlay plug-in ($(uname -n))"
    if [ ! -f scripts/build-dolphin-plugin.sh ]; then
        die "scripts/build-dolphin-plugin.sh is missing from this tree"
    fi
    local out=$work/dolphin
    mkdir -p "$out"
    # The builder container has cmake + KF6 headers; force host mode so the
    # script never tries to start a nested container.
    DRIVE_NATIVE_DOLPHIN_ENGINE=host \
        bash scripts/build-dolphin-plugin.sh "$out" | tee "$work/dolphin-build.out"
    [ -f "$out/libdrive_native_dolphin.so" ] || die "plug-in build produced no $out/libdrive_native_dolphin.so"
    grep -E '^OUTPUT_(PLUGIN|SIZE|SHA256|GLIBC_MAX)=' "$work/dolphin-build.out" || true
    log "DOLPHIN_PLUGIN=$out/libdrive_native_dolphin.so"
}

# --- phase: rpm -------------------------------------------------------------
assert_equal() {
    local label=$1 expected=$2 actual=$3
    [ "$expected" = "$actual" ] || die "$label: expected '$expected', got '$actual'"
}

collect_and_verify_rpms() {
    local topdir=$1
    local arch
    arch=$(rpm --eval '%{_arch}')
    local -a found=()
    local rpm_file
    while IFS= read -r rpm_file; do
        found+=("$rpm_file")
    done < <(find "$topdir/RPMS" -type f -name '*.rpm' | sort)
    [ "${#found[@]}" -gt 0 ] || die "rpmbuild produced no .rpm"
    assert_equal "RPM count (${spec_packages[*]})" "${#spec_packages[@]}" "${#found[@]}"

    local pkg expected_name src dest
    for pkg in "${spec_packages[@]}"; do
        expected_name="$pkg-$version-$release.$arch.rpm"
        src=$(find "$topdir/RPMS" -type f -name "$expected_name" -print -quit)
        [ -n "$src" ] || die "expected package not produced: $expected_name (found: ${found[*]})"
        dest=$work/$expected_name
        cp -f "$src" "$dest"
        log "RPM[$pkg]=$dest"
    done

    # SHA256SUMS covers every produced package.
    (
        cd "$work"
        sha256sum ./*.rpm >SHA256SUMS
    )
    log "SHA256SUMS:"
    sed 's/^/  /' "$work/SHA256SUMS"
}

rpm_assert_common() {
    local rpm_file=$1
    local files
    files=$(rpm -qpl "$rpm_file")
    # Only the packaged *path* is checked, not file names: the PyInstaller
    # bundle legitimately contains names such as
    # _cffi_backend.cpython-312-x86_64-linux-gnu.so.
    if grep -q '^/usr/lib/x86_64-linux-gnu/' <<<"$files"; then
        die "Ubuntu multiarch path leaked into $rpm_file"$'\n'"$(grep '^/usr/lib/x86_64-linux-gnu/' <<<"$files")"
    fi
}

# The main package ships the PyInstaller GUI bundle as opaque files. The bundle
# must not leak its private Qt/Python libraries into automatic dependencies: a
# libQt6Core.so.6() requirement would either be unsatisfiable or drag a second,
# different Qt into the transaction. The drive-native-dolphin plug-in does legitimately
# Require the system Qt6/KF6 sonames, so this guard is only applied to the main
# package.
rpm_assert_no_bundled_gui_leak() {
    local rpm_file=$1
    local requires provides
    requires=$(rpm -qp --requires "$rpm_file" 2>/dev/null || true)
    provides=$(rpm -qp --provides "$rpm_file" 2>/dev/null || true)
    if grep -Eiq 'libqt|pyside|shiboken|libpython|qt6|python3dist' <<<"$requires"; then
        die "bundled GUI runtime leaked into Requires of $rpm_file"$'\n'"$(grep -Ei 'libqt|pyside|shiboken|libpython|qt6|python3dist' <<<"$requires")"
    fi
    if grep -Eiq 'libqt|pyside|shiboken|libpython|qt6|python3dist' <<<"$provides"; then
        die "bundled GUI runtime leaked into Provides of $rpm_file"$'\n'"$(grep -Ei 'libqt|pyside|shiboken|libpython|qt6|python3dist' <<<"$provides")"
    fi
}

rpm_assert_modern() {
    local main_rpm=$work/$main_name-$version-$release.x86_64.rpm
    local files requires recommends suggests
    files=$(rpm -qpl "$main_rpm")
    requires=$(rpm -qp --requires "$main_rpm" 2>/dev/null || true)
    recommends=$(rpm -qp --recommends "$main_rpm" 2>/dev/null || true)
    suggests=$(rpm -qp --suggests "$main_rpm" 2>/dev/null || true)

    rpm_assert_common "$main_rpm"
    rpm_assert_no_bundled_gui_leak "$main_rpm"

    local pattern
    for pattern in \
        '^/usr/bin/drive-native$' \
        '^/usr/lib/drive-native/drive-native-fsd$' \
        '^/usr/lib/drive-native/drive-native-worker$' \
        '^/usr/lib/drive-native/drive-native-setup$' \
        '^/usr/lib/drive-native/gui/drive-native-gui$' \
        '^/usr/lib64/gio/modules/libdrive-native-probe\.so$' \
        '^/usr/lib/systemd/user/drive-native\.service$' \
        '^/usr/lib/systemd/user/drive-native-unlock\.service$' \
        '^/usr/lib/systemd/user/drive-native@\.service$' \
        '^/usr/lib/systemd/user/drive-native-unlock@\.service$' \
        '^/etc/xdg/autostart/drive-native-login\.desktop$' \
        '^/usr/share/drive-native/filemanager/drive_native_provider\.py$' \
        '^/usr/share/doc/drive-native/SOURCE_COMMIT$'
    do
        grep -Eq "$pattern" <<<"$files" || die "expected main-package file missing: $pattern"
    done

    # The optional file managers are subpackages now; the main package must not
    # ship their extensions or the Dolphin plug-in.
    for pattern in '/usr/share/nemo-python/' '/usr/share/nautilus-python/' '/usr/lib64/qt6/plugins/kf6/overlayicon/'; do
        if grep -q "$pattern" <<<"$files"; then
            die "main package must not ship $pattern"$'\n'"$(grep "$pattern" <<<"$files")"
        fi
    done
    if grep -Eiq '^(nemo-python|nautilus-python|python3-gobject|gnome-keyring)' <<<"$requires"; then
        die "main package must not Require a file-manager/keyring package"$'\n'"$(grep -Eiq '^(nemo-python|nautilus-python|python3-gobject|gnome-keyring)' <<<"$requires" || true)"
    fi
    if grep -Eiq 'nemo|nautilus|gnome-keyring|python3-gobject' <<<"$recommends"; then
        die "main package weak dependency pulls a file manager/keyring package"$'\n'"$recommends"
    fi
    if [ -n "$recommends" ]; then
        assert_equal "main Recommends" "google-noto-sans-cjk-fonts" "$recommends"
    fi
    for dep in drive-native-nemo drive-native-nautilus drive-native-dolphin; do
        grep -qx "$dep" <<<"$suggests" || die "main package does not Suggest $dep"
    done

    local evr="$main_name = $version-$release"
    local sub_rpm
    for sub in drive-native-nemo drive-native-nautilus drive-native-dolphin; do
        sub_rpm=$work/$sub-$version-$release.x86_64.rpm
        rpm_assert_common "$sub_rpm"
        local sub_files sub_requires
        sub_files=$(rpm -qpl "$sub_rpm")
        sub_requires=$(rpm -qp --requires "$sub_rpm" 2>/dev/null || true)
        grep -qx "$evr" <<<"$sub_requires" || die "$sub does not Require $evr"
        case "$sub" in
            drive-native-nemo)
                grep -qx '/usr/share/nemo-python/extensions/drive_native_nemo.py' <<<"$sub_files" \
                    || die "nemo subpackage payload is wrong"
                grep -qx 'nemo-python' <<<"$sub_requires" || die "nemo subpackage lacks nemo-python Requires"
                grep -qx 'python3-gobject' <<<"$sub_requires" || die "nemo subpackage lacks python3-gobject Requires"
                ;;
            drive-native-nautilus)
                grep -qx '/usr/share/nautilus-python/extensions/drive_native_nautilus.py' <<<"$sub_files" \
                    || die "nautilus subpackage payload is wrong"
                grep -qx 'nautilus-python' <<<"$sub_requires" || die "nautilus subpackage lacks nautilus-python Requires"
                grep -qx 'python3-gobject' <<<"$sub_requires" || die "nautilus subpackage lacks python3-gobject Requires"
                ;;
            drive-native-dolphin)
                grep -qx '/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so' <<<"$sub_files" \
                    || die "dolphin subpackage payload is wrong"
                grep -qx 'kf6-kio-core-libs' <<<"$sub_requires" || die "dolphin subpackage lacks kf6-kio-core-libs Requires"
                local supplements
                supplements=$(rpm -qp --supplements "$sub_rpm" 2>/dev/null || true)
                grep -qx 'dolphin' <<<"$supplements" || die "dolphin subpackage lacks Supplements: dolphin"
                ;;
        esac
    done
    log "main package Requires=$([ -n "$requires" ] && grep -c . <<<"$requires" || echo 0) entries; subpackages verified"
}

rpm_assert_legacy() {
    local main_rpm=$work/$main_name-$version-$release.x86_64.rpm
    rpm_assert_common "$main_rpm"
    rpm_assert_no_bundled_gui_leak "$main_rpm"
    local requires
    requires=$(rpm -qp --requires "$main_rpm" 2>/dev/null || true)
    local dep
    for dep in glibc libgcc fuse3 glib2 systemd ca-certificates hicolor-icon-theme \
        python3-gobject gvfs gvfs-fuse mesa-libGL mesa-libEGL libdrm \
        libwayland-client libwayland-cursor libwayland-egl libxcb \
        libxkbcommon-x11 xcb-util-cursor libX11 fontconfig dbus-libs
    do
        grep -qx "$dep" <<<"$requires" || die "declared Requires missing from package: $dep"
    done
    local pattern
    for pattern in \
        '^/usr/bin/drive-native$' \
        '^/usr/lib/drive-native/drive-native-fsd$' \
        '^/usr/lib/drive-native/gui/drive-native-gui$' \
        '^/usr/lib64/gio/modules/libdrive-native-probe\.so$' \
        '^/usr/lib/systemd/user/drive-native\.service$' \
        '^/usr/share/doc/drive-native/SOURCE_COMMIT$'
    do
        rpm -qpl "$main_rpm" | grep -Eq "$pattern" || die "expected packaged file missing: $pattern"
    done
}

phase_rpm() {
    section "rpm: rpmbuild -bb ($(uname -n))"
    local stage=$work/stage
    [ -d "$stage/usr" ] || die "no staging tree at $stage; run --phase prepare on the Ubuntu build host and copy build/ + stage/ here first"

    if [ "$require_dolphin" = 1 ]; then
        local staged_plugin=$stage/usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so
        # Prefer the plug-in already staged by the prepare phase; only build it
        # here when the staging tree carries none and none was supplied.
        local plugin=""
        if [ -f "$staged_plugin" ] && [ -z "$dolphin_plugin" ]; then
            log "DOLPHIN_PLUGIN_ALREADY_STAGED=$staged_plugin"
        else
            plugin=$(resolve_plugin "$dolphin_plugin") || plugin=""
            if [ -z "$plugin" ] && [ -f scripts/build-dolphin-plugin.sh ]; then
                section "[rpm 0/2] Dolphin plug-in missing from the staging tree; build it"
                phase_dolphin
                plugin=$work/dolphin/libdrive_native_dolphin.so
            fi
            [ -n "$plugin" ] && [ -f "$plugin" ] || die \
                "drive-native-dolphin is required but no plug-in is available; pass --dolphin-plugin <abs .so> or run --phase dolphin here"
            install -Dm755 "$plugin" "$staged_plugin"
        fi
        log "DOLPHIN_PLUGIN_STAGED=$staged_plugin"
        log "DOLPHIN_PLUGIN_SHA256=$(sha256sum "$staged_plugin" | awk '{print $1}')"
    fi

    local tool
    for tool in rpmbuild rpm rpm2cpio cpio sha256sum strip; do
        command -v "$tool" >/dev/null 2>&1 || die "missing required tool: $tool"
    done

    # Validate the embedded identity before rpmbuild so a wrong staging tree
    # fails with a clear message instead of the spec %check.
    local embedded_commit embedded_version
    embedded_commit=$(cat "$stage/usr/share/doc/drive-native/SOURCE_COMMIT" 2>/dev/null || true)
    embedded_version=$(cat "$stage/usr/share/doc/drive-native/BUILD_VERSION" 2>/dev/null || true)
    [ "$embedded_version" = "$version" ] || die "staged BUILD_VERSION=$embedded_version does not match spec Version=$version"
    case "$embedded_commit" in
        *[!0-9a-f]* | '') die "staged SOURCE_COMMIT is not 40-hex lowercase: '$embedded_commit'" ;;
    esac
    [ "${#embedded_commit}" -eq 40 ] || die "staged SOURCE_COMMIT is not 40 hex characters: '$embedded_commit'"
    if [ -n "${DRIVE_NATIVE_SOURCE_COMMIT:-}" ]; then
        assert_equal "staged SOURCE_COMMIT" "$DRIVE_NATIVE_SOURCE_COMMIT" "$embedded_commit"
    fi

    local topdir=$work/rpmbuild
    local log_file=$work/rpm-build.log
    rm -rf -- "$topdir"
    mkdir -p "$topdir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
    install -m644 "$spec" "$topdir/SPECS/drive-native.spec"

    section "[rpm 1/2] rpmbuild -bb (pre-staged mode, no compilation)"
    log "RPMBUILD=$(rpmbuild --version)"
    log "RPM_HOST=$(uname -n)"
    set +e
    rpmbuild -bb "$topdir/SPECS/drive-native.spec" \
        --define "_topdir $topdir" \
        --define "_stagedir $stage" 2>&1 | tee "$log_file"
    rc=${PIPESTATUS[0]}
    set -e
    if [ "$rc" -ne 0 ]; then
        log "RPMBUILD FAILED (rc=$rc); log: $log_file"
        tail -40 "$log_file" >&2 || true
        exit "$rc"
    fi

    section "[rpm 2/2] collect packages and guard the packaging decisions"
    collect_and_verify_rpms "$topdir"
    if [ "$spec_has_dolphin" = 1 ]; then
        rpm_assert_modern
    else
        rpm_assert_legacy
    fi

    # Verify the embedded identity without installing the package.
    dn_rpm_extract=$(mktemp -d "${TMPDIR:-/tmp}/drive-native-rpm.XXXXXXXX")
    trap 'rm -rf -- "${dn_rpm_extract:-}"' EXIT
    rpm2cpio "$work/$main_name-$version-$release.x86_64.rpm" | (cd "$dn_rpm_extract" && cpio -idm --quiet)
    local pkg_commit pkg_version
    pkg_commit=$(cat "$dn_rpm_extract/usr/share/doc/drive-native/SOURCE_COMMIT")
    pkg_version=$(cat "$dn_rpm_extract/usr/share/doc/drive-native/BUILD_VERSION")
    assert_equal "package SOURCE_COMMIT" "$embedded_commit" "$pkg_commit"
    assert_equal "package BUILD_VERSION" "$version" "$pkg_version"

    section "RPM build summary"
    local rpm_name suffix f sha
    for rpm_name in "${spec_packages[@]}"; do
        suffix=${rpm_name#drive-native}
        suffix=${suffix#-}
        if [ -z "$suffix" ]; then suffix=MAIN; else suffix=$(tr 'a-z-' 'A-Z_' <<<"$suffix"); fi
        f=$work/$rpm_name-$version-$release.x86_64.rpm
        sha=$(awk -v n="./$(basename "$f")" '$2==n {print $1}' "$work/SHA256SUMS")
        printf 'RPM_%s=%s\n' "$suffix" "$f"
        printf 'RPM_%s_SIZE_BYTES=%s\n' "$suffix" "$(stat -c %s "$f")"
        printf 'RPM_%s_SHA256=%s\n' "$suffix" "$sha"
    done
    echo "SOURCE_COMMIT=$embedded_commit"
    echo "BUILD_VERSION=$version"
    echo "RPM_OUTPUT_DIR=$work"
    # GitHub release uploads normalize '~' in asset names; only a hint for the Lead.
    echo "GITHUB_ASSET_NAME_HINT=$(printf '%s' "${main_name}-$version-$release.x86_64.rpm" | tr '~' '.')"
}

# --- container orchestration ------------------------------------------------
run_in_container() {
    local inner_phase=$1
    command -v podman >/dev/null 2>&1 || die "--container-image needs podman on this host"
    [ -n "$container_image" ] || die "--container-image needs a value"

    # The project tree is mounted read-only; the output directory is writable.
    # A prebuilt plug-in outside the output directory is copied into it so the
    # container can see it at /out/dolphin/.
    local -a plugin_args=()
    if [ -n "$dolphin_plugin" ]; then
        case "$dolphin_plugin" in
            "$work"/*) ;;
            *) install -Dm755 "$dolphin_plugin" "$work/dolphin/libdrive_native_dolphin.so" ;;
        esac
        plugin_args=(--dolphin-plugin /out/dolphin/libdrive_native_dolphin.so)
    fi
    local -a env_args=(
        --env DRIVE_NATIVE_DOLPHIN_ENGINE=host
    )
    if [ -n "${DRIVE_NATIVE_SOURCE_COMMIT:-}" ]; then
        env_args+=(--env "DRIVE_NATIVE_SOURCE_COMMIT=$DRIVE_NATIVE_SOURCE_COMMIT")
    fi

    log "podman run $container_image (phase $inner_phase)"
    # SELinux: the staging tree is large and is mounted by several steps, so the
    # bind mounts are unlabelled (:Z would relabel the whole tree on every run and
    # two concurrent containers relabelling the same tree can make it unreadable
    # to the other). Rootless podman already confines the build to the user's
    # own files, so disabling the label separation is both sufficient and faster.
    podman run --rm --userns=keep-id --security-opt label=disable \
        -v "$project:/work/drive-native:ro" \
        -v "$work:/out" \
        -w /work/drive-native \
        "${env_args[@]}" \
        "$container_image" \
        bash /work/drive-native/scripts/build-rpm.sh /out \
        --phase "$inner_phase" --in-container "${plugin_args[@]}"
}

needs_container() {
    [ -n "$container_image" ] && [ "$in_container" = 0 ]
}

# --- main -------------------------------------------------------------------
echo '== drive-native RPM build =='
echo "PROJECT=$project"
echo "OUTPUT=$work"
echo "PHASE=$phase"
echo "SPEC=$spec"
echo "SPEC_VERSION=$version-$release"
echo "SPEC_PACKAGES=${spec_packages[*]}"
echo "CONTAINER_IMAGE=${container_image:-<none>}"
echo "HOST=$(uname -n)"
echo "GLIBC=$(ldd --version | awk 'NR==1 {print $NF}')"

case "$phase" in
    prepare)
        [ -z "$container_image" ] || die "--phase prepare must run on the Ubuntu build host (it needs cargo and the PySide6 venv); use --container-image only for the dolphin/rpm phases"
        phase_prepare
        ;;
    dolphin)
        if needs_container; then
            run_in_container dolphin
        else
            phase_dolphin
        fi
        ;;
    rpm)
        if needs_container; then
            run_in_container rpm
        else
            phase_rpm
        fi
        ;;
    all)
        if needs_container; then
            phase_prepare
            run_in_container rpm
        else
            phase_prepare
            phase_rpm
        fi
        ;;
esac

echo
echo '== drive-native RPM build complete =='
