//! Puts the parts of an application under one address.

use std::fmt;
use std::time::{Duration, Instant};

use adjkit_core::PluginId;
use adjkit_obs::{DiagnosticsBuilder, DiagnosticsError};
use axum::Router;
use axum::extract::Request;
use axum::http::Uri;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{any, get};

use crate::{ApiError, Assets, Host, OriginGuard, system};

pub(crate) type AddDiagnostics =
    Box<dyn Fn(&mut DiagnosticsBuilder) -> Result<(), DiagnosticsError> + Send + Sync>;

/// What an application offers over HTTP.
///
/// | Address | Content |
/// | --- | --- |
/// | `/api/system/…` | jobs, settings, diagnostics, and so on, which every application has |
/// | `/api/plugins/<id>/…` | the API of each plugin |
/// | `/api/…` | the API of the main plugin once more, if there is one |
/// | everything else | the user interface |
///
/// Other websites cannot use anything below `/api/`, see [`OriginGuard`].
#[derive(Default)]
pub struct Site {
    plugins: Vec<(PluginId, Router)>,
    main: Option<Router>,
    public: Router,
    assets: Assets,
    diagnostics: Vec<AddDiagnostics>,
}

impl Site {
    /// Creates a site that only has the common routes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the API of a plugin, with paths such as `/items`.
    #[must_use]
    pub fn plugin(mut self, id: PluginId, api: Router) -> Self {
        self.plugins.push((id, api));
        self
    }

    /// Adds a plugin whose API is also available directly below `/api/`. This is for applications
    /// with a single plugin and must only be used once.
    #[must_use]
    pub fn main_plugin(mut self, id: PluginId, api: Router) -> Self {
        self.main = Some(api.clone());
        self.plugin(id, api)
    }

    /// Adds routes outside of `/api/` that every program and website may use, such as
    /// `/proxy.pac`.
    #[must_use]
    pub fn public(mut self, routes: Router) -> Self {
        self.public = self.public.merge(routes);
        self
    }

    /// Sets the user interface.
    #[must_use]
    pub const fn assets(mut self, assets: Assets) -> Self {
        self.assets = assets;
        self
    }

    /// Adds entries to the diagnostics archive. The function runs on a thread where it may take
    /// its time.
    #[must_use]
    pub fn diagnostics(
        mut self,
        add: impl Fn(&mut DiagnosticsBuilder) -> Result<(), DiagnosticsError> + Send + Sync + 'static,
    ) -> Self {
        self.diagnostics.push(Box::new(add));
        self
    }

    pub(crate) fn into_router(self, host: &Host, guard: OriginGuard) -> Router {
        let mut api = Router::new().nest("/system", system::routes(host.clone(), self.diagnostics));
        for (id, routes) in self.plugins {
            api = api.nest(&format!("/plugins/{id}"), routes);
        }
        if let Some(main) = self.main {
            api = api.merge(main);
        }
        let api = Router::new()
            .nest("/api", api.fallback(not_found))
            // Nesting leaves this address out.
            .route("/api/", any(not_found));
        let assets = self.assets;
        self.public
            .merge(guard.protect(api))
            .fallback(get(async move |uri: Uri| assets.serve(uri.path())))
            .layer(middleware::from_fn(log_request))
    }
}

impl fmt::Debug for Site {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plugins: Vec<&str> = self.plugins.iter().map(|(id, _)| id.as_str()).collect();
        formatter
            .debug_struct("Site")
            .field("plugins", &plugins)
            .finish_non_exhaustive()
    }
}

async fn not_found() -> ApiError {
    ApiError::not_found("this address does not exist")
}

async fn log_request(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    // The query stays out of the log, because it can contain what somebody searched for.
    let path = request.uri().path().to_owned();
    let start = Instant::now();
    let response = next.run(request).await;
    let status = response.status();
    let latency_ms = whole_millis(start.elapsed());
    if status.is_server_error() {
        tracing::warn!(%method, path, status = status.as_u16(), latency_ms, "request");
    } else if method.is_safe() && status.is_success() {
        // Pages read things all the time, which would bury what people actually did.
        tracing::debug!(%method, path, status = status.as_u16(), latency_ms, "request");
    } else {
        tracing::info!(%method, path, status = status.as_u16(), latency_ms, "request");
    }
    response
}

fn whole_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
