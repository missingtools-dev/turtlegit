//! An archive shown like a folder tree (read only): the flat entry list of an archive turned into
//! folders, and copying chosen entries out through a staging folder.
//!
//! The listing is read once (for tar.gz and solid formats that means reading the whole archive,
//! hence the callers load it on a worker thread); folder changes inside it are then instant.
//! Paths inside a view are absolute and `/` separated: `/` is the top, `/docs/a.txt` an entry.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::fsmodel::{EntryKind, FsEntry};

use super::{extract, list, ArchiveError, ArchiveKind, ExtractOptions, Result, Selection, Tools};

#[derive(Debug)]
pub struct ArchiveView {
    pub path: PathBuf,
    pub kind: ArchiveKind,
    tools: Tools,
    /// Folder (`/`, `/a`, `/a/b`) -> its entries.
    folders: HashMap<String, Vec<FsEntry>>,
}

/// What a copy out of an archive did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyOut {
    pub files: usize,
    /// Left alone because the name existed and overwriting was not asked for.
    pub skipped: usize,
}

fn fs_entry(name: &str, dir: &str, is_dir: bool, size: u64, mtime: Option<i64>) -> FsEntry {
    let path = if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    };
    FsEntry {
        name: name.to_string(),
        path: PathBuf::from(path),
        kind: if is_dir {
            EntryKind::Dir
        } else {
            EntryKind::File
        },
        link_target_is_dir: false,
        link_broken: false,
        symlink_target: None,
        size: if is_dir { 0 } else { size },
        modified: mtime
            .and_then(|t| u64::try_from(t).ok())
            .map(|t| UNIX_EPOCH + Duration::from_secs(t)),
        mode: 0,
        hidden: name.starts_with('.'),
    }
}

impl ArchiveView {
    /// Read the archive's entry list (can take a while for big compressed archives).
    pub fn open(path: &Path, kind: ArchiveKind, tools: &Tools) -> Result<Self> {
        let entries = list(path, kind, tools)?;
        Ok(Self::from_entries(path, kind, tools, &entries))
    }

    pub fn from_entries(
        path: &Path,
        kind: ArchiveKind,
        tools: &Tools,
        entries: &[super::ArchiveEntry],
    ) -> Self {
        // (folder, name) -> entry; folders that only exist as a prefix are made up
        let mut map: BTreeMap<(String, String), FsEntry> = BTreeMap::new();
        let mut put = |dir: String, e: FsEntry, explicit: bool| {
            let key = (dir, e.name.clone());
            if explicit || !map.contains_key(&key) {
                map.insert(key, e);
            }
        };
        for e in entries {
            let rel = e.path.trim_matches('/');
            if rel.is_empty() {
                continue;
            }
            let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
            let mut dir = "/".to_string();
            for (i, part) in parts.iter().enumerate() {
                let last = i + 1 == parts.len();
                if last {
                    put(
                        dir.clone(),
                        fs_entry(part, &dir, e.is_dir, e.size, e.mtime),
                        true,
                    );
                } else {
                    put(dir.clone(), fs_entry(part, &dir, true, 0, None), false);
                    dir = if dir == "/" {
                        format!("/{part}")
                    } else {
                        format!("{dir}/{part}")
                    };
                }
            }
        }
        let mut folders: HashMap<String, Vec<FsEntry>> = HashMap::new();
        folders.insert("/".into(), Vec::new());
        for ((dir, _), e) in map {
            if e.kind == EntryKind::Dir {
                folders
                    .entry(e.path.to_string_lossy().into_owned())
                    .or_default();
            }
            folders.entry(dir).or_default().push(e);
        }
        Self {
            path: path.to_path_buf(),
            kind,
            tools: tools.clone(),
            folders,
        }
    }

    /// The entries of the folder `dir` (`/` or `/a/b`), `None` when there is no such folder.
    pub fn children(&self, dir: &Path) -> Option<Vec<FsEntry>> {
        let key = dir.to_string_lossy();
        let key = if key.len() > 1 {
            key.trim_end_matches('/')
        } else {
            &key
        };
        self.folders.get(key).cloned()
    }

    pub fn has_folder(&self, dir: &Path) -> bool {
        self.children(dir).is_some()
    }

    /// Names (in `dest`) that copying `names` out would overwrite.
    pub fn clashes(&self, names: &[String], dest: &Path) -> Vec<String> {
        names
            .iter()
            .filter_map(|n| base_name(n))
            .filter(|b| fs::symlink_metadata(dest.join(b)).is_ok())
            .collect()
    }

    /// Copy the entries `names` (view paths such as `/docs/a.txt`; a folder takes its content)
    /// into the folder `dest`, each under its own name. The archive is read into a staging folder
    /// inside `dest` (same file system, so the final move is instant) that is removed afterwards.
    pub fn copy_out(
        &self,
        names: &[String],
        dest: &Path,
        overwrite: bool,
        cancel: &dyn Fn() -> bool,
        on_entry: &mut dyn FnMut(&str),
    ) -> Result<CopyOut> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let stage = dest.join(format!(
            ".turtlegit-extract-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&stage)
            .map_err(|e| ArchiveError::io(&format!("Cannot write to {}", dest.display()), e))?;
        let result = self.stage_and_move(names, dest, &stage, overwrite, cancel, on_entry);
        let _ = fs::remove_dir_all(&stage);
        result
    }

    fn stage_and_move(
        &self,
        names: &[String],
        dest: &Path,
        stage: &Path,
        overwrite: bool,
        cancel: &dyn Fn() -> bool,
        on_entry: &mut dyn FnMut(&str),
    ) -> Result<CopyOut> {
        let wanted: Vec<String> = names
            .iter()
            .map(|n| n.trim_matches('/').to_string())
            .filter(|n| !n.is_empty())
            .collect();
        if wanted.is_empty() {
            return Ok(CopyOut::default());
        }
        let opts = ExtractOptions {
            overwrite: true,
            tools: &self.tools,
            cancel,
        };
        let summary = extract(
            &self.path,
            self.kind,
            stage,
            &Selection::new(&wanted),
            &opts,
            on_entry,
        )?;
        let mut out = CopyOut {
            files: summary.files,
            skipped: summary.skipped,
        };
        for n in &wanted {
            let from = stage.join(n);
            let Some(base) = base_name(n) else { continue };
            if fs::symlink_metadata(&from).is_err() {
                continue; // refused or empty
            }
            let to = dest.join(&base);
            if fs::symlink_metadata(&to).is_ok() {
                if !overwrite {
                    out.skipped += 1;
                    continue;
                }
                let md = fs::symlink_metadata(&to)
                    .map_err(|e| ArchiveError::io(&format!("Cannot replace {base}"), e))?;
                if md.is_dir() {
                    fs::remove_dir_all(&to)
                } else {
                    fs::remove_file(&to)
                }
                .map_err(|e| ArchiveError::io(&format!("Cannot replace {base}"), e))?;
            }
            fs::rename(&from, &to)
                .map_err(|e| ArchiveError::io(&format!("Cannot move {base} into place"), e))?;
        }
        Ok(out)
    }
}

/// The last component of an entry path.
fn base_name(entry: &str) -> Option<String> {
    entry
        .trim_matches('/')
        .rsplit('/')
        .next()
        .filter(|b| !b.is_empty() && *b != "." && *b != "..")
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::super::ArchiveEntry;
    use super::*;

    fn e(path: &str, is_dir: bool, size: u64) -> ArchiveEntry {
        ArchiveEntry {
            path: path.into(),
            is_dir,
            size,
            mtime: Some(1_700_000_000),
        }
    }

    fn view() -> ArchiveView {
        ArchiveView::from_entries(
            Path::new("/x/a.zip"),
            ArchiveKind::Zip,
            &Tools::default(),
            &[
                e("top.txt", false, 5),
                e("docs/", true, 0),
                e("docs/a.txt", false, 10),
                // no explicit folder entries for these
                e("src/deep/main.rs", false, 20),
                e(".hidden", false, 1),
            ],
        )
    }

    fn names(v: &[FsEntry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn folders_are_built_even_without_folder_entries() {
        let v = view();
        let root = v.children(Path::new("/")).unwrap();
        let mut n = names(&root);
        n.sort_unstable();
        assert_eq!(n, [".hidden", "docs", "src", "top.txt"]);
        assert!(root.iter().find(|e| e.name == "src").unwrap().is_dir_like());
        assert!(root.iter().find(|e| e.name == ".hidden").unwrap().hidden);
        let src = v.children(Path::new("/src")).unwrap();
        assert_eq!(names(&src), ["deep"]);
        let deep = v.children(Path::new("/src/deep")).unwrap();
        assert_eq!(names(&deep), ["main.rs"]);
        assert_eq!(deep[0].path, Path::new("/src/deep/main.rs"));
        assert_eq!(deep[0].size, 20);
        assert!(deep[0].modified.is_some());
        assert!(v.children(Path::new("/nope")).is_none());
        assert!(v.has_folder(Path::new("/docs/")));
    }

    #[test]
    fn an_empty_folder_entry_is_a_folder() {
        let v = ArchiveView::from_entries(
            Path::new("/x/a.zip"),
            ArchiveKind::Zip,
            &Tools::default(),
            &[e("empty/", true, 0)],
        );
        assert_eq!(v.children(Path::new("/empty")).unwrap().len(), 0);
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-archview-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn packed(base: &Path) -> ArchiveView {
        let p = base.join("proj");
        fs::create_dir_all(p.join("sub/deep")).unwrap();
        fs::write(p.join("a.txt"), "alpha").unwrap();
        fs::write(p.join("sub/b.txt"), "beta").unwrap();
        fs::write(p.join("sub/deep/c.txt"), "gamma").unwrap();
        let out = base.join("p.zip");
        super::super::create(ArchiveKind::Zip, &[p], &out, &|| false, &mut |_| {}).unwrap();
        ArchiveView::open(&out, ArchiveKind::Zip, &Tools::default()).unwrap()
    }

    #[test]
    fn copy_out_puts_items_under_their_own_names() {
        let base = dir("copyout");
        let v = packed(&base);
        let dest = base.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let r = v
            .copy_out(
                &["/proj/a.txt".into(), "/proj/sub".into()],
                &dest,
                false,
                &|| false,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "alpha");
        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "beta");
        assert_eq!(
            fs::read_to_string(dest.join("sub/deep/c.txt")).unwrap(),
            "gamma"
        );
        assert_eq!(r.files, 3);
        assert_eq!(r.skipped, 0);
        // the staging folder is gone
        let left: Vec<_> = fs::read_dir(&dest)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
    }

    #[test]
    fn copy_out_keeps_existing_files_unless_overwriting() {
        let base = dir("clash");
        let v = packed(&base);
        let dest = base.join("dest");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("a.txt"), "mine").unwrap();
        let names = vec!["/proj/a.txt".to_string()];
        assert_eq!(v.clashes(&names, &dest), ["a.txt"]);
        let r = v
            .copy_out(&names, &dest, false, &|| false, &mut |_| {})
            .unwrap();
        assert_eq!(r.skipped, 1);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "mine");
        v.copy_out(&names, &dest, true, &|| false, &mut |_| {})
            .unwrap();
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "alpha");
    }

    #[test]
    fn copy_out_can_be_cancelled_and_leaves_nothing_behind() {
        let base = dir("cancel");
        let v = packed(&base);
        let dest = base.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let r = v.copy_out(&["/proj".into()], &dest, false, &|| true, &mut |_| {});
        assert!(matches!(r, Err(ArchiveError::Cancelled)), "{r:?}");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }
}
