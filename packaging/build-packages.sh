#!/usr/bin/env bash
# Build dist/turtlegit-<ver>-linux-x86_64.tar.gz, dist/turtlegit_<ver>_amd64.deb and
# dist/turtlegit-<ver>-1.x86_64.rpm inside the dev container.
# Run via `./dev.sh package`. The .deb is assembled by hand with dpkg-deb, the .rpm with rpmbuild
# from packaging/turtlegit.spec (needs the `rpm` package in the dev image: `./dev.sh image`).
set -euo pipefail
cd "$(dirname "$0")/.."
IMG=turtlegit-dev
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/work -e CARGO_HOME=/work/.cargo-home \
  -v "$PWD:/work" -w /work "$IMG" bash -euo pipefail -c '
VER=$(sed -n "s/^version = \"\(.*\)\"/\1/p" Cargo.toml | head -1)
if command -v xmllint >/dev/null; then xmllint --noout packaging/io.github.missingtools_dev.TurtleGit.policy; fi
cargo build --release -p turtlegit-ui
BIN=target/release/turtlegit
P=packaging
rm -rf dist; mkdir -p dist
# --- tarball
T=dist/stage/turtlegit-$VER-linux-x86_64
mkdir -p $T
cp $BIN LICENSE $P/turtlegit.desktop $P/turtlegit.svg $P/io.github.missingtools_dev.TurtleGit.metainfo.xml $P/io.github.missingtools_dev.TurtleGit.policy $P/install.sh $P/uninstall.sh $T/
tar -C dist/stage --owner=0 --group=0 -czf dist/turtlegit-$VER-linux-x86_64.tar.gz turtlegit-$VER-linux-x86_64
# --- deb
R=dist/stage/deb
mkdir -p $R/DEBIAN
PREFIX=/usr DESTDIR=$PWD/$R sh $T/install.sh >/dev/null
install -Dm644 LICENSE $R/usr/share/doc/turtlegit/copyright
rm -rf $R/usr/share/licenses
SIZE=$(du -sk $R/usr | cut -f1)
cat > $R/DEBIAN/control <<EOF
Package: turtlegit
Version: $VER
Section: utils
Priority: optional
Architecture: amd64
Maintainer: TurtleGIT contributors <noreply@example.invalid>
Installed-Size: $SIZE
Depends: libc6 (>= 2.34), libgcc-s1, libfontconfig1, libfreetype6, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcb1, libgl1, libegl1, libxcursor1, libxi6, libxrender1, libwayland-client0, libwayland-egl1
Recommends: git, openssh-client, xdg-utils, libglib2.0-bin, fonts-dejavu-core, polkitd | policykit-1, pkexec | policykit-1, libsecret-tools
Description: Dual-pane file manager with TortoiseGit-style git tools
 TurtleGIT is a Total Commander style dual-pane file manager with git status
 overlays and a context menu of common git commands.
EOF
dpkg-deb --root-owner-group --build $R dist/turtlegit_${VER}_amd64.deb >/dev/null
# --- rpm (same staged /usr tree, spec in packaging/turtlegit.spec)
RT=$PWD/dist/stage/rpm
RS=dist/stage/rpmroot
mkdir -p $RT
PREFIX=/usr DESTDIR=$PWD/$RS sh $T/install.sh >/dev/null
# rpm helper scripts open the system rpm database, which a non-root user cannot: give them a
# private one through a throw-away HOME/.rpmmacros
mkdir -p $RT/home $RT/db
echo "%_dbpath $RT/db" > $RT/home/.rpmmacros
HOME=$RT/home rpmbuild -bb --quiet --target x86_64-linux \
  --define "_topdir $RT" \
  --define "tg_version $VER" \
  --define "tg_stage $PWD/$RS" \
  --define "tg_date $(LC_ALL=C date +"%a %b %d %Y")" \
  --buildroot $RT/root $P/turtlegit.spec
cp $RT/RPMS/x86_64/turtlegit-$VER-1.x86_64.rpm dist/
rm -rf dist/stage
ls -l dist
'
