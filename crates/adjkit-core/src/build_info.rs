//! Build metadata and git tree state reporting.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Shape of the working tree when the build was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeState {
    /// Working tree had no uncommitted changes.
    Clean,
    /// Working tree had uncommitted changes.
    Dirty,
    /// Tree state could not be determined.
    Unknown,
}

impl TreeState {
    /// Parse a tree state string leniently, falling back to [`TreeState::Unknown`].
    #[must_use]
    pub fn from_str_lossy(value: &str) -> Self {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("clean") {
            Self::Clean
        } else if trimmed.eq_ignore_ascii_case("dirty") {
            Self::Dirty
        } else {
            Self::Unknown
        }
    }
}

/// Release classification derived from git metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildKind {
    /// Reproducible release build from a known, clean revision.
    Release,
    /// Development or unreproducible build.
    Dev,
}

impl BuildKind {
    /// Derive the build kind from git SHA and tree state.
    ///
    /// Returns [`BuildKind::Release`] only when `git_sha` is known and
    /// non-empty and `tree_state` is [`TreeState::Clean`].
    #[must_use]
    pub fn derive(git_sha: &str, tree_state: TreeState) -> Self {
        let sha = git_sha.trim();
        if !sha.is_empty() && !sha.eq_ignore_ascii_case("unknown") && tree_state == TreeState::Clean
        {
            Self::Release
        } else {
            Self::Dev
        }
    }
}

/// Build metadata embedded in or reported by a binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// Semantic package version.
    pub version: String,
    /// Full git commit SHA, or `"unknown"`.
    pub git_sha: String,
    /// Short git commit SHA, or `"unknown"`.
    pub git_sha_short: String,
    /// Working tree state at build time.
    pub tree_state: TreeState,
    /// Derived release or development classification.
    pub build_kind: BuildKind,
    /// Cargo build profile name.
    pub profile: String,
    /// Optional UI asset stamp.
    pub ui_stamp: Option<String>,
    /// Additional build metadata entries.
    pub extra: BTreeMap<String, String>,
}

impl BuildInfo {
    /// Construct [`BuildInfo`] from raw build inputs.
    #[must_use]
    pub fn from_parts(
        version: impl Into<String>,
        git_sha: impl Into<String>,
        tree_state: &str,
        profile: impl Into<String>,
        ui_stamp: Option<&str>,
    ) -> Self {
        let version = version.into();
        let git_sha = git_sha.into().trim().to_owned();
        let tree_state = TreeState::from_str_lossy(tree_state);
        let build_kind = BuildKind::derive(&git_sha, tree_state);
        let git_sha_short = short_sha(&git_sha);
        let ui_stamp = ui_stamp
            .map(str::trim)
            .filter(|stamp| !stamp.is_empty())
            .map(str::to_owned);

        Self {
            version,
            git_sha,
            git_sha_short,
            tree_state,
            build_kind,
            profile: profile.into(),
            ui_stamp,
            extra: BTreeMap::new(),
        }
    }

    /// Insert an additional metadata entry and return the updated value.
    #[must_use]
    pub fn with_extra(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra.insert(key.into(), value.into());
        self
    }
}

fn short_sha(git_sha: &str) -> String {
    let sha = git_sha.trim();
    if sha.is_empty() || sha.eq_ignore_ascii_case("unknown") {
        return "unknown".to_owned();
    }
    sha.chars().take(7).collect()
}

/// Describes the build of the package that uses this macro, as a [`BuildInfo`].
///
/// The version comes from its `Cargo.toml`. Call `adjkit_build::emit_build_info` in its `build.rs`
/// to add the commit, whether there were uncommitted changes, and the profile.
///
/// ```
/// let build = adjkit_core::build_info!();
/// assert!(!build.version.is_empty());
/// ```
#[macro_export]
macro_rules! build_info {
    () => {
        $crate::BuildInfo::from_parts(
            ::core::env!("CARGO_PKG_VERSION"),
            ::core::option_env!("ADJKIT_GIT_SHA").unwrap_or("unknown"),
            ::core::option_env!("ADJKIT_GIT_TREE_STATE").unwrap_or("unknown"),
            ::core::option_env!("ADJKIT_PROFILE").unwrap_or("unknown"),
            ::core::option_env!("ADJKIT_UI_STAMP"),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tree_state_parses_leniently() {
        assert_eq!(TreeState::from_str_lossy("clean"), TreeState::Clean);
        assert_eq!(TreeState::from_str_lossy("  CLEAN "), TreeState::Clean);
        assert_eq!(TreeState::from_str_lossy("dirty"), TreeState::Dirty);
        assert_eq!(TreeState::from_str_lossy("Dirty"), TreeState::Dirty);
        assert_eq!(TreeState::from_str_lossy("unknown"), TreeState::Unknown);
        assert_eq!(TreeState::from_str_lossy("weird"), TreeState::Unknown);
        assert_eq!(TreeState::from_str_lossy(""), TreeState::Unknown);
    }

    #[test]
    fn build_kind_truth_table() {
        assert_eq!(
            BuildKind::derive("abc1234", TreeState::Clean),
            BuildKind::Release
        );
        assert_eq!(
            BuildKind::derive("  abc1234  ", TreeState::Clean),
            BuildKind::Release
        );
        assert_eq!(
            BuildKind::derive("abc1234", TreeState::Dirty),
            BuildKind::Dev
        );
        assert_eq!(
            BuildKind::derive("abc1234", TreeState::Unknown),
            BuildKind::Dev
        );
        assert_eq!(
            BuildKind::derive("unknown", TreeState::Clean),
            BuildKind::Dev
        );
        assert_eq!(
            BuildKind::derive("UNKNOWN", TreeState::Clean),
            BuildKind::Dev
        );
        assert_eq!(BuildKind::derive("   ", TreeState::Clean), BuildKind::Dev);
        assert_eq!(BuildKind::derive("", TreeState::Clean), BuildKind::Dev);
        assert_eq!(
            BuildKind::derive("unknown", TreeState::Dirty),
            BuildKind::Dev
        );
    }

    #[test]
    fn from_parts_normalizes_fields() {
        let info = BuildInfo::from_parts(
            "0.1.0",
            "0123456789abcdef",
            "clean",
            "release",
            Some(" ui-42 "),
        );
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.git_sha, "0123456789abcdef");
        assert_eq!(info.git_sha_short, "0123456");
        assert_eq!(info.tree_state, TreeState::Clean);
        assert_eq!(info.build_kind, BuildKind::Release);
        assert_eq!(info.profile, "release");
        assert_eq!(info.ui_stamp.as_deref(), Some("ui-42"));
        assert!(info.extra.is_empty());
    }

    #[test]
    fn from_parts_handles_unknown_sha_and_empty_stamp() {
        let info = BuildInfo::from_parts("0.1.0", "unknown", "dirty", "dev", Some("   "));
        assert_eq!(info.git_sha, "unknown");
        assert_eq!(info.git_sha_short, "unknown");
        assert_eq!(info.tree_state, TreeState::Dirty);
        assert_eq!(info.build_kind, BuildKind::Dev);
        assert_eq!(info.ui_stamp, None);

        let blank = BuildInfo::from_parts("0.1.0", "", "unknown", "dev", None);
        assert_eq!(blank.git_sha_short, "unknown");
        assert_eq!(blank.tree_state, TreeState::Unknown);
        assert_eq!(blank.build_kind, BuildKind::Dev);
        assert_eq!(blank.ui_stamp, None);

        let short_sha = BuildInfo::from_parts("0.1.0", "abc", "clean", "release", Some(""));
        assert_eq!(short_sha.git_sha_short, "abc");
        assert_eq!(short_sha.build_kind, BuildKind::Release);
        assert_eq!(short_sha.ui_stamp, None);
    }

    #[test]
    fn with_extra_inserts_entries() {
        let info = BuildInfo::from_parts("0.1.0", "abcdef1234567890", "clean", "release", None)
            .with_extra("target", "sample-target")
            .with_extra("features", "core")
            .with_extra("features", "core,obs");
        assert_eq!(
            info.extra.get("target").map(String::as_str),
            Some("sample-target")
        );
        assert_eq!(
            info.extra.get("features").map(String::as_str),
            Some("core,obs")
        );
        assert_eq!(info.extra.len(), 2);
    }

    #[test]
    fn json_serialization_matches_schema() {
        let info = BuildInfo::from_parts(
            "0.1.0",
            "abcdef1234567890",
            "clean",
            "release",
            Some("ui-1"),
        )
        .with_extra("channel", "stable");
        let value = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            value,
            json!({
                "version": "0.1.0",
                "git_sha": "abcdef1234567890",
                "git_sha_short": "abcdef1",
                "tree_state": "clean",
                "build_kind": "release",
                "profile": "release",
                "ui_stamp": "ui-1",
                "extra": {"channel": "stable"}
            })
        );
        let decoded: BuildInfo = serde_json::from_value(value).expect("deserialize");
        assert_eq!(decoded, info);
    }
}
