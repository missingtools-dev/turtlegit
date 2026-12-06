//! SFTP protocol version 3 (what OpenSSH's `sftp-server` speaks): packet types, attributes and
//! the encoding of strings and numbers. Pure data; no I/O besides reading one packet.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

pub const FXP_INIT: u8 = 1;
pub const FXP_VERSION: u8 = 2;
pub const FXP_OPEN: u8 = 3;
pub const FXP_CLOSE: u8 = 4;
pub const FXP_READ: u8 = 5;
pub const FXP_WRITE: u8 = 6;
pub const FXP_LSTAT: u8 = 7;
pub const FXP_FSTAT: u8 = 8;
pub const FXP_SETSTAT: u8 = 9;
pub const FXP_FSETSTAT: u8 = 10;
pub const FXP_OPENDIR: u8 = 11;
pub const FXP_READDIR: u8 = 12;
pub const FXP_REMOVE: u8 = 13;
pub const FXP_MKDIR: u8 = 14;
pub const FXP_RMDIR: u8 = 15;
pub const FXP_REALPATH: u8 = 16;
pub const FXP_STAT: u8 = 17;
pub const FXP_RENAME: u8 = 18;
pub const FXP_READLINK: u8 = 19;
pub const FXP_SYMLINK: u8 = 20;
pub const FXP_STATUS: u8 = 101;
pub const FXP_HANDLE: u8 = 102;
pub const FXP_DATA: u8 = 103;
pub const FXP_NAME: u8 = 104;
pub const FXP_ATTRS: u8 = 105;
pub const FXP_EXTENDED: u8 = 200;
pub const FXP_EXTENDED_REPLY: u8 = 201;

pub const FX_OK: u32 = 0;
pub const FX_EOF: u32 = 1;
pub const FX_NO_SUCH_FILE: u32 = 2;
pub const FX_PERMISSION_DENIED: u32 = 3;
pub const FX_FAILURE: u32 = 4;
pub const FX_BAD_MESSAGE: u32 = 5;
pub const FX_NO_CONNECTION: u32 = 6;
pub const FX_CONNECTION_LOST: u32 = 7;
pub const FX_OP_UNSUPPORTED: u32 = 8;

pub const OPEN_READ: u32 = 0x01;
pub const OPEN_WRITE: u32 = 0x02;
pub const OPEN_APPEND: u32 = 0x04;
pub const OPEN_CREAT: u32 = 0x08;
pub const OPEN_TRUNC: u32 = 0x10;
pub const OPEN_EXCL: u32 = 0x20;

const ATTR_SIZE: u32 = 0x01;
const ATTR_UIDGID: u32 = 0x02;
const ATTR_PERMISSIONS: u32 = 0x04;
const ATTR_ACMODTIME: u32 = 0x08;
const ATTR_EXTENDED: u32 = 0x8000_0000;

pub const S_IFMT: u32 = 0o170_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFREG: u32 = 0o100_000;
pub const S_IFLNK: u32 = 0o120_000;

/// The largest packet we accept from a server (OpenSSH sends at most about 256 KiB).
pub const MAX_PACKET: usize = 4 << 20;

/// File attributes; every field is optional (what the server sent, or what we want to change).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Attrs {
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// `st_mode`: file type bits and permission bits.
    pub perm: Option<u32>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
}

impl Attrs {
    pub fn file_type(&self) -> Option<u32> {
        self.perm.map(|p| p & S_IFMT)
    }
    pub fn is_dir(&self) -> bool {
        self.file_type() == Some(S_IFDIR)
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type() == Some(S_IFLNK)
    }
    pub fn is_regular(&self) -> bool {
        self.file_type() == Some(S_IFREG)
    }
    /// Permission bits only (`0o7777`).
    pub fn mode_bits(&self) -> u32 {
        self.perm.unwrap_or(0) & 0o7777
    }
}

/// Builds a packet body.
#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
        self
    }
    pub fn path(&mut self, p: &std::path::Path) -> &mut Self {
        self.bytes(p.as_os_str().as_bytes())
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    pub fn attrs(&mut self, a: &Attrs) -> &mut Self {
        let mut flags = 0;
        if a.size.is_some() {
            flags |= ATTR_SIZE;
        }
        if a.uid.is_some() && a.gid.is_some() {
            flags |= ATTR_UIDGID;
        }
        if a.perm.is_some() {
            flags |= ATTR_PERMISSIONS;
        }
        if a.atime.is_some() && a.mtime.is_some() {
            flags |= ATTR_ACMODTIME;
        }
        self.u32(flags);
        if let Some(s) = a.size {
            self.u64(s);
        }
        if let (Some(u), Some(g)) = (a.uid, a.gid) {
            self.u32(u).u32(g);
        }
        if let Some(p) = a.perm {
            self.u32(p);
        }
        if let (Some(at), Some(mt)) = (a.atime, a.mtime) {
            self.u32(at).u32(mt);
        }
        self
    }
}

/// Reads a packet body; every getter fails on a truncated packet instead of panicking.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

fn short() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated SFTP packet")
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(short());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }
    /// A length-prefixed byte string.
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn os_string(&mut self) -> io::Result<OsString> {
        Ok(OsString::from_vec(self.bytes()?.to_vec()))
    }
    pub fn string(&mut self) -> io::Result<String> {
        Ok(String::from_utf8_lossy(self.bytes()?).into_owned())
    }
    pub fn attrs(&mut self) -> io::Result<Attrs> {
        let flags = self.u32()?;
        let mut a = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.uid = Some(self.u32()?);
            a.gid = Some(self.u32()?);
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.perm = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            a.atime = Some(self.u32()?);
            a.mtime = Some(self.u32()?);
        }
        if flags & ATTR_EXTENDED != 0 {
            let n = self.u32()?;
            for _ in 0..n {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Ok(a)
    }
}

/// One packet off the wire: its type and the rest (request id included for replies).
#[derive(Debug)]
pub struct Packet {
    pub ty: u8,
    pub body: Vec<u8>,
}

/// Read one packet (`u32 length`, `u8 type`, body).
pub fn read_packet(r: &mut dyn Read) -> io::Result<Packet> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > MAX_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad SFTP packet length {n}"),
        ));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    let ty = buf.remove(0);
    Ok(Packet { ty, body: buf })
}

/// Serialise a packet: length, type, body.
pub fn frame(ty: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 5);
    v.extend_from_slice(&((body.len() + 1) as u32).to_be_bytes());
    v.push(ty);
    v.extend_from_slice(body);
    v
}

/// `(owner, group)` names from the `ls -l` style long name of a directory entry
/// (`-rw-r--r--    1 alice    users        1234 Jan  1 12:00 name`).
pub fn owner_group_of_longname(long: &str) -> Option<(String, String)> {
    let mut it = long.split_whitespace();
    let _mode = it.next()?;
    let _links = it.next()?;
    let owner = it.next()?;
    let group = it.next()?;
    Some((owner.to_string(), group.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attrs_round_trip_with_every_field() {
        let a = Attrs {
            size: Some(1 << 40),
            uid: Some(1000),
            gid: Some(100),
            perm: Some(S_IFREG | 0o640),
            atime: Some(5),
            mtime: Some(6),
        };
        let mut w = Writer::default();
        w.attrs(&a);
        assert_eq!(Reader::new(&w.0).attrs().unwrap(), a);
        assert!(a.is_regular() && !a.is_dir());
        assert_eq!(a.mode_bits(), 0o640);
    }

    #[test]
    fn partial_attrs_only_send_complete_pairs() {
        let a = Attrs {
            uid: Some(1),
            perm: Some(0o755),
            atime: Some(1),
            ..Default::default()
        };
        let mut w = Writer::default();
        w.attrs(&a);
        let back = Reader::new(&w.0).attrs().unwrap();
        assert_eq!(back.perm, Some(0o755));
        assert_eq!(
            (back.uid, back.atime),
            (None, None),
            "a lone uid or atime is dropped"
        );
    }

    #[test]
    fn truncated_packets_are_errors_not_panics() {
        for n in 0..8 {
            let mut r = Reader::new(&[0, 0, 0, 9, 1][..n.min(5)]);
            let _ = r.bytes();
        }
        assert!(Reader::new(&[0, 0, 0]).u32().is_err());
        assert!(Reader::new(&[0, 0, 0, 5, b'a']).bytes().is_err());
        assert!(Reader::new(&[0, 0, 0, 1, 0, 0, 0, 4]).attrs().is_err());
    }

    #[test]
    fn packets_are_framed_and_oversized_ones_refused() {
        let f = frame(FXP_STATUS, &[1, 2, 3]);
        let p = read_packet(&mut &f[..]).unwrap();
        assert_eq!((p.ty, p.body), (FXP_STATUS, vec![1, 2, 3]));
        let huge = ((MAX_PACKET + 1) as u32).to_be_bytes();
        assert!(read_packet(&mut &huge[..]).is_err());
        assert!(read_packet(&mut &[0u8, 0, 0, 0][..]).is_err());
    }

    #[test]
    fn owner_and_group_come_from_the_long_name() {
        let l = "-rw-r--r--    1 alice    users        1234 Jan  1 12:00 a b.txt";
        assert_eq!(
            owner_group_of_longname(l),
            Some(("alice".into(), "users".into()))
        );
        assert_eq!(owner_group_of_longname("x"), None);
    }
}
