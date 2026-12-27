//! File checksums (MD5, SHA-1, SHA-256, SHA-512) using the RustCrypto implementations.

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algo {
    pub fn parse(s: &str) -> Option<Algo> {
        match s.trim().to_ascii_lowercase().replace('-', "").as_str() {
            "md5" => Some(Algo::Md5),
            "sha1" => Some(Algo::Sha1),
            "sha256" => Some(Algo::Sha256),
            "sha512" => Some(Algo::Sha512),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Algo::Md5 => "md5",
            Algo::Sha1 => "sha1",
            Algo::Sha256 => "sha256",
            Algo::Sha512 => "sha512",
        }
    }

    /// Guess the algorithm from the length of a hex digest.
    pub fn from_hex_len(len: usize) -> Option<Algo> {
        match len {
            32 => Some(Algo::Md5),
            40 => Some(Algo::Sha1),
            64 => Some(Algo::Sha256),
            128 => Some(Algo::Sha512),
            _ => None,
        }
    }
}

/// Lower-case hex without separators, or `None` if it is not a hex digest.
pub fn normalize_hex(s: &str) -> Option<String> {
    let t: String = s.trim().to_ascii_lowercase();
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(t)
    } else {
        None
    }
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

fn run<D: Digest>(mut file: File, stop: &dyn Fn() -> bool) -> io::Result<Option<String>> {
    let mut hasher = D::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop() {
            return Ok(None);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let out = hasher.finalize();
    Ok(Some(hex(out.as_ref())))
}

/// Hash a file. Returns `Ok(None)` if `stop` asked to give up.
pub fn hash_file(path: &Path, algo: Algo, stop: &dyn Fn() -> bool) -> io::Result<Option<String>> {
    let file = File::open(path)?;
    match algo {
        Algo::Md5 => run::<Md5>(file, stop),
        Algo::Sha1 => run::<Sha1>(file, stop),
        Algo::Sha256 => run::<Sha256>(file, stop),
        Algo::Sha512 => run::<Sha512>(file, stop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        let p = std::env::temp_dir().join(format!("haul-hash-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        let h = |a| hash_file(&p, a, &|| false).unwrap().unwrap();
        assert_eq!(h(Algo::Md5), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(h(Algo::Sha1), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(h(Algo::Sha256), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(h(Algo::Sha512).starts_with("ddaf35a193617abacc417349ae204131"));
        assert_eq!(hash_file(&p, Algo::Sha256, &|| true).unwrap(), None);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(Algo::from_hex_len(64), Some(Algo::Sha256));
        assert_eq!(Algo::parse("SHA-256"), Some(Algo::Sha256));
        assert_eq!(normalize_hex(" ABCDEF01 "), Some("abcdef01".into()));
        assert_eq!(normalize_hex("xyz"), None);
    }
}
