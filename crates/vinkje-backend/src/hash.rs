//! Content hashes as the services report them, and the same hashes computed
//! over a local file.

use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::Digest;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HashKind {
    Md5,
    Sha1,
    Sha256,
    /// SHA-256 over the SHA-256 of each 4 MiB block.
    Dropbox,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentHash {
    pub kind: HashKind,
    /// Lowercase hex.
    pub hex: String,
}

impl ContentHash {
    pub fn new(kind: HashKind, hex: impl Into<String>) -> Self {
        ContentHash { kind, hex: hex.into().to_ascii_lowercase() }
    }
}

const DROPBOX_BLOCK: usize = 4 * 1024 * 1024;

/// Hashes a reader. Blocking: call through [`hash_file`] from async code.
pub fn hash_reader(kind: HashKind, mut r: impl Read) -> std::io::Result<ContentHash> {
    let mut buf = vec![0u8; 256 * 1024];
    let hex = match kind {
        HashKind::Md5 => {
            let mut h = md5::Md5::new();
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            hex::encode(h.finalize())
        }
        HashKind::Sha1 => {
            let mut h = sha1::Sha1::new();
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            hex::encode(h.finalize())
        }
        HashKind::Sha256 => {
            let mut h = sha2::Sha256::new();
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            hex::encode(h.finalize())
        }
        HashKind::Dropbox => {
            let mut outer = sha2::Sha256::new();
            let mut block = sha2::Sha256::new();
            let mut in_block = 0usize;
            loop {
                let want = buf.len().min(DROPBOX_BLOCK - in_block);
                let n = r.read(&mut buf[..want])?;
                if n == 0 {
                    break;
                }
                block.update(&buf[..n]);
                in_block += n;
                if in_block == DROPBOX_BLOCK {
                    outer.update(block.finalize_reset());
                    in_block = 0;
                }
            }
            if in_block > 0 {
                outer.update(block.finalize());
            }
            hex::encode(outer.finalize())
        }
    };
    Ok(ContentHash { kind, hex })
}

pub async fn hash_file(kind: HashKind, path: &Path) -> std::io::Result<ContentHash> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || hash_reader(kind, std::fs::File::open(path)?))
        .await
        .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        assert_eq!(hash_reader(HashKind::Md5, &b"abc"[..]).unwrap().hex, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash_reader(HashKind::Sha1, &b"abc"[..]).unwrap().hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hash_reader(HashKind::Sha256, &b"abc"[..]).unwrap().hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn dropbox_hash_is_hash_of_block_hashes() {
        // An empty file hashes to SHA-256 of nothing.
        assert_eq!(
            hash_reader(HashKind::Dropbox, &b""[..]).unwrap().hex,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // One short block: SHA-256 of the block's SHA-256.
        let inner = sha2::Sha256::digest(b"abc");
        let expect = hex::encode(sha2::Sha256::digest(inner));
        assert_eq!(hash_reader(HashKind::Dropbox, &b"abc"[..]).unwrap().hex, expect);
        // Two blocks.
        let data = vec![7u8; DROPBOX_BLOCK + 10];
        let mut outer = sha2::Sha256::new();
        outer.update(sha2::Sha256::digest(&data[..DROPBOX_BLOCK]));
        outer.update(sha2::Sha256::digest(&data[DROPBOX_BLOCK..]));
        assert_eq!(hash_reader(HashKind::Dropbox, &data[..]).unwrap().hex, hex::encode(outer.finalize()));
    }
}
