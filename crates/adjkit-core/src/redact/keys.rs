//! Decides whether a field name announces a secret.
//!
//! Names are compared word by word, so `accessToken`, `access-token`, and `ACCESS_TOKEN` are
//! the same name, while `authoritative` is not mistaken for `auth`.

/// Compiled name rules of one policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct KeyRules {
    rules: Vec<Rule>,
    allowed: Vec<Words>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    pattern: Words,
    whole_words: bool,
}

impl KeyRules {
    /// Matches names with a word that contains `part`, such as `token` in `authtoken2`.
    pub(super) fn deny_part(&mut self, part: &str) {
        self.deny(part, false);
    }

    /// Matches names that contain `word` as a whole word or a run of whole words.
    pub(super) fn deny_word(&mut self, word: &str) {
        self.deny(word, true);
    }

    /// Exempts one exact name from every rule.
    pub(super) fn allow(&mut self, name: &str) {
        self.allowed.push(Words::split(name));
    }

    pub(super) fn matches(&self, name: &str) -> bool {
        let name = Words::split(name);
        self.rules.iter().any(|rule| rule.matches(&name)) && !self.allowed.contains(&name)
    }

    fn deny(&mut self, pattern: &str, whole_words: bool) {
        let pattern = Words::split(pattern);
        if pattern.count() > 0 {
            self.rules.push(Rule {
                pattern,
                whole_words,
            });
        }
    }
}

impl Rule {
    fn matches(&self, name: &Words) -> bool {
        let wanted = self.pattern.text.as_str();
        let run = self.pattern.count();
        (0..name.count()).any(|first| {
            let candidate = name.run(first, run);
            if self.whole_words {
                candidate == wanted || candidate.strip_suffix('s') == Some(wanted)
            } else {
                candidate.contains(wanted)
            }
        })
    }
}

/// A name in lowercase without separators, plus where each of its words starts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Words {
    text: String,
    starts: Vec<usize>,
}

impl Words {
    fn split(name: &str) -> Self {
        let mut words = Self {
            text: String::with_capacity(name.len()),
            starts: Vec::new(),
        };
        let mut previous = ' ';
        let mut chars = name.chars().peekable();
        while let Some(current) = chars.next() {
            if current.is_alphanumeric() {
                let next_is_lower = chars.peek().is_some_and(|next| next.is_lowercase());
                if starts_word(previous, current, next_is_lower) {
                    words.starts.push(words.text.len());
                }
                words.text.extend(current.to_lowercase());
            }
            previous = current;
        }
        words
    }

    fn count(&self) -> usize {
        self.starts.len()
    }

    /// Returns up to `len` words starting at word `first`, joined without separators.
    fn run(&self, first: usize, len: usize) -> &str {
        let end = self
            .starts
            .get(first + len)
            .copied()
            .unwrap_or(self.text.len());
        &self.text[self.starts[first]..end]
    }
}

/// Finds the word breaks in `access_token`, `accessToken`, `JWTToken`, and `token2`.
fn starts_word(previous: char, current: char, next_is_lower: bool) -> bool {
    !previous.is_alphanumeric()
        || previous.is_numeric() != current.is_numeric()
        || (current.is_uppercase() && (!previous.is_uppercase() || next_is_lower))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> KeyRules {
        let mut rules = KeyRules::default();
        rules.deny_part("token");
        rules.deny_part("api_key");
        rules.deny_word("auth");
        rules.deny_word("session_id");
        rules
    }

    #[test]
    fn spelling_of_a_name_does_not_matter() {
        let rules = rules();
        for name in [
            "token",
            "accessToken",
            "ACCESS-TOKEN",
            "authtoken",
            "tokens",
            "token2",
            "JWTToken",
            "apiKey",
            "x-api-key",
            "APIKEY",
            "my_apikey_v2",
            "auth",
            "user.auth",
            "auth2",
            "HTTPAuth",
            "sessionId",
            "session_ids",
            "user[session_id]",
        ] {
            assert!(rules.matches(name), "{name} should be sensitive");
        }
    }

    #[test]
    fn similar_words_are_not_sensitive() {
        let rules = rules();
        for name in [
            "",
            "--",
            "author",
            "cache_is_authoritative",
            "authored_at",
            "session_idle_secs",
            "session",
            "id_session",
            "to_kenya",
            "keyboard_api",
        ] {
            assert!(!rules.matches(name), "{name} should not be sensitive");
        }
    }

    #[test]
    fn exact_names_can_be_exempted() {
        let mut rules = rules();
        rules.allow("token_count");
        assert!(!rules.matches("tokenCount"));
        assert!(rules.matches("token_count_secret_token"));
        assert!(rules.matches("token"));
    }
}
