//! Names that every file system accepts.

/// Returns whether every system accepts `name` for one file or folder and means the same by it.
///
/// Windows drops dots and spaces at the end, so `..` and `a.` are refused as well. It also opens
/// a device instead of a file for some names, and a colon leads to a hidden stream of a file.
#[must_use]
pub fn is_portable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|char| char.is_control() || r#"\/:*?"<>|"#.contains(char))
        && !is_device(name)
}

/// Returns whether Windows reserves the name, with or without something after a dot.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) {
        return true;
    }
    ["COM", "LPT"].iter().any(|port| {
        stem.strip_prefix(port).is_some_and(|number| {
            let mut chars = number.chars();
            let is_digit = |char| matches!(char, '0'..='9' | '¹' | '²' | '³');
            chars.next().is_some_and(is_digit) && chars.next().is_none()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::is_portable_name;

    #[test]
    fn portable_names_may_use_any_language() {
        for name in ["日本語.json", "über uns.txt", ".settings", "a+b", "console"] {
            assert!(is_portable_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            "a ",
            "a/b",
            "a:stream",
            "a?",
            "a\u{7}",
            "Con",
            "LPT¹.log",
            "nul .txt",
            "conout$",
        ] {
            assert!(!is_portable_name(name), "{name:?}");
        }
    }
}
