//! SHA-256, in the hex form the manifests and digests store.
//!
//! One copy of "hash these bytes" and "hash this file", shared by the receiver,
//! the resume planner and the merger, so every side agrees on the digest format
//! by construction.

use std::{
    io::{self, Read as _},
    path::Path,
};

use sha2::{Digest, Sha256};

/// Read buffer for [`file_hex`]; large enough that the syscall cost is
/// invisible beside the bytes hashed, small enough not to matter in memory.
const FILE_HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Hex SHA-256 of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Hex SHA-256 of `bytes`, on the blocking pool.
///
/// Hashing a chunk is a few milliseconds of pure CPU at the default chunk size;
/// doing it inline would stall every other task on the runtime for that long.
pub async fn hex_off_thread(bytes: Vec<u8>) -> io::Result<String> {
    tokio::task::spawn_blocking(move || hex(&bytes))
        .await
        .map_err(io::Error::other)
}

/// Hex SHA-256 of a whole file, streamed on the blocking pool.
pub async fn file_hex(path: &Path) -> io::Result<String> {
    let path = path.to_path_buf();

    tokio::task::spawn_blocking(move || file_hex_blocking(&path))
        .await
        .map_err(io::Error::other)?
}

fn file_hex_blocking(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; FILE_HASH_BUFFER_BYTES];

    loop {
        let read = file.read(&mut buffer)?;

        if read == 0 {
            break;
        }

        hasher.update(&buffer[..read]);
    }

    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_known_vectors_match() {
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn a_whole_file_hashes_the_same_as_its_bytes() {
        let scratch = crate::transfer::manifest::test_support::TempDir::new();
        let path = scratch.path().join("whole.bin");
        let bytes = vec![7u8; FILE_HASH_BUFFER_BYTES + 1];

        tokio::fs::write(&path, &bytes).await.expect("write");

        assert_eq!(file_hex(&path).await.expect("hash"), hex(&bytes));
    }
}
