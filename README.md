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
- Current version: **1.2.0** (see the [changelog](#whats-new-in-120))
- Tested on: Debian13/KDE, Ubuntu26/GNOME, Fedora45/GNOME, Mint22/Cinnamon


### Author note

It's been a few years since I switched from Windows to Linux (thanks to Windows 11 enshittification), but there's tools that just made my life easier on Windows that never had a proper counterpart to feel at home.

Could I have built this for myself on my own? Sure, if I had a month or two of free time, I'd put it together in Python and take forever ironing out bugs. Could I have built this on my own in Rust over a single weekend? Not a chance.

Thanks go to Claude Sonnet 5.5 here.

## Features

**File manager**

- Two panes with tabs, sortable columns, hidden-file toggle, history, editable path bar; folders, sort
  order and window size are remembered.
- Marking (Space/Insert, patterns, invert, or hold the right mouse button and drag over items); every
  action works on the marked set, else on the item under the cursor. The right-click menu opens when the
  button is released.
- Copy, move, delete (trash by default), new folder/file, inline rename, with background progress and
  overwrite/skip/rename prompts.
- Drag and drop between the panes, from other applications into the panes, and out of the window to
  other applications (Dolphin, Nautilus, Nemo, the desktop).
- Built-in text/hex viewer, external editor launch, properties, administrator mode per tab (through
  polkit).
- Search files by name (wildcard/regex) and by text inside files, multi-rename with live preview and undo,
  directory compare with synchronisation, archives (see below).
- All shortcuts: [docs/SHORTCUTS.md](docs/SHORTCUTS.md).

**Git tools** (inside a repository the context menu has a TurtleGIT submenu; outside one it offers
*Clone here* and *Create repository here*)

- Status overlays in the panes.
- Clone, create repository, commit, revert, reset.
- Diff (working tree, index, revisions), log with filters and commit details, cherry-pick, branch/tag
  from a commit.
- Revision graph: a compact picture of branches, forks and merges, with filters, follow-a-branch, zoom
  and actions on the boxes.
- Switch/checkout, create branch/tag, manage branches, merge, stash.
- Fetch, pull, push with live progress; credential and SSH passphrase prompts through a GUI helper.
- Conflict resolution with a 3-way merge editor; abort/continue/skip for merge, rebase, cherry-pick,
  revert and am.
- Repository settings: identity, remotes, ignore files, hooks.

The [user guide](docs/USER_GUIDE.md) walks through every task.

## What's new in 1.2.0

- **Archives open like folders**: Enter on an archive file shows its content in the pane (read only, with a
  strip that leaves it again). F3 views a file inside; F5 or a drag to the other pane copies items out.
- **SFTP F3 / F4**: a remote file is downloaded to a private temporary copy; F3 views it, F4 edits it and
  uploads each save (asked once per edit session).
- **SFTP password in the keyring**: tick *Save password in the system keyring* for a saved connection. The
  password is kept by the desktop's keyring through `secret-tool` (package `libsecret-tools`, on Fedora
  `libsecret`), never in a file. Without it the box is greyed out and says why.
- **Pack progress**: one bar for the current file and one for the whole job, like Copy.

## What's new in 1.1.0

- **Revision graph** (Ctrl+Shift+Q in a repository): branches, forks and merges as a compact diagram;
  plain commits are collapsed, short merged branches folded into the merge; filters and presets,
  follow a branch, zoom 10-150 % with Fit, and box actions (switch, create branch/tag, cherry-pick,
  revert, reset, show in log, compare two).
- **Search files** (Alt+F7): name by wildcard or regular expression and text inside files; results appear
  while it runs; the right-click menu on a hit is the same as in a pane.
- **Multi-rename** (Ctrl+M): `[N]`, `[N3-5]` (characters 3 to 5), `[E]`, `[C]` counter, file date tokens,
  search/replace (plain or regex), case options, a live preview that flags conflicts, and undo.
- **Compare directories** (Shift+F2) with sync left to right, right to left, both ways or mirror (deletions go
  to the trash). Right-click an entry: *Sync this item only*, or *Compare contents side-by-side*.
- **Archives**: zip, 7z, tar, tar.gz and gz are read and written by small built-in libraries, with nothing
  else to install. Browse and extract the whole archive or ticked entries (Alt+F9), *Extract here* /
  *to other pane*, and *Pack...* (Alt+F5) with an editable full path and a compression level (store,
  fast, normal, best). RAR and tar.bz2 / tar.xz / tar.zst need 7-Zip, unrar or tar on the system;
  *Settings > Options > Archives* shows what was found. Names and links that would escape the target
  folder are refused.
- **SFTP**: a tab can show a folder on a server (`sftp://user@host/path` in the path bar, *Commands > SFTP
  Connect...*, saved connections, hosts from `~/.ssh/config`). The system OpenSSH client does the login (keys,
  agent, config, host-key question as a dialog). Copy and move between local and remote or between two servers
  with speed, pause and conflict handling; delete, rename, new folder, properties with permissions and owner.
  Passwords are never written to a file; they can optionally be kept in the system keyring.
- **Menus**: a new *Show* menu (hidden files, tabs, refresh); *Mark > Copy selected names (with path) to
  clipboard*; *Files > Compare files by content* for two marked files, in one pane or one in each.
  *Settings > Options* is one window with tabs for integrations (editor, terminal), file operations,
  appearance and archive tools.
- **Mouse**: the context menu opens when the right button is released; holding it and dragging over
  items marks them (or unmarks them when the drag starts on a marked item).
- Small things: the favourites button is a star character, multi-rename columns line up.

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
- Archives: no passwords, archives in the pane are read only, no creating RAR; 7z archives that use
  PPMd, BZip2 or AES need 7-Zip installed.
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

