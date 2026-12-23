use std::borrow::Cow;
use std::fmt;
use std::io::{self, Read};

use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};

/// Largest body that [`ObservedRequest::decoded_body`](super::ObservedRequest::decoded_body) and
/// [`ObservedResponse::decoded_body`](super::ObservedResponse::decoded_body) unpack, in bytes.
///
/// A few kilobytes of compressed data can unpack to gigabytes, so there has to be a limit.
pub const MAX_DECODED_BODY: usize = 64 * 1024 * 1024;

/// Nobody packs a body more often than twice. Without a limit, a long list of encodings could
/// keep a processor busy for minutes.
const MAX_ENCODINGS: usize = 3;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Why a captured body cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BodyError {
    /// The body was larger than the capture limit, or its transfer broke off.
    #[error("only the beginning of the body was captured")]
    Truncated,
    /// The body is packed in a way this crate cannot unpack.
    #[error("unknown content encoding `{0}`")]
    UnknownEncoding(String),
    /// The body claims to be packed many times over.
    #[error("the body has too many content encodings")]
    TooManyEncodings,
    /// The body is damaged.
    #[error("the body is not valid {0} data")]
    Corrupt(&'static str),
    /// The unpacked body would be larger than [`MAX_DECODED_BODY`].
    #[error("the unpacked body is too large")]
    TooLarge,
}

/// The body of a request or response as it was sent, so possibly still compressed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CapturedBody {
    bytes: Vec<u8>,
    truncated: bool,
}

impl CapturedBody {
    /// Creates a body that was captured from start to end.
    #[must_use]
    pub fn complete(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: bytes.into(),
            truncated: false,
        }
    }

    /// Creates a body of which only the beginning is known.
    #[must_use]
    pub fn truncated(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: bytes.into(),
            truncated: true,
        }
    }

    /// Returns the bytes as they were sent. Check [`Self::is_truncated`] before relying on them.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns whether the end of the body is missing.
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Returns how much memory this uses. A body that grew piece by piece takes up to twice its
    /// length.
    pub(super) fn memory(&self) -> usize {
        self.bytes.capacity()
    }

    /// Undoes the given content encodings, unless the result is larger than `limit`.
    pub(crate) fn decode(
        &self,
        encodings: Option<&str>,
        limit: usize,
    ) -> Result<Cow<'_, [u8]>, BodyError> {
        if self.truncated {
            return Err(BodyError::Truncated);
        }
        unpack(&self.bytes, encodings, limit)
    }
}

impl fmt::Debug for CapturedBody {
    /// Shows the size only, because bodies are private.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CapturedBody")
            .field("len", &self.bytes.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

fn unpack<'a>(
    bytes: &'a [u8],
    encodings: Option<&str>,
    limit: usize,
) -> Result<Cow<'a, [u8]>, BodyError> {
    let Some(encodings) = encodings else {
        // Some clients send gzip data without saying so. A body that only looks like gzip by
        // chance is returned as it is.
        return match gunzip(bytes, limit) {
            Err(BodyError::Corrupt(_)) => Ok(bytes.into()),
            result => result,
        };
    };
    if encodings.split(',').count() > MAX_ENCODINGS {
        return Err(BodyError::TooManyEncodings);
    }
    let mut data = Cow::Borrowed(bytes);
    // Encodings are listed in the order they were applied, so the last one comes off first.
    for encoding in encodings.rsplit(',').map(str::trim) {
        let unpacked = match encoding.to_ascii_lowercase().as_str() {
            "" | "identity" => continue,
            "gzip" | "x-gzip" => gunzip(&data, limit)?.into_owned(),
            "deflate" => inflate(&data, limit)?,
            other => return Err(BodyError::UnknownEncoding(other.to_owned())),
        };
        data = Cow::Owned(unpacked);
    }
    Ok(data)
}

/// Returns data without the gzip magic unchanged, because some programs on the way unpack a body
/// but leave its header.
fn gunzip(data: &[u8], limit: usize) -> Result<Cow<'_, [u8]>, BodyError> {
    if !data.starts_with(&GZIP_MAGIC) {
        return Ok(data.into());
    }
    read_limited(MultiGzDecoder::new(data), limit)?
        .map(Cow::Owned)
        .map_err(|_| BodyError::Corrupt("gzip"))
}

/// The standard says zlib, but some servers send the bare deflate stream.
fn inflate(data: &[u8], limit: usize) -> Result<Vec<u8>, BodyError> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    match read_limited(ZlibDecoder::new(data), limit)? {
        Ok(unpacked) => Ok(unpacked),
        Err(_) => read_limited(DeflateDecoder::new(data), limit)?
            .map_err(|_| BodyError::Corrupt("deflate")),
    }
}

/// The outer error means that `limit` was passed, the inner one that the data is damaged.
fn read_limited(source: impl Read, limit: usize) -> Result<io::Result<Vec<u8>>, BodyError> {
    let mut unpacked = Vec::new();
    let limit_and_one = u64::try_from(limit).map_or(u64::MAX, |limit| limit.saturating_add(1));
    let result = source.take(limit_and_one).read_to_end(&mut unpacked);
    if unpacked.len() > limit {
        return Err(BodyError::TooLarge);
    }
    Ok(result.map(|_| unpacked))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};

    use super::*;

    const TEXT: &[u8] = b"{\"items\":[1,2,3]}";

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn unpacked(bytes: &[u8], encodings: Option<&str>) -> Result<Vec<u8>, BodyError> {
        unpack(bytes, encodings, 1_000).map(Cow::into_owned)
    }

    #[test]
    fn named_encodings_are_undone() {
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
        zlib.write_all(TEXT).unwrap();
        let mut raw = DeflateEncoder::new(Vec::new(), Compression::fast());
        raw.write_all(TEXT).unwrap();
        let zlib = zlib.finish().unwrap();

        assert_eq!(unpacked(TEXT, Some("identity")).unwrap(), TEXT);
        assert_eq!(unpacked(&gzip(TEXT), Some("GZIP")).unwrap(), TEXT);
        assert_eq!(unpacked(&zlib, Some("deflate")).unwrap(), TEXT);
        assert_eq!(
            unpacked(&raw.finish().unwrap(), Some("deflate")).unwrap(),
            TEXT
        );
        assert_eq!(unpacked(&gzip(&zlib), Some("deflate, gzip")).unwrap(), TEXT);
    }

    #[test]
    fn gzip_is_found_without_a_header() {
        assert_eq!(unpacked(&gzip(TEXT), None).unwrap(), TEXT);
        assert_eq!(unpacked(TEXT, None).unwrap(), TEXT);

        let only_looks_like_gzip = [0x1f, 0x8b, 0, 1, 2];
        assert_eq!(
            unpacked(&only_looks_like_gzip, None).unwrap(),
            only_looks_like_gzip
        );
    }

    #[test]
    fn a_body_that_was_unpacked_on_the_way_is_accepted() {
        assert_eq!(unpacked(TEXT, Some("gzip")).unwrap(), TEXT);
        assert_eq!(unpacked(b"", Some("gzip")).unwrap(), b"");
        assert_eq!(unpacked(b"", Some("deflate")).unwrap(), b"");
    }

    #[test]
    fn data_in_a_second_gzip_member_is_not_lost() {
        let mut two_members = gzip(b"first ");
        two_members.extend(gzip(b"second"));
        assert_eq!(
            unpacked(&two_members, Some("gzip")).unwrap(),
            b"first second"
        );
    }

    #[test]
    fn small_input_cannot_fill_the_memory() {
        let bomb = gzip(&vec![0; 100_000]);
        assert!(bomb.len() < 1_000);
        assert_eq!(unpacked(&bomb, Some("gzip")), Err(BodyError::TooLarge));
        assert_eq!(unpacked(&bomb, None), Err(BodyError::TooLarge));
        assert_eq!(
            unpacked(&gzip(&[0; 1_000]), Some("gzip")).unwrap().len(),
            1_000
        );
    }

    #[test]
    fn unusable_bodies_are_errors() {
        let mut damaged = gzip(TEXT);
        damaged.truncate(damaged.len() / 2);
        assert_eq!(
            unpacked(&damaged, Some("gzip")),
            Err(BodyError::Corrupt("gzip"))
        );
        assert_eq!(
            unpacked(b"\xff\xff\xff", Some("deflate")),
            Err(BodyError::Corrupt("deflate"))
        );
        assert_eq!(
            unpacked(TEXT, Some("br")),
            Err(BodyError::UnknownEncoding("br".to_owned()))
        );
        assert_eq!(
            unpacked(TEXT, Some("identity, identity, identity, identity")),
            Err(BodyError::TooManyEncodings)
        );
        assert_eq!(
            CapturedBody::truncated(TEXT).decode(None, 1_000),
            Err(BodyError::Truncated)
        );
    }
}
