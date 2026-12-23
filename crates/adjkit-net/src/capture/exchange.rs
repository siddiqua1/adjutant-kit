use std::borrow::Cow;
use std::fmt;
use std::net::SocketAddr;

use adjkit_core::time::now_epoch_millis;
use serde::{Deserialize, Serialize};

use super::body::{BodyError, CapturedBody, MAX_DECODED_BODY};

/// Returns whether a header describes how the body was packed for the transfer.
pub(crate) fn is_transfer_header(name: &str) -> bool {
    ["content-encoding", "content-length", "transfer-encoding"]
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

/// One request and what came back for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedExchange {
    /// The request.
    pub request: ObservedRequest,
    /// The response, or why there is none.
    pub response: Result<ObservedResponse, ExchangeFailure>,
    /// When the request arrived, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// Time from the request to the last byte of the response, in milliseconds.
    pub duration_ms: u64,
    /// Address of the client. All exchanges of one connection have the same.
    pub client: Option<SocketAddr>,
}

impl ObservedExchange {
    /// Creates an exchange that happens now, from an unknown client.
    #[must_use]
    pub fn new(
        request: ObservedRequest,
        response: Result<ObservedResponse, ExchangeFailure>,
    ) -> Self {
        Self {
            request,
            response,
            started_at_ms: now_epoch_millis(),
            duration_ms: 0,
            client: None,
        }
    }

    /// Returns about how much memory this uses.
    pub(super) fn size(&self) -> usize {
        let request = &self.request;
        let mut size = size_of::<Self>()
            + request.path.len()
            + request.query.as_ref().map_or(0, String::len)
            + request.headers.size()
            + request.body.memory();
        if let Ok(response) = &self.response {
            size += response.headers.size() + response.body.memory();
        }
        size
    }
}

/// The request of an [`ObservedExchange`].
#[derive(Clone, PartialEq, Eq)]
pub struct ObservedRequest {
    /// Method, for example `GET`.
    pub method: String,
    /// Host name in lowercase, without the port.
    pub host: String,
    /// Path without the query.
    pub path: String,
    /// Query without the question mark.
    pub query: Option<String>,
    /// Protocol version, for example `HTTP/1.1`. Empty when unknown.
    pub version: String,
    /// Header fields.
    pub headers: Headers,
    /// Body as it was sent.
    pub body: CapturedBody,
}

impl ObservedRequest {
    /// Creates a request without query, headers, and body.
    #[must_use]
    pub fn new(
        method: impl Into<String>,
        host: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            method: method.into(),
            host: host.into(),
            path: path.into(),
            query: None,
            version: String::new(),
            headers: Headers::default(),
            body: CapturedBody::default(),
        }
    }

    /// Returns the body with its content encoding undone.
    pub fn decoded_body(&self) -> Result<Cow<'_, [u8]>, BodyError> {
        let encodings = self.headers.get("content-encoding");
        self.body.decode(encodings, MAX_DECODED_BODY)
    }

    /// Replaces the body, for example with the readable form of a private format.
    ///
    /// Also drops the headers that describe how the old body was packed.
    pub fn replace_body(&mut self, bytes: impl Into<Vec<u8>>) {
        self.headers.drop_transfer_headers();
        self.body = CapturedBody::complete(bytes);
    }
}

impl fmt::Debug for ObservedRequest {
    /// Leaves out the query, because it often contains private values.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ObservedRequest")
            .field("method", &self.method)
            .field("host", &self.host)
            .field("path", &self.path)
            .field("version", &self.version)
            .field("headers", &self.headers)
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

/// The response of an [`ObservedExchange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedResponse {
    /// Status code.
    pub status: u16,
    /// Header fields.
    pub headers: Headers,
    /// Body as it was sent.
    pub body: CapturedBody,
}

impl ObservedResponse {
    /// Creates a response without headers.
    #[must_use]
    pub fn new(status: u16, body: CapturedBody) -> Self {
        Self {
            status,
            headers: Headers::default(),
            body,
        }
    }

    /// Returns the body with its content encoding undone.
    pub fn decoded_body(&self) -> Result<Cow<'_, [u8]>, BodyError> {
        let encodings = self.headers.get("content-encoding");
        self.body.decode(encodings, MAX_DECODED_BODY)
    }

    /// Replaces the body, for example with the readable form of a private format.
    ///
    /// Also drops the headers that describe how the old body was packed.
    pub fn replace_body(&mut self, bytes: impl Into<Vec<u8>>) {
        self.headers.drop_transfer_headers();
        self.body = CapturedBody::complete(bytes);
    }
}

/// Why a request has no response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum ExchangeFailure {
    /// The server never got the request: no connection could be made, or its certificate was not
    /// accepted.
    #[error("the server could not be reached")]
    Unreachable,
    /// The connection broke before a usable response arrived. The server may have acted on the
    /// request.
    #[error("the server did not answer properly")]
    Interrupted,
    /// The client left or the proxy stopped before the response arrived. The server may have
    /// acted on the request.
    #[error("the request was abandoned before the response arrived")]
    Abandoned,
}

/// Header fields in the order they were sent.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// Returns the first value of a field. Upper and lower case are the same.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    /// Returns all fields as pairs of name and value.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    fn drop_transfer_headers(&mut self) {
        self.0.retain(|(name, _)| !is_transfer_header(name));
    }

    fn size(&self) -> usize {
        self.fields()
            .map(|(name, value)| size_of::<(String, String)>() + name.len() + value.len())
            .sum()
    }
}

impl<N: Into<String>, V: Into<String>> FromIterator<(N, V)> for Headers {
    fn from_iter<I: IntoIterator<Item = (N, V)>>(fields: I) -> Self {
        Self(
            fields
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        )
    }
}

impl fmt::Debug for Headers {
    /// Shows the names only, because values can be credentials.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_list()
            .entries(self.fields().map(|(name, _)| name))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_shows_nothing_private() {
        let mut request = ObservedRequest::new("POST", "api.example.test", "/v1/login");
        request.query = Some("token=query-secret".to_owned());
        request.headers = Headers::from_iter([("Authorization", "header-secret")]);
        request.body = CapturedBody::complete("body-secret");
        let response = ObservedResponse::new(200, CapturedBody::complete("answer-secret"));

        let text = format!("{:?}", ObservedExchange::new(request, Ok(response)));

        assert!(text.contains("/v1/login") && text.contains("Authorization"));
        assert!(!text.contains("secret"), "{text}");
    }

    #[test]
    fn a_replaced_body_is_not_unpacked_again() {
        let mut response = ObservedResponse::new(200, CapturedBody::truncated("packed"));
        response.headers =
            Headers::from_iter([("Content-Encoding", "br"), ("Content-Type", "x/private")]);
        assert_eq!(response.decoded_body(), Err(BodyError::Truncated));

        response.replace_body("{}");

        assert_eq!(response.decoded_body().unwrap().as_ref(), b"{}");
        assert_eq!(response.headers.get("content-type"), Some("x/private"));
        assert_eq!(response.headers.get("content-encoding"), None);
    }
}
