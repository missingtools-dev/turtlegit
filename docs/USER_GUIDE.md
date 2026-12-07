# TurtleGIT user guide

This guide is organised by task. Key names are given only where they are fundamental (the F-keys and
Tab); the full list of shortcuts is in [SHORTCUTS.md](SHORTCUTS.md). Every action is also reachable
through the right-click context menu or the F-key bar.

Where TurtleGIT behaves differently from TortoiseGit this is said in a "Differs from TortoiseGit" note.

## 1. The two panes

The window shows two panes. One is active (its cursor is highlighted); Tab switches. Actions that need
a destination (copy, move, clone, ...) use the **other** pane's folder as the target.

- **Navigate**: arrow keys, PageUp/PageDown, Home/End. Enter opens a folder (or the file with the default
  application), Backspace goes to the parent. The path bar can be edited to jump anywhere. Back and
  forward step through the pane's history (200 entries).
- **Sort** by clicking a column header (name, extension, size, modified); a second click reverses.
  "Show hidden files" (Ctrl+H, Show menu, Settings) is one global setting for every pane, tab and administrator tab; the Show menu entry names the action a click performs ("Show hidden files" / "Don't show hidden files"). Sort order, hidden-file state, both folders and the window
  size are saved to `~/.config/turtlegit/settings.toml` when you quit and restored at the next start.
- **Swap panes** exchanges the two folders; "open this folder in the other pane" (Ctrl+O) mirrors the active one.
  **Ctrl+Right** in the left pane (**Ctrl+Left** in the right pane) shows the folder under the cursor in the
  other pane, or the active pane's own folder when the cursor is on a file; with several tabs open it
  changes the active tab of the other pane.
- **Auto refresh**: each pane polls its folder (a `stat` every 2 seconds), so changes made by
  other programs show up without pressing refresh.

**Tabs.** Each pane can hold several tabs (as in Total Commander). A tab has its own folder, history,
sort order, hidden-file state, cursor and marks. The tab row appears in both panes as soon as
either pane has two tabs (the pane with a single tab shows that tab and the **+** button), so the path
fields and file lists of both panes stay level; with one tab in each pane there is no tab row. A tab shows the folder name (long names are
shortened in the middle); hover it to see the full path.

| Action | Keys / mouse |
|--------|--------------|
| New tab (copy of the current one) | Ctrl+T or Ctrl+Up, or the **+** button |
| Open a location in a new tab | Ctrl+click or middle click on a location button (`/`, `~`, drives) |
| Open a folder in a new tab | middle click on the folder row, or Ctrl+Enter on it |
| Switch tab | click it; Ctrl+Tab / Ctrl+Shift+Tab (next / previous, wraps); Ctrl+1 .. Ctrl+8; Ctrl+9 = last tab |
| Reorder tabs | drag a tab left or right inside its pane (a marker shows where it lands; a click without moving just activates); Ctrl+Shift+PageUp / Ctrl+Shift+PageDown move the active tab left / right |
| Close tab | Ctrl+W, the **x** on the tab, or middle click on the tab; the last tab of a pane stays |

Everything that uses "the folder of the pane" (git actions, the command line, copy/move target = the
other pane's active tab, the branch badge and free space) follows the active tab. All open tabs and
the active one of each pane are saved at quit and restored at the next start; tabs whose folder no
longer exists are dropped. The Show menu also lists New/Close/Next/Previous tab and Move tab left/right. The order of the tabs is saved too.

**File icons.** Files show the icon your desktop uses for their type (TXT, MD, SH, PY, JPG, PDF, ...).
The type comes from the shared MIME database (`/usr/share/mime`), the icon from the current icon
theme (asked where your desktop keeps it: KDE `kdeglobals`, XFCE `xfconf`, Cinnamon/MATE/GNOME
`gsettings`, LXQt `lxqt.conf`, then GTK settings files; override with the `TURTLEGIT_ICON_THEME`
environment variable). Executables without a known type get the executable
icon, unknown files the generic file icon; if no theme is installed the plain built-in marks are
used. Folders keep TurtleGIT's own icon. With `./dev.sh run` the host's icon themes and MIME database
are mounted into the container so the icons match your desktop.

## 2. Marking files

Every action works on the **marked** files; if nothing is marked it works on the item under the cursor.

- Space (or Insert) marks or unmarks the item under the cursor. **Space on a folder** also measures it: the
  Size column shows `?` while the total is being counted, then the size (counted like Dolphin; as root in an
  administrator tab). The size disappears when the folder is unmarked. Insert, Ctrl+click, Ctrl+A,
  group select and invert do not measure.
- Select by pattern / deselect by pattern open a small prompt that takes shell-style patterns such as
  `*.rs`. There is also invert selection and select all / deselect all.
- Shift with the movement keys extends a range.
- **Right button:** press and release on an item opens its context menu (on release, not on press). Press and
  **drag over other items** marks every item passed, like Space on each, and opens no menu. Starting on an unmarked
  item only adds marks (already marked items stay marked); starting on a marked item **unmarks** the items passed
  and never marks new ones. With items marked, a
  right click on a marked item opens the menu for all marked items.

## 3. Copy, move, delete, rename, create

- **Ctrl+C / Ctrl+X / Ctrl+V** copy, cut and paste inside the file manager (also "Copy to clipboard", "Cut to clipboard" in
  the context menu and "Paste" in the folder background menu). Ctrl+C remembers the marked items (or the one under the
  cursor); Ctrl+V copies them (after Ctrl+X it moves them, once) into the folder of the active pane without a dialog and shows the usual
  status window. Pasting items you copied in TurtleGIT into the folder they came from makes duplicates named
  `Copy (1) - name`, `Copy (2) - name`, ... (one number up for every Ctrl+V). Items copied in another application and pasted onto an existing name
  open the "File already exists" window (Rename... / Overwrite / Skip / Cancel). The clipboard is the desktop's
  file clipboard: you can copy in TurtleGIT and paste in Dolphin, Nautilus, Nemo or Thunar and the other
  way round (a "cut" in another file manager is pasted as a move). Limits: on
  X11 the copied files are only available while TurtleGIT runs; on Wayland sharing needs the
  `wl-clipboard` package (`wl-copy`, `wl-paste`), otherwise Ctrl+C / Ctrl+V still work inside TurtleGIT but
  not with other applications.
- **Copy (F5)** and **Move (F6)** go to the other pane's folder; a dialog lets you change the destination.
  They run on a worker thread, so the panes stay usable. Small copies finish without any window; when an
  operation takes longer than about half a second a **status window** opens:
  - the title line shows the operation, the current speed and the time left (`Copy: 74.1 MiB/s, 5 s left`;
    `Move:` for a move), then `From:` and `To:` with the paths of the file being copied (long paths are
    shortened in the middle);
  - one file: one bar with its percentage; several files or folders: two bars, the current file on top
    and the whole operation below;
  - below the bars the number of files done (`0 / 2`) and the bytes done (`221.5 MiB / 1.1 GiB`).
  - **Pause** stops the copy at the next 1 MiB chunk (the half-written file stays open) and becomes
    **Resume**; **Cancel** (also while paused, or Esc, no confirmation) stops and removes the partial target
    file; **Background** closes the window and lets the operation continue. Tab reaches Pause, Cancel and
    Background; Enter or Space presses the focused button, Space toggles Pause when no button is focused.
  - Hovering the "From:" / "To:" lines shows the complete path when it is shortened.
  - In the background the status bar shows `Copy 41% (221 MiB / 540 MiB)`. Click that text (or the progress bar, or press Ctrl+Shift+W) to bring the
    window back. The result (and any failed items) is shown when the operation ends.
  - Only one copy / move / delete runs at a time: starting another one while it runs is refused with a
    message in the status bar (and the running operation's window is brought back).
  - **Keep owner and permissions** (check box, Tab stop after the destination field): ticked, every copied
    file, folder and symlink gets the permission bits of its source (including setuid / setgid / sticky) and,
    when TurtleGIT runs as administrator (root), the source's owner and group; an ordinary user cannot give
    files away, so the owner is simply not changed (no error). Unticked, the new items get the source's
    permissions minus your umask, without special bits. The box starts from the default in Settings >
    Options > File operations ("Keep owner and permissions when copying or moving (default)", saved at once); a change in
    the dialog applies to that one operation. Ctrl+V uses the default. Folders get their attributes after
    their contents are copied; a folder that already exists at the target keeps its own.
  - A move inside one filesystem is a rename and instant (owner and permissions stay; the option is ignored). Across filesystems it copies first and deletes
    each source item only after its copy finished and was checked (same entries and sizes); cancelling
    leaves the sources untouched.
- When a target already exists you are asked in the "File already exists" window: **Rename...** (type a
  new name for the item being copied; the name must be free), **Overwrite**, **Skip** or **Cancel**, plus
  "Overwrite all", "Skip all" and "Overwrite older" for the rest of the operation. The window shows both
  files with size and date. Copying an item into the folder it is already in (F5 with the same
  destination) asks too, with Overwrite disabled and a free name such as `a (copy).txt` suggested.
- In every dialog the arrow keys (Left/Right or Up/Down) move between the buttons, Enter presses the
  focused one; the default button is focused when the window opens.
- **Rename (F2)** to a name that exists opens the same window with **Rename...**, **Overwrite** and
  **Cancel** (Skip does not apply to a single item); Esc or Cancel leaves both items as they are.
- **Delete (F8)** moves to the trash (`gio trash`). If the trash cannot take an item (for example on a
  filesystem without a trash folder) you are offered permanent deletion. The permanent variant is a
  separate action and always asks for confirmation.
- **Rename (F2)** edits the name in place in the table; it refuses to replace an existing item.
- **New folder (F7)** and **New file** ask for a name.
- **Properties** opens the built-in dialog by default. Settings > Options > File operations can switch to the
  desktop's own properties window (Dolphin, Nautilus...); the built-in dialog then opens only if that
  fails. The built-in dialog shows name, type, size (folders are measured in the background), times,
  owner/group and a permission grid with an octal field. Times in the built-in dialog are shown in
  UTC, not local time. With several items it shows a summary only.

### Drag and drop

- **Between the panes:** drag a file or folder to the other pane. This opens the same dialog as F5
  (Copy); hold **Shift** at the drop for Move (F6). The target is the folder shown in the pane you
  drop on. Dragging a marked row takes the whole marked group (the dialog says "N items" and the
  marks are cleared when the transfer starts); dragging an unmarked row takes only that row and
  leaves the marks alone. Dropping on the pane the drag started in does nothing. It works the same
  with administrator tabs as F5/F6 do.
- **From other applications** (desktop, Dolphin, Nautilus...) into either pane: works on X11 (and
  for Xwayland); it opens the Copy dialog, or Move with Shift held. The target is the pane under the
  pointer. Not available while an administrator tab is shown.
- **Out to other applications** (Dolphin, Nautilus, Nemo, the desktop, anything that accepts dropped
  files): drag a file, or a marked group, out of the window. The files are offered as a standard
  file drop (XDND). The pointer shows copy, move or "not allowed" according to what the application
  under it says. Drop for **Copy**; hold **Shift** for **Move**. TurtleGIT only offers the files:
  the receiving application copies or moves them itself, and TurtleGIT never deletes anything after
  a drop (both panes refresh afterwards). **Esc** cancels. If you move the pointer back into the
  window and release, it drops on the pane under it as an in-window drag does. Dragging out of an
  administrator tab is refused (the files belong to root and the receiving application runs as you).
- **Limits:** dragging out works on X11 and in Xwayland sessions (applications that run through
  Xwayland). A native Wayland application as target (some Dolphin / Nautilus setups) cannot receive
  it because the toolkit has no Wayland drag source; there, use Ctrl+C in TurtleGIT and paste in the
  other application (the clipboard is shared). Drops from other applications into TurtleGIT do not
  arrive in a native Wayland session either. The application menu entry (the packaged launcher) therefore
  starts TurtleGIT as `env -u WAYLAND_DISPLAY turtlegit`, i.e. through Xwayland, where drops from other
  applications work (verified on Ubuntu GNOME and Debian KDE); from a terminal use the same prefix (without it the log shows a warning at start-up).
  The desktop only accepts drops where it shows files: a stock Fedora GNOME desktop has no icons and
  accepts no drops from any application (the Files app cannot drop there either); Ubuntu GNOME, KDE
  Plasma and Cinnamon desktops do.

## 3a. Search, multi-rename, compare directories, archives

**Search files (Alt+F7, Files menu).** Looks in a folder and its subfolders for names and, optionally, for
text inside the files. The name is a shell pattern (`*.rs`, `report?.txt`; a name without wildcards means
"contains") or, with *Regular expression*, a regex; *Contains* searches file contents (binary files are
skipped). Options: case sensitive, hidden files and folders, subfolders. Hits appear while the search runs; right-click a hit for the same context menu as in a pane (open, copy, delete, properties, pack...);
*Stop* (or Esc) ends it. Enter or a double click closes the window and shows the file in the pane you came from.

**Multi-rename (Ctrl+M).** Renames the marked files (or the one under the cursor) with a live preview.
Masks: `[N]` name, `[E]` extension, `[Nx-y]` characters x to y, `[C]` counter (start, step, digits), `[Y] [M] [D]
[h] [m] [s]` the file's date, `[YMD]`, `[hms]`. Search/replace (plain or regex), and a case option (keep, UPPER,
lower, Each Word Capitalised, Sentence). Rows that would clash (same new name twice, or an existing file) are marked and block the
rename. The rename is all-or-nothing (rolled back if one step fails). *Files > Undo last multi-rename* restores
the old names.

**Compare directories (Shift+F2).** Compares the folders of the two panes, including subfolders: only on the
left, only on the right, different (size, or modification time; *Compare file contents* also reads the files).
Right-click an entry: **Sync this item only** (copies it toward the side that lacks it, or the newer version over the older; asks first) and, for a file on both sides, **Compare contents side-by-side**. *Synchronize...* offers left to right, right to left, both ways (the newer file wins; equal time with different
content is left alone) and mirror (the right becomes like the left, extra files there go to the trash). The
list of actions is shown before anything is copied; symlinks are compared as links.

**Archives.** Zip, 7z, tar, tar.gz/tgz and single .gz files are handled by the program itself; no other
software is needed. RAR (read only) and tar.bz2 / tar.xz / tar.zst need a program on the computer
(*7-Zip* or *unrar*, *tar*); *Settings > Options > Archives* shows what was found and lets you set paths.
- **Alt+F9** (or *Browse archive...* in the context menu) opens the archive in a window: the contents with
  tick boxes (Space), a filter, the target folder (default: a folder named after the archive, in the pane's
  folder) and *Extract*. Nothing ticked extracts everything; ticking a folder takes what is in it.
- **Extract here** / **Extract to other pane** (context menu and Files menu) unpack the whole archive into a
  folder named after it, in the background.
- **Alt+F5 / Pack...** packs the marked items into zip, 7z, tar.gz or tar (and gzip for one single file). The
  *Archive* field holds the full path of the file to create (default: the item's name in the other pane's folder;
  change folder and name freely, the extension follows the chosen format). *Compression*: Store (no
  compression), Fast, Normal (default), Best; plain tar has no levels. An existing archive is never overwritten.
- Safety: names that would leave the target folder (`..`, absolute paths), links that point outside it and
  writing through symlinked folders are refused and counted as skipped; setuid/setgid bits are dropped; existing
  files are kept unless *Overwrite existing files* is ticked.
- **Enter on an archive** (zip, 7z, rar, tar, tar.gz, ...; not jar, apk, epub, cbz, which keep opening with
  their own program) shows its content in the pane like a folder, **read only**. A blue strip above the list
  names the archive; click it, press `..` or Backspace at the top, or type another folder in the path bar to
  leave. Inside: move through the folders, mark, sort, **F3** views a file (extracted to a private temporary
  copy), and **F5** (or dragging to the other pane) copies the marked items, else the item under the cursor,
  into the other pane's folder; existing names are only replaced after a question. Everything that would change
  the archive or look at files on disk (move, delete, rename, new folder or file, paste, edit, properties,
  search, multi-rename, checksums, pack) says that the archive is read only. Reading a big compressed
  archive (tar.gz, solid 7z) takes a moment because it has to be read through once. To change an
  archive, use a program made for it.
- Not (yet) supported: passwords / encrypted archives, changing an archive in place,
  creating RAR, single bz2/xz/zst files; 7z archives that use PPMd, BZip2 or AES need 7-Zip installed.

## 3b. SFTP: tabs on remote servers

A tab can show a folder on a server you can reach with SSH. The program uses the **OpenSSH client**
(`ssh`, installed on practically every Linux system) for the connection, so your keys, the ssh agent,
`~/.ssh/config` (host aliases, jump hosts, ports, identity files) and the usual `known_hosts` rules all apply.
Nothing is stored except the names you save yourself; **passwords are never written to a file**. The only
place a password can be kept is the system keyring, and only when you tick the box described below.

**Connecting.** Any of these opens a *new tab* named `user@host` in the active pane:
- type `sftp://user@host/folder` (or `sftp://host`, `sftp://user@host:2222/var/log`) in the path bar (Ctrl+L);
- *Commands > SFTP Connect...* or the star button's menu: the dialog lists your saved connections and the
  hosts found in `~/.ssh/config`; fill in server, user, port and start folder, *Connect* (double click a row to
  connect at once), *Save* keeps it under a name;
- the star menu also lists the saved connections and ssh config hosts directly (`sftp: name`).

If the server needs a password, a key passphrase or the first-time host-key confirmation, a small dialog of
this program asks (OpenSSH decides when; the answer is passed on to it and not kept).

**Saving a password.** For a saved connection (one with a name under *Save as*), tick *Save password in the
system keyring*. The next time you connect, the password dialog appears once and what you type is stored in
your desktop's keyring (GNOME Keyring, KWallet, ... through `secret-tool`, package `libsecret-tools`); from then
on the connection logs in without asking. Only the *password* question is answered from the keyring, never key
passphrases or the host-key question. If the server rejects the saved password (it was changed), the entry is
dropped and the dialog asks again, once. Removing the saved connection or saving it with the box unticked
deletes the keyring entry. Without `secret-tool` or a running keyring the box is greyed out and says why;
there is no weaker fallback. Passwords never appear in `settings.toml`.
*Forget password* in the dialog (select the saved connection) deletes the entry at once and ends a lingering
shared ssh connection, so the next connect asks again and, with the box ticked, saves the new password.
Changing user, host or port of a saved connection also deletes the entry stored under the old values.

**Working in a remote tab.** A green strip above the file list says `SFTP user@host - click to disconnect`;
clicking it ends the connection and closes the tab; the pane returns to the tab it was opened from (a server tab that is the only tab of its pane becomes a normal local tab instead). The tab behaves like any other: Enter / Backspace,
history, sorting, marking, the path bar (absolute paths on the server). Files can be
- copied or moved with F5 / F6 between the remote tab and a local tab, or between two servers (the data passes
  through this computer), by the dialog or by dragging between the panes;
- deleted (F8: there is no trash on a server, so it is always permanent and the dialog says so), renamed (F2),
  created (F7 new folder, Shift+F4 new file);
- inspected and changed with *Properties* (Alt+Enter): size, times, link target, **permissions and, if you are
  allowed to, owner and group** (the owner and group lists come from the server's `/etc/passwd` and
  `/etc/group`; permissions of a symbolic link cannot be changed).

Transfers use the same progress window as local copies, with the **speed** (B/s, KiB/s, MiB/s...) and time
left, pause / resume / cancel and the "already exists" window (overwrite, skip, rename, keep both, apply to all).
Data is written to a hidden `.name.tg-part` file on the destination and renamed when complete, so a cancelled or
failed transfer never leaves a half file; modification times and permissions are kept; symbolic links are copied
as links. A transfer that is interrupted starts again from the beginning (no resume).

**Lost connection.** If the connection drops (network, server restarted, idle timeout) the strip turns orange:
`Connection lost - click to reconnect`; Refresh (F9 menu / Ctrl+R) or a click on the strip logs in again and
shows the same folder. Running transfers stop with an error.

**F3 and F4 in a remote tab.** F3 downloads the file into a private temporary folder (the status bar shows
how far it is) and opens the built-in viewer on that copy. F4 downloads it and starts your editor
(Settings > Options > Integrations) on the copy. The first time the copy is saved, a question asks whether to
upload the changes; after a yes, every later save of that edit session is uploaded without asking. The
upload goes into the same file on the server, so owner and permissions stay. If somebody changed the
file on the server after you opened it, you are asked before it is overwritten; on a no the edited copy is
kept and its folder is named in the status bar. An editor that hands the file to an already running
instance and exits at once (for example `code` without `--wait`) is fine: the copy is watched for 30 more
minutes. The temporary copies are deleted afterwards.

**Not available in a remote tab:** git, opening a file with another program, the clipboard (Ctrl+C / Ctrl+V), search, archives, multi-rename,
checksums and directory comparison. Remote tabs are not restored when the program starts again.

## 4. Viewer and editor

- **View (F3)** opens a built-in read-only viewer. Text and hex mode are both available (hex also
  opens automatically for binary files). It reads only the visible part of the file, so multi-gigabyte
  files open instantly. Search, go to line (offset in hex mode) and line numbers are available. Lines
  longer than the window scroll horizontally (Left/Right, Shift+wheel, bottom scrollbar), or press
  **W** / click **Wrap** to wrap them (the choice is remembered). Select text with the mouse
  (Shift+click extends, Ctrl+A selects all) and copy it with **Ctrl+C**. Lines over 4000
  characters are cut for display.
- **Edit (F4)** opens the file in a *text editor*, the same one for every file type: the editor set
  under Settings > Options > Integrations, else `$VISUAL`, `$EDITOR`, else the desktop's default text editor
  (the application of `text/plain`), else an installed one (gnome-text-editor, kate, gedit, xed,
  mousepad, nano...). Terminal-only editors are started in a terminal if one can be found; otherwise
  the status bar tells you what is missing. F4 never uses the application of the file's own type: a
  video does not open in a video player.
  **Large files:** when the file is bigger than the limit in Settings > Options > File operations (default 20 MB,
  0 = never ask), F4 first asks "Edit a large file?" and says when the file looks like binary data.
- **Enter** and **Open with default application** (Ctrl+Shift+O) hand the file to the desktop
  (`xdg-open`), which runs whatever is associated with its type (works for folders too).

### Menu bar, quick locations and the command line

- The **menu bar** has six menus (F9 opens Commands):
  - *Files*: properties, multi-rename, pack / browse / extract archives, **Compare files by content**
    (mark exactly two files, in one pane or one in each; opens the side-by-side compare window, otherwise the
    status bar says to mark two files), checksums (SHA-256, SHA-1, MD5, CRC-32), exit.
  - *Mark*: select / unselect group, all, invert, and **Copy selected names to clipboard** and **Copy selected
    names with path to clipboard** (marked items, else the item under the cursor; one per line).
  - *Commands*: search, compare / sync directories, go to path, parent folder, swap and mirror panes, open
    terminal (the command line), administrator mode for this tab, SFTP connect.
  - *Show*: show / don't show hidden files, the tab commands (new, close, next, previous, move left / right)
    and refresh.
  - *Git*: the git commands for the current folder.
  - *Settings*: **Options** (one window with the tabs Integrations: editor and terminal; File operations: copy
    and move, large files, properties; Appearance: theme, hidden files; Archives: tool paths), Manage
    favourites and Toggle Theme.
- The buttons above each pane jump to `/`, your home folder and mounted drives (USB sticks etc.).
- **Favorite directories.** The star button at the right end of that row opens a menu with *Add current dir*,
  *Manage favorites* and, below a separator, your favorites (the nickname if you gave one, otherwise the
  path; very long paths are shortened in the middle). Clicking a favorite shows it in that pane's active tab.
  *Add current dir* adds the folder shown in that pane (the status bar says so when it is already listed).
  *Manage favorites* (also in the Settings menu) opens a window to add (path, optional nickname; the path
  starts as the active pane's folder, `~` is allowed), edit, remove and reorder favorites. Changes apply to
  both panes at once and are saved immediately. A favorite whose folder is gone stays in the list; choosing
  it shows the usual error in the status bar.
- The **command line** under the panes shows the active folder. Just start typing in a pane (or press
  Ctrl+;) and the characters go there; Enter runs it, Esc returns to the file list.
  `cd <folder>` (or a bare `cd`) changes the active pane. Any other command runs in a terminal window
  started in that folder; the status bar shows "Running: ..." and then "Finished running (code): ...".
  With "Keep the terminal open" (the default, see Options > Integrations) the window waits for Enter at the end.
  `+`, `-`, `*` and Space keep their file-marking meaning in the panes.

## Administrator mode (per tab)

A pane tab can be switched to **administrator mode**. In that tab everything runs as root through a
small helper process, so protected locations (`/etc`, `/root`, other users' files, system folders) can be
listed, changed, viewed and edited. Other tabs and the other pane stay normal. TurtleGIT itself is never
run as root: the helper is a second copy of the program started through polkit (`pkexec`), and the
password dialog is your desktop's own; TurtleGIT never sees the password.

**Entering the mode** (three ways):

- **Ctrl+Shift+U**, or Commands menu > "Administrator mode for this tab", or right click on the empty area
  of a pane > "Open this tab as administrator". The same entry leaves the mode again.
- Opening a folder that you may not read ("Permission denied") shows the usual message and a card
  "Open this tab as administrator?". Enter = yes, Esc = no. After yes the tab switches and opens that folder.
- Copy, move, delete, rename or create that fails for lack of permission offers **Retry as administrator**
  (in the result window of copy / move / delete, as a card for rename and new folder / file). The tab of the
  pane where the operation started switches to administrator mode and the operation runs again.

While the password dialog is open the pane shows "Waiting for authorisation..." (click the strip or press Esc
to stop waiting). Cancelling the dialog gives "Authorisation cancelled" and the tab stays normal. If polkit or
`pkexec` is not installed, the entries are not offered and the status bar says "Administrator mode needs
polkit/pkexec" once.

**How you see it.** An administrator tab has a red strip above its file table ("ADMINISTRATOR - actions in
this tab run as root ..."), a red border around the path bar and a red `#` badge on its tab label (the strip
is always shown, also when the tab row is hidden). Click the strip or press Ctrl+Shift+U to leave the mode:
the session closes and the folder is listed as you again (an unreadable folder shows the normal error and an
empty list). The mode is never saved: after a restart the tab opens as a normal tab at the same folder.

**What runs as root in that tab:** listing and walking folders (also back / forward / parent and the
favourites menu), copy and move (when either pane is an administrator tab), delete, rename, new folder / file,
Properties (permissions and owner / group, with the machine's users and groups, optionally recursive), the
free-space text, F3 and F4. Details:

- **Copy / move** use the usual status window (progress, pause, cancel) and the same "File already exists"
  window. The check box "Keep owner and permissions" applies: ticked (the default), copies keep the owner,
  group and permission bits of the originals; unticked, new items belong to you with the usual permissions.
- **Delete** is always permanent (no trash); its window says "Delete permanently as administrator". The helper
  refuses `/`, mount points inside the tree and its own program file.
- **New folder / file** belong to you when the folder you create them in belongs to you, otherwise to root.
- **Properties** measures folders as root too (the helper walks the tree, so the total appears at the end, without running totals).
- **View (F3)** reads the file through the helper into a private temporary copy (owner-only folder under
  `$XDG_RUNTIME_DIR`, at most the first 256 MiB) which is removed when the viewer closes.
- **Edit (F4)** works on such a copy too: the editor you configured opens it, and every time you save in the
  editor the copy is written back as root; owner and permissions of the original are kept and the write is
  refused (your copy is kept and its folder shown in the status bar) when somebody else changed the file
  meanwhile. When the editor ends, the last state is saved once more. Editors that hand the file to an
  already running instance and return at once (for example `code` without `--wait`, `xdg-open`) look like
  "ended" immediately; for those the copy is watched for 30 minutes and saved on every change. Use an editor
  that waits (`code -w`, `gedit`, `kate`, terminal editors) for the cleanest behaviour.

**Not available in an administrator tab:** git (no status overlays, no branch badge, no git menu entries or
shortcuts: the helper does not run git), "Open with default application", checksums, compare. Enter on a file
opens it in the viewer.

**Session lifetime.** One helper per administrator tab, closed when the tab closes, when you leave the mode and
when the program exits. The helper ends by itself after 5 minutes without a request; the strip then turns
amber ("Administrator session ended - click to renew") and the next click on it, a refresh (Ctrl+R) or the next
navigation starts a new one (polkit may ask for the password again; it usually remembers it for a few
minutes). Ctrl+T, Ctrl+Enter and middle click open **normal** tabs, also from an administrator tab; moving a
tab keeps its mode.

**Security.** The helper can only do the fixed set of file operations listed above; it never runs a program
or a shell, and it only accepts requests from the process that started it. It still has root's power: deleting
or changing the wrong thing in an administrator tab can break the system, so look at the red strip before you
act. Install through the `.deb` (or `install.sh`) so that the polkit policy that allows exactly
`/usr/bin/turtlegit --admin-helper` is in place; a copy run from somewhere else cannot start the helper.

## 5. Git status overlays

Inside a repository the file names are coloured and small marks show the state of each entry:
modified, added, untracked, ignored, conflicted. Folders show the strongest state of their contents.
The status is computed in the background and cached, so listing a large repository does not block.
Overlays can be toggled off ("Toggle git status overlays"); the choice is saved in the settings.

## 6. The git context menu

Right-click in a pane.

- Outside a repository (on empty space, or with the cursor on a folder and nothing marked): **Git Clone here...** and **Git Create repository here...**. With the cursor on a folder they act on that folder, as if you had entered it.
- Inside a repository: **Git Pull...**, **Git Push...**, **Git Commit -> "<current branch>"** and
  **Git Switch/Checkout...** on the first level, then a **TurtleGIT** submenu with all commands: Commit, Log, Pull, Push, Fetch, Switch/Checkout,
  Merge, Create branch, Repository settings, and (on a selection) Diff and Revert. The conflict and
  stash actions are available through their shortcuts and, while an operation is in progress, the
  conflict list.

The menu never spawns git itself; it looks for a `.git` entry going up from the folder (so a *bare*
repository is not recognised by the menu).

Every git command that changes something runs in the **progress window**: live output, a progress bar
for network commands, Cancel (which kills the git process), Copy log, and "Close automatically when
done". When a command fails the output stays visible so you can read git's message.

Differs from TortoiseGit: there is no shell integration in other file managers; the menu exists only
inside TurtleGIT. Dialog layouts follow TortoiseGit loosely rather than pixel for pixel.

## 7. Clone and init

**Clone**: enter the URL (it is pre-filled from the clipboard when that holds something that looks like a
git URL). The destination defaults to the other pane's folder, the folder name is derived from the URL.
Options: branch, depth, remote name, recurse submodules, bare, no checkout. On success you can open
the new repository in the active pane.

**Create repository here**: choose the folder, bare or not, the initial branch name (default is your
`init.defaultBranch`, else `main`), and optionally an initial commit with a generated `.gitignore` and
`README.md`.

## 8. Commit

Open **Commit** inside a repository. The checklist lists all changed files; if you opened it on a
selection only the selected files start checked. Write the message (a hint warns about an empty or
very long subject), then Commit. Options: amend, sign-off, author name/email/date override. Untracked files can be shown and are added when you tick them (unchecked by default). TurtleGIT stages exactly the checked set (it resets, removes from the
index or adds as needed), so the files you leave unchecked are **not** in the commit even if they were
staged before.

An unsent message is kept for the session if you cancel or the commit fails. If no user name or email is
configured, the dialog says so and points to Repository settings. During a merge the merge message is
pre-filled.

Differs from TortoiseGit: the checklist is the single source of truth for what is staged; there is no
separate "stage" step.

## 9. Diff and compare

**Diff** shows the changed files on the left and a side-by-side (or unified) view on the right. Modes:
working tree vs HEAD or index, index vs HEAD, HEAD vs a revision, revision vs revision (the revision
fields are ref pickers that accept branches, tags and any typed revision). Use next/previous change,
context folding and the ignore-whitespace toggle. In the two revision modes a second row has
**Find old commit...** / **Find new commit...** buttons that open the commit search (section 11); the
chosen full id fills the field. Files larger than 4 MB are not diffed.

**Compare files** (no git needed) compares two files, taking the other pane's file of the same name or
the two marked files.

Differs from TortoiseGit: the built-in diff viewer is read-only; edit in your editor and refresh.

## 10. Log

The log window has a filter bar (message or hash, author, dates, branch, all branches, first parent only,
show/hide merges, limit to a path), a commit list loaded 400 at a time as you scroll, the commit detail with
clickable parents, and the changed files with line counts. The log itself is a
flat list; the branch picture is the revision graph window (below). Next to the branch field **Find...** opens the commit search; the picked commit (full id)
becomes the revision the log starts from.

Commit actions (a row of buttons under the detail, not a context menu): copy hash, create branch or tag
at the commit, switch to it, revert it, cherry-pick it, reset the branch to it, compare revisions.
Anything that changes the repository runs in the progress window.

### Revision graph

**Revision graph** (git menu, **Ctrl+Shift+Q**) draws how branches began, forked and merged, as boxes
joined by lines, newest at the top, one colour per branch. A box carries the branch, remote and tag
names of its commit (the checked-out branch is bold), a hash when it has none, a line "starts: x" where
a branch began, and "merged: x (n commits)" where a short branch was folded into a merge. A line labelled
"3 commits" stands for plain commits that were left out.

- **Views:** *Full (TortoiseGit-like)* shows every ref; *Compact* hides tags, folds branches of up to
  three commits that were merged back and collapses plain merges; *Branch points only* keeps just forks, merges and branch tips.
  The check boxes (remote branches, tags, collapse plain commits, **collapse plain merges**, **hide deleted
  branches**), the fold size, the number of commits
  loaded and a text filter ("only branches matching") refine any view. The filter keeps the matching
  branches with the branch they began on, the branches that began on them and what they merged into.
- **Where a branch began:** git does not record it, so it is inferred: the commit where a branch's own
  line of commits meets a commit of an older branch (the default branch first). Branches that were
  deleted after a merge are shown as "(deleted branch)".
- **Follow a branch:** double-click a branch name, or select a box and press a *Follow* button. The
  branch is highlighted from where it began to where it merged, the branches that began on it are
  marked, everything else fades. Esc or *Stop following* ends it; Esc again closes the window.
- Click a box for the commit, branch, where it began and where it merged; *Copy hash* copies the id. The
  selected box gets a thick outline and the lines going into and out of it are drawn thick. Click a
  connection line instead to highlight that line and the two boxes it joins (the panel says whether it is a
  parent or a merge line and how many commits it leaves out). A click on empty canvas clears the selection.
  Drag the diagram with the left mouse button held to move around (the wheel and the scroll bars work too).
  Zoom with the `-` / `+` buttons (10 % to 150 %) or **Ctrl + mouse wheel** (up = in, down = out; the point
  under the pointer stays put). **Fit** picks the largest zoom up to 100 % that shows the whole diagram
  (a very large one stops at 10 %).
- **Actions on a box:** with a box selected the panel offers the commit actions of the Log window:
  *Switch to this* (the branch when exactly one local branch is on the commit, else a detached checkout),
  *Create branch here...*, *Create tag here...*, *Cherry-pick*, *Revert...* and *Reset current branch to
  here...* (soft, mixed or hard; hard asks you to type RESET). They run in the progress window, a
  cherry-pick or revert that stops on conflicts opens the conflict resolver, and the graph and the
  panes reload afterwards. **Ctrl+click** more boxes to pick several (they get the thick outline too; a
  second Ctrl+click on a picked box drops it): *Cherry-pick* and *Revert...* then take all picked commits
  (cherry-pick oldest first), and with exactly one extra box *Compare with ...* opens the Diff window for
  the two revisions (older against newer). Switch, branch, tag and reset need a single box. *Show in log*
  opens the Log window (all branches) with the commit selected.
- **Cleaner views:** *Hide deleted branches* (on by default) leaves out branches whose name no longer exists,
  typically merged pull requests; one that carries a shown tag, HEAD, or a branch that began on it stays.
  *Collapse plain merges* removes the box of a merge that has no ref and no branch starting at it; the branch
  it brought in then joins at the nearest box above, and the line shows how many commits were skipped.
  A merge whose merged branch was folded away no longer gets a box either.
  More than 3000 boxes are not drawn: collapse, fold or load fewer commits.

## 11. Branches, switching, tags

**Choosing the revision (Switch, Create branch / tag, Merge, Reset, Revert commit).** All these dialogs
share one revision field with three ways to fill it:

1. Open the drop-down and pick a local branch, remote branch or tag (typing filters the list).
2. Type or paste a commit id, full or abbreviated (also `HEAD~3` and the like). Under the field the
   dialog shows what it resolves to, for example `26d7ee5  Fix parser crash (Alice, 2024-02-15 12:00)`,
   or a clear error: not a known branch, tag or commit, ambiguous abbreviation (type more characters),
   or not a commit.
3. Press **Find commit...** to search the history (see below).

**Find commit.** A search window opens on top of the dialog. Filters, all optional:
*Message* (case-insensitive text; with "All words" every word must appear, otherwise the text is one
phrase), *Author* (name or e-mail), *Path* (a file or folder the commit touched), *Since* / *Until*
(`2024-02-10`, `2024-2-10`, `10.2.2024`, `2024/02`, `2024`, optionally `HH:MM`, or `2 weeks ago`,
`yesterday`; an Until date without a time includes the whole day), *Branch* (a branch, tag or revision;
empty = the current branch; "All branches" searches every ref) and "Hide merges". Enter in any field
runs the search; the results (short id, subject, refs, author, date; newest first) come 50 at a time:
use **Load more** or press Down at the last row. With the focus in the list use Up, Down, Page Up,
Page Down, Home and End; **Enter** or a double click (or the **Select** button) picks the commit. The
full id is put into the dialog's revision field and shown resolved. **Esc** closes only the search
window. The date filter uses git's commit date, which equals the shown date unless the commit was
amended or rebased.

**Switch/Checkout**: pick a local branch, a remote branch (a tracking local branch is created), a tag or
any typed revision. Tags and commits give a detached HEAD, with a warning. You can create a new branch
at the target. If local changes would be overwritten the dialog lists them and offers Cancel, "Stash and
switch" (optionally re-applying afterwards) or Force.

**Create branch / tag / manage branches** is one window with three modes: create a branch (name validated
the way git does; choose the start point; switch after creating), create a tag (lightweight or
annotated, force), and manage branches (delete, always after a confirmation card: "Delete branch 'x'?
It is already merged into main." with Cancel and Delete, Enter confirms, Esc cancels; an unmerged
branch gets the warning card offering a forced delete; rename; set upstream).

## 12. Fetch, pull, push

All three show the remote and branch fields filled from the upstream configuration and run through the
progress window.

- **Fetch**: remote (or all remotes), optional branch/refspec for a single remote, prune, tags (default, all or none).
- **Pull**: merge (default), rebase or fast-forward only; autostash, prune, tags. If the branch has no
  upstream the dialog says so and offers to set it. After the run TurtleGIT reads the log and explains
  the usual failures: conflicts (listing the files and offering to abort), a dirty tree, diverged
  branches, a missing upstream.
- **Push**: local branch, remote, remote branch, set upstream, tags, force-with-lease (a plain force
  needs an extra confirmation), dry run and delete-remote-branch mode. A rejected push is explained
  ("pull first"). The remote branch is a **text field**, not a drop-down; type a new name to create a
  remote branch.

**Credentials.** git runs without a terminal, so passwords and SSH passphrases are requested through a
small window: TurtleGIT sets `GIT_ASKPASS` and `SSH_ASKPASS` to a wrapper that starts the TurtleGIT binary
in helper mode. User names are plain text, passwords and passphrases are masked, host-key questions are
Yes/No. Escape cancels. Your own `credential.helper` is consulted first, so saved credentials keep
working and TurtleGIT does not store anything itself. This has been tested against git's credential
protocol and with a simulated prompt, but not against a real SSH or HTTPS server.

## 13. Merge and stash

**Merge**: choose a revision. A preview ("N commits will be merged", "up to date" or "can fast-forward")
is computed before you press Merge. Options: fast-forward policy (default, always a merge commit, or fast-forward only), squash, no commit,
autostash, allow unrelated histories. A merge cannot start while another merge, rebase, cherry-pick or revert is in progress; a
detached HEAD needs an explicit tick. If the merge stops with conflicts the result box lists the files and
offers to abort; use **Resolve conflicts** (section 14).

**Stash changes**: message, include untracked files, keep the index, and (when opened on a selection)
only the selected paths. **Stash list** shows message, branch, date and the files of the selected stash,
with Apply, Pop, Drop (confirmed), Create branch and Show diff. Stashes are addressed by commit id
internally, so if the list changes under the window (another tool) an action never hits the wrong stash.

## 14. Resolving conflicts

Conflicts come from merge, pull, rebase, cherry-pick and revert. While files are
conflicted they are marked in the panes and the git menu shows the conflict actions.

**Conflict list** ("Resolve conflicts"). A banner names the operation in progress (MERGING, REBASING 2/5,
CHERRY-PICKING, REVERTING, APPLYING PATCH 2/3) and what "ours" and "theirs" are. Each file has a kind
badge and a one-line explanation of who did what, with the paths (see "Kinds of conflict" below), and
per-file buttons: open the merge editor, take ours, take theirs (confirmed), the kind-specific choices
(keep the file or accept the deletion; for rename/rename choose a name or keep both), open in an
external merge tool (`git mergetool`; a custom tool defined with `mergetool.<name>.cmd` but without
`mergetool.<name>.trustExitCode` shows a hint, because git would otherwise ask "Was the merge successful?"
in a terminal that does not exist here), show diff, open in editor, and mark resolved (warns if conflict
markers remain). Bulk buttons act on the ticked rows, or on everything. The
list updates while open ("Resolved: 3 of 7") and, when nothing is left, offers to continue.

**3-way merge editor.** Four panes: THEIRS, BASE, OURS and an editable RESULT. Navigate conflicts with
next/previous and decide for each: take ours, theirs, both (either order) or base, or edit the result by
hand. Undo/redo are available. Buttons:

- **Save** writes the result to the working file but does *not* stage it; the path stays listed as
  conflicted. Unresolved conflicts are saved as ordinary git markers, so no work is lost.
- **Mark resolved** writes and runs `git add`; if conflicts or markers remain it asks first.
- **Reset** reloads the three sides from git and drops your decisions.
- Closing with unsaved changes asks before discarding.

Binary files, non-UTF-8 files, symlinks, very large files and `merge=binary` files cannot be merged as
text; the window offers "Use ours" / "Use theirs" instead. Delete/modify conflicts offer "Keep" or
"Accept deletion". Submodule conflicts are explained only, resolve them with git.

**Ours and theirs.** The labels are git's stage names. During a **rebase** they are swapped compared with
what you may expect: "ours" is the branch being rebuilt and "theirs" is your own commit being replayed.
The window states this when it applies.

**Kinds of conflict.** The badge and the explanation name the case ("we" = ours, "they" = theirs):

| Badge | What happened | Choices |
|---|---|---|
| both modified | both sides changed the file | merge editor, take ours/theirs |
| both added | both sides added a file of that name | merge editor, take ours/theirs |
| deleted by us, modified by them | we deleted it, they changed it | Keep modified file (theirs) / Accept deletion |
| modified by us, deleted by them | we changed it, they deleted it | Keep modified file (ours) / Accept deletion |
| renamed by us, deleted by them | we renamed `a` to `b`, they deleted `a` | Keep renamed file (ours) / Accept deletion |
| deleted by us, renamed by them | we deleted `a`, they renamed it to `b` | Keep renamed file (theirs) / Accept deletion |
| renamed by both, different names | `a` became `b` here and `c` there; one row for the three paths | Use our name / Use their name / Keep both names |
| renamed by both to the same name | two different files were renamed to one name | merge editor, take ours/theirs |
| renamed by us, added by them (and the reverse) | the new name was also added on the other side | merge editor, take ours/theirs |
| modified by both, renamed by us/them | the file moved and both sides edited it | merge editor |
| deleted by both | both removed it | Accept deletion |

Git's index does not record renames, so the window finds them by comparing the common ancestor with both
sides (git's own rename detection: merge, cherry-pick, rebase and revert; not am). A rename that git does not
detect (a heavily edited file) shows as plain deleted/modified.

### Abort, continue, skip

**Abort**, **Continue** and **Skip** apply to the operation in progress (merge, rebase, cherry-pick,
revert, am; a merge cannot be skipped). They run through the progress window with `GIT_EDITOR=true`, so
no editor opens. Continue is refused while files are still unresolved; for a merge it commits with the
prepared message. If a rebase stops again on the next commit the conflict list reopens. If a replayed
commit became empty, use Skip.

**Abort always asks first**, wherever it is offered (conflict list, the result boxes of merge and pull, the
menu entries "Abort operation..." and "Abort merge"): a card names the operation and what is lost
("The merged changes and every conflict resolution so far are discarded..."). Cancel is on the left, Abort on
the right; Esc cancels, Enter presses the focused button, Tab reaches both. Skip asks the same way.

### Apply patch(es) (`git am`)

Right-click in a repository, TurtleGIT, **Apply patch(es)...** (or press Ctrl+Shift+N). The dialog lists one patch file or folder per
line, prefilled with the marked `.patch`, `.mbox` and `.eml` files; type or paste other paths (relative paths
count from the pane's folder). The files must be mailbox patches as made by `git format-patch` (a plain
`git diff` file is refused by git). Options: **3-way merge** (default on: when a patch does not apply cleanly git
merges it using the file versions the patch was made against, which leaves ordinary conflicts) and
**Signed-off-by**. Ctrl+Enter applies.

The series runs through the progress window, one commit per patch. When a patch stops the series the conflict
list opens with the banner "APPLYING PATCH 2/3": resolve the files and press **Continue patch series (am)**,
**Skip patch**, or **Abort patch series (am)** (removes the patches already applied and restores the branch).
Without 3-way a patch that does not apply leaves no conflicts at all: skip it, abort, or fix the files by hand,
stage them and continue. During an am "ours" is the branch the patches go onto and "theirs" is the patch (the
same swap as in a rebase). Applying is refused while the index has staged changes, and while another merge or
rebase is in progress.

## 15. Revert, reset

**Revert** has three tabs: discard local changes of the selected files (untracked files are only
deleted if you tick the extra box, with a second confirmation), reset the branch to a revision
(soft, mixed or hard; a hard reset requires typing `RESET`), and revert a commit (optionally without
committing, with a mainline number for merge commits).

## 16. Repository settings

One tabbed window: **General** (name, email and a few core options, local or global), **Remotes**
(add, edit, remove, test connection), **Branches** (upstream tracking), **Ignore** (edit `.gitignore`
or `.git/info/exclude`), **Config** (searchable effective configuration with scope badges) and
**Hooks** (read only) and **Defaults**, which holds app-wide defaults, currently the mode the Pull dialog
starts with (fast-forward only unless changed here).

## 17. Application settings

`~/.config/turtlegit/settings.toml` holds the editor command, pane folders and view options, window
size and the overlay switch. It is rewritten on exit; unknown keys are dropped, a corrupt file is moved
to `settings.toml.bad` and defaults are used. The paths of 7-Zip and unrar (empty = search the PATH) are set in *Settings > Options > Archives*. The editor can be set in *Settings > Options > Integrations*.
Logs are written to `~/.local/state/turtlegit/logs/`.

## 18. Keyboard in dialogs

All dialogs (the repository tools and the file operations alike) share the same keys:

- **Tab** moves the focus to the next control, **Shift+Tab** to the previous one, and the focus wraps
  around at the ends. The order is the reading order: the fields from top to bottom, then the options
  (check boxes, drop-downs), then the buttons from left to right (as they are drawn, so the primary
  button is the last one in most dialogs, right after Cancel).
  The focused control has a visible ring; a focused button is drawn with a thicker outline.
- **Space** presses the focused button or toggles the focused check box.
- **Enter** presses the focused button. On anything else (a check box, a drop-down, the dialog
  itself) Enter confirms the primary button of the dialog. In a single-line field Enter also
  confirms. In a multi-line text box (the commit message) Enter inserts a new line; use
  **Ctrl+Enter** to confirm.
- **Esc** closes or cancels the dialog (a confirmation card inside a dialog first).
- The dialog opens with the focus in its first input field, or, when it has none, on its primary
  button. Windows that are lists (log, conflicts, stash list, repository settings) open with the
  focus on the list or the window itself, so Esc and the arrow keys work without a click.
- Confirmation cards inside a dialog (discard changes, hard reset, drop stash, ...) keep Tab inside the
  card.

## 19. Troubleshooting

- No git menu: the folder is not in a repository, or it is a bare repository (not detected by the menu).
- Git features say git is missing: install `git`; TurtleGIT does not bundle it.
