//! Requests about releases.

use std::collections::BTreeMap;
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adjkit_release::{Advisory, Artifact, Checksum, Hasher, is_file_name};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION,
    USER_AGENT, VARY, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use tokio::fs::File;
use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;
use tokio_util::io::ReaderStream;

use super::{Release, ReleaseStore};
use crate::error::{ApiError, blocking};

/// Applications ask once an hour, so a cache in between makes hardly any difference to them.
const CACHE_RELEASE: HeaderValue = HeaderValue::from_static("public, max-age=60");
const CACHE_DOWNLOAD: HeaderValue = HeaderValue::from_static("public, max-age=300");
/// Files never change under the same name.
const CACHE_FILE: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");
/// Keeps a mistake from filling the disk.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const FILE_CHUNK_BYTES: usize = 64 * 1024;
/// How long an upload may pause.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn routes(store: ReleaseStore, admin_token: Option<AdminToken>) -> Router {
    let mut router = Router::new()
        .route("/manifest.json", get(manifest))
        .route("/status", get(status))
        .route("/packs/{file}", get(file))
        .route("/download/{platform}", get(download));
    if let Some(token) = admin_token {
        let admin = Router::new()
            .route("/files/{file}", put(upload))
            .route("/publish", post(publish))
            .route("/advisories", put(set_advisories))
            .route_layer(middleware::from_fn_with_state(Arc::new(token), check_token));
        router = router.nest("/admin", admin);
    }
    router.with_state(Arc::new(store))
}

/// The password for the admin routes of an application. Only its checksum stays in memory.
pub(crate) struct AdminToken {
    app_id: String,
    sha256: String,
}

impl AdminToken {
    pub(crate) fn new(app_id: &str, token: &str) -> Self {
        Self {
            app_id: app_id.to_owned(),
            sha256: Checksum::of_bytes(token.as_bytes()).sha256,
        }
    }

    fn is(&self, token: &str) -> bool {
        let given = Checksum::of_bytes(token.as_bytes()).sha256;
        // Takes the same time for every token, so that nobody can guess one piece by piece.
        given.as_bytes().ct_eq(self.sha256.as_bytes()).into()
    }
}

async fn check_token(
    State(token): State<Arc<AdminToken>>,
    request: Request,
    next: Next,
) -> Response {
    let header = request.headers().get(AUTHORIZATION);
    let given = header
        .and_then(|header| header.to_str().ok()?.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"));
    if given.is_some_and(|(_, given)| token.is(given.trim())) {
        return next.run(request).await;
    }
    tracing::warn!(
        app_id = token.app_id,
        "refused an admin request without the right token"
    );
    let error = ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong token");
    ([(WWW_AUTHENTICATE, "Bearer")], error).into_response()
}

fn current(store: &ReleaseStore) -> Result<Arc<Release>, ApiError> {
    let release = store.current();
    release.ok_or_else(|| ApiError::not_found("nothing was published yet"))
}

async fn manifest(State(store): State<Arc<ReleaseStore>>) -> Result<Response, ApiError> {
    let release = current(&store)?;
    let headers = [
        (CONTENT_TYPE, HeaderValue::from_static("application/json")),
        (CACHE_CONTROL, CACHE_RELEASE),
    ];
    Ok((headers, release.signed.clone()).into_response())
}

/// The same as the manifest, but easy to read.
async fn status(State(store): State<Arc<ReleaseStore>>) -> Response {
    let release = store.current();
    let status = json!({
        "app_id": store.app_id,
        "public_key": store.public_key().map(|key| key.to_string()),
        "release": release.as_ref().map(|release| &release.manifest),
    });
    ([(CACHE_CONTROL, CACHE_RELEASE)], Json(status)).into_response()
}

async fn file(
    State(store): State<Arc<ReleaseStore>>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let mut response = send_file(&store, &name).await?;
    response.headers_mut().insert(CACHE_CONTROL, CACHE_FILE);
    Ok(response)
}

async fn download(
    State(store): State<Arc<ReleaseStore>>,
    Path(platform): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let release = current(&store)?;
    let downloads = &release.manifest.downloads;
    let is_latest = platform == "latest";
    let artifact = if is_latest {
        let user_agent = headers.get(USER_AGENT);
        best_download(downloads, user_agent.and_then(|name| name.to_str().ok()))
    } else {
        downloads.get(&platform)
    };
    let Some(artifact) = artifact else {
        let platforms: Vec<&str> = downloads.keys().map(String::as_str).collect();
        let platforms = platforms.join(", ");
        return Err(ApiError::not_found(format!("choose one of [{platforms}]")));
    };
    let mut response = if let Some(url) = &artifact.url {
        let url = HeaderValue::from_str(url).map_err(ApiError::internal)?;
        (StatusCode::FOUND, [(LOCATION, url)]).into_response()
    } else {
        let mut response = send_file(&store, &artifact.file_name).await?;
        let name = format!("attachment; filename=\"{}\"", artifact.file_name);
        let name = HeaderValue::from_str(&name).map_err(ApiError::internal)?;
        response.headers_mut().insert(CONTENT_DISPOSITION, name);
        response
    };
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, CACHE_DOWNLOAD);
    if is_latest {
        headers.insert(VARY, HeaderValue::from_static("user-agent"));
    }
    Ok(response)
}

/// Chooses the download for a browser that says what system it runs on.
fn best_download<'a>(
    downloads: &'a BTreeMap<String, Artifact>,
    user_agent: Option<&str>,
) -> Option<&'a Artifact> {
    if downloads.len() == 1 {
        return downloads.values().next();
    }
    let user_agent = user_agent?;
    // Phones also call themselves "Linux" or "like Mac OS X".
    if ["Android", "iPhone", "iPad"]
        .iter()
        .any(|name| user_agent.contains(name))
    {
        return None;
    }
    let systems = [
        ("Windows", "windows-"),
        ("Mac OS X", "macos-"),
        ("Linux", "linux-"),
    ];
    let (_, prefix) = systems.iter().find(|(name, _)| user_agent.contains(name))?;
    let mut fitting = downloads
        .iter()
        .filter(|(platform, _)| platform.starts_with(prefix));
    // Browsers do not tell the kind of processor. Most computers can run this one.
    let common = fitting
        .clone()
        .find(|(platform, _)| platform.ends_with("-x86_64"));
    common
        .or_else(|| fitting.next())
        .map(|(_, artifact)| artifact)
}

async fn send_file(store: &ReleaseStore, name: &str) -> Result<Response, ApiError> {
    let not_found = || ApiError::not_found("there is no such file");
    if !is_file_name(name) {
        return Err(not_found());
    }
    let file = File::open(store.file(name))
        .await
        .map_err(|_| not_found())?;
    let metadata = file.metadata().await.map_err(ApiError::internal)?;
    if !metadata.is_file() {
        return Err(not_found());
    }
    let headers = [
        (
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (CONTENT_LENGTH, metadata.len().into()),
        (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    ];
    let body = Body::from_stream(ReaderStream::with_capacity(file, FILE_CHUNK_BYTES));
    Ok((headers, body).into_response())
}

/// Stores the body of the request as a file and returns its description for [`publish`].
async fn upload(
    State(store): State<Arc<ReleaseStore>>,
    Path(name): Path<String>,
    body: Body,
) -> Result<Json<Artifact>, ApiError> {
    if !is_file_name(&name) {
        return Err(ApiError::unusable(
            "file names have up to 128 letters, digits, dots, dashes, or underscores",
        ));
    }
    let upload = Upload(store.upload_path());
    let checksum = write_file(body, &upload.0, MAX_FILE_BYTES).await?;
    let artifact = Artifact::new(name, &checksum);
    blocking(move || {
        store.accept_upload(&upload.0, &artifact)?;
        Ok(Json(artifact))
    })
    .await
}

/// Writes the body of a request to a new file.
async fn write_file(body: Body, path: &FilePath, max_bytes: u64) -> Result<Checksum, ApiError> {
    let mut file = File::create_new(path).await.map_err(ApiError::internal)?;
    let mut hasher = Hasher::new();
    let mut chunks = body.into_data_stream();
    loop {
        let chunk = timeout(SILENCE_TIMEOUT, chunks.next()).await;
        let chunk = chunk.map_err(|_| {
            ApiError::new(StatusCode::REQUEST_TIMEOUT, "the upload does not continue")
        })?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "the upload was interrupted"))?;
        hasher.update(&chunk);
        if hasher.size_bytes() > max_bytes {
            let message = format!("files can have up to {max_bytes} bytes");
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, message));
        }
        file.write_all(&chunk).await.map_err(ApiError::internal)?;
    }
    // Only `flush` tells whether the last bytes were written.
    file.flush().await.map_err(ApiError::internal)?;
    file.sync_all().await.map_err(ApiError::internal)?;
    // Windows cannot rename an open file.
    drop(file.into_std().await);
    Ok(hasher.finish())
}

async fn publish(
    State(store): State<Arc<ReleaseStore>>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let change = parse(&body)?;
    let release = blocking(move || store.publish(change)).await?;
    Ok(Json(&release.manifest).into_response())
}

async fn set_advisories(
    State(store): State<Arc<ReleaseStore>>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let advisories = parse_advisories(&body)?;
    let release = blocking(move || store.set_advisories(advisories)).await?;
    Ok(Json(&release.manifest).into_response())
}

/// Reads JSON without insisting on a content type, which is easily forgotten on the command line.
fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|error| {
        ApiError::new(StatusCode::BAD_REQUEST, format!("invalid request: {error}"))
    })
}

/// Reads advisories and refuses fields that do not exist.
///
/// Applications ignore such fields, so an advisory with a typing error in a condition would reach
/// people who have nothing to do with it.
fn parse_advisories(body: &[u8]) -> Result<Vec<Advisory>, ApiError> {
    let advisories: Vec<Advisory> = parse(body)?;
    let known = serde_json::to_value(&advisories).map_err(ApiError::internal)?;
    if let Some(name) = unknown_field(&parse(body)?, &known) {
        let message = format!("invalid request: unknown field `{name}`");
        return Err(ApiError::new(StatusCode::BAD_REQUEST, message));
    }
    Ok(advisories)
}

/// Finds a field in `given` that is missing in `known`, which was made from the same text.
fn unknown_field<'a>(given: &'a Value, known: &Value) -> Option<&'a str> {
    match given {
        Value::Object(fields) => fields.iter().find_map(|(name, value)| {
            // Empty fields are left out when a known value is written.
            let is_empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
            match known.get(name) {
                Some(known) => unknown_field(value, known),
                None if is_empty => None,
                None => Some(name.as_str()),
            }
        }),
        Value::Array(values) => {
            let mut pairs = values.iter().zip(known.as_array()?);
            pairs.find_map(|(value, known)| unknown_field(value, known))
        }
        _ => None,
    }
}

/// An unfinished file. It is deleted unless it was moved away in the meantime.
struct Upload(PathBuf);

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures_util::stream;

    use super::*;

    fn body(chunks: &[Result<&'static str, ()>]) -> Body {
        let chunks: Vec<_> = chunks
            .iter()
            .map(|chunk| chunk.map_err(|()| io::Error::other("interrupted")))
            .collect();
        Body::from_stream(stream::iter(chunks))
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_have_to_be_complete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("complete");
        let checksum = write_file(body(&[Ok("ab"), Ok("c")]), &path, 3).await;
        assert_eq!(checksum.expect("fits"), Checksum::of_bytes(b"abc"));
        assert_eq!(std::fs::read(&path).expect("read"), b"abc");

        let silent = stream::iter([Ok::<_, io::Error>("ab")]).chain(stream::pending());
        let bad = [
            (body(&[Ok("ab"), Ok("cd")]), StatusCode::PAYLOAD_TOO_LARGE),
            (body(&[Ok("ab"), Err(())]), StatusCode::BAD_REQUEST),
            (Body::from_stream(silent), StatusCode::REQUEST_TIMEOUT),
        ];
        for (id, (body, expected)) in bad.into_iter().enumerate() {
            let path = dir.path().join(id.to_string());
            let error = write_file(body, &path, 3).await.expect_err("refused");
            assert_eq!(error.status, expected);
        }
    }

    #[test]
    fn typing_errors_in_advisories_are_found() {
        let parse = |affects: &str, more: &str| {
            let advisory = r#""id": "a", "severity": "info", "summary": "Hello""#;
            let body = format!(r#"[{{ {advisory}, "affects": {affects} {more} }}]"#);
            parse_advisories(body.as_bytes()).map_err(|error| error.message)
        };
        let condition = r#"{ "plugin_id": "example-plugin", "region": null }"#;
        for affects in ["[]", &format!("[{condition}]")] {
            assert!(parse(affects, r#", "url": null"#).is_ok(), "{affects}");
        }
        let error = parse("[]", r#", "link": "https://example.com""#).unwrap_err();
        assert!(error.contains("link"), "{error}");
        let mistake = r#"{ "plugin_id": "example-plugin", "regions": ["north"] }"#;
        let error = parse(&format!("[{condition}, {mistake}]"), "").unwrap_err();
        assert!(error.contains("regions"), "{error}");
    }

    #[test]
    fn browsers_get_the_download_for_their_system() {
        let checksum = Checksum::of_bytes(b"abc");
        let choose = |platforms: &[&str], user_agent: Option<&str>| {
            let downloads = platforms
                .iter()
                .map(|platform| ((*platform).to_owned(), Artifact::new(*platform, &checksum)));
            let downloads = downloads.collect();
            best_download(&downloads, user_agent).map(|artifact| artifact.file_name.clone())
        };
        let all = [
            "linux-aarch64",
            "linux-x86_64",
            "macos-aarch64",
            "windows-aarch64",
            "windows-x86_64",
        ];
        let browsers = [
            ("(Windows NT 10.0; Win64; x64)", Some("windows-x86_64")),
            ("(Macintosh; Intel Mac OS X 10_15_7)", Some("macos-aarch64")),
            ("(X11; Linux x86_64)", Some("linux-x86_64")),
            ("(Linux; Android 16; Pixel)", None),
            ("(iPhone; CPU iPhone OS 18_0 like Mac OS X)", None),
            ("curl/8.0", None),
        ];
        for (browser, expected) in browsers {
            let chosen = choose(&all, Some(browser));
            assert_eq!(chosen.as_deref(), expected, "{browser}");
        }
        assert_eq!(choose(&all, None), None);
        let only = choose(&["linux-x86_64"], Some("(Windows NT 10.0)"));
        assert_eq!(only.as_deref(), Some("linux-x86_64"));
        assert_eq!(choose(&all[..2], Some("(Windows NT 10.0)")), None);
    }
}
