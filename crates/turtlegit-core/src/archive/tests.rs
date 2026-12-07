use super::*;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "tg-archive-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

/// proj/ { a.txt, run.sh (executable), sub/b.txt, sub/deep/c.txt, empty/ }
fn project(base: &Path) -> PathBuf {
    let p = base.join("proj");
    fs::create_dir_all(p.join("sub/deep")).unwrap();
    fs::create_dir_all(p.join("empty")).unwrap();
    fs::write(p.join("a.txt"), "alpha\n".repeat(200)).unwrap();
    fs::write(p.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(p.join("sub/b.txt"), "beta").unwrap();
    fs::write(p.join("sub/deep/c.txt"), "gamma").unwrap();
    p
}

fn no_cancel() -> bool {
    false
}

fn opts<'a>(tools: &'a Tools, overwrite: bool) -> ExtractOptions<'a> {
    ExtractOptions {
        overwrite,
        tools,
        cancel: &no_cancel,
    }
}

fn paths(entries: &[ArchiveEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.path.as_str()).collect()
}

fn check_tree(out: &Path) {
    assert_eq!(
        fs::read_to_string(out.join("proj/a.txt")).unwrap(),
        "alpha\n".repeat(200)
    );
    assert_eq!(
        fs::read_to_string(out.join("proj/sub/b.txt")).unwrap(),
        "beta"
    );
    assert_eq!(
        fs::read_to_string(out.join("proj/sub/deep/c.txt")).unwrap(),
        "gamma"
    );
    assert!(out.join("proj/empty").is_dir());
}

#[test]
fn round_trip_of_every_builtin_format() {
    let base = dir("rt");
    let p = project(&base);
    let tools = Tools::default();
    for kind in [
        ArchiveKind::Zip,
        ArchiveKind::SevenZ,
        ArchiveKind::TarGz,
        ArchiveKind::Tar,
    ] {
        let file = base.join(format!("out.{}", kind.extension()));
        let n = create(
            kind,
            std::slice::from_ref(&p),
            &file,
            &no_cancel,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(n, 4, "{kind:?}: four files");
        assert_eq!(detect(&file), Some(kind), "{kind:?}");
        let list = list(&file, kind, &tools).unwrap();
        for want in ["proj", "proj/a.txt", "proj/sub/deep/c.txt", "proj/empty"] {
            assert!(
                paths(&list).contains(&want),
                "{kind:?} lacks {want}: {:?}",
                paths(&list)
            );
        }
        let a = list.iter().find(|e| e.path == "proj/a.txt").unwrap();
        assert_eq!(a.size, 1200, "{kind:?}");
        assert!(
            a.mtime.is_some_and(|t| t > 1_600_000_000),
            "{kind:?} mtime {:?}",
            a.mtime
        );
        let out = base.join(format!("x-{}", kind.label()));
        let s = extract(
            &file,
            kind,
            &out,
            &Selection::default(),
            &opts(&tools, false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(s.files, 4, "{kind:?}");
        check_tree(&out);
        if kind != ArchiveKind::SevenZ {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(out.join("proj/run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755, "{kind:?} keeps the executable bit");
        }
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn gz_packs_and_unpacks_one_file() {
    let base = dir("gz");
    let p = project(&base);
    let file = base.join("a.txt.gz");
    create(
        ArchiveKind::Gz,
        &[p.join("a.txt")],
        &file,
        &no_cancel,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(detect(&file), Some(ArchiveKind::Gz));
    let tools = Tools::default();
    let l = list(&file, ArchiveKind::Gz, &tools).unwrap();
    assert_eq!((l[0].path.as_str(), l[0].size), ("a.txt", 1200));
    let out = base.join("o");
    extract(
        &file,
        ArchiveKind::Gz,
        &out,
        &Selection::default(),
        &opts(&tools, false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(out.join("a.txt")).unwrap(),
        "alpha\n".repeat(200)
    );
    // not for folders or several files
    assert!(create(
        ArchiveKind::Gz,
        std::slice::from_ref(&p),
        &base.join("d.gz"),
        &no_cancel,
        &mut |_| {}
    )
    .is_err());
    assert!(!base.join("d.gz").exists(), "no half-made file stays");
    assert!(create(
        ArchiveKind::Gz,
        &[p.join("a.txt"), p.join("run.sh")],
        &base.join("e.gz"),
        &no_cancel,
        &mut |_| {}
    )
    .is_err());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a_gz_holding_a_tar_is_a_tar_gz() {
    let base = dir("tgz");
    let p = project(&base);
    let file = base.join("backup.gz"); // misnamed
    create(ArchiveKind::TarGz, &[p], &file, &no_cancel, &mut |_| {}).unwrap();
    assert_eq!(detect(&file), Some(ArchiveKind::TarGz));
    assert_eq!(detect(Path::new("x.tgz")), Some(ArchiveKind::TarGz));
    assert_eq!(detect(Path::new("x.TAR.XZ")), Some(ArchiveKind::TarXz));
    assert_eq!(detect(Path::new("x.rar")), Some(ArchiveKind::Rar));
    assert_eq!(detect(Path::new("x.txt")), None);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn selection_extracts_files_and_folders() {
    let base = dir("sel");
    let p = project(&base);
    let tools = Tools::default();
    for kind in [ArchiveKind::Zip, ArchiveKind::SevenZ, ArchiveKind::TarGz] {
        let file = base.join(format!("s.{}", kind.extension()));
        create(
            kind,
            std::slice::from_ref(&p),
            &file,
            &no_cancel,
            &mut |_| {},
        )
        .unwrap();
        let out = base.join(format!("sel-{}", kind.label()));
        let sel = Selection::new(&["proj/sub".into(), "proj/a.txt".into()]);
        let s = extract(&file, kind, &out, &sel, &opts(&tools, false), &mut |_| {}).unwrap();
        assert_eq!(s.files, 3, "{kind:?}: a.txt, sub/b.txt, sub/deep/c.txt");
        assert!(out.join("proj/sub/deep/c.txt").exists());
        assert!(!out.join("proj/run.sh").exists(), "{kind:?}");
    }
    assert!(Selection::new(&["proj/sub".into()]).wants("proj/sub/b.txt"));
    assert!(
        !Selection::new(&["proj/su".into()]).wants("proj/sub/b.txt"),
        "whole names only"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn existing_files_are_kept_unless_overwrite_is_asked() {
    let base = dir("ow");
    let p = project(&base);
    let file = base.join("o.zip");
    create(ArchiveKind::Zip, &[p], &file, &no_cancel, &mut |_| {}).unwrap();
    let out = base.join("o");
    fs::create_dir_all(out.join("proj")).unwrap();
    fs::write(out.join("proj/a.txt"), "mine").unwrap();
    let tools = Tools::default();
    let s = extract(
        &file,
        ArchiveKind::Zip,
        &out,
        &Selection::default(),
        &opts(&tools, false),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!((s.files, s.skipped), (3, 1));
    assert_eq!(fs::read_to_string(out.join("proj/a.txt")).unwrap(), "mine");
    let s = extract(
        &file,
        ArchiveKind::Zip,
        &out,
        &Selection::default(),
        &opts(&tools, true),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(s.skipped, 0);
    assert_eq!(
        fs::read_to_string(out.join("proj/a.txt")).unwrap(),
        "alpha\n".repeat(200)
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn path_rules() {
    assert_eq!(safe_rel("a/b.txt"), Some(PathBuf::from("a/b.txt")));
    assert_eq!(safe_rel("./a//b"), Some(PathBuf::from("a/b")));
    assert_eq!(
        safe_rel("dir\\file.txt"),
        Some(PathBuf::from("dir/file.txt"))
    );
    for bad in ["../x", "a/../../x", "/etc/passwd", "a/..", "", "."] {
        assert_eq!(safe_rel(bad), None, "{bad:?}");
    }
    assert!(link_is_safe(Path::new("a/l"), Path::new("b.txt")));
    assert!(link_is_safe(Path::new("a/l"), Path::new("../top.txt")));
    assert!(!link_is_safe(Path::new("a/l"), Path::new("../../out")));
    assert!(!link_is_safe(Path::new("l"), Path::new("../out")));
    assert!(!link_is_safe(Path::new("l"), Path::new("/etc/passwd")));
    assert_eq!(clean_name("./a\\b/"), "a/b");
}

#[test]
fn zip_slip_names_are_skipped_not_written() {
    use std::io::Write;
    let base = dir("slip");
    let file = base.join("evil.zip");
    {
        let mut zw = zip::ZipWriter::new(fs::File::create(&file).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        zw.start_file("../evil.txt", o).unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.start_file("/abs.txt", o).unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.start_file("good.txt", o).unwrap();
        zw.write_all(b"fine").unwrap();
        zw.finish().unwrap();
    }
    let out = base.join("out");
    let tools = Tools::default();
    let s = extract(
        &file,
        ArchiveKind::Zip,
        &out,
        &Selection::default(),
        &opts(&tools, false),
        &mut |_| {},
    )
    .unwrap();
    // "../evil.txt" is refused; "/abs.txt" is made relative and lands inside the destination
    assert_eq!((s.files, s.skipped), (2, 1));
    assert!(!base.join("evil.txt").exists());
    assert!(out.join("good.txt").exists() && out.join("abs.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn tar_slip_and_hostile_links_are_skipped() {
    let base = dir("tarslip");
    let file = base.join("evil.tar");
    {
        let mut b = tar::Builder::new(fs::File::create(&file).unwrap());
        let mut file_header = |name: &str, data: &[u8]| {
            let mut h = tar::Header::new_gnu();
            // set the name bytes directly: `set_path` itself refuses ".."
            let raw = h.as_old_mut();
            raw.name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append(&h, data).unwrap();
        };
        file_header("../evil.txt", b"pwned");
        file_header("ok.txt", b"fine");
        let mut l = tar::Header::new_gnu();
        l.set_entry_type(tar::EntryType::Symlink);
        l.set_size(0);
        l.set_path("link").unwrap();
        l.set_link_name("/etc").unwrap();
        l.set_cksum();
        b.append(&l, &b""[..]).unwrap();
        // a file written "through" a link that was refused must not escape either
        let mut through = tar::Header::new_gnu();
        through.set_size(1);
        through.set_path("link/pwn.txt").unwrap();
        through.set_mode(0o644);
        through.set_cksum();
        b.append(&through, &b"x"[..]).unwrap();
        b.finish().unwrap();
    }
    let out = base.join("out");
    let tools = Tools::default();
    let s = extract(
        &file,
        ArchiveKind::Tar,
        &out,
        &Selection::default(),
        &opts(&tools, false),
        &mut |_| {},
    )
    .unwrap();
    assert!(!base.join("evil.txt").exists());
    assert!(out.join("ok.txt").exists());
    // "link/pwn.txt" makes a real folder inside the destination; the link itself must not exist
    assert!(
        !fs::symlink_metadata(out.join("link")).is_ok_and(|m| m.file_type().is_symlink()),
        "the hostile link was not created"
    );
    assert!(!Path::new("/etc/pwn.txt").exists());
    assert!(s.skipped >= 2, "{s:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn symlinks_survive_in_zip_and_tar_when_they_stay_inside() {
    let base = dir("links");
    let p = project(&base);
    std::os::unix::fs::symlink("a.txt", p.join("alias")).unwrap();
    let tools = Tools::default();
    for kind in [ArchiveKind::Zip, ArchiveKind::TarGz] {
        let file = base.join(format!("l.{}", kind.extension()));
        create(
            kind,
            std::slice::from_ref(&p),
            &file,
            &no_cancel,
            &mut |_| {},
        )
        .unwrap();
        let out = base.join(format!("lo-{}", kind.label()));
        extract(
            &file,
            kind,
            &out,
            &Selection::default(),
            &opts(&tools, false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            fs::read_link(out.join("proj/alias")).unwrap(),
            PathBuf::from("a.txt"),
            "{kind:?}"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn cancel_stops_creating_and_extracting_and_leaves_no_file() {
    let base = dir("cancel");
    let p = project(&base);
    let stop = AtomicBool::new(true);
    let cancelled = || stop.load(Ordering::SeqCst);
    for kind in [ArchiveKind::Zip, ArchiveKind::SevenZ, ArchiveKind::TarGz] {
        let file = base.join(format!("c.{}", kind.extension()));
        let r = create(
            kind,
            std::slice::from_ref(&p),
            &file,
            &cancelled,
            &mut |_| {},
        );
        assert!(matches!(r, Err(ArchiveError::Cancelled)), "{kind:?}");
        assert!(!file.exists(), "{kind:?}: no half archive");
    }
    let file = base.join("ok.zip");
    create(ArchiveKind::Zip, &[p], &file, &no_cancel, &mut |_| {}).unwrap();
    let tools = Tools::default();
    let o = ExtractOptions {
        overwrite: false,
        tools: &tools,
        cancel: &cancelled,
    };
    let r = extract(
        &file,
        ArchiveKind::Zip,
        &base.join("o"),
        &Selection::default(),
        &o,
        &mut |_| {},
    );
    assert!(matches!(r, Err(ArchiveError::Cancelled)));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn the_archive_is_not_packed_into_itself() {
    let base = dir("self");
    let p = project(&base);
    let file = p.join("self.zip"); // inside the folder being packed
    create(
        ArchiveKind::Zip,
        std::slice::from_ref(&p),
        &file,
        &no_cancel,
        &mut |_| {},
    )
    .unwrap();
    let l = list(&file, ArchiveKind::Zip, &Tools::default()).unwrap();
    assert!(!paths(&l).contains(&"proj/self.zip"));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn broken_archives_are_errors_not_panics() {
    let base = dir("broken");
    let tools = Tools::default();
    for (kind, name) in [
        (ArchiveKind::Zip, "b.zip"),
        (ArchiveKind::SevenZ, "b.7z"),
        (ArchiveKind::TarGz, "b.tar.gz"),
    ] {
        let f = base.join(name);
        fs::write(&f, b"this is not an archive at all").unwrap();
        assert!(list(&f, kind, &tools).is_err(), "{kind:?}");
    }
    assert!(list(&base.join("missing.zip"), ArchiveKind::Zip, &tools).is_err());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn tools_are_found_on_a_path_and_overrides_win() {
    use std::os::unix::fs::PermissionsExt;
    let base = dir("tools");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let make = |p: &Path| {
        fs::write(p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    make(&bin.join("7za"));
    make(&bin.join("unrar"));
    make(&bin.join("tar"));
    let path = std::env::join_paths([&bin]).unwrap();
    let t = Tools::detect_in(&ToolPaths::default(), &path);
    assert_eq!(t.sevenz, Some(bin.join("7za")));
    assert_eq!(t.unrar, Some(bin.join("unrar")));
    assert!(t.can_read(ArchiveKind::Rar) && t.can_read(ArchiveKind::TarXz));
    // a non-executable file is not a tool
    fs::write(bin.join("7zz"), "x").unwrap();
    assert_eq!(
        Tools::detect_in(&ToolPaths::default(), &path).sevenz,
        Some(bin.join("7za"))
    );
    let custom = base.join("my7z");
    make(&custom);
    let t = Tools::detect_in(
        &ToolPaths {
            sevenz: custom.to_string_lossy().into_owned(),
            unrar: "/nonexistent/unrar".into(),
        },
        &path,
    );
    assert_eq!(t.sevenz, Some(custom));
    assert_eq!(
        t.unrar,
        Some(bin.join("unrar")),
        "a wrong override falls back to the search"
    );
    let none = Tools::detect_in(&ToolPaths::default(), std::ffi::OsStr::new("/nonexistent"));
    assert!(none.sevenz.is_none() && !none.can_read(ArchiveKind::Rar));
    assert!(
        none.can_read(ArchiveKind::Zip) && none.can_read(ArchiveKind::Gz),
        "gz always works"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a_missing_tool_is_explained() {
    let base = dir("missing");
    let f = base.join("x.rar");
    fs::write(&f, b"Rar!").unwrap();
    let e = list(&f, ArchiveKind::Rar, &Tools::default()).unwrap_err();
    let text = e.to_string();
    assert!(
        text.contains("unrar or 7-Zip") && text.contains("Settings > Archive tools"),
        "{text}"
    );
    let _ = fs::remove_dir_all(&base);
}

/// With 7-Zip and tar installed: archives made by the built-in writer open with them and the other
/// way round (skipped when the programs are missing).
#[test]
fn external_tools_interoperate_when_present() {
    let tools = Tools::detect(&ToolPaths::default());
    let base = dir("ext");
    let p = project(&base);
    if let Some(sevenz) = tools.sevenz.clone() {
        // 7z listing and extraction of a 7z made by the built-in writer
        let file = base.join("e.7z");
        create(
            ArchiveKind::SevenZ,
            std::slice::from_ref(&p),
            &file,
            &no_cancel,
            &mut |_| {},
        )
        .unwrap();
        let l = super::external::list_7z(&file, &tools).unwrap();
        assert!(
            paths(&l).contains(&"proj/sub/deep/c.txt"),
            "{:?}",
            paths(&l)
        );
        let out = base.join("e-out");
        std::fs::create_dir_all(&out).unwrap();
        super::external::extract_7z(
            &file,
            &out,
            &Selection::new(&["proj/sub".into()]),
            &opts(&tools, false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(out.join("proj/sub/deep/c.txt")).unwrap(),
            "gamma"
        );
        assert!(!out.join("proj/a.txt").exists());
        // and a zip made by 7-Zip opens with the built-in reader
        let z = base.join("by7z.zip");
        let status = std::process::Command::new(&sevenz)
            .current_dir(&base)
            .args(["a", "-tzip", "-bd"])
            .arg(&z)
            .arg("proj")
            .output()
            .unwrap();
        assert!(status.status.success());
        let l = list(&z, ArchiveKind::Zip, &tools).unwrap();
        assert!(paths(&l).contains(&"proj/a.txt"));
    }
    if tools.tar.is_some()
        && find_in_path(&["xz"], &std::env::var_os("PATH").unwrap_or_default()).is_some()
    {
        let x = base.join("t.tar.xz");
        let status = std::process::Command::new("tar")
            .current_dir(&base)
            .args(["-cJf"])
            .arg(&x)
            .arg("proj")
            .output()
            .unwrap();
        assert!(status.status.success());
        assert_eq!(detect(&x), Some(ArchiveKind::TarXz));
        let l = list(&x, ArchiveKind::TarXz, &tools).unwrap();
        assert!(paths(&l).contains(&"proj/sub/b.txt"), "{:?}", paths(&l));
        let out = base.join("t-out");
        let s = extract(
            &x,
            ArchiveKind::TarXz,
            &out,
            &Selection::new(&["proj/sub/b.txt".into()]),
            &opts(&tools, false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(s.files, 1);
        assert_eq!(
            fs::read_to_string(out.join("proj/sub/b.txt")).unwrap(),
            "beta"
        );
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn names_for_packing_and_unpacking() {
    assert_eq!(extract_folder_name(Path::new("/x/photos.zip")), "photos");
    assert_eq!(extract_folder_name(Path::new("/x/src.tar.gz")), "src");
    assert_eq!(extract_folder_name(Path::new("/x/src.TGZ")), "src");
    assert_eq!(extract_folder_name(Path::new("/x/data.csv.gz")), "data.csv");
    assert_eq!(
        extract_folder_name(Path::new("/x/.zip")),
        ".zip",
        "nothing left of the name"
    );
    assert_eq!(extract_folder_name(Path::new("/x/readme")), "readme");

    let base = dir("names");
    let p = project(&base);
    assert_eq!(
        default_pack_name(&[p.join("a.txt")]),
        "a",
        "a file without its extension"
    );
    assert_eq!(default_pack_name(&[p.join("sub")]), "sub");
    assert_eq!(
        default_pack_name(&[p.join("a.txt"), p.join("run.sh")]),
        "proj",
        "the folder they are in"
    );
    assert_eq!(default_pack_name(&[]), "archive");
    assert_eq!(
        pack_file_name("backup", ArchiveKind::TarGz),
        "backup.tar.gz"
    );
    assert_eq!(
        pack_file_name(" backup.zip ", ArchiveKind::Zip),
        "backup.zip"
    );
    assert_eq!(
        pack_file_name("backup.zip", ArchiveKind::SevenZ),
        "backup.zip.7z"
    );
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn the_tools_report_says_what_works() {
    let none = tools_report(&Tools::default());
    assert!(none.contains("Built in: zip, 7z"));
    assert!(
        none.contains("7-Zip   not found") && none.contains("cannot be opened until"),
        "{none}"
    );
    let some = tools_report(&Tools {
        sevenz: Some("/usr/bin/7zz".into()),
        unrar: None,
        tar: Some("/usr/bin/tar".into()),
    });
    assert!(
        some.contains("found: /usr/bin/7zz") && some.contains("RAR archives: can be opened"),
        "{some}"
    );
}

#[test]
fn compression_levels_change_the_size_and_every_level_round_trips() {
    let base = dir("levels");
    let p = base.join("data");
    fs::create_dir_all(&p).unwrap();
    // compressible text
    fs::write(p.join("big.txt"), "the quick brown fox ".repeat(20_000)).unwrap();
    let tools = Tools::default();
    for kind in [ArchiveKind::Zip, ArchiveKind::SevenZ, ArchiveKind::TarGz] {
        let size_at = |level: Level| {
            let file = base.join(format!("l-{level:?}.{}", kind.extension()));
            let _ = fs::remove_file(&file);
            create_with_level(
                kind,
                level,
                std::slice::from_ref(&p),
                &file,
                &no_cancel,
                &mut |_| {},
            )
            .unwrap();
            let out = base.join(format!("o-{level:?}-{}", kind.extension()));
            extract(
                &file,
                kind,
                &out,
                &Selection::default(),
                &opts(&tools, false),
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(
                fs::read(out.join("data/big.txt")).unwrap().len(),
                400_000,
                "{kind:?} {level:?}"
            );
            fs::metadata(&file).unwrap().len()
        };
        let (store, normal) = (size_at(Level::Store), size_at(Level::Normal));
        assert!(store > 400_000, "{kind:?} stored is not smaller: {store}");
        assert!(
            normal < store / 4,
            "{kind:?} normal {normal} vs store {store}"
        );
        let _ = size_at(Level::Fast);
        let _ = size_at(Level::Best);
    }
    assert!(!ArchiveKind::Tar.has_levels() && ArchiveKind::Zip.has_levels());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn pack_progress_counts_bytes_and_files() {
    let base = dir("progress");
    let p = project(&base);
    // a bigger file so several reads are reported
    fs::write(p.join("big.bin"), vec![7u8; 300_000]).unwrap();
    let content: u64 = 1200 + 18 + 4 + 5 + 300_000;
    for kind in [
        ArchiveKind::Zip,
        ArchiveKind::SevenZ,
        ArchiveKind::TarGz,
        ArchiveKind::Tar,
    ] {
        let file = base.join(format!("p.{}", kind.extension()));
        let mut seen: Vec<PackProgress> = Vec::new();
        let n = create_progress(
            kind,
            Level::Normal,
            std::slice::from_ref(&p),
            &file,
            &no_cancel,
            &mut |pp| seen.push(pp.clone()),
        )
        .unwrap();
        let last = seen.last().expect("progress was reported");
        assert_eq!(n, 5, "{kind:?}");
        assert_eq!(last.total_size, content, "{kind:?}");
        assert_eq!(last.total_done, content, "{kind:?}");
        assert_eq!((last.files_done, last.files_total), (5, 5), "{kind:?}");
        assert!(
            seen.windows(2).all(|w| w[0].total_done <= w[1].total_done),
            "{kind:?}: never goes backwards"
        );
        assert!(
            seen.iter().filter(|s| s.name == "proj/big.bin").count() > 2,
            "{kind:?}: the big file reports several steps"
        );
    }
}

#[test]
fn pack_progress_for_a_single_gz() {
    let base = dir("progress-gz");
    let src = base.join("one.txt");
    fs::write(&src, vec![b'x'; 100_000]).unwrap();
    let out = base.join("one.txt.gz");
    let mut last = PackProgress::default();
    create_progress(
        ArchiveKind::Gz,
        Level::Normal,
        &[src],
        &out,
        &no_cancel,
        &mut |p| last = p.clone(),
    )
    .unwrap();
    assert_eq!((last.total_done, last.total_size), (100_000, 100_000));
    assert_eq!(last.files_done, 1);
}
