//! Finds home folders, because their path contains the name of a person.

use std::borrow::Cow;
use std::path::Path;

use super::HOME_PLACEHOLDER;
use super::text::{Rewriter, ends_word, is_inside_word, is_word_byte};

/// Longest folder name that is read as a Windows user name with spaces in it.
const MAX_WINDOWS_NAME: usize = 64;

/// Quoting text several times doubles its backslashes every time. More separators than this are
/// not one path, and counting them again and again would take forever.
const MAX_SEPARATORS: usize = 64;

/// Folders of a server that contain the home folders.
const SHARED_HOMES: [&str; 4] = ["users", "home", "homes", "profiles"];

/// A configured home folder, matched however its separators and letters are written.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HomeDir {
    parts: Vec<String>,
    /// Paths on Windows ignore case.
    ignores_case: bool,
    /// All paths do, except those with a drive letter.
    starts_with_separator: bool,
}

impl HomeDir {
    /// Returns `None` for paths that do not name a folder, such as `/` and `C:\`.
    pub(super) fn new(path: &Path) -> Option<Self> {
        let text = path.to_string_lossy();
        let text = match text.strip_prefix(r"\\?\UNC") {
            Some(server) => format!(r"\{server}"),
            None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
        };
        let has_drive = text.as_bytes().get(1) == Some(&b':');
        let is_server = text.starts_with(r"\\");
        if !has_drive && !is_server && !text.starts_with('/') {
            return None;
        }
        let ignores_case = has_drive || is_server;
        let parts: Vec<String> = text
            .split(|c| c == '/' || (ignores_case && c == '\\'))
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        // The first part is the drive or the server.
        (parts.len() > usize::from(ignores_case)).then_some(Self {
            parts,
            ignores_case,
            starts_with_separator: !has_drive,
        })
    }

    /// Returns the end of this folder's path if it starts at `at`.
    fn end_at(&self, bytes: &[u8], at: usize) -> Option<usize> {
        let mut end = at;
        for (index, part) in self.parts.iter().enumerate() {
            if index > 0 || self.starts_with_separator {
                end = skip_separators(bytes, end)?;
            }
            let found = bytes.get(end..end + part.len())?;
            let is_same = if self.ignores_case {
                found.eq_ignore_ascii_case(part.as_bytes())
            } else {
                found == part.as_bytes()
            };
            if !is_same {
                return None;
            }
            end += part.len();
        }
        let is_longer_name = bytes
            .get(end)
            .is_some_and(|&byte| is_word_byte(byte) || byte == b'-' || !byte.is_ascii());
        (!is_longer_name).then_some(end)
    }
}

/// Replaces the configured home folders and any path that looks like one.
pub(super) fn home_paths<'a>(input: &'a str, known: &[HomeDir]) -> Cow<'a, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut at = 0;
    while at < bytes.len() {
        let can_start = matches!(bytes[at], b'/' | b'\\') || bytes.get(at + 1) == Some(&b':');
        let end = (can_start && !is_inside_word(bytes, at))
            .then(|| {
                known
                    .iter()
                    .find_map(|home| home.end_at(bytes, at))
                    .or_else(|| unix_home_end(bytes, at))
                    .or_else(|| windows_home_end(bytes, at))
                    .or_else(|| shared_home_end(bytes, at))
            })
            .flatten();
        if let Some(end) = end {
            out.replace(at..end, HOME_PLACEHOLDER);
            at = end;
        } else {
            at += 1;
        }
    }
    out.finish()
}

/// Matches `/home/<name>/` and `/Users/<name>/`, plus `/c/Users/<name>` and similar spellings
/// of a Windows folder.
///
/// The trailing slash matters: `/home/index` is far more often a web address than a folder.
fn unix_home_end(bytes: &[u8], at: usize) -> Option<usize> {
    const USERS: &[u8] = b"/Users/";

    let rest = &bytes[at..];
    for prefix in [b"/home/".as_slice(), USERS] {
        if rest.starts_with(prefix) {
            let end = name_end(bytes, at + prefix.len())?;
            return (bytes.get(end) == Some(&b'/')).then_some(end);
        }
    }
    [b"/".as_slice(), b"/mnt/", b"/cygdrive/"]
        .into_iter()
        .find_map(|mount| {
            let [drive, folder @ ..] = rest.strip_prefix(mount)? else {
                return None;
            };
            let is_users = drive.is_ascii_alphabetic()
                && folder.get(..USERS.len())?.eq_ignore_ascii_case(USERS);
            is_users.then(|| name_end(bytes, at + mount.len() + 1 + USERS.len()))?
        })
}

/// Matches `C:\Users\<name>` with any kind and number of separators.
fn windows_home_end(bytes: &[u8], at: usize) -> Option<usize> {
    if !bytes[at].is_ascii_alphabetic() || bytes.get(at + 1) != Some(&b':') {
        return None;
    }
    let users = skip_separators(bytes, at + 2)?;
    let users_end = users + b"Users".len();
    if !bytes.get(users..users_end)?.eq_ignore_ascii_case(b"Users") {
        return None;
    }
    windows_name_end(bytes, skip_separators(bytes, users_end)?)
}

/// Matches `\\server\users\<name>` and `\\wsl$\<system>\home\<name>`.
fn shared_home_end(bytes: &[u8], at: usize) -> Option<usize> {
    // The folder follows the name of the server, or one more name.
    const MAX_DEPTH: usize = 2;

    let mut part = skip_separators(bytes, at)?;
    // Quoted text has twice as many of all of them, so `D:\\data\\users\\x` is something else.
    let separator_len = (part - at) / 2;
    if separator_len == 0 || !bytes[at..part].iter().all(|byte| *byte == b'\\') {
        return None;
    }
    for depth in 0..=MAX_DEPTH {
        let len = bytes[part..]
            .iter()
            .take(MAX_WINDOWS_NAME)
            .take_while(|&&byte| is_word_byte(byte) || matches!(byte, b'-' | b'.' | b'$' | b' '))
            .count();
        let name = &bytes[part..part + len];
        let next = skip_separators(bytes, part + len)?;
        if len == 0 || next - (part + len) != separator_len {
            return None;
        }
        let mut homes = SHARED_HOMES.iter();
        if depth > 0 && homes.any(|folder| name.eq_ignore_ascii_case(folder.as_bytes())) {
            return windows_name_end(bytes, next);
        }
        part = next;
    }
    None
}

/// Returns the end of the user name at `name`, which may contain spaces.
///
/// `C:\Users\Ada Lovelace\file` has a space in the name, `C:\Users\ada is missing` does not.
fn windows_name_end(bytes: &[u8], name: usize) -> Option<usize> {
    let separator = bytes[name - 1];
    let whole = bytes[name..]
        .iter()
        .take(MAX_WINDOWS_NAME + 1)
        .position(|&byte| byte.is_ascii_control() || br#"\/:*?"<>|"#.contains(&byte));
    match whole {
        Some(len) if len > 0 && bytes[name + len] == separator && bytes[name + len - 1] != b' ' => {
            Some(name + len)
        }
        _ => name_end(bytes, name),
    }
}

fn skip_separators(bytes: &[u8], from: usize) -> Option<usize> {
    let count = bytes
        .get(from..)?
        .iter()
        .take(MAX_SEPARATORS)
        .take_while(|&&byte| matches!(byte, b'/' | b'\\'))
        .count();
    (count > 0).then_some(from + count)
}

/// Returns the end of the folder name at `start`, or `None` when there is no name.
fn name_end(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes
        .get(start..)?
        .iter()
        .position(|&byte| {
            ends_word(byte)
                || matches!(
                    byte,
                    b'/' | b',' | b';' | b':' | b')' | b']' | b'}' | b'|' | b'?' | b'#' | b'&'
                )
        })
        .unwrap_or(bytes.len() - start);
    (len > 0).then_some(start + len)
}
