//! The built-in formats: zip, 7z, tar, tar.gz and gz (pure Rust).

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

use super::{
    civil_to_unix, clean_name, link_is_safe, passes_symlink, safe_rel, unix_to_civil, walk_sources,
    ArchiveEntry, ArchiveError, CountRead, ExtractOptions, ExtractSummary, Level, PackProgress,
    Result, Selection, Tracker,
};

const CHUNK: usize = 64 * 1024;

pub(super) fn is_unsupported_7z(e: &ArchiveError) -> bool {
    matches!(e, ArchiveError::Unsupported(_))
}

// ------------------------------------------------------------- writing ---

/// Writes extracted items under the destination, applying the safety rules.
struct Sink<'a> {
    dest: &'a Path,
    opts: &'a ExtractOptions<'a>,
    summary: ExtractSummary,
}

impl<'a> Sink<'a> {
    fn new(dest: &'a Path, opts: &'a ExtractOptions<'a>) -> Self {
        Self {
            dest,
            opts,
            summary: ExtractSummary::default(),
        }
    }

    fn cancelled(&self) -> bool {
        (self.opts.cancel)()
    }

    fn skip(&mut self) {
        self.summary.skipped += 1;
    }

    fn dir(&mut self, rel: &Path) -> Result<()> {
        if passes_symlink(self.dest, rel) {
            self.skip();
            return Ok(());
        }
        fs::create_dir_all(self.dest.join(rel))
            .map_err(|e| ArchiveError::io(&format!("Cannot create {}", rel.display()), e))
    }

    /// Prepare the target of a file or link: `Ok(None)` = leave it alone (counted as skipped).
    fn target(&mut self, rel: &Path) -> Result<Option<PathBuf>> {
        if passes_symlink(self.dest, rel) {
            self.skip();
            return Ok(None);
        }
        let target = self.dest.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ArchiveError::io(&format!("Cannot create {}", parent.display()), e))?;
        }
        if let Ok(md) = fs::symlink_metadata(&target) {
            if !self.opts.overwrite || md.is_dir() {
                self.skip();
                return Ok(None);
            }
            fs::remove_file(&target)
                .map_err(|e| ArchiveError::io(&format!("Cannot replace {}", rel.display()), e))?;
        }
        Ok(Some(target))
    }

    fn file(
        &mut self,
        rel: &Path,
        reader: &mut dyn Read,
        mode: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<()> {
        let Some(target) = self.target(rel)? else {
            // still consume nothing: the caller drops the reader
            return Ok(());
        };
        let mut out = File::options()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| ArchiveError::io(&format!("Cannot write {}", rel.display()), e))?;
        let result = copy_cancellable(reader, &mut out, &|| self.cancelled());
        if let Err(e) = result {
            drop(out);
            let _ = fs::remove_file(&target);
            return Err(e);
        }
        if let Some(t) = mtime.filter(|t| *t >= 0) {
            let _ = out.set_modified(UNIX_EPOCH + Duration::from_secs(t as u64));
        }
        drop(out);
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            // no setuid / setgid / sticky from an archive
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(m & 0o777));
        }
        self.summary.files += 1;
        Ok(())
    }

    fn symlink(&mut self, rel: &Path, link_target: &Path) -> Result<()> {
        if !link_is_safe(rel, link_target) {
            self.skip();
            return Ok(());
        }
        let Some(target) = self.target(rel)? else {
            return Ok(());
        };
        std::os::unix::fs::symlink(link_target, &target)
            .map_err(|e| ArchiveError::io(&format!("Cannot link {}", rel.display()), e))?;
        self.summary.files += 1;
        Ok(())
    }
}

fn copy_cancellable(r: &mut dyn Read, w: &mut dyn Write, cancel: &dyn Fn() -> bool) -> Result<u64> {
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0;
    loop {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) => return Err(ArchiveError::io("Cannot read the archive", e)),
        };
        w.write_all(&buf[..n])
            .map_err(|e| ArchiveError::io("Cannot write", e))?;
        total += n as u64;
    }
}

fn open(path: &Path) -> Result<File> {
    File::open(path).map_err(|e| ArchiveError::io(&format!("Cannot open {}", path.display()), e))
}

// ------------------------------------------------------------------ zip ---

fn zip_err(e: zip::result::ZipError) -> ArchiveError {
    use zip::result::ZipError as Z;
    match e {
        Z::UnsupportedArchive(m) if m.to_lowercase().contains("password") => {
            ArchiveError::Encrypted
        }
        Z::UnsupportedArchive(m) => ArchiveError::Failed(format!("Unsupported zip: {m}")),
        other => ArchiveError::Failed(format!("Cannot read the zip: {other}")),
    }
}

fn zip_name<R: Read>(f: &zip::read::ZipFile<'_, R>) -> String {
    f.name().map(|n| clean_name(&n)).unwrap_or_default()
}

fn zip_mtime<R: Read>(f: &zip::read::ZipFile<'_, R>) -> Option<i64> {
    let d = f.last_modified()?;
    Some(civil_to_unix(
        i64::from(d.year()),
        i64::from(d.month()),
        i64::from(d.day()),
        i64::from(d.hour()),
        i64::from(d.minute()),
        i64::from(d.second()),
    ))
}

pub(super) fn list_zip(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let mut z = zip::ZipArchive::new(BufReader::new(open(path)?)).map_err(zip_err)?;
    let mut out = Vec::with_capacity(z.len());
    for i in 0..z.len() {
        let f = match z.by_index_raw(i) {
            Ok(f) => f,
            Err(e) => return Err(zip_err(e)),
        };
        let name = zip_name(&f);
        if name.is_empty() {
            continue;
        }
        out.push(ArchiveEntry {
            path: name,
            is_dir: f.is_dir(),
            size: f.size(),
            mtime: f.last_modified().map(|d| {
                civil_to_unix(
                    i64::from(d.year()),
                    i64::from(d.month()),
                    i64::from(d.day()),
                    i64::from(d.hour()),
                    i64::from(d.minute()),
                    i64::from(d.second()),
                )
            }),
        });
    }
    Ok(out)
}

pub(super) fn extract_zip(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let mut z =
        zip::ZipArchive::new(File::open(path).map_err(|e| ArchiveError::io("Cannot open", e))?)
            .map_err(zip_err)?;
    let mut sink = Sink::new(dest, opts);
    for i in 0..z.len() {
        if sink.cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        let mut f = z.by_index(i).map_err(zip_err)?;
        let name = zip_name(&f);
        if name.is_empty() || !sel.wants(&name) {
            continue;
        }
        let Some(rel) = safe_rel(&name) else {
            sink.skip();
            continue;
        };
        on_entry(&name);
        if f.is_dir() {
            sink.dir(&rel)?;
        } else if f.is_symlink() {
            let mut text = String::new();
            f.read_to_string(&mut text)
                .map_err(|e| ArchiveError::io("Cannot read a link", e))?;
            sink.symlink(&rel, Path::new(&text))?;
        } else {
            let (mode, mtime) = (f.unix_mode(), zip_mtime(&f));
            sink.file(&rel, &mut f, mode, mtime)?;
        }
    }
    Ok(sink.summary)
}

pub(super) fn create_zip(
    sources: &[PathBuf],
    out: &Path,
    level: Level,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&PackProgress),
) -> Result<usize> {
    use zip::write::SimpleFileOptions;
    let file = File::create(out).map_err(|e| ArchiveError::io("Cannot create the archive", e))?;
    let mut zw = zip::ZipWriter::new(io::BufWriter::new(file));
    let mut count = 0;
    let items = walk_sources(sources, out);
    let mut tr = Tracker::new(&items, on_entry);
    for (path, name, is_dir) in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        let md = fs::symlink_metadata(&path).map_err(|e| ArchiveError::io(&name, e))?;
        tr.start(
            &name,
            if md.file_type().is_file() {
                md.len()
            } else {
                0
            },
        );
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            md.permissions().mode() & 0o777
        };
        let mut opts = SimpleFileOptions::default()
            .compression_method(if level == Level::Store {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            })
            .compression_level(level.deflate_level())
            .unix_permissions(mode)
            .large_file(md.len() > u64::from(u32::MAX));
        if let Some(t) = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        {
            let (y, mo, d, h, mi, sec) = unix_to_civil(t.as_secs() as i64);
            if let Ok(dt) = zip::DateTime::from_date_and_time(
                y.clamp(1980, 2107) as u16,
                mo as u8,
                d as u8,
                h as u8,
                mi as u8,
                sec as u8,
            ) {
                opts = opts.last_modified_time(dt);
            }
        }
        if is_dir {
            zw.add_directory(&name, opts).map_err(zip_err)?;
        } else if md.file_type().is_symlink() {
            let target = fs::read_link(&path).map_err(|e| ArchiveError::io(&name, e))?;
            zw.add_symlink(&name, target.to_string_lossy(), opts)
                .map_err(zip_err)?;
            count += 1;
            tr.file_done();
        } else {
            zw.start_file(&name, opts).map_err(zip_err)?;
            let mut f = File::open(&path).map_err(|e| ArchiveError::io(&name, e))?;
            copy_cancellable(
                &mut CountRead {
                    inner: &mut f,
                    tracker: &mut tr,
                },
                &mut zw,
                cancel,
            )?;
            count += 1;
            tr.file_done();
        }
    }
    let mut w = zw.finish().map_err(zip_err)?;
    w.flush().map_err(|e| ArchiveError::io("Cannot write", e))?;
    Ok(count)
}

// ------------------------------------------------------------------ tar ---

fn tar_reader(path: &Path, gz: bool) -> Result<Box<dyn Read>> {
    let f = BufReader::new(open(path)?);
    Ok(if gz {
        Box::new(GzDecoder::new(f))
    } else {
        Box::new(f)
    })
}

fn tar_err(context: &str, e: io::Error) -> ArchiveError {
    ArchiveError::io(context, e)
}

pub(super) fn list_tar(path: &Path, gz: bool) -> Result<Vec<ArchiveEntry>> {
    let mut archive = tar::Archive::new(tar_reader(path, gz)?);
    let mut out = Vec::new();
    for entry in archive
        .entries()
        .map_err(|e| tar_err("Cannot read the tar", e))?
    {
        let entry = entry.map_err(|e| tar_err("Cannot read the tar", e))?;
        let ty = entry.header().entry_type();
        if !(ty.is_file() || ty.is_dir() || ty.is_symlink() || ty.is_hard_link()) {
            continue; // pax headers, devices, ...
        }
        let name = clean_name(
            &entry
                .path()
                .map_err(|e| tar_err("Bad name", e))?
                .to_string_lossy(),
        );
        if name.is_empty() {
            continue;
        }
        out.push(ArchiveEntry {
            path: name,
            is_dir: ty.is_dir(),
            size: entry.header().size().unwrap_or(0),
            mtime: entry.header().mtime().ok().map(|t| t as i64),
        });
    }
    Ok(out)
}

pub(super) fn extract_tar(
    path: &Path,
    gz: bool,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let mut archive = tar::Archive::new(tar_reader(path, gz)?);
    let mut sink = Sink::new(dest, opts);
    for entry in archive
        .entries()
        .map_err(|e| tar_err("Cannot read the tar", e))?
    {
        if sink.cancelled() {
            return Err(ArchiveError::Cancelled);
        }
        let mut entry = entry.map_err(|e| tar_err("Cannot read the tar", e))?;
        let ty = entry.header().entry_type();
        let name = clean_name(
            &entry
                .path()
                .map_err(|e| tar_err("Bad name", e))?
                .to_string_lossy(),
        );
        if name.is_empty() || !sel.wants(&name) {
            continue;
        }
        if !(ty.is_file() || ty.is_dir() || ty.is_symlink()) {
            if ty.is_hard_link() {
                sink.skip(); // hard links could point anywhere
            }
            continue;
        }
        let Some(rel) = safe_rel(&name) else {
            sink.skip();
            continue;
        };
        on_entry(&name);
        if ty.is_dir() {
            sink.dir(&rel)?;
        } else if ty.is_symlink() {
            match entry.link_name().map_err(|e| tar_err("Bad link", e))? {
                Some(t) => sink.symlink(&rel, &t)?,
                None => sink.skip(),
            }
        } else {
            let (mode, mtime) = (
                entry.header().mode().ok(),
                entry.header().mtime().ok().map(|t| t as i64),
            );
            sink.file(&rel, &mut entry, mode, mtime)?;
        }
    }
    Ok(sink.summary)
}

pub(super) fn create_tar(
    sources: &[PathBuf],
    out: &Path,
    gz: bool,
    level: Level,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&PackProgress),
) -> Result<usize> {
    let file = File::create(out).map_err(|e| ArchiveError::io("Cannot create the archive", e))?;
    let writer: Box<dyn Write> = if gz {
        Box::new(GzEncoder::new(io::BufWriter::new(file), level.gzip()))
    } else {
        Box::new(io::BufWriter::new(file))
    };
    let mut builder = tar::Builder::new(writer);
    builder.follow_symlinks(false);
    let mut count = 0;
    let items = walk_sources(sources, out);
    let mut tr = Tracker::new(&items, on_entry);
    for (path, name, is_dir) in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        let md = fs::symlink_metadata(&path).map_err(|e| ArchiveError::io(&name, e))?;
        let regular = md.file_type().is_file();
        tr.start(&name, if regular { md.len() } else { 0 });
        let res = if is_dir {
            builder.append_dir(&name, &path)
        } else if regular {
            // regular files go through a counting reader so the progress moves while they are read
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&md);
            File::open(&path).and_then(|f| {
                builder.append_data(
                    &mut header,
                    &name,
                    CountRead {
                        inner: f,
                        tracker: &mut tr,
                    },
                )
            })
        } else {
            builder.append_path_with_name(&path, &name)
        };
        res.map_err(|e| ArchiveError::io(&name, e))?;
        if !is_dir {
            count += 1;
            tr.file_done();
        }
    }
    let mut writer = builder
        .into_inner()
        .map_err(|e| ArchiveError::io("Cannot finish the tar", e))?;
    writer
        .flush()
        .map_err(|e| ArchiveError::io("Cannot write", e))?;
    drop(writer); // finishes the gzip stream
    Ok(count)
}

// ------------------------------------------------------------------- gz ---

/// The name a gzip file unpacks to: the file name without `.gz`.
fn gz_inner_name(path: &Path) -> String {
    let n = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    n.strip_suffix(".gz")
        .or_else(|| n.strip_suffix(".GZ"))
        .filter(|s| !s.is_empty())
        .unwrap_or(&n)
        .to_string()
}

pub(super) fn list_gz(path: &Path) -> Result<Vec<ArchiveEntry>> {
    // the last four bytes of a gzip file hold the size modulo 2^32
    let mut f = open(path)?;
    let md = f
        .metadata()
        .map_err(|e| ArchiveError::io("Cannot read", e))?;
    let size = if md.len() >= 4 {
        use std::io::{Seek, SeekFrom};
        let mut b = [0u8; 4];
        f.seek(SeekFrom::End(-4))
            .and_then(|_| f.read_exact(&mut b))
            .map_or(0, |()| u64::from(u32::from_le_bytes(b)))
    } else {
        0
    };
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    Ok(vec![ArchiveEntry {
        path: gz_inner_name(path),
        is_dir: false,
        size,
        mtime,
    }])
}

pub(super) fn extract_gz(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let name = gz_inner_name(path);
    let mut sink = Sink::new(dest, opts);
    if !sel.wants(&name) {
        return Ok(sink.summary);
    }
    let Some(rel) = safe_rel(&name) else {
        sink.skip();
        return Ok(sink.summary);
    };
    on_entry(&name);
    let mut dec = GzDecoder::new(BufReader::new(open(path)?));
    sink.file(&rel, &mut dec, None, None)?;
    Ok(sink.summary)
}

pub(super) fn create_gz(
    sources: &[PathBuf],
    out: &Path,
    level: Level,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&PackProgress),
) -> Result<usize> {
    let [src] = sources else {
        return Err(ArchiveError::Failed(
            "gz compresses one file; use tar.gz, zip or 7z for several".into(),
        ));
    };
    if !fs::metadata(src).is_ok_and(|m| m.is_file()) {
        return Err(ArchiveError::Failed(
            "gz compresses a single file, not a folder; use tar.gz, zip or 7z".into(),
        ));
    }
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size = fs::metadata(src).map_or(0, |m| m.len());
    let items = [(src.clone(), name.clone(), false)];
    let mut tr = Tracker::new(&items, on_entry);
    tr.start(&name, size);
    let mut input = CountRead {
        inner: BufReader::new(open(src)?),
        tracker: &mut tr,
    };
    let file = File::create(out).map_err(|e| ArchiveError::io("Cannot create the archive", e))?;
    let mut enc = GzEncoder::new(io::BufWriter::new(file), level.gzip());
    copy_cancellable(&mut input, &mut enc, cancel)?;
    tr.file_done();
    let mut w = enc
        .finish()
        .map_err(|e| ArchiveError::io("Cannot finish the gzip file", e))?;
    w.flush().map_err(|e| ArchiveError::io("Cannot write", e))?;
    Ok(1)
}

// ------------------------------------------------------------------- 7z ---

fn sz_err(e: sevenz_rust2::Error) -> ArchiveError {
    use sevenz_rust2::Error as E;
    match e {
        E::PasswordRequired | E::MaybeBadPassword(_) => ArchiveError::Encrypted,
        E::UnsupportedCompressionMethod(m) => {
            ArchiveError::Unsupported(format!("compression method {m}"))
        }
        E::Unsupported(m) => ArchiveError::Unsupported(m.into_owned()),
        E::ExternalUnsupported => ArchiveError::Unsupported("external header data".into()),
        other => ArchiveError::Failed(format!("7z: {other}")),
    }
}

fn nt_to_unix(t: sevenz_rust2::NtTime) -> Option<i64> {
    let st: SystemTime = t.into();
    st.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

pub(super) fn list_7z(path: &Path) -> Result<Vec<ArchiveEntry>> {
    let archive = sevenz_rust2::Archive::open(path).map_err(sz_err)?;
    Ok(archive
        .files
        .iter()
        .filter(|e| !e.is_anti_item)
        .filter_map(|e| {
            let name = clean_name(e.name());
            (!name.is_empty()).then(|| ArchiveEntry {
                path: name,
                is_dir: e.is_directory(),
                size: e.size(),
                mtime: e
                    .has_last_modified_date
                    .then(|| nt_to_unix(e.last_modified_date()))
                    .flatten(),
            })
        })
        .collect())
}

pub(super) fn extract_7z(
    path: &Path,
    dest: &Path,
    sel: &Selection,
    opts: &ExtractOptions<'_>,
    on_entry: &mut dyn FnMut(&str),
) -> Result<ExtractSummary> {
    let mut reader =
        sevenz_rust2::ArchiveReader::open(path, sevenz_rust2::Password::empty()).map_err(sz_err)?;
    let mut sink = Sink::new(dest, opts);
    let mut failure: Option<ArchiveError> = None;
    let result = reader.for_each_entries(|entry, data| {
        if sink.cancelled() {
            failure = Some(ArchiveError::Cancelled);
            return Err(sevenz_rust2::Error::Other("cancelled".into()));
        }
        let name = clean_name(entry.name());
        if name.is_empty() || entry.is_anti_item || !sel.wants(&name) {
            return Ok(true);
        }
        let Some(rel) = safe_rel(&name) else {
            sink.skip();
            return Ok(true);
        };
        on_entry(&name);
        let step = if entry.is_directory() {
            sink.dir(&rel)
        } else {
            let mtime = entry
                .has_last_modified_date
                .then(|| nt_to_unix(entry.last_modified_date()))
                .flatten();
            sink.file(&rel, data, None, mtime)
        };
        match step {
            Ok(()) => Ok(true),
            Err(e) => {
                failure = Some(e);
                Err(sevenz_rust2::Error::Other("stopped".into()))
            }
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    result.map_err(sz_err)?;
    Ok(sink.summary)
}

pub(super) fn create_7z(
    sources: &[PathBuf],
    out: &Path,
    level: Level,
    cancel: &dyn Fn() -> bool,
    on_entry: &mut dyn FnMut(&PackProgress),
) -> Result<usize> {
    let mut w = sevenz_rust2::ArchiveWriter::create(out).map_err(sz_err)?;
    w.set_content_methods(vec![match level {
        Level::Store => sevenz_rust2::EncoderMethod::COPY.into(),
        l => sevenz_rust2::encoder_options::Lzma2Options::from_level(l.lzma_preset()).into(),
    }]);
    let mut count = 0;
    let items = walk_sources(sources, out);
    let mut tr = Tracker::new(&items, on_entry);
    for (path, name, is_dir) in items {
        if cancel() {
            return Err(ArchiveError::Cancelled);
        }
        let md = fs::symlink_metadata(&path).map_err(|e| ArchiveError::io(&name, e))?;
        tr.start(
            &name,
            if md.file_type().is_file() {
                md.len()
            } else {
                0
            },
        );
        if md.file_type().is_symlink() {
            continue; // 7z has no portable links; they are left out
        }
        let entry = sevenz_rust2::ArchiveEntry::from_path(&path, name.clone());
        if is_dir {
            w.push_archive_entry::<File>(entry, None).map_err(sz_err)?;
        } else {
            let f = File::open(&path).map_err(|e| ArchiveError::io(&name, e))?;
            w.push_archive_entry(
                entry,
                Some(CountRead {
                    inner: f,
                    tracker: &mut tr,
                }),
            )
            .map_err(sz_err)?;
            count += 1;
            tr.file_done();
        }
    }
    w.finish()
        .map_err(|e| ArchiveError::io("Cannot finish the 7z", e))?;
    Ok(count)
}
