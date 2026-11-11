# TurtleGIT

**Quick links:** [Features](#features) · [Installation](#installation) ·
[Building from source](#building-from-source) · [Known caveats](#known-caveats) ·
[Contributing](#contributing) · [Screenshots](#screenshots) ·
[Releases](https://github.com/missingtools-dev/turtlegit/releases) ·
[User guide](docs/USER_GUIDE.md) · [Shortcuts](docs/SHORTCUTS.md)

A Linux flavour of TortoiseGit: a dual-pane file manager (Total Commander / Double Commander style) with quick access to the most common git commands via right-click context menu, modelled on TortoiseGit integration in windows shell. Since such integration is not possible on Linux, we have built our own file manager to allow the same experience.

- Written in Rust with the [Slint](https://slint.dev) toolkit.
- Drives git through the `git` command line (never libgit2), so your git configuration, hooks and
  credential helpers apply.
- Licensed GPL-3.0-or-later, see [LICENSE](LICENSE).
- Current version: **1.0.0**
- Tested on: Debian13/KDE, Ubuntu26/GNOME, Fedora45/GNOME, Mint22/Cinnamon


### Author note

It's been a few years since I switched from Windows to Linux (thanks to Windows 11 enshittification), but there's tools that just made my life easier on Windows that never had a proper counterpart to feel at home.

Could I have built this for myself on my own? Sure, if I had a month or two of free time, I'd put it together in Python and take forever ironing out bugs. Could I have built this on my own in Rust over a single weekend? Not a chance.

Thanks go to Claude Sonnet 5.5 here.

## Features

**File manager**

- Two panes with tabs, sortable columns, hidden-file toggle, history, editable path bar; folders, sort
  order and window size are remembered.
- Marking (Space/Insert, patterns, invert); every action works on the marked set, else on the item under
  the cursor.
- Copy, move, delete (trash by default), new folder/file, inline rename, with background progress and
  overwrite/skip/rename prompts.
- Drag and drop between the panes, from other applications into the panes, and out of the window to
  other applications (Dolphin, Nautilus, Nemo, the desktop).
- Built-in text/hex viewer, external editor launch, properties, administrator mode per tab (through
  polkit).
- All shortcuts: [docs/SHORTCUTS.md](docs/SHORTCUTS.md).

**Git tools** (inside a repository the context menu has a TurtleGIT submenu; outside one it offers
*Clone here* and *Create repository here*)

- Status overlays in the panes.
- Clone, create repository, commit, revert, reset.
- Diff (working tree, index, revisions), log with filters and commit details, cherry-pick, branch/tag
  from a commit.
- Switch/checkout, create branch/tag, manage branches, merge, stash.
- Fetch, pull, push with live progress; credential and SSH passphrase prompts through a GUI helper.
- Conflict resolution with a 3-way merge editor; abort/continue/skip for merge, rebase, cherry-pick,
  revert and am.
- Repository settings: identity, remotes, ignore files, hooks.

The [user guide](docs/USER_GUIDE.md) walks through every task.

## Installation

Download the package for your system from the
[Releases page](https://github.com/missingtools-dev/turtlegit/releases) (x86_64 only).

| Distribution | Package | Install |
|---|---|---|
| Debian, Ubuntu, Linux Mint | `turtlegit_<version>_amd64.deb` | `sudo apt install ./turtlegit_<version>_amd64.deb` |
| Fedora | `turtlegit-<version>-1.x86_64.rpm` | `sudo dnf install ./turtlegit-<version>-1.x86_64.rpm` |
| Any other distribution | `turtlegit-<version>-linux-x86_64.tar.gz` | unpack, then `sudo ./install.sh` (or `PREFIX=~/.local ./install.sh` for a user install) |

The packages pull in the runtime libraries they need. With the tarball you need these installed
yourself: fontconfig, freetype, libxkbcommon (+ x11), libX11, libxcb, libXcursor, libXi, libXrender,
libwayland-client/egl and GL/EGL; per-distribution package names are in
[packaging/README.md](packaging/README.md). `git` is needed for the git features.

Start TurtleGIT from the application menu, or run `turtlegit`. `turtlegit --version` prints the
version. `uninstall.sh` (in the tarball, same `PREFIX`) removes a tarball install.

Tested on Ubuntu 26 (GNOME, Wayland), Linux Mint 22 (Cinnamon, X11), Debian 13 (KDE Plasma, Wayland)
and Fedora 45 (GNOME).

## Building from source

Nothing needs installing on your machine except **Docker**: the Rust toolchain and all development
libraries live in a container that the `dev.sh` script drives.

    ./dev.sh image      # build the dev image (once)
    ./dev.sh build      # debug build
    ./dev.sh run        # run the app on your X11 display
    ./dev.sh check      # rustfmt + clippy (-D warnings) + tests
    ./dev.sh release    # release build, prints binary size and library dependencies
    ./dev.sh package    # dist/: .tar.gz, .deb and .rpm

Notes:

- The container is limited to 10 GB RAM and 3 build jobs. If the compiler is killed for lack of memory,
  run with fewer jobs: `TG_JOBS=1 ./dev.sh build`. `TG_MEM` raises or lowers the memory cap.
- A cold release build takes about 5 minutes.
- Build output goes to `target/` and `.cargo-home/` in the repository.
- Tests that need a display run under a virtual X server: `./dev.sh xvfb '<command>'`.

Building without Docker: you need a stable Rust toolchain (edition 2021) plus the development headers
for fontconfig, freetype, X11/xcb, xkbcommon and Wayland, and the GL/EGL libraries (see
`docker/dev.Dockerfile` for the exact Debian package list). Then `cargo build --release -p turtlegit-ui`
produces `target/release/turtlegit`. Making the packages needs `dpkg-deb` and `rpmbuild`, which is why
`./dev.sh package` runs inside the container (see [packaging/README.md](packaging/README.md)).

Layout:

    crates/turtlegit-core/   git CLI wrapper, filesystem operations, parsing; no UI code
    crates/turtlegit-ui/     Slint UI, binary `turtlegit`; features/ holds one file per feature
    packaging/               .desktop file, icon, AppStream data, polkit policy, install and package scripts
    docker/                  the dev image

## Known caveats

**Wayland: the app runs through Xwayland.** The toolkit (Slint 1.18 / winit 0.30) receives no drop events
and has no drag source on native Wayland. The packaged launcher therefore starts the app as
`env -u WAYLAND_DISPLAY turtlegit`, which makes it use Xwayland. Consequences:

- Xwayland must be present (it is on the default GNOME, KDE Plasma and Cinnamon sessions). On an X11
  session nothing changes.
- When you start `turtlegit` from a terminal on a Wayland session it runs natively and drops from other
  applications do not arrive. Use the same prefix: `env -u WAYLAND_DISPLAY turtlegit`.
- Dialogs are positioned by the compositor on Wayland (window positions are ignored).
- Clipboard integration with files on Wayland needs the `wl-clipboard` package.

**Dragging files out of the window** works toward X11 and Xwayland applications. A target that is a native
Wayland application may not accept it; use Ctrl+C in TurtleGIT and paste in the other application instead.

**KDE Plasma (Wayland):** dropping onto the desktop works, but a drop released in under about half a
second after the pointer arrives can be missed (Dolphin as target behaves the same way). Keep the
pointer over the target a moment before releasing.

**GNOME:** the desktop only accepts drops where it shows files. A stock Fedora Workstation desktop has no
icons and accepts no drops from any application (not even from the Files app); Ubuntu's GNOME desktop,
KDE Plasma and Cinnamon do. Dropping into the Files app works.

**Other**

- Only x86_64 packages are built. There is no AppImage (the GL, EGL, Wayland and X11 libraries are
  loaded from the host at run time).
- Verified on the desktops listed under Installation; XFCE and other desktops are untested, and the
  Arch package names in `packaging/README.md` are best-effort.
- The log is a flat list (no commit graph).
- Copy, move and delete run one at a time; a second is refused, not queued.
- The administrator mode needs polkit (`pkexec`); it is installed with the packages as a recommendation.

## Contributing

Bug reports and pull requests are welcome. Please run `./dev.sh check` before sending a change; it must
pass. Core logic goes into `crates/turtlegit-core` with unit tests and the UI crate stays thin. The
file-based design notes for the administrator helper are in
[docs/dev/ADMIN_HELPER.md](docs/dev/ADMIN_HELPER.md).

## Screenshots

The main window in the light and the dark theme:

![TurtleGIT main window, light theme](screenshots/01-main-light.png)

![TurtleGIT main window, dark theme](screenshots/02-main-dark.png)

Creating a repository, with the git command and its output shown live:

![Create repository dialog](screenshots/03-create-repo.png)

Repository settings: identity, remotes, branches, ignore files, config and hooks:

![Repository settings dialog](screenshots/04-git-config.png)


## Plans for further releases

With luck and a bit of time I'll get back to add a few missing bits, but I wanted to release what works now as that's already solid enough for me.

Some featuers I'd look to add:

- git revision/branch diagrams
- direct archive (zip, gzip, 7z, rar) support inside the file manager
- directory compare/sync
- file/dir search
- multi-rename
- SFTP/SCP/FTP remote server access
