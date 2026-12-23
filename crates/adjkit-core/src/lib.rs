//! Core domain-agnostic identity, settings, storage, account, and privacy primitives.

pub mod accounts;
pub mod backoff;
pub mod build_info;
pub mod data_dir;
pub mod identity;
pub mod names;
pub mod program;
pub mod redact;
pub mod settings;
pub mod time;
pub mod url;

pub use accounts::{
    AccountError, AccountProfile, AccountRegistryState, AccountStore, hash_external_account_key,
};
pub use backoff::{Backoff, BackoffPolicy};
pub use build_info::{BuildInfo, BuildKind, TreeState};
pub use data_dir::{
    BOOTSTRAP_CONFIG_FILE, BootstrapConfig, DataDirError, DataDirInfo, DataDirSource, DataDirSpec,
    create_private_dir, default_config_root, default_config_root_from_env, prune_by_age_and_size,
    prune_old_entries, relocate_data_dir, rename_with_retry, resolve_data_dir,
    resolve_data_dir_with_env, write_bytes_atomic, write_private_bytes_atomic,
};
pub use identity::{
    AccountId, AppIdentity, ExecutionTarget, IdentityError, PluginId, SourceIdentity, SourceKind,
    is_slug, random_id,
};
pub use names::is_portable_name;
pub use program::windows_program;
pub use redact::{HOME_PLACEHOLDER, PrivacyViolation, REDACTED_PLACEHOLDER, RedactionPolicy};
pub use settings::{
    GlobalSettingsView, SettingDescriptor, SettingError, SettingKind, SettingOption, SettingScope,
    SettingTier, SettingValue, SettingsRegistry, SettingsSnapshot, SettingsStore, SettingsValues,
};
pub use url::is_secure_url;
