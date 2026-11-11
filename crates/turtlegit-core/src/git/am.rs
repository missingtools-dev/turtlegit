//! Applying a mailbox patch series (`git am`): starting it and interpreting how it ended.
//!
//! Continue / skip / abort of a stopped `am` are the generic operation commands of
//! [`super::operations`] (`op_command(.., Operation::Am, ..)`); this module only adds what is
//! specific to *starting* one: the command ([`am_command`]), the file list typed by the user
//! ([`parse_file_list`], [`check_files`]) and the interpretation of the result
//! ([`classify_start`]).
//!
//! # How `git am` stops
//! * Without `--3way` a patch that does not apply leaves **no** unmerged paths: the working tree
//!   is untouched and `rebase-apply/` records the stop. The only ways on are to fix the tree by
//!   hand and continue, to skip the patch or to abort. With `--3way` git falls back to a three-way
//!   merge, which leaves ordinary conflicts (resolve them, then continue). `--3way` first tries a
//!   plain apply, so it is the better default.
//! * The sides are the same as in a rebase: "ours" is the branch being extended, "theirs" is the
//!   patch (see [`super::conflict::ConflictContext::swapped`]).

use std::path::{Path, PathBuf};

use super::conflict::{ConflictError, ConflictRepo};
use super::operations::{op_name, OpOutcome, OpProgress};
use super::repo::Operation;
use super::{GitCommand, GitOutput};
use crate::tasks::TaskContext;

/// What to apply and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmSpec {
    /// Mailbox files (`git format-patch` output, an mbox) or a maildir, applied in this order.
    pub files: Vec<PathBuf>,
    /// `--3way`: fall back to a three-way merge when a patch does not apply cleanly.
    pub three_way: bool,
    /// `--signoff`: add a Signed-off-by trailer of the committer.
    pub signoff: bool,
}

impl Default for AmSpec {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            three_way: true,
            signoff: false,
        }
    }
}

/// One path per line; blank lines are ignored, surrounding spaces and one pair of quotes
/// (as pasted from a shell) are removed.
pub fn parse_file_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .map(|l| {
            let q = |c: char| l.len() >= 2 && l.starts_with(c) && l.ends_with(c);
            if q('"') || q('\'') {
                &l[1..l.len() - 1]
            } else {
                l
            }
        })
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Whether a selected file looks like a mailbox patch by its name (`.patch`, `.mbox`, `.eml`),
/// used to prefill the dialog from the pane selection.
pub fn looks_like_patch_name(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "patch" | "mbox" | "eml"))
}

/// Make every path absolute (relative ones against `base`) and check it exists.
pub fn check_files(files: &[PathBuf], base: &Path) -> Result<Vec<PathBuf>, String> {
    if files.is_empty() {
        return Err("Please enter the patch file(s) to apply.".into());
    }
    files
        .iter()
        .map(|f| {
            let abs = if f.is_absolute() {
                f.clone()
            } else {
                base.join(f)
            };
            if abs.exists() {
                Ok(abs)
            } else {
                Err(format!("'{}' does not exist.", f.display()))
            }
        })
        .collect()
}

/// `git am [--3way] [--signoff] -- <files>` in the working tree `root`. The files must be
/// absolute (see [`check_files`]); an empty list is refused (git would read stdin).
pub fn am_command(root: &Path, spec: &AmSpec) -> Result<GitCommand, String> {
    if spec.files.is_empty() {
        return Err("No patch file given.".into());
    }
    let mut args: Vec<std::ffi::OsString> = vec!["am".into()];
    if spec.three_way {
        args.push("--3way".into());
    }
    if spec.signoff {
        args.push("--signoff".into());
    }
    args.push("--".into());
    args.extend(spec.files.iter().map(|f| f.as_os_str().to_owned()));
    // am never opens an editor unless asked, but a hook might: stay terminal-less.
    Ok(GitCommand::new(args).cwd(root).env("GIT_EDITOR", "true"))
}

/// Run [`am_command`] with the repository's environment. A non-zero exit is normal when a patch
/// stops the series. Blocking.
pub fn execute_am(
    repo: &ConflictRepo,
    spec: &AmSpec,
    ctx: Option<&TaskContext>,
) -> Result<GitOutput, ConflictError> {
    let cmd = am_command(&repo.root, spec).map_err(ConflictError::Parse)?;
    let mut run = repo.command(cmd.args.clone());
    run.env.extend(cmd.env);
    Ok(repo.git().run(&run, ctx)?)
}

/// `git diff --cached --quiet`: exit status 1 means staged changes exist, which `git am`
/// refuses ("Dirty index") - after it already created its state directory, see [`quit_command`].
pub fn staged_check_command(root: &Path) -> GitCommand {
    GitCommand::new(["diff", "--cached", "--quiet", "--exit-code"]).cwd(root)
}

/// Whether the index holds staged changes (blocking).
pub fn has_staged_changes(
    repo: &ConflictRepo,
    ctx: Option<&TaskContext>,
) -> Result<bool, ConflictError> {
    let out = repo.git().run(
        &{
            let mut c = repo.command(staged_check_command(&repo.root).args);
            c.cwd = Some(repo.root.clone());
            c
        },
        ctx,
    )?;
    Ok(!out.success())
}

/// `git am --quit`: forget a stopped am without touching HEAD, index or working tree (unlike
/// `--abort`, which resets them). Used to clear the empty state a refused start leaves behind.
pub fn quit_command(root: &Path) -> GitCommand {
    GitCommand::new(["am", "--quit"]).cwd(root)
}

/// A start that was refused before any patch was applied but left an am state directory
/// behind (git does this for "Dirty index"): clear it with [`quit_command`], never with abort.
pub fn leftover_state(ok: bool, log: &str, op_after: Option<Operation>) -> bool {
    !ok && op_after == Some(Operation::Am) && count_applied(log) == 0 && log.contains("Dirty index")
}

/// Number of patches git reported as applied (`Applying: <subject>` lines).
pub fn count_applied(log: &str) -> usize {
    log.lines()
        .filter(|l| l.trim_start().starts_with("Applying: "))
        .count()
}

/// The most useful line of a failed `am` for the user, with a hint for the common causes.
pub fn failure_hint(log: &str) -> Option<String> {
    let has = |s: &str| log.contains(s);
    let hint = if has("Patch format detection failed") {
        "The file is not a mailbox patch (as made by 'git format-patch'). A plain 'git diff' \
         file cannot be applied with am."
    } else if has("Dirty index") {
        "The index has staged changes: commit or stash them first."
    } else if has("previous rebase directory") {
        "An earlier am/rebase is still recorded in this repository: continue or abort it first."
    } else if has("Patch failed at") || has("patch does not apply") {
        "The patch does not apply to the current files."
    } else if has("Patch is empty") {
        "The patch is empty (already applied?). Skip it."
    } else if has("could not build fake ancestor") || has("sha1 information is lacking") {
        "The 3-way merge needs the files the patch was made against, which this repository lacks."
    } else {
        return log
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with("error:") || l.starts_with("fatal:"))
            .map(str::to_string);
    };
    Some(hint.to_string())
}

/// Interpret the state after [`am_command`]: `ok` = exit status 0, `op_after` the operation still
/// in progress, `conflicts_after` the unmerged paths, `log` the command output.
pub fn classify_start(
    ok: bool,
    log: &str,
    op_after: Option<Operation>,
    conflicts_after: usize,
    progress: Option<OpProgress>,
) -> OpOutcome {
    let applied = count_applied(log);
    let plural = |n: usize| if n == 1 { "patch" } else { "patches" };
    if ok && op_after.is_none() {
        return OpOutcome::Done(format!("Applied {applied} {}.", plural(applied)));
    }
    if op_after == Some(Operation::Am) {
        let at = progress
            .map(|p| format!(" at patch {p}"))
            .unwrap_or_default();
        let msg = if conflicts_after > 0 {
            format!(
                "The {} stopped{at}: {conflicts_after} file{} in conflict. Resolve and continue, \
                 skip the patch or abort.",
                op_name(Operation::Am),
                if conflicts_after == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "The {} stopped{at}: the patch does not apply cleanly and left no conflicts to \
                 resolve. Fix the files by hand and continue, skip the patch, or abort (and apply \
                 again with the 3-way option).",
                op_name(Operation::Am)
            )
        };
        return OpOutcome::Stopped(msg);
    }
    let why = failure_hint(log).unwrap_or_else(|| "See the git output for details.".into());
    OpOutcome::Failed(format!("Applying the patches failed. {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::conflict::{self, ConflictKind, Side};
    use crate::git::operations::{self, execute, load_snapshot, OpAction};
    use crate::git::repo;
    use crate::git::testutil::{hermetic_env, TestRepo};
    use crate::git::GitService;

    fn crepo(t: &TestRepo) -> ConflictRepo {
        ConflictRepo::new(GitService::new(), t.path(), t.path().join(".git"))
            .with_env(hermetic_env(&t.home()))
    }

    fn lines(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    /// main: base commit with `f.txt`. branch `feat`: three commits (one change each: line 2,
    /// line 15, line 28 of 30, far enough apart that their context never overlaps) exported as `0001-..`, `0002-..`, `0003-..` into `<base>/patches`.
    /// Afterwards HEAD is back on `main`, which is returned still at the base commit.
    fn series() -> (TestRepo, PathBuf, Vec<PathBuf>) {
        let t = TestRepo::new();
        t.write("f.txt", &lines(30));
        t.commit_all("base");
        t.git(&["checkout", "-q", "-b", "feat"]);
        for (n, what) in [(2, "two"), (15, "five"), (28, "eight")] {
            let c = std::fs::read_to_string(t.path().join("f.txt")).unwrap();
            t.write(
                "f.txt",
                &c.replace(&format!("line {n}\n"), &format!("patched {what}\n")),
            );
            t.commit_all(&format!("Change {what}"));
        }
        let dir = t.sibling("patches");
        std::fs::create_dir_all(&dir).unwrap();
        t.git(&["format-patch", "-q", "-3", "-o", dir.to_str().unwrap()]);
        t.git(&["checkout", "-q", "main"]);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        assert_eq!(files.len(), 3);
        (t, dir, files)
    }

    fn spec(files: &[PathBuf], three_way: bool) -> AmSpec {
        AmSpec {
            files: files.to_vec(),
            three_way,
            signoff: false,
        }
    }

    fn state(t: &TestRepo) -> Option<Operation> {
        repo::detect_operation(&t.path().join(".git"))
    }

    fn subjects(t: &TestRepo) -> Vec<String> {
        t.git(&["log", "--format=%s"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn read(t: &TestRepo, f: &str) -> String {
        std::fs::read_to_string(t.path().join(f)).unwrap()
    }

    /// main changes line 15 so the second patch conflicts.
    fn make_second_conflict(t: &TestRepo) {
        let c = read(t, "f.txt").replace("line 15\n", "main five\n");
        t.write("f.txt", &c);
        t.commit_all("Main changes five");
    }

    // ---- pure helpers -------------------------------------------------------------------

    #[test]
    fn file_list_parsing_and_checking() {
        assert_eq!(
            parse_file_list("  a.patch \n\n\"b c.patch\"\n'd.mbox'\n"),
            vec![
                PathBuf::from("a.patch"),
                PathBuf::from("b c.patch"),
                PathBuf::from("d.mbox")
            ]
        );
        assert!(parse_file_list(" \n\n").is_empty());
        let t = TestRepo::new();
        t.write("x.patch", "");
        let ok = check_files(&parse_file_list("x.patch"), t.path()).unwrap();
        assert_eq!(ok, vec![t.path().join("x.patch")]);
        assert!(looks_like_patch_name(&t.path().join("x.patch")));
        assert!(!looks_like_patch_name(&t.path().join("missing.patch")));
        t.write("y.txt", "");
        assert!(!looks_like_patch_name(&t.path().join("y.txt")));
        assert!(check_files(&[], t.path()).is_err());
        assert!(check_files(&parse_file_list("nope.patch"), t.path())
            .unwrap_err()
            .contains("nope.patch"));
    }

    #[test]
    fn command_line() {
        let root = Path::new("/r");
        let c = am_command(
            root,
            &AmSpec {
                files: vec!["/p/1.patch".into(), "/p/2 x.patch".into()],
                three_way: true,
                signoff: true,
            },
        )
        .unwrap();
        assert_eq!(
            c.display_args(),
            "am --3way --signoff -- /p/1.patch /p/2 x.patch"
        );
        let c = am_command(root, &spec(&["/p/1.patch".into()], false)).unwrap();
        assert_eq!(c.display_args(), "am -- /p/1.patch");
        assert!(am_command(root, &AmSpec::default()).is_err());
    }

    #[test]
    fn counting_and_hints() {
        let log = "Applying: One\nApplying: Two\nerror: patch failed: f:1\n";
        assert_eq!(count_applied(log), 2);
        assert!(
            failure_hint("fatal: Dirty index: cannot apply patches (dirty: f)")
                .unwrap()
                .contains("staged")
        );
        assert!(failure_hint("Patch format detection failed.")
            .unwrap()
            .contains("not a mailbox"));
        assert_eq!(
            failure_hint("x\nfatal: something odd\n").as_deref(),
            Some("fatal: something odd")
        );
        assert_eq!(failure_hint("nothing"), None);
    }

    #[test]
    fn classification() {
        let done = classify_start(true, "Applying: A\nApplying: B\n", None, 0, None);
        assert_eq!(done, OpOutcome::Done("Applied 2 patches.".into()));
        let one = classify_start(true, "Applying: A\n", None, 0, None);
        assert_eq!(one, OpOutcome::Done("Applied 1 patch.".into()));
        let p = Some(OpProgress {
            current: 2,
            total: 3,
        });
        match classify_start(false, "", Some(Operation::Am), 1, p) {
            OpOutcome::Stopped(m) => assert!(m.contains("2/3") && m.contains("1 file in conflict")),
            o => panic!("{o:?}"),
        }
        match classify_start(false, "", Some(Operation::Am), 0, p) {
            OpOutcome::Stopped(m) => assert!(m.contains("does not apply cleanly")),
            o => panic!("{o:?}"),
        }
        assert!(matches!(
            classify_start(false, "Patch format detection failed.", None, 0, None),
            OpOutcome::Failed(m) if m.contains("not a mailbox")
        ));
    }

    // ---- real `git am` -------------------------------------------------------------------

    #[test]
    fn clean_series_applies_in_order() {
        let (t, _dir, files) = series();
        let r = crepo(&t);
        let out = execute_am(&r, &spec(&files, true), None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(state(&t), None);
        assert_eq!(
            subjects(&t),
            ["Change eight", "Change five", "Change two", "base"]
        );
        assert_eq!(count_applied(&out.stdout_str()), 3);
        assert!(read(&t, "f.txt").contains("patched eight"));
        let after = classify_start(true, &out.stdout_str(), None, 0, None);
        assert_eq!(after, OpOutcome::Done("Applied 3 patches.".into()));
    }

    #[test]
    fn single_mbox_with_the_whole_series() {
        let (t, dir, _files) = series();
        t.git(&["checkout", "-q", "feat"]);
        let mbox = t.git(&["format-patch", "--stdout", "-3"]);
        t.git(&["checkout", "-q", "main"]);
        let path = dir.join("all.mbox");
        std::fs::write(&path, mbox).unwrap();
        let out = execute_am(&crepo(&t), &spec(&[path], false), None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(subjects(&t).len(), 4);
    }

    #[test]
    fn signoff_is_added() {
        let (t, _dir, files) = series();
        let mut s = spec(&files[..1], true);
        s.signoff = true;
        assert!(execute_am(&crepo(&t), &s, None).unwrap().success());
        assert!(t
            .git(&["log", "-1", "--format=%B"])
            .contains("Signed-off-by: Test Committer"));
    }

    #[test]
    fn conflict_without_three_way_leaves_no_unmerged_paths() {
        let (t, _dir, files) = series();
        make_second_conflict(&t);
        let r = crepo(&t);
        let before = t.git(&["rev-parse", "HEAD"]);
        let out = execute_am(&r, &spec(&files, false), None).unwrap();
        assert!(!out.success());
        assert_eq!(state(&t), Some(Operation::Am));
        // patch 1 was applied, patch 2 stopped the series
        assert_eq!(subjects(&t)[..2], ["Change two", "Main changes five"]);
        assert!(conflict::list_conflicts(&r, None).unwrap().is_empty());
        let snap = load_snapshot(&r, None).unwrap();
        assert_eq!(snap.operation(), Some(Operation::Am));
        assert_eq!(
            snap.progress,
            Some(OpProgress {
                current: 2,
                total: 3
            })
        );
        let banner = operations::banner(&snap.context, snap.progress).unwrap();
        assert!(
            banner.title.starts_with("APPLYING PATCH 2/3"),
            "{}",
            banner.title
        );
        let log = format!("{}{}", out.stdout_str(), out.stderr_str());
        match classify_start(false, &log, state(&t), 0, snap.progress) {
            OpOutcome::Stopped(m) => assert!(m.contains("does not apply cleanly"), "{m}"),
            o => panic!("{o:?}"),
        }
        // abort restores the state before the whole series
        let out = execute(&r, Operation::Am, OpAction::Abort, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(state(&t), None);
        assert_eq!(t.git(&["rev-parse", "HEAD"]), before);
        assert_eq!(subjects(&t)[0], "Main changes five");
    }

    #[test]
    fn three_way_conflict_resolve_and_continue() {
        let (t, _dir, files) = series();
        make_second_conflict(&t);
        let r = crepo(&t);
        let out = execute_am(&r, &spec(&files, true), None).unwrap();
        assert!(!out.success());
        assert_eq!(state(&t), Some(Operation::Am));
        let snap = load_snapshot(&r, None).unwrap();
        assert_eq!(snap.items.len(), 1);
        let f = &snap.items[0].file;
        assert_eq!(f.kind, ConflictKind::BothModified);
        // am swaps the sides like a rebase: "theirs" is the patch
        assert!(snap.context.swapped);
        // continue is refused while the conflict stands
        assert!(!execute(&r, Operation::Am, OpAction::Continue, None)
            .unwrap()
            .success());
        conflict::take_side(&r, Path::new("f.txt"), Side::Theirs, None).unwrap();
        assert!(load_snapshot(&r, None).unwrap().items.is_empty());
        let out = execute(&r, Operation::Am, OpAction::Continue, None).unwrap();
        assert!(out.success(), "{} {}", out.stdout_str(), out.stderr_str());
        // continues with patch 3 and finishes
        assert_eq!(state(&t), None);
        assert_eq!(
            subjects(&t)[..4],
            [
                "Change eight",
                "Change five",
                "Change two",
                "Main changes five"
            ]
        );
        assert!(read(&t, "f.txt").contains("patched five"));
        assert!(read(&t, "f.txt").contains("patched eight"));
    }

    #[test]
    fn skip_drops_the_conflicting_patch() {
        let (t, _dir, files) = series();
        make_second_conflict(&t);
        let r = crepo(&t);
        assert!(!execute_am(&r, &spec(&files, true), None).unwrap().success());
        let out = execute(&r, Operation::Am, OpAction::Skip, None).unwrap();
        assert!(out.success(), "{} {}", out.stdout_str(), out.stderr_str());
        assert_eq!(state(&t), None);
        let s = subjects(&t);
        assert_eq!(s[..3], ["Change eight", "Change two", "Main changes five"]);
        assert!(!s.contains(&"Change five".to_string()));
        assert!(read(&t, "f.txt").contains("main five"));
    }

    #[test]
    fn abort_after_three_way_conflict_restores_everything() {
        let (t, _dir, files) = series();
        make_second_conflict(&t);
        let r = crepo(&t);
        let before = t.git(&["rev-parse", "HEAD"]);
        assert!(!execute_am(&r, &spec(&files, true), None).unwrap().success());
        let out = execute(&r, Operation::Am, OpAction::Abort, None).unwrap();
        assert!(out.success(), "{}", out.stderr_str());
        assert_eq!(state(&t), None);
        assert_eq!(t.git(&["rev-parse", "HEAD"]), before);
        assert!(conflict::list_conflicts(&r, None).unwrap().is_empty());
        assert!(!read(&t, "f.txt").contains("<<<<"));
        assert_eq!(t.git(&["status", "--porcelain"]), "");
    }

    #[test]
    fn not_a_mailbox_file_fails_without_leaving_state() {
        let (t, dir, _files) = series();
        let plain = dir.join("plain.diff");
        std::fs::write(&plain, "this is not a patch\n").unwrap();
        let out = execute_am(&crepo(&t), &spec(&[plain], true), None).unwrap();
        assert!(!out.success());
        assert_eq!(state(&t), None);
        let log = format!("{}{}", out.stdout_str(), out.stderr_str());
        assert!(matches!(
            classify_start(false, &log, None, 0, None),
            OpOutcome::Failed(m) if m.contains("not a mailbox")
        ));
    }

    #[test]
    fn dirty_index_is_detected_and_the_leftover_state_quit_safely() {
        let (t, _dir, files) = series();
        let r = crepo(&t);
        assert!(!has_staged_changes(&r, None).unwrap());
        t.write("other.txt", "x\n");
        t.git(&["add", "other.txt"]);
        assert!(has_staged_changes(&r, None).unwrap());
        // git still refuses and leaves an am directory behind
        let out = execute_am(&r, &spec(&files, true), None).unwrap();
        assert!(!out.success());
        let log = format!("{}{}", out.stdout_str(), out.stderr_str());
        assert!(leftover_state(false, &log, state(&t)), "{log}");
        assert!(matches!(
            classify_start(false, &log, None, 0, None),
            OpOutcome::Failed(m) if m.contains("staged")
        ));
        // quit clears it and keeps the staged file (abort would reset it)
        let mut q = r.command(quit_command(&r.root).args);
        q.cwd = Some(r.root.clone());
        assert!(r.git().run(&q, None).unwrap().success());
        assert_eq!(state(&t), None);
        assert_eq!(t.git(&["status", "--porcelain"]), "A  other.txt\n");
        // and the series applies once the index is clean again
        t.git(&["commit", "-q", "-m", "other"]);
        assert!(execute_am(&r, &spec(&files, true), None).unwrap().success());
    }
}
