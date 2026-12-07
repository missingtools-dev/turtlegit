//! Administrator mode of a pane tab: where a tab's entries come from ([`ListSource`]) and the
//! pure decisions around it (routing, error texts, permission-denied detection, banner texts).
//!
//! The helper process itself lives in [`crate::admin`]; this module is what the pane code and the
//! UI build on. Nothing here talks to a toolkit.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::actions::ActionId;
use crate::admin::{
    AdminEntry, AdminError, AdminSession, EndReason, ErrorCode, RemoteError, SessionOptions,
    Summary as AdminSummary,
};
use crate::fileops::{FileOpError, OpSummary};
use crate::fsmodel::{self, EntryKind, FsEntry, FsError, ListOptions};
use crate::menu::MenuEntry;
use crate::opsupport::{FileFacts, Probe};

/// Shown once in the status bar when administrator mode cannot be offered at all.
pub const UNAVAILABLE_HINT: &str = "Administrator mode needs polkit/pkexec";

/// Text of the strip above the file table of an administrator tab. `Ctrl+Shift+U` is the
/// shortcut of the toggle action.
pub const MARKER_TEXT: &str =
    "ADMINISTRATOR  -  actions in this tab run as root  (click or Ctrl+Shift+U to leave)";

/// Text of the strip when the helper is gone (idle timeout, crash).
pub const ENDED_TEXT: &str = "Administrator session ended - click to renew";

/// Status text while the polkit password dialog is open.
pub const WAITING_TEXT: &str = "Waiting for authorisation...";

/// Where the entries of a tab come from.
#[derive(Debug, Clone, Default)]
pub enum ListSource {
    /// The local file system, read as the current user.
    #[default]
    Local,
    /// Read through the privileged helper of this tab.
    Admin(Arc<AdminSession>),
    /// Read from an SFTP server (see [`crate::sftp`]).
    Remote(Arc<crate::sftp::Session>),
    /// An archive shown like a folder tree, read only (see [`crate::archive::view`]).
    Archive(Arc<crate::archive::view::ArchiveView>),
}

impl ListSource {
    pub fn is_admin(&self) -> bool {
        matches!(self, ListSource::Admin(_))
    }

    pub fn session(&self) -> Option<&Arc<AdminSession>> {
        match self {
            ListSource::Admin(s) => Some(s),
            ListSource::Local | ListSource::Remote(_) | ListSource::Archive(_) => None,
        }
    }

    pub fn is_archive(&self) -> bool {
        matches!(self, ListSource::Archive(_))
    }

    pub fn archive(&self) -> Option<&Arc<crate::archive::view::ArchiveView>> {
        match self {
            ListSource::Archive(a) => Some(a),
            _ => None,
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, ListSource::Remote(_))
    }

    pub fn remote(&self) -> Option<&Arc<crate::sftp::Session>> {
        match self {
            ListSource::Remote(s) => Some(s),
            _ => None,
        }
    }

    /// True for an administrator tab whose helper is gone.
    pub fn is_ended(&self) -> bool {
        self.session().is_some_and(|s| !s.is_alive())
            || self.remote().is_some_and(|s| !s.client.is_alive())
    }

    /// The single listing path of the panes: sorted, filtered entries of `dir`. For an
    /// administrator tab this blocks on the helper, so call it from a worker thread there.
    pub fn list(&self, dir: &Path, opts: &ListOptions) -> Result<Vec<FsEntry>, FsError> {
        match self {
            ListSource::Local => fsmodel::list_dir(dir, opts),
            ListSource::Archive(a) => match a.children(dir) {
                Some(entries) => Ok(prepare_entries(entries, opts)),
                None => Err(FsError::NotFound(dir.to_path_buf())),
            },
            ListSource::Remote(s) => {
                let entries = crate::sftp::list::fs_entries(&s.client, dir)
                    .map_err(|e| crate::sftp::list::fs_error(dir, &e))?;
                Ok(prepare_entries(entries, opts))
            }
            ListSource::Admin(s) => {
                let entries = s
                    .list_fs_entries(dir)
                    .map_err(|e| fs_error_from_admin(dir, &e))?;
                Ok(prepare_entries(entries, opts))
            }
        }
    }
}

/// Apply the view options (hidden files, sort order) to entries that came from elsewhere.
pub fn prepare_entries(mut entries: Vec<FsEntry>, opts: &ListOptions) -> Vec<FsEntry> {
    if !opts.show_hidden {
        entries.retain(|e| !e.hidden);
    }
    fsmodel::sort_entries(&mut entries, opts);
    entries
}

/// A helper error as the error of a directory read.
pub fn fs_error_from_admin(path: &Path, e: &AdminError) -> FsError {
    if let AdminError::Remote(r) = e {
        match r.code {
            ErrorCode::NotFound => return FsError::NotFound(path.to_path_buf()),
            ErrorCode::PermissionDenied => return FsError::PermissionDenied(path.to_path_buf()),
            ErrorCode::NotADirectory => return FsError::NotADirectory(path.to_path_buf()),
            _ => {}
        }
    }
    FsError::Io {
        path: path.to_path_buf(),
        source: io::Error::other(describe_admin_error(e)),
    }
}

/// A helper error as the error of a file operation.
pub fn fileop_from_admin(e: AdminError) -> FileOpError {
    match e {
        AdminError::Cancelled => FileOpError::Cancelled,
        other => FileOpError::Other(describe_admin_error(&other)),
    }
}

/// The helper's operation summary in the shape the status windows use.
pub fn op_summary(s: AdminSummary) -> OpSummary {
    OpSummary {
        done: s.done as usize,
        skipped: s.skipped as usize,
        failed: s.failed,
    }
}

/// User-facing text for a failed administrator call.
pub fn describe_admin_error(e: &AdminError) -> String {
    match e {
        AdminError::AuthCancelled => "Authorisation cancelled".to_owned(),
        AdminError::NotAuthorized => "Not authorised to start the administrator helper".to_owned(),
        AdminError::NotInstalled { .. } | AdminError::Unavailable(_) => e.to_string(),
        AdminError::HelperGone(r) => match r {
            EndReason::Idle => "Administrator session ended after being idle".to_owned(),
            other => other.to_string(),
        },
        AdminError::Remote(r) => r.message.clone(),
        other => other.to_string(),
    }
}

/// True when starting a new helper cannot work (no polkit, wrong installation) as opposed to the
/// user declining the password prompt.
pub fn is_unavailable_error(e: &AdminError) -> bool {
    matches!(
        e,
        AdminError::NotInstalled { .. } | AdminError::Unavailable(_) | AdminError::Spawn(_)
    )
}

/// Which session a transfer runs through: the source pane's when it is an administrator tab,
/// else the destination pane's, else none (plain local copy).
pub fn route_transfer<T>(source: Option<T>, dest: Option<T>) -> Option<T> {
    source.or(dest)
}

/// Does a failure message of a file operation mean "not allowed" (so that administrator mode
/// could help)? Works on the text because the local operations report `io::Error` strings.
pub fn is_denied_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("permission denied")
        || m.contains("operation not permitted")
        || m.contains("(os error 13)")
        || m.contains("(os error 1)")
}

/// Do these failed items (path, message) include a permission problem?
pub fn any_denied(failed: &[(PathBuf, String)]) -> bool {
    failed.iter().any(|(_, why)| is_denied_message(why))
}

/// Is this directory-read error a "not allowed"?
pub fn is_denied_fs_error(e: &FsError) -> bool {
    match e {
        FsError::PermissionDenied(_) => true,
        FsError::Io { source, .. } => {
            matches!(source.raw_os_error(), Some(13) | Some(1))
        }
        _ => false,
    }
}

/// Session options of the application: the idle timeout can be shortened for tests with
/// `TURTLEGIT_ADMIN_IDLE_SECS` (debug builds only).
pub fn session_options() -> SessionOptions {
    let mut o = SessionOptions::default();
    if cfg!(debug_assertions) {
        if let Some(n) = std::env::var("TURTLEGIT_ADMIN_IDLE_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
        {
            o.idle_timeout = Some(Duration::from_secs(n));
        }
    }
    o
}

/// Banner state of a pane for the UI: 0 normal tab, 1 administrator tab, 2 administrator tab
/// whose helper is gone.
pub fn banner_state(source: &ListSource) -> i32 {
    match source {
        ListSource::Local => 0,
        // 6 = an archive shown like a folder
        ListSource::Archive(_) => 6,
        // 4 = connected SFTP tab, 5 = its connection is gone
        ListSource::Remote(_) if source.is_ended() => 5,
        ListSource::Remote(_) => 4,
        s if s.is_ended() => 2,
        _ => 1,
    }
}

/// Title of the delete dialog of an administrator tab (always permanent).
pub const DELETE_ADMIN_CAPTION: &str = "Delete permanently as administrator";

/// Heading of the delete dialog of an administrator tab.
pub fn delete_admin_heading(what: &str) -> String {
    format!("Delete {what} permanently as administrator? There is no trash and no undo.")
}

/// The folder a failed read was denied for.
pub fn denied_path(e: &FsError) -> Option<&Path> {
    match e {
        FsError::PermissionDenied(p) => Some(p),
        FsError::Io { path, source } if matches!(source.raw_os_error(), Some(13) | Some(1)) => {
            Some(path)
        }
        _ => None,
    }
}

/// First line of the card offered after a denied operation (`what` names the operation).
pub fn retry_question(what: &str) -> String {
    format!("Permission denied: {what}")
}

/// Question of the card offered when entering a folder is denied.
pub fn open_as_admin_question(dir: &Path) -> String {
    format!(
        "Permission denied: {}\nOpen this tab as administrator?",
        dir.display()
    )
}

// ------------------------------------------------------------ helper-backed checks --

/// Is this entry a folder (or a link to one)?
pub fn is_dir_entry(e: &AdminEntry) -> bool {
    e.kind == EntryKind::Dir || (e.kind == EntryKind::Symlink && e.link_target_is_dir)
}

/// [`Probe`] of a path asked from the helper (for destination checks in the dialogs).
pub fn probe_via(session: &AdminSession, p: &Path) -> Probe {
    match session.stat(p) {
        Ok(e) if is_dir_entry(&e) => Probe::Dir,
        Ok(_) => Probe::NotDir,
        Err(_) => Probe::Missing,
    }
}

/// Owner for a new folder or file created by the helper: the invoking user when the parent
/// folder belongs to that user (so a tab in your own home does not fill with root-owned items),
/// else `None` (root, like the folder's other content).
pub fn owner_for_new(session: &AdminSession, parent: &Path) -> Option<(u32, u32)> {
    let info = session.info();
    match session.stat(parent) {
        Ok(e) if e.uid == info.invoker_uid => Some((info.invoker_uid, info.invoker_gid)),
        _ => None,
    }
}

/// `a/b/c` below `parent` through the helper: existing intermediate folders are reused, the last
/// one must be new. Returns the topmost component.
pub fn make_dir_nested_via(
    session: &AdminSession,
    parent: &Path,
    input: &str,
) -> Result<PathBuf, AdminError> {
    let parts = crate::opsupport::parse_nested_names(input)
        .map_err(|e| AdminError::Protocol(e.to_string()))?;
    let owner = owner_for_new(session, parent);
    let mut cur = parent.to_path_buf();
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate() {
        if i == last {
            session.make_dir(&cur, part, owner)?;
        } else {
            match session.stat(&cur.join(part)) {
                Ok(e) if is_dir_entry(&e) => {}
                Ok(_) => {
                    return Err(AdminError::Remote(RemoteError::new(
                        ErrorCode::Exists,
                        format!("{} exists and is not a folder", cur.join(part).display()),
                    )))
                }
                Err(_) => {
                    session.make_dir(&cur, part, owner)?;
                }
            }
        }
        cur = cur.join(part);
    }
    Ok(parent.join(&parts[0]))
}

/// Facts about an entry for the "already exists" window.
pub fn facts_of_entry(dir: &Path, e: &AdminEntry) -> FileFacts {
    FileFacts {
        path: dir.join(&e.name),
        name: e.name.to_string_lossy().into_owned(),
        is_dir: is_dir_entry(e),
        size: e.size,
        modified: e.modified,
    }
}

/// `name.ext` -> `name (copy).ext`, `name (copy 2).ext`, ... the first that `taken` does not
/// know (the same scheme as `fileops::free_name`, for folders this process cannot read).
pub fn suggest_free_name(name: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let dot = name.rfind('.').filter(|&i| i > 0);
    let (stem, ext) = match dot {
        Some(i) => name.split_at(i),
        None => (name, ""),
    };
    for n in 1u32.. {
        let cand = if n == 1 {
            format!("{stem} (copy){ext}")
        } else {
            format!("{stem} (copy {n}){ext}")
        };
        if !taken(&cand) {
            return cand;
        }
    }
    unreachable!("u32 range exhausted")
}

// ------------------------------------------------------------- properties --

/// Everything the Properties dialog shows about an entry the helper reported.
pub fn path_info_via(
    dir_of: &Path,
    name: &std::ffi::OsStr,
    e: &AdminEntry,
) -> crate::props::PathInfo {
    let full = dir_of.join(name);
    let is_symlink = e.kind == EntryKind::Symlink;
    crate::props::PathInfo {
        name: name.to_string_lossy().into_owned(),
        full_path: full.display().to_string(),
        kind: match e.kind {
            EntryKind::Dir => "Directory",
            EntryKind::File => "Regular file",
            EntryKind::Symlink => "Symbolic link",
            EntryKind::Other => "Other",
        },
        is_dir: e.kind == EntryKind::Dir,
        is_symlink,
        link_target: e
            .symlink_target
            .as_ref()
            .map(|t| t.display().to_string())
            .filter(|_| is_symlink),
        size: e.size,
        modified: e.modified,
        created: None,
    }
}

/// Name of account `id` (or the number when unknown).
pub fn account_name(list: &[crate::admin::Account], id: u32) -> String {
    list.iter()
        .find(|a| a.id == id)
        .map_or_else(|| id.to_string(), |a| a.name.clone())
}

/// Id of the account called `name` (a plain number is taken as the id itself).
pub fn account_id(list: &[crate::admin::Account], name: &str) -> Option<u32> {
    list.iter()
        .find(|a| a.name == name)
        .map(|a| a.id)
        .or_else(|| name.trim().parse().ok())
}

/// Apply the owner / group / mode of a Properties plan through the helper (owner first: `chown`
/// clears setuid/setgid bits, so the mode comes last).
pub fn apply_plan_via(
    session: &AdminSession,
    path: &Path,
    plan: &crate::props::ApplyPlan,
    recursive: bool,
    users: &[crate::admin::Account],
    groups: &[crate::admin::Account],
) -> Result<(), String> {
    let failures = |s: AdminSummary| -> Result<(), String> {
        match s.failed.first() {
            None => Ok(()),
            Some((p, why)) => Err(format!("{}: {why}", p.display())),
        }
    };
    if plan.user.is_some() || plan.group.is_some() {
        let uid = match &plan.user {
            Some(n) => Some(account_id(users, n).ok_or_else(|| format!("Unknown user {n}"))?),
            None => None,
        };
        let gid = match &plan.group {
            Some(n) => Some(account_id(groups, n).ok_or_else(|| format!("Unknown group {n}"))?),
            None => None,
        };
        session
            .chown(path, uid, gid, recursive, false)
            .map_err(|e| format!("Could not change owner/group: {}", describe_admin_error(&e)))
            .and_then(failures)?;
    }
    if let Some(mode) = plan.mode {
        session
            .chmod(path, mode, recursive, false)
            .map_err(|e| format!("Could not change permissions: {}", describe_admin_error(&e)))
            .and_then(failures)?;
    }
    Ok(())
}

// ------------------------------------------------------------------- menus --

/// Remove every git entry (items `git.*` and the "TurtleGIT" submenu) from a context menu: the
/// helper does not run git, so an administrator tab offers none.
pub fn strip_git(tree: Vec<MenuEntry>) -> Vec<MenuEntry> {
    let mut out: Vec<MenuEntry> = Vec::new();
    for e in tree {
        match e {
            MenuEntry::Item { action, .. } if action.0.starts_with("git.") => {}
            MenuEntry::Submenu { label, .. } if label == "TurtleGIT" => {}
            MenuEntry::Submenu { label, entries } => {
                let entries = strip_git(entries);
                if !entries.is_empty() {
                    out.push(MenuEntry::Submenu { label, entries });
                }
            }
            other => out.push(other),
        }
    }
    // tidy separators: none first, none doubled, none last
    let mut tidy: Vec<MenuEntry> = Vec::new();
    for e in out {
        let sep = matches!(e, MenuEntry::Separator);
        if sep && matches!(tidy.last(), None | Some(MenuEntry::Separator)) {
            continue;
        }
        tidy.push(e);
    }
    while matches!(tidy.last(), Some(MenuEntry::Separator)) {
        tidy.pop();
    }
    tidy
}

/// True for an action id that belongs to the git features.
pub fn is_git_action(id: &ActionId) -> bool {
    id.0.starts_with("git.")
}

// -------------------------------------------------------------- temp copies --

/// A private temporary folder holding one local copy of a file read through the helper (for the
/// viewer and the editor). Mode 0700 folder, removed with the value.
#[derive(Debug)]
pub struct TempCopy {
    dir: PathBuf,
    file: PathBuf,
}

impl TempCopy {
    /// Create the folder; `name` is the file's name (only its last component is used).
    pub fn create(name: &str) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let safe: String = name
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty() && *n != "." && *n != "..")
            .unwrap_or("file")
            .to_owned();
        let dir = base.join(format!(
            "turtlegit-admin-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self {
            file: dir.join(safe),
            dir,
        })
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Keep the folder (and the edited file) after drop, e.g. when a write-back failed.
    pub fn keep(self) -> PathBuf {
        let dir = self.dir.clone();
        std::mem::forget(self);
        dir
    }
}

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_names_follow_the_copy_scheme() {
        assert_eq!(suggest_free_name("a.txt", &|_| false), "a (copy).txt");
        assert_eq!(
            suggest_free_name("a.txt", &|n| n == "a (copy).txt"),
            "a (copy 2).txt"
        );
        assert_eq!(suggest_free_name("noext", &|_| false), "noext (copy)");
        assert_eq!(suggest_free_name(".rc", &|_| false), ".rc (copy)");
    }

    #[test]
    fn git_entries_are_stripped_from_menus() {
        let tree = vec![
            MenuEntry::item("Open", ActionId("file.open")),
            MenuEntry::Separator,
            MenuEntry::submenu(
                "TurtleGIT",
                vec![MenuEntry::item("Log", ActionId("git.log"))],
            ),
            MenuEntry::Separator,
            MenuEntry::item("Properties", ActionId("file.properties")),
            MenuEntry::item("Clone", ActionId("git.clone")),
            MenuEntry::Separator,
        ];
        let out = strip_git(tree);
        let labels: Vec<String> = out
            .iter()
            .map(|e| match e {
                MenuEntry::Item { label, .. } => label.clone(),
                MenuEntry::Submenu { label, .. } => label.clone(),
                MenuEntry::Separator => "-".into(),
            })
            .collect();
        assert_eq!(labels, ["Open", "-", "Properties"]);
        assert!(is_git_action(&ActionId("git.log")));
        assert!(!is_git_action(&ActionId("file.copy")));
    }

    #[test]
    fn temp_copy_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempCopy::create("/etc/../shadow").unwrap();
        let dir = t.path().parent().unwrap().to_path_buf();
        assert_eq!(t.path().file_name().unwrap(), "shadow");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(t.path(), "x").unwrap();
        drop(t);
        assert!(!dir.exists());
        let t = TempCopy::create("..").unwrap();
        assert_eq!(t.path().file_name().unwrap(), "file");
    }

    #[test]
    fn transfer_routing_prefers_the_source() {
        assert_eq!(route_transfer(Some(1), Some(2)), Some(1));
        assert_eq!(route_transfer(None, Some(2)), Some(2));
        assert_eq!(route_transfer(Some(1), None), Some(1));
        assert_eq!(route_transfer::<i32>(None, None), None);
    }

    #[test]
    fn denied_messages() {
        assert!(is_denied_message("/x/y: Permission denied (os error 13)"));
        assert!(is_denied_message("Operation not permitted (os error 1)"));
        assert!(!is_denied_message("No such file or directory (os error 2)"));
        assert!(!is_denied_message("disk full"));
        assert!(any_denied(&[
            (PathBuf::from("/a"), "no space".into()),
            (PathBuf::from("/b"), "Permission denied".into())
        ]));
        assert!(!any_denied(&[]));
    }

    #[test]
    fn denied_paths() {
        let p = FsError::PermissionDenied("/root".into());
        assert_eq!(denied_path(&p), Some(Path::new("/root")));
        assert_eq!(denied_path(&FsError::NotFound("/x".into())), None);
        assert!(retry_question("Copy").contains("Copy"));
    }

    #[test]
    fn denied_fs_errors() {
        assert!(is_denied_fs_error(&FsError::PermissionDenied("/x".into())));
        assert!(is_denied_fs_error(&FsError::Io {
            path: "/x".into(),
            source: io::Error::from_raw_os_error(13)
        }));
        assert!(!is_denied_fs_error(&FsError::NotFound("/x".into())));
    }

    #[test]
    fn admin_error_texts() {
        assert_eq!(
            describe_admin_error(&AdminError::AuthCancelled),
            "Authorisation cancelled"
        );
        let r = AdminError::Remote(RemoteError::new(ErrorCode::NotFound, "gone"));
        assert_eq!(describe_admin_error(&r), "gone");
        assert!(matches!(
            fs_error_from_admin(Path::new("/p"), &r),
            FsError::NotFound(_)
        ));
        let d = AdminError::Remote(RemoteError::new(ErrorCode::PermissionDenied, "no"));
        assert!(is_denied_fs_error(&fs_error_from_admin(
            Path::new("/p"),
            &d
        )));
        assert!(describe_admin_error(&AdminError::HelperGone(EndReason::Idle)).contains("idle"));
        assert!(is_unavailable_error(&AdminError::Unavailable("x".into())));
        assert!(!is_unavailable_error(&AdminError::AuthCancelled));
        assert!(matches!(
            fileop_from_admin(AdminError::Cancelled),
            FileOpError::Cancelled
        ));
    }

    #[test]
    fn prepare_filters_hidden_and_sorts() {
        let mk = |n: &str| FsEntry {
            hidden: n.starts_with('.'),
            name: n.to_owned(),
            path: PathBuf::from("/d").join(n),
            kind: fsmodel::EntryKind::File,
            link_target_is_dir: false,
            link_broken: false,
            symlink_target: None,
            size: 1,
            modified: None,
            mode: 0o644,
        };
        let list = vec![mk("b"), mk(".h"), mk("a")];
        let shown = prepare_entries(list.clone(), &ListOptions::default());
        assert_eq!(
            shown.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let all = prepare_entries(
            list,
            &ListOptions {
                show_hidden: true,
                ..ListOptions::default()
            },
        );
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn banner_states_and_texts() {
        assert_eq!(banner_state(&ListSource::Local), 0);
        assert!(!ListSource::Local.is_admin());
        assert!(MARKER_TEXT.starts_with("ADMINISTRATOR"));
        assert!(delete_admin_heading("3 items").contains("permanently as administrator"));
        assert!(open_as_admin_question(Path::new("/root")).contains("/root"));
    }

    #[test]
    fn summary_converts() {
        let s = op_summary(AdminSummary {
            done: 2,
            skipped: 1,
            failed: vec![(PathBuf::from("/x"), "m".into())],
        });
        assert_eq!((s.done, s.skipped, s.failed.len()), (2, 1, 1));
    }

    #[test]
    fn account_lookup() {
        use crate::admin::Account;
        let list = vec![
            Account {
                id: 0,
                name: "root".into(),
            },
            Account {
                id: 1000,
                name: "me".into(),
            },
        ];
        assert_eq!(account_name(&list, 1000), "me");
        assert_eq!(account_name(&list, 4242), "4242");
        assert_eq!(account_id(&list, "root"), Some(0));
        assert_eq!(account_id(&list, "4242"), Some(4242));
        assert_eq!(account_id(&list, "nobody-here"), None);
    }
}
