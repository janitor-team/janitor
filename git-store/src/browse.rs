//! Loggerhead HTML browser for `<prefix>/{codebase}/...`.
//!
//! Smart-protocol requests are recognised by
//! [`is_git_client_request`] and dispatched to
//! [`crate::git_http::git_backend`] instead.

use axum::body::Body;
use axum::extract::Request;
use axum::http::Uri;
use axum::response::Response;
use axum::Router;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

use crate::error::{GitStoreError, Result};
use crate::web::AppState;
use janitor_types::CodebaseName;

/// True if this request should go to `git http-backend` instead of
/// loggerhead (dispatched by the smart-protocol URL suffix, service query
/// param, or a git/breezy `User-Agent`).
pub fn is_git_client_request(req: &Request) -> bool {
    let path = req.uri().path();
    if path.ends_with("/info/refs")
        || path.ends_with("/git-upload-pack")
        || path.ends_with("/git-receive-pack")
    {
        return true;
    }
    if let Some(q) = req.uri().query() {
        if q.contains("service=git-upload-pack") || q.contains("service=git-receive-pack") {
            return true;
        }
    }
    if let Some(ua) = req.headers().get(axum::http::header::USER_AGENT) {
        if let Ok(s) = ua.to_str() {
            if s.starts_with("git/") || s.starts_with("Breezy/") {
                return true;
            }
        }
    }
    false
}

/// Number of codebases to keep a router for.
const MAX_ROUTERS: NonZeroUsize = NonZeroUsize::new(100).unwrap();

/// Loggerhead's assets and its routers, one for each codebase browsed
/// recently.
///
/// A router caches the history of its branches, so they are kept across
/// requests.
pub struct Browser {
    static_dir: Option<PathBuf>,
    routers: Mutex<LruCache<CodebaseName, Router>>,
}

impl Browser {
    /// `static_dir` holds loggerhead's CSS, JavaScript and images; without
    /// it browsing is unavailable.
    pub fn new(static_dir: Option<PathBuf>) -> Self {
        Self {
            static_dir,
            routers: Mutex::new(LruCache::new(MAX_ROUTERS)),
        }
    }

    /// The directory of loggerhead's assets, if it was found.
    pub fn static_dir(&self) -> Option<&Path> {
        self.static_dir.as_deref()
    }

    fn router(
        &self,
        codebase: &CodebaseName,
        repo_path: &Path,
        path_prefix: &str,
    ) -> Result<Router> {
        if let Some(router) = self.routers.lock().unwrap().get(codebase) {
            return Ok(router.clone());
        }
        let static_dir = self.static_dir.clone().ok_or_else(|| {
            GitStoreError::BrowserUnavailable("loggerhead static assets not found".to_string())
        })?;
        let lh_state = Arc::new(loggerhead::app::AppState::new(
            repo_path.to_string_lossy().into_owned(),
            None,
            true,
            static_dir,
            false,
            None,
            format!("{}/{}", path_prefix, codebase),
            static_prefix(path_prefix),
        ));
        let router = loggerhead::app::build_router(lh_state);
        Ok(self
            .routers
            .lock()
            .unwrap()
            .get_or_insert(codebase.clone(), || router)
            .clone())
    }
}

/// The URL path that loggerhead's assets are served under.
pub fn static_prefix(path_prefix: &str) -> String {
    format!("{}/static", path_prefix)
}

/// Split a `{path_prefix}/{codebase}/...` path into the `{codebase}`
/// segment and the rest, for loggerhead's routes.
fn split_path<'a>(path: &'a str, path_prefix: &str) -> (&'a str, &'a str) {
    let rest = path.strip_prefix(path_prefix).unwrap_or(path);
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    match rest.find('/') {
        Some(idx) => rest.split_at(idx),
        None => (rest, "/"),
    }
}

/// Render `<prefix>/{codebase}/...` via loggerhead.
pub async fn handle_browse(state: AppState, mut req: Request) -> Result<Response> {
    let path_prefix = &state.config.git.path_prefix;
    let (codebase, path) = split_path(req.uri().path(), path_prefix);
    let codebase = &crate::web::parse_codebase(codebase.to_string())?;
    let repo_path = state.repo_manager.repo_path(codebase);

    // Mirror py::_git_open_repo: if the local clone is missing, auto-
    // create it when the codebase is registered, else 404.
    if !repo_path.exists() {
        if !state.db_manager.codebase_exists(codebase).await? {
            return Err(GitStoreError::RepositoryNotFound(codebase.clone()));
        }
        state.repo_manager.open_or_create(codebase)?;
    }

    let router = state.browser.router(codebase, &repo_path, path_prefix)?;

    let path_and_query = match req.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    let mut parts = req.uri().clone().into_parts();
    parts.path_and_query = Some(path_and_query.parse().map_err(http::Error::from)?);
    *req.uri_mut() = Uri::from_parts(parts).map_err(http::Error::from)?;

    // The path parameters and matched path of our route would otherwise
    // be mixed up with those of loggerhead's routes.
    req.extensions_mut().clear();

    let response = match router.oneshot(req).await {
        Ok(response) => response,
        Err(e) => match e {},
    };
    Ok(response.map(Body::new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    #[test]
    fn test_split_path() {
        for (path, prefix, expected) in [
            ("/git/foo", "/git", ("foo", "/")),
            ("/git/foo/", "/git", ("foo", "/")),
            ("/git/foo/changes/1", "/git", ("foo", "/changes/1")),
            ("/foo/view/1/a/b", "", ("foo", "/view/1/a/b")),
            ("/janitor/git/foo/files", "/janitor/git", ("foo", "/files")),
        ] {
            assert_eq!(split_path(path, prefix), expected, "{path}");
        }
    }

    fn build_req(uri: &str, user_agent: Option<&str>) -> Request {
        let mut builder = Request::builder().method(Method::GET).uri(uri);
        if let Some(ua) = user_agent {
            builder = builder.header("user-agent", ua);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[test]
    fn test_is_git_client_info_refs() {
        let req = build_req("/git/example/info/refs?service=git-upload-pack", None);
        assert!(is_git_client_request(&req));
    }

    #[test]
    fn test_is_git_client_upload_pack_url() {
        let req = build_req("/git/example/git-upload-pack", None);
        assert!(is_git_client_request(&req));
    }

    #[test]
    fn test_is_git_client_receive_pack_url() {
        let req = build_req("/git/example/git-receive-pack", None);
        assert!(is_git_client_request(&req));
    }

    #[test]
    fn test_is_git_client_service_query() {
        let req = build_req("/git/example/?service=git-upload-pack", None);
        assert!(is_git_client_request(&req));
    }

    #[test]
    fn test_is_git_client_user_agent() {
        let req = build_req("/git/example/tree/main/", Some("git/2.45.2"));
        assert!(is_git_client_request(&req));
    }

    #[test]
    fn test_is_not_git_client_browser() {
        let req = build_req(
            "/git/example/tree/main/",
            Some("Mozilla/5.0 (compatible; Firefox)"),
        );
        assert!(!is_git_client_request(&req));
    }

    #[test]
    fn test_is_not_git_client_no_ua() {
        let req = build_req("/git/example/tree/main/", None);
        assert!(!is_git_client_request(&req));
    }
}
