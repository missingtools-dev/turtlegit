//! File-type icons the way desktops do it (freedesktop specs), without any UI code:
//! a file name is mapped to a MIME type with the shared MIME database
//! (`mime/globs2`, `subclasses`, `generic-icons` under the XDG data directories), the
//! MIME type to icon names, and an icon name to an image file in the current icon
//! theme (`index.theme` directories, `Inherits`, fallback `hicolor`).
//!
//! [`IconResolver::system`] reads the real system; [`IconResolver::new`] takes explicit
//! directories so the logic is testable with a synthetic tree.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Icon size (logical pixels) the file list asks for.
pub const ICON_SIZE: u32 = 16;

// ---------------------------------------------------------------- MIME ----

#[derive(Debug, Clone)]
struct Glob {
    weight: i32,
    pattern: String,
    mime: String,
}

/// File-name -> MIME type, plus what is needed to find icon names for a type.
#[derive(Debug, Default)]
struct MimeDb {
    /// Whole names (`makefile`), lower case.
    literal: HashMap<String, (i32, String)>,
    /// `*.ext` patterns keyed by the text after `*.` (may contain dots: `tar.gz`).
    suffix: HashMap<String, (i32, String)>,
    /// Anything else (`README*`, `*~`).
    wild: Vec<Glob>,
    generic_icons: HashMap<String, String>,
    subclasses: HashMap<String, Vec<String>>,
}

fn has_wildcard(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// `*` and `?` glob matching (no character classes: the database only uses these).
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|i| glob_match(rest, &text[i..])),
        Some((b'?', rest)) => !text.is_empty() && glob_match(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && glob_match(rest, &text[1..]),
    }
}

impl MimeDb {
    /// Merge one data directory's `mime/` files. Earlier directories win on equal patterns.
    fn load_dir(&mut self, data_dir: &Path) {
        let mime_dir = data_dir.join("mime");
        if let Ok(text) = std::fs::read_to_string(mime_dir.join("globs2")) {
            for line in text.lines() {
                if line.starts_with('#') {
                    continue;
                }
                let mut p = line.splitn(4, ':');
                let (Some(w), Some(mime), Some(glob)) = (p.next(), p.next(), p.next()) else {
                    continue;
                };
                let weight = w.parse().unwrap_or(50);
                self.add_glob(weight, mime, &glob.to_lowercase());
            }
        }
        if let Ok(text) = std::fs::read_to_string(mime_dir.join("generic-icons")) {
            for line in text.lines() {
                if let Some((mime, icon)) = line.split_once(':') {
                    self.generic_icons
                        .entry(mime.to_string())
                        .or_insert_with(|| icon.to_string());
                }
            }
        }
        if let Ok(text) = std::fs::read_to_string(mime_dir.join("subclasses")) {
            for line in text.lines() {
                let mut p = line.split_whitespace();
                if let (Some(child), Some(parent)) = (p.next(), p.next()) {
                    let v = self.subclasses.entry(child.to_string()).or_default();
                    if !v.iter().any(|x| x == parent) {
                        v.push(parent.to_string());
                    }
                }
            }
        }
    }

    fn add_glob(&mut self, weight: i32, mime: &str, glob: &str) {
        let entry = (weight, mime.to_string());
        let better = |old: &(i32, String)| old.0 < weight;
        if !has_wildcard(glob) {
            let e = self.literal.entry(glob.to_string());
            e.and_modify(|old| {
                if better(old) {
                    *old = entry.clone();
                }
            })
            .or_insert(entry);
        } else if let Some(ext) = glob.strip_prefix("*.").filter(|e| !has_wildcard(e)) {
            let e = self.suffix.entry(ext.to_string());
            e.and_modify(|old| {
                if better(old) {
                    *old = entry.clone();
                }
            })
            .or_insert(entry);
        } else {
            self.wild.push(Glob {
                weight,
                pattern: glob.to_string(),
                mime: mime.to_string(),
            });
        }
    }

    /// MIME type for a file name (case-insensitive), or `None` when nothing matches.
    fn mime_for_name(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        if let Some((_, m)) = self.literal.get(&lower) {
            return Some(m.clone());
        }
        // Suffixes: `a.tar.gz` tries `tar.gz` then `gz`; the longest one wins.
        let mut best: Option<(usize, i32, &str)> = None;
        for (i, _) in lower.match_indices('.') {
            let ext = &lower[i + 1..];
            if ext.is_empty() {
                continue;
            }
            if let Some((w, m)) = self.suffix.get(ext) {
                if best.is_none_or(|(len, bw, _)| ext.len() > len || (ext.len() == len && *w > bw))
                {
                    best = Some((ext.len(), *w, m));
                }
            }
        }
        let wild = self
            .wild
            .iter()
            .filter(|g| glob_match(g.pattern.as_bytes(), lower.as_bytes()))
            .max_by_key(|g| (g.weight, g.pattern.len()));
        match (best, wild) {
            (Some((len, w, m)), Some(g)) => {
                if g.weight > w && g.pattern.len() > len {
                    Some(g.mime.clone())
                } else {
                    Some(m.to_string())
                }
            }
            (Some((_, _, m)), None) => Some(m.to_string()),
            (None, Some(g)) => Some(g.mime.clone()),
            (None, None) => None,
        }
    }

    /// Icon names to try for `mime`, most specific first.
    fn icon_names(&self, mime: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = std::collections::VecDeque::from([mime.to_string()]);
        while let Some(m) = queue.pop_front() {
            if !seen.insert(m.clone()) {
                continue;
            }
            out.push(m.replace('/', "-"));
            if let Some(g) = self.generic_icons.get(&m) {
                out.push(g.clone());
            }
            if let Some(parents) = self.subclasses.get(&m) {
                queue.extend(parents.iter().cloned());
            }
        }
        if let Some((media, _)) = mime.split_once('/') {
            out.push(format!("{media}-x-generic"));
        }
        out.push("application-x-generic".into());
        out.push("text-x-generic".into());
        let mut seen = HashSet::new();
        out.retain(|n| seen.insert(n.clone()));
        out
    }
}

// --------------------------------------------------------------- themes ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirKind {
    Fixed,
    Scalable,
    Threshold,
}

#[derive(Debug, Clone)]
struct ThemeDir {
    /// Path below the theme folder, e.g. `16x16/mimetypes`.
    rel: String,
    size: u32,
    min: u32,
    max: u32,
    threshold: u32,
    scale: u32,
    kind: DirKind,
}

impl ThemeDir {
    /// Distance of this directory's sizes from the wanted size (0 = exact fit).
    fn distance(&self, want: u32) -> u32 {
        match self.kind {
            DirKind::Fixed => self.size.abs_diff(want),
            DirKind::Scalable => {
                if (self.min..=self.max).contains(&want) {
                    0
                } else if want < self.min {
                    self.min - want
                } else {
                    want - self.max
                }
            }
            DirKind::Threshold => {
                let (lo, hi) = (
                    self.size.saturating_sub(self.threshold),
                    self.size + self.threshold,
                );
                if (lo..=hi).contains(&want) {
                    0
                } else if want < lo {
                    lo - want
                } else {
                    want - hi
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct Theme {
    /// Folders containing this theme (one per icon base directory that has it).
    roots: Vec<PathBuf>,
    dirs: Vec<ThemeDir>,
    inherits: Vec<String>,
}

/// Minimal `.ini` parse: section name -> (key -> value).
fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut cur = String::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if let Some(sec) = l.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            cur = sec.to_string();
        } else if let Some((k, v)) = l.split_once('=') {
            out.entry(cur.clone())
                .or_default()
                .insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    out
}

fn load_theme(name: &str, icon_bases: &[PathBuf]) -> Option<Theme> {
    let mut theme = Theme::default();
    for base in icon_bases {
        let root = base.join(name);
        let Ok(text) = std::fs::read_to_string(root.join("index.theme")) else {
            continue;
        };
        let ini = parse_ini(&text);
        let Some(head) = ini.get("Icon Theme") else {
            continue;
        };
        theme.roots.push(root);
        if theme.inherits.is_empty() {
            theme.inherits = head
                .get("Inherits")
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default();
        }
        if theme.dirs.is_empty() {
            let list = head.get("Directories").cloned().unwrap_or_default();
            let scaled = head.get("ScaledDirectories").cloned().unwrap_or_default();
            for rel in list.split(',').chain(scaled.split(',')) {
                let rel = rel.trim();
                let Some(sec) = ini.get(rel) else { continue };
                let num = |k: &str| sec.get(k).and_then(|v| v.parse::<u32>().ok());
                let size = num("Size").unwrap_or(0);
                let kind = match sec.get("Type").map(String::as_str) {
                    Some("Fixed") => DirKind::Fixed,
                    Some("Scalable") => DirKind::Scalable,
                    _ => DirKind::Threshold,
                };
                theme.dirs.push(ThemeDir {
                    rel: rel.to_string(),
                    size,
                    min: num("MinSize").unwrap_or(size),
                    max: num("MaxSize").unwrap_or(size),
                    threshold: num("Threshold").unwrap_or(2),
                    scale: num("Scale").unwrap_or(1),
                    kind,
                });
            }
        }
    }
    (!theme.roots.is_empty()).then_some(theme)
}

const EXTENSIONS: &[&str] = &["svg", "png"];

impl Theme {
    /// Best image for `icon` at `size` in this theme alone.
    fn find(&self, icon: &str, size: u32) -> Option<PathBuf> {
        let mut best: Option<(u32, PathBuf)> = None;
        for d in self.dirs.iter().filter(|d| d.scale == 1) {
            let dist = d.distance(size);
            if best.as_ref().is_some_and(|(b, _)| *b <= dist) {
                continue;
            }
            for root in &self.roots {
                for ext in EXTENSIONS {
                    let p = root.join(&d.rel).join(format!("{icon}.{ext}"));
                    if p.is_file() {
                        best = Some((dist, p));
                        break;
                    }
                }
                if best.as_ref().is_some_and(|(b, _)| *b == dist) {
                    break;
                }
            }
        }
        best.map(|(_, p)| p)
    }
}

// ------------------------------------------------------------- resolver ----

/// Maps file names to icon files. Cheap to share: caches sit behind mutexes.
pub struct IconResolver {
    mime: MimeDb,
    icon_bases: Vec<PathBuf>,
    pixmaps: Vec<PathBuf>,
    /// Theme chain in lookup order (current theme, its parents, `hicolor`).
    themes: Vec<Theme>,
    icons: Mutex<HashMap<String, Option<PathBuf>>>,
    files: Mutex<HashMap<(String, bool), Option<PathBuf>>>,
}

impl IconResolver {
    /// `data_dirs`: XDG data directories in priority order (user first). `theme`: the
    /// current icon theme name, if known.
    pub fn new(data_dirs: &[PathBuf], home: Option<&Path>, theme: Option<&str>) -> Self {
        let mut mime = MimeDb::default();
        for d in data_dirs {
            mime.load_dir(d);
        }
        let mut icon_bases: Vec<PathBuf> = Vec::new();
        if let Some(h) = home {
            icon_bases.push(h.join(".icons"));
        }
        icon_bases.extend(data_dirs.iter().map(|d| d.join("icons")));
        let pixmaps = data_dirs.iter().map(|d| d.join("pixmaps")).collect();

        // theme chain: breadth-first through `Inherits`, hicolor always last
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut queue: std::collections::VecDeque<String> =
            theme.map(str::to_string).into_iter().collect();
        while let Some(name) = queue.pop_front() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(t) = load_theme(&name, &icon_bases) {
                queue.extend(t.inherits.iter().cloned());
                chain.push(t);
            }
        }
        if !seen.contains("hicolor") {
            if let Some(t) = load_theme("hicolor", &icon_bases) {
                chain.push(t);
            }
        }
        Self {
            mime,
            icon_bases,
            pixmaps,
            themes: chain,
            icons: Mutex::default(),
            files: Mutex::default(),
        }
    }

    /// The real system: `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`, and the desktop's icon theme.
    pub fn system() -> &'static IconResolver {
        static SYSTEM: OnceLock<IconResolver> = OnceLock::new();
        SYSTEM.get_or_init(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let dirs = system_data_dirs(home.as_deref());
            let theme = detect_theme(home.as_deref());
            IconResolver::new(&dirs, home.as_deref(), theme.as_deref())
        })
    }

    /// True when at least one icon theme was found (otherwise nothing can be shown).
    pub fn has_theme(&self) -> bool {
        !self.themes.is_empty()
    }

    pub fn mime_for_name(&self, name: &str) -> Option<String> {
        self.mime.mime_for_name(name)
    }

    /// Image file for the theme icon `name` (cached), at [`ICON_SIZE`].
    pub fn icon_path(&self, name: &str) -> Option<PathBuf> {
        if let Some(hit) = lock(&self.icons).get(name) {
            return hit.clone();
        }
        let found = self
            .themes
            .iter()
            .find_map(|t| t.find(name, ICON_SIZE))
            .or_else(|| self.find_loose(name));
        lock(&self.icons).insert(name.to_string(), found.clone());
        found
    }

    /// Icons dropped straight into `pixmaps/` or an icon base directory.
    fn find_loose(&self, name: &str) -> Option<PathBuf> {
        self.pixmaps.iter().chain(&self.icon_bases).find_map(|d| {
            EXTENSIONS
                .iter()
                .map(|e| d.join(format!("{name}.{e}")))
                .find(|p| p.is_file())
        })
    }

    /// Image file for a regular file called `name`; `executable` is the owner/any exec bit.
    pub fn file_icon(&self, name: &str, executable: bool) -> Option<PathBuf> {
        let key = (self.cache_key(name), executable);
        if let Some(hit) = lock(&self.files).get(&key) {
            return hit.clone();
        }
        let mime = self.mime.mime_for_name(name);
        let mut names: Vec<String> = match &mime {
            Some(m) => self.mime.icon_names(m),
            None if executable => vec!["application-x-executable".into()],
            None => self.mime.icon_names("application/octet-stream"),
        };
        if executable
            && mime
                .as_deref()
                .is_none_or(|m| m == "application/x-executable")
        {
            names.insert(0, "application-x-executable".into());
        }
        let found = names.iter().find_map(|n| self.icon_path(n));
        lock(&self.files).insert(key, found.clone());
        found
    }

    /// Names with the same MIME type share a cache entry: key by extension when there is one.
    fn cache_key(&self, name: &str) -> String {
        let lower = name.to_lowercase();
        if self.mime.literal.contains_key(&lower)
            || self
                .mime
                .wild
                .iter()
                .any(|g| glob_match(g.pattern.as_bytes(), lower.as_bytes()))
        {
            return lower;
        }
        // everything after the first dot decides the suffix match
        lower
            .split_once('.')
            .map_or(String::new(), |(_, ext)| ext.to_string())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `$XDG_DATA_HOME` (default `~/.local/share`) then `$XDG_DATA_DIRS`
/// (default `/usr/local/share:/usr/share`).
pub fn system_data_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(v) => out.push(PathBuf::from(v)),
        None => out.extend(home.map(|h| h.join(".local/share"))),
    }
    let dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    out.extend(dirs.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    out
}

/// Name of the desktop's icon theme: `$TURTLEGIT_ICON_THEME`, then the places the running
/// desktop (`$XDG_CURRENT_DESKTOP`) keeps it, then the generic GTK files. `None` lets the
/// resolver use `hicolor` only.
pub fn detect_theme(home: Option<&Path>) -> Option<String> {
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .map(str::to_lowercase)
        .collect();
    detect_theme_with(
        home,
        &desktops,
        std::env::var("TURTLEGIT_ICON_THEME").ok().as_deref(),
        &run_command,
    )
}

/// Run a program and return its trimmed, unquoted stdout when it succeeded.
fn run_command(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let t = String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_matches('\'')
        .to_string();
    (!t.is_empty()).then_some(t)
}

/// [`detect_theme`] with the environment and the command runner injected (for tests).
/// The desktop's own setting is asked first: on other desktops the GNOME schema often
/// only holds an unused default.
pub fn detect_theme_with(
    home: Option<&Path>,
    desktops: &[String],
    env_theme: Option<&str>,
    run: &dyn Fn(&str, &[&str]) -> Option<String>,
) -> Option<String> {
    if let Some(t) = env_theme.filter(|t| !t.is_empty()) {
        return Some(t.to_string());
    }
    let is = |name: &str| desktops.iter().any(|d| d == name);
    let gsettings = |schema: &str| run("gsettings", &["get", schema, "icon-theme"]);
    let ini = |rel: &str, section: &str, key: &str| -> Option<String> {
        let text = std::fs::read_to_string(home?.join(rel)).ok()?;
        parse_ini(&text)
            .get(section)?
            .get(key)
            .map(|v| v.trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
    };
    let kde = || ini(".config/kdeglobals", "Icons", "Theme");
    let xfce = || {
        run(
            "xfconf-query",
            &["-c", "xsettings", "-p", "/Net/IconThemeName"],
        )
    };
    let lxqt = || ini(".config/lxqt/lxqt.conf", "General", "icon_theme");
    let gnome = || gsettings("org.gnome.desktop.interface");
    let cinnamon = || gsettings("org.cinnamon.desktop.interface");
    let mate = || gsettings("org.mate.interface");

    // the running desktop's own setting first
    let own: Option<String> = if is("kde") {
        kde()
    } else if is("xfce") {
        xfce()
    } else if is("x-cinnamon") || is("cinnamon") {
        cinnamon()
    } else if is("mate") {
        mate()
    } else if is("lxqt") {
        lxqt()
    } else if desktops.is_empty() {
        None
    } else {
        gnome() // GNOME, Budgie, Pantheon, Unity, COSMIC, ...
    };
    own.or_else(|| {
        // generic: GTK settings files (most desktops mirror their choice there)
        ini(
            ".config/gtk-3.0/settings.ini",
            "Settings",
            "gtk-icon-theme-name",
        )
        .or_else(|| {
            ini(
                ".config/gtk-4.0/settings.ini",
                "Settings",
                "gtk-icon-theme-name",
            )
        })
        .or_else(|| {
            let rc = std::fs::read_to_string(home?.join(".gtkrc-2.0")).ok()?;
            rc.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                (k.trim() == "gtk-icon-theme-name")
                    .then(|| v.trim().trim_matches('"').to_string())
                    .filter(|v| !v.is_empty())
            })
        })
    })
    // unknown desktop or nothing configured: try every known place once
    .or_else(|| {
        kde()
            .or_else(gnome)
            .or_else(cinnamon)
            .or_else(mate)
            .or_else(xfce)
            .or_else(lxqt)
    })
    .or_else(|| Some("Adwaita".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A throw-away XDG data dir with a mime database and two icon themes.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let root = std::env::temp_dir().join(format!(
                "tg-icons-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&root);
            let f = Fixture { root };
            f.write(
                "mime/globs2",
                "# comment\n\
                 50:text/plain:*.txt\n\
                 50:text/markdown:*.md\n\
                 50:text/x-python:*.py\n\
                 50:image/png:*.png\n\
                 50:application/pdf:*.pdf\n\
                 50:application/gzip:*.gz\n\
                 50:application/x-compressed-tar:*.tar.gz\n\
                 50:text/x-makefile:Makefile\n\
                 50:text/x-readme:README*\n\
                 50:application/x-shellscript:*.sh\n\
                 50:text/x-backup:*~\n\
                 10:application/x-weird:*.weird\n",
            );
            f.write(
                "mime/generic-icons",
                "text/x-python:text-x-script\ntext/plain:text-x-generic\napplication/x-shellscript:text-x-script\n",
            );
            f.write(
                "mime/subclasses",
                "text/x-python text/plain\ntext/markdown text/plain\ntext/x-makefile text/plain\n",
            );
            // theme "Fancy" inherits "Base"; hicolor is the last resort
            f.theme(
                "Fancy",
                "Inherits=Base\n",
                &[
                    ("16x16/mimetypes", 16, "Fixed"),
                    ("48x48/mimetypes", 48, "Fixed"),
                ],
            );
            f.theme("Base", "", &[("scalable/mimetypes", 64, "Scalable")]);
            f.theme("hicolor", "", &[("16x16/apps", 16, "Fixed")]);
            f
        }

        fn write(&self, rel: &str, text: &str) {
            let p = self.root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        fn theme(&self, name: &str, extra: &str, dirs: &[(&str, u32, &str)]) {
            let list: Vec<&str> = dirs.iter().map(|d| d.0).collect();
            let mut t = format!(
                "[Icon Theme]\nName={name}\n{extra}Directories={}\n",
                list.join(",")
            );
            for (rel, size, kind) in dirs {
                t.push_str(&format!("[{rel}]\nSize={size}\nType={kind}\n"));
                if *kind == "Scalable" {
                    t.push_str("MinSize=8\nMaxSize=512\n");
                }
            }
            self.write(&format!("icons/{name}/index.theme"), &t);
        }

        fn icon(&self, theme: &str, dir: &str, name: &str, ext: &str) -> PathBuf {
            let p = self.root.join(format!("icons/{theme}/{dir}/{name}.{ext}"));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            p
        }

        fn resolver(&self, theme: &str) -> IconResolver {
            IconResolver::new(std::slice::from_ref(&self.root), None, Some(theme))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn mime_by_extension_name_and_pattern() {
        let f = Fixture::new();
        let r = f.resolver("Fancy");
        let m = |n: &str| r.mime_for_name(n);
        assert_eq!(m("notes.txt").as_deref(), Some("text/plain"));
        assert_eq!(m("NOTES.TXT").as_deref(), Some("text/plain"));
        assert_eq!(m("Makefile").as_deref(), Some("text/x-makefile"));
        assert_eq!(m("README.rst").as_deref(), Some("text/x-readme"));
        assert_eq!(m("old.txt~").as_deref(), Some("text/x-backup"));
        // the longest suffix wins
        assert_eq!(
            m("a.tar.gz").as_deref(),
            Some("application/x-compressed-tar")
        );
        assert_eq!(m("a.gz").as_deref(), Some("application/gzip"));
        assert_eq!(m("noext"), None);
        assert_eq!(m(".hidden"), None);
    }

    #[test]
    fn icon_names_follow_type_generic_icon_and_parents() {
        let f = Fixture::new();
        let r = f.resolver("Fancy");
        let names = r.mime.icon_names("text/x-python");
        assert_eq!(names[0], "text-x-python");
        assert_eq!(names[1], "text-x-script");
        assert!(names.contains(&"text-plain".to_string()));
        assert!(names.contains(&"text-x-generic".to_string()));
        assert_eq!(names.last().unwrap(), "application-x-generic");
        // no duplicates
        let set: HashSet<_> = names.iter().collect();
        assert_eq!(set.len(), names.len());
    }

    #[test]
    fn finds_exact_icon_then_falls_back_through_the_chain() {
        let f = Fixture::new();
        let py = f.icon("Fancy", "16x16/mimetypes", "text-x-python", "png");
        let generic = f.icon("Fancy", "16x16/mimetypes", "text-x-generic", "png");
        let r = f.resolver("Fancy");
        assert_eq!(r.file_icon("tool.py", false), Some(py));
        // markdown has no icon of its own: parent text/plain -> text-x-generic
        assert_eq!(r.file_icon("doc.md", false), Some(generic.clone()));
        // no match at all: generic file icon
        assert_eq!(r.file_icon("mystery", false), Some(generic));
    }

    #[test]
    fn inherited_theme_and_size_choice() {
        let f = Fixture::new();
        // only the parent theme has the pdf icon (scalable); Fancy has two sizes of png
        let pdf = f.icon("Base", "scalable/mimetypes", "application-pdf", "svg");
        let small = f.icon("Fancy", "16x16/mimetypes", "image-png", "png");
        f.icon("Fancy", "48x48/mimetypes", "image-png", "png");
        let r = f.resolver("Fancy");
        assert_eq!(r.file_icon("a.pdf", false), Some(pdf));
        assert_eq!(r.file_icon("a.png", false), Some(small));
        assert!(r.has_theme());
    }

    #[test]
    fn svg_is_preferred_over_png_in_the_same_directory() {
        let f = Fixture::new();
        f.icon("Base", "scalable/mimetypes", "text-plain", "png");
        let svg = f.icon("Base", "scalable/mimetypes", "text-plain", "svg");
        let r = f.resolver("Base");
        assert_eq!(r.file_icon("x.txt", false), Some(svg));
    }

    #[test]
    fn executables_without_a_type_get_the_executable_icon() {
        let f = Fixture::new();
        let exe = f.icon(
            "Fancy",
            "16x16/mimetypes",
            "application-x-executable",
            "png",
        );
        f.icon("Fancy", "16x16/mimetypes", "text-x-generic", "png");
        let r = f.resolver("Fancy");
        assert_eq!(r.file_icon("run-me", true), Some(exe.clone()));
        assert_ne!(r.file_icon("run-me", false), Some(exe.clone()));
        // a known type keeps its own icon even when the exec bit is set
        let script = f.icon(
            "Fancy",
            "16x16/mimetypes",
            "application-x-shellscript",
            "png",
        );
        let r = f.resolver("Fancy");
        assert_eq!(r.file_icon("go.sh", true), Some(script));
    }

    #[test]
    fn missing_theme_falls_back_to_hicolor_and_then_to_nothing() {
        let f = Fixture::new();
        let r = f.resolver("DoesNotExist");
        assert!(r.has_theme()); // hicolor exists
        assert_eq!(r.file_icon("a.txt", false), None); // but has no such icon
        let empty = IconResolver::new(&[], None, None);
        assert!(!empty.has_theme());
        assert_eq!(empty.file_icon("a.txt", false), None);
    }

    #[test]
    fn results_are_cached_per_type() {
        let f = Fixture::new();
        let g = f.icon("Fancy", "16x16/mimetypes", "text-plain", "png");
        let r = f.resolver("Fancy");
        assert_eq!(r.file_icon("a.txt", false), Some(g.clone()));
        std::fs::remove_file(&g).unwrap();
        // second lookup of another .txt file is served from the cache
        assert_eq!(r.file_icon("b.txt", false), Some(g));
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match(b"readme*", b"readme.md"));
        assert!(glob_match(b"*~", b"a~"));
        assert!(glob_match(b"a?c", b"abc"));
        assert!(!glob_match(b"a?c", b"ac"));
        assert!(!glob_match(b"*.txt", b"a.txt.bak"));
    }

    fn home_with(files: &[(&str, &str)]) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let h = std::env::temp_dir().join(format!(
            "tg-icon-home-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&h);
        for (rel, text) in files {
            let p = h.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        h
    }

    #[test]
    fn theme_detection_asks_the_running_desktop_first() {
        // a runner that answers each schema/program differently
        let run = |p: &str, a: &[&str]| -> Option<String> {
            match (p, a.get(1).copied(), a.get(2).copied()) {
                ("gsettings", Some("org.gnome.desktop.interface"), _) => Some("Adwaita".into()),
                ("gsettings", Some("org.cinnamon.desktop.interface"), _) => Some("Mint-Y".into()),
                ("gsettings", Some("org.mate.interface"), _) => Some("menta".into()),
                ("xfconf-query", _, _) => Some("elementary-xfce".into()),
                _ => None,
            }
        };
        let d = |s: &str| vec![s.to_string()];
        let none = Path::new("/nonexistent");
        let t = |desk: &[String]| detect_theme_with(Some(none), desk, None, &run).unwrap();
        assert_eq!(t(&d("x-cinnamon")), "Mint-Y");
        assert_eq!(t(&d("xfce")), "elementary-xfce");
        assert_eq!(t(&d("mate")), "menta");
        assert_eq!(t(&d("gnome")), "Adwaita");
        assert_eq!(t(&["ubuntu".into(), "gnome".into()]), "Adwaita");
        // environment override beats everything
        assert_eq!(
            detect_theme_with(Some(none), &d("xfce"), Some("Custom"), &run).unwrap(),
            "Custom"
        );
    }

    #[test]
    fn theme_detection_reads_kde_lxqt_and_gtk_files() {
        let no_cmd = |_: &str, _: &[&str]| None;
        let d = |s: &str| vec![s.to_string()];
        let kde = home_with(&[(".config/kdeglobals", "[Icons]\nTheme=breeze-dark\n")]);
        assert_eq!(
            detect_theme_with(Some(&kde), &d("kde"), None, &no_cmd).unwrap(),
            "breeze-dark"
        );
        let lx = home_with(&[(".config/lxqt/lxqt.conf", "[General]\nicon_theme=Papirus\n")]);
        assert_eq!(
            detect_theme_with(Some(&lx), &d("lxqt"), None, &no_cmd).unwrap(),
            "Papirus"
        );
        // XFCE without xfconf-query: falls back to the GTK settings file
        let gtk = home_with(&[(
            ".config/gtk-3.0/settings.ini",
            "[Settings]\ngtk-icon-theme-name=Numix\n",
        )]);
        assert_eq!(
            detect_theme_with(Some(&gtk), &d("xfce"), None, &no_cmd).unwrap(),
            "Numix"
        );
        // GTK2 rc file
        let rc = home_with(&[(".gtkrc-2.0", "gtk-icon-theme-name = \"Tango\"\n")]);
        assert_eq!(
            detect_theme_with(Some(&rc), &d("xfce"), None, &no_cmd).unwrap(),
            "Tango"
        );
        // nothing anywhere: Adwaita
        assert_eq!(
            detect_theme_with(Some(Path::new("/nonexistent")), &[], None, &no_cmd).unwrap(),
            "Adwaita"
        );
    }

    #[test]
    fn ini_parser_and_data_dirs() {
        let ini = parse_ini("[A]\nk = v\n# c\n[B]\nx=1\n");
        assert_eq!(ini["A"]["k"], "v");
        assert_eq!(ini["B"]["x"], "1");
        let dirs = system_data_dirs(Some(Path::new("/h")));
        assert!(!dirs.is_empty());
    }
}
