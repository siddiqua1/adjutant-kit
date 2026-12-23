//! Redacts log output just before it leaves the process.

use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;

use adjkit_core::redact::RedactionPolicy;
use tracing_subscriber::fmt::MakeWriter;

/// Redacts complete lines and passes them on, each batch with a single write.
///
/// The single write matters: several threads log at once, and a line that is written in pieces
/// would mix with the lines of others.
pub struct RedactingWriter<W: Write> {
    inner: W,
    policy: Arc<RedactionPolicy>,
    buffer: Vec<u8>,
}

impl<W: Write> RedactingWriter<W> {
    /// Creates a writer that redacts everything before it reaches `inner`.
    #[must_use]
    pub const fn new(inner: W, policy: Arc<RedactionPolicy>) -> Self {
        Self {
            inner,
            policy,
            buffer: Vec::new(),
        }
    }

    fn write_redacted(&mut self, lines: &[u8]) -> io::Result<()> {
        let redacted = self.policy.redact_log(&String::from_utf8_lossy(lines));
        self.inner.write_all(redacted.as_bytes())
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        // A secret could continue in the next write, so only complete lines are passed on.
        if let Some(newline) = self.buffer.iter().rposition(|&byte| byte == b'\n') {
            let rest = self.buffer.split_off(newline + 1);
            let lines = std::mem::replace(&mut self.buffer, rest);
            self.write_redacted(&lines)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let rest = std::mem::take(&mut self.buffer);
            self.write_redacted(&rest)?;
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl<W: Write> fmt::Debug for RedactingWriter<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The buffer is not redacted yet.
        formatter
            .debug_struct("RedactingWriter")
            .finish_non_exhaustive()
    }
}

/// Wraps every writer of another [`MakeWriter`] in a [`RedactingWriter`].
#[derive(Debug, Clone)]
pub struct RedactingMakeWriter<M> {
    inner: M,
    policy: Arc<RedactionPolicy>,
}

impl<M> RedactingMakeWriter<M> {
    /// Creates a [`MakeWriter`] that redacts everything before it reaches `inner`.
    #[must_use]
    pub const fn new(inner: M, policy: Arc<RedactionPolicy>) -> Self {
        Self { inner, policy }
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for RedactingMakeWriter<M> {
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(self.inner.make_writer(), Arc::clone(&self.policy))
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter::new(self.inner.make_writer_for(meta), Arc::clone(&self.policy))
    }
}

/// Shows events so that nothing in them can be mistaken for something else.
///
/// A message may contain text from elsewhere. Its line breaks must not look like the start of
/// another event, and it must not control the terminal.
#[derive(Debug, Clone)]
pub(super) struct ForPeople<W>(pub(super) W);

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for ForPeople<M> {
    type Writer = ForPeople<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        ForPeople(self.0.make_writer())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        ForPeople(self.0.make_writer_for(meta))
    }
}

impl<W: Write> Write for ForPeople<W> {
    /// Expects one complete event, which is how `tracing_subscriber` writes them.
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        let shown = show_event(&String::from_utf8_lossy(event));
        self.0.write_all(shown.as_bytes())?;
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Indents all lines but the first, and spells out characters that control a terminal.
fn show_event(event: &str) -> String {
    let event = event.replace("\r\n", "\n");
    let (text, end) = match event.strip_suffix('\n') {
        Some(text) => (text, "\n"),
        None => (event.as_str(), ""),
    };
    let mut shown = String::with_capacity(event.len());
    for char in text.chars() {
        match char {
            '\n' => shown.push_str("\n    "),
            '\t' => shown.push(char),
            _ if char.is_control() => shown.extend(char.escape_default()),
            _ => shown.push(char),
        }
    }
    shown + end
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Remembers what each single write contained.
    #[derive(Default)]
    struct Writes(Vec<String>);

    impl Write for &mut Writes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .push(String::from_utf8(bytes.to_vec()).expect("text"));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn written(input: &[&str]) -> Vec<String> {
        let mut output = Writes::default();
        let mut writer = RedactingWriter::new(&mut output, Arc::new(RedactionPolicy::standard()));
        for part in input {
            writer.write_all(part.as_bytes()).expect("write");
        }
        drop(writer);
        output.0
    }

    #[test]
    fn lines_are_redacted_and_written_in_one_piece() {
        assert_eq!(
            written(&["login tok", "en=abc", "\n"]),
            ["login token=[REDACTED]\n"]
        );
        assert_eq!(
            written(&["{\"token\":\"abc\",\"n\":1}\n", "a\nb\nrest password=x"]),
            [
                "{\"token\":\"[REDACTED]\",\"n\":1}\n",
                "a\nb\n",
                "rest password=[REDACTED]",
            ]
        );
    }

    #[test]
    fn events_for_people_are_shown_without_surprises() {
        for (event, shown) in [
            ("all is fine: 日本語\ttab\n", "all is fine: 日本語\ttab\n"),
            ("one\r\ntwo\n\nthree\n", "one\n    two\n    \n    three\n"),
            (
                "a\rb\u{1b}[2Kc\u{7}\u{9b}d\n",
                r"a\rb\u{1b}[2Kc\u{7}\u{9b}d",
            ),
            ("no end", "no end"),
            ("\n", "\n"),
            ("", ""),
        ] {
            assert_eq!(show_event(event).trim_end(), shown.trim_end(), "{event:?}");
            assert_eq!(show_event(event).ends_with('\n'), event.ends_with('\n'));
        }
    }

    #[test]
    fn invalid_utf8_does_not_stop_the_log() {
        let mut out = Vec::new();
        let mut writer = RedactingWriter::new(&mut out, Arc::new(RedactionPolicy::standard()));
        writer.write_all(b"\xff token=abc\n").expect("write");
        drop(writer);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\u{fffd} token=[REDACTED]\n"
        );
    }
}
