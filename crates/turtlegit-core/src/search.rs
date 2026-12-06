//! File and directory search: by name (glob or regular expression) and by content, cancel-aware.
//!
//! Pure logic for the search dialog (`turtlegit-ui/src/features/search.rs`). Symbolic links to
//! directories are not followed, so a link cycle cannot loop forever; unreadable directories and
//! files are counted, not fatal.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};

/// How the name field is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NameMode {
    /// `*`, `?`, `[abc]`; several patterns separated by `;`. A pattern without wildcards matches
    /// names that contain it.
    #[default]
    Glob,
    /// A regular expression searched anywhere in the name.
    Regex,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub root: PathBuf,
    /// Empty = every name.
    pub name: String,
    pub name_mode: NameMode,
    pub case_sensitive: bool,
    /// Empty = no content search (then folders can match too).
    pub content: String,
    pub content_is_regex: bool,
    pub include_hidden: bool,
    pub max_results: usize,
}

impl SearchQuery {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            name: String::new(),
            name_mode: NameMode::Glob,
            case_sensitive: false,
            content: String::new(),
            content_is_regex: false,
            include_hidden: false,
            max_results: 5000,
        }
    }
}

/// One result: a file or folder, or one matching line of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    /// For a content match: the 1-based line number and (shortened) text.
    pub line: Option<(u32, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchEnd {
    Finished,
    Cancelled,
    /// Stopped after `max_results` hits.
    LimitReached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSummary {
    /// Files and folders looked at.
    pub scanned: usize,
    pub hits: usize,
    /// Folders or files that could not be read.
    pub unreadable: usize,
    pub end: SearchEnd,
}

/// Files larger than this are not searched for content.
const MAX_CONTENT_BYTES: u64 = 64 * 1024 * 1024;
/// Content hits per file (a file full of matches would flood the list).
const MAX_LINES_PER_FILE: usize = 20;
const MAX_LINE_CHARS: usize = 300;

/// Glob pattern(s) to one regular expression, matched against a whole name.
pub fn glob_to_regex(pattern: &str) -> String {
    let mut alternatives = Vec::new();
    for part in pattern.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let wild = part.contains(['*', '?', '[']);
        let mut re = String::new();
        if !wild {
            re.push_str(".*");
        }
        let mut chars = part.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' => re.push_str(".*"),
                '?' => re.push('.'),
                '[' => {
                    // a character class, taken literally when it is never closed
                    let rest: String = chars.clone().collect();
                    match rest.find(']').filter(|&i| i > 0) {
                        Some(end) => {
                            let body = &rest[..end];
                            re.push('[');
                            let body = body.strip_prefix('!').map_or_else(
                                || body.to_string(),
                                |b| {
                                    re.push('^');
                                    b.to_string()
                                },
                            );
                            for ch in body.chars() {
                                if matches!(ch, '\\' | '[' | ']' | '^') {
                                    re.push('\\');
                                }
                                re.push(ch);
                            }
                            re.push(']');
                            let skip = rest[..=end].chars().count();
                            for _ in 0..skip {
                                chars.next();
                            }
                        }
                        None => re.push_str("\\["),
                    }
                }
                c => re.push_str(&regex::escape(&c.to_string())),
            }
        }
        if !wild {
            re.push_str(".*");
        }
        alternatives.push(format!("(?:{re})"));
    }
    if alternatives.is_empty() {
        ".*".into()
    } else {
        format!("^(?:{})$", alternatives.join("|"))
    }
}

struct Matchers {
    name: Option<Regex>,
    content: Option<Regex>,
}

fn compile(q: &SearchQuery) -> Result<Matchers, String> {
    let build = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(!q.case_sensitive)
            .dot_matches_new_line(true)
            .build()
            .map_err(|e| e.to_string())
    };
    let name = if q.name.trim().is_empty() {
        None
    } else {
        Some(match q.name_mode {
            NameMode::Glob => build(&glob_to_regex(&q.name)).map_err(|e| format!("Name: {e}"))?,
            NameMode::Regex => build(&q.name).map_err(|e| format!("Name: {e}"))?,
        })
    };
    let content = if q.content.is_empty() {
        None
    } else {
        let pattern = if q.content_is_regex {
            q.content.clone()
        } else {
            regex::escape(&q.content)
        };
        Some(build(&pattern).map_err(|e| format!("Content: {e}"))?)
    };
    Ok(Matchers { name, content })
}

/// Checks the name and content patterns and the folder before a search is started.
pub fn validate(query: &SearchQuery) -> Result<(), String> {
    compile(query)?;
    if query.root.is_dir() {
        Ok(())
    } else {
        Err(format!("{} is not a folder", query.root.display()))
    }
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn shorten(line: &str) -> String {
    let line = line.trim_end_matches(['\r', '\n']).trim_start();
    if line.chars().count() > MAX_LINE_CHARS {
        let cut: String = line.chars().take(MAX_LINE_CHARS).collect();
        format!("{cut}\u{2026}")
    } else {
        line.to_string()
    }
}

/// The matching lines of one file (up to [`MAX_LINES_PER_FILE`]); `None` when it is not text or
/// cannot be read.
fn content_matches(
    path: &Path,
    re: &Regex,
    cancel: &dyn Fn() -> bool,
) -> Option<Vec<(u32, String)>> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 8192];
    let n = file.read(&mut head).ok()?;
    if head[..n].contains(&0) {
        return None; // binary
    }
    let mut reader = BufReader::new(File::open(path).ok()?);
    let mut found = Vec::new();
    let mut buf = Vec::new();
    let mut number = 0u32;
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf).ok()? == 0 {
            break;
        }
        number += 1;
        if number.is_multiple_of(4096) && cancel() {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        if re.is_match(&line) {
            found.push((number, shorten(&line)));
            if found.len() >= MAX_LINES_PER_FILE {
                break;
            }
        }
    }
    Some(found)
}

/// Search under `query.root`. `on_hit` is called for every result as it is found;
/// `on_progress` now and then with (entries scanned, current folder).
pub fn run(
    query: &SearchQuery,
    cancel: &dyn Fn() -> bool,
    on_hit: &mut dyn FnMut(SearchHit),
    on_progress: &mut dyn FnMut(usize, &Path),
) -> Result<SearchSummary, String> {
    let m = compile(query)?;
    if !query.root.is_dir() {
        return Err(format!("{} is not a folder", query.root.display()));
    }
    let mut summary = SearchSummary {
        scanned: 0,
        hits: 0,
        unreadable: 0,
        end: SearchEnd::Finished,
    };
    let mut stack = vec![query.root.clone()];
    while let Some(dir) = stack.pop() {
        if cancel() {
            summary.end = SearchEnd::Cancelled;
            return Ok(summary);
        }
        on_progress(summary.scanned, &dir);
        let Ok(rd) = fs::read_dir(&dir) else {
            summary.unreadable += 1;
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !query.include_hidden && is_hidden(&name) {
                continue;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                summary.unreadable += 1;
                continue;
            };
            summary.scanned += 1;
            if summary.scanned.is_multiple_of(512) {
                if cancel() {
                    summary.end = SearchEnd::Cancelled;
                    return Ok(summary);
                }
                on_progress(summary.scanned, &dir);
            }
            let is_dir = ft.is_dir();
            if is_dir {
                subdirs.push(path.clone());
            }
            if m.name.as_ref().is_some_and(|re| !re.is_match(&name)) {
                continue;
            }
            let size = if is_dir {
                0
            } else {
                entry.metadata().map_or(0, |md| md.len())
            };
            let mut emit = |hit: SearchHit, summary: &mut SearchSummary| -> bool {
                on_hit(hit);
                summary.hits += 1;
                if summary.hits >= query.max_results {
                    summary.end = SearchEnd::LimitReached;
                    return false;
                }
                true
            };
            match &m.content {
                None => {
                    let hit = SearchHit {
                        path,
                        is_dir,
                        size,
                        line: None,
                    };
                    if !emit(hit, &mut summary) {
                        return Ok(summary);
                    }
                }
                Some(re) => {
                    // content is looked for in regular files (links to files included)
                    if is_dir || size > MAX_CONTENT_BYTES {
                        continue;
                    }
                    let is_file = ft.is_file() || fs::metadata(&path).is_ok_and(|md| md.is_file());
                    if !is_file {
                        continue;
                    }
                    match content_matches(&path, re, cancel) {
                        None => summary.unreadable += usize::from(!is_binary_skip(&path)),
                        Some(lines) => {
                            for l in lines {
                                let hit = SearchHit {
                                    path: path.clone(),
                                    is_dir: false,
                                    size,
                                    line: Some(l),
                                };
                                if !emit(hit, &mut summary) {
                                    return Ok(summary);
                                }
                            }
                        }
                    }
                }
            }
        }
        // a folder's files are listed before its subfolders, each alphabetically
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(summary)
}

/// Whether a file that gave no content result is simply binary (not an error).
fn is_binary_skip(path: &Path) -> bool {
    let mut head = [0u8; 8192];
    File::open(path)
        .and_then(|mut f| f.read(&mut head).map(|n| head[..n].contains(&0)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tg-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("src/deep")).unwrap();
        fs::create_dir_all(dir.join(".hidden")).unwrap();
        fs::write(dir.join("readme.md"), "Hello World\nsecond line\n").unwrap();
        fs::write(
            dir.join("src/main.rs"),
            "fn main() {\n    println!(\"hello\");\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/deep/lib.rs"),
            "pub fn hello() {}\n// TODO: later\n",
        )
        .unwrap();
        fs::write(dir.join(".hidden/secret.txt"), "hello secret").unwrap();
        fs::write(dir.join("blob.bin"), b"hello\0binary").unwrap();
        dir
    }

    fn find(q: &SearchQuery) -> (Vec<SearchHit>, SearchSummary) {
        let mut hits = Vec::new();
        let s = run(q, &|| false, &mut |h| hits.push(h), &mut |_, _| {}).unwrap();
        (hits, s)
    }

    fn names(hits: &[SearchHit], root: &Path) -> Vec<String> {
        hits.iter()
            .map(|h| {
                h.path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn glob_translation() {
        let re = |g: &str, s: &str| {
            Regex::new(&format!("(?i){}", glob_to_regex(g)))
                .unwrap()
                .is_match(s)
        };
        assert!(re("*.rs", "main.rs"));
        assert!(!re("*.rs", "main.rsx"));
        assert!(re("*.rs;*.md", "readme.md"));
        assert!(re("ma?n.rs", "main.rs"));
        assert!(re("[ab]*", "bee"));
        assert!(!re("[!ab]*", "bee"));
        assert!(re("main", "xmainx"), "no wildcard: contains");
        assert!(re("a.b", "a.b") && !re("a.b", "axb"), "dot is literal");
        assert!(re("[abc", "[abc"), "unclosed class is literal");
        assert!(re("", "anything"));
    }

    #[test]
    fn finds_by_name_and_skips_hidden() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.name = "*.rs".into();
        let (hits, s) = find(&q);
        assert_eq!(names(&hits, &root), vec!["src/main.rs", "src/deep/lib.rs"]);
        assert_eq!(s.end, SearchEnd::Finished);

        q.name = "secret*".into();
        assert!(find(&q).0.is_empty());
        q.include_hidden = true;
        assert_eq!(names(&find(&q).0, &root), vec![".hidden/secret.txt"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn folders_match_by_name_when_no_content_is_asked() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.name = "deep".into();
        let (hits, _) = find(&q);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].is_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn name_regex_and_case() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.name_mode = NameMode::Regex;
        q.name = r"^(main|lib)\.rs$".into();
        assert_eq!(find(&q).0.len(), 2);
        q.name = "README".into();
        q.name_mode = NameMode::Glob;
        assert_eq!(find(&q).0.len(), 1, "case-insensitive by default");
        q.case_sensitive = true;
        assert!(find(&q).0.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_gives_line_numbers_and_skips_binaries() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.content = "hello".into();
        let (hits, _) = find(&q);
        let got: Vec<(String, u32)> = hits
            .iter()
            .map(|h| {
                (
                    h.path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    h.line.as_ref().unwrap().0,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("readme.md".to_string(), 1),
                ("src/main.rs".to_string(), 2),
                ("src/deep/lib.rs".to_string(), 1)
            ]
        );
        // name filter and content together; case-sensitive content
        q.name = "*.rs".into();
        q.case_sensitive = true;
        q.content = "TODO".into();
        let (hits, _) = find(&q);
        assert_eq!(names(&hits, &root), vec!["src/deep/lib.rs"]);
        assert_eq!(hits[0].line.as_ref().unwrap().1, "// TODO: later");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn content_regex() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.content = r"fn\s+\w+\(\)".into();
        q.content_is_regex = true;
        let (hits, _) = find(&q);
        assert_eq!(hits.len(), 2);
        q.content = "(".into(); // invalid
        assert!(run(&q, &|| false, &mut |_| {}, &mut |_, _| {})
            .unwrap_err()
            .starts_with("Content:"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn limit_and_cancel() {
        let root = tree();
        let mut q = SearchQuery::new(&root);
        q.max_results = 2;
        let (hits, s) = find(&q);
        assert_eq!(hits.len(), 2);
        assert_eq!(s.end, SearchEnd::LimitReached);
        let mut n = 0;
        let s = run(
            &SearchQuery::new(&root),
            &|| true,
            &mut |_| n += 1,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!((n, s.end), (0, SearchEnd::Cancelled));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn symlink_loops_and_missing_roots() {
        let root = tree();
        std::os::unix::fs::symlink(&root, root.join("src/loop")).unwrap();
        let (hits, s) = find(&SearchQuery::new(&root));
        assert!(
            hits.iter().any(|h| h.path.ends_with("src/loop")),
            "the link itself is listed"
        );
        assert_eq!(s.end, SearchEnd::Finished);
        assert!(run(
            &SearchQuery::new(root.join("nope")),
            &|| false,
            &mut |_| {},
            &mut |_, _| {}
        )
        .is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
