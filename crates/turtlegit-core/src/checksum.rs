//! File checksums (SHA-256, SHA-1, MD5, CRC-32), streamed and cancel-aware.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

/// Supported checksum algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    Sha256,
    Sha1,
    Md5,
    Crc32,
}

impl Algo {
    pub fn label(self) -> &'static str {
        match self {
            Algo::Sha256 => "SHA-256",
            Algo::Sha1 => "SHA-1",
            Algo::Md5 => "MD5",
            Algo::Crc32 => "CRC-32",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Algo::Sha256 => "sha256",
            Algo::Sha1 => "sha1",
            Algo::Md5 => "md5",
            Algo::Crc32 => "crc32",
        }
    }
}

enum Hasher {
    Sha256(Sha256),
    Sha1(Sha1),
    Md5(Md5),
    Crc32(crc32fast::Hasher),
}

impl Hasher {
    fn new(algo: Algo) -> Self {
        match algo {
            Algo::Sha256 => Hasher::Sha256(Sha256::new()),
            Algo::Sha1 => Hasher::Sha1(Sha1::new()),
            Algo::Md5 => Hasher::Md5(Md5::new()),
            Algo::Crc32 => Hasher::Crc32(crc32fast::Hasher::new()),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
            Hasher::Md5(h) => h.update(data),
            Hasher::Crc32(h) => h.update(data),
        }
    }

    fn finish(self) -> String {
        match self {
            Hasher::Sha256(h) => hex(&h.finalize()),
            Hasher::Sha1(h) => hex(&h.finalize()),
            Hasher::Md5(h) => hex(&h.finalize()),
            Hasher::Crc32(h) => format!("{:08x}", h.finalize()),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash a file in 1 MiB chunks. `progress` receives the bytes done so far.
/// Returns `Ok(None)` when `cancelled` turned true.
pub fn hash_file(
    path: &Path,
    algo: Algo,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> io::Result<Option<String>> {
    let mut file = File::open(path)?;
    let mut hasher = Hasher::new(algo);
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        if cancelled() {
            return Ok(None);
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        done += n as u64;
        progress(done);
    }
    Ok(Some(hasher.finish()))
}

/// One `sha256sum`-style line (without newline).
pub fn format_line(hash: &str, name: &str) -> String {
    format!("{hash}  {name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_bytes(data: &[u8], algo: Algo) -> String {
        let dir =
            std::env::temp_dir().join(format!("tg-checksum-{}-{}", std::process::id(), algo.id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("f{}", data.len()));
        std::fs::write(&p, data).unwrap();
        let r = hash_file(&p, algo, &|| false, &mut |_| {})
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    #[test]
    fn known_vectors() {
        let cases = [
            (
                Algo::Sha256,
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                Algo::Sha1,
                "da39a3ee5e6b4b0d3255bfef95601890afd80709",
                "a9993e364706816aba3e25717850c26c9cd0d89d",
            ),
            (
                Algo::Md5,
                "d41d8cd98f00b204e9800998ecf8427e",
                "900150983cd24fb0d6963f7d28e17f72",
            ),
            (Algo::Crc32, "00000000", "352441c2"),
        ];
        for (algo, empty, abc) in cases {
            assert_eq!(hash_bytes(b"", algo), empty, "{algo:?} empty");
            assert_eq!(hash_bytes(b"abc", algo), abc, "{algo:?} abc");
        }
        assert_eq!(hash_bytes(b"123456789", Algo::Crc32), "cbf43926");
    }

    #[test]
    fn cancel_and_missing() {
        let dir = std::env::temp_dir().join(format!("tg-checksum-c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x");
        std::fs::write(&p, b"data").unwrap();
        assert_eq!(
            hash_file(&p, Algo::Md5, &|| true, &mut |_| {}).unwrap(),
            None
        );
        let mut last = 0;
        hash_file(&p, Algo::Md5, &|| false, &mut |n| last = n).unwrap();
        assert_eq!(last, 4);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(hash_file(&dir.join("nope"), Algo::Md5, &|| false, &mut |_| {}).is_err());
    }

    #[test]
    fn labels_ids_and_line() {
        assert_eq!(Algo::Sha256.label(), "SHA-256");
        assert_eq!(Algo::Crc32.id(), "crc32");
        assert_eq!(format_line("ab", "f.txt"), "ab  f.txt");
    }
}
