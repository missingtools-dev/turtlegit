//! An in-memory SFTP server for tests: a small file tree behind the real wire protocol, with
//! switches for the things that go wrong (short reads, denied paths, a dropped connection, slow
//! replies). It speaks version 3 like OpenSSH's `sftp-server`, including the same quirks
//! (`SYMLINK` argument order, `posix-rename@openssh.com`, `statvfs@openssh.com`).

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::client::Client;
use super::proto::*;

#[derive(Debug, Clone)]
pub enum Node {
    File(Vec<u8>),
    Dir,
    Link(PathBuf),
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub node: Node,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u32,
}

/// What the fake does wrong on request.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// Never return more than this many bytes for one read.
    pub max_read: Option<usize>,
    /// Paths (and everything below) that answer "permission denied".
    pub deny: Vec<PathBuf>,
    /// Close the connection after this many requests.
    pub drop_after: Option<usize>,
    /// Wait this long before answering a read.
    pub read_delay: Option<Duration>,
    /// Directory entries per `NAME` packet.
    pub entries_per_packet: Option<usize>,
}

pub struct Fake {
    pub tree: Arc<Mutex<BTreeMap<PathBuf, Entry>>>,
    pub faults: Arc<Mutex<Faults>>,
}

struct Open {
    path: PathBuf,
    /// For folders: names not yet sent.
    pending: Option<Vec<PathBuf>>,
}

fn norm(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

fn long_name(name: &str, e: &Entry) -> String {
    let (kind, size) = match &e.node {
        Node::Dir => ('d', 0),
        Node::Link(_) => ('l', 0),
        Node::File(d) => ('-', d.len()),
    };
    let mut perm = String::new();
    for shift in [6, 3, 0] {
        let b = (e.mode >> shift) & 7;
        perm.push(if b & 4 != 0 { 'r' } else { '-' });
        perm.push(if b & 2 != 0 { 'w' } else { '-' });
        perm.push(if b & 1 != 0 { 'x' } else { '-' });
    }
    format!("{kind}{perm}    1 user     group    {size:>8} Jan  1 00:00 {name}")
}

fn attrs_of(e: &Entry) -> Attrs {
    let (ty, size) = match &e.node {
        Node::Dir => (S_IFDIR, 4096),
        Node::Link(t) => (S_IFLNK, t.as_os_str().len() as u64),
        Node::File(d) => (S_IFREG, d.len() as u64),
    };
    Attrs {
        size: Some(size),
        uid: Some(e.uid),
        gid: Some(e.gid),
        perm: Some(ty | (e.mode & 0o7777)),
        atime: Some(e.mtime),
        mtime: Some(e.mtime),
    }
}

impl Fake {
    pub fn new() -> Fake {
        let mut tree = BTreeMap::new();
        for d in ["/", "/home", "/home/user"] {
            tree.insert(
                PathBuf::from(d),
                Entry {
                    node: Node::Dir,
                    mode: 0o755,
                    uid: 1000,
                    gid: 1000,
                    mtime: 1_700_000_000,
                },
            );
        }
        Fake {
            tree: Arc::new(Mutex::new(tree)),
            faults: Arc::default(),
        }
    }

    pub fn add_file(&self, path: &str, data: &[u8], mode: u32) {
        self.add(path, Node::File(data.to_vec()), mode);
    }

    pub fn add_dir(&self, path: &str) {
        self.add(path, Node::Dir, 0o755);
    }

    pub fn add_link(&self, path: &str, target: &str) {
        self.add(path, Node::Link(PathBuf::from(target)), 0o777);
    }

    fn add(&self, path: &str, node: Node, mode: u32) {
        self.tree.lock().unwrap().insert(
            norm(Path::new(path)),
            Entry {
                node,
                mode,
                uid: 1000,
                gid: 1000,
                mtime: 1_700_000_000,
            },
        );
    }

    pub fn file(&self, path: &str) -> Option<Vec<u8>> {
        match self.tree.lock().unwrap().get(&norm(Path::new(path)))?.node {
            Node::File(ref d) => Some(d.clone()),
            _ => None,
        }
    }

    pub fn entry(&self, path: &str) -> Option<Entry> {
        self.tree
            .lock()
            .unwrap()
            .get(&norm(Path::new(path)))
            .cloned()
    }

    /// Names directly inside `dir`.
    pub fn names(&self, dir: &str) -> Vec<String> {
        let dir = norm(Path::new(dir));
        self.tree
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.parent() == Some(dir.as_path()) && **k != dir)
            .map(|k| k.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    pub fn exists(&self, path: &str) -> bool {
        self.entry(path).is_some()
    }

    /// Start serving on a socket pair and return a connected client.
    pub fn connect(&self) -> Client {
        let (a, b) = UnixStream::pair().expect("socket pair");
        let (tree, faults) = (Arc::clone(&self.tree), Arc::clone(&self.faults));
        std::thread::spawn(move || serve(b, tree, faults));
        let reader = a.try_clone().expect("clone");
        Client::connect(Box::new(reader), Box::new(a)).expect("handshake")
    }
}

impl Default for Fake {
    fn default() -> Self {
        Self::new()
    }
}

fn serve(
    stream: UnixStream,
    tree: Arc<Mutex<BTreeMap<PathBuf, Entry>>>,
    faults: Arc<Mutex<Faults>>,
) {
    let mut input = stream.try_clone().expect("clone");
    let mut out = stream;
    let mut handles: HashMap<Vec<u8>, Open> = HashMap::new();
    let mut next_handle = 1u32;
    let mut count = 0usize;
    let send = |out: &mut UnixStream, ty: u8, id: u32, f: &dyn Fn(&mut Writer)| {
        let mut w = Writer::default();
        if ty != FXP_VERSION {
            w.u32(id);
        }
        f(&mut w);
        let _ = out.write_all(&frame(ty, &w.0));
    };
    let status = |out: &mut UnixStream, id: u32, code: u32, msg: &str| {
        send(out, FXP_STATUS, id, &|w| {
            w.u32(code).str(msg).str("");
        });
    };

    // handshake
    match read_packet(&mut input) {
        Ok(p) if p.ty == FXP_INIT => {}
        _ => return,
    }
    send(&mut out, FXP_VERSION, 0, &|w| {
        w.u32(3)
            .str("posix-rename@openssh.com")
            .str("1")
            .str("statvfs@openssh.com")
            .str("2");
    });

    while let Ok(p) = read_packet(&mut input) {
        count += 1;
        let f = faults.lock().unwrap().clone();
        if f.drop_after.is_some_and(|n| count > n) {
            return;
        }
        let mut r = Reader::new(&p.body);
        let Ok(id) = r.u32() else { return };
        let denied = |path: &Path| f.deny.iter().any(|d| path.starts_with(d));
        macro_rules! get {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => {
                        status(&mut out, id, FX_BAD_MESSAGE, "bad message");
                        continue;
                    }
                }
            };
        }
        macro_rules! path {
            () => {{
                let raw = get!(r.bytes());
                norm(Path::new(std::ffi::OsStr::from_bytes(raw)))
            }};
        }
        let mut t = tree.lock().unwrap();
        match p.ty {
            FXP_REALPATH => {
                let raw = get!(r.bytes());
                let q = if raw == b"." || raw.is_empty() {
                    PathBuf::from("/home/user")
                } else {
                    norm(Path::new(std::ffi::OsStr::from_bytes(raw)))
                };
                drop(t);
                send(&mut out, FXP_NAME, id, &|w| {
                    w.u32(1).path(&q).str("").attrs(&Attrs::default());
                });
            }
            FXP_STAT | FXP_LSTAT => {
                let q = path!();
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let mut cur = q;
                let mut hops = 0;
                let found = loop {
                    match t.get(&cur) {
                        Some(Entry {
                            node: Node::Link(target),
                            ..
                        }) if p.ty == FXP_STAT && hops < 8 => {
                            let base = cur.parent().unwrap_or(Path::new("/")).to_path_buf();
                            cur = norm(&base.join(target));
                            hops += 1;
                        }
                        other => break other.cloned(),
                    }
                };
                drop(t);
                match found {
                    Some(e) => send(&mut out, FXP_ATTRS, id, &|w| {
                        w.attrs(&attrs_of(&e));
                    }),
                    None => status(&mut out, id, FX_NO_SUCH_FILE, "No such file"),
                }
            }
            FXP_OPENDIR => {
                let q = path!();
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let ok = matches!(
                    t.get(&q),
                    Some(Entry {
                        node: Node::Dir,
                        ..
                    })
                );
                let names: Vec<PathBuf> = t
                    .keys()
                    .filter(|k| k.parent() == Some(q.as_path()) && **k != q)
                    .cloned()
                    .collect();
                drop(t);
                if !ok {
                    status(&mut out, id, FX_NO_SUCH_FILE, "No such directory");
                    continue;
                }
                let h = next_handle.to_be_bytes().to_vec();
                next_handle += 1;
                handles.insert(
                    h.clone(),
                    Open {
                        path: q,
                        pending: Some(names),
                    },
                );
                send(&mut out, FXP_HANDLE, id, &|w| {
                    w.bytes(&h);
                });
            }
            FXP_READDIR => {
                let h = get!(r.bytes()).to_vec();
                let per = f.entries_per_packet.unwrap_or(1000).max(1);
                let batch: Vec<PathBuf> = match handles.get_mut(&h).and_then(|o| o.pending.as_mut())
                {
                    Some(list) => {
                        let n = per.min(list.len());
                        list.drain(..n).collect()
                    }
                    None => {
                        drop(t);
                        status(&mut out, id, FX_FAILURE, "bad handle");
                        continue;
                    }
                };
                if batch.is_empty() {
                    drop(t);
                    status(&mut out, id, FX_EOF, "End of file");
                    continue;
                }
                let rows: Vec<(String, Entry)> = batch
                    .iter()
                    .filter_map(|p| {
                        t.get(p).map(|e| {
                            (
                                p.file_name().unwrap().to_string_lossy().into_owned(),
                                e.clone(),
                            )
                        })
                    })
                    .collect();
                drop(t);
                send(&mut out, FXP_NAME, id, &|w| {
                    w.u32(rows.len() as u32);
                    for (name, e) in &rows {
                        w.str(name).str(&long_name(name, e)).attrs(&attrs_of(e));
                    }
                });
            }
            FXP_OPEN => {
                let q = path!();
                let flags = get!(r.u32());
                let attrs = get!(r.attrs());
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let exists = t.contains_key(&q);
                if flags & OPEN_CREAT == 0 && !exists {
                    drop(t);
                    status(&mut out, id, FX_NO_SUCH_FILE, "No such file");
                    continue;
                }
                if flags & OPEN_EXCL != 0 && exists {
                    drop(t);
                    status(&mut out, id, FX_FAILURE, "Failure");
                    continue;
                }
                let parent_ok = q.parent().is_some_and(|p| {
                    matches!(
                        t.get(p),
                        Some(Entry {
                            node: Node::Dir,
                            ..
                        })
                    )
                });
                if !exists && !parent_ok {
                    drop(t);
                    status(&mut out, id, FX_NO_SUCH_FILE, "No such file");
                    continue;
                }
                if !exists {
                    t.insert(
                        q.clone(),
                        Entry {
                            node: Node::File(Vec::new()),
                            mode: attrs.perm.unwrap_or(0o644) & 0o7777,
                            uid: 1000,
                            gid: 1000,
                            mtime: 1_700_000_000,
                        },
                    );
                } else if flags & OPEN_TRUNC != 0 {
                    if let Some(Entry {
                        node: Node::File(d),
                        ..
                    }) = t.get_mut(&q)
                    {
                        d.clear();
                    }
                }
                drop(t);
                let h = next_handle.to_be_bytes().to_vec();
                next_handle += 1;
                handles.insert(
                    h.clone(),
                    Open {
                        path: q,
                        pending: None,
                    },
                );
                send(&mut out, FXP_HANDLE, id, &|w| {
                    w.bytes(&h);
                });
            }
            FXP_READ => {
                let h = get!(r.bytes()).to_vec();
                let off = get!(r.u64()) as usize;
                let len = get!(r.u32()) as usize;
                let data = handles.get(&h).and_then(|o| match t.get(&o.path) {
                    Some(Entry {
                        node: Node::File(d),
                        ..
                    }) => Some(d.clone()),
                    _ => None,
                });
                drop(t);
                if let Some(d) = f.read_delay {
                    std::thread::sleep(d);
                }
                match data {
                    None => status(&mut out, id, FX_FAILURE, "bad handle"),
                    Some(d) if off >= d.len() => status(&mut out, id, FX_EOF, "End of file"),
                    Some(d) => {
                        let n = len.min(d.len() - off).min(f.max_read.unwrap_or(usize::MAX));
                        send(&mut out, FXP_DATA, id, &|w| {
                            w.bytes(&d[off..off + n]);
                        });
                    }
                }
            }
            FXP_WRITE => {
                let h = get!(r.bytes()).to_vec();
                let off = get!(r.u64()) as usize;
                let data = get!(r.bytes()).to_vec();
                let ok = match handles.get(&h).map(|o| o.path.clone()) {
                    Some(path) => match t.get_mut(&path) {
                        Some(Entry {
                            node: Node::File(d),
                            ..
                        }) => {
                            if d.len() < off + data.len() {
                                d.resize(off + data.len(), 0);
                            }
                            d[off..off + data.len()].copy_from_slice(&data);
                            true
                        }
                        _ => false,
                    },
                    None => false,
                };
                drop(t);
                status(
                    &mut out,
                    id,
                    if ok { FX_OK } else { FX_FAILURE },
                    if ok { "" } else { "bad handle" },
                );
            }
            FXP_CLOSE => {
                let h = get!(r.bytes()).to_vec();
                drop(t);
                let ok = handles.remove(&h).is_some();
                status(&mut out, id, if ok { FX_OK } else { FX_FAILURE }, "");
            }
            FXP_MKDIR => {
                let q = path!();
                let attrs = get!(r.attrs());
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let free = !t.contains_key(&q);
                let parent_ok = q.parent().is_some_and(|p| {
                    matches!(
                        t.get(p),
                        Some(Entry {
                            node: Node::Dir,
                            ..
                        })
                    )
                });
                let ok = free && parent_ok;
                if ok {
                    t.insert(
                        q,
                        Entry {
                            node: Node::Dir,
                            mode: attrs.perm.unwrap_or(0o755) & 0o7777,
                            uid: 1000,
                            gid: 1000,
                            mtime: 1_700_000_000,
                        },
                    );
                }
                drop(t);
                status(
                    &mut out,
                    id,
                    if ok { FX_OK } else { FX_FAILURE },
                    if ok { "" } else { "Failure" },
                );
            }
            FXP_REMOVE | FXP_RMDIR => {
                let q = path!();
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let is_dir = matches!(
                    t.get(&q),
                    Some(Entry {
                        node: Node::Dir,
                        ..
                    })
                );
                let empty = !t.keys().any(|k| k.parent() == Some(q.as_path()) && *k != q);
                let ok = match t.get(&q) {
                    None => {
                        drop(t);
                        status(&mut out, id, FX_NO_SUCH_FILE, "No such file");
                        continue;
                    }
                    Some(_) if p.ty == FXP_REMOVE => !is_dir,
                    Some(_) => is_dir && empty,
                };
                if ok {
                    t.remove(&q);
                }
                drop(t);
                status(
                    &mut out,
                    id,
                    if ok { FX_OK } else { FX_FAILURE },
                    if ok { "" } else { "Failure" },
                );
            }
            FXP_RENAME | FXP_EXTENDED => {
                let posix = p.ty == FXP_EXTENDED;
                if posix {
                    let name = get!(r.bytes()).to_vec();
                    if name == b"statvfs@openssh.com" {
                        let _ = get!(r.bytes());
                        drop(t);
                        send(&mut out, FXP_EXTENDED_REPLY, id, &|w| {
                            // bsize frsize blocks bfree bavail files ffree favail fsid flag namemax
                            w.u64(4096)
                                .u64(4096)
                                .u64(1000)
                                .u64(400)
                                .u64(300)
                                .u64(0)
                                .u64(0)
                                .u64(0)
                                .u64(0)
                                .u64(0)
                                .u64(255);
                        });
                        continue;
                    }
                    if name != b"posix-rename@openssh.com" {
                        drop(t);
                        status(&mut out, id, FX_OP_UNSUPPORTED, "unsupported");
                        continue;
                    }
                }
                let from = path!();
                let to = path!();
                if denied(&from) || denied(&to) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let ok = t.contains_key(&from) && (posix || !t.contains_key(&to));
                if ok {
                    let moved: Vec<PathBuf> =
                        t.keys().filter(|k| k.starts_with(&from)).cloned().collect();
                    t.remove(&to);
                    for k in moved {
                        if let Some(e) = t.remove(&k) {
                            let rel = k.strip_prefix(&from).unwrap();
                            t.insert(to.join(rel), e);
                        }
                    }
                }
                drop(t);
                status(
                    &mut out,
                    id,
                    if ok { FX_OK } else { FX_FAILURE },
                    if ok { "" } else { "Failure" },
                );
            }
            FXP_SETSTAT => {
                let q = path!();
                let a = get!(r.attrs());
                if denied(&q) {
                    drop(t);
                    status(&mut out, id, FX_PERMISSION_DENIED, "Permission denied");
                    continue;
                }
                let ok = match t.get_mut(&q) {
                    Some(e) => {
                        if let Some(m) = a.perm {
                            e.mode = m & 0o7777;
                        }
                        if let (Some(u), Some(g)) = (a.uid, a.gid) {
                            e.uid = u;
                            e.gid = g;
                        }
                        if let Some(mt) = a.mtime {
                            e.mtime = mt;
                        }
                        true
                    }
                    None => false,
                };
                drop(t);
                status(&mut out, id, if ok { FX_OK } else { FX_NO_SUCH_FILE }, "");
            }
            FXP_READLINK => {
                let q = path!();
                let target = match t.get(&q) {
                    Some(Entry {
                        node: Node::Link(l),
                        ..
                    }) => Some(l.clone()),
                    _ => None,
                };
                drop(t);
                match target {
                    Some(l) => send(&mut out, FXP_NAME, id, &|w| {
                        w.u32(1).path(&l).str("").attrs(&Attrs::default());
                    }),
                    None => status(&mut out, id, FX_FAILURE, "Failure"),
                }
            }
            FXP_SYMLINK => {
                // OpenSSH order: the link's target first, then the new link
                let target = get!(r.bytes()).to_vec();
                let link = path!();
                let ok = !t.contains_key(&link);
                if ok {
                    t.insert(
                        link,
                        Entry {
                            node: Node::Link(PathBuf::from(std::ffi::OsStr::from_bytes(&target))),
                            mode: 0o777,
                            uid: 1000,
                            gid: 1000,
                            mtime: 1_700_000_000,
                        },
                    );
                }
                drop(t);
                status(&mut out, id, if ok { FX_OK } else { FX_FAILURE }, "");
            }
            _ => {
                drop(t);
                status(&mut out, id, FX_OP_UNSUPPORTED, "unsupported");
            }
        }
    }
}
