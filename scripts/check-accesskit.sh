#!/usr/bin/env bash
# Debian/Ubuntu test packages in addition to the normal build dependencies:
# xvfb xauth dbus-daemon at-spi2-core python3-gi libxkbcommon-x11-0
# libx11-xcb1 libxcursor1 libxi6 libxrandr2 libgl1-mesa-dri libegl1 libgl1
set -euo pipefail
probe=$(realpath "$(dirname "$0")/check-accesskit.py")
flow=$(realpath "${1:-target/debug/flow}")
test -x "$flow"
home=$(mktemp -d)
trap 'rm -rf -- "$home"' EXIT
# No inherited display, accessibility bus, preferences or user media.
cd "$home"
env -i PATH="$PATH" HOME="$home" XDG_RUNTIME_DIR="$home" LANG=C.UTF-8 \
    FLOW_TEST_SESSION=isolated GSETTINGS_BACKEND=memory LIBGL_ALWAYS_SOFTWARE=1 WGPU_BACKEND=gl \
    xvfb-run -a -s '-screen 0 1440x900x24 -nolisten tcp' \
    dbus-run-session -- /usr/bin/python3 -I -u "$probe" "$flow"
