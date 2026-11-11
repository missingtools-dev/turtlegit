//! Binary framing and the primitive encoders/decoders of the administrator protocol.
//!
//! Frame layout (all integers little endian):
//!
//! ```text
//! u32 len        number of bytes after this field (kind + id + body), at most MAX_FRAME
//! u8  kind       see `proto::kind`
//! u64 id         request id (0 for connection-level frames)
//! ..  body       kind specific; for data frames the raw bytes, no encoding
//! ```
//!
//! No `serde_json`: it is not a dependency of the workspace and a hand-written format keeps file
//! chunks raw (no base64) at a few hundred lines of code. The decoder never trusts a length: counts
//! and string sizes are checked against the bytes that are actually left, so random or truncated
//! input yields an error and never a panic or a huge allocation.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Largest accepted frame (header excluded): 4 MiB. Data chunks are 256 KiB.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("frame is truncated")]
    Truncated,
    #[error("frame larger than the {MAX_FRAME} byte limit")]
    TooLarge,
    #[error("invalid message: {0}")]
    Invalid(&'static str),
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub id: u64,
    pub body: Vec<u8>,
}

/// Read one frame. `Ok(None)` is a clean end of stream (EOF exactly at a frame boundary).
pub fn read_frame<R: Read + ?Sized>(r: &mut R) -> Result<Option<Frame>, WireError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(WireError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME + 9 {
        return Err(WireError::TooLarge);
    }
    if len < 9 {
        return Err(WireError::Invalid("frame shorter than its header"));
    }
    let mut head = [0u8; 9];
    read_exact_or_truncated(r, &mut head)?;
    let mut body = Vec::new();
    // Read through `take` so a lying length cannot make us allocate more than arrives.
    let want = len - 9;
    r.take(want as u64).read_to_end(&mut body)?;
    if body.len() != want {
        return Err(WireError::Truncated);
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(&head[1..9]);
    Ok(Some(Frame {
        kind: head[0],
        id: u64::from_le_bytes(id),
        body,
    }))
}

fn read_exact_or_truncated<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> Result<(), WireError> {
    match r.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(WireError::Truncated),
        Err(e) => Err(e.into()),
    }
}

/// Write one frame and flush.
pub fn write_frame<W: Write + ?Sized>(
    w: &mut W,
    kind: u8,
    id: u64,
    body: &[u8],
) -> Result<(), WireError> {
    if body.len() > MAX_FRAME {
        return Err(WireError::TooLarge);
    }
    let len = (body.len() + 9) as u32;
    let mut head = [0u8; 13];
    head[..4].copy_from_slice(&len.to_le_bytes());
    head[4] = kind;
    head[5..13].copy_from_slice(&id.to_le_bytes());
    w.write_all(&head)?;
    w.write_all(body)?;
    w.flush()?;
    Ok(())
}

/// Body builder.
#[derive(Debug, Default)]
pub struct Enc {
    pub buf: Vec<u8>,
}

impl Enc {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v);
        self
    }
    pub fn str(&mut self, v: &str) -> &mut Self {
        self.bytes(v.as_bytes())
    }
    pub fn os(&mut self, v: &OsStr) -> &mut Self {
        self.bytes(v.as_bytes())
    }
    pub fn opt_u32(&mut self, v: Option<u32>) -> &mut Self {
        match v {
            Some(x) => self.u8(1).u32(x),
            None => self.u8(0),
        }
    }
    pub fn time(&mut self, t: Option<SystemTime>) -> &mut Self {
        match t {
            None => self.u8(0),
            Some(t) => {
                let (secs, nanos) = match t.duration_since(UNIX_EPOCH) {
                    Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
                    Err(e) => {
                        let d = e.duration();
                        // Floor towards minus infinity so `nanos` stays in 0..1e9.
                        if d.subsec_nanos() == 0 {
                            (-(d.as_secs() as i64), 0)
                        } else {
                            (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
                        }
                    }
                };
                self.u8(1).i64(secs).u32(nanos)
            }
        }
    }
}

/// Body reader; every accessor checks the remaining length.
#[derive(Debug)]
pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    /// All of the rest (raw data bodies).
    pub fn rest(&mut self) -> &'a [u8] {
        let r = &self.buf[self.pos..];
        self.pos = self.buf.len();
        r
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        if self.remaining() < n {
            return Err(WireError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    pub fn bool(&mut self) -> Result<bool, WireError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(WireError::Invalid("bad bool")),
        }
    }
    pub fn u32(&mut self) -> Result<u32, WireError> {
        let mut a = [0u8; 4];
        a.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(a))
    }
    pub fn u64(&mut self) -> Result<u64, WireError> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(a))
    }
    pub fn i64(&mut self) -> Result<i64, WireError> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(i64::from_le_bytes(a))
    }
    pub fn bytes(&mut self) -> Result<&'a [u8], WireError> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn string(&mut self) -> Result<String, WireError> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| WireError::Invalid("not UTF-8"))
    }
    pub fn os(&mut self) -> Result<OsString, WireError> {
        Ok(OsString::from_vec(self.bytes()?.to_vec()))
    }
    pub fn path(&mut self) -> Result<PathBuf, WireError> {
        Ok(PathBuf::from(self.os()?))
    }
    pub fn opt_u32(&mut self) -> Result<Option<u32>, WireError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u32()?)),
            _ => Err(WireError::Invalid("bad option tag")),
        }
    }
    pub fn time(&mut self) -> Result<Option<SystemTime>, WireError> {
        match self.u8()? {
            0 => Ok(None),
            1 => {
                let secs = self.i64()?;
                let nanos = self.u32()?;
                if nanos >= 1_000_000_000 {
                    return Err(WireError::Invalid("bad nanoseconds"));
                }
                let t = if secs >= 0 {
                    UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos))
                } else {
                    UNIX_EPOCH
                        .checked_sub(Duration::from_secs(secs.unsigned_abs()))
                        .and_then(|t| t.checked_add(Duration::new(0, nanos)))
                };
                t.map(Some).ok_or(WireError::Invalid("time out of range"))
            }
            _ => Err(WireError::Invalid("bad option tag")),
        }
    }
    /// An element count that cannot exceed the remaining bytes (each element is at least 1 byte).
    pub fn count(&mut self) -> Result<usize, WireError> {
        let n = self.u32()? as usize;
        if n > self.remaining() {
            return Err(WireError::Truncated);
        }
        Ok(n)
    }
    /// Fails when bytes are left over (strict decoding of fixed-size messages).
    pub fn finish(&self) -> Result<(), WireError> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(WireError::Invalid("trailing bytes"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trip() {
        let mut v = Vec::new();
        write_frame(&mut v, 7, 99, b"hello").unwrap();
        write_frame(&mut v, 8, 0, b"").unwrap();
        let mut c = Cursor::new(v);
        let f = read_frame(&mut c).unwrap().unwrap();
        assert_eq!((f.kind, f.id, f.body.as_slice()), (7, 99, &b"hello"[..]));
        let f = read_frame(&mut c).unwrap().unwrap();
        assert_eq!((f.kind, f.id, f.body.len()), (8, 0, 0));
        assert!(read_frame(&mut c).unwrap().is_none());
    }

    #[test]
    fn oversized_and_short_frames_are_rejected() {
        let mut v = Vec::new();
        v.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(v)),
            Err(WireError::TooLarge)
        ));
        let v = 3u32.to_le_bytes().to_vec();
        assert!(matches!(
            read_frame(&mut Cursor::new(v)),
            Err(WireError::Invalid(_))
        ));
        let big = vec![0u8; MAX_FRAME + 1];
        assert!(write_frame(&mut Vec::new(), 1, 1, &big).is_err());
    }

    #[test]
    fn truncated_frame_is_an_error_not_eof() {
        let mut v = Vec::new();
        write_frame(&mut v, 1, 1, b"abcdef").unwrap();
        for cut in 1..v.len() {
            let r = read_frame(&mut Cursor::new(v[..cut].to_vec()));
            assert!(r.is_err(), "cut at {cut} must fail");
        }
    }

    #[test]
    fn primitives_round_trip() {
        let t = UNIX_EPOCH + Duration::new(1_700_000_000, 123);
        let before = UNIX_EPOCH - Duration::new(5, 250_000_000);
        let mut e = Enc::new();
        e.u8(1)
            .bool(true)
            .u32(7)
            .u64(8)
            .i64(-9)
            .str("héllo")
            .opt_u32(Some(3))
            .opt_u32(None)
            .time(Some(t))
            .time(Some(before))
            .time(None);
        let mut d = Dec::new(&e.buf);
        assert_eq!(d.u8().unwrap(), 1);
        assert!(d.bool().unwrap());
        assert_eq!(d.u32().unwrap(), 7);
        assert_eq!(d.u64().unwrap(), 8);
        assert_eq!(d.i64().unwrap(), -9);
        assert_eq!(d.string().unwrap(), "héllo");
        assert_eq!(d.opt_u32().unwrap(), Some(3));
        assert_eq!(d.opt_u32().unwrap(), None);
        assert_eq!(d.time().unwrap(), Some(t));
        assert_eq!(d.time().unwrap(), Some(before));
        assert_eq!(d.time().unwrap(), None);
        d.finish().unwrap();
    }

    #[test]
    fn decoder_rejects_garbage_without_panicking() {
        // Small deterministic xorshift: no rand dependency.
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..5000 {
            let n = (next() % 64) as usize;
            let buf: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let mut d = Dec::new(&buf);
            let _ = d.bytes();
            let _ = d.count();
            let _ = d.time();
            let _ = d.opt_u32();
            let _ = d.string();
            let _ = read_frame(&mut Cursor::new(buf));
        }
    }

    #[test]
    fn lying_counts_do_not_allocate() {
        let mut e = Enc::new();
        e.u32(u32::MAX);
        assert!(Dec::new(&e.buf).count().is_err());
        assert!(Dec::new(&e.buf).bytes().is_err());
    }
}
