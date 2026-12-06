//! Formats read through programs installed on the system: 7-Zip (7z, and RAR when `unrar` is
//! missing), `unrar`, and `tar` for tar.bz2 / tar.xz / tar.zst.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::{
    civil_to_unix, clean_name, ArchiveEntry, ArchiveError, ExtractOptions, ExtractSummary, Result,
    Selection, Tools,
};

fn need(tool: &Option<PathBuf>, what: &str, name: &'static str) -> Result<PathBuf> {
    tool.clone().ok_or_else(|| ArchiveError::MissingTool {
        what: what.to_string(),
        tool: name,
    })
}

fn output(cmd: &mut Command, what: &str) -> Result<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| ArchiveError::io(&format!("Cannot run {what}"), e))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(text)
    } else {
        Err(tool_failure(
            &String::from_utf8_lossy(&out.stderr),
            &text,
            what,
        ))
    }
}

/// The error for a failed tool run, with the tool's own message.
fn tool_failure(stderr: &str, stdout: &str, what: &str) -> ArchiveError {
    let all = format!("{stderr}\n{stdout}");
    let lower = all.to_lowercase();
    if lower.contains("wrong password")
        || lower.contains("enter password")
        || lower.contains("encrypted")
    {
        return ArchiveError::Encrypted;
    }
    let line = all
        .lines()
        .map(str::trim)
        .find(|l| {
            let l = l.to_lowercase();
            l.starts_with("error")
                || l.contains("cannot")
                || l.contains("can not")
                || l.contains("unsupported")
        })
        .or_else(|| all.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("it failed");
    ArchiveError::Failed(format!("{what}: {line}"))
}

/// Run `cmd` to the end, polling `cancel` (the child is killed when it fires).
fn run_cancellable(cmd: &mut Command, what: &str, cancel: &dyn Fn() -> bool) -> Result<()> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ArchiveError::io(&format!("Cannot run {what}"), e))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut err = String::new();
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut err);
                }
                return if status.success() {
                    Ok(())
                } else {
                    Err(tool_failure(&err, "", what))
                };
            }
            Ok(None) => {
                if cancel() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ArchiveError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(ArchiveError::io(&format!("Cannot wait for {what}"), e)),
        }
    }
}

/// Entries wanted by `sel`, from the listing: the exact names to hand to a tool.
fn wanted_names(entries: &[ArchiveEntry], sel: &Selection) -> Vec<String> {
    entries
        .iter()
        .filter(|e| sel.wants(&e.path))
        .map(|e| e.path.clone())
        .collect()
}

// ------------------------------------------------------------------- 7z ---

/// Parse `7z l -slt` output: records `Path = ...` after the `----------` line.
pub(super) fn parse_7z_slt(text: &str) -> Vec<ArchiveEntry> {
    let mut out = Vec::new();
    let mut lines = text.lines();
    // skip the archive's own properties
    for l in lines.by_ref() {
        if l.trim() == "----------" {
            break;
        }
    }
    let mut cur: Option<ArchiveEntry> = None;
    let flush = |cur: &mut Option<ArchiveEntry>, out: &mut Vec<ArchiveEntry>| {
        if let Some(e) = cur.take() {
            if !e.path.is_empty() {
                out.push(e);
            }
        }
    };
    for line in lines {
        let Some((key, value)) = line.split_once(" = ") else {
            if line.trim().is_empty() {
                flush(&mut cur, &mut out);
            }
            continue;
        };
        match key.trim() {
            "Path" => {
                flush(&mut cur, &mut out);
                cur = Some(ArchiveEntry {
                    path: clean_name(value),
                    is_dir: false,
                    size: 0,
                    mtime: None,
                });
            }
            "Folder" => {
                if let Some(e) = cur.as_mut() {
                    e.is_dir = value.trim() == "+";
                }
            }
            "Attributes" => {
                if let Some(e) = cur.as_mut() {
                    if value.trim_start().starts_with('D') {
                        e.is_dir = true;
                    }
                }
            }
            "Size" => {
                if let Some(e) = cur.as_mut() {
                    e.size = value.trim().parse().unwrap_or(0);
                }
            }
            "Modified" => {
                if let Some(e) = cur.as_mut() {
                    e.mtime = parse_stamp(value);
                }
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// `2026-12-06 01:33:12` (anything after the seconds is ignored).
fn parse_stamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once(' ')?;
    let mut d = date.split('-');
    let (y, m, day) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.split('.').next()?.parse().ok()?;
    Some(civil_to_unix(y, m, day, h, mi, sec))
}

pub(super) fn list_7z(path: &Path, tools: &Tools) -> Result<Vec<ArchiveEntry>> {
    let tool = need(&tools.sevenz, "This archive", "7-Zip (7z, 7zz or 7za)")?;
    let text = output(
        Command::new(tool)
            .args(["l", "-slt", "-sccUTF-8", "--"])
            .arg(path),
        "7-Zip",
    )?;
    Ok(parse_7z_slt(&text))
}

pub(super) fn extract_7z(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let tool = need(&opts.tools.sevenz, "This archive", "7-Zip (7z, 7zz or 7za)")?;
    let entries = list_7z(path, opts.tools)?;
    let names = wanted_names(&entries, sel);
    let files = names
        .iter()
        .filter(|n| entries.iter().any(|e| &e.path == *n && !e.is_dir))
        .count();
    let mut cmd = Command::new(tool);
    let mut dest_arg = std::ffi::OsString::from("-o");
    dest_arg.push(dest);
    cmd.args(["x", "-y", "-bd", "-sccUTF-8"])
        .arg(if opts.overwrite { "-aoa" } else { "-aos" })
        .arg(dest_arg);
    // a list file keeps the command line short and the names exact
    let listfile = if sel.is_all() {
        None
    } else {
        let p = std::env::temp_dir().join(format!(
            "tg-7z-list-{}-{}.txt",
            std::process::id(),
            names.len()
        ));
        std::fs::write(&p, names.join("\n"))
            .map_err(|e| ArchiveError::io("Cannot write a list file", e))?;
        Some(p)
    };
    // after `--` an @listfile would be taken literally, so no `--` here; a name that could pass
    // for a switch is made explicit with "./"
    if path.to_string_lossy().starts_with('-') {
        cmd.arg(Path::new(".").join(path));
    } else {
        cmd.arg(path);
    }
    if let Some(p) = &listfile {
        let mut a = std::ffi::OsString::from("@");
        a.push(p);
        cmd.arg(a);
    }
    on_entry(&format!("{} entries", names.len()));
    let result = run_cancellable(&mut cmd, "7-Zip", opts.cancel);
    if let Some(p) = listfile {
        let _ = std::fs::remove_file(p);
    }
    result?;
    Ok(ExtractSummary { files, skipped: 0 })
}

// ------------------------------------------------------------------ rar ---

pub(super) fn list_rar(path: &Path, tools: &Tools) -> Result<Vec<ArchiveEntry>> {
    if tools.sevenz.is_some() {
        return list_7z(path, tools);
    }
    let tool = need(&tools.unrar, "RAR archives", "unrar or 7-Zip")?;
    let text = output(
        Command::new(tool).args(["lb", "-scu", "--"]).arg(path),
        "unrar",
    )?;
    Ok(text
        .lines()
        .map(clean_name)
        .filter(|n| !n.is_empty())
        .map(|path| ArchiveEntry {
            path,
            is_dir: false,
            size: 0,
            mtime: None,
        })
        .collect())
}

pub(super) fn extract_rar(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let Some(tool) = opts.tools.unrar.clone() else {
        return extract_7z(path, dest, sel, opts, on_entry);
    };
    let entries = list_rar(path, opts.tools)?;
    let names = wanted_names(&entries, sel);
    let mut cmd = Command::new(tool);
    cmd.args(["x", "-y", "-idq", "-scu"])
        .arg(if opts.overwrite { "-o+" } else { "-o-" })
        .arg("--")
        .arg(path);
    if !sel.is_all() {
        cmd.args(&names);
    }
    let mut dest_arg = dest.as_os_str().to_os_string();
    dest_arg.push("/");
    cmd.arg(dest_arg);
    on_entry(&format!("{} entries", names.len()));
    run_cancellable(&mut cmd, "unrar", opts.cancel)?;
    let files = entries
        .iter()
        .filter(|e| !e.is_dir && sel.wants(&e.path))
        .count();
    Ok(ExtractSummary { files, skipped: 0 })
}

// ------------------------------------------------------------------ tar ---

fn tar_tool(tools: &Tools, kind_hint: &str) -> Result<PathBuf> {
    need(&tools.tar, kind_hint, "tar")
}

pub(super) fn list_tar(path: &Path, tools: &Tools) -> Result<Vec<ArchiveEntry>> {
    let tool = tar_tool(tools, "This archive")?;
    let text = output(Command::new(tool).arg("-tf").arg(path), "tar")?;
    Ok(parse_tar_names(&text))
}

pub(super) fn parse_tar_names(text: &str) -> Vec<ArchiveEntry> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let is_dir = l.ends_with('/');
            let path = clean_name(l);
            (!path.is_empty()).then_some(ArchiveEntry {
                path,
                is_dir,
                size: 0,
                mtime: None,
            })
        })
        .collect()
}

pub(super) fn extract_tar(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let tool = tar_tool(opts.tools, "This archive")?;
    let entries = list_tar(path, opts.tools)?;
    let names = wanted_names(&entries, sel);
    let mut cmd = Command::new(tool);
    cmd.arg("-xf").arg(path).arg("-C").arg(dest);
    if !opts.overwrite {
        cmd.arg("--keep-old-files");
    }
    if !sel.is_all() {
        cmd.arg("--").args(&names);
    }
    on_entry(&format!("{} entries", names.len()));
    run_cancellable(&mut cmd, "tar", opts.cancel)?;
    let files = entries
        .iter()
        .filter(|e| !e.is_dir && sel.wants(&e.path))
        .count();
    Ok(ExtractSummary { files, skipped: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slt_listing_is_parsed() {
        let text = "\n7-Zip 24.08 (x64)\n\nScanning the drive for archives:\n1 file, 301 bytes\n\n--\nPath = /tmp/a.7z\nType = 7z\nPhysical Size = 301\n\n----------\nPath = docs\nFolder = +\nSize = 0\nModified = 2026-12-06 01:33:12.123456789\nAttributes = D drwxr-xr-x\n\nPath = docs/a b.txt\nFolder = -\nSize = 12\nPacked Size = 20\nModified = 2026-12-06 01:33:12\nAttributes = A -rw-r--r--\n\n";
        let e = parse_7z_slt(text);
        assert_eq!(e.len(), 2);
        assert_eq!(
            (e[0].path.as_str(), e[0].is_dir, e[0].size),
            ("docs", true, 0)
        );
        assert_eq!(
            (e[1].path.as_str(), e[1].is_dir, e[1].size),
            ("docs/a b.txt", false, 12)
        );
        assert_eq!(e[1].mtime, Some(civil_to_unix(2026, 12, 6, 1, 33, 12)));
    }

    #[test]
    fn tar_names_mark_folders_by_the_slash() {
        let e = parse_tar_names("src/\nsrc/main.rs\n./top.txt\n\n");
        assert_eq!(
            e.iter()
                .map(|x| (x.path.as_str(), x.is_dir))
                .collect::<Vec<_>>(),
            [("src", true), ("src/main.rs", false), ("top.txt", false)]
        );
    }

    #[test]
    fn failures_name_the_tool_and_the_cause() {
        let e = tool_failure("ERROR: Wrong password : a.7z\n", "", "7-Zip");
        assert!(matches!(e, ArchiveError::Encrypted));
        let e = tool_failure("", "\nERROR: Cannot open the file as archive\n", "7-Zip");
        assert_eq!(
            e.to_string(),
            "7-Zip: ERROR: Cannot open the file as archive"
        );
    }

    #[test]
    fn stamps() {
        assert_eq!(parse_stamp("1970-01-02 00:00:01"), Some(86_401));
        assert_eq!(parse_stamp("nonsense"), None);
    }
}
