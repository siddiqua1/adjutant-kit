//! The file format of data packs.
//!
//! A pack is a gzip stream: eight magic bytes, the number of files, and then for each file the
//! length of its path, its path, the length of its content, and its content. Numbers are
//! little-endian. The same folder always gives the same bytes, so its checksum is reproducible.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use adjkit_core::is_portable_name;
use flate2::read::GzDecoder;
use flate2::{Compression, GzBuilder};

use crate::checksum::Hasher;
use crate::{Checksum, ReleaseError};

const MAGIC: &[u8; 8] = b"ADJPACK\x01";
const MAX_FILES: usize = 50_000;
const MAX_PATH_LEN: usize = 1_024;
/// Most folders within each other, and the file in the last one. Every file could otherwise
/// create hundreds of folders that take no space in the archive.
const MAX_DEPTH: usize = 32;
/// Largest archive after unpacking. A small file can grow a thousandfold.
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
/// Tells gzip readers that the operating system is unknown, so that all of them write the same.
const UNKNOWN_SYSTEM: u8 = 255;

/// Packs all files in `folder` and below into a new file at `archive`.
///
/// Links are left out, and empty folders are not kept. Returns the checksum for the
/// [`crate::ReleaseManifest`].
///
/// # Errors
///
/// Returns an error if a file cannot be read or written, a name does not work on every system,
/// or there are too many files, folders within folders, or bytes to be unpacked again. Nothing is
/// left at `archive` then.
pub fn pack_folder(folder: &Path, archive: &Path) -> Result<Checksum, ReleaseError> {
    // The archive may be in the folder. It must not contain the one from last time.
    match fs::remove_file(archive) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(ReleaseError::io(archive)(error));
        }
        _ => {}
    }
    let mut files = Vec::new();
    collect_files(folder, folder, &mut files)?;
    if files.len() > MAX_FILES {
        return Err(invalid(format!("it has more than {MAX_FILES} files")));
    }
    // Folders are listed in a different order on every system.
    files.sort();
    let mut seen = HashSet::new();
    if let Some((path, _)) = files.iter().find(|(path, _)| !seen.insert(fold_case(path))) {
        return Err(invalid(format!(
            "several files are called `{path}` on Windows"
        )));
    }

    let output = File::create(archive).map_err(ReleaseError::io(archive))?;
    let result = write_archive(&files, HashingWriter::new(BufWriter::new(output)), archive);
    if result.is_err() {
        let _ = fs::remove_file(archive);
    }
    result
}

fn write_archive<W: Write>(
    files: &[(String, PathBuf)],
    output: HashingWriter<W>,
    archive: &Path,
) -> Result<Checksum, ReleaseError> {
    let mut writer = LimitedWriter {
        inner: GzBuilder::new()
            .mtime(0)
            .operating_system(UNKNOWN_SYSTEM)
            .write(output, Compression::default()),
        left: MAX_UNPACKED_BYTES,
    };
    let count = u32::try_from(files.len()).map_err(|_| invalid("it has too many files"))?;
    let mut write_header = || {
        writer.write_all(MAGIC)?;
        writer.write_all(&count.to_le_bytes())
    };
    write_header().map_err(ReleaseError::io(archive))?;
    for (path, source) in files {
        let content = fs::read(source).map_err(ReleaseError::io(source))?;
        let path_len = u32::try_from(path.len()).map_err(|_| invalid("a path is too long"))?;
        let mut write_file = || {
            writer.write_all(&path_len.to_le_bytes())?;
            writer.write_all(path.as_bytes())?;
            writer.write_all(&(content.len() as u64).to_le_bytes())?;
            writer.write_all(&content)
        };
        write_file().map_err(ReleaseError::io(archive))?;
    }
    let finish = || -> io::Result<Checksum> {
        let mut output = writer.inner.finish()?;
        output.inner.flush()?;
        Ok(output.hasher.finish())
    };
    finish().map_err(ReleaseError::io(archive))
}

/// Finds all files in `folder` with their path from `root`, separated by `/`.
fn collect_files(
    root: &Path,
    folder: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), ReleaseError> {
    for entry in fs::read_dir(folder).map_err(ReleaseError::io(folder))? {
        let entry = entry.map_err(ReleaseError::io(folder))?;
        let path = entry.path();
        // Does not follow links: they could lead anywhere, even back up.
        let kind = entry.file_type().map_err(ReleaseError::io(&path))?;
        if kind.is_dir() {
            collect_files(root, &path, files)?;
        } else if kind.is_file() {
            files.push((path_in_archive(root, &path)?, path));
        }
    }
    Ok(())
}

fn path_in_archive(root: &Path, path: &Path) -> Result<String, ReleaseError> {
    let unsafe_path = || ReleaseError::UnsafePath(path.display().to_string());
    let relative = path.strip_prefix(root).map_err(|_| unsafe_path())?;
    let names: Option<Vec<&str>> = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    let path = names.ok_or_else(unsafe_path)?.join("/");
    check_path(&path)?;
    Ok(path)
}

/// Unpacks an archive into `folder`, which must not exist yet.
///
/// Only call this for archives with a known checksum; [`crate::PackStore`] does both. Even so,
/// nothing in the archive can write outside of `folder`, fill the disk, or use a name that means
/// something special on Windows. If anything is wrong, the whole folder is removed again.
///
/// # Errors
///
/// Returns an error if the archive is damaged or breaks a rule, or a file cannot be written.
pub fn unpack(archive: impl Read, folder: &Path) -> Result<(), ReleaseError> {
    if let Some(parent) = folder.parent() {
        fs::create_dir_all(parent).map_err(ReleaseError::io(parent))?;
    }
    // In a new folder, there are no links that lead elsewhere.
    fs::create_dir(folder).map_err(ReleaseError::io(folder))?;
    let result = unpack_files(archive, folder);
    if result.is_err() {
        let _ = fs::remove_dir_all(folder);
    }
    result
}

fn unpack_files(archive: impl Read, folder: &Path) -> Result<(), ReleaseError> {
    let mut reader = LimitedReader {
        inner: GzDecoder::new(archive),
        left: MAX_UNPACKED_BYTES,
    };
    if reader.array()? != *MAGIC {
        return Err(invalid("it is not a data pack"));
    }
    let count = u32::from_le_bytes(reader.array()?);
    if usize::try_from(count).is_ok_and(|count| count > MAX_FILES) {
        return Err(invalid(format!("it has more than {MAX_FILES} files")));
    }
    let mut seen = HashSet::new();
    for _ in 0..count {
        let path = reader.path()?;
        // Two names for one file on Windows would be two files elsewhere.
        if !seen.insert(fold_case(&path)) {
            return Err(invalid(format!("it has several files called `{path}`")));
        }
        let target = folder.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(ReleaseError::io(parent))?;
        }
        let len = u64::from_le_bytes(reader.array()?);
        let mut write_file = || -> io::Result<u64> {
            let mut file = File::create_new(&target)?;
            let copied = io::copy(&mut reader.by_ref().take(len), &mut file)?;
            // The pack counts as installed afterwards, so it has to survive a power failure.
            file.sync_all()?;
            Ok(copied)
        };
        if write_file().map_err(ReleaseError::io(&target))? != len {
            return Err(invalid("it ends too early"));
        }
    }
    // Reading the end also makes the decoder compare its own checksum.
    match reader.read(&mut [0]) {
        Ok(0) => Ok(()),
        Ok(_) => Err(invalid("it has data after the last file")),
        Err(error) => Err(damaged(error)),
    }
}

/// Accepts only paths that stay inside of the folder and mean the same on every system.
fn check_path(path: &str) -> Result<(), ReleaseError> {
    let is_short = path.len() <= MAX_PATH_LEN && path.split('/').count() <= MAX_DEPTH;
    if is_short && path.split('/').all(is_portable_name) {
        Ok(())
    } else {
        Err(ReleaseError::UnsafePath(path.to_owned()))
    }
}

fn fold_case(path: &str) -> String {
    path.to_lowercase()
}

fn invalid(reason: impl Into<String>) -> ReleaseError {
    ReleaseError::InvalidArchive(reason.into())
}

#[expect(clippy::needless_pass_by_value, reason = "for `map_err`")]
fn damaged(error: io::Error) -> ReleaseError {
    invalid(error.to_string())
}

fn too_large() -> io::Error {
    io::Error::other(format!(
        "the content of the archive is larger than {} MiB",
        MAX_UNPACKED_BYTES / (1024 * 1024)
    ))
}

/// Stops when more than `left` bytes come out of the archive.
struct LimitedReader<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.left = self.left.checked_sub(count as u64).ok_or_else(too_large)?;
        Ok(count)
    }
}

impl<R: Read> LimitedReader<R> {
    fn array<const LEN: usize>(&mut self) -> Result<[u8; LEN], ReleaseError> {
        let mut bytes = [0; LEN];
        self.read_exact(&mut bytes).map_err(damaged)?;
        Ok(bytes)
    }

    fn path(&mut self) -> Result<String, ReleaseError> {
        let len = u32::from_le_bytes(self.array()?);
        let len = usize::try_from(len)
            .ok()
            .filter(|len| (1..=MAX_PATH_LEN).contains(len))
            .ok_or_else(|| invalid("a path is too long or empty"))?;
        let mut bytes = vec![0; len];
        self.read_exact(&mut bytes).map_err(damaged)?;
        let path = String::from_utf8(bytes).map_err(|_| invalid("a path is not text"))?;
        check_path(&path)?;
        Ok(path)
    }
}

/// Refuses to write archives that [`unpack`] would not read.
struct LimitedWriter<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.left = self.left.checked_sub(count as u64).ok_or_else(too_large)?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Calculates the checksum of everything that is written through it.
struct HashingWriter<W> {
    inner: W,
    hasher: Hasher,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.hasher.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds an archive without any of the checks of [`pack_folder`].
    pub(crate) fn raw_archive(count: u32, files: &[(&[u8], &[u8])], trailing: &[u8]) -> Vec<u8> {
        let mut content = MAGIC.to_vec();
        content.extend(count.to_le_bytes());
        for (path, data) in files {
            content.extend(u32::try_from(path.len()).unwrap().to_le_bytes());
            content.extend(*path);
            content.extend((data.len() as u64).to_le_bytes());
            content.extend(*data);
        }
        content.extend(trailing);
        gzip(&content)
    }

    fn gzip(content: &[u8]) -> Vec<u8> {
        let mut encoder = GzBuilder::new().write(Vec::new(), Compression::fast());
        encoder.write_all(content).expect("compress");
        encoder.finish().expect("compress")
    }

    fn write(folder: &Path, path: &str, content: &str) {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        fs::write(path, content).expect("write");
    }

    /// Unpacks into a folder that must be gone afterwards, together with anything around it.
    fn refusal(archive: &[u8]) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("deep").join("pack");
        let error = unpack(archive, &folder).expect_err("must be refused");
        assert!(!folder.exists(), "the folder is removed after: {error}");
        let left: Vec<_> = fs::read_dir(dir.path().join("deep")).unwrap().collect();
        assert!(left.is_empty(), "{left:?} after: {error}");
        error.to_string()
    }

    #[test]
    fn folders_survive_packing_and_always_give_the_same_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        let deepest = "d/".repeat(MAX_DEPTH - 1) + "e.txt";
        let files = [
            ("b.json", "{}"),
            ("a/z.txt", "z"),
            ("a/b/c.txt", ""),
            (&deepest, "e"),
        ];
        for (path, content) in files {
            write(&first, path, content);
        }
        for (path, content) in files.iter().rev() {
            write(&second, path, content);
        }
        let (archive, same) = (dir.path().join("1.pack"), dir.path().join("2.pack"));
        let checksum = pack_folder(&first, &archive).expect("pack");
        assert_eq!(checksum, Checksum::of_file(&archive).unwrap());
        assert_eq!(checksum, pack_folder(&second, &same).expect("pack"));

        let unpacked = dir.path().join("new").join("unpacked");
        unpack(File::open(&archive).unwrap(), &unpacked).expect("unpack");
        for (path, content) in files {
            assert_eq!(fs::read_to_string(unpacked.join(path)).unwrap(), content);
        }
        assert!(
            unpack(File::open(&archive).unwrap(), &unpacked).is_err(),
            "an existing folder is never touched"
        );
        assert!(unpacked.join("b.json").exists());
    }

    #[test]
    fn paths_cannot_leave_the_folder_or_mean_something_special() {
        let long = "a".repeat(MAX_PATH_LEN + 1);
        let too_deep = "a/".repeat(MAX_DEPTH) + "a";
        for path in [
            "../escape.txt",
            "sub/../../escape.txt",
            "/etc/passwd",
            r"C:\Windows\win.ini",
            "C:/Windows/win.ini",
            "C:relative.txt",
            r"sub\backslash.txt",
            "nul\0byte.txt",
            "sub//empty.txt",
            "./dot.txt",
            "sub/",
            "file.txt:stream",
            "sub/NUL",
            "aux.json",
            "trailing. ",
            "trailing.",
            "line\nbreak",
            &long,
            &too_deep,
        ] {
            let archive = raw_archive(1, &[(path.as_bytes(), b"x")], b"");
            let error = refusal(&archive);
            assert!(
                error.contains("unsafe path") || error.contains("too long"),
                "{path:?}: {error}"
            );
        }
        assert!(refusal(&raw_archive(1, &[(b"", b"x")], b"")).contains("empty"));
        assert!(refusal(&raw_archive(1, &[(b"\xff", b"x")], b"")).contains("not text"));
    }

    #[test]
    fn one_file_cannot_replace_another() {
        for (first, second) in [("a.txt", "a.txt"), ("a.txt", "A.TXT"), ("Ä", "ä")] {
            let files = [(first.as_bytes(), &b"1"[..]), (second.as_bytes(), b"2")];
            let error = refusal(&raw_archive(2, &files, b""));
            assert!(error.contains("several files"), "{error}");
        }
        let file_as_folder = [(&b"a"[..], &b"1"[..]), (b"a/b", b"2")];
        refusal(&raw_archive(2, &file_as_folder, b""));
    }

    #[test]
    fn damaged_archives_are_refused() {
        let good = raw_archive(1, &[(b"a.txt", b"content")], b"");
        let dir = tempfile::tempdir().expect("tempdir");
        unpack(&good[..], &dir.path().join("good")).expect("unpack");

        let mut wrong_sum = good.clone();
        let sum = wrong_sum.len() - 8;
        wrong_sum[sum] ^= 1;
        let too_long = {
            let mut content = MAGIC.to_vec();
            content.extend(1_u32.to_le_bytes());
            content.extend(1_u32.to_le_bytes());
            content.extend(b"a");
            content.extend(u64::MAX.to_le_bytes());
            content.extend(b"x");
            gzip(&content)
        };
        for (archive, reason) in [
            (gzip(b"something else"), "not a data pack"),
            (b"not even gzip".to_vec(), "invalid"),
            (Vec::new(), "invalid"),
            (good[..good.len() / 2].to_vec(), ""),
            (wrong_sum, "corrupt"),
            (raw_archive(2, &[(b"a", b"x")], b""), "invalid"),
            (raw_archive(0, &[], b"more"), "after the last file"),
            (raw_archive(1, &[(b"a", b"x")], b"y"), "after the last file"),
            (too_long, "ends too early"),
        ] {
            let error = refusal(&archive);
            assert!(error.contains(reason), "{reason}: {error}");
        }
    }

    #[test]
    fn small_archives_cannot_fill_the_disk() {
        let many = raw_archive(u32::try_from(MAX_FILES).unwrap() + 1, &[], b"");
        assert!(refusal(&many).contains("more than"));

        let mut reader = LimitedReader {
            inner: io::repeat(0),
            left: 10,
        };
        let copied = io::copy(&mut reader, &mut io::sink());
        assert!(copied.unwrap_err().to_string().contains("larger than"));
        let mut writer = LimitedWriter {
            inner: Vec::new(),
            left: 3,
        };
        assert!(writer.write_all(b"abc").is_ok());
        assert!(writer.write_all(b"d").is_err());
    }

    #[test]
    fn folders_that_cannot_be_unpacked_again_are_not_packed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join("data.pack");
        assert!(pack_folder(&dir.path().join("missing"), &archive).is_err());
        assert!(!archive.exists());

        assert!(check_path(&"a".repeat(MAX_PATH_LEN)).is_ok());
        assert!(check_path(&"a".repeat(MAX_PATH_LEN + 1)).is_err());
    }

    #[test]
    fn an_archive_does_not_contain_itself() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a.txt", "a");
        let archive = dir.path().join("data.pack");
        let first = pack_folder(dir.path(), &archive).expect("pack");
        assert_eq!(pack_folder(dir.path(), &archive).expect("pack"), first);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_left_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (folder, outside) = (dir.path().join("folder"), dir.path().join("outside"));
        write(&folder, "a.txt", "a");
        write(&outside, "secret.txt", "secret");
        std::os::unix::fs::symlink(&outside, folder.join("folder-link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), folder.join("file-link")).unwrap();
        let (archive, unpacked) = (dir.path().join("data.pack"), dir.path().join("unpacked"));
        pack_folder(&folder, &archive).expect("pack");
        unpack(File::open(&archive).unwrap(), &unpacked).expect("unpack");
        assert_eq!(fs::read_dir(&unpacked).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")] // On Windows and macOS, both names mean the same file.
    #[test]
    fn names_that_only_differ_in_case_are_not_packed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("folder");
        write(&folder, "a.txt", "a");
        write(&folder, "A.txt", "A");
        assert!(pack_folder(&folder, &dir.path().join("data.pack")).is_err());
    }
}
