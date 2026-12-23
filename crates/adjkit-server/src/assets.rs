//! Serves a user interface that is part of the program file.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// Path, content type, and content of a file.
pub type Asset = (&'static str, &'static str, &'static [u8]);

const MISSING: &str = "<!doctype html>
<html lang=\"en\">
<meta charset=\"utf-8\">
<title>No user interface</title>
<body style=\"font-family: system-ui; max-width: 40rem; margin: 4rem auto\">
<h1>The user interface is missing</h1>
<p>This program was built without it. Build the web files first, then build the program again.</p>
<p>Everything below <code>/api/</code> works.</p>
";

/// Contains the files that `adjkit_build::embed_ui` found, as [`Assets`].
///
/// The package needs a `build.rs` that calls this function.
#[macro_export]
macro_rules! embedded_ui {
    () => {
        $crate::Assets::new(::core::include!(::core::concat!(
            ::core::env!("OUT_DIR"),
            "/adjkit_ui.rs"
        )))
    };
}

/// The files of a user interface with a single `index.html`.
///
/// The list usually comes from [`embedded_ui!`](crate::embedded_ui).
#[derive(Debug, Clone, Copy)]
pub struct Assets {
    files: &'static [Asset],
    hashed_dir: &'static str,
}

impl Default for Assets {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl Assets {
    /// Uses files with paths such as `/index.html`.
    #[must_use]
    pub const fn new(files: &'static [Asset]) -> Self {
        Self {
            files,
            hashed_dir: "/assets/",
        }
    }

    /// Sets the folder with files whose names change together with their content. Browsers keep
    /// these files. The default is `/assets/`, as in Vite.
    #[must_use]
    pub const fn hashed_dir(mut self, dir: &'static str) -> Self {
        self.hashed_dir = dir;
        self
    }

    fn find(self, path: &str) -> Option<Asset> {
        self.files.iter().find(|(name, ..)| *name == path).copied()
    }

    /// Returns the file for a path. Other paths get `index.html`, because the page itself decides
    /// what to show there.
    #[must_use]
    pub fn serve(self, path: &str) -> Response {
        let is_permanent = path.starts_with(self.hashed_dir);
        let file = match self.find(path) {
            // After an update, a page that is still open may ask for files that are gone. It has
            // to notice that, so it must not get a page in place of a script.
            None if is_permanent => return (StatusCode::NOT_FOUND, "not found").into_response(),
            None => self.find("/index.html"),
            file => file,
        };
        let Some((_, content_type, content)) = file else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                MISSING,
            )
                .into_response();
        };
        let cache = if is_permanent {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let headers = [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // Another website could show this page invisibly and trick people into clicking it.
            (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
        ]
        .map(|(name, value)| (name, HeaderValue::from_static(value)));
        (headers, content).into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    const FILES: &[Asset] = &[
        ("/index.html", "text/html; charset=utf-8", b"page"),
        ("/favicon.ico", "image/x-icon", b"icon"),
        ("/assets/app-1a2b.js", "text/javascript", b"script"),
    ];

    async fn get(assets: Assets, path: &str) -> (u16, String, String) {
        let response = assets.serve(path);
        let status = response.status().as_u16();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .map_or("", |value| value.to_str().expect("text"))
            .to_owned();
        let body = to_bytes(response.into_body(), usize::MAX).await;
        let body = String::from_utf8(body.expect("body").to_vec()).expect("text");
        (status, cache, body)
    }

    #[tokio::test]
    async fn files_and_page_addresses_are_served() {
        let assets = Assets::new(FILES);
        for (path, status, is_cached, body) in [
            ("/", 200, false, "page"),
            ("/settings/network", 200, false, "page"),
            ("/favicon.ico", 200, false, "icon"),
            ("/assets/app-1a2b.js", 200, true, "script"),
            ("/assets/app-old.js", 404, false, "not found"),
        ] {
            let (actual, cache, content) = get(assets, path).await;
            assert_eq!((actual, content.as_str()), (status, body), "{path}");
            assert_eq!(cache.contains("immutable"), is_cached, "{path}");
        }
    }

    #[tokio::test]
    async fn other_web_tools_use_other_folders() {
        const FILES: &[Asset] = &[
            ("/_app/immutable/app.1a2b.js", "text/javascript", b"script"),
            ("/assets/logo.svg", "image/svg+xml", b"logo"),
            ("/index.html", "text/html; charset=utf-8", b"page"),
        ];
        let assets = Assets::new(FILES).hashed_dir("/_app/immutable/");
        let (_, cache, _) = get(assets, "/_app/immutable/app.1a2b.js").await;
        assert!(cache.contains("immutable"), "{cache}");
        assert_eq!(get(assets, "/_app/immutable/old.js").await.0, 404);
        assert_eq!(get(assets, "/assets/logo.svg").await.1, "no-cache");
    }

    #[tokio::test]
    async fn a_program_without_an_interface_explains_itself() {
        let (status, _, body) = get(Assets::default(), "/").await;
        assert_eq!(status, 503);
        assert!(body.contains("built without it"), "{body}");
    }
}
