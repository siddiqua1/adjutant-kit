//! Redacts JSON text without reordering it.
//!
//! Parsing into [`serde_json::Value`] sorts object keys, which makes log lines hard to read. This
//! copies the document piece by piece instead.

use std::fmt;
use std::ops::Range;

use serde::Deserializer as _;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Number;

use super::{REDACTED_PLACEHOLDER, RedactionPolicy, named, rules};

/// Returns a redacted copy of `input`, or `None` when it is not one JSON value.
pub(super) fn redact(policy: &RedactionPolicy, input: &str) -> Option<String> {
    let mut output = String::with_capacity(input.len());
    let mut source = serde_json::Deserializer::from_str(input);
    let copier = Copier {
        policy,
        output: &mut output,
        is_secret: false,
    };
    source.deserialize_any(copier).ok()?;
    source.end().ok()?;
    Some(output)
}

/// What a value says about the one next to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Meaning {
    Nothing,
    /// The other one is private if they are a pair, as in `["x-api-key", "abc"]`.
    Label,
    /// The next one is private, as in `["--token", "abc"]`.
    Flag,
}

/// Copies one JSON value to `output`; `is_secret` means that its field name is sensitive.
struct Copier<'a> {
    policy: &'a RedactionPolicy,
    output: &'a mut String,
    is_secret: bool,
}

impl Copier<'_> {
    fn write_text(&mut self, text: &str) -> Result<(), serde_json::Error> {
        self.output.push_str(&serde_json::to_string(text)?);
        Ok(())
    }

    /// Replaces a part of the output, unless it reveals nothing.
    fn hide(&mut self, range: Range<usize>) {
        if !rules::is_harmless(self.output[range.clone()].trim_matches('"')) {
            let placeholder = format!("\"{REDACTED_PLACEHOLDER}\"");
            self.output.replace_range(range, &placeholder);
        }
    }

    fn write_number(self, number: &str) {
        if self.is_secret || self.policy.contains_secret_literal(number) {
            self.write_placeholder();
        } else {
            self.output.push_str(number);
        }
    }

    fn write_placeholder(self) {
        self.output.push('"');
        self.output.push_str(REDACTED_PLACEHOLDER);
        self.output.push('"');
    }
}

impl<'de> DeserializeSeed<'de> for Copier<'_> {
    type Value = Meaning;

    fn deserialize<D: de::Deserializer<'de>>(self, source: D) -> Result<Meaning, D::Error> {
        source.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Copier<'_> {
    type Value = Meaning;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Meaning, E> {
        self.output.push_str("null");
        Ok(Meaning::Nothing)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Meaning, E> {
        self.output.push_str(if value { "true" } else { "false" });
        Ok(Meaning::Nothing)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Meaning, E> {
        self.write_number(&value.to_string());
        Ok(Meaning::Nothing)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Meaning, E> {
        self.write_number(&value.to_string());
        Ok(Meaning::Nothing)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Meaning, E> {
        let number = Number::from_f64(value).ok_or_else(|| E::custom("not a JSON number"))?;
        self.write_number(&number.to_string());
        Ok(Meaning::Nothing)
    }

    fn visit_str<E: de::Error>(mut self, value: &str) -> Result<Meaning, E> {
        if self.is_secret && !rules::is_harmless(value) {
            self.write_placeholder();
            return Ok(Meaning::Nothing);
        }
        let text = self.policy.redact_text(value);
        self.write_text(&text).map_err(E::custom)?;
        // Before and after, because cutting something out can change what a label says.
        let mut labels = [value, &text]
            .into_iter()
            .filter(|text| self.policy.is_secret_label(text));
        Ok(match labels.next() {
            None => Meaning::Nothing,
            Some(label) if named::is_flag(label) => Meaning::Flag,
            Some(_) => Meaning::Label,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut items: A) -> Result<Meaning, A::Error> {
        if self.is_secret {
            while items.next_element::<IgnoredAny>()?.is_some() {}
            self.write_placeholder();
            return Ok(Meaning::Nothing);
        }
        self.output.push('[');
        let mut previous = Meaning::Nothing;
        let mut count = 0;
        // Where the second item starts if the first one is a label.
        let mut labeled = None;
        loop {
            let end = self.output.len();
            if count > 0 {
                self.output.push(',');
            }
            let start = self.output.len();
            let item = Copier {
                policy: self.policy,
                output: &mut *self.output,
                is_secret: false,
            };
            let Some(meaning) = items.next_element_seed(item)? else {
                self.output.truncate(end);
                break;
            };
            count += 1;
            let is_flag = self.output[start..].starts_with("\"--");
            if previous == Meaning::Flag && !is_flag {
                self.hide(start..self.output.len());
            }
            labeled = (count == 2 && previous == Meaning::Label).then_some(start);
            previous = meaning;
        }
        if let Some(start) = labeled {
            self.hide(start..self.output.len());
        }
        self.output.push(']');
        Ok(Meaning::Nothing)
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut fields: A) -> Result<Meaning, A::Error> {
        if self.is_secret {
            while fields.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            self.write_placeholder();
            return Ok(Meaning::Nothing);
        }
        self.output.push('{');
        let mut is_first = true;
        let mut has_label = false;
        let mut labeled = Vec::new();
        while let Some(name) = fields.next_key::<String>()? {
            if !is_first {
                self.output.push(',');
            }
            is_first = false;
            let (visible, is_secret) = self.policy.redact_name(&name);
            self.write_text(&visible).map_err(de::Error::custom)?;
            self.output.push(':');
            let start = self.output.len();
            let meaning = fields.next_value_seed(Copier {
                policy: self.policy,
                output: &mut *self.output,
                is_secret,
            })?;
            has_label |= named::is_label(&name) && meaning != Meaning::Nothing;
            if named::is_labeled(&name) {
                labeled.push(start..self.output.len());
            }
        }
        if has_label {
            // From the end, because this moves everything behind a value.
            for range in labeled.into_iter().rev() {
                self.hide(range);
            }
        }
        self.output.push('}');
        Ok(Meaning::Nothing)
    }
}
