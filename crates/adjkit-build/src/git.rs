//! Finds out which version of the source code is being built.

use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) const UNKNOWN: &str = "unknown";

#[derive(Debug)]
pub(crate) struct Revision {
    pub sha: String,
    pub tree_state: String,
    /// Files that make this outdated when they change.
    pub watched: Vec<PathBuf>,
}

/// Runs Git in `repository` and returns what it prints.
fn git(repository: &Path, arguments: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    // Without this, looking at the state updates a watched file, which starts the script again.
    command
        .args(["--no-optional-locks", "-C"])
        .arg(repository)
        .args(arguments);
    // Set when Git itself starts the build, for example in a hook of another repository.
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(variable);
    }
    let output = command
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8(output.stdout).ok()
}

pub(crate) fn detect(repository: &Path) -> Revision {
    let mut revision = Revision {
        sha: UNKNOWN.to_owned(),
        tree_state: UNKNOWN.to_owned(),
        watched: Vec::new(),
    };
    // A copy of the source code without its own history may be in a folder of another project.
    if !repository.join(".git").exists() {
        return revision;
    }
    if let Some(sha) = git(repository, &["rev-parse", "HEAD"]) {
        sha.trim().clone_into(&mut revision.sha);
    }
    // One of these changes with every commit, checkout, and so on.
    for name in ["HEAD", "index", "logs/HEAD"] {
        if let Some(path) = git(repository, &["rev-parse", "--git-path", name]) {
            revision.watched.push(repository.join(path.trim()));
        }
    }
    if let Some(changes) = git(
        repository,
        &["status", "--porcelain", "--untracked-files=no"],
    ) {
        if changes.is_empty() {
            "clean".clone_into(&mut revision.tree_state);
            // The first change to any of them ends this state. Further ones make no difference.
            let files = git(repository, &["ls-files", "-z"]).unwrap_or_default();
            let files = files
                .split_terminator('\0')
                .map(|file| repository.join(file));
            revision.watched.extend(files);
        } else {
            "dirty".clone_into(&mut revision.tree_state);
        }
    }
    // Cargo would run the script every time for a file that does not exist.
    revision.watched.retain(|path| path.exists());
    revision
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn run(repository: &Path, arguments: &[&str]) {
        let settings = [
            "-c",
            "user.name=acct-alpha",
            "-c",
            "user.email=acct-alpha@example.test",
            "-c",
            "commit.gpgsign=false",
        ];
        let arguments = [&settings[..], arguments].concat();
        git(repository, &arguments).expect("git works");
    }

    #[test]
    fn a_change_ends_the_clean_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repository = dir.path();
        assert_eq!(detect(repository).sha, UNKNOWN, "no repository yet");
        fs::create_dir(repository.join("src")).expect("folder");
        let file = repository.join("src").join("main.rs");
        fs::write(&file, "fn main() {}\n").expect("write");
        run(repository, &["init", "--quiet"]);
        run(repository, &["add", "."]);
        run(repository, &["commit", "--quiet", "--message=first"]);

        let clean = detect(repository);
        assert_eq!(clean.sha.len(), 40, "{clean:?}");
        assert_eq!(clean.tree_state, "clean");
        let is_watched = |revision: &Revision, file: &Path| {
            let watched = &revision.watched;
            watched.iter().any(|path| path.ends_with(file))
        };
        let main = Path::new("src/main.rs");
        assert!(is_watched(&clean, main), "{clean:?}");
        assert!(is_watched(&clean, Path::new(".git/index")), "{clean:?}");

        fs::write(&file, "fn main() { run() }\n").expect("write");
        let dirty = detect(repository);
        assert_eq!(
            (dirty.sha, dirty.tree_state),
            (clean.sha, "dirty".to_owned())
        );
        assert!(!dirty.watched.iter().any(|path| path.ends_with(main)));
    }

    #[test]
    fn a_folder_without_its_own_history_is_unknown() {
        let dir = tempfile::tempdir().expect("tempdir");
        run(dir.path(), &["init", "--quiet"]);
        let inner = dir.path().join("vendor");
        fs::create_dir(&inner).expect("folder");
        let revision = detect(&inner);
        assert_eq!(revision.tree_state, UNKNOWN);
        assert_eq!(revision.watched, Vec::<PathBuf>::new());
    }
}
