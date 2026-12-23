//! Programs that come with the operating system.

use std::ffi::OsString;
use std::path::PathBuf;

/// Returns the full path of a program that comes with Windows, for example `certutil`.
///
/// Without a path, Windows first looks next to the running application. That is often the
/// downloads folder, where a web page may have put another program with this name.
#[must_use]
pub fn windows_program(name: &str) -> PathBuf {
    program_in(std::env::var_os("SystemRoot"), name)
}

fn program_in(system_root: Option<OsString>, name: &str) -> PathBuf {
    let system_root = system_root.filter(|root| !root.is_empty());
    let mut path = PathBuf::from(system_root.unwrap_or_else(|| r"C:\Windows".into()));
    path.push("System32");
    path.push(format!("{name}.exe"));
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_of_the_system_is_always_part_of_the_path() {
        let expected = |root: &str| PathBuf::from(root).join("System32").join("sample.exe");
        assert_eq!(
            program_in(Some("D:\\Win".into()), "sample"),
            expected("D:\\Win")
        );
        for missing in [None, Some(OsString::new())] {
            assert_eq!(program_in(missing, "sample"), expected("C:\\Windows"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn programs_of_the_system_are_found() {
        for name in ["cmd", "certutil"] {
            assert!(windows_program(name).is_file(), "{name}");
        }
    }
}
