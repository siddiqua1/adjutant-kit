//! Helpers for the `build.rs` of an application.
//!
//! ```no_run
//! adjkit_build::emit_build_info("../..");
//! adjkit_build::embed_ui("../../dist");
//! ```
//!
//! After that, `adjkit_core::build_info!()` tells which version of the source code the program
//! was built from, and `adjkit_server::embedded_ui!()` contains the files of the user interface.
//!
//! These environment variables change what the functions do:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `ADJKIT_BUILD_GIT_SHA` | commit to use in place of the one from Git |
//! | `ADJKIT_BUILD_TREE_STATE` | `clean`, `dirty`, or `unknown` in place of the state from Git |
//! | `ADJKIT_REQUIRE_UI` | with `1`, the build fails without a user interface |

mod git;
mod ui;

use std::env;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

/// Remembers the commit, whether there were uncommitted changes, and the build profile.
///
/// `repository` is the folder that contains `.git`. Relative paths start at the folder of the
/// package. Without Git, the values are `unknown`.
///
/// # Panics
///
/// Panics if a variable from the table above has an invalid value, or if the name of a file in
/// the repository contains a line break.
pub fn emit_build_info(repository: impl AsRef<Path>) {
    let revision = git::detect(repository.as_ref());
    for path in &revision.watched {
        tell_cargo("rerun-if-changed", path.display());
    }
    let sha = variable("ADJKIT_BUILD_GIT_SHA").unwrap_or(revision.sha);
    let tree_state = variable("ADJKIT_BUILD_TREE_STATE").unwrap_or(revision.tree_state);
    assert!(
        matches!(&*tree_state, "clean" | "dirty" | "unknown"),
        "ADJKIT_BUILD_TREE_STATE must be clean, dirty, or unknown, not {tree_state:?}"
    );
    let profile = env::var("PROFILE").unwrap_or_else(|_| git::UNKNOWN.to_owned());
    tell_cargo("rustc-env=ADJKIT_GIT_SHA", sha);
    tell_cargo("rustc-env=ADJKIT_GIT_TREE_STATE", tree_state);
    tell_cargo("rustc-env=ADJKIT_PROFILE", profile);
}

/// Embeds the finished files of a web user interface. Names that start with a dot are left out.
///
/// `dist` is the folder with `index.html`. Relative paths start at the folder of the package.
/// Without that file, the build continues with a warning, so that nobody needs web tools to work
/// on the rest.
///
/// # Panics
///
/// Panics if a file cannot be read or is a link, or if the user interface is missing but required.
pub fn embed_ui(dist: impl AsRef<Path>) {
    let dist = dist.as_ref();
    tell_cargo("rerun-if-changed", dist.display());
    let files = if dist.is_dir() {
        ui::find(dist).unwrap_or_else(|error| panic!("cannot read {}: {error}", dist.display()))
    } else {
        Vec::new()
    };
    let is_required = variable("ADJKIT_REQUIRE_UI").is_some_and(|value| value == "1");
    if files.iter().any(|file| file.url == "/index.html") {
        let stamp = ui::stamp(&files);
        let stamp = stamp.unwrap_or_else(|error| panic!("cannot read the user interface: {error}"));
        tell_cargo("rustc-env=ADJKIT_UI_STAMP", stamp);
    } else {
        let problem = format!(
            "the user interface is missing, there is no {}",
            dist.join("index.html").display()
        );
        assert!(!is_required, "{problem}");
        tell_cargo("warning", problem);
    }
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("only works in a build script"));
    fs::write(out_dir.join("adjkit_ui.rs"), ui::code(&files)).expect("cannot write to OUT_DIR");
}

/// Reads an environment variable and runs the build script again when it changes.
fn variable(name: &str) -> Option<String> {
    tell_cargo("rerun-if-env-changed", name);
    let value = env::var(name).ok()?.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn tell_cargo(instruction: &str, value: impl Display) {
    println!("{}", line(instruction, &value.to_string()));
}

/// Returns one line for Cargo.
///
/// Every line is an instruction of its own. If a file name could contain a line break, whoever
/// adds a file to the repository could also set variables for the compiler, such as the key that
/// updates are checked with.
fn line(instruction: &str, value: &str) -> String {
    assert!(
        !value.contains(['\n', '\r']),
        "a line break in {value:?} could give orders to Cargo"
    );
    format!("cargo:{instruction}={value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_a_single_line() {
        let expected = "cargo:rerun-if-changed=docs/a file.md";
        assert_eq!(line("rerun-if-changed", "docs/a file.md"), expected);
        for line_break in ["\n", "\r"] {
            let name = format!("docs/a{line_break}cargo:rustc-env=SAMPLE_APP_KEY=1");
            let result = std::panic::catch_unwind(|| line("rerun-if-changed", &name));
            assert!(result.is_err(), "{name:?}");
        }
    }
}
