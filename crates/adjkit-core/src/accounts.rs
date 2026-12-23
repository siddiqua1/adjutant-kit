//! Account registry persistence and external key hashing.
//!
//! Accounts are namespaced by [`PluginId`] and stored in a single JSON registry
//! under the application data directory. External account keys are never stored
//! in clear form; callers persist only the digest produced by
//! [`hash_external_account_key`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::data_dir::write_private_bytes_atomic;
use crate::identity::{AccountId, PluginId};

/// Errors returned by account registry operations.
#[derive(Debug, Error)]
pub enum AccountError {
    /// The requested account does not exist in the registry.
    #[error("account `{account_id}` not found for plugin `{plugin_id}`")]
    NotFound {
        /// Plugin namespace that was queried.
        plugin_id: PluginId,
        /// Account identifier that was queried.
        account_id: AccountId,
    },
    /// Another account of the plugin has the same identifier in other letters, such as
    /// `Alpha` and `alpha`. On systems that ignore case, both would share one folder.
    #[error("account `{account_id}` differs from `{existing}` only in upper and lower case")]
    SimilarId {
        /// Account identifier that was refused.
        account_id: AccountId,
        /// Account identifier that is already in use.
        existing: AccountId,
    },
    /// A plugin or account identifier is not a safe single path segment.
    #[error("invalid account storage path segment: {0}")]
    InvalidPath(String),
    /// The underlying filesystem operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The registry could not be encoded or decoded as JSON.
    #[error("account registry serialization failed: {0}")]
    Serialization(String),
}

/// A persisted account profile for a single plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountProfile {
    /// Unique account identifier within its plugin namespace.
    pub id: AccountId,
    /// Plugin that owns the account.
    pub plugin_id: PluginId,
    /// Human-readable display name.
    pub display_name: String,
    /// Optional SHA-256 hex digest of an external account key.
    pub external_key_hash: Option<String>,
    /// Free-form labels attached to the account.
    pub labels: Vec<String>,
    /// Arbitrary JSON metadata attached to the account.
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Creation timestamp in Unix epoch seconds.
    pub created_at_epoch_secs: u64,
    /// Last seen timestamp in Unix epoch seconds.
    pub last_seen_epoch_secs: u64,
}

/// Computes a deterministic SHA-256 hex digest for an external account key.
///
/// The digest input is length-prefixed to avoid ambiguity:
/// an 8-byte big-endian length of `namespace`, the UTF-8 bytes of `namespace`,
/// then the UTF-8 bytes of `raw_key`.
///
/// This hides keys that nobody can guess. Short ones, such as a number with ten digits, can be
/// found by trying all of them, so treat the digest of such a key as private too.
#[must_use]
pub fn hash_external_account_key(namespace: &str, raw_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update((namespace.len() as u64).to_be_bytes());
    hasher.update(namespace.as_bytes());
    hasher.update(raw_key.as_bytes());
    hex::encode(hasher.finalize())
}

/// Serializable state of the account registry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountRegistryState {
    /// Currently active account for each plugin that has one selected.
    pub active_by_plugin: BTreeMap<PluginId, AccountId>,
    /// Accounts keyed by `"<plugin_id>:<account_id>"`.
    pub accounts: BTreeMap<String, AccountProfile>,
}

impl AccountRegistryState {
    fn composite_key(plugin_id: &PluginId, account_id: &AccountId) -> String {
        format!("{}:{}", plugin_id.as_str(), account_id.as_str())
    }

    fn profile_key(profile: &AccountProfile) -> String {
        Self::composite_key(&profile.plugin_id, &profile.id)
    }
}

/// File-backed account registry operating on `<data_dir>/accounts/registry.json`.
#[derive(Debug, Clone)]
pub struct AccountStore {
    data_dir: PathBuf,
    state: AccountRegistryState,
}

impl AccountStore {
    /// Opens the account store rooted at `data_dir`, loading the existing
    /// registry if present or starting from an empty state otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`AccountError::Io`] if the registry cannot be read, or
    /// [`AccountError::Serialization`] if the registry JSON is invalid.
    pub fn open(data_dir: impl Into<PathBuf>) -> Result<Self, AccountError> {
        let data_dir = data_dir.into();
        let registry_path = Self::registry_path_for(&data_dir);
        let state = match fs::read(&registry_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|err| AccountError::Serialization(err.to_string()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                AccountRegistryState::default()
            }
            Err(err) => return Err(AccountError::Io(err)),
        };
        Ok(Self { data_dir, state })
    }

    fn registry_path_for(data_dir: &Path) -> PathBuf {
        data_dir.join("accounts").join("registry.json")
    }

    /// Returns the path to the persisted registry JSON file.
    #[must_use]
    pub fn registry_path(&self) -> PathBuf {
        Self::registry_path_for(&self.data_dir)
    }

    fn persist(&self) -> Result<(), AccountError> {
        let bytes = serde_json::to_vec_pretty(&self.state)
            .map_err(|err| AccountError::Serialization(err.to_string()))?;
        write_private_bytes_atomic(&self.registry_path(), &bytes)?;
        Ok(())
    }

    /// Inserts or replaces a profile and persists the registry atomically.
    ///
    /// # Errors
    ///
    /// Returns [`AccountError::SimilarId`] if another account has almost the same identifier,
    /// [`AccountError::Serialization`] if the state cannot be encoded, or
    /// [`AccountError::Io`] if the atomic write fails.
    pub fn upsert_account(&mut self, profile: AccountProfile) -> Result<(), AccountError> {
        let accounts = self.list_for_plugin(&profile.plugin_id);
        let similar = accounts.into_iter().find(|other| {
            let (id, other_id) = (profile.id.as_str(), other.id.as_str());
            id != other_id && id.eq_ignore_ascii_case(other_id)
        });
        if let Some(existing) = similar.map(|other| other.id.clone()) {
            return Err(AccountError::SimilarId {
                account_id: profile.id,
                existing,
            });
        }
        let key = AccountRegistryState::profile_key(&profile);
        self.state.accounts.insert(key, profile);
        self.persist()
    }

    /// Removes a profile, clearing any active selection pointing at it.
    ///
    /// Returns `Ok(true)` when a profile was removed and `Ok(false)` when no
    /// matching profile existed. The registry is persisted only when changed.
    ///
    /// # Errors
    ///
    /// Returns [`AccountError::Serialization`] if the state cannot be encoded,
    /// or [`AccountError::Io`] if the atomic write fails.
    pub fn remove_account(
        &mut self,
        plugin_id: &PluginId,
        account_id: &AccountId,
    ) -> Result<bool, AccountError> {
        let key = AccountRegistryState::composite_key(plugin_id, account_id);
        if self.state.accounts.remove(&key).is_none() {
            return Ok(false);
        }
        if self.state.active_by_plugin.get(plugin_id) == Some(account_id) {
            self.state.active_by_plugin.remove(plugin_id);
        }
        self.persist()?;
        Ok(true)
    }

    /// Looks up a profile by plugin and account identifier.
    #[must_use]
    pub fn get_account(
        &self,
        plugin_id: &PluginId,
        account_id: &AccountId,
    ) -> Option<&AccountProfile> {
        let key = AccountRegistryState::composite_key(plugin_id, account_id);
        self.state.accounts.get(&key)
    }

    /// Lists all profiles belonging to `plugin_id`.
    #[must_use]
    pub fn list_for_plugin(&self, plugin_id: &PluginId) -> Vec<&AccountProfile> {
        self.state
            .accounts
            .values()
            .filter(|profile| &profile.plugin_id == plugin_id)
            .collect()
    }

    /// Marks an existing account as active for its plugin and persists the
    /// registry atomically.
    ///
    /// # Errors
    ///
    /// Returns [`AccountError::NotFound`] if the account does not exist,
    /// [`AccountError::Serialization`] if the state cannot be encoded, or
    /// [`AccountError::Io`] if the atomic write fails.
    pub fn set_active(
        &mut self,
        plugin_id: PluginId,
        account_id: AccountId,
    ) -> Result<(), AccountError> {
        let key = AccountRegistryState::composite_key(&plugin_id, &account_id);
        if !self.state.accounts.contains_key(&key) {
            return Err(AccountError::NotFound {
                plugin_id,
                account_id,
            });
        }
        self.state.active_by_plugin.insert(plugin_id, account_id);
        self.persist()
    }

    /// Returns the currently active profile for `plugin_id`, if any.
    #[must_use]
    pub fn active_for_plugin(&self, plugin_id: &PluginId) -> Option<&AccountProfile> {
        let account_id = self.state.active_by_plugin.get(plugin_id)?;
        self.get_account(plugin_id, account_id)
    }

    /// Returns the isolated data directory for an account:
    /// `<data_dir>/plugins/<plugin_id>/accounts/<account_id>`.
    ///
    /// # Errors
    ///
    /// Returns [`AccountError::InvalidPath`] if either identifier is empty,
    /// contains a path separator, or contains `..`.
    pub fn account_data_dir(
        &self,
        plugin_id: &PluginId,
        account_id: &AccountId,
    ) -> Result<PathBuf, AccountError> {
        validate_segment(plugin_id.as_str())?;
        validate_segment(account_id.as_str())?;
        Ok(self
            .data_dir
            .join("plugins")
            .join(plugin_id.as_str())
            .join("accounts")
            .join(account_id.as_str()))
    }
}

fn validate_segment(segment: &str) -> Result<(), AccountError> {
    let invalid = segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains("..");
    if invalid {
        return Err(AccountError::InvalidPath(segment.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn plugin(id: &str) -> PluginId {
        PluginId::new(id).expect("valid test plugin id")
    }

    fn account(id: &str) -> AccountId {
        AccountId::new(id).expect("valid test account id")
    }

    fn sample_profile(plugin_id: &str, account_id: &str) -> AccountProfile {
        AccountProfile {
            id: account(account_id),
            plugin_id: plugin(plugin_id),
            display_name: "Alpha".to_string(),
            external_key_hash: None,
            labels: vec!["primary".to_string()],
            metadata: BTreeMap::from([("example".to_string(), json!(1))]),
            created_at_epoch_secs: 1_700_000_000,
            last_seen_epoch_secs: 1_700_000_100,
        }
    }

    #[test]
    fn hash_external_account_key_is_deterministic_and_namespaced() {
        let first = hash_external_account_key("example-plugin", "raw-secret-key");
        let second = hash_external_account_key("example-plugin", "raw-secret-key");
        let other_namespace = hash_external_account_key("other-plugin", "raw-secret-key");
        let other_key = hash_external_account_key("example-plugin", "other-raw-key");

        assert_eq!(first, second);
        assert_ne!(first, other_namespace);
        assert_ne!(first, other_key);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_external_account_key_avoids_boundary_collisions() {
        let a = hash_external_account_key("ab", "c");
        let b = hash_external_account_key("a", "bc");
        assert_ne!(a, b);
    }

    #[test]
    fn open_initializes_empty_registry() {
        let dir = TempDir::new().expect("temp dir");
        let store = AccountStore::open(dir.path()).expect("open store");
        assert_eq!(
            store.registry_path(),
            dir.path().join("accounts").join("registry.json")
        );
        assert_eq!(
            store.list_for_plugin(&plugin("example-plugin")),
            Vec::<&AccountProfile>::new()
        );
        assert!(store.active_for_plugin(&plugin("example-plugin")).is_none());
    }

    #[test]
    fn upsert_persists_across_reload() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        let profile = sample_profile("example-plugin", "acct-alpha");
        store.upsert_account(profile.clone()).expect("upsert");
        assert!(store.registry_path().exists());

        let reloaded = AccountStore::open(dir.path()).expect("reload");
        assert_eq!(
            reloaded.get_account(&plugin("example-plugin"), &account("acct-alpha")),
            Some(&profile)
        );
    }

    #[test]
    fn upsert_replaces_existing_profile() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        store
            .upsert_account(sample_profile("example-plugin", "acct-alpha"))
            .expect("insert");

        let mut updated = sample_profile("example-plugin", "acct-alpha");
        updated.display_name = "Alpha Updated".to_string();
        updated.last_seen_epoch_secs = 1_700_000_200;
        store.upsert_account(updated.clone()).expect("update");

        let reloaded = AccountStore::open(dir.path()).expect("reload");
        assert_eq!(
            reloaded.get_account(&plugin("example-plugin"), &account("acct-alpha")),
            Some(&updated)
        );
        assert_eq!(reloaded.list_for_plugin(&plugin("example-plugin")).len(), 1);
    }

    #[test]
    fn two_accounts_never_share_a_folder() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        for (plugin_id, account_id) in [
            ("example-plugin", "acct-alpha"),
            ("other-plugin", "Acct-Alpha"),
        ] {
            let profile = sample_profile(plugin_id, account_id);
            store.upsert_account(profile).expect("upsert");
        }
        let error = store
            .upsert_account(sample_profile("example-plugin", "Acct-Alpha"))
            .expect_err("the folder is taken");
        assert!(matches!(error, AccountError::SimilarId { .. }), "{error}");
        assert_eq!(store.list_for_plugin(&plugin("example-plugin")).len(), 1);
    }

    #[test]
    fn multi_plugin_isolation() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        store
            .upsert_account(sample_profile("example-plugin", "acct-alpha"))
            .expect("upsert alpha");
        store
            .upsert_account(sample_profile("example-plugin", "acct-beta"))
            .expect("upsert beta");
        store
            .upsert_account(sample_profile("other-plugin", "acct-alpha"))
            .expect("upsert other plugin");

        let listed = store.list_for_plugin(&plugin("example-plugin"));
        assert_eq!(listed.len(), 2);
        assert!(
            listed
                .iter()
                .all(|profile| profile.plugin_id == plugin("example-plugin"))
        );

        let other = store.list_for_plugin(&plugin("other-plugin"));
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].plugin_id, plugin("other-plugin"));

        assert!(
            store
                .get_account(&plugin("third-plugin"), &account("acct-alpha"))
                .is_none()
        );
    }

    #[test]
    fn set_active_and_remove_clears_selection() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        store
            .upsert_account(sample_profile("example-plugin", "acct-alpha"))
            .expect("upsert alpha");
        store
            .upsert_account(sample_profile("example-plugin", "acct-beta"))
            .expect("upsert beta");

        store
            .set_active(plugin("example-plugin"), account("acct-alpha"))
            .expect("set active");
        assert_eq!(
            store
                .active_for_plugin(&plugin("example-plugin"))
                .map(|profile| profile.id.clone()),
            Some(account("acct-alpha"))
        );

        let reloaded = AccountStore::open(dir.path()).expect("reload");
        assert_eq!(
            reloaded
                .active_for_plugin(&plugin("example-plugin"))
                .map(|profile| profile.id.clone()),
            Some(account("acct-alpha"))
        );

        assert!(
            store
                .remove_account(&plugin("example-plugin"), &account("acct-alpha"))
                .expect("remove")
        );
        assert!(store.active_for_plugin(&plugin("example-plugin")).is_none());
        assert!(
            !store
                .remove_account(&plugin("example-plugin"), &account("acct-alpha"))
                .expect("remove missing")
        );

        store
            .set_active(plugin("example-plugin"), account("acct-beta"))
            .expect("set beta active");
        let reloaded = AccountStore::open(dir.path()).expect("reload");
        assert_eq!(
            reloaded
                .active_for_plugin(&plugin("example-plugin"))
                .map(|profile| profile.id.clone()),
            Some(account("acct-beta"))
        );
    }

    #[test]
    fn set_active_missing_account_returns_not_found() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        let err = store
            .set_active(plugin("example-plugin"), account("acct-missing"))
            .expect_err("missing account");
        match err {
            AccountError::NotFound {
                plugin_id,
                account_id,
            } => {
                assert_eq!(plugin_id, plugin("example-plugin"));
                assert_eq!(account_id, account("acct-missing"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn active_selection_is_isolated_per_plugin() {
        let dir = TempDir::new().expect("temp dir");
        let mut store = AccountStore::open(dir.path()).expect("open store");
        store
            .upsert_account(sample_profile("example-plugin", "acct-alpha"))
            .expect("upsert alpha");
        store
            .upsert_account(sample_profile("other-plugin", "acct-beta"))
            .expect("upsert beta");
        store
            .set_active(plugin("example-plugin"), account("acct-alpha"))
            .expect("set active alpha");
        store
            .set_active(plugin("other-plugin"), account("acct-beta"))
            .expect("set active beta");

        assert_eq!(
            store
                .active_for_plugin(&plugin("example-plugin"))
                .map(|profile| profile.id.clone()),
            Some(account("acct-alpha"))
        );
        assert_eq!(
            store
                .active_for_plugin(&plugin("other-plugin"))
                .map(|profile| profile.id.clone()),
            Some(account("acct-beta"))
        );
    }

    #[test]
    fn account_data_dir_builds_expected_path() {
        let dir = TempDir::new().expect("temp dir");
        let store = AccountStore::open(dir.path()).expect("open store");
        let path = store
            .account_data_dir(&plugin("example-plugin"), &account("acct-alpha"))
            .expect("data dir");
        assert_eq!(
            path,
            dir.path()
                .join("plugins")
                .join("example-plugin")
                .join("accounts")
                .join("acct-alpha")
        );
    }

    #[test]
    fn account_data_dir_rejects_unsafe_segments() {
        let bad_plugins = ["", ".", "..", "a/b", "a\\b", "plugin..x"];
        for bad in bad_plugins {
            assert!(
                PluginId::new(bad).is_err(),
                "plugin id `{bad}` should be rejected"
            );
            let err = validate_segment(bad).expect_err("plugin segment should be rejected");
            assert!(matches!(err, AccountError::InvalidPath(_)));
        }

        let bad_accounts = ["", ".", "..", "a/b", "a\\b", "acct..alpha"];
        for bad in bad_accounts {
            assert!(
                AccountId::new(bad).is_err(),
                "account id `{bad}` should be rejected"
            );
            let err = validate_segment(bad).expect_err("account segment should be rejected");
            assert!(matches!(err, AccountError::InvalidPath(_)));
        }
    }

    #[test]
    fn open_rejects_corrupt_registry() {
        let dir = TempDir::new().expect("temp dir");
        let accounts_dir = dir.path().join("accounts");
        fs::create_dir_all(&accounts_dir).expect("mkdir");
        fs::write(accounts_dir.join("registry.json"), b"not json").expect("write corrupt");

        let err = AccountStore::open(dir.path()).expect_err("corrupt registry");
        assert!(matches!(err, AccountError::Serialization(_)));
    }
}
