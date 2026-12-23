//! Finding the `adb` program.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use adjkit_core::RedactionPolicy;
use serde::Serialize;

use super::AdbError;

const PROGRAM: &str = if cfg!(windows) { "adb.exe" } else { "adb" };

/// Emulator folders below `Program Files`.
///
/// Every account may create a folder directly on the drive, so emulators that are installed there
/// are only found while they run.
const EMULATOR_FOLDERS: [&[&str]; 4] = [
    &["Netease", "MuMuPlayer"],
    &["Netease", "MuMuPlayer-12.0"],
    &["Netease", "MuMu Player 12"],
    &["BlueStacks_nxt"],
];

/// Copies of `adb` inside an emulator folder.
const EMULATOR_PROGRAMS: [&[&str]; 5] = [
    &["nx_main", "adb.exe"],
    &["nx_device", "12.0", "shell", "adb.exe"],
    &["shell", "adb.exe"],
    &["adb.exe"],
    &["HD-Adb.exe"],
];

/// Emulator programs lie at most this many folders below the emulator folder.
const EMULATOR_DEPTH: usize = 4;

/// How an `adb` program was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AdbSource {
    /// The configured path.
    Configured,
    /// A folder on the search path (`PATH`).
    SearchPath,
    /// An Android SDK or the platform tools.
    Sdk,
    /// The copy that comes with an emulator.
    Emulator,
}

/// An `adb` program on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdbProgram {
    /// Location of the program.
    pub path: PathBuf,
    /// How the program was found.
    pub source: AdbSource,
}

impl AdbProgram {
    /// Replaces the user's home folder in the path, so that it can be shown and shared.
    pub(crate) fn without_home(&self, policy: &RedactionPolicy) -> Self {
        Self {
            path: policy.redact_text(&self.path.to_string_lossy()).into(),
            source: self.source,
        }
    }
}

/// Where to look for `adb`: a configured path, or else the search path, the Android SDK, and the
/// folders of known emulators.
#[derive(Debug, Clone)]
pub struct AdbSearch {
    configured: Option<PathBuf>,
    search_path: Option<OsString>,
    sdk_dirs: Vec<PathBuf>,
    emulator_dirs: Vec<PathBuf>,
    powershell: Option<PathBuf>,
}

impl AdbSearch {
    /// Reads the usual places from the environment of this process.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// Reads the usual places from the given environment variables.
    #[must_use]
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let dir = |name: &str| {
            var(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let program_dirs: Vec<PathBuf> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(dir)
            .collect();

        let sdks = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
            .into_iter()
            .filter_map(dir);
        let default_sdks = [
            dir("LOCALAPPDATA").map(|local| local.join("Android").join("Sdk")),
            dir("HOME").map(|home| home.join("Android").join("Sdk")),
            dir("HOME").map(|home| home.join("Library").join("Android").join("sdk")),
        ];
        let standalone = program_dirs
            .iter()
            .map(|dir| dir.join("android-platform-tools"));
        let sdk_dirs = sdks
            .chain(default_sdks.into_iter().flatten())
            .chain(standalone)
            .map(|sdk| sdk.join("platform-tools"))
            .collect();

        let emulator_dirs = EMULATOR_FOLDERS
            .into_iter()
            .flat_map(|folder| {
                let folder: PathBuf = folder.iter().collect();
                program_dirs.iter().map(move |dir| dir.join(&folder))
            })
            .collect();

        Self {
            configured: None,
            search_path: var("PATH"),
            sdk_dirs,
            emulator_dirs,
            powershell: dir("SystemRoot")
                .map(|root| root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")),
        }
    }

    /// Uses exactly this program, or a program of this name on the search path.
    ///
    /// If it does not exist, no other `adb` is used instead: two versions of `adb` stop each
    /// other's server all the time.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.configured = Some(program.into());
        self
    }

    /// Adds the install folder of an emulator that is not in its usual place.
    #[must_use]
    pub fn with_emulator_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.emulator_dirs.insert(0, dir.into());
        self
    }

    pub(super) fn emulator_dirs(&self) -> &[PathBuf] {
        &self.emulator_dirs
    }

    pub(super) fn powershell(&self) -> Option<&Path> {
        self.powershell.as_deref()
    }

    /// Finds `adb`. `running` holds the folders of emulators that are running right now.
    pub(super) fn locate(&self, running: &[PathBuf]) -> Result<AdbProgram, AdbError> {
        let found = |path: PathBuf, source| AdbProgram { path, source };
        if let Some(configured) = &self.configured {
            return self
                .configured_program(configured)
                .map(|path| found(path, AdbSource::Configured))
                .ok_or_else(|| AdbError::ConfiguredNotFound(configured.display().to_string()));
        }
        let in_sdk = || {
            self.sdk_dirs
                .iter()
                .map(|dir| dir.join(PROGRAM))
                .find(|path| path.is_file())
        };
        let in_emulator = || {
            self.emulator_dirs
                .iter()
                .chain(running)
                .flat_map(|dir| EMULATOR_PROGRAMS.map(|parts| join(dir, parts)))
                .find(|path| path.is_file())
        };
        self.on_search_path(PROGRAM)
            .map(|path| found(path, AdbSource::SearchPath))
            .or_else(|| in_sdk().map(|path| found(path, AdbSource::Sdk)))
            .or_else(|| in_emulator().map(|path| found(path, AdbSource::Emulator)))
            .ok_or(AdbError::NotFound)
    }

    fn configured_program(&self, configured: &Path) -> Option<PathBuf> {
        let mut parts = configured.components();
        if let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) {
            let mut with_suffix = name.to_owned();
            with_suffix.push(std::env::consts::EXE_SUFFIX);
            return self
                .on_search_path(name)
                .or_else(|| self.on_search_path(with_suffix));
        }
        configured
            .is_file()
            .then(|| std::path::absolute(configured).ok())
            .flatten()
    }

    fn on_search_path(&self, name: impl AsRef<Path>) -> Option<PathBuf> {
        // Relative entries would run whatever lies in the current folder.
        std::env::split_paths(self.search_path.as_ref()?)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
    }
}

/// Returns the folders above a program that could be the install folder of its emulator.
pub(super) fn possible_emulator_dirs(program: &Path) -> impl Iterator<Item = PathBuf> {
    program
        .ancestors()
        .skip(1)
        .take(EMULATOR_DEPTH)
        .map(Path::to_path_buf)
}

fn join(dir: &Path, parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(dir.to_path_buf(), |path, part| path.join(part))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn file(path: PathBuf) -> PathBuf {
        fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        fs::write(&path, b"").expect("write file");
        path
    }

    fn search(vars: &[(&str, &Path)]) -> AdbSearch {
        AdbSearch::from_vars(|name| {
            vars.iter()
                .find(|(known, _)| *known == name)
                .map(|(_, value)| value.as_os_str().to_owned())
        })
    }

    #[test]
    fn search_path_wins_over_sdk_and_sdk_over_emulators() {
        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        let sdk = root.path().join("sdk");
        let programs = root.path().join("programs");
        let vars = [
            ("PATH", bin.as_path()),
            ("ANDROID_HOME", sdk.as_path()),
            ("ProgramFiles", programs.as_path()),
        ];
        assert!(matches!(search(&vars).locate(&[]), Err(AdbError::NotFound)));

        // The program may be installed later, so every lookup reads the disk again.
        let emulator = file(join(
            &programs,
            &["Netease", "MuMuPlayer", "nx_main", "adb.exe"],
        ));
        let found = search(&vars).locate(&[]).expect("emulator copy");
        assert_eq!((found.path, found.source), (emulator, AdbSource::Emulator));

        let in_sdk = file(sdk.join("platform-tools").join(PROGRAM));
        let found = search(&vars).locate(&[]).expect("sdk copy");
        assert_eq!((found.path, found.source), (in_sdk, AdbSource::Sdk));

        let on_path = file(bin.join(PROGRAM));
        let found = search(&vars).locate(&[]).expect("search path copy");
        assert_eq!((found.path, found.source), (on_path, AdbSource::SearchPath));
    }

    #[test]
    fn configured_program_is_never_replaced_by_another_one() {
        let root = tempfile::tempdir().expect("tempdir");
        file(root.path().join(PROGRAM));
        let search = search(&[("PATH", root.path())]);

        let missing = root.path().join("tools").join(PROGRAM);
        assert!(matches!(
            search.clone().with_program(&missing).locate(&[]),
            Err(AdbError::ConfiguredNotFound(_))
        ));

        let other = file(root.path().join("other").join("my-adb.exe"));
        let found = search.clone().with_program(&other).locate(&[]);
        assert_eq!(found.expect("configured").path, other);

        let by_name = search.with_program("adb").locate(&[]).expect("by name");
        assert_eq!(by_name.path, root.path().join(PROGRAM));
        assert_eq!(by_name.source, AdbSource::Configured);
    }

    #[test]
    fn relative_search_path_entries_are_ignored() {
        let search = AdbSearch::from_vars(|name| (name == "PATH").then(|| ".".into()));
        assert_eq!(search.on_search_path("Cargo.toml"), None);
    }

    #[test]
    fn running_emulator_leads_to_its_own_copy() {
        let root = tempfile::tempdir().expect("tempdir");
        let install = root.path().join("Apps").join("MuMuPlayer");
        let player = file(join(
            &install,
            &["nx_device", "12.0", "shell", "Player.exe"],
        ));
        let copy = file(join(&install, &["nx_main", "adb.exe"]));

        let dirs: Vec<PathBuf> = possible_emulator_dirs(&player).collect();
        assert!(dirs.contains(&install));
        let found = search(&[]).locate(&dirs).expect("copy of the emulator");
        assert_eq!((found.path, found.source), (copy, AdbSource::Emulator));
    }

    #[test]
    fn shown_path_does_not_contain_the_home_folder() {
        let home = Path::new(if cfg!(windows) {
            r"C:\Users\sample"
        } else {
            "/home/sample"
        });
        let program = AdbProgram {
            path: home.join("tools").join(PROGRAM),
            source: AdbSource::Configured,
        };
        let policy = RedactionPolicy::standard().with_home_dir(home);
        let shown = program.without_home(&policy).path;
        assert!(!shown.to_string_lossy().contains("sample"), "{shown:?}");
        assert!(shown.ends_with(PROGRAM));
    }
}
