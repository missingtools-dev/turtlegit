//! Guard against theme regressions: every colour must come from the tokens in
//! `widgets/theme.slint` / `widgets/gittheme.slint`, so light and dark stay consistent.
//! A hard-coded literal (`#rrggbb`, `rgb(...)`, `Colors.xxx`) anywhere else fails this test.

use std::fs;
use std::path::{Path, PathBuf};

/// Files that define the tokens (literals allowed).
const TOKEN_FILES: &[&str] = &["widgets/theme.slint", "widgets/gittheme.slint"];

/// (file suffix, literal, justification). Keep this list empty if at all possible.
const ALLOW: &[(&str, &str, &str)] = &[];

fn slint_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).expect("read ui dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            slint_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "slint") {
            out.push(p);
        }
    }
}

/// Colour literals in one line (comments stripped).
fn literals(line: &str) -> Vec<String> {
    let code = line.split("//").next().unwrap_or("");
    let b = code.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            let n = b[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count();
            if matches!(n, 3 | 4 | 6 | 8) {
                found.push(code[i..i + 1 + n].to_string());
            }
        }
        i += 1;
    }
    for pat in ["rgb(", "rgba(", "hsv(", "oklch(", "Colors."] {
        let mut from = 0;
        while let Some(pos) = code[from..].find(pat) {
            let at = from + pos;
            let word_start = at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'-');
            if word_start {
                found.push(pat.to_string());
            }
            from = at + pat.len();
        }
    }
    found
}

#[test]
fn no_hardcoded_colours_outside_theme_files() {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    slint_files(&ui, &mut files);
    assert!(files.len() > 10, "ui dir not found");
    let mut bad = Vec::new();
    for f in files {
        let rel = f
            .strip_prefix(&ui)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if TOKEN_FILES.contains(&rel.as_str()) {
            continue;
        }
        let text = fs::read_to_string(&f).unwrap();
        for (n, line) in text.lines().enumerate() {
            for lit in literals(line) {
                if ALLOW.iter().any(|(s, l, _)| rel.ends_with(s) && *l == lit) {
                    continue;
                }
                bad.push(format!("{rel}:{}: {lit}", n + 1));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "hard-coded colours (use Theme/GitTheme tokens):\n{}",
        bad.join("\n")
    );
}

#[test]
fn detects_literals() {
    assert_eq!(literals("color: #fff;"), vec!["#fff"]);
    assert_eq!(literals("x: Colors.red; // #000000"), vec!["Colors."]);
    assert!(literals("id: #pane-1x;").is_empty());
}
