//! Removes private data from text and JSON, and checks that none is left.
//!
//! One [`RedactionPolicy`] serves both sides. The `redact_*` methods clean data before it is
//! written, and the scans reject anything that cleaning would still change:
//!
//! | Data | Clean with | Check with |
//! |---|---|---|
//! | JSON document | [`RedactionPolicy::redact_json_value`] | [`RedactionPolicy::scan_for_violations`] |
//! | Log, plain or JSON lines | [`RedactionPolicy::redact_log`] | [`RedactionPolicy::scan_log_for_violations`] |
//! | Other text | [`RedactionPolicy::redact_text`] | [`RedactionPolicy::scan_for_violations`] |
//!
//! The standard policy knows about credentials and home folders. Add names and values that are
//! private in your application with the `with_*` methods.
//!
//! Most private values are found by the name next to them. No policy can recognize a password
//! that stands somewhere on its own, so do not write one in the first place.

mod json;
mod keys;
mod named;
mod paths;
mod rules;
mod text;

use std::borrow::Cow;
use std::cmp::Reverse;
use std::fmt;
use std::path::Path;

use serde::de::IgnoredAny;
use serde_json::{Map, Value};

use keys::KeyRules;
use paths::HomeDir;
use text::percent_decoded;

/// Placeholder used when redacting sensitive values.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";
/// Placeholder replacing user home directory prefixes.
pub const HOME_PLACEHOLDER: &str = "<HOME>";

const DEFAULT_DENY_SUBSTRINGS: [&str; 4] = ["Authorization", "Bearer ", "Set-Cookie", "Cookie:"];

const MAX_PASSES: usize = 16;

/// Unmistakable wherever they appear in a word, as in `authtoken`.
const DEFAULT_DENY_KEY_PARTS: [&str; 21] = [
    "token",
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "secret",
    "cookie",
    "credential",
    "signature",
    "api_key",
    "access_key",
    "private_key",
    "signing_key",
    "encryption_key",
    "master_key",
    "session_key",
    "authorization",
    "sessid",
    "jsessionid",
    "csrf",
    "xsrf",
];

/// Only meaningful as whole words: `auth` is private, `author` is not.
const DEFAULT_DENY_KEY_WORDS: [&str; 10] = [
    "auth",
    "oauth",
    "jwt",
    "sid",
    "session_id",
    "pass",
    "pwd",
    "otp",
    "totp",
    "sig",
];

/// A privacy scan failure tied to a diagnostics entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("privacy violation in `{entry}`: {reason}")]
pub struct PrivacyViolation {
    /// Name of the entry containing the violation.
    pub entry: String,
    /// Human-readable violation reason. Never contains the private value.
    pub reason: String,
}

/// Decides what counts as private in text and JSON.
///
/// Field names are compared word by word, so `accessToken`, `access-token`, and `ACCESS_TOKEN`
/// are all the same name.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactionPolicy {
    deny_substrings: Vec<String>,
    keys: KeyRules,
    /// Longest first, so that one secret inside another cannot leave a rest behind.
    secret_literals: Vec<String>,
    home_dirs: Vec<HomeDir>,
    redact_home_paths: bool,
    strict_json_keys: bool,
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl fmt::Debug for RedactionPolicy {
    /// Shows how many secrets are configured, never the secrets themselves.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RedactionPolicy")
            .field("deny_substrings", &self.deny_substrings)
            .field("secret_literals", &self.secret_literals.len())
            .field("home_dirs", &self.home_dirs.len())
            .field("redact_home_paths", &self.redact_home_paths)
            .field("strict_json_keys", &self.strict_json_keys)
            .finish_non_exhaustive()
    }
}

impl RedactionPolicy {
    /// Creates the default policy: credentials, and folders that contain a user name.
    #[must_use]
    pub fn standard() -> Self {
        let mut keys = KeyRules::default();
        for part in DEFAULT_DENY_KEY_PARTS {
            keys.deny_part(part);
        }
        for word in DEFAULT_DENY_KEY_WORDS {
            keys.deny_word(word);
        }
        Self {
            deny_substrings: DEFAULT_DENY_SUBSTRINGS.map(str::to_owned).to_vec(),
            keys,
            secret_literals: Vec::new(),
            home_dirs: Vec::new(),
            redact_home_paths: true,
            strict_json_keys: true,
        }
    }

    /// Creates the default policy and adds the home folder of whoever runs this process.
    ///
    /// Use this in applications. It also hides home folders in unusual places, which
    /// [`Self::standard`] cannot recognize.
    #[must_use]
    pub fn for_current_user() -> Self {
        let policy = Self::standard();
        match std::env::home_dir() {
            Some(home) => policy.with_home_dir(&home),
            None => policy,
        }
    }

    /// Adds text that is never allowed, ignoring case.
    #[must_use]
    pub fn with_deny_substring(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.deny_substrings.contains(&value) {
            self.deny_substrings.push(value);
        }
        self
    }

    /// Treats field names as private when one of their words contains `part`.
    ///
    /// `with_deny_key_part("voucher")` covers `voucher`, `giftVoucher`, and `voucherid`.
    #[must_use]
    pub fn with_deny_key_part(mut self, part: &str) -> Self {
        self.keys.deny_part(part);
        self
    }

    /// Treats field names as private when they contain `word` as a whole word.
    ///
    /// `with_deny_key_word("pin")` covers `pin` and `userPin`, but not `pinned`.
    #[must_use]
    pub fn with_deny_key_word(mut self, word: &str) -> Self {
        self.keys.deny_word(word);
        self
    }

    /// Exempts one field name, for example a `token_count` that only holds a number.
    ///
    /// The value is still checked like any other text.
    #[must_use]
    pub fn with_allowed_key(mut self, name: &str) -> Self {
        self.keys.allow(name);
        self
    }

    /// Adds an exact secret value; empty values are ignored.
    #[must_use]
    pub fn with_extra_secret_literal(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.secret_literals.contains(&value) {
            self.secret_literals.push(value);
            self.secret_literals
                .sort_by_key(|literal| Reverse(literal.len()));
        }
        self
    }

    /// Hides `home` in every spelling: `/` or `\`, escaped or not, and any case on Windows.
    ///
    /// Paths that do not name a folder, such as `/`, are ignored.
    #[must_use]
    pub fn with_home_dir(mut self, home: &Path) -> Self {
        self.home_dirs.extend(HomeDir::new(home));
        self
    }

    /// Enables or disables home directory path redaction.
    #[must_use]
    pub const fn with_redact_home_paths(mut self, enabled: bool) -> Self {
        self.redact_home_paths = enabled;
        self
    }

    /// Chooses whether JSON documents may contain a private field name at all.
    ///
    /// When strict, which is the default, [`Self::redact_json_value`] drops such fields and
    /// scans reject them. Otherwise the field stays and only its value is replaced.
    #[must_use]
    pub const fn with_strict_json_keys(mut self, enabled: bool) -> Self {
        self.strict_json_keys = enabled;
        self
    }

    /// Returns whether the value of a field with this name is private.
    #[must_use]
    pub fn is_sensitive_key(&self, name: &str) -> bool {
        self.keys.matches(name)
    }

    /// Redacts free-form text. For logs use [`Self::redact_log`], which understands JSON lines.
    #[must_use]
    pub fn redact_text(&self, input: &str) -> String {
        let mut text = input.to_owned();
        // Removing one thing can uncover another, so repeat until nothing changes. Every change
        // leaves less text, which takes two or three passes in practice. The limit only makes
        // sure that logging can never hang.
        for _ in 0..MAX_PASSES {
            let mut changed = false;
            for rule in TextRule::ALL {
                if let Cow::Owned(redacted) = rule.apply(self, &text) {
                    text = redacted;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        text
    }

    /// Redacts one JSON value given as text and keeps the order of its fields.
    ///
    /// Private fields stay with a placeholder value, even when the policy is strict. Integers that
    /// need more than 64 bits are rounded. Returns `None` when `input` is not valid JSON.
    #[must_use]
    pub fn redact_json_text(&self, input: &str) -> Option<String> {
        json::redact(self, input)
    }

    /// Redacts log text, whether its lines are JSON objects or plain text.
    #[must_use]
    pub fn redact_log(&self, log: &str) -> String {
        let mut output = String::with_capacity(log.len());
        for (part, is_object) in log_parts(log) {
            // The last line break stays, or the next line would be glued to this one.
            let content = part.trim_end_matches(['\n', '\r']);
            let object = is_object.then(|| self.redact_json_text(content)).flatten();
            output.push_str(&object.unwrap_or_else(|| self.redact_text(content)));
            output.push_str(&part[content.len()..]);
        }
        output
    }

    /// Redacts a JSON value in place, including nested values and field names.
    ///
    /// The result always passes [`Self::scan_for_violations`], so a strict policy drops private
    /// fields; see [`Self::with_strict_json_keys`].
    pub fn redact_json_value(&self, value: &mut Value) {
        self.hide_labeled(value);
        match value {
            Value::Object(fields) => {
                for (name, mut field) in std::mem::take(fields) {
                    let (name, is_secret) = self.redact_name(&name);
                    if is_secret && self.strict_json_keys {
                        continue;
                    }
                    if is_secret {
                        hide(&mut field);
                    } else {
                        self.redact_json_value(&mut field);
                    }
                    fields.insert(name, field);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            Value::String(text) => *text = self.redact_text(text),
            Value::Number(number) => {
                if self.contains_secret_literal(&number.to_string()) {
                    *value = Value::from(REDACTED_PLACEHOLDER);
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
        // Again, because cutting a secret out of a label can change what the label says.
        self.hide_labeled(value);
    }

    /// Checks that an entry contains nothing private.
    ///
    /// Entries can be a JSON document, JSON lines, or any other text. Field names are only
    /// strictly rejected in a JSON document; a log line may keep a field whose value was
    /// already replaced.
    ///
    /// # Errors
    ///
    /// Returns a [`PrivacyViolation`] for the first private value found.
    pub fn scan_for_violations(&self, entry: &str, bytes: &[u8]) -> Result<(), PrivacyViolation> {
        let text = String::from_utf8_lossy(bytes);
        let reason = match serde_json::from_str::<Value>(&text) {
            Ok(document) => self.find_in_json(&document, self.strict_json_keys),
            Err(_) => self.find_in_log(&text),
        };
        report(entry, reason)
    }

    /// Checks log text like [`Self::scan_for_violations`], but never as one JSON document.
    ///
    /// Use it for logs, where a file with a single line would otherwise be held to the stricter
    /// rules for documents.
    ///
    /// # Errors
    ///
    /// Returns a [`PrivacyViolation`] for the first private value found.
    pub fn scan_log_for_violations(
        &self,
        entry: &str,
        bytes: &[u8],
    ) -> Result<(), PrivacyViolation> {
        report(entry, self.find_in_log(&String::from_utf8_lossy(bytes)))
    }

    /// Redacts a field name and says whether the field's value is private.
    ///
    /// Checks the name before and after, because cutting a secret out of a name can leave a
    /// sensitive word standing on its own.
    fn redact_name(&self, name: &str) -> (String, bool) {
        let visible = self.redact_text(name);
        let is_secret = self.is_sensitive_key(name) || self.is_sensitive_key(&visible);
        (visible, is_secret)
    }

    fn contains_secret_literal(&self, text: &str) -> bool {
        self.secret_literals
            .iter()
            .any(|literal| text.contains(literal.as_str()))
    }

    /// Returns whether a text says how the value next to it is called, as in
    /// `["x-api-key", "abc"]`.
    fn is_secret_label(&self, text: &str) -> bool {
        named::is_name(text) && self.is_sensitive_key(text)
    }

    /// Returns whether the object is like `{"name": "x-api-key", "value": "abc"}`.
    fn has_secret_label(&self, fields: &Map<String, Value>) -> bool {
        fields.iter().any(|(name, field)| {
            named::is_label(name)
                && field
                    .as_str()
                    .is_some_and(|text| self.is_secret_label(text))
        })
    }

    /// Hides the values that a label next to them marks as private.
    fn hide_labeled(&self, value: &mut Value) {
        match value {
            Value::Object(fields) if self.has_secret_label(fields) => fields
                .iter_mut()
                .filter(|(name, _)| named::is_labeled(name))
                .for_each(|(_, field)| hide(field)),
            Value::Array(items) => {
                for index in self.secret_items(items) {
                    hide(&mut items[index]);
                }
            }
            _ => {}
        }
    }

    /// Returns which items are private because of the item before them, as in
    /// `["x-api-key", "abc"]` and `["--token", "abc", "--port", "1"]`.
    fn secret_items(&self, items: &[Value]) -> Vec<usize> {
        let follows_label = |pair: &[Value]| {
            let [Value::String(label), item] = pair else {
                return false;
            };
            let belongs_to_label = if named::is_flag(label) {
                !item.as_str().is_some_and(named::is_flag)
            } else {
                items.len() == 2
            };
            belongs_to_label && self.is_secret_label(label)
        };
        let pairs = items.windows(2).enumerate();
        pairs
            .filter(|(_, pair)| follows_label(pair))
            .map(|(index, _)| index + 1)
            .collect()
    }

    fn find_in_log(&self, log: &str) -> Option<String> {
        log_parts(log).find_map(|(part, is_object)| {
            let object = is_object.then(|| serde_json::from_str(part).ok()).flatten();
            match object {
                Some(object) => self.find_in_json(&object, false),
                None => self.find_in_text(part),
            }
        })
    }

    fn find_in_json(&self, value: &Value, strict: bool) -> Option<String> {
        match value {
            Value::Object(fields) => {
                let has_label = self.has_secret_label(fields);
                fields.iter().find_map(|(name, field)| {
                    if self.is_sensitive_key(name) && (strict || !is_harmless_json(field)) {
                        let name = self.redact_text(name);
                        return Some(format!("contains sensitive JSON key `{name}`"));
                    }
                    if has_label && named::is_labeled(name) && !is_harmless_json(field) {
                        return Some(TextRule::NamedValues.reason().to_owned());
                    }
                    self.find_in_text(name)
                        .or_else(|| self.find_in_json(field, strict))
                })
            }
            Value::Array(items) => {
                let mut secret_items = self.secret_items(items).into_iter();
                if secret_items.any(|index| !is_harmless_json(&items[index])) {
                    return Some(TextRule::Pairs.reason().to_owned());
                }
                items
                    .iter()
                    .find_map(|item| self.find_in_json(item, strict))
            }
            Value::String(text) => self.find_in_text(text),
            Value::Number(number) => self.find_in_text(&number.to_string()),
            Value::Null | Value::Bool(_) => None,
        }
    }

    fn find_in_text(&self, text: &str) -> Option<String> {
        TextRule::ALL
            .into_iter()
            .find(|rule| rule.changes(self, text))
            .map(|rule| rule.reason().to_owned())
    }
}

/// The rules for free-form text, in the order they run.
#[derive(Clone, Copy)]
enum TextRule {
    SecretLiterals,
    PrivateKeys,
    UrlCredentials,
    PrivateHeaders,
    BearerTokens,
    NamedValues,
    Pairs,
    Flags,
    Elements,
    FormFields,
    HomePaths,
    EncodedText,
    DeniedText,
}

impl TextRule {
    const ALL: [Self; 13] = [
        Self::SecretLiterals,
        Self::PrivateKeys,
        Self::UrlCredentials,
        Self::PrivateHeaders,
        Self::BearerTokens,
        Self::NamedValues,
        Self::Pairs,
        Self::Flags,
        Self::Elements,
        Self::FormFields,
        Self::HomePaths,
        // After the others, because it removes more than they do.
        Self::EncodedText,
        // Last, because the rules above need words like `Authorization` to find what follows.
        Self::DeniedText,
    ];

    fn apply<'a>(self, policy: &RedactionPolicy, text: &'a str) -> Cow<'a, str> {
        let is_sensitive = |name: &str| {
            policy.is_sensitive_key(name)
                || percent_decoded(name).is_some_and(|name| policy.is_sensitive_key(&name))
        };
        match self {
            Self::SecretLiterals if policy.contains_secret_literal(text) => {
                rules::exact_text(text, &policy.secret_literals, false)
            }
            Self::PrivateKeys => rules::private_keys(text),
            Self::UrlCredentials => rules::url_credentials(text),
            Self::PrivateHeaders => rules::private_headers(text),
            Self::BearerTokens => rules::bearer_tokens(text),
            Self::NamedValues => named::named_values(text, is_sensitive),
            Self::Pairs => named::pairs(text, is_sensitive),
            Self::Flags => named::flags(text, is_sensitive),
            Self::Elements => named::elements(text, is_sensitive),
            Self::FormFields => named::form_fields(text, is_sensitive),
            Self::HomePaths if policy.redact_home_paths => {
                paths::home_paths(text, &policy.home_dirs)
            }
            Self::EncodedText => rules::encoded_text(text, |meaning| {
                let mut rules = Self::ALL.into_iter();
                rules
                    .any(|rule| !matches!(rule, Self::EncodedText) && rule.changes(policy, meaning))
            }),
            Self::DeniedText => rules::exact_text(text, &policy.deny_substrings, true),
            // There is nothing to look for.
            Self::SecretLiterals | Self::HomePaths => text.into(),
        }
    }

    fn changes(self, policy: &RedactionPolicy, text: &str) -> bool {
        matches!(self.apply(policy, text), Cow::Owned(_))
    }

    const fn reason(self) -> &'static str {
        match self {
            Self::SecretLiterals => "contains a configured secret",
            Self::PrivateKeys => "contains a private key",
            Self::UrlCredentials => "contains a URL with a user name or password",
            Self::PrivateHeaders => "contains an authorization or cookie header",
            Self::BearerTokens => "contains a bearer token",
            Self::NamedValues | Self::Pairs | Self::Flags | Self::Elements | Self::FormFields => {
                "contains a value whose name marks it as sensitive"
            }
            Self::HomePaths => "contains a home folder path",
            Self::EncodedText => "contains something private in percent-encoded text",
            Self::DeniedText => "contains denied text",
        }
    }
}

fn report(entry: &str, reason: Option<String>) -> Result<(), PrivacyViolation> {
    match reason {
        None => Ok(()),
        Some(reason) => Err(PrivacyViolation {
            entry: entry.to_owned(),
            reason,
        }),
    }
}

/// Splits a log into lines that are JSON objects, marked with `true`, and the text between them.
///
/// Neighboring lines of plain text stay together, because a key block spans several.
fn log_parts(log: &str) -> impl Iterator<Item = (&str, bool)> {
    let mut rest = log;
    std::iter::from_fn(move || {
        let mut lines = rest.split_inclusive('\n');
        let first = lines.next()?;
        let is_object = is_json_object(first);
        let mut len = first.len();
        if !is_object {
            let others = lines.take_while(|line| !is_json_object(line));
            len += others.map(str::len).sum::<usize>();
        }
        let (part, after) = rest.split_at(len);
        rest = after;
        Some((part, is_object))
    })
}

fn is_json_object(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('{') && line.ends_with('}') && serde_json::from_str::<IgnoredAny>(line).is_ok()
}

fn hide(value: &mut Value) {
    if !is_harmless_json(value) {
        *value = Value::from(REDACTED_PLACEHOLDER);
    }
}

fn is_harmless_json(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) => true,
        Value::String(text) => rules::is_harmless(text),
        Value::Number(_) | Value::Array(_) | Value::Object(_) => false,
    }
}

#[cfg(test)]
mod tests;
