//! Names that work in file systems and addresses everywhere.

use adjkit_core::is_portable_name;

const MAX_FILE_NAME_LEN: usize = 128;
const MAX_VERSION_LEN: usize = 64;

/// Returns whether `name` can be the name of a file that a release server offers.
///
/// Such names have up to 128 ASCII letters, digits, `.`, `_`, and `-`. They do not start or end
/// with a dot, and Windows accepts them.
#[must_use]
pub fn is_file_name(name: &str) -> bool {
    name.len() <= MAX_FILE_NAME_LEN && is_simple(name, b"._-") && is_portable_name(name)
}

/// Returns whether `text` can be a version: up to 64 ASCII letters, digits, `.`, `_`, `+`, and
/// `-`, starting with a letter or digit.
///
/// Versions are also names of folders, so names that Windows reserves are refused.
#[must_use]
pub fn is_version(text: &str) -> bool {
    text.len() <= MAX_VERSION_LEN && is_simple(text, b"._+-") && is_portable_name(text)
}

/// Returns whether `text` starts with a letter or digit and goes on with those or `others`.
fn is_simple(text: &str, others: &[u8]) -> bool {
    text.starts_with(|first: char| first.is_ascii_alphanumeric())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || others.contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_plain() {
        for name in ["sample-app_1.2.0.exe", "100.pack", "a", "nullable", "com10"] {
            assert!(is_file_name(name), "{name}");
        }
        let long = "a".repeat(129);
        for name in [
            "", ".", "..", ".hidden", "-option", "a/b", r"a\b", "a:b", "a b", "a.", "ä", "a\0",
            "nul", "NUL.txt", "com1.exe", "a+b", &long,
        ] {
            assert!(!is_file_name(name), "{name:?}");
        }
    }

    #[test]
    fn versions_are_safe_names_of_folders() {
        for version in ["1", "1.2.0-beta.1+build_7", "2026.01.31", "v1.0", "a1b2c3"] {
            assert!(is_version(version), "{version}");
        }
        let long = "1".repeat(65);
        for version in ["", "..", "1/2", "../1", "1 2", "+1", "1.", "aux", &long] {
            assert!(!is_version(version), "{version:?}");
        }
    }
}
