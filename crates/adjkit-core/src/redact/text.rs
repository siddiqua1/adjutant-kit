//! Tools that the text rules have in common.
//!
//! The rules work on bytes. Every byte they look for is ASCII, so cutting the text at a match
//! never splits a character.

use std::borrow::Cow;
use std::ops::Range;

/// Copies the input while replacing some parts of it.
pub(super) struct Rewriter<'a> {
    input: &'a str,
    output: String,
    copied: usize,
}

impl<'a> Rewriter<'a> {
    pub(super) const fn new(input: &'a str) -> Self {
        Self {
            input,
            output: String::new(),
            copied: 0,
        }
    }

    pub(super) fn replace(&mut self, range: Range<usize>, replacement: &str) {
        self.output.push_str(&self.input[self.copied..range.start]);
        self.output.push_str(replacement);
        self.copied = range.end;
    }

    /// Returns the input itself if nothing was replaced.
    pub(super) fn finish(mut self) -> Cow<'a, str> {
        if self.copied == 0 && self.output.is_empty() {
            return Cow::Borrowed(self.input);
        }
        self.output.push_str(&self.input[self.copied..]);
        Cow::Owned(self.output)
    }
}

/// A quotation mark together with the backslashes that escape it.
///
/// Text inside quoted text has its quotes escaped once per level: `"`, `\"`, `\\\"`, and so on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Quote {
    pub(super) mark: u8,
    pub(super) escapes: usize,
}

impl Quote {
    /// Reads the quote at `at` and returns it with the position after it.
    pub(super) fn starting_at(bytes: &[u8], at: usize) -> Option<(Self, usize)> {
        let escapes = bytes.get(at..)?.iter().take_while(|b| **b == b'\\').count();
        let mark = *bytes.get(at + escapes)?;
        is_quote(mark).then_some((Self { mark, escapes }, at + escapes + 1))
    }

    /// Reads the quote that ends directly before `at`.
    pub(super) fn ending_at(bytes: &[u8], at: usize) -> Option<Self> {
        let (&mark, before) = bytes[..at].split_last()?;
        let escapes = before.iter().rev().take_while(|b| **b == b'\\').count();
        is_quote(mark).then_some(Self { mark, escapes })
    }

    /// Finds the matching closing quote on the same line, including its backslashes.
    pub(super) fn find_close(self, bytes: &[u8], content: usize) -> Option<Range<usize>> {
        // Escaping doubles every backslash and adds one per quote. A closing quote therefore
        // has a whole number of escaped backslashes before its own.
        let level = 2 * (self.escapes + 1);
        let mut backslashes = 0;
        for (at, &byte) in bytes.iter().enumerate().skip(content) {
            match byte {
                b'\n' | b'\r' => return None,
                b'\\' => {
                    backslashes += 1;
                    continue;
                }
                _ if byte == self.mark && backslashes % level == self.escapes => {
                    // The mark in `O'Brien` does not close anything.
                    if !bytes.get(at + 1).is_some_and(u8::is_ascii_alphanumeric) {
                        return Some(at - self.escapes..at + 1);
                    }
                }
                _ => {}
            }
            backslashes = 0;
        }
        None
    }

    /// Finds the end of a block like `"""text"""` whose text starts at `content`.
    ///
    /// Unlike other quoted text, a block can have several lines.
    pub(super) fn find_block_close(self, bytes: &[u8], content: usize) -> Option<Range<usize>> {
        let mark = format!("{}{}", r"\".repeat(self.escapes), char::from(self.mark));
        let marks = mark.repeat(3);
        let start = find_ignore_case(bytes, &marks, content)?;
        Some(start..start + marks.len())
    }
}

/// Finds `needle` at or after `from`, ignoring ASCII case.
pub(super) fn find_ignore_case(haystack: &[u8], needle: &str, from: usize) -> Option<usize> {
    let needle = needle.as_bytes();
    let first = needle.first()?;
    let last_start = haystack.len().checked_sub(needle.len())?;
    (from..=last_start).find(|&at| {
        haystack[at].eq_ignore_ascii_case(first)
            && haystack[at..at + needle.len()].eq_ignore_ascii_case(needle)
    })
}

/// Undoes one level of percent-encoding. Returns `None` if there is nothing to undo.
pub(super) fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |at: usize| char::from(*bytes.get(at)?).to_digit(16);
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = (bytes[at] == b'%').then(|| Some(digit(at + 1)? * 16 + digit(at + 2)?));
        if let Some(code) = code.flatten().and_then(|code| u8::try_from(code).ok()) {
            decoded.push(code);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    (decoded.len() < bytes.len()).then(|| String::from_utf8_lossy(&decoded).into_owned())
}

/// Whether the byte before `at` belongs to the same word.
///
/// Quoted text shows the end of a line as `\n`, and that `n` does not belong to the next word.
pub(super) fn is_inside_word(bytes: &[u8], at: usize) -> bool {
    match &bytes[..at] {
        [.., b'\\', b'n' | b'r' | b't'] | [] => false,
        [.., last] => is_word_byte(*last),
    }
}

/// Whether `byte` can never be part of a token, host, or folder name.
pub(super) const fn ends_word(byte: u8) -> bool {
    byte.is_ascii_whitespace() || is_quote(byte) || matches!(byte, b'\\' | b'<' | b'>')
}

pub(super) const fn is_quote(byte: u8) -> bool {
    matches!(byte, b'"' | b'\'' | b'`')
}

pub(super) const fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

pub(super) const fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `byte` can be part of the name of a field, as in `user[token]` or `x-api-key`.
pub(super) const fn is_name_byte(byte: u8) -> bool {
    is_word_byte(byte)
        || !byte.is_ascii()
        || matches!(byte, b'-' | b'.' | b'$' | b'%' | b'[' | b']')
}

pub(super) fn skip_blanks(bytes: &[u8], from: usize) -> usize {
    from + bytes[from..]
        .iter()
        .take_while(|&&byte| is_blank(byte))
        .count()
}

/// Returns the position after the line break at `at`, which quoted text shows as `\r\n` or `\n`.
pub(super) fn after_line_break(bytes: &[u8], at: usize) -> Option<usize> {
    let rest = bytes.get(at..)?;
    ["\r\n", "\n", r"\r\n", r"\n"]
        .iter()
        .find(|line_break| rest.starts_with(line_break.as_bytes()))
        .map(|line_break| at + line_break.len())
}

pub(super) fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|&byte| matches!(byte, b'\n' | b'\r'))
        .map_or(bytes.len(), |len| from + len)
}
