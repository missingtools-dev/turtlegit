# Packaging

Everything runs in the dev container (`./dev.sh image` once); nothing is installed on the host.

| Command | Result |
|---|---|
| `./dev.sh release` | `cargo build --release -p turtlegit-ui`, prints the binary size and `ldd` output |
| `./dev.sh package` | `dist/turtlegit-<ver>-linux-x86_64.tar.gz`, `dist/turtlegit_<ver>_amd64.deb` and `dist/turtlegit-<ver>-1.x86_64.rpm` (`dist/` is git-ignored) |

The release profile (workspace `Cargo.toml`: opt-level s, LTO, strip, panic=abort) gives a ~15 MB binary
(tarball ~7 MB, deb ~5.5 MB). A cold release build takes about 5 minutes.

## Files

- `turtlegit.desktop` - no start-directory argument exists, so the command is `turtlegit`, started as `env -u WAYLAND_DISPLAY turtlegit` (see below). `StartupWMClass=turtlegit`
  matches the app id set in `main.rs` with `slint::set_xdg_app_id("turtlegit")` (Wayland app-id / X11 class).
  The call must come after the first window is created (it needs an initialised platform).
- `turtlegit.svg` - the icon: a blue hexagonal turtle shell with a large git-branch graph (blue to match the app accent).
- `io.github.missingtools_dev.TurtleGit.metainfo.xml` - AppStream data. The id follows the GitHub project
  (`io.github.missingtools_dev.TurtleGit`, hyphens in the owner name replaced by underscores) and the file
  carries the homepage, bug tracker and source URLs of https://github.com/missingtools-dev/turtlegit.
  Re-run `appstreamcli validate` once the repository is public (it may complain about unreachable URLs before).
- `install.sh` / `uninstall.sh` - `PREFIX` (default `/usr/local`) and `DESTDIR` aware, use `install -D`.
- `build-packages.sh` - the script behind `./dev.sh package`. The .deb is assembled by hand with `dpkg-deb`;
  the .rpm is built with `rpmbuild` (package `rpm` in the dev image, run `./dev.sh image` once) from `turtlegit.spec`,
  which only packages the release binary and the files staged by `install.sh`. rpmbuild finds the linked
  libraries itself; the `dlopen`ed ones are listed as `Requires:` in the spec. `git`, `openssh-client` (SFTP tabs), `xdg-utils`, `glib2` and
  `polkit` are `Recommends:`, and `libsecret-tools` (.deb) / `libsecret` (.rpm) for saving SFTP passwords in the keyring.

`turtlegit --version` and `--help` are handled before any Slint initialisation (work without a display).

## Wayland sessions: the launcher starts the app through Xwayland

`turtlegit.desktop` runs `env -u WAYLAND_DISPLAY turtlegit`. Without the Wayland socket the toolkit falls
back to X11 (Xwayland) on a Wayland session, and drag and drop from other applications into the panes needs
that: the toolkit (Slint 1.18 / winit 0.30) receives no drop events on native Wayland. Verified on Ubuntu 26
GNOME and Debian 13 KDE (drops work; clipboard and the look of the window are unchanged). On an X11 session
the variable is not set, so the prefix does nothing. Starting `turtlegit` from a terminal runs natively on
Wayland (drops from other applications do not arrive there; use the same `env -u ...` prefix).

## Polkit policy (administrator mode, not yet used by the UI)

`io.github.missingtools_dev.TurtleGit.policy` is installed to `/usr/share/polkit-1/actions/` (the only place
polkit reads; `install.sh` rewrites its `exec.path` to `$PREFIX/bin/turtlegit`). The .deb contains it and
recommends `polkitd | policykit-1` and `pkexec | policykit-1`. Other distributions (names untested):

| Distro | Packages |
|---|---|
| Fedora / RPM | `polkit` (provides `pkexec`) |
| Arch | `polkit` |
| Debian 13 / Ubuntu 24.04+ | `polkitd`, `pkexec` (older: `policykit-1`) |

Details: `docs/dev/ADMIN_HELPER.md`. The real `pkexec` prompt has not been tested in the container.

## Runtime dependencies

`ldd` shows the binary links only: `libfontconfig.so.1`, `libfreetype.so.6` (plus their deps expat, zlib,
bz2, png, brotli), `libgcc_s`, `libm`, `libc`.
Slint's winit backend `dlopen`s the rest at start-up (found by scanning the binary): `libX11`, `libX11-xcb`,
`libxcb`, `libXcursor`, `libXi`, `libXrender`, `libxkbcommon`, `libxkbcommon-x11`, `libwayland-client`,
`libwayland-egl`, `libGL`, `libEGL`. `ldd` cannot see these, so the package must declare them.
At runtime the app also uses `git`, and `xdg-open` / `gio trash` where available.

| Distro | Packages |
|---|---|
| Debian/Ubuntu | `libfontconfig1 libfreetype6 libxkbcommon0 libxkbcommon-x11-0 libx11-6 libx11-xcb1 libxcb1 libxcursor1 libxi6 libxrender1 libwayland-client0 libwayland-egl1 libgl1 libegl1` (recommends `git xdg-utils libglib2.0-bin fonts-dejavu-core`) |
| Fedora | `fontconfig freetype libxkbcommon libxkbcommon-x11 libX11 libX11-xcb libxcb libXcursor libXi libXrender libwayland-client libwayland-egl mesa-libGL mesa-libEGL git xdg-utils glib2` |
| Arch | `fontconfig freetype2 libxkbcommon libxkbcommon-x11 libx11 libxcb libxcursor libxi libxrender wayland libglvnd git xdg-utils glib2` |

The Debian list and the Fedora package names (through the .rpm) were verified (below); the Arch names are best-effort.

## Verification done

The .deb was installed with `apt-get install --no-install-recommends ./turtlegit_*.deb` in a clean `debian:13`
container: dependencies resolved, `turtlegit --version` printed, `ldd` showed nothing missing, and the app
started under Xvfb and rendered both panes (screenshot inspected). Only Xvfb, ImageMagick and Mesa DRI were
added as test tooling.

The .rpm was installed with `dnf install ./turtlegit-*.rpm` in the `fedora:latest` container (Fedora 45): all
dependencies resolved, `turtlegit --version` printed, `ldd` showed nothing missing, and git, glib2, polkit and
xdg-utils were pulled in as recommended packages. The tarball also ran on a Fedora 45 live USB (GNOME, Wayland),
with administrator mode and drag to the Files app working.

## Not done: AppImage

Skipped. The GL/EGL/Wayland/X11 libraries are `dlopen`ed and tied to the user's GPU driver, so bundling them
is fragile, and a headless container cannot meaningfully test it. The tarball and .deb cover the targets for now.
