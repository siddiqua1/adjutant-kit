//! Requests to the release server.

use std::error::Error as _;
use std::ops::Deref;
use std::path::Path;
use std::time::Duration;

use adjkit_core::is_secure_url;
use reqwest::redirect::Policy;
use reqwest::{RequestBuilder, Response};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use super::{DownloadProgress, UpdateError};
use crate::{Artifact, Hasher, ReleaseError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connection may be silent. Slow downloads are fine as long as something arrives.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(30);
/// Limit for answers that are read into memory, which are small.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone)]
pub(super) struct Http {
    client: reqwest::Client,
}

impl Http {
    pub(super) fn new(user_agent: &str) -> Result<Self, UpdateError> {
        let client = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(SILENCE_TIMEOUT)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() > MAX_REDIRECTS {
                    attempt.error("too many redirects")
                } else if is_secure_url(attempt.url().as_str()) {
                    attempt.follow()
                } else {
                    attempt.error("it leads to an address without encryption")
                }
            }))
            // The address of the release server is nobody else's business.
            .referer(false)
            // The proxy of the system may be this very application.
            .no_proxy()
            // Checksums belong to the bytes on the server, so nothing may change them on the way.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .map_err(network_error)?;
        Ok(Self { client })
    }

    /// Fetches a small answer into memory.
    pub(super) async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        stop: &CancellationToken,
    ) -> Result<Vec<u8>, UpdateError> {
        let request = self.client.get(url).timeout(ANSWER_TIMEOUT);
        let mut response = send(request, stop).await?;
        let mut body = Vec::new();
        while let Some(chunk) = next_chunk(&mut response, stop).await? {
            if body.len() + chunk.len() > max_bytes {
                return Err(UpdateError::AnswerTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Downloads a file to a new file at `path`. Succeeds only if it is the promised one.
    pub(super) async fn download(
        &self,
        url: &str,
        artifact: &Artifact,
        path: &Path,
        stop: &CancellationToken,
        mut on_progress: impl FnMut(DownloadProgress),
    ) -> Result<(), UpdateError> {
        let expected = artifact.size_bytes;
        let check_size = |actual| {
            Err(UpdateError::from(ReleaseError::WrongSize {
                expected,
                actual,
            }))
        };
        let mut response = send(self.client.get(url), stop).await?;
        if let Some(actual) = response.content_length()
            && actual != expected
        {
            return check_size(actual);
        }

        let mut file = tokio::fs::File::create_new(path)
            .await
            .map_err(ReleaseError::io(path))?;
        let mut hasher = Hasher::new();
        while let Some(chunk) = next_chunk(&mut response, stop).await? {
            hasher.update(&chunk);
            // An endless answer must not fill the disk.
            if hasher.size_bytes() > expected {
                return check_size(hasher.size_bytes());
            }
            file.write_all(&chunk)
                .await
                .map_err(ReleaseError::io(path))?;
            on_progress(DownloadProgress {
                done_bytes: hasher.size_bytes(),
                total_bytes: expected,
            });
        }
        artifact.verify(&hasher.finish())?;
        // Only `flush` tells whether the last bytes were written.
        file.flush().await.map_err(ReleaseError::io(path))?;
        file.sync_all().await.map_err(ReleaseError::io(path))?;
        Ok(())
    }
}

async fn send(request: RequestBuilder, stop: &CancellationToken) -> Result<Response, UpdateError> {
    let response = stop
        .run_until_cancelled(request.send())
        .await
        .ok_or(UpdateError::Cancelled)?
        .map_err(network_error)?;
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(UpdateError::Server(response.status()))
    }
}

async fn next_chunk(
    response: &mut Response,
    stop: &CancellationToken,
) -> Result<Option<impl Deref<Target = [u8]> + use<>>, UpdateError> {
    stop.run_until_cancelled(response.chunk())
        .await
        .ok_or(UpdateError::Cancelled)?
        .map_err(network_error)
}

fn network_error(error: reqwest::Error) -> UpdateError {
    // The address may be private to the operator of the server.
    let error = error.without_url();
    // Only the innermost error says something useful, such as "connection refused".
    let mut reason = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        reason = inner.to_string();
        source = inner.source();
    }
    UpdateError::Network(reason)
}
