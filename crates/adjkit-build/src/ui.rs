//! Turns a folder with web files into Rust code.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use sha2::{Digest as _, Sha256};

#[derive(Debug)]
pub(crate) struct File {
    pub url: String,
    path: String,
}

/// Returns all files below `dist`, sorted by address.
pub(crate) fn find(dist: &Path) -> io::Result<Vec<File>> {
    let mut files = Vec::new();
    find_in(&std::path::absolute(dist)?, "/", &mut files)?;
    files.sort_by(|a, b| a.url.cmp(&b.url));
    Ok(files)
}

fn find_in(dir: &Path, url: &str, files: &mut Vec<File>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let refuse = |reason| {
            let problem = format!("{} {reason}", path.display());
            Err(io::Error::new(io::ErrorKind::InvalidData, problem))
        };
        let (Some(name), Some(text)) = (
            path.file_name().and_then(|name| name.to_str()),
            path.to_str(),
        ) else {
            return refuse("is not valid text");
        };
        if name.starts_with('.') {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            // It could lead to a private file of the computer that builds the application.
            return refuse("is a link");
        }
        let url = format!("{url}{name}");
        if kind.is_dir() {
            find_in(&path, &format!("{url}/"), files)?;
        } else {
            let path = text.to_owned();
            files.push(File { url, path });
        }
    }
    Ok(())
}

/// Returns a text that is different for different files.
pub(crate) fn stamp(files: &[File]) -> io::Result<String> {
    let mut hash = Sha256::new();
    for file in files {
        for part in [file.url.as_bytes(), &fs::read(&file.path)?] {
            hash.update(part.len().to_le_bytes());
            hash.update(part);
        }
    }
    Ok(hex::encode(hash.finalize()))
}

/// Returns an expression of the type that `adjkit_server::Assets` takes.
pub(crate) fn code(files: &[File]) -> String {
    let mut code = "{\n    const FILES: &[(&str, &str, &[u8])] = &[\n".to_owned();
    for File { url, path } in files {
        let content_type = content_type(url);
        writeln!(
            code,
            "        ({url:?}, {content_type:?}, include_bytes!({path:?})),"
        )
        .expect("writing to a string works");
    }
    code + "    ];\n    FILES\n}\n"
}

fn content_type(url: &str) -> &'static str {
    let extension = url.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "avif" => "image/avif",
        "css" => "text/css; charset=utf-8",
        "gif" => "image/gif",
        "html" => "text/html; charset=utf-8",
        "ico" => "image/x-icon",
        "jpeg" | "jpg" => "image/jpeg",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "ogg" => "audio/ogg",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        "webm" => "video/webm",
        "webmanifest" => "application/manifest+json",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_becomes_a_sorted_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, content: &str| {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().expect("folder")).expect("folder");
            fs::write(path, content).expect("write");
        };
        write("index.html", "page");
        write("assets/app-1a2b.JS", "script");
        write(".vite/manifest.json", "{}");
        write("assets/.keep", "");

        let files = find(dir.path()).expect("readable");
        let urls: Vec<&str> = files.iter().map(|file| &*file.url).collect();
        assert_eq!(urls, ["/assets/app-1a2b.JS", "/index.html"]);
        let code = code(&files);
        assert!(
            code.contains("(\"/index.html\", \"text/html; charset=utf-8\", include_bytes!(\""),
            "{code}"
        );
        assert!(code.contains("text/javascript"), "{code}");

        let before = stamp(&files).expect("readable");
        assert_eq!(stamp(&files).expect("readable"), before);
        write("index.html", "page 2");
        assert_ne!(stamp(&files).expect("readable"), before);
    }

    /// Windows creates links only for administrators and developers.
    #[cfg(unix)]
    #[test]
    fn files_from_elsewhere_are_not_embedded() {
        let (dir, elsewhere) = (tempfile::tempdir(), tempfile::tempdir());
        let (dir, elsewhere) = (dir.expect("tempdir"), elsewhere.expect("tempdir"));
        let private = elsewhere.path().join("private.txt");
        fs::write(&private, "private").expect("write");
        for target in [private.as_path(), elsewhere.path()] {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(target, &link).expect("link");
            let error = find(dir.path()).expect_err("refused").to_string();
            assert!(error.ends_with("is a link"), "{error}");
            fs::remove_file(&link).expect("remove");
        }
    }
}
