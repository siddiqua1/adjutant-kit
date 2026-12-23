//! Size and checksum of files.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use ring::digest::{Context, SHA256};
use serde::Serialize;

use crate::{Artifact, ReleaseError};

/// Size and SHA-256 checksum of some data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checksum {
    /// SHA-256 in lowercase hexadecimal digits.
    pub sha256: String,
    /// Number of bytes.
    pub size_bytes: u64,
}

impl Checksum {
    /// Calculates the checksum of `bytes`.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Hasher::new();
        hasher.update(bytes);
        hasher.finish()
    }

    /// Calculates the checksum of a file without keeping it in memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read.
    pub fn of_file(path: &Path) -> Result<Self, ReleaseError> {
        let read = || -> io::Result<Self> {
            let mut reader = HashingReader::new(File::open(path)?);
            io::copy(&mut reader, &mut io::sink())?;
            Ok(reader.finish())
        };
        read().map_err(ReleaseError::io(path))
    }
}

/// Calculates a [`Checksum`] while the data passes by.
#[derive(Clone)]
pub struct Hasher {
    context: Context,
    size_bytes: u64,
}

impl fmt::Debug for Hasher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Hasher")
            .field("size_bytes", &self.size_bytes)
            .finish_non_exhaustive()
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    /// Starts with no data.
    #[must_use]
    pub fn new() -> Self {
        Self {
            context: Context::new(&SHA256),
            size_bytes: 0,
        }
    }

    /// Adds data.
    pub fn update(&mut self, bytes: &[u8]) {
        self.context.update(bytes);
        self.size_bytes = self.size_bytes.saturating_add(bytes.len() as u64);
    }

    /// Returns how many bytes were added so far.
    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    /// Returns the checksum of everything that was added.
    #[must_use]
    pub fn finish(self) -> Checksum {
        Checksum {
            sha256: hex::encode(self.context.finish()),
            size_bytes: self.size_bytes,
        }
    }
}

/// Calculates the checksum of everything that is read through it.
pub(crate) struct HashingReader<R> {
    inner: R,
    hasher: Hasher,
}

impl<R: Read> HashingReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }

    pub(crate) fn finish(self) -> Checksum {
        self.hasher.finish()
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

impl Artifact {
    /// Checks that a file has the size and content that the manifest promises.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::WrongSize`] or [`ReleaseError::WrongChecksum`] otherwise.
    pub fn verify(&self, actual: &Checksum) -> Result<(), ReleaseError> {
        if actual.size_bytes != self.size_bytes {
            return Err(ReleaseError::WrongSize {
                expected: self.size_bytes,
                actual: actual.size_bytes,
            });
        }
        if !actual.sha256.eq_ignore_ascii_case(&self.sha256) {
            return Err(ReleaseError::WrongChecksum);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn files_and_bytes_have_the_same_checksum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        std::fs::write(&path, "abc").expect("write");
        let checksum = Checksum::of_file(&path).expect("read");
        assert_eq!(checksum, Checksum::of_bytes(b"abc"));
        assert_eq!((checksum.sha256.as_str(), checksum.size_bytes), (ABC, 3));
        let missing = Checksum::of_file(&dir.path().join("missing")).unwrap_err();
        assert!(missing.to_string().contains("missing"), "{missing}");
    }

    #[test]
    fn both_size_and_content_have_to_match() {
        let artifact = Artifact::new("file", &Checksum::of_bytes(b"abc"));
        let verify = |bytes| artifact.verify(&Checksum::of_bytes(bytes));
        assert!(verify(b"abc").is_ok());
        assert!(matches!(verify(b"abd"), Err(ReleaseError::WrongChecksum)));
        assert!(matches!(
            verify(b"abcd"),
            Err(ReleaseError::WrongSize {
                expected: 3,
                actual: 4
            })
        ));
        let shouted = Artifact {
            sha256: ABC.to_uppercase(),
            ..artifact.clone()
        };
        assert!(shouted.verify(&Checksum::of_bytes(b"abc")).is_ok());
    }
}
