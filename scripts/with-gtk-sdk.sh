#!/usr/bin/env bash
# Uses GTK development files from the system (libgtk-3-dev / gtk3-devel), or an
# extracted SDK in .dev/gtk-sdk (or $AMS_GTK_SDK) when they are not installed.
set -euo pipefail
amalgam_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
amalgam_sdk="${AMS_GTK_SDK:-$amalgam_root/.dev/gtk-sdk/root}"
if ! pkg-config --exists gtk+-3.0 && [[ -d "$amalgam_sdk/usr" ]]; then
  export PKG_CONFIG_PATH="$amalgam_sdk/usr/lib/x86_64-linux-gnu/pkgconfig:$amalgam_sdk/usr/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
  export PKG_CONFIG_SYSROOT_DIR="$amalgam_sdk"
fi
exec "$@"
