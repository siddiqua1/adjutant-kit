//! Privacy redaction and violation scanning primitives.

use std::cmp::Reverse;

use serde_json::Value;

/// Placeholder used when redacting sensitive values.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";
/// Placeholder replacing user home directory prefixes.
pub const HOME_PLACEHOLDER: &str = "<HOME>";

const DEFAULT_DENY_SUBSTRINGS: [&str; 4] = ["Authorization", "Bearer ", "Set-Cookie", "Cookie:"];

const DEFAULT_DENY_KEY_PARTS: [&str; 9] = [
    "token",
    "password",
    "secret",
    "cookie",
    "api_key",
    "apikey",
    "auth",
    "session_id",
    "private_key",
];

const SENSITIVE_QUERY_KEYS: [&str; 8] = [
    "access_token",
    "session_id",
    "password",
    "api_key",
    "apikey",
    "secret",
    "token",
    "auth",
];

const HEADER_PREFIXES: [&str; 3] = ["Authorization:", "Set-Cookie:", "Cookie:"];

/// A privacy scan failure tied to a diagnostics entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("privacy violation in `{entry}`: {reason}")]
pub struct PrivacyViolation {
    /// Name of the entry containing the violation.
    pub entry: String,
    /// Human-readable violation reason.
    pub reason: String,
}

/// Policy controlling text and JSON redaction and scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionPolicy {
    deny_substrings: Vec<String>,
    deny_key_parts: Vec<String>,
    extra_secret_literals: Vec<String>,
    redact_home_paths: bool,
    strict_json_keys: bool,
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl RedactionPolicy {
    /// Creates the default policy with standard deny lists enabled.
    #[must_use]
    pub fn standard() -> Self {
        Self {
            deny_substrings: DEFAULT_DENY_SUBSTRINGS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            deny_key_parts: DEFAULT_DENY_KEY_PARTS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            extra_secret_literals: Vec::new(),
            redact_home_paths: true,
            strict_json_keys: true,
        }
    }

    /// Returns the case-insensitive substrings that are always denied.
    #[must_use]
    pub fn deny_substrings(&self) -> &[String] {
        &self.deny_substrings
    }

    /// Returns the case-insensitive JSON key fragments that mark secrets.
    #[must_use]
    pub fn deny_key_parts(&self) -> &[String] {
        &self.deny_key_parts
    }

    /// Returns the exact literals that are always treated as secrets.
    #[must_use]
    pub fn extra_secret_literals(&self) -> &[String] {
        &self.extra_secret_literals
    }

    /// Returns whether home directory prefixes are redacted.
    #[must_use]
    pub const fn redacts_home_paths(&self) -> bool {
        self.redact_home_paths
    }

    /// Returns whether JSON scans reject sensitive keys outright.
    #[must_use]
    pub const fn is_strict_json_keys(&self) -> bool {
        self.strict_json_keys
    }

    /// Adds a case-insensitive denied substring.
    #[must_use]
    pub fn with_deny_substring(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.deny_substrings.contains(&value) {
            self.deny_substrings.push(value);
        }
        self
    }

    /// Adds a case-insensitive denied JSON key fragment.
    #[must_use]
    pub fn with_deny_key_part(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.deny_key_parts.contains(&value) {
            self.deny_key_parts.push(value);
        }
        self
    }

    /// Adds an exact secret literal; empty values are ignored.
    #[must_use]
    pub fn with_extra_secret_literal(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.is_empty() && !self.extra_secret_literals.contains(&value) {
            self.extra_secret_literals.push(value);
        }
        self
    }

    /// Enables or disables home directory path redaction.
    #[must_use]
    pub const fn with_redact_home_paths(mut self, enabled: bool) -> Self {
        self.redact_home_paths = enabled;
        self
    }

    /// Enables or disables strict JSON key scanning.
    #[must_use]
    pub const fn with_strict_json_keys(mut self, enabled: bool) -> Self {
        self.strict_json_keys = enabled;
        self
    }

    /// Redacts sensitive material from free-form text.
    #[must_use]
    pub fn redact_text(&self, input: &str) -> String {
        let mut text = self.redact_extra_literals(input);
        text = redact_bearer_tokens(&text);
        text = redact_headers(&text);
        text = redact_query_params(&text);
        if self.redact_home_paths {
            text = redact_home_dirs(&text);
        }
        self.redact_deny_substrings(&text)
    }

    /// Recursively redacts sensitive keys and string values in JSON.
    pub fn redact_json_value(&self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, entry) in map {
                    if self.key_is_sensitive(key) {
                        *entry = Value::String(REDACTED_PLACEHOLDER.to_owned());
                    } else {
                        self.redact_json_value(entry);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            Value::String(text) => {
                let redacted = self.redact_text(text);
                *text = redacted;
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Scans entry bytes for denied substrings, literals, or sensitive JSON keys.
    ///
    /// # Errors
    ///
    /// Returns a [`PrivacyViolation`] when the entry contains a denied
    /// substring, literal, or disallowed sensitive JSON key.
    pub fn scan_for_violations(&self, entry: &str, bytes: &[u8]) -> Result<(), PrivacyViolation> {
        let text = String::from_utf8_lossy(bytes);
        for substring in &self.deny_substrings {
            if !substring.is_empty() && contains_ascii_case_insensitive(&text, substring) {
                return Err(PrivacyViolation {
                    entry: entry.to_owned(),
                    reason: format!("contains denied substring `{substring}`"),
                });
            }
        }
        for literal in &self.extra_secret_literals {
            if !literal.is_empty() && text.contains(literal.as_str()) {
                return Err(PrivacyViolation {
                    entry: entry.to_owned(),
                    reason: "contains configured secret literal".to_owned(),
                });
            }
        }
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            self.scan_json_value(entry, &value)?;
        }
        Ok(())
    }

    fn key_is_sensitive(&self, key: &str) -> bool {
        self.deny_key_parts
            .iter()
            .any(|part| !part.is_empty() && contains_ascii_case_insensitive(key, part))
    }

    fn redact_extra_literals(&self, input: &str) -> String {
        let mut literals = self
            .extra_secret_literals
            .iter()
            .map(String::as_str)
            .filter(|literal| !literal.is_empty())
            .collect::<Vec<_>>();
        literals.sort_by_key(|literal| Reverse(literal.len()));
        let mut text = input.to_owned();
        for literal in literals {
            if text.contains(literal) {
                text = text.replace(literal, REDACTED_PLACEHOLDER);
            }
        }
        text
    }

    fn redact_deny_substrings(&self, input: &str) -> String {
        let mut patterns = self
            .deny_substrings
            .iter()
            .map(String::as_str)
            .filter(|pattern| !pattern.is_empty())
            .collect::<Vec<_>>();
        patterns.sort_by_key(|pattern| Reverse(pattern.len()));
        let mut text = input.to_owned();
        for pattern in patterns {
            text = replace_ascii_case_insensitive_all(&text, pattern, REDACTED_PLACEHOLDER);
        }
        text
    }

    fn scan_json_value(&self, entry: &str, value: &Value) -> Result<(), PrivacyViolation> {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if self.key_is_sensitive(key) {
                        let is_redacted = child.is_null()
                            || matches!(
                                child,
                                Value::String(text) if text == REDACTED_PLACEHOLDER
                            );
                        if self.strict_json_keys || !is_redacted {
                            return Err(PrivacyViolation {
                                entry: entry.to_owned(),
                                reason: "contains sensitive JSON key".to_owned(),
                            });
                        }
                    }
                    self.scan_json_value(entry, child)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.scan_json_value(entry, item)?;
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
        Ok(())
    }
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() || !haystack.is_char_boundary(from) {
        return None;
    }
    let end = haystack.len().checked_sub(needle.len())?;
    if from > end {
        return None;
    }
    haystack[from..].char_indices().find_map(|(offset, _)| {
        let pos = from + offset;
        if pos > end {
            return None;
        }
        haystack
            .get(pos..pos + needle.len())
            .filter(|candidate| candidate.eq_ignore_ascii_case(needle))
            .map(|_| pos)
    })
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    find_ascii_case_insensitive(haystack, needle, 0).is_some()
}

fn replace_ascii_case_insensitive_all(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let mut output = String::with_capacity(haystack.len());
    let mut cursor = 0;
    while let Some(pos) = find_ascii_case_insensitive(haystack, needle, cursor) {
        output.push_str(&haystack[cursor..pos]);
        output.push_str(replacement);
        cursor = pos + needle.len();
    }
    output.push_str(&haystack[cursor..]);
    output
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut search = 0;
    while let Some(start) = find_ascii_case_insensitive(input, "Bearer", search) {
        let after_bearer = start + "Bearer".len();
        let rest = &input[after_bearer..];
        let ws_len = rest
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .map(char::len_utf8)
            .sum::<usize>();
        if ws_len == 0 {
            search = after_bearer;
            continue;
        }
        let token_start = after_bearer + ws_len;
        let token_rest = &input[token_start..];
        let token_len = token_rest
            .find(char::is_whitespace)
            .unwrap_or(token_rest.len());
        if token_len == 0 {
            search = after_bearer;
            continue;
        }
        output.push_str(&input[cursor..start]);
        output.push_str("[REDACTED_BEARER]");
        cursor = token_start + token_len;
        search = cursor;
    }
    output.push_str(&input[cursor..]);
    output
}

fn redact_headers(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    loop {
        let next = HEADER_PREFIXES
            .iter()
            .filter_map(|prefix| find_ascii_case_insensitive(input, prefix, cursor))
            .min();
        let Some(start) = next else {
            break;
        };
        output.push_str(&input[cursor..start]);
        output.push_str("[REDACTED_HEADER]");
        let rest = &input[start..];
        let line_len = rest.find(['\r', '\n']).unwrap_or(rest.len());
        cursor = start + line_len;
    }
    output.push_str(&input[cursor..]);
    output
}

fn redact_query_params(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut search = 0;
    while let Some((_, value_start)) = find_sensitive_param(input, search) {
        let quote = input[value_start..]
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''));
        let mut replacement_start = value_start;
        let value_end = if let Some(quote_char) = quote {
            replacement_start += quote_char.len_utf8();
            let rest = &input[replacement_start..];
            let closing = rest.find(quote_char).unwrap_or(rest.len());
            replacement_start + closing
        } else {
            input[replacement_start..]
                .char_indices()
                .find(|(_, c)| is_query_value_terminator(*c))
                .map_or(input.len(), |(index, _)| replacement_start + index)
        };
        output.push_str(&input[cursor..replacement_start]);
        output.push_str(REDACTED_PLACEHOLDER);
        cursor = value_end;
        search = value_end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn find_sensitive_param(input: &str, from: usize) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for key in SENSITIVE_QUERY_KEYS {
        let mut search = from;
        while let Some(pos) = find_ascii_case_insensitive(input, key, search) {
            let key_end = pos + key.len();
            let boundary_ok = input
                .get(..pos)
                .and_then(|prefix| prefix.chars().next_back())
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
            if boundary_ok && input[key_end..].starts_with('=') {
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, key_end + 1));
                }
                break;
            }
            search = key_end;
        }
    }
    best
}

fn is_query_value_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '&' | '"' | '\'')
}

fn redact_home_dirs(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some((start, user_end)) = find_home_path(input, cursor) {
        output.push_str(&input[cursor..start]);
        output.push_str(HOME_PLACEHOLDER);
        cursor = user_end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn find_home_path(input: &str, from: usize) -> Option<(usize, usize)> {
    let tail = input.get(from..)?;
    for (offset, _) in tail.char_indices() {
        let pos = from + offset;
        if !is_path_boundary(input, pos) {
            continue;
        }
        let rest = &input[pos..];
        for prefix in ["/home/", "/Users/"] {
            if starts_with_ignore_ascii_case(rest, prefix) {
                let after = pos + prefix.len();
                let len = username_len(&input[after..]);
                if len > 0 {
                    return Some((pos, after + len));
                }
            }
        }
        if let Some(end) = windows_home_end(input, pos) {
            return Some((pos, end));
        }
    }
    None
}

fn windows_home_end(input: &str, pos: usize) -> Option<usize> {
    let rest = &input[pos..];
    let drive = rest.chars().next()?;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    let after_drive = pos + drive.len_utf8();
    if input.get(after_drive..)?.chars().next()? != ':' {
        return None;
    }
    let after_colon = after_drive + 1;
    let separator = input.get(after_colon..)?.chars().next()?;
    if separator != '\\' && separator != '/' {
        return None;
    }
    let users_pos = after_colon + separator.len_utf8();
    let prefix = if separator == '\\' {
        "Users\\"
    } else {
        "Users/"
    };
    let candidate = input.get(users_pos..users_pos + prefix.len())?;
    if !candidate.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let after_users = users_pos + prefix.len();
    let len = username_len(&input[after_users..]);
    if len == 0 {
        return None;
    }
    Some(after_users + len)
}

fn is_path_boundary(input: &str, pos: usize) -> bool {
    input[..pos]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
}

fn username_len(rest: &str) -> usize {
    rest.char_indices()
        .find(|(_, c)| is_username_terminator(*c))
        .map_or(rest.len(), |(index, _)| index)
}

fn is_username_terminator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '/' | '\\' | '"' | '\'' | ',' | ';' | ':' | ')' | ']' | '}'
        )
}

#[cfg(test)]
mod tests {
    use super::{HOME_PLACEHOLDER, PrivacyViolation, REDACTED_PLACEHOLDER, RedactionPolicy};

    fn as_strs(values: &[String]) -> Vec<&str> {
        values.iter().map(String::as_str).collect()
    }

    #[test]
    fn standard_policy_matches_default_and_exposes_defaults() {
        let policy = RedactionPolicy::standard();
        assert_eq!(policy, RedactionPolicy::default());
        assert_eq!(
            as_strs(policy.deny_substrings()),
            vec!["Authorization", "Bearer ", "Set-Cookie", "Cookie:"]
        );
        assert_eq!(
            as_strs(policy.deny_key_parts()),
            vec![
                "token",
                "password",
                "secret",
                "cookie",
                "api_key",
                "apikey",
                "auth",
                "session_id",
                "private_key"
            ]
        );
        assert_eq!(as_strs(policy.extra_secret_literals()), Vec::<&str>::new());
        assert!(policy.redacts_home_paths());
        assert!(policy.is_strict_json_keys());
    }

    #[test]
    fn builders_configure_policy_and_ignore_empty_values() {
        let policy = RedactionPolicy::standard()
            .with_deny_substring("CustomSecret")
            .with_deny_substring("")
            .with_deny_key_part("credential")
            .with_extra_secret_literal("sample-jwt-abc")
            .with_extra_secret_literal("")
            .with_redact_home_paths(false)
            .with_strict_json_keys(false);
        assert!(as_strs(policy.deny_substrings()).contains(&"CustomSecret"));
        assert!(as_strs(policy.deny_key_parts()).contains(&"credential"));
        assert_eq!(
            as_strs(policy.extra_secret_literals()),
            vec!["sample-jwt-abc"]
        );
        assert!(!policy.redacts_home_paths());
        assert!(!policy.is_strict_json_keys());
    }

    #[test]
    fn redacts_headers_to_end_of_line() {
        let policy = RedactionPolicy::standard();
        assert_eq!(
            policy.redact_text("Authorization: Bearer secret_token_123\nstatus=ok"),
            "[REDACTED_HEADER]\nstatus=ok"
        );
        assert_eq!(
            policy.redact_text("Proxy: 1\r\nset-cookie: sid=secret_token_123\r\nnext"),
            "Proxy: 1\r\n[REDACTED_HEADER]\r\nnext"
        );
        assert_eq!(
            policy.redact_text("cookie: theme=dark"),
            "[REDACTED_HEADER]"
        );
    }

    #[test]
    fn redacts_bearer_tokens_case_insensitively() {
        let policy = RedactionPolicy::standard();
        assert_eq!(
            policy.redact_text("prefix bearer secret_token_123 suffix"),
            "prefix [REDACTED_BEARER] suffix"
        );
        assert_eq!(
            policy.redact_text("Bearer\tsample-token\tnext"),
            "[REDACTED_BEARER]\tnext"
        );
        assert_eq!(policy.redact_text("Bearer "), "[REDACTED]");
    }

    #[test]
    fn redacts_query_and_form_secret_params() {
        let policy = RedactionPolicy::standard();
        let input = "https://example.test/search?token=secret_token_123&access_token=sample-token&api_key=k1&apikey=k2&secret=k3&password=k4&session_id=k5&auth=k6&page=2";
        let expected = "https://example.test/search?token=[REDACTED]&access_token=[REDACTED]&api_key=[REDACTED]&apikey=[REDACTED]&secret=[REDACTED]&password=[REDACTED]&session_id=[REDACTED]&auth=[REDACTED]&page=2";
        assert_eq!(policy.redact_text(input), expected);
        assert_eq!(
            policy.redact_text("PASSWORD=abc123&user=acct_alpha"),
            "PASSWORD=[REDACTED]&user=acct_alpha"
        );
        assert_eq!(
            policy.redact_text("auth=secret value tail"),
            "auth=[REDACTED] value tail"
        );
        assert_eq!(
            policy.redact_text(r#"token="secret token 123"&next=1"#),
            r#"token="[REDACTED]"&next=1"#
        );
        assert_eq!(
            policy.redact_text("mytoken=plain&user=acct_alpha"),
            "mytoken=plain&user=acct_alpha"
        );
    }

    #[test]
    fn redacts_home_paths_on_unix_macos_and_windows() {
        let policy = RedactionPolicy::standard();
        assert_eq!(
            policy.redact_text("path /home/acct-alpha/app/config.json done"),
            "path <HOME>/app/config.json done"
        );
        assert_eq!(
            policy.redact_text("/Users/acct-alpha/Library/file"),
            "<HOME>/Library/file"
        );
        assert_eq!(
            policy.redact_text(r"C:\Users\acct-alpha\AppData\Local\file"),
            r"<HOME>\AppData\Local\file"
        );
        assert_eq!(
            policy.redact_text("opens C:/Users/acct-alpha/file"),
            "opens <HOME>/file"
        );
        assert_eq!(
            policy.redact_text("/srv/home/acct-alpha/file"),
            "/srv/home/acct-alpha/file"
        );
        let disabled = RedactionPolicy::standard().with_redact_home_paths(false);
        assert_eq!(
            disabled.redact_text("/home/acct-alpha/app"),
            "/home/acct-alpha/app"
        );
    }

    #[test]
    fn redacts_custom_literals_longest_first_and_remaining_deny_substrings() {
        let policy = RedactionPolicy::standard()
            .with_extra_secret_literal("sample-jwt")
            .with_extra_secret_literal("sample-jwt-abc")
            .with_deny_substring("X-Custom-Auth");
        assert_eq!(
            policy.redact_text("token sample-jwt-abc and sample-jwt"),
            "token [REDACTED] and [REDACTED]"
        );
        assert_eq!(
            policy.redact_text("x-custom-auth value"),
            "[REDACTED] value"
        );
        assert_eq!(
            policy.redact_text("authorization without colon"),
            "[REDACTED] without colon"
        );
    }

    #[test]
    fn redacts_json_values_and_sensitive_keys_recursively() {
        let policy = RedactionPolicy::standard().with_strict_json_keys(false);
        let mut value = serde_json::json!({
            "user": "acct_alpha",
            "password": "secret_token_123",
            "nested": {
                "api_key": "key-123",
                "note": "Bearer sample-token"
            },
            "items": [
                {"session_id": "sess_001"},
                "path /home/acct-alpha/file"
            ]
        });
        policy.redact_json_value(&mut value);
        assert_eq!(value["user"], "acct_alpha");
        assert_eq!(value["password"], REDACTED_PLACEHOLDER);
        assert_eq!(value["nested"]["api_key"], REDACTED_PLACEHOLDER);
        assert_eq!(value["nested"]["note"], "[REDACTED_BEARER]");
        assert_eq!(value["items"][0]["session_id"], REDACTED_PLACEHOLDER);
        assert_eq!(value["items"][1], format!("path {HOME_PLACEHOLDER}/file"));
        let bytes = serde_json::to_vec(&value).expect("json serialization succeeds");
        assert!(policy.scan_for_violations("data.json", &bytes).is_ok());
    }

    #[test]
    fn scan_reports_denied_substrings_case_insensitively() {
        let policy = RedactionPolicy::standard();
        let violation = policy
            .scan_for_violations("test.txt", b"x Authorization: secret")
            .expect_err("header must be denied");
        assert_eq!(violation.entry, "test.txt");
        assert!(violation.reason.contains("denied substring"));
        assert!(violation.to_string().contains("test.txt"));
        assert!(policy.scan_for_violations("link", b"bearer value").is_err());
        assert!(policy.scan_for_violations("plain", b"hello world").is_ok());
    }

    #[test]
    fn scan_checks_extra_literals_exactly() {
        let policy = RedactionPolicy::standard().with_extra_secret_literal("sample-jwt-abc");
        assert!(
            policy
                .scan_for_violations("entry", b"prefix sample-jwt-abc suffix")
                .is_err()
        );
        assert!(
            policy
                .scan_for_violations("entry", b"sample-jwt-xyz")
                .is_ok()
        );
    }

    #[test]
    fn scan_handles_json_strict_and_non_strict_key_rules() {
        let strict = RedactionPolicy::standard();
        let relaxed = RedactionPolicy::standard()
            .with_strict_json_keys(false)
            .with_deny_key_part("credential");
        assert!(
            strict
                .scan_for_violations("data.json", br#"{"token":"[REDACTED]"}"#)
                .is_err()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"token":"[REDACTED]"}"#)
                .is_ok()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"token":null}"#)
                .is_ok()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"token":"plain"}"#)
                .is_err()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"credential":"[REDACTED]"}"#)
                .is_ok()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"outer":[{"secret":"plain"}]}"#)
                .is_err()
        );
        assert!(
            relaxed
                .scan_for_violations("data.json", br#"{"ok":"value"}"#)
                .is_ok()
        );
    }

    #[test]
    fn redaction_is_idempotent_and_passes_scans() {
        let policy = RedactionPolicy::standard()
            .with_extra_secret_literal("sample-jwt-abc")
            .with_deny_substring("X-Custom-Auth");
        let samples = [
            "Authorization: Bearer secret_token_123\nnext",
            "GET /?token=secret_token_123&auth=sample-jwt-abc HTTP/1.1",
            "Cookie: theme=dark; token=secret_token_123",
            "Bearer sample-token and /home/acct-alpha/file",
            r"C:\Users\acct-alpha\file and sample-jwt-abc",
            "x-custom-auth marker",
            "plain text without secrets",
        ];
        for sample in samples {
            let once = policy.redact_text(sample);
            let twice = policy.redact_text(&once);
            assert_eq!(once, twice, "not idempotent for {sample:?}");
            assert!(
                policy
                    .scan_for_violations("test.txt", once.as_bytes())
                    .is_ok(),
                "violations remain for {sample:?}: {once}"
            );
        }
    }

    #[test]
    fn privacy_violation_formats_entry_and_reason() {
        let violation = PrivacyViolation {
            entry: "test.txt".to_owned(),
            reason: "example".to_owned(),
        };
        assert_eq!(
            violation.to_string(),
            "privacy violation in `test.txt`: example"
        );
    }
}
