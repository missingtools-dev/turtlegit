#!/bin/sh
# Install TurtleGIT from the unpacked tarball. PREFIX defaults to /usr/local; DESTDIR supported.
set -eu
PREFIX="${PREFIX:-/usr/local}"
cd "$(dirname "$0")"
D="${DESTDIR:-}$PREFIX"
install -Dm755 turtlegit "$D/bin/turtlegit"
install -Dm644 turtlegit.desktop "$D/share/applications/turtlegit.desktop"
install -Dm644 turtlegit.svg "$D/share/icons/hicolor/scalable/apps/turtlegit.svg"
install -Dm644 io.github.missingtools_dev.TurtleGit.metainfo.xml "$D/share/metainfo/io.github.missingtools_dev.TurtleGit.metainfo.xml"
install -Dm644 LICENSE "$D/share/licenses/turtlegit/LICENSE"
# Polkit policy of administrator mode. polkit only reads /usr/share/polkit-1/actions, whatever PREFIX
# is, so that is the default target (override: POLKIT_ACTIONS_DIR). The exec.path annotation must be
# the installed program. Needs root; a failure only disables administrator mode.
A="${POLKIT_ACTIONS_DIR:-${DESTDIR:-}/usr/share/polkit-1/actions}"
POL=io.github.missingtools_dev.TurtleGit.policy
if mkdir -p "$A" 2>/dev/null \
  && sed "s|>/usr/bin/turtlegit<|>$PREFIX/bin/turtlegit<|" "$POL" > "$A/$POL" 2>/dev/null \
  && chmod 644 "$A/$POL"; then
  :
else
  echo "Note: could not install $A/$POL (run as root to enable administrator mode)" >&2
fi
echo "Installed to $D"
