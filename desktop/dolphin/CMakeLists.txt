# SPDX-FileCopyrightText: 2026 Drive Native contributors
# SPDX-License-Identifier: MIT
#
# Dolphin / KIO overlay-icon plugin for Drive Native sync state.
#
# Build (inside a Fedora container that has the KF6 development packages):
#   cmake -S desktop/dolphin -B /tmp/dn-dolphin-build -DCMAKE_BUILD_TYPE=Release
#   cmake --build /tmp/dn-dolphin-build --parallel
#
# Required Fedora packages:
#   cmake gcc-c++ make qt6-qtbase-devel kf6-kio-devel kf6-kcoreaddons-devel
#   extra-cmake-modules
#
# Fedora note: the multi-component `find_package(KF6 COMPONENTS ...)` only
# works after `find_package(ECM ...)` adds ECM's find-modules (FindKF6.cmake)
# to CMAKE_MODULE_PATH.  That is why extra-cmake-modules must be installed and
# why this file calls find_package(ECM) before find_package(KF6 ...).
#
# Install destination (packaging only; the RPM build copies the .so itself, it
# does not run `cmake --install`):
#   ${KDE_INSTALL_PLUGINDIR}/kf6/overlayicon/libdrive_native_dolphin.so
# Fedora: /usr/lib64/qt6/plugins/kf6/overlayicon/libdrive_native_dolphin.so
#
# The plugin embeds all of its metadata via Q_PLUGIN_METADATA
# (IID org.kde.overlayicon.drivenative); no companion .json or .desktop file is
# installed. Dolphin 26.x discovers it with
#   KPluginMetaData::findPlugins("kf6/overlayicon", {}, AllowEmptyMetaData)
#   QPluginLoader(data.fileName()).instance()
# so a bare shared object in that directory is sufficient (same as the
# dolphin-plugins "mountedisooverlay.so" shipped by Fedora).
#
# The shared object is NOT stripped here; Fedora's brp-strip handles it during
# rpmbuild. Set DRIVE_NATIVE_DOLPHIN_STRIP=1 in the build script to strip it
# manually for non-RPM use.
#
# BUILD_SHARED_LIBS=ON is required: kcoreaddons_add_plugin() silently produces
# a STATIC plugin when it is unset, and it also expects
# CMAKE_LIBRARY_OUTPUT_DIRECTORY to be defined.  Both are set below.

cmake_minimum_required(VERSION 3.16)

project(drive_native_dolphin
    VERSION 0.1.0
    DESCRIPTION "Drive Native sync-state overlay icons for Dolphin"
    LANGUAGES CXX
)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_AUTOMOC ON)
set(CMAKE_INCLUDE_CURRENT_DIR ON)

# kcoreaddons_add_plugin() builds a STATIC plugin when BUILD_SHARED_LIBS is not
# ON, and requires CMAKE_LIBRARY_OUTPUT_DIRECTORY to be set.  Dolphin loads
# overlay plugins from a shared object, so be explicit.
set(BUILD_SHARED_LIBS ON)
if(NOT CMAKE_LIBRARY_OUTPUT_DIRECTORY)
    set(CMAKE_LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}")
endif()

option(DRIVE_NATIVE_DOLPHIN_TESTS
    "Build the QPluginLoader verification harness (not installed)" ON)

# ECM provides FindKF6.cmake, i.e. the multi-component find_package(KF6 ...)
# that KIO/KCoreAddons use.  KDEInstallDirs is deliberately not included: this
# plugin does not use any other KDE install directory, and KDEInstallDirs6
# probes for a Qt5 qmake.  KDE_INSTALL_PLUGINDIR is defaulted below instead.
find_package(ECM REQUIRED NO_MODULE)
set(CMAKE_MODULE_PATH ${ECM_MODULE_PATH} ${CMAKE_MODULE_PATH})

find_package(Qt6 6.4 REQUIRED COMPONENTS Core DBus Gui)
find_package(KF6 REQUIRED COMPONENTS CoreAddons KIO)

# KF6CoreAddons provides the kcoreaddons_add_plugin() macro. Depending on the
# distro packaging, find_package(KF6 COMPONENTS CoreAddons) already loads the
# macro file; fall back to including it explicitly if it did not.
if(NOT COMMAND kcoreaddons_add_plugin)
    include("${KF6CoreAddons_DIR}/KF6CoreAddonsMacros.cmake" OPTIONAL)
endif()
if(NOT COMMAND kcoreaddons_add_plugin)
    message(FATAL_ERROR
        "kcoreaddons_add_plugin() is unavailable. Install the KF6CoreAddons "
        "development files (Fedora: kf6-kcoreaddons-devel).")
endif()

# KDEInstallDirs normally comes with ECM in a full KF6 app; provide the
# Fedora/RHEL default (lib64/qt6/plugins) if it is not defined.
if(NOT DEFINED KDE_INSTALL_PLUGINDIR)
    include(GNUInstallDirs)
    set(KDE_INSTALL_PLUGINDIR "${CMAKE_INSTALL_LIBDIR}/qt6/plugins"
        CACHE PATH "KDE plugin install directory")
endif()

kcoreaddons_add_plugin(drive_native_dolphin
    INSTALL_NAMESPACE "kf6/overlayicon"
    SOURCES
        drive_native_overlay.cpp
)

target_link_libraries(drive_native_dolphin PRIVATE
    Qt6::Core
    Qt6::DBus
    KF6::KIOCore
)

if(CMAKE_CXX_COMPILER_ID MATCHES "GNU|Clang")
    target_compile_options(drive_native_dolphin PRIVATE -Wall -Wextra)
endif()

if(DRIVE_NATIVE_DOLPHIN_TESTS)
    enable_testing()

    add_executable(dolphin_overlay_harness
        tests/dolphin_overlay_harness.cpp
    )
    target_link_libraries(dolphin_overlay_harness PRIVATE
        Qt6::Core
        Qt6::Gui
        Qt6::DBus
        KF6::KIOCore
    )
    add_dependencies(dolphin_overlay_harness drive_native_dolphin)

    add_test(NAME dolphin_overlay_plugin_lifecycle
        COMMAND dolphin_overlay_harness $<TARGET_FILE:drive_native_dolphin>)
endif()
