#!/bin/sh
# Remove files installed by install.sh (same PREFIX/DESTDIR).
set -eu
PREFIX="${PREFIX:-/usr/local}"
D="${DESTDIR:-}$PREFIX"
rm -f "$D/bin/turtlegit" "$D/share/applications/turtlegit.desktop" \
  "$D/share/icons/hicolor/scalable/apps/turtlegit.svg" \
  "$D/share/metainfo/io.github.missingtools_dev.TurtleGit.metainfo.xml"
rm -rf "$D/share/licenses/turtlegit"
rm -f "${POLKIT_ACTIONS_DIR:-${DESTDIR:-}/usr/share/polkit-1/actions}/io.github.missingtools_dev.TurtleGit.policy" 2>/dev/null || true
echo "Removed from $D"
