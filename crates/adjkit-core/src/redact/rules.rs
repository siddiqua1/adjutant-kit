//! Rules for credentials that text shows by their form. Values with a name are in `named`, and
//! home folders in `paths`.
//!
//! - A rule never touches a placeholder, so cleaned text stays as it is. Scans rely on this:
//!   text is clean when no rule would change it.
//! - When it is unclear where a private value ends, the rule removes more, not less.

use std::borrow::Cow;

use super::text::{
    Quote, Rewriter, ends_word, find_ignore_case, line_end, percent_decoded, skip_blanks,
};
use super::{HOME_PLACEHOLDER, REDACTED_PLACEHOLDER};

const BEARER_PLACEHOLDER: &str = "[REDACTED_BEARER]";
const HEADER_PLACEHOLDER: &str = "[REDACTED_HEADER]";
const PLACEHOLDERS: [&str; 4] = [
    REDACTED_PLACEHOLDER,
    BEARER_PLACEHOLDER,
    HEADER_PLACEHOLDER,
    HOME_PLACEHOLDER,
];

/// Headers whose whole line is private, longest name first.
const PRIVATE_HEADERS: [&str; 3] = ["Authorization", "Set-Cookie", "Cookie"];

/// Values that say something is absent or present without revealing it.
const HARMLESS_VALUES: [&str; 7] = ["", "none", "null", "nil", "undefined", "true", "false"];

/// Links inside of links are encoded once more for every level.
const MAX_ENCODING_LEVELS: usize = 3;

/// Whether a value reveals nothing: absent, a plain yes or no, or already redacted.
pub(super) fn is_harmless(value: &str) -> bool {
    is_harmless_word(value.as_bytes()) || PLACEHOLDERS.contains(&value)
}

pub(super) fn is_harmless_word(value: &[u8]) -> bool {
    HARMLESS_VALUES
        .iter()
        .any(|harmless| value.eq_ignore_ascii_case(harmless.as_bytes()))
}

/// Replaces every occurrence of the given texts, trying them in order at each position.
pub(super) fn exact_text<'a>(input: &'a str, texts: &[String], ignore_case: bool) -> Cow<'a, str> {
    let bytes = input.as_bytes();
    let starts_with = |at: usize, text: &str| {
        bytes.get(at..at + text.len()).is_some_and(|found| {
            found == text.as_bytes() || (ignore_case && found.eq_ignore_ascii_case(text.as_bytes()))
        })
    };
    let mut out = Rewriter::new(input);
    let mut at = 0;
    while at < bytes.len() {
        // A secret like `RED` must not match inside `[REDACTED]`.
        if let Some(placeholder) = PLACEHOLDERS.iter().find(|text| starts_with(at, text)) {
            at += placeholder.len();
        } else if let Some(text) = texts.iter().find(|text| starts_with(at, text)) {
            out.replace(at..at + text.len(), REDACTED_PLACEHOLDER);
            at += text.len();
        } else {
            at += 1;
        }
    }
    out.finish()
}

/// Replaces PEM private key blocks.
pub(super) fn private_keys(input: &str) -> Cow<'_, str> {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    const DASHES: &str = "-----";

    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(begin) = find_ignore_case(bytes, BEGIN, from) {
        let label = begin + BEGIN.len();
        let label_end = find_ignore_case(bytes, DASHES, label).unwrap_or(bytes.len());
        from = label_end;
        if find_ignore_case(&bytes[label..label_end], "PRIVATE KEY", 0).is_none() {
            continue;
        }
        // A block without an end was cut off; everything after its start is key material.
        from = find_ignore_case(bytes, END, label_end)
            .and_then(|end| find_ignore_case(bytes, DASHES, end + END.len()))
            .map_or(bytes.len(), |dashes| dashes + DASHES.len());
        out.replace(begin..from, REDACTED_PLACEHOLDER);
    }
    out.finish()
}

/// Replaces the user and password in `scheme://user:password@host`.
pub(super) fn url_credentials(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(scheme_end) = find_ignore_case(bytes, "://", from) {
        let start = scheme_end + 3;
        let up_to = |is_end: fn(u8) -> bool| {
            let len = bytes[start..].iter().position(|&byte| is_end(byte));
            &bytes[start..len.map_or(bytes.len(), |len| start + len)]
        };
        let mut authority = up_to(|byte| ends_word(byte) || matches!(byte, b'/' | b'?' | b'#'));
        // Not everyone encodes a password like `p#ss`. What stands before the `#` then looks
        // like a host with a port that is not a number.
        let has_strange_port = authority
            .splitn(2, |&byte| byte == b':')
            .nth(1)
            .is_some_and(|port| !port.iter().all(u8::is_ascii_digit));
        if has_strange_port && !authority.contains(&b'@') {
            authority = up_to(ends_word);
        }
        from = start + authority.len();
        if let Some(user_len) = authority.iter().rposition(|&byte| byte == b'@')
            && !matches!(&input[start..start + user_len], "" | REDACTED_PLACEHOLDER)
        {
            out.replace(start..start + user_len, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces `Bearer <token>`.
pub(super) fn bearer_tokens(input: &str) -> Cow<'_, str> {
    const BEARER: &str = "Bearer";

    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(start) = find_ignore_case(bytes, BEARER, from) {
        from = start + BEARER.len();
        let token = skip_blanks(bytes, from);
        if token == from {
            continue;
        }
        let token_end = if let Some((quote, content)) = Quote::starting_at(bytes, token) {
            quote
                .find_close(bytes, content)
                .map_or_else(|| line_end(bytes, content), |close| close.end)
        } else {
            bytes[token..]
                .iter()
                .position(|&byte| ends_word(byte) || matches!(byte, b',' | b';'))
                .map_or(bytes.len(), |len| token + len)
        };
        if token_end > token {
            from = token_end;
            out.replace(start..from, BEARER_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces authorization and cookie headers up to the end of their line or quoted text.
pub(super) fn private_headers(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(colon) = find_ignore_case(bytes, ":", from) {
        let before = &bytes[from..colon];
        let Some(start) = PRIVATE_HEADERS.iter().find_map(|header| {
            let start = before.len().checked_sub(header.len())?;
            before[start..]
                .eq_ignore_ascii_case(header.as_bytes())
                .then_some(from + start)
        }) else {
            from = colon + 1;
            continue;
        };
        let quoted_end = Quote::ending_at(bytes, start)
            .and_then(|quote| quote.find_close(bytes, start))
            .map(|close| close.start);
        from = quoted_end.unwrap_or_else(|| line_end(bytes, start));
        out.replace(start..from, HEADER_PLACEHOLDER);
    }
    out.finish()
}

/// Replaces percent-encoded text, such as a link inside of another one, if `is_private` accepts
/// what it means.
pub(super) fn encoded_text(input: &str, is_private: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let ends_piece = |byte: &u8| ends_word(*byte) || b"&=,;()".contains(byte);
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(percent) = find_ignore_case(bytes, "%", from) {
        let before = bytes[from..percent].iter().rposition(ends_piece);
        let start = before.map_or(from, |len| from + len + 1);
        let len = bytes[percent..].iter().position(ends_piece);
        let end = len.map_or(bytes.len(), |len| percent + len);
        from = end;

        let mut meaning = percent_decoded(&input[start..end]);
        for _ in 0..MAX_ENCODING_LEVELS {
            let Some(text) = &meaning else { break };
            if is_private(text) {
                out.replace(start..end, REDACTED_PLACEHOLDER);
                break;
            }
            meaning = percent_decoded(text);
        }
    }
    out.finish()
}
