//! Loggerhead-backed browse handlers for `/bzr/{codebase}/...`.
//!
//! Per-codebase `loggerhead` routers are built on demand and cached in
//! `BrowseRouters`. Each request strips the
//! `/bzr/{codebase}` prefix from the URI, dispatches via a `tower`
//! oneshot into the cached `Router`, and forwards loggerhead's
//! response back.
//!
//! This replaces the Python loggerhead WSGI bridge that the Python
//! `bzr_store` service depended on externally for HTML browsing. The
//! bzr smart protocol POSTs (`/bzr/<codebase>/.bzr/smart`) are routed
//! by `smart_protocol_dispatch` and don't come through this module.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

use crate::error::{BzrError, Result};
use crate::web::AppState;
use crate::web_utils::MetricsPath;
use janitor_types::CodebaseName;

/// The URL path that loggerhead's assets are served under.
pub fn static_prefix(path_prefix: &str) -> String {
    format!("{path_prefix}/static")
}

/// Number of codebases to keep a router for.
const MAX_ROUTERS: NonZeroUsize = NonZeroUsize::new(100).unwrap();

/// Cache of the `loggerhead` routers of the codebases browsed most
/// recently. A router caches the history of its branch, so they are
/// kept across requests.
#[derive(Clone)]
pub struct BrowseRouters {
    inner: Arc<Mutex<LruCache<CodebaseName, Arc<axum::Router>>>>,
}

impl Default for BrowseRouters {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowseRouters {
    /// Create an empty cache. Routers are inserted lazily on first
    /// browse request per codebase.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LruCache::new(MAX_ROUTERS))),
        }
    }

    /// Fast path: return the cached router for `codebase` without
    /// building. `None` means no router is cached for it.
    pub fn get(&self, codebase: &CodebaseName) -> Option<Arc<axum::Router>> {
        self.inner.lock().unwrap().get(codebase).cloned()
    }

    fn get_or_build(
        &self,
        codebase: &CodebaseName,
        repo_path: &std::path::Path,
        static_dir: &std::path::Path,
        path_prefix: &str,
    ) -> Arc<axum::Router> {
        if let Some(r) = self.get(codebase) {
            return r;
        }
        let lh_state = Arc::new(loggerhead::app::AppState::new(
            repo_path.to_string_lossy().into_owned(),
            None,
            false,
            static_dir.to_path_buf(),
            false,
            None,
            format!("{path_prefix}/{codebase}"),
            static_prefix(path_prefix),
        ));
        let router = Arc::new(loggerhead::app::build_router(lh_state));
        self.inner
            .lock()
            .unwrap()
            .get_or_insert(codebase.clone(), || router)
            .clone()
    }
}

/// The codebase of a `/{codebase}/{rest}` path.
fn split_codebase(path: &str) -> Result<CodebaseName> {
    let path = path.strip_prefix('/').unwrap_or(path);
    let name = path.split_once('/').map_or(path, |(name, _)| name);
    CodebaseName::new(name).map_err(|e| BzrError::invalid_request(e.to_string()))
}

/// `GET /bzr/{codebase}/...`, the fallback of the router at the path prefix.
pub async fn bzr_browse_handler(State(state): State<AppState>, req: Request) -> Response {
    let mut response = match split_codebase(req.uri().path()) {
        Ok(codebase) => dispatch(&state, &codebase, req).await.into_response(),
        Err(e) => e.into_response(),
    };
    // A fallback has no `MatchedPath`, so label every loggerhead page the same in the metrics.
    response
        .extensions_mut()
        .insert(MetricsPath("/bzr/{codebase}/*"));
    response
}

async fn dispatch(state: &AppState, codebase: &CodebaseName, mut req: Request) -> Result<Response> {
    let repo_path = state.config.repository_path.join(codebase);
    if !repo_path.exists() {
        return Ok((
            StatusCode::NOT_FOUND,
            format!("Unknown codebase: {codebase}"),
        )
            .into_response());
    }

    let static_dir: PathBuf = match state.loggerhead_static_dir.clone() {
        Some(d) => d,
        None => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                "loggerhead static assets not configured",
            )
                .into_response());
        }
    };

    let router = state.browse_routers.get_or_build(
        codebase,
        &repo_path,
        &static_dir,
        &state.config.path_prefix,
    );

    // Strip `/<codebase>` from the request URI so loggerhead's
    // routes (mounted at `/`, `/changes`, `/atom`, etc) match.
    let prefix = format!("/{}", codebase);
    let original = req.uri();
    let rest = original.path().strip_prefix(&prefix).unwrap_or("");
    let rest = if rest.is_empty() { "/" } else { rest };
    let new_path_and_query = match original.query() {
        Some(q) => format!("{rest}?{q}"),
        None => rest.to_string(),
    };
    let mut parts = original.clone().into_parts();
    parts.path_and_query = Some(new_path_and_query.parse().unwrap());
    *req.uri_mut() = Uri::from_parts(parts).unwrap();

    let response = match (*router).clone().oneshot(req).await {
        Ok(r) => r,
        Err(e) => match e {},
    };

    // Convert loggerhead's response body type into axum::body::Body so
    // it slots back into the bzr-store response stream.
    let (parts, body) = response.into_parts();
    Ok(Response::from_parts(parts, Body::new(body)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_returns_none_for_unknown_codebase() {
        let cache = BrowseRouters::new();
        assert!(cache.get(&CodebaseName::new("nothing").unwrap()).is_none());
    }

    #[test]
    fn split_codebase_valid() {
        let foo = CodebaseName::new("foo").unwrap();
        for (path, expected) in [
            ("/foo", foo.clone()),
            ("/foo/", foo.clone()),
            ("/foo/changes/1", foo.clone()),
            ("/foo/view/1/README", foo.clone()),
            ("/foo/main/.bzr/smart", foo.clone()),
            ("/g++/files", CodebaseName::new("g++").unwrap()),
        ] {
            assert_eq!(split_codebase(path).unwrap(), expected, "{path}");
        }
    }

    #[test]
    fn split_codebase_invalid() {
        for (path, name) in [
            ("", ""),
            ("/", ""),
            ("//changes", ""),
            ("/Foo", "Foo"),
            ("/../changes", ".."),
            ("/foo_bar/changes/1", "foo_bar"),
            ("/%66oo/changes", "%66oo"),
        ] {
            assert_eq!(
                split_codebase(path).unwrap_err().to_string(),
                format!("Invalid request: invalid codebase name: {name:?}"),
                "{path}"
            );
        }
    }
}
