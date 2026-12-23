//! Records what was captured in a file, and reads it back later.
//!
//! A recording is a text file with one JSON object per line. Everything passes through a
//! [`RedactionPolicy`] before it is written. Bodies are stored readable: compressed ones are
//! unpacked, and JSON stays JSON.
//!
//! Only JSON and web forms are recorded, because the policy finds private values by their names,
//! and those look different in every other format. [`SessionRecorder::with_other_text`] adds
//! other text. Bodies that are not text are always left out.

use std::fmt;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use adjkit_core::{RedactionPolicy, SourceIdentity, create_private_dir};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::capture::{
    BodyError, CaptureEnvelope, CaptureEvent, CaptureLoss, CapturedBody, ExchangeFailure, Headers,
    ObservedExchange, ObservedRequest, ObservedResponse, is_transfer_header,
};

const FORMAT_VERSION: u32 = 1;
/// Largest body in a recording after unpacking, in bytes. Cleaning a larger one takes too long.
const MAX_RECORDED_BODY: usize = 16 * 1024 * 1024;

/// Why a recording could not be written or read.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The file could not be read or written.
    #[error("cannot access the recording `{}`: {source}", path.display())]
    Io {
        /// Path of the file.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// The recording was made by a newer version of this crate.
    #[error("the recording has the unknown format version {0}")]
    UnknownVersion(u32),
}

/// Whether [`SessionRecorder::record`] wrote something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// The event is in the file.
    Written,
    /// The recording is full, and this and all later events are left out.
    LimitReached,
}

/// Adds events to a recording.
///
/// Every call writes to the file, so use this where blocking is fine.
pub struct SessionRecorder {
    file: File,
    path: PathBuf,
    policy: RedactionPolicy,
    other_text: bool,
    max_bytes: u64,
    /// End of the last complete line.
    len: u64,
    is_full: bool,
}

impl SessionRecorder {
    /// Size limit of a recording unless [`Self::with_max_bytes`] sets another.
    pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;

    /// Opens a recording. Creates the file and its folder if they are missing, and continues
    /// after the last line otherwise.
    ///
    /// On Unix, only the current user can read a new file.
    pub fn open(path: impl Into<PathBuf>, policy: RedactionPolicy) -> Result<Self, RecordError> {
        let path = path.into();
        let (file, len) = open_at_end(&path).map_err(|source| io_error(&path, source))?;
        Ok(Self {
            file,
            path,
            policy,
            other_text: false,
            max_bytes: Self::DEFAULT_MAX_BYTES,
            len,
            is_full: false,
        })
    }

    /// Limits the size of the file, including what it already contains.
    #[must_use]
    pub const fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Also records bodies that are neither JSON nor a web form, such as HTML.
    ///
    /// The policy may not recognize private values in them, so look through such a recording
    /// before you give it to someone.
    #[must_use]
    pub const fn with_other_text(mut self) -> Self {
        self.other_text = true;
        self
    }

    /// Writes one event.
    ///
    /// The address of the client and headers with private names are left out.
    pub fn record(&mut self, event: &CaptureEvent) -> Result<RecordOutcome, RecordError> {
        // Once full, always full. Otherwise small events would still fit, and the recording
        // would have gaps that nobody can see.
        if self.is_full {
            return Ok(RecordOutcome::LimitReached);
        }
        let scrubber = Scrubber {
            policy: &self.policy,
            other_text: self.other_text,
        };
        let line = Line {
            v: FORMAT_VERSION,
            event: scrubber.event(event),
        };
        let mut line = serde_json::to_vec(&line).map_err(|error| self.error(error.into()))?;
        line.push(b'\n');

        let len = self
            .len
            .saturating_add(u64::try_from(line.len()).unwrap_or(u64::MAX));
        if len > self.max_bytes {
            self.is_full = true;
            tracing::warn!(max_bytes = self.max_bytes, "the recording is full");
            return Ok(RecordOutcome::LimitReached);
        }
        if let Err(source) = self.file.write_all(&line) {
            // Take back half a line, for example when the disk is full. If this fails too, the
            // reader skips the damaged line.
            let _ = self.file.set_len(self.len);
            let _ = self.file.seek(SeekFrom::Start(self.len));
            return Err(self.error(source));
        }
        self.len = len;
        Ok(RecordOutcome::Written)
    }

    fn error(&self, source: io::Error) -> RecordError {
        io_error(&self.path, source)
    }
}

impl fmt::Debug for SessionRecorder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionRecorder")
            .field("len", &self.len)
            .field("max_bytes", &self.max_bytes)
            .field("is_full", &self.is_full)
            .finish_non_exhaustive()
    }
}

fn open_at_end(path: &Path) -> io::Result<(File, u64)> {
    if let Some(folder) = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        create_private_dir(folder)?;
    }
    let mut options = File::options();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let mut len = file.seek(SeekFrom::End(0))?;
    if len > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        // A crash can leave half a line. End it, so that it does not damage the next one too.
        if last != *b"\n" {
            file.write_all(b"\n")?;
            len += 1;
        }
    }
    Ok((file, len))
}

fn io_error(path: &Path, source: io::Error) -> RecordError {
    RecordError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Reads the events of a recording in the order they were written.
///
/// Damaged lines are skipped and counted, because a crash can leave one behind. Bodies that the
/// recorder left out are empty and marked as truncated.
pub struct SessionReader {
    /// `None` after the end or an error.
    source: Option<BufReader<File>>,
    path: PathBuf,
    line_number: u64,
    damaged_lines: u64,
}

impl SessionReader {
    /// Opens a recording.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, RecordError> {
        let path = path.into();
        let file = File::open(&path).map_err(|source| io_error(&path, source))?;
        Ok(Self {
            source: Some(BufReader::new(file)),
            path,
            line_number: 0,
            damaged_lines: 0,
        })
    }

    /// Returns how many damaged lines were skipped so far.
    #[must_use]
    pub const fn damaged_lines(&self) -> u64 {
        self.damaged_lines
    }
}

impl Iterator for SessionReader {
    type Item = Result<CaptureEvent, RecordError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // Not `lines`, which gives up at the first byte that is not text.
            let mut line = Vec::new();
            match self.source.as_mut()?.read_until(b'\n', &mut line) {
                Ok(0) => {
                    self.source = None;
                    return None;
                }
                Ok(_) => self.line_number += 1,
                Err(source) => {
                    self.source = None;
                    return Some(Err(io_error(&self.path, source)));
                }
            }
            if line.trim_ascii().is_empty() {
                continue;
            }
            if let Some(result) = parse(&line) {
                return Some(result);
            }
            self.damaged_lines += 1;
            tracing::warn!(
                line = self.line_number,
                "skipped a damaged line of a recording"
            );
        }
    }
}

impl fmt::Debug for SessionReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionReader")
            .field("line_number", &self.line_number)
            .field("damaged_lines", &self.damaged_lines)
            .finish_non_exhaustive()
    }
}

/// Returns `None` for a damaged line.
fn parse(line: &[u8]) -> Option<Result<CaptureEvent, RecordError>> {
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }

    // The version comes first, because the rest of a newer line can look like damage.
    let Version { v } = serde_json::from_slice(line).ok()?;
    if v != FORMAT_VERSION {
        return Some(Err(RecordError::UnknownVersion(v)));
    }
    let line: Line = serde_json::from_slice(line).ok()?;
    Some(Ok(line.event.into()))
}

#[derive(Serialize, Deserialize)]
struct Line {
    v: u32,
    event: Event,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Event {
    Exchange(Box<Exchange>),
    Lost(Loss),
}

#[derive(Serialize, Deserialize)]
struct Loss {
    source: SourceIdentity,
    count: u64,
}

#[derive(Serialize, Deserialize)]
struct Exchange {
    source: SourceIdentity,
    started_at_ms: u64,
    duration_ms: u64,
    request: Request,
    result: ExchangeResult,
}

#[derive(Serialize, Deserialize)]
struct Request {
    method: String,
    host: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    query: Option<String>,
    version: String,
    headers: Headers,
    #[serde(default, skip_serializing_if = "Body::is_empty")]
    body: Body,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExchangeResult {
    Response(Response),
    Failure(ExchangeFailure),
}

#[derive(Serialize, Deserialize)]
struct Response {
    status: u16,
    headers: Headers,
    #[serde(default, skip_serializing_if = "Body::is_empty")]
    body: Body,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Body {
    Json(Box<RawValue>),
    Text(String),
    Omitted { reason: Omission, bytes: usize },
}

impl Body {
    fn is_empty(&self) -> bool {
        matches!(self, Self::Text(text) if text.is_empty())
    }
}

impl Default for Body {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

/// Why a body is not in the recording. For people who look into the file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Omission {
    Truncated,
    UnknownEncoding,
    Corrupt,
    TooLarge,
    NotText,
    UnknownFormat,
}

/// Converts events for the file.
///
/// Cleans every piece on its own. Cleaning the finished line would also touch the field names of
/// the format, and a policy that forbids `source`, for example, would make it unreadable.
struct Scrubber<'a> {
    policy: &'a RedactionPolicy,
    other_text: bool,
}

impl Scrubber<'_> {
    fn event(&self, event: &CaptureEvent) -> Event {
        match event {
            CaptureEvent::Exchange(envelope) => Event::Exchange(Box::new(self.exchange(envelope))),
            CaptureEvent::Lost(loss) => Event::Lost(Loss {
                source: self.source(&loss.source),
                count: loss.count,
            }),
        }
    }

    fn exchange(&self, envelope: &CaptureEnvelope) -> Exchange {
        let ObservedExchange {
            request,
            response,
            started_at_ms,
            duration_ms,
            client: _,
        } = &envelope.exchange;
        Exchange {
            source: self.source(&envelope.source),
            started_at_ms: *started_at_ms,
            duration_ms: *duration_ms,
            request: Request {
                method: self.text(&request.method),
                host: self.text(&request.host),
                path: self.text(&request.path),
                query: request.query.as_deref().map(|query| self.text(query)),
                version: self.text(&request.version),
                headers: self.headers(&request.headers),
                body: self.body(&request.headers, &request.body),
            },
            result: match response {
                Ok(response) => ExchangeResult::Response(Response {
                    status: response.status,
                    headers: self.headers(&response.headers),
                    body: self.body(&response.headers, &response.body),
                }),
                Err(failure) => ExchangeResult::Failure(*failure),
            },
        }
    }

    fn source(&self, source: &SourceIdentity) -> SourceIdentity {
        let mut source = source.clone();
        source.listener_id = self.text(&source.listener_id);
        source.device_id = source.device_id.map(|id| self.text(&id));
        source.account_key = source.account_key.map(|key| self.text(&key));
        source
    }

    fn headers(&self, headers: &Headers) -> Headers {
        headers
            .fields()
            // Bodies are stored unpacked, so the headers about their packing would be wrong.
            .filter(|(name, _)| !self.policy.is_sensitive_key(name) && !is_transfer_header(name))
            .map(|(name, value)| (self.text(name), self.text(value)))
            .collect()
    }

    fn body(&self, headers: &Headers, body: &CapturedBody) -> Body {
        self.readable_body(headers, body)
            .unwrap_or_else(|reason| Body::Omitted {
                reason,
                bytes: body.bytes().len(),
            })
    }

    fn readable_body(&self, headers: &Headers, body: &CapturedBody) -> Result<Body, Omission> {
        let decoded = body
            .decode(headers.get("content-encoding"), MAX_RECORDED_BODY)
            .map_err(|error| match error {
                BodyError::Truncated => Omission::Truncated,
                BodyError::UnknownEncoding(_) | BodyError::TooManyEncodings => {
                    Omission::UnknownEncoding
                }
                BodyError::Corrupt(_) => Omission::Corrupt,
                BodyError::TooLarge => Omission::TooLarge,
            })?;
        let text = str::from_utf8(&decoded).map_err(|_| Omission::NotText)?;
        let json = self.policy.redact_json_text(text);
        if let Some(json) = json.and_then(|json| RawValue::from_string(json).ok()) {
            return Ok(Body::Json(json));
        }
        // Short binary data often happens to be valid text, but not without such characters.
        let is_binary = |c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r');
        if text.contains(is_binary) {
            Err(Omission::NotText)
        } else if text.is_empty() || self.other_text || is_form(headers) {
            Ok(Body::Text(self.text(text)))
        } else {
            Err(Omission::UnknownFormat)
        }
    }

    fn text(&self, text: &str) -> String {
        self.policy.redact_text(text)
    }
}

fn is_form(headers: &Headers) -> bool {
    let kind = headers.get("content-type").unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default();
    kind.trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

impl From<Event> for CaptureEvent {
    fn from(event: Event) -> Self {
        match event {
            Event::Exchange(exchange) => Self::Exchange(Box::new((*exchange).into())),
            Event::Lost(Loss { source, count }) => Self::Lost(CaptureLoss { source, count }),
        }
    }
}

impl From<Exchange> for CaptureEnvelope {
    fn from(exchange: Exchange) -> Self {
        let request = exchange.request;
        Self {
            source: exchange.source,
            exchange: ObservedExchange {
                request: ObservedRequest {
                    method: request.method,
                    host: request.host,
                    path: request.path,
                    query: request.query,
                    version: request.version,
                    headers: request.headers,
                    body: request.body.into(),
                },
                response: match exchange.result {
                    ExchangeResult::Response(response) => Ok(ObservedResponse {
                        status: response.status,
                        headers: response.headers,
                        body: response.body.into(),
                    }),
                    ExchangeResult::Failure(failure) => Err(failure),
                },
                started_at_ms: exchange.started_at_ms,
                duration_ms: exchange.duration_ms,
                client: None,
            },
        }
    }
}

impl From<Body> for CapturedBody {
    fn from(body: Body) -> Self {
        match body {
            Body::Json(json) => Self::complete(json.get()),
            Body::Text(text) => Self::complete(text),
            Body::Omitted { .. } => Self::truncated(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use adjkit_core::{PluginId, SourceKind};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::TempDir;

    use super::*;

    const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");

    fn source(sequence: u64) -> SourceIdentity {
        SourceIdentity {
            source_kind: SourceKind::AndroidListener,
            listener_id: "listener-1".to_owned(),
            plugin_id: Some(PluginId::new("example-plugin").unwrap()),
            device_id: Some("device-01".to_owned()),
            account_key: Some("acct-alpha".to_owned()),
            fencing_generation: Some(3),
            sequence,
        }
    }

    fn event(
        sequence: u64,
        request: ObservedRequest,
        response: Result<ObservedResponse, ExchangeFailure>,
    ) -> CaptureEvent {
        CaptureEvent::Exchange(Box::new(CaptureEnvelope {
            source: source(sequence),
            exchange: ObservedExchange {
                started_at_ms: 1_000 + sequence,
                duration_ms: 25,
                ..ObservedExchange::new(request, response)
            },
        }))
    }

    fn simple_event(sequence: u64) -> CaptureEvent {
        event(
            sequence,
            ObservedRequest::new("GET", "api.example.test", "/v1/items"),
            Ok(ObservedResponse::new(200, CapturedBody::complete("{}"))),
        )
    }

    fn read(path: &Path) -> (Vec<CaptureEvent>, u64) {
        let mut reader = SessionReader::open(path).unwrap();
        let events = reader.by_ref().map(Result::unwrap).collect();
        (events, reader.damaged_lines())
    }

    fn setup() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("recordings").join("session.jsonl");
        (dir, path)
    }

    #[test]
    fn a_recording_returns_the_same_events() {
        let (_dir, path) = setup();
        let mut request = ObservedRequest::new("POST", "api.example.test", "/v1/items");
        request.query = Some("page=2".to_owned());
        request.version = "HTTP/2.0".to_owned();
        request.headers = Headers::from_iter([("Accept", "a"), ("Accept", "b"), FORM]);
        request.body = CapturedBody::complete("name=J%C3%B6rg&kind=1");
        let mut response = ObservedResponse::new(
            201,
            CapturedBody::complete(r#"{"z":[1,2.5],"a":{"b":null}}"#),
        );
        response.headers = Headers::from_iter([("Content-Type", "application/json")]);
        let events = vec![
            event(1, request, Ok(response)),
            CaptureEvent::Lost(CaptureLoss {
                source: source(4),
                count: 3,
            }),
            event(
                5,
                ObservedRequest::new("GET", "api.example.test", "/"),
                Err(ExchangeFailure::Unreachable),
            ),
        ];

        // Two sessions in one file, like an application that was restarted.
        for part in events.chunks(2) {
            let mut recorder = SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
            for event in part {
                assert_eq!(recorder.record(event).unwrap(), RecordOutcome::Written);
            }
        }

        assert_eq!(read(&path), (events, 0));
    }

    #[test]
    fn nothing_private_reaches_the_file() {
        let (_dir, path) = setup();
        let policy = RedactionPolicy::standard()
            .with_deny_key_part("signature")
            .with_extra_secret_literal("SECRET-device");
        let mut request = ObservedRequest::new("POST", "api.example.test", "/v1/login");
        request.query = Some("page=2&access_token=SECRET".to_owned());
        request.headers = Headers::from_iter([
            ("Authorization", "Bearer SECRET"),
            ("Cookie", "id=SECRET"),
            ("X-Signature", "SECRET"),
            FORM,
        ]);
        request.body = CapturedBody::complete("user%5Bpassword%5D=SECRET&kind=1");
        let mut packed = GzEncoder::new(Vec::new(), Compression::fast());
        packed
            .write_all(b"{\n  \"items\": [{\"session_token\": \"SECRET\", \"count\": 7}]\n}")
            .unwrap();
        let mut response =
            ObservedResponse::new(200, CapturedBody::complete(packed.finish().unwrap()));
        response.headers =
            Headers::from_iter([("Set-Cookie", "id=SECRET"), ("Content-Encoding", "gzip")]);
        let mut event = event(1, request, Ok(response));
        let CaptureEvent::Exchange(envelope) = &mut event else {
            unreachable!()
        };
        envelope.source.device_id = Some("SECRET-device".to_owned());

        SessionRecorder::open(&path, policy.clone())
            .unwrap()
            .record(&event)
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        assert_eq!(text.lines().count(), 1);
        policy
            .scan_log_for_violations("recording", text.as_bytes())
            .unwrap();
        let (events, _) = read(&path);
        let [CaptureEvent::Exchange(envelope)] = events.as_slice() else {
            panic!("{events:?}");
        };
        let request = &envelope.exchange.request;
        assert_eq!(request.headers, Headers::from_iter([FORM]));
        assert_eq!(
            request.decoded_body().unwrap().as_ref(),
            b"user%5Bpassword%5D=[REDACTED]&kind=1"
        );
        let response = envelope.exchange.response.as_ref().unwrap();
        assert_eq!(response.headers, Headers::default());
        assert_eq!(
            response.decoded_body().unwrap().as_ref(),
            br#"{"items":[{"session_token":"[REDACTED]","count":7}]}"#
        );
    }

    #[test]
    fn bodies_that_cannot_be_cleaned_are_left_out() {
        let (_dir, path) = setup();
        let mut recorder = SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        let mut unknown = ObservedResponse::new(200, CapturedBody::complete("SECRET"));
        unknown.headers = Headers::from_iter([("Content-Encoding", "br")]);
        for response in [
            ObservedResponse::new(200, CapturedBody::truncated(r#"{"token":"SECRET"#)),
            ObservedResponse::new(200, CapturedBody::complete(b"\xff\xfeSECRET".as_slice())),
            ObservedResponse::new(200, CapturedBody::complete(b"\x0a\x06SECRET".as_slice())),
            ObservedResponse::new(200, CapturedBody::complete("<p>SECRET</p>")),
            unknown,
        ] {
            let request = ObservedRequest::new("GET", "api.example.test", "/");
            recorder.record(&event(1, request, Ok(response))).unwrap();
        }

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("SECRET"));
        for reason in [
            r#"{"reason":"truncated","bytes":16}"#,
            r#"{"reason":"not_text","bytes":8}"#,
            r#"{"reason":"unknown_format","bytes":13}"#,
            r#"{"reason":"unknown_encoding","bytes":6}"#,
        ] {
            assert!(text.contains(reason), "{text}");
        }
        for event in read(&path).0 {
            let CaptureEvent::Exchange(envelope) = event else {
                panic!("{event:?}");
            };
            let response = envelope.exchange.response.unwrap();
            assert_eq!(response.decoded_body(), Err(BodyError::Truncated));
        }
    }

    #[test]
    fn other_text_is_recorded_only_on_request() {
        let (_dir, path) = setup();
        let open = || SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        let page = |sequence| {
            let page = CapturedBody::complete("<p>Hello\tyou</p>\r\n");
            event(
                sequence,
                ObservedRequest::new("GET", "www.example.test", "/"),
                Ok(ObservedResponse::new(200, page)),
            )
        };
        open().record(&page(1)).unwrap();
        open().with_other_text().record(&page(2)).unwrap();
        let (events, _) = read(&path);
        assert_ne!(events[0], page(1));
        assert_eq!(events[1], page(2));
    }

    #[test]
    fn huge_bodies_are_left_out() {
        let (_dir, path) = setup();
        let mut recorder = SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        let mut packed = GzEncoder::new(Vec::new(), Compression::fast());
        packed
            .write_all(&vec![b' '; MAX_RECORDED_BODY + 1])
            .unwrap();
        let body = CapturedBody::complete(packed.finish().unwrap());
        let response = ObservedResponse::new(200, body);
        assert!(response.decoded_body().is_ok(), "the application gets it");
        let request = ObservedRequest::new("GET", "api.example.test", "/");
        recorder.record(&event(1, request, Ok(response))).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#"{"reason":"too_large","#), "{text}");
    }

    #[test]
    fn a_crash_in_the_middle_of_a_line_costs_only_that_line() {
        let (_dir, path) = setup();
        let mut recorder = SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        recorder.record(&simple_event(1)).unwrap();
        recorder.record(&simple_event(2)).unwrap();
        drop(recorder);
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 40);
        // After a power failure, files can end in zeros.
        bytes.extend([0; 8]);
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read(&path), (vec![simple_event(1)], 1));

        let mut recorder = SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        recorder.record(&simple_event(3)).unwrap();
        assert_eq!(read(&path), (vec![simple_event(1), simple_event(3)], 1));
    }

    #[test]
    fn a_full_recording_ends_for_good() {
        let (_dir, path) = setup();
        let open = || SessionRecorder::open(&path, RedactionPolicy::standard()).unwrap();
        open().record(&simple_event(1)).unwrap();
        let len = fs::metadata(&path).unwrap().len();

        let mut recorder = open().with_max_bytes(2 * len);
        let mut large = ObservedRequest::new("GET", "api.example.test", "/");
        large.body = CapturedBody::complete(format!("[\"{}\"]", "x".repeat(1_000)));
        assert_eq!(
            recorder
                .record(&event(2, large, Err(ExchangeFailure::Abandoned)))
                .unwrap(),
            RecordOutcome::LimitReached
        );
        assert_eq!(
            recorder.record(&simple_event(3)).unwrap(),
            RecordOutcome::LimitReached,
            "it would fit, but hide the gap"
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), len);

        let mut recorder = open().with_max_bytes(2 * len);
        assert_eq!(
            recorder.record(&simple_event(4)).unwrap(),
            RecordOutcome::Written,
            "the limit itself is still allowed"
        );
    }

    #[test]
    fn newer_recordings_are_refused_instead_of_skipped() {
        let (_dir, path) = setup();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\"v\":2,\"event\":{\"something\":{}}}\n").unwrap();
        let mut reader = SessionReader::open(&path).unwrap();
        assert!(matches!(
            reader.next(),
            Some(Err(RecordError::UnknownVersion(2)))
        ));
        assert!(reader.next().is_none());
        assert_eq!(reader.damaged_lines(), 0);
    }
}
