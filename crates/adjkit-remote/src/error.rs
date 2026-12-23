//! What can go wrong, at the start and with a request.

use std::fmt;
use std::io;
use std::path::PathBuf;

use adjkit_release::ReleaseError;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// The server cannot start.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// The configuration is malformed.
    #[error("the configuration is malformed: {0}")]
    Config(serde_json::Error),
    /// A setting makes no sense. Contains its path.
    #[error("the configuration has no valid `{0}`")]
    InvalidSetting(String),
    /// A secret is missing.
    #[error("cannot read the secret for `{setting}`: {reason}")]
    Secret {
        /// Setting that says where the secret is.
        setting: String,
        /// What went wrong.
        reason: String,
    },
    /// A file or folder could not be read or written.
    #[error("cannot use `{}`: {source}", .path.display())]
    Io {
        /// The file or folder.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// The stored release was not signed with the key of the server. Contains the application.
    #[error(
        "the release of `{0}` is not signed with its key; after a change of keys, sign it again \
         with `adjkit-remote sign-again`"
    )]
    OtherKey(String),
    /// There is no release to sign. Contains the application.
    #[error("there is no release of `{0}`")]
    NoRelease(String),
    /// Something is wrong with a key or a release.
    #[error(transparent)]
    Release(#[from] ReleaseError),
}

impl RemoteError {
    /// Adds the path to an I/O error.
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}

/// Tells a client why its request failed, as `{"error": "…"}`.
#[derive(Debug)]
pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// The request is well-formed but contains something that does not work.
    pub(crate) fn unusable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    /// Something is wrong with the server. Only its log says what, because the reason contains
    /// paths.
    pub(crate) fn internal(error: impl fmt::Display) -> Self {
        tracing::error!(%error, "a request failed");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "something went wrong")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

/// Runs work that blocks on a thread for that.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let result = tokio::task::spawn_blocking(work).await;
    result.unwrap_or_else(|error| Err(ApiError::internal(error)))
}
