# Administrator helper (phase 1)

Status: protocol, helper, client and polkit packaging exist in `turtlegit_core::admin`; the UI uses them for
the per-tab administrator mode (see "UI integration" at the end).

## Architecture

```
 turtlegit (normal user)                      pkexec                 turtlegit --admin-helper (root)
 ┌───────────────────────┐   spawn   ┌────────────────────┐  exec   ┌──────────────────────────────┐
 │ AdminSession (client) │──────────►│ polkit agent asks  │────────►│ admin::server::run           │
 │  reader thread        │◄─ stdout ─│ for the password   │─ stdin ►│  reader thread, one thread   │
 │  Call handles         │           └────────────────────┘         │  per request, idle watchdog  │
 └───────────────────────┘                                          └──────────────────────────────┘
```

- The application is never run as root. The helper is the same binary: `pkexec /usr/bin/turtlegit
  --admin-helper`. The password prompt is the desktop's polkit agent; TurtleGIT never sees a password.
- One long-lived helper per administrator tab. It ends when the client closes the pipe, on a `QUIT`
  frame, or after the idle timeout (5 minutes by default, `Hello.idle_secs` overrides it). The client
  notices (`AdminSession::is_alive`, `end_reason() == Some(EndReason::Idle)`) and the tab starts a new
  session with `restart()`; polkit may ask for the password again (`auth_admin_keep` caches it for a while).
- `main.rs` dispatches `--admin-helper` to `admin::server::run(stdin, stdout)` before any GUI or
  logging initialisation.
- Module map (`crates/turtlegit-core/src/admin/`): `wire` (framing, encoders), `proto` (messages),
  `pathcheck` (path rules), `ops` (the filesystem operations), `server`, `client`, `tests`.

### Transport

Binary frames over the helper's stdin/stdout, **no serde_json** (it is not a workspace dependency;
a hand-written format keeps file chunks raw instead of base64 and needs no new crate). **No
dependencies were added**; `rustix` (already used) gets its `process` feature for `getuid`/`geteuid`/`umask`.

```
u32 len (LE)   bytes after this field, <= 4 MiB + 9
u8  kind
u64 id (LE)    request id; 0 for connection-level frames
..  body       little-endian integers, u32-length-prefixed byte strings; data frames are raw bytes
```

The decoder checks every length against the bytes that are really there (no allocation from a lying
count) and rejects trailing bytes.

### Frames

| kind | dir | name | body |
|---|---|---|---|
| 1 | C→H | HELLO | magic `TGAH`, protocol version, idle seconds (0 = default) |
| 16 | H→C | HELLO_ACK | version, pid, euid, invoker uid/gid/name/home, idle seconds in force |
| 2 | C→H | REQUEST | operation (below), id = new request id |
| 17 | H→C | RESPONSE | `Ok(Reply)` or `Err(ErrorCode, message, errno)`; ends the request |
| 3 | C→H | CONTROL | `0` cancel, `1` pause, `2` resume of request `id` |
| 18 | H→C | PROGRESS | `TransferStats` (same numbers as the copy status window), throttled to ~10/s |
| 19 | H→C | CONFLICT | `ConflictInfo` (name, path, is_dir, size, mtime of both sides) |
| 4 | C→H | ANSWER | `Resolution` (including `Rename(name)`) for the CONFLICT of request `id` |
| 21 | H→C | ENTRIES | batch of directory entries (list_dir streams batches of about 256 KiB) |
| 20 | H→C | DATA_OUT | raw file bytes (read_file, chunks of 256 KiB) |
| 5 / 6 | C→H | DATA / DATA_END | raw bytes of an upload (write_file) / end of upload |
| 7 | C→H | QUIT | – |
| 22 | H→C | BYE | reason: quit, idle, version mismatch, protocol error |

### Operations (`proto::Request`)

| op | request | reply / events |
|---|---|---|
| ping | – | `Ok` (keeps the idle timer alive) |
| list_dir | path | ENTRIES batches, then `Listed{count}`. Entry: name (raw bytes), kind, size, mtime, mode, uid, gid, symlink target / broken / target-is-dir. `AdminEntry::to_fs_entry` converts to `fsmodel::FsEntry`. |
| stat | path | `Entry` (a final symlink is not followed) |
| mkdir / mkfile | parent, name, optional (uid, gid) | `Path` |
| rename | path, new name, overwrite | `Path`; without `overwrite` it is atomic `RENAME_NOREPLACE` |
| delete | paths, cross_mounts | PROGRESS, `Summary{done, skipped, failed[]}`; permanent, there is no trash |
| copy / move (`transfer`) | sources, dest dir, optional new name, is_move, keep_attrs | PROGRESS, CONFLICT questions, `Summary`; pause / resume / cancel |
| chmod | path, mode, recursive, cross_mounts | `Summary` |
| chown | path, optional uid, optional gid, recursive, cross_mounts | `Summary`; `lchown`, never follows symlinks |
| read_file | path, offset, max_len (0 = all) | DATA_OUT chunks, then `FileRead{meta, sent}`; viewer (F3) and the first half of editing (F4) |
| write_file | path, `WriteOptions{mode, owner, expect_mtime, create_new}` + DATA / DATA_END | `FileWritten{meta}`; atomic replace through a temp file in the same folder, owner/mode of the existing file kept, `Changed` error when the mtime differs |
| disk_space | path | `DiskSpace{free, total}` |
| dir_size | path (a folder; cancellable) | `DirSize{bytes, files, dirs}`, counted like Dolphin (`props::dir_size`) |
| accounts | – | users and groups of the machine for the chown pickers |

Errors carry an `ErrorCode` (`Io`, `NotFound`, `PermissionDenied`, `Exists`, `InvalidPath`, `Refused`,
`Cancelled`, `BadRequest`, `Busy`, `TooLarge`, `Changed`, `NotADirectory`, `Internal`). At most 16
requests run at once (`Busy` beyond that), each on its own thread, so a long copy does not block a listing.

### Client API (`turtlegit_core::admin`)

- `is_available()` – `pkexec` in `PATH` and `/usr/share/polkit-1/actions/<id>.policy` installed (or the env
  override set). The UI hides the feature when this is false.
- `AdminSession::start(&SessionOptions)` – spawn + handshake; blocks while the password dialog is open
  (call from a worker thread). Errors: `NotInstalled{exe, expected}` (the running executable is not the one
  the polkit policy pins), `Unavailable`, `AuthCancelled` (pkexec status 126), `NotAuthorized` (127),
  `VersionMismatch`, `Handshake`, `Spawn`.
- `session.info()`, `is_alive()`, `end_reason()`, `restart()`, `close()`.
- Blocking calls for worker threads: `list_dir`, `list_fs_entries`, `stat`, `make_dir`, `make_file`, `rename`,
  `delete`, `chmod`, `chown`, `disk_space`, `dir_size`, `accounts`, `read_file`, `write_file`, `fetch_to_temp` +
  `write_back` (editing), and `transfer(...)` with the shape of `fileops::transfer_items` (monitor, pause,
  resolver, `TaskContext` cancel; the resolver receives a `ConflictInfo` because the UI cannot stat
  protected paths itself).
- Poll style: `session.call(Request) -> Call`; `call.try_event()` / `next_event(timeout)` return
  `CallEvent::Event(Progress | Conflict | Entries | Data)` or `CallEvent::Done(Result<Reply, AdminError>)`;
  `call.cancel()`, `pause()`, `resume()`, `answer_conflict(Resolution)`. Dropping a `Call` cancels it.
- Command: `TURTLEGIT_ADMIN_HELPER_CMD` (whitespace separated, quotes allowed, no shell) or
  `SessionOptions::command` replace `pkexec <exe> --admin-helper`; used by the tests and for development
  (`TURTLEGIT_ADMIN_HELPER_CMD="target/debug/turtlegit --admin-helper" ./dev.sh run` runs the helper as the
  normal user, without elevation).

## Security rules

Enforced in code and covered by tests (`pathcheck.rs`, `ops.rs`, `server.rs`, `tests.rs`):

1. **Only stdin is trusted, and even that is validated.** Frame size limit 4 MiB, strict decoding, a bad
   or unknown frame ends the session, a request that does not decode gets `BadRequest`. Fuzz-style tests feed
   random and truncated frames/requests (`wire.rs`, `proto.rs`, `tests.rs`).
2. **Fixed operation set.** No request runs a program or interprets a string as a command. The helper
   never spawns a process (`fileops::transfer_items`, used for copy/move, does not either; the trash path
   that calls `gio` is not reachable).
3. **Paths** must be absolute, without NUL, at most 4096 bytes (255 per name), already normalised: no `.`,
   `..`, `//` or trailing `/`. New names (mkdir, rename) must be a single component.
4. **Never itself:** paths below `/proc/self`, `/proc/thread-self` or `/proc/<own pid>`, the helper's own
   binary (by path, through symlinks in parent directories or as the final link target, and by device/inode,
   so hard links count too) are refused with `Refused`. A recursive delete that would remove the binary is refused up front.
5. **No symlink following** for delete (the link is removed, never its target), chown (`lchown`), chmod
   (refuses a symlink; recursive chmod skips links). Recursive delete walks with `openat(O_NOFOLLOW)`, so a
   directory swapped for a symlink during the walk cannot redirect it. `write_file` through a symlink
   edits the target (like editors do) after re-checking it.
6. **Recursive delete** refuses `/`, refuses mount points (the folder itself, or any folder inside: checked
   by device number and `/proc/self/mountinfo`) unless the request says `cross_mounts`; it scans first so
   nothing is deleted when the tree contains a mount point. Recursive chmod/chown refuse `/` and skip other
   file systems unless `cross_mounts`.
7. **Environment:** `run` reads `PKEXEC_UID` (invoking user: name, gid, home from `/etc/passwd`), then
   clears the whole environment, sets `PATH=/usr/sbin:/usr/bin:/sbin:/bin`, `chdir /`, umask 022. A helper
   started directly as root without `PKEXEC_UID` reports root as the invoker.
8. **Resource limits:** 16 concurrent requests, 512 MiB per `write_file`, handshake within 30 s, idle timeout
   (max 24 h).
9. **The client** only starts the exact path the installed polkit policy pins (`exec.path` annotation, read
   from the installed policy file, `/usr/bin/turtlegit` by default); another executable gets
   `AdminError::NotInstalled` instead of a confusing pkexec failure.

Known limitations: an administrator can of course still do anything the allowed operations permit
(delete `/etc`, chown `/usr`). The safety rules guard against slips and against the helper being turned
against itself, not against a malicious *authorised* user.

## Polkit packaging

`packaging/io.github.missingtools_dev.TurtleGit.policy`: action
`io.github.missingtools_dev.TurtleGit.admin-helper`, `allow_any`/`allow_inactive` = `auth_admin`,
`allow_active` = `auth_admin_keep`, annotations `exec.path` = `/usr/bin/turtlegit`, `exec.allow_gui` = false.

- `install.sh`/`uninstall.sh` install/remove it in `/usr/share/polkit-1/actions` (polkit reads only that
  directory; override with `POLKIT_ACTIONS_DIR`) and rewrite `exec.path` to `$PREFIX/bin/turtlegit`.
  Without root the install prints a note and administrator mode stays off (`is_available()` is false).
- The .deb contains the policy and recommends `polkitd | policykit-1` and `pkexec | policykit-1`.
- `build-packages.sh` runs `xmllint --noout` on it when present; a unit test (`policy_tests.rs`) checks that
  it is well formed (small structural checker, no XML crate), has one action, the three defaults, the
  annotations and that the client parses the same `exec.path`.

## Testing

| What | How |
|---|---|
| wire / proto / pathcheck / ops units | `./dev.sh test` (part of `./dev.sh check`) |
| server + client over in-memory socket pairs (every operation, errors, cancel, conflict relay, pause path, busy, idle timeout with a 1 s timeout, helper death, garbage input) | `crates/turtlegit-core/src/admin/tests.rs`, in `./dev.sh test` |
| real binary in helper mode as the normal user (list, mkdir, copy, move, delete, quit, stdin close, idle + restart, SIGKILL detection) | `crates/turtlegit-ui/tests/admin_helper.rs`, in `./dev.sh test` |
| as root: chown to explicit uid/gid, lchown of symlinks, `PKEXEC_UID`, write-back keeps owner, `/root` and `/etc/shadow`, `/` and `/proc` refused | `./dev.sh test-root` (builds as you, runs the `#[ignore]`d tests of `admin_helper` in a `docker --user 0` container; nothing is written into the repository) |
| real `pkexec` + polkit agent | **not testable in the container**; try by hand on a desktop with the .deb installed: `pkexec /usr/bin/turtlegit --admin-helper` should prompt, and with a pipe attached the helper answers the handshake |

## Copy / move ownership

`server::transfer` uses `fileops::transfer_items_with` with `TransferOptions { keep_attrs, target_owner:
Some((invoker uid, invoker gid)) }`; `keep_attrs` travels in the request. New items therefore belong to the
invoking user (`PKEXEC_UID`) instead of root unless `keep_attrs` keeps the source's owner (see
`opsupport::TransferOptions` for the exact precedence).

## UI integration (phase 3)

- **State.** `PaneState::source: ListSource` (`Local` or `Admin(Arc<AdminSession>)`, `turtlegit_core::adminmode`) is
  the one place a tab's entries come from: `PaneState::navigate/reload` list through it. An administrator tab
  lists on a worker thread (`panes/admin.rs`: `AdminJob`, result applied to the tab with the job's
  `PaneState::id`), because `AdminSession::start` blocks while the password dialog is open. The flag moves with
  the tab (drag, reorder, swap panes); it is not persisted. One session per administrator tab (sessions are not
  shared; closing the tab or leaving the mode drops the `Arc`, which closes the helper).
- **Feature modules** cannot see the panes, so `AdminHub` (`adminhub.rs`, in `AppHandle::admin`) holds the session of
  each pane's active tab, plus the slot used to hand a failed operation back (`RetryOp`). Routing rule
  (`adminmode::route_transfer`): a copy / move uses the source pane's session, else the destination pane's.
- **Operations.** Transfers and delete run as normal `run.rs` runs (same status window, pause, cancel, conflict
  window): `AdminSession::transfer/delete` on the task runner, conflicts relayed through
  `ConflictBroker::ask_info`. mkdir / new file / rename / stat / properties calls are short and made on the UI
  thread. F3 reads into a `TempCopy` and opens the viewer on it; F4 (`features/admin_files.rs`) edits a
  `TempCopy`, watches its modification time and `write_back`s on every change and when the editor ends
  (`Changed` conflict keeps the copy). Git entries and shortcuts are blocked in `panes.rs` (`invoke_with`,
  `strip_git`).
- **Tests.** `docs/dev/admin_tab.sh` (Xvfb + xdotool). `TURTLEGIT_ADMIN_IDLE_SECS` (debug builds only) shortens the
  helper's idle timeout for the banner test. Not testable here: the real polkit prompt (see `QA_CHECKLIST.md`).
- **Limits.** The viewer works on a copy (first 256 MiB), not on a streaming reader; a pending password dialog cannot be aborted (Esc stops waiting, the dialog stays until closed,
  and a helper started afterwards is closed again at once).
