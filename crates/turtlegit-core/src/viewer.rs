//! Core of the F3 file viewer: binary detection, a line index for random access
//! into large text files, and hex-dump rows. No UI code and no whole-file loads:
//! only the requested window of the file is read.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Bytes of leading data inspected to decide between text and binary.
const SNIFF_LEN: usize = 8192;
/// Lines longer than this are cut for display (the index still counts them as one line).
pub const MAX_DISPLAY_LINE: usize = 4000;

/// Heuristic: NUL bytes, or more than ~10% bytes that are control characters or
/// invalid UTF-8, mean binary. A UTF-8 sequence cut off at the end of the sample is tolerated.
pub fn looks_binary(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let text = match std::str::from_utf8(sample) {
        Ok(s) => s,
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&sample[..e.valid_up_to()]).unwrap_or("")
        }
        Err(_) => return true,
    };
    let bad = text
        .chars()
        .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t' | '\x0c' | '\x1b'))
        .count();
    bad * 10 > text.chars().count().max(1)
}

/// Read the first bytes of `path` and apply [`looks_binary`].
pub fn is_binary_file(path: &Path) -> io::Result<bool> {
    let mut buf = vec![0u8; SNIFF_LEN];
    let n = File::open(path)?.read(&mut buf)?;
    Ok(looks_binary(&buf[..n]))
}

/// Byte offsets of every line start, built by one streaming pass.
#[derive(Debug, Clone)]
pub struct LineIndex {
    path: PathBuf,
    /// `starts[i]` = byte offset where line `i` begins; one extra entry for end-of-file.
    starts: Vec<u64>,
}

impl LineIndex {
    /// Scan the file. `cancelled` is polled between chunks; `None` is returned if it fires.
    pub fn build(path: &Path, cancelled: &dyn Fn() -> bool) -> io::Result<Option<LineIndex>> {
        let mut f = File::open(path)?;
        let mut starts = vec![0u64];
        let mut buf = vec![0u8; 1 << 20];
        let mut pos = 0u64;
        loop {
            if cancelled() {
                return Ok(None);
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            for (i, &b) in buf[..n].iter().enumerate() {
                if b == b'\n' {
                    starts.push(pos + i as u64 + 1);
                }
            }
            pos += n as u64;
        }
        // A file ending without a newline still has a last line; one ending with
        // a newline must not report a phantom empty line.
        if starts.last() != Some(&pos) {
            starts.push(pos);
        }
        Ok(Some(LineIndex {
            path: path.to_path_buf(),
            starts,
        }))
    }

    /// Number of lines.
    pub fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Length in bytes of the longest line (an upper bound for its width in
    /// characters), capped at the display limit.
    pub fn max_line_len(&self) -> usize {
        self.starts
            .windows(2)
            .map(|w| (w[1] - w[0]) as usize)
            .max()
            .unwrap_or(0)
            .min(MAX_DISPLAY_LINE + 1)
    }

    /// Text of lines `first .. first + count` (clamped), lossy UTF-8, without line
    /// terminators, long lines cut at [`MAX_DISPLAY_LINE`] characters with `…`.
    pub fn lines(&self, first: usize, count: usize) -> io::Result<Vec<String>> {
        let first = first.min(self.len());
        let last = (first + count).min(self.len());
        if first == last {
            return Ok(Vec::new());
        }
        let (from, to) = (self.starts[first], self.starts[last]);
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(from))?;
        let mut buf = vec![0u8; (to - from) as usize];
        f.read_exact(&mut buf)?;
        let mut out = Vec::with_capacity(last - first);
        for i in first..last {
            let a = (self.starts[i] - from) as usize;
            let b = (self.starts[i + 1] - from) as usize;
            let mut raw = &buf[a..b];
            if raw.last() == Some(&b'\n') {
                raw = &raw[..raw.len() - 1];
            }
            if raw.last() == Some(&b'\r') {
                raw = &raw[..raw.len() - 1];
            }
            let s = String::from_utf8_lossy(raw);
            out.push(if s.chars().count() > MAX_DISPLAY_LINE {
                let mut cut: String = s.chars().take(MAX_DISPLAY_LINE).collect();
                cut.push('…');
                cut
            } else {
                s.into_owned()
            });
        }
        Ok(out)
    }

    /// First line at or after `from_line` containing `needle` (case-insensitive), wrapping once.
    pub fn find(&self, needle: &str, from_line: usize) -> io::Result<Option<usize>> {
        if needle.is_empty() || self.is_empty() {
            return Ok(None);
        }
        let needle = needle.to_lowercase();
        let n = self.len();
        const BATCH: usize = 2000;
        let mut scanned = 0;
        let mut line = from_line.min(n - 1);
        while scanned < n {
            let take = BATCH.min(n - line).min(n - scanned);
            for (i, l) in self.lines(line, take)?.iter().enumerate() {
                if l.to_lowercase().contains(&needle) {
                    return Ok(Some(line + i));
                }
            }
            scanned += take;
            line = (line + take) % n;
        }
        Ok(None)
    }
}

/// One row of a hex dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexRow {
    pub offset: u64,
    /// Space-separated hex pairs, padded to the row width, e.g. `48 65 6c 6c ...`.
    pub hex: String,
    /// Printable ASCII, `.` for everything else.
    pub ascii: String,
}

/// Number of rows needed for a file of `len` bytes at `width` bytes per row.
pub fn hex_row_count(len: u64, width: usize) -> u64 {
    len.div_ceil(width as u64)
}

/// `count` rows starting at row `first_row`, `width` bytes per row (default 16).
pub fn hex_rows(
    path: &Path,
    first_row: u64,
    count: usize,
    width: usize,
) -> io::Result<Vec<HexRow>> {
    let width = width.max(1);
    let mut f = File::open(path)?;
    let start = first_row * width as u64;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; count * width];
    let mut got = 0;
    while got < buf.len() {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(buf[..got]
        .chunks(width)
        .enumerate()
        .map(|(i, chunk)| {
            let mut hex = String::with_capacity(width * 3);
            for (j, b) in chunk.iter().enumerate() {
                if j > 0 {
                    hex.push(' ');
                }
                hex.push_str(&format!("{b:02x}"));
            }
            for _ in chunk.len()..width {
                hex.push_str("   ");
            }
            let ascii = chunk
                .iter()
                .map(|&b| {
                    if (0x20..0x7f).contains(&b) {
                        b as char
                    } else {
                        '.'
                    }
                })
                .collect();
            HexRow {
                offset: start + (i * width) as u64,
                hex: hex.trim_end().to_string(),
                ascii,
            }
        })
        .collect())
}

impl LineIndex {
    /// Last line at or before `from_line` containing `needle` (case-insensitive),
    /// searching backwards and wrapping once.
    pub fn find_prev(&self, needle: &str, from_line: usize) -> io::Result<Option<usize>> {
        if needle.is_empty() || self.is_empty() {
            return Ok(None);
        }
        let needle = needle.to_lowercase();
        let n = self.len();
        const BATCH: usize = 2000;
        let mut scanned = 0;
        // `end` is exclusive; the batch is [end - take, end).
        let mut end = from_line.min(n - 1) + 1;
        while scanned < n {
            let take = BATCH.min(end).min(n - scanned);
            let first = end - take;
            let lines = self.lines(first, take)?;
            for (i, l) in lines.iter().enumerate().rev() {
                if l.to_lowercase().contains(&needle) {
                    return Ok(Some(first + i));
                }
            }
            scanned += take;
            end = if first == 0 { n } else { first };
        }
        Ok(None)
    }
}

#[cfg(test)]
mod find_prev_tests {
    use super::*;

    #[test]
    fn find_prev_goes_backwards_and_wraps() {
        let p = std::env::temp_dir().join(format!("tg-viewer-prev-{}", std::process::id()));
        std::fs::write(&p, b"alpha\nBeta\ngamma\nbeta again\ndelta\n").unwrap();
        let ix = LineIndex::build(&p, &|| false).unwrap().unwrap();
        assert_eq!(ix.find_prev("beta", 4).unwrap(), Some(3));
        assert_eq!(ix.find_prev("beta", 3).unwrap(), Some(3));
        assert_eq!(ix.find_prev("beta", 2).unwrap(), Some(1));
        assert_eq!(ix.find_prev("alpha", 0).unwrap(), Some(0));
        assert_eq!(ix.find_prev("beta", 0).unwrap(), Some(3)); // wrapped
        assert_eq!(ix.find_prev("zzz", 2).unwrap(), None);
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmpfile(tag: &str, content: &[u8]) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "tg-viewer-{}-{}-{}",
            std::process::id(),
            tag,
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&p, content).unwrap();
        p
    }
    fn idx(content: &[u8]) -> (LineIndex, PathBuf) {
        let p = tmpfile("idx", content);
        (LineIndex::build(&p, &|| false).unwrap().unwrap(), p)
    }

    #[test]
    fn max_line_len_is_the_longest_line_in_bytes() {
        let (ix, p) = idx(b"ab\nabcdef\nabc\n");
        assert_eq!(ix.max_line_len(), 7); // "abcdef\n"
        let _ = std::fs::remove_file(p);
        let (empty, p) = idx(b"");
        assert_eq!(empty.max_line_len(), 0);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn binary_detection() {
        assert!(!looks_binary(b""));
        assert!(!looks_binary("héllo wörld\n\tтекст\r\n".as_bytes()));
        assert!(looks_binary(b"abc\0def"));
        assert!(looks_binary(&[0xff, 0xfe, 0xfd, 0x41, 0xfa]));
        assert!(looks_binary(&[1u8; 100]));
        // a multibyte char cut at the end of the sample is still text
        let mut s = "ab€".as_bytes().to_vec();
        s.pop();
        assert!(!looks_binary(&s));
    }

    #[test]
    fn line_index_counts_and_reads_lines() {
        let (ix, p) = idx(b"one\ntwo\r\nthree");
        assert_eq!(ix.len(), 3);
        assert_eq!(ix.lines(0, 10).unwrap(), ["one", "two", "three"]);
        assert_eq!(ix.lines(1, 1).unwrap(), ["two"]);
        assert!(ix.lines(5, 2).unwrap().is_empty());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn trailing_newline_has_no_phantom_line_and_empty_file_is_empty() {
        let (ix, p) = idx(b"a\nb\n");
        assert_eq!(ix.len(), 2);
        let _ = std::fs::remove_file(p);
        let (ix, p) = idx(b"");
        assert!(ix.is_empty());
        let _ = std::fs::remove_file(p);
        let (ix, p) = idx(b"\n\n");
        assert_eq!(ix.lines(0, 5).unwrap(), ["", ""]);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn long_lines_are_cut_and_invalid_utf8_is_lossy() {
        let mut c = "x".repeat(MAX_DISPLAY_LINE + 50).into_bytes();
        c.push(b'\n');
        c.extend_from_slice(&[b'a', 0xff, b'b']);
        let (ix, p) = idx(&c);
        let l = ix.lines(0, 2).unwrap();
        assert_eq!(l[0].chars().count(), MAX_DISPLAY_LINE + 1);
        assert!(l[0].ends_with('…'));
        assert_eq!(l[1], "a\u{fffd}b");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cancel_while_indexing() {
        let p = tmpfile("cancel", b"a\nb\n");
        assert!(LineIndex::build(&p, &|| true).unwrap().is_none());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn find_is_case_insensitive_and_wraps() {
        let (ix, p) = idx(b"alpha\nBeta\ngamma\nbeta again\n");
        assert_eq!(ix.find("BETA", 0).unwrap(), Some(1));
        assert_eq!(ix.find("beta", 2).unwrap(), Some(3));
        assert_eq!(ix.find("alpha", 2).unwrap(), Some(0)); // wrapped
        assert_eq!(ix.find("zzz", 0).unwrap(), None);
        assert_eq!(ix.find("", 0).unwrap(), None);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn hex_rows_format() {
        let p = tmpfile("hex", b"Hello, world!\x00\x01\xff abc");
        assert_eq!(hex_row_count(21, 16), 2);
        let rows = hex_rows(&p, 0, 5, 16).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].offset, 0);
        assert_eq!(
            rows[0].hex,
            "48 65 6c 6c 6f 2c 20 77 6f 72 6c 64 21 00 01 ff"
        );
        assert_eq!(rows[0].ascii, "Hello, world!...");
        assert_eq!(rows[1].offset, 16);
        assert_eq!(rows[1].hex, "20 61 62 63");
        assert_eq!(rows[1].ascii, " abc");
        let later = hex_rows(&p, 1, 1, 16).unwrap();
        assert_eq!(later[0].offset, 16);
        assert!(hex_rows(&p, 9, 1, 16).unwrap().is_empty());
        let _ = std::fs::remove_file(p);
    }
}
