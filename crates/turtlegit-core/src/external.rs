//! Delegation to the desktop: external editor (F4), "open with the default
//! application", the OS properties dialog, and the small permission helpers the
//! fallback properties dialog needs.
//!
//! Nothing here blocks on the launched program: processes are spawned detached
//! (stdio closed) and reaped on a background thread.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

/// A program plus leading arguments; the file path is appended when launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
    /// Where the choice came from, for the settings UI and diagnostics.
    pub source: EditorSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSource {
    UserSetting,
    VisualEnv,
    EditorEnv,
    /// The desktop's default *text editor* (the application of `text/plain`), whatever the file
    /// type. Never the application of the file's own type: that is what Enter is for.
    DesktopDefault,
    /// A text editor found installed (no setting, no `$VISUAL`/`$EDITOR`, no desktop default).
    Installed,
}

/// Editors tried, in order, when nothing else names one. GUI editors first.
const KNOWN_EDITORS: &[&str] = &[
    "gnome-text-editor",
    "kate",
    "kwrite",
    "gedit",
    "xed",
    "pluma",
    "mousepad",
    "featherpad",
    "leafpad",
    "nano",
    "vim",
    "vi",
];

/// Editors that need a terminal when launched from a GUI application.
const TERMINAL_EDITORS: &[&str] = &[
    "vi", "vim", "nvim", "nano", "pico", "micro", "emacs", "hx", "helix", "joe", "ed", "kak",
    "mcedit",
];

/// Terminal emulators tried in order, with the flag that introduces the command.
pub const TERMINALS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("konsole", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("kgx", &["--"]),
    ("xfce4-terminal", &["-x"]),
    ("mate-terminal", &["-x"]),
    ("alacritty", &["-e"]),
    ("kitty", &[]),
    ("xterm", &["-e"]),
];

/// Split a command line like a POSIX shell would for quotes and backslashes
/// (no expansion). `None` on unbalanced quotes.
pub fn split_command(s: &str) -> Option<Vec<String>> {
    let (mut out, mut cur, mut in_word) = (Vec::new(), String::new(), false);
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\' | '$' | '`') => cur.push(e),
                            other => {
                                cur.push('\\');
                                cur.push(other);
                            }
                        },
                        ch => cur.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                cur.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Some(out)
}

fn command_from(s: &str, source: EditorSource) -> Option<EditorCommand> {
    let mut parts = split_command(s.trim())?.into_iter();
    let program = parts.next()?;
    Some(EditorCommand {
        program,
        args: parts.collect(),
        source,
    })
}

/// Pick the editor: the user's setting, else `$VISUAL`, else `$EDITOR`, else the desktop's
/// default text editor, else any installed text editor. Empty/unparsable values are ignored.
/// The editor is the same for every file type: the application associated with the file's own
/// type is only used by "open" (Enter), never by edit (F4).
pub fn resolve_editor(
    user_setting: Option<&str>,
    visual: Option<&str>,
    editor: Option<&str>,
) -> EditorCommand {
    resolve_editor_with(user_setting, visual, editor, &discover_text_editor)
}

/// [`resolve_editor`] with the discovery of the desktop/installed editor injected.
pub fn resolve_editor_with(
    user_setting: Option<&str>,
    visual: Option<&str>,
    editor: Option<&str>,
    discover: &dyn Fn() -> Option<EditorCommand>,
) -> EditorCommand {
    user_setting
        .and_then(|s| command_from(s, EditorSource::UserSetting))
        .or_else(|| visual.and_then(|s| command_from(s, EditorSource::VisualEnv)))
        .or_else(|| editor.and_then(|s| command_from(s, EditorSource::EditorEnv)))
        .or_else(discover)
        .unwrap_or(EditorCommand {
            // last resort: runs in a terminal window (a clear error when there is none)
            program: "vi".into(),
            args: Vec::new(),
            source: EditorSource::Installed,
        })
}

/// A text editor without any configuration: the desktop's default for `text/plain`, launched
/// through `gio launch <desktop file>` (which knows Flatpak, terminal apps...), else the first
/// of [`KNOWN_EDITORS`] on `PATH`.
pub fn discover_text_editor() -> Option<EditorCommand> {
    discover_with(text_plain_desktop_file(), &on_path)
}

/// Testable core of [`discover_text_editor`].
pub fn discover_with(
    default_desktop_file: Option<std::path::PathBuf>,
    on_path: &dyn Fn(&str) -> bool,
) -> Option<EditorCommand> {
    if let Some(file) = default_desktop_file.filter(|_| on_path("gio")) {
        return Some(EditorCommand {
            program: "gio".into(),
            args: vec!["launch".into(), file.to_string_lossy().into_owned()],
            source: EditorSource::DesktopDefault,
        });
    }
    KNOWN_EDITORS
        .iter()
        .find(|e| on_path(e))
        .map(|e| EditorCommand {
            program: (*e).to_string(),
            args: Vec::new(),
            source: EditorSource::Installed,
        })
}

/// The `.desktop` file of the desktop's default application for `text/plain`.
fn text_plain_desktop_file() -> Option<std::path::PathBuf> {
    let out = Command::new("xdg-mime")
        .args(["query", "default", "text/plain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if id.is_empty() {
        return None;
    }
    find_desktop_file(&id, &application_dirs())
}

/// `applications` folders in lookup order (XDG base directories).
fn application_dirs() -> Vec<std::path::PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/share"))
        });
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    home.into_iter()
        .chain(dirs.split(':').map(std::path::PathBuf::from))
        .map(|d| d.join("applications"))
        .collect()
}

/// The desktop file `id` (`org.kde.kate.desktop`) in `dirs`.
pub fn find_desktop_file(id: &str, dirs: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    dirs.iter().map(|d| d.join(id)).find(|p| p.is_file())
}

/// `Name=` of a desktop file (the first, unlocalised one of `[Desktop Entry]`).
pub fn desktop_file_name(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry {
            if let Some(n) = line.strip_prefix("Name=") {
                return Some(n.trim().to_string()).filter(|n| !n.is_empty());
            }
        }
    }
    None
}

/// [`resolve_editor`] reading `$VISUAL` and `$EDITOR` from the environment.
pub fn resolve_editor_from_env(user_setting: Option<&str>) -> EditorCommand {
    resolve_editor(
        user_setting,
        std::env::var("VISUAL").ok().as_deref(),
        std::env::var("EDITOR").ok().as_deref(),
    )
}

/// True when `program` (path or name) is a known terminal-only editor.
pub fn needs_terminal(program: &str) -> bool {
    let base = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    TERMINAL_EDITORS.contains(&base)
}

/// True when `program` (path or name) exists as a file on `PATH`.
pub fn on_path(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|d| d.join(program).is_file()))
}

/// Build the final argv for opening `file` with `cmd`, wrapping terminal-only
/// editors in an installed terminal emulator. Errors when a terminal is needed
/// but none is installed.
pub fn editor_argv(cmd: &EditorCommand, file: &Path) -> io::Result<Vec<String>> {
    let mut argv = vec![cmd.program.clone()];
    argv.extend(cmd.args.iter().cloned());
    argv.push(file.to_string_lossy().into_owned());
    if !needs_terminal(&cmd.program) {
        return Ok(argv);
    }
    for (term, flag) in TERMINALS {
        if on_path(term) {
            let mut full = vec![(*term).to_string()];
            full.extend(flag.iter().map(|s| (*s).to_string()));
            full.extend(argv);
            return Ok(full);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "`{}` needs a terminal but no terminal emulator was found",
            cmd.program
        ),
    ))
}

/// Spawn `argv` detached: no stdio, reaped in the background.
pub fn spawn_detached(argv: &[String]) -> io::Result<()> {
    spawn_detached_in(argv, None)
}

/// [`spawn_detached`] with an optional working directory.
pub fn spawn_detached_in(argv: &[String], cwd: Option<&Path>) -> io::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("`{program}` was not found"),
                )
            } else {
                e
            }
        })?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Like [`edit_file`], but hands the editor process back so the caller can wait for it (the
/// administrator mode saves the edited temporary copy when the editor ends).
pub fn edit_file_child(file: &Path, user_setting: Option<&str>) -> io::Result<std::process::Child> {
    let cmd = resolve_editor_from_env(user_setting);
    tracing::info!("editing {} with {:?}", file.display(), cmd.program);
    let argv = editor_argv(&cmd, file)?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("`{program}` was not found"),
                )
            } else {
                e
            }
        })
}

/// F4: open `file` in the editor chosen by `resolve_editor_from_env(user_setting)`.
pub fn edit_file(file: &Path, user_setting: Option<&str>) -> io::Result<()> {
    let cmd = resolve_editor_from_env(user_setting);
    tracing::info!("editing {} with {:?}", file.display(), cmd.program);
    spawn_detached(&editor_argv(&cmd, file)?)
}

/// True for a file Enter should *run*: some execute bit is set and it is a program (ELF
/// binary) or a script with a `#!` line. Executable-flagged data files (copied from FAT
/// drives, say) are not.
pub fn is_runnable_program(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    if !md.is_file() || md.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let mut magic = [0u8; 4];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| f.read(&mut magic)) else {
        return false;
    };
    magic[..n].starts_with(b"#!") || magic[..n] == *b"\x7fELF"
}

/// Facts about a file that is about to be opened in a text editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditCheck {
    pub size: u64,
    /// A NUL byte in the first 8 KiB: not text.
    pub looks_binary: bool,
}

/// Size and text/binary guess of `path` (reads at most 8 KiB).
pub fn edit_check(path: &Path) -> io::Result<EditCheck> {
    use std::io::Read;
    let size = fs::metadata(path)?.len();
    let mut buf = [0u8; 8192];
    let n = fs::File::open(path)?.read(&mut buf)?;
    Ok(EditCheck {
        size,
        looks_binary: buf[..n].contains(&0),
    })
}

/// The question to ask before editing `name`, or `None` when it can just be opened: files up to
/// `limit_mb` MiB (0 = never ask) open directly.
pub fn large_file_warning(name: &str, check: EditCheck, limit_mb: u64) -> Option<String> {
    if limit_mb == 0 || check.size <= limit_mb.saturating_mul(1024 * 1024) {
        return None;
    }
    let kind = if check.looks_binary {
        " and looks like a binary file, not text"
    } else {
        ""
    };
    Some(format!(
        "{name} is {}{kind}. A text editor may be very slow or freeze on it. Open it in the editor anyway?",
        crate::props::format_size(check.size)
    ))
}

/// Open with the desktop's default application (`xdg-open`).
pub fn open_default(path: &Path) -> io::Result<()> {
    spawn_detached(&["xdg-open".to_string(), path.to_string_lossy().into_owned()])
}

/// Percent-encode a path into a `file://` URI.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Ask the desktop's file manager service to show its properties window
/// (`org.freedesktop.FileManager1.ShowItemProperties`, implemented by Dolphin,
/// Nautilus, Nemo, Thunar and others). `Err` means there is no handler on this
/// session; the caller should then show the built-in fallback dialog.
pub fn show_os_properties(path: &Path) -> io::Result<()> {
    let abs = fs::canonicalize(path)?;
    let uri = format!("['{}']", file_uri(&abs).replace('\'', "%27"));
    let out = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--timeout",
            "3",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItemProperties",
            &uri,
            "",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot call D-Bus (gdbus): {e}")))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() || call_timed_out(&stderr) {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "no file manager properties service: {}",
            stderr.trim()
        )))
    }
}

/// Dolphin shows its window but does not answer the call until that window is closed, so a
/// timeout means the service took the request. A missing service fails at once with another
/// error (`ServiceUnknown`, `NameHasNoOwner`), which still selects the built-in dialog.
fn call_timed_out(stderr: &str) -> bool {
    stderr.contains("Timeout was reached") || stderr.contains("NoReply")
}

// ------------------------------------------------- fallback permissions ---

/// Owner and permission facts for the fallback properties dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    pub uid: u32,
    pub gid: u32,
    pub user: Option<String>,
    pub group: Option<String>,
    /// Permission bits, `st_mode & 0o7777`.
    pub mode: u32,
}

pub fn ownership(path: &Path) -> io::Result<Ownership> {
    let md = fs::symlink_metadata(path)?;
    Ok(Ownership {
        uid: md.uid(),
        gid: md.gid(),
        user: lookup_name("/etc/passwd", md.uid()),
        group: lookup_name("/etc/group", md.gid()),
        mode: md.mode() & 0o7777,
    })
}

/// `rwxr-xr--` style string for the low nine bits (plus setuid/setgid/sticky markers).
pub fn mode_string(mode: u32) -> String {
    let bit = |m: u32, c: char| if mode & m != 0 { c } else { '-' };
    let x =
        |m: u32, special: u32, lower: char, upper: char| match (mode & m != 0, mode & special != 0)
        {
            (true, true) => lower,
            (false, true) => upper,
            (true, false) => 'x',
            (false, false) => '-',
        };
    [
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        x(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        x(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        x(0o001, 0o1000, 't', 'T'),
    ]
    .iter()
    .collect()
}

/// Set permission bits (`chmod`). `recursive` applies to a directory tree
/// without following symlinks.
pub fn set_mode(path: &Path, mode: u32, recursive: bool) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if md.file_type().is_symlink() {
        return Ok(()); // chmod on a symlink would change its target; never do that implicitly
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))?;
    if recursive && md.is_dir() {
        for e in fs::read_dir(path)? {
            set_mode(&e?.path(), mode, true)?;
        }
    }
    Ok(())
}

/// Change owner and/or group using the system `chown` (needs privileges; fails
/// with the tool's message otherwise). Names or numeric ids are accepted.
pub fn set_owner(
    path: &Path,
    user: Option<&str>,
    group: Option<&str>,
    recursive: bool,
) -> io::Result<()> {
    if user.is_none() && group.is_none() {
        return Ok(());
    }
    // Never emit `user:` (it would also reset the group to the user's login group).
    let spec = match (user, group) {
        (Some(u), Some(g)) => format!("{u}:{g}"),
        (Some(u), None) => u.to_string(),
        (None, Some(g)) => format!(":{g}"),
        (None, None) => return Ok(()),
    };
    let mut cmd = Command::new("chown");
    if recursive {
        cmd.arg("-R");
    }
    let out = cmd
        .arg("-h")
        .arg(&spec)
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

/// Look a name up in a passwd/group style file (`name:x:id:...`).
fn lookup_name(file: &str, id: u32) -> Option<String> {
    parse_name(&fs::read_to_string(file).ok()?, id)
}

fn parse_name(content: &str, id: u32) -> Option<String> {
    content.lines().find_map(|l| {
        let mut f = l.split(':');
        let name = f.next()?;
        let _pw = f.next()?;
        (f.next()?.parse::<u32>().ok()? == id).then(|| name.to_string())
    })
}

/// All user names and group names known to the system, sorted, for pickers.
pub fn known_users_and_groups() -> (Vec<String>, Vec<String>) {
    let names = |file: &str| {
        let mut v: Vec<String> = fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split(':').next().map(str::to_string))
            .filter(|n| !n.is_empty() && !n.starts_with('#'))
            .collect();
        v.sort();
        v
    };
    (names("/etc/passwd"), names("/etc/group"))
}

// ------------------------------------------------ editor setting display ---

/// Quote one word so `split_command` reads it back unchanged.
fn quote_word(w: &str) -> String {
    if !w.is_empty() && !w.contains(|c: char| c.is_whitespace() || "'\"\\".contains(c)) {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

/// The command as the user would type it, e.g. `code -w`.
pub fn format_command(cmd: &EditorCommand) -> String {
    std::iter::once(cmd.program.as_str())
        .chain(cmd.args.iter().map(String::as_str))
        .map(quote_word)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where the editor comes from, for the settings dialog.
pub fn describe_source(source: EditorSource) -> &'static str {
    match source {
        EditorSource::UserSetting => "from your setting",
        EditorSource::VisualEnv => "from $VISUAL",
        EditorSource::EditorEnv => "from $EDITOR",
        EditorSource::DesktopDefault => "the desktop's default text editor",
        EditorSource::Installed => "installed text editor",
    }
}

/// `nano  (from $EDITOR)` style line for a resolved editor.
pub fn describe_editor(cmd: &EditorCommand) -> String {
    if cmd.source == EditorSource::DesktopDefault && cmd.program == "gio" {
        if let Some(name) = cmd
            .args
            .get(1)
            .and_then(|f| desktop_file_name(Path::new(f)))
        {
            return format!("{name}  ({})", describe_source(cmd.source));
        }
    }
    let mut s = format!("{}  ({})", format_command(cmd), describe_source(cmd.source));
    if needs_terminal(&cmd.program) {
        s.push_str(", runs in a terminal window");
    }
    s
}

/// What to store in the settings after the user edits the editor field: an
/// empty field or the unchanged default means "no override" (`None`).
pub fn editor_setting_to_save(field: &str, default_text: &str) -> Option<String> {
    let t = field.trim();
    (!t.is_empty() && t != default_text).then(|| t.to_string())
}

#[cfg(test)]
mod editor_display_tests {
    use super::*;

    #[test]
    fn format_and_roundtrip() {
        let c = resolve_editor(Some("code -w 'a b'"), None, None);
        let text = format_command(&c);
        assert_eq!(text, "code -w 'a b'");
        assert_eq!(command_from(&text, EditorSource::UserSetting).unwrap(), c);
    }

    #[test]
    fn descriptions() {
        let c = resolve_editor(None, None, Some("nano"));
        assert_eq!(
            describe_editor(&c),
            "nano  (from $EDITOR), runs in a terminal window"
        );
        let c = resolve_editor(None, Some("kate"), Some("nano"));
        assert_eq!(describe_editor(&c), "kate  (from $VISUAL)");
        let c = resolve_editor_with(None, None, None, &|| None);
        assert_eq!(
            describe_editor(&c),
            "vi  (installed text editor), runs in a terminal window"
        );
    }

    #[test]
    fn saving_the_setting() {
        assert_eq!(editor_setting_to_save("  ", "nano"), None);
        assert_eq!(editor_setting_to_save("nano", "nano"), None);
        assert_eq!(
            editor_setting_to_save(" kate -n ", "nano").as_deref(),
            Some("kate -n")
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dbus_timeout_counts_as_shown_but_missing_service_does_not() {
        assert!(super::call_timed_out("Error: Timeout was reached\n"));
        assert!(!super::call_timed_out(
            "Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable"
        ));
        assert!(!super::call_timed_out(""));
    }

    use super::*;

    #[test]
    fn split_command_handles_quotes_and_escapes() {
        assert_eq!(split_command("vim -u NONE").unwrap(), ["vim", "-u", "NONE"]);
        assert_eq!(
            split_command(r#"code --wait "my dir/x" 'a b'"#).unwrap(),
            ["code", "--wait", "my dir/x", "a b"]
        );
        assert_eq!(split_command(r"a\ b c").unwrap(), ["a b", "c"]);
        assert_eq!(split_command(r#""a\"b""#).unwrap(), [r#"a"b"#]);
        assert_eq!(split_command("''").unwrap(), [""]);
        assert!(split_command("").unwrap().is_empty());
        assert!(split_command("\"open").is_none());
        assert!(split_command("it's").is_none());
    }

    #[test]
    fn editor_resolution_order() {
        let r = resolve_editor(Some("kate -n"), Some("vim"), Some("nano"));
        assert_eq!(
            (r.program.as_str(), r.args.as_slice(), r.source),
            ("kate", &["-n".to_string()][..], EditorSource::UserSetting)
        );
        assert_eq!(
            resolve_editor(None, Some("vim"), Some("nano")).source,
            EditorSource::VisualEnv
        );
        assert_eq!(resolve_editor(None, None, Some("nano")).program, "nano");
        // nothing configured: the injected discovery decides, else `vi`; never `xdg-open`
        let found = || {
            Some(EditorCommand {
                program: "kate".into(),
                args: vec![],
                source: EditorSource::Installed,
            })
        };
        assert_eq!(
            resolve_editor_with(Some("  "), Some(""), None, &found).program,
            "kate"
        );
        assert_eq!(
            resolve_editor_with(Some("\"broken"), None, None, &|| None).program,
            "vi"
        );
    }

    #[test]
    fn discovery_prefers_the_desktop_default_through_gio_then_known_editors() {
        let file = std::path::PathBuf::from("/usr/share/applications/org.kde.kate.desktop");
        let all = |_: &str| true;
        let c = discover_with(Some(file.clone()), &all).unwrap();
        assert_eq!(c.source, EditorSource::DesktopDefault);
        assert_eq!(format_command(&c), format!("gio launch {}", file.display()));
        // no gio: fall back to the first installed editor of the list
        let no_gio = |p: &str| p == "gedit" || p == "nano";
        let c = discover_with(Some(file), &no_gio).unwrap();
        assert_eq!(
            (c.program.as_str(), c.source),
            ("gedit", EditorSource::Installed)
        );
        assert_eq!(discover_with(None, &|_: &str| false), None);
    }

    #[test]
    fn large_files_ask_small_ones_do_not() {
        let mib = 1024 * 1024;
        let text = |size| EditCheck {
            size,
            looks_binary: false,
        };
        assert_eq!(large_file_warning("a.txt", text(20 * mib), 20), None);
        assert_eq!(large_file_warning("a.txt", text(500 * mib), 0), None);
        let w = large_file_warning("a.txt", text(21 * mib), 20).unwrap();
        assert!(w.starts_with("a.txt is 21.0 MiB. "), "{w}");
        let bin = EditCheck {
            size: 1024 * mib,
            looks_binary: true,
        };
        let w = large_file_warning("v.mp4", bin, 20).unwrap();
        assert!(w.contains("1.0 GiB and looks like a binary file"), "{w}");
    }

    #[test]
    fn edit_check_detects_binary() {
        let d = std::env::temp_dir().join(format!("tg-editcheck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("t"), "hello\n").unwrap();
        fs::write(d.join("b"), [1u8, 0, 2]).unwrap();
        assert_eq!(
            edit_check(&d.join("t")).unwrap(),
            EditCheck {
                size: 6,
                looks_binary: false
            }
        );
        assert!(edit_check(&d.join("b")).unwrap().looks_binary);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn desktop_file_lookup_and_name() {
        let d = std::env::temp_dir().join(format!("tg-desktop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("ed.desktop"),
            "[Desktop Action x]\nName=Wrong\n[Desktop Entry]\nName=Kate\nName[de]=Kate de\nExec=kate %U\n",
        )
        .unwrap();
        let found = find_desktop_file("ed.desktop", &[d.join("none"), d.clone()]).unwrap();
        assert_eq!(desktop_file_name(&found).as_deref(), Some("Kate"));
        assert!(find_desktop_file("x.desktop", std::slice::from_ref(&d)).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn gui_editors_launch_directly_terminal_editors_need_a_terminal() {
        let gui = EditorCommand {
            program: "kate".into(),
            args: vec!["-n".into()],
            source: EditorSource::EditorEnv,
        };
        assert_eq!(
            editor_argv(&gui, Path::new("/tmp/a b.txt")).unwrap(),
            ["kate", "-n", "/tmp/a b.txt"]
        );
        assert!(needs_terminal("/usr/bin/vim"));
        assert!(!needs_terminal("kate"));
        let tui = EditorCommand {
            program: "vim".into(),
            args: vec![],
            source: EditorSource::EditorEnv,
        };
        match editor_argv(&tui, Path::new("/tmp/f")) {
            Ok(argv) => assert!(
                argv.len() >= 3 && argv.ends_with(&["vim".to_string(), "/tmp/f".to_string()])
            ),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound), // no terminal in this environment
        }
    }

    #[test]
    fn file_uri_encodes() {
        assert_eq!(
            file_uri(Path::new("/tmp/a b/é#.txt")),
            "file:///tmp/a%20b/%C3%A9%23.txt"
        );
    }

    #[test]
    fn mode_string_formats() {
        assert_eq!(mode_string(0o755), "rwxr-xr-x");
        assert_eq!(mode_string(0o640), "rw-r-----");
        assert_eq!(mode_string(0o4755), "rwsr-xr-x");
        assert_eq!(mode_string(0o4644), "rwSr--r--");
        assert_eq!(mode_string(0o1777), "rwxrwxrwt");
        assert_eq!(mode_string(0o1776), "rwxrwxrwT");
    }

    #[test]
    fn parse_passwd_and_group() {
        let pw = "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/sh\n";
        assert_eq!(parse_name(pw, 1000).as_deref(), Some("alice"));
        assert_eq!(parse_name(pw, 0).as_deref(), Some("root"));
        assert_eq!(parse_name(pw, 5), None);
    }

    #[test]
    fn set_mode_and_ownership_roundtrip() {
        let d = std::env::temp_dir().join(format!("tg-external-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/f"), "x").unwrap();
        std::os::unix::fs::symlink("sub/f", d.join("link")).unwrap();

        set_mode(&d, 0o750, true).unwrap();
        assert_eq!(ownership(&d.join("sub/f")).unwrap().mode, 0o750);
        assert_eq!(ownership(&d).unwrap().mode, 0o750);
        // the symlink target must not be changed through the link
        set_mode(&d.join("link"), 0o600, false).unwrap();
        assert_eq!(ownership(&d.join("sub/f")).unwrap().mode, 0o750);

        let o = ownership(&d).unwrap();
        assert!(o.user.is_some() || o.uid > 0);
        // chown to ourselves works without privileges
        set_owner(&d, Some(&o.uid.to_string()), None, false).unwrap();
        // chown to root fails for normal users; for root it succeeds - either is fine, but no panic
        let _ = set_owner(&d.join("sub/f"), Some("0"), None, false);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn runnable_programs_are_executable_elf_or_shebang() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("tg-runnable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mk = |name: &str, bytes: &[u8], mode: u32| {
            let p = d.join(name);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        assert!(is_runnable_program(&mk(
            "script.sh",
            b"#!/bin/sh\necho\n",
            0o755
        )));
        assert!(is_runnable_program(&mk("prog", b"\x7fELF\x02\x01", 0o700)));
        // not executable
        assert!(!is_runnable_program(&mk(
            "noexec.sh",
            b"#!/bin/sh\n",
            0o644
        )));
        // executable bit but plain data
        assert!(!is_runnable_program(&mk("data.txt", b"hello", 0o755)));
        assert!(!is_runnable_program(&mk("empty", b"", 0o755)));
        // directories and missing paths
        assert!(!is_runnable_program(&d));
        assert!(!is_runnable_program(&d.join("missing")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_program_gives_a_clear_error() {
        let e = spawn_detached(&["definitely-not-a-program-xyz".to_string()]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("definitely-not-a-program-xyz"));
    }
}
