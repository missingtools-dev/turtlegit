#!/usr/bin/env bash
# Build/test/lint inside the dev container so nothing is installed on the host.
#   ./dev.sh image            build the dev image (once, or after docker/dev.Dockerfile changes)
#   ./dev.sh build [args]     cargo build (default: --release is NOT implied)
#   ./dev.sh test|clippy|fmt  run tests / clippy (-D warnings) / rustfmt --check
#   ./dev.sh test-root        run the #[ignore]d administrator-helper tests as root (see docs/dev/ADMIN_HELPER.md)
#   ./dev.sh fmt-fix          apply rustfmt
#   ./dev.sh check            fmt + clippy + test (what CI should run)
#   ./dev.sh run              run the app on the host X11 display (with the host's file icons)
#   ./dev.sh xvfb '<cmd>'     run a shell command under a virtual X display (1400x900) for
#                             screenshots/UI tests: e.g. ./dev.sh xvfb 'target/debug/turtlegit & sleep 3; import -window root shot.png'
#                             (xdotool and ImageMagick `import` are available)
#   ./dev.sh release          release build; prints binary size and shared-library deps
#   ./dev.sh package         build dist/ tarball + .deb + .rpm (see packaging/README.md)
#   ./dev.sh sh               shell in the container
# target/ and .cargo-home/ are created in the repo (git-ignored).
set -euo pipefail
cd "$(dirname "$0")"
IMG=turtlegit-dev
dc() {
  # Memory cap + limited cargo parallelism: several concurrent builds once exhausted the
  # host RAM and froze the machine. Override with TG_MEM / TG_JOBS.
  docker run --rm --memory "${TG_MEM:-10g}" --memory-swap "${TG_MEM:-10g}" \
    --user "$(id -u):$(id -g)" -e HOME=/work -e CARGO_HOME=/work/.cargo-home \
    -e CARGO_BUILD_JOBS="${TG_JOBS:-3}" \
    -v "$PWD:/work" -w /work "$@"
}
case "${1:-}" in
  image) docker build -t $IMG -f docker/dev.Dockerfile docker ;;
  build) shift; dc $IMG cargo build "$@" ;;
  test) shift; dc $IMG cargo test --workspace "$@" ;;
  clippy) shift; dc $IMG cargo clippy --workspace --all-targets "$@" -- -D warnings ;;
  test-root)
    # Build as the normal user (so target/ stays owned by you), then run only the finished test
    # binary as root. It writes to the container's /tmp only.
    "$0" build -p turtlegit-ui --tests
    bin="$(ls -t target/debug/deps/admin_helper-* 2>/dev/null | grep -v '\.d$' | head -1)"
    [ -n "$bin" ] || { echo "admin_helper test binary not found" >&2; exit 1; }
    docker run --rm --user 0 --memory "${TG_MEM:-10g}" -v "$PWD:/work" -w /work $IMG \
      "$bin" --ignored --nocapture --test-threads=1 ;;
  fmt) dc $IMG cargo fmt --all -- --check ;;
  fmt-fix) dc $IMG cargo fmt --all ;;
  check) "$0" fmt && "$0" clippy && "$0" test ;;
  run)
    shift
    # File-type icons: show the desktop's own. Its MIME database and icon themes are mounted
    # read-only under /host and put first in XDG_DATA_DIRS; the theme name is read from the
    # host (GNOME gsettings, else KDE kdeglobals). Skipped quietly when something is missing.
    icon_args=()
    ddirs=""
    for d in /usr/share /usr/local/share "$HOME/.local/share"; do
      [ -d "$d/icons" ] || [ -d "$d/mime" ] || continue
      icon_args+=(-v "$d:/host$d:ro")
      ddirs="$ddirs/host$d:"
    done
    icon_args+=(-e XDG_DATA_DIRS="${ddirs}/usr/local/share:/usr/share")
    # Icon theme name of the host desktop, asked where that desktop keeps it.
    gs() { gsettings get "$1" icon-theme 2>/dev/null | tr -d "'" || true; }
    ini() { sed -n "/^\\[$2\\]/,/^\\[/s/^$3 *= *//p" "$1" 2>/dev/null | head -1 | tr -d '"' || true; }
    theme="${TURTLEGIT_ICON_THEME:-}"
    if [ -z "$theme" ]; then
      case ":${XDG_CURRENT_DESKTOP,,}:" in
        *:kde:*) theme="$(ini "$HOME/.config/kdeglobals" Icons Theme)" ;;
        *:xfce:*) theme="$(xfconf-query -c xsettings -p /Net/IconThemeName 2>/dev/null || true)" ;;
        *:x-cinnamon:*|*:cinnamon:*) theme="$(gs org.cinnamon.desktop.interface)" ;;
        *:mate:*) theme="$(gs org.mate.interface)" ;;
        *:lxqt:*) theme="$(ini "$HOME/.config/lxqt/lxqt.conf" General icon_theme)" ;;
      esac
    fi
    [ -n "$theme" ] || theme="$(gs org.gnome.desktop.interface)"
    [ -n "$theme" ] || theme="$(ini "$HOME/.config/gtk-3.0/settings.ini" Settings gtk-icon-theme-name)"
    [ -n "$theme" ] || theme="$(ini "$HOME/.config/kdeglobals" Icons Theme)"
    [ -n "$theme" ] && icon_args+=(-e TURTLEGIT_ICON_THEME="$theme")
    dc --network host --ipc=host -h "$(hostname)" -e DISPLAY="$DISPLAY" -e XAUTHORITY=/tmp/xauth \
      -v "${XAUTHORITY:-$HOME/.Xauthority}:/tmp/xauth:ro" -v /tmp/.X11-unix:/tmp/.X11-unix \
      "${icon_args[@]}" \
      --device /dev/dri $IMG cargo run -p turtlegit-ui "$@" ;;
  xvfb) shift
    # Xvfb is started by hand: `xvfb-run` can hang waiting for Xvfb's readiness signal.
    dc $IMG bash -c 'Xvfb :99 -screen 0 1400x900x24 -nolisten tcp >/dev/null 2>&1 & for i in $(seq 50); do [ -e /tmp/.X11-unix/X99 ] && break; sleep 0.1; done; export DISPLAY=:99; '"$*" ;;
  release)
    dc $IMG bash -c 'cargo build --release -p turtlegit-ui && ls -l target/release/turtlegit \
      && echo "--- ldd" && ldd target/release/turtlegit' ;;
  package) packaging/build-packages.sh ;;
  sh) dc -it $IMG bash ;;
  *) sed -n '2,18p' "$0"; exit 1 ;;
esac
