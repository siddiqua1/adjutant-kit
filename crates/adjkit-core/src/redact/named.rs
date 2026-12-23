//! Finds private values by the name that stands next to them, in all the ways that text and
//! `Debug` output pair the two.

use std::borrow::Cow;
use std::ops::Range;

use super::REDACTED_PLACEHOLDER;
use super::rules::{is_harmless, is_harmless_word};
use super::text::{
    Quote, Rewriter, after_line_break, find_ignore_case, is_blank, is_inside_word, is_name_byte,
    is_quote, line_end, skip_blanks,
};

/// Names whose unquoted value always runs to the end of the line, like the private headers.
const LINE_NAMES: [&str; 2] = ["authorization", "cookie"];

/// Names whose unquoted value can be several words, except in `password=a&user=b`.
const PHRASE_NAMES: [&str; 2] = ["pass", "pwd"];

/// The same, but only after a colon. Log fields use `=`, and `secret=a user=b` has two of them.
const COLON_PHRASE_NAMES: [&str; 1] = ["secret"];

/// Words that come before the actual credential, as in `auth=Basic dXNlcg==`.
const AUTH_SCHEMES: [&str; 6] = ["basic", "bearer", "digest", "negotiate", "ntlm", "token"];

/// Fields that hold the name of a value, as in `{ name: "token", value: "abc" }`.
const LABELS: [&str; 4] = ["name", "key", "header", "field"];

/// Fields that hold the value itself.
const LABELED: [&str; 4] = ["value", "values", "val", "content"];

/// Files that errors point into, as in `src/token.rs:12:5`.
const SOURCE_FILES: [&str; 14] = [
    "rs", "js", "mjs", "ts", "jsx", "tsx", "css", "html", "json", "toml", "py", "go", "c", "java",
];

/// Longest name that a label can hold. Looking further would take forever in some texts.
const MAX_LABEL: usize = 128;

/// How far a bracketed value such as `[a, b]` may reach past the end of its line.
const MAX_BRACKET_SPAN: usize = 1_024;

/// Longest tag of an XML element with all its attributes, and longest header of a form field.
const MAX_TAG: usize = 1_024;

/// Whether a field called `name` holds the name of the value next to it.
pub(super) fn is_label(name: &str) -> bool {
    LABELS.iter().any(|label| name.eq_ignore_ascii_case(label))
}

/// Whether a field called `name` holds the value that belongs to a label.
pub(super) fn is_labeled(name: &str) -> bool {
    LABELED.iter().any(|label| name.eq_ignore_ascii_case(label))
}

/// Whether `text` could be a name. Sentences about a token are not names.
pub(super) fn is_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(is_name_byte)
}

/// Whether `text` is an option of a command line, as in `--token abc`.
pub(super) fn is_flag(text: &str) -> bool {
    text.starts_with("--")
}

/// Where a value is.
struct Value {
    /// The value without its quotes.
    content: Range<usize>,
    /// The position after the value and its closing quote.
    end: usize,
}

impl Value {
    const fn unquoted(content: Range<usize>) -> Self {
        Self {
            end: content.end,
            content,
        }
    }
}

/// Replaces the value in `name=value` and `name: value` when `is_sensitive` accepts the name.
///
/// Understands URL queries, log fields, JSON and `Debug` output, and quoted text that is itself
/// inside quoted text. In `name="token" value="abc"`, the second value is private.
pub(super) fn named_values(input: &str, is_sensitive: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    // Whether something like `name: "token"` came before.
    let mut has_label = false;
    while let Some(offset) = bytes[from..]
        .iter()
        .position(|&byte| matches!(byte, b'=' | b':'))
    {
        let delimiter = from + offset;
        // The value can be on the next line, but not behind a blank one or in another object.
        let between = &bytes[from..delimiter];
        let lines = between.split(|&byte| byte == b'\n').count();
        if lines > 2 || between.contains(&b'}') {
            has_label = false;
        }
        from = delimiter + 1;
        let Some(name_range) = name_before(bytes, delimiter) else {
            continue;
        };
        let name = &input[name_range.clone()];
        // One label belongs to one value.
        let is_private = (is_labeled(name) && std::mem::take(&mut has_label))
            || is_sensitive(name)
            || without_escape(input, &name_range).is_some_and(&is_sensitive);
        if !is_private {
            if is_label(name) {
                has_label = label_after(input, delimiter).is_some_and(&is_sensitive);
            }
            continue;
        }
        let value = value_after(bytes, delimiter, name);
        if !is_harmless(&input[value.content.clone()])
            && !is_source_position(name, &bytes[delimiter..value.end])
        {
            from = value.end;
            out.replace(value.content, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces the second part of pairs such as `("x-api-key", "abc")`, which is how `Debug` output
/// shows a list of headers.
pub(super) fn pairs(input: &str, is_sensitive: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(comma) = find_ignore_case(bytes, ",", from) {
        from = comma + 1;
        let Some(name) = first_of_list(bytes, comma).map(|name| &input[name]) else {
            continue;
        };
        if !is_sensitive(name) {
            continue;
        }
        let value = value_at(bytes, skip_whitespace(bytes, from));
        let rest = &bytes[value.end..];
        let is_cut_off = matches!(rest.first(), None | Some(b'\n' | b'\r'));
        let rest = rest.trim_ascii_start();
        let rest = rest.strip_prefix(b",").unwrap_or(rest).trim_ascii_start();
        // `["token", "user", "page"]` is a list of names.
        let is_pair = is_cut_off || matches!(rest.first(), None | Some(b')' | b']'));
        if is_pair && !is_harmless(&input[value.content.clone()]) {
            from = value.end;
            out.replace(value.content, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces the value in `--token abc` and `"--token", "abc"`.
pub(super) fn flags(input: &str, is_sensitive: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(start) = find_ignore_case(bytes, "--", from) {
        let name_len = bytes[start..].iter().take_while(|&&b| is_name_byte(b));
        let name_end = start + name_len.count();
        from = name_end;
        let name = &input[start..name_end];
        if is_inside_word(bytes, start) || !is_sensitive(name) {
            continue;
        }
        let value_start = match Quote::starting_at(bytes, name_end) {
            Some((_, quote_end)) => {
                let comma = skip_blanks(bytes, quote_end);
                (bytes.get(comma) == Some(&b',')).then(|| skip_whitespace(bytes, comma + 1))
            }
            None => Some(skip_blanks(bytes, name_end)).filter(|start| *start > name_end),
        };
        let Some(value_start) = value_start else {
            continue;
        };
        let value = value_at(bytes, value_start);
        let content = &input[value.content.clone()];
        if !is_harmless(content) && !is_flag(content) {
            from = value.end;
            out.replace(value.content, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces the content of `<password>abc</password>`.
pub(super) fn elements(input: &str, is_sensitive: impl Fn(&str) -> bool) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(start) = find_ignore_case(bytes, "<", from) {
        from = start + 1;
        let is_part = |byte: &&u8| is_name_byte(**byte) || **byte == b':';
        let name_len = bytes[from..].iter().take_while(is_part).count();
        if !is_sensitive(&input[from..from + name_len]) {
            continue;
        }
        let tag = &bytes[from..bytes.len().min(from + MAX_TAG)];
        let tag_len = tag.iter().position(|&byte| byte == b'>');
        let Some(tag_len) = tag_len.filter(|&len| !tag[..len].ends_with(b"/")) else {
            continue;
        };
        let content = from + tag_len + 1;
        // Without an end, it is something like `Option<Token>`.
        let Some(end) = find_ignore_case(bytes, "</", content) else {
            break;
        };
        if !is_harmless(input[content..end].trim()) {
            from = end;
            out.replace(content..end, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Replaces the content of private fields in a form that is sent in several parts:
///
/// ```text
/// Content-Disposition: form-data; name="password"
///
/// abc
/// --boundary
/// ```
pub(super) fn form_fields(input: &str, is_sensitive: impl Fn(&str) -> bool) -> Cow<'_, str> {
    const FIELD: &str = "form-data;";

    let bytes = input.as_bytes();
    let mut out = Rewriter::new(input);
    let mut from = 0;
    while let Some(field) = find_ignore_case(bytes, FIELD, from) {
        from = field + FIELD.len();
        let limit = bytes.len().min(from + MAX_TAG);
        let blank_line = |at| after_line_break(bytes, after_line_break(bytes, at)?);
        let Some(content) = (from..limit).find_map(blank_line) else {
            continue;
        };
        let name = field_name(input, from..content);
        if !name.is_some_and(&is_sensitive) {
            continue;
        }
        let is_boundary = |at: &usize| {
            after_line_break(bytes, *at).is_some_and(|line| bytes[line..].starts_with(b"--"))
        };
        // Without a boundary the text was cut off.
        let end = (content..bytes.len())
            .find(is_boundary)
            .unwrap_or(bytes.len());
        if !is_harmless(input[content..end].trim()) {
            from = end;
            out.replace(content..end, REDACTED_PLACEHOLDER);
        }
    }
    out.finish()
}

/// Returns the value of `name=` in the header of a form field, not that of `filename=`.
fn field_name(input: &str, header: Range<usize>) -> Option<&str> {
    const NAME: &str = "name=";

    let bytes = input.as_bytes();
    let mut from = header.start;
    while let Some(at) = find_ignore_case(&bytes[..header.end], NAME, from) {
        from = at + NAME.len();
        if !is_inside_word(bytes, at) {
            return label_after(input, from - 1);
        }
    }
    None
}

/// Whether `:12:5` after a name like `token.rs` is a line and column.
fn is_source_position(name: &str, after_name: &[u8]) -> bool {
    let is_file = name
        .rsplit_once('.')
        .is_some_and(|(_, kind)| SOURCE_FILES.contains(&kind));
    is_file
        && after_name
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b':')
}

/// Returns the name in the value of a label such as `name="token"`.
fn label_after(input: &str, delimiter: usize) -> Option<&str> {
    let end = input.len().min(delimiter + MAX_LABEL);
    let value = value_after(&input.as_bytes()[..end], delimiter, "");
    input.get(value.content).filter(|text| is_name(text))
}

/// Quoted text shows the end of a line as `\n`. Returns the name without this `n` if there could
/// be one, as in `\nauth=abc`.
fn without_escape<'a>(input: &'a str, name: &Range<usize>) -> Option<&'a str> {
    let is_escaped = input.as_bytes()[..name.start].ends_with(b"\\");
    input[name.clone()]
        .strip_prefix(['n', 'r', 't'])
        .filter(|_| is_escaped)
}

/// Returns the name directly before the `=` or `:` at `delimiter`.
fn name_before(bytes: &[u8], delimiter: usize) -> Option<Range<usize>> {
    let is_colon = bytes[delimiter] == b':';
    if is_colon && bytes.get(delimiter + 1) == Some(&b':') {
        return None;
    }

    let mut end = before_blanks(bytes, delimiter);
    if let Some(quote) = Quote::ending_at(bytes, end) {
        end -= quote.escapes + 1;
    }
    let start = name_start(bytes, end);
    // `sample_app::token: message` is a log target, not a named value.
    let is_module_path = is_colon && bytes[..start].ends_with(b"::");
    (start < end && !is_module_path).then_some(start..end)
}

/// Returns the name in `("name", …)` and `["name", …]` if the given comma follows it.
fn first_of_list(bytes: &[u8], comma: usize) -> Option<Range<usize>> {
    let end = before_blanks(bytes, comma);
    let quote = Quote::ending_at(bytes, end)?;
    let end = end - quote.escapes - 1;
    let start = name_start(bytes, end);
    let opening = start.checked_sub(quote.escapes + 1)?;
    let (opening_quote, _) = Quote::starting_at(bytes, opening)?;
    let before = bytes[..opening].trim_ascii_end().last();
    (opening_quote == quote && start < end && matches!(before, Some(b'(' | b'[')))
        .then_some(start..end)
}

fn before_blanks(bytes: &[u8], end: usize) -> usize {
    let blanks = bytes[..end].iter().rev().take_while(|&&b| is_blank(b));
    end - blanks.count()
}

fn name_start(bytes: &[u8], end: usize) -> usize {
    let name = bytes[..end].iter().rev().take_while(|&&b| is_name_byte(b));
    end - name.count()
}

/// Returns where the value after the `=` or `:` at `delimiter` is.
fn value_after(bytes: &[u8], delimiter: usize, name: &str) -> Value {
    let mut start = delimiter + 1;
    while matches!(bytes.get(start), Some(b'=' | b'>')) {
        start += 1;
    }
    let mut start = skip_blanks(bytes, start);
    if bytes[delimiter] == b':' {
        start = word_on_next_line(bytes, start).unwrap_or(start);
    }
    let value = value_at(bytes, start);
    let is_quoted = value.content.start > start;
    let is_named = |names: &[&str]| {
        let mut names = names.iter();
        names.any(|part| find_ignore_case(name.as_bytes(), part, 0).is_some())
    };
    // In `password=null, port=1` the value is one word, in `password=none of them` it is not.
    let is_one_word = match bytes.get(value.end) {
        Some(b'&') => true,
        Some(b' ' | b'\t') => false,
        _ => is_harmless_word(&bytes[value.content.clone()]),
    };
    let is_phrase =
        is_named(&PHRASE_NAMES) || (bytes[delimiter] == b':' && is_named(&COLON_PHRASE_NAMES));
    if !is_quoted && (is_named(&LINE_NAMES) || (is_phrase && !is_one_word)) {
        Value::unquoted(start..line_end(bytes, start))
    } else {
        value
    }
}

/// Returns where the only word of the next line starts if nothing follows in the line of `at`,
/// as in `password:` and then `abc`. There can be a blank line between the two.
fn word_on_next_line(bytes: &[u8], at: usize) -> Option<usize> {
    let mut start = skip_blanks(bytes, after_line_break(bytes, at)?);
    if let Some(line) = after_line_break(bytes, start) {
        start = skip_blanks(bytes, line);
    }
    let line = bytes[start..line_end(bytes, start)].trim_ascii_end();
    // The next field looks like `user=abc`. The `=` in `YWJj==` belongs to the value.
    let padding = line.iter().rev().take_while(|byte| **byte == b'=').count();
    let is_field = line[..line.len() - padding]
        .iter()
        .any(|byte| matches!(byte, b'=' | b':'));
    let has_text = line.iter().any(u8::is_ascii_alphanumeric);
    let is_word = has_text && !line.iter().any(|&byte| is_blank(byte));
    (is_word && !is_field).then_some(start)
}

/// Returns where the word, the bracketed value, or the quoted text at `start` is.
fn value_at(bytes: &[u8], start: usize) -> Value {
    if let Some((quote, first)) = Quote::starting_at(bytes, start) {
        let mut content = first;
        let mut close = quote.find_close(bytes, content);
        // An empty pair followed by another mark opens a block like `"""text"""`.
        if let Some(empty) = close.clone().filter(|close| close.start == first)
            && let Some((third, block)) = Quote::starting_at(bytes, empty.end)
            && third == quote
        {
            close = quote.find_block_close(bytes, block);
            content = if close.is_some() { block } else { first };
        }
        return match close {
            Some(close) => Value {
                content: content..close.start,
                end: close.end,
            },
            None => Value::unquoted(content..line_end(bytes, content)),
        };
    }
    let end = unquoted_end(bytes, start);
    let mut schemes = AUTH_SCHEMES.iter();
    if schemes.any(|scheme| bytes[start..end].eq_ignore_ascii_case(scheme.as_bytes())) {
        Value::unquoted(start..unquoted_end(bytes, skip_blanks(bytes, end)))
    } else {
        Value::unquoted(start..end)
    }
}

/// Finds the end of an unquoted value such as `abc`, `Some("a b")`, or `["a", "b"]`.
fn unquoted_end(bytes: &[u8], start: usize) -> usize {
    let limit = bytes.len().min(start + MAX_BRACKET_SPAN);
    let mut open = 0_usize;
    // Start of the current piece of the value, to tell `b"text"` from a closing quote.
    let mut piece = start;
    let mut punctuation_end = start;
    let mut at = start;
    while at < limit {
        let byte = bytes[at];
        if let Some((quote, content)) = Quote::starting_at(bytes, at) {
            let before = &bytes[piece..at];
            if before.len() <= 2 && before.iter().all(u8::is_ascii_alphabetic) {
                at = quote
                    .find_close(bytes, content)
                    .map_or_else(|| line_end(bytes, content), |close| close.end);
                piece = at;
                continue;
            }
            let is_apostrophe = bytes.get(content).is_some_and(u8::is_ascii_alphanumeric);
            if open == 0 && !is_apostrophe {
                return at;
            }
            at = content;
            continue;
        }
        match byte {
            b'[' | b'{' | b'(' => {
                open += 1;
                piece = at + 1;
            }
            b']' | b'}' | b')' if open > 0 => open -= 1,
            _ if open > 0 => {
                if !byte.is_ascii_alphanumeric() {
                    piece = at + 1;
                }
            }
            b'&' => return at,
            // In `f(token=abc), ` the value is `abc`, but in `abc),def` it is everything.
            b',' | b';' | b']' | b'}' | b')' if at >= punctuation_end => {
                punctuation_end = at + punctuation_len(&bytes[at..]);
                if bytes
                    .get(punctuation_end)
                    .is_none_or(u8::is_ascii_whitespace)
                {
                    return at;
                }
            }
            _ if byte.is_ascii_whitespace() => return at,
            _ => {}
        }
        at += 1;
    }
    if open > 0 || at < bytes.len() {
        return line_end(bytes, start);
    }
    at
}

fn punctuation_len(text: &[u8]) -> usize {
    text.iter()
        .take_while(|&&byte| is_quote(byte) || br"\,;:.)]}".contains(&byte))
        .count()
}

fn skip_whitespace(bytes: &[u8], from: usize) -> usize {
    bytes.len() - bytes[from..].trim_ascii_start().len()
}
