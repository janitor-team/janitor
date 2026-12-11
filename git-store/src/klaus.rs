//! Klaus (Flask) HTML repo browser, invoked as a WSGI app via PyO3.
//!
//! Smart-protocol requests are recognised by
//! [`is_git_client_request`] and dispatched to
//! [`crate::git_http::git_backend`] instead.

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use lru::LruCache;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBytes, PyDict};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use crate::error::{GitStoreError, Result};
use crate::web::AppState;
use janitor_types::CodebaseName;

/// Cap on request body we buffer for the WSGI call.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// True if this request should go to `git http-backend` instead of
/// klaus (dispatched by the smart-protocol URL suffix, service query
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

/// Decode the UTF-8 bytes of `s` as latin-1, one char per byte.
fn latin1_from_utf8(s: &str) -> String {
    s.bytes().map(char::from).collect()
}

/// Render `<prefix>/<codebase>/<sub_path>` via klaus.
pub async fn handle_klaus(
    State(state): State<AppState>,
    axum::extract::Path((codebase, sub_path)): axum::extract::Path<(CodebaseName, String)>,
    req: Request,
) -> Result<Response> {
    debug!("klaus request: {} {}", codebase, sub_path);

    let repo_path = state.repo_manager.repo_path(&codebase);

    // Mirror py::_git_open_repo: if the local clone is missing, auto-
    // create it when the codebase is registered, else 404.
    if !repo_path.exists() {
        if !state.db_manager.codebase_exists(&codebase).await? {
            return Err(GitStoreError::RepositoryNotFound(codebase.clone()));
        }
        state.repo_manager.open_or_create(&codebase)?;
    }

    let (parts, body) = req.into_parts();
    let body_bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|e| GitStoreError::HttpError(format!("read request body: {}", e)))?;

    let method = parts.method.as_str().to_string();
    // PEP 3333: PATH_INFO carries the path's bytes decoded as latin-1.
    let path_info = latin1_from_utf8(&format!("/{}", sub_path));
    let query_string = parts.uri.query().unwrap_or("").to_string();
    let headers = parts.headers;
    let path_prefix = state.config.git.path_prefix.clone();

    let permit = KLAUS_CALLS
        .acquire()
        .await
        .expect("klaus semaphore is never closed");
    let (status, response_headers, body_out) = tokio::task::spawn_blocking(move || {
        // Held until the call ends, also when the client goes away.
        let _permit = permit;
        invoke_klaus(
            &path_prefix,
            &codebase,
            &repo_path,
            &method,
            &path_info,
            &query_string,
            &headers,
            &body_bytes,
        )
    })
    .await
    .map_err(|e| GitStoreError::HttpError(format!("klaus task join error: {}", e)))??;

    let mut builder = Response::builder().status(status);
    for (k, v) in &response_headers {
        builder = builder.header(k, v);
    }
    builder
        .body(Body::from(body_out))
        .map_err(|e| GitStoreError::HttpError(format!("Failed to build response: {}", e)))
}

/// (status, response headers, response body) returned from a klaus
/// WSGI invocation.
type KlausResponse = (StatusCode, Vec<(String, String)>, Vec<u8>);

/// The klaus Flask app shared by all codebases, and klaus's `FancyRepo`.
static KLAUS: PyOnceLock<(Py<PyAny>, Py<PyAny>)> = PyOnceLock::new();

/// Build a WSGI environ dict for `repo_path`, call the klaus Flask app
/// via Python, and return (status, headers, body).
#[allow(clippy::too_many_arguments)]
fn invoke_klaus(
    path_prefix: &str,
    codebase: &CodebaseName,
    repo_path: &Path,
    method: &str,
    path_info: &str,
    query_string: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<KlausResponse> {
    let klaus_repo = Python::attach(|py| open_repo(py, repo_path))?;
    let response = Python::attach(|py| -> Result<_> {
        let (klaus_app, _) = KLAUS.get_or_try_init(py, || build_klaus_app(py))?;
        let repo = klaus_repo.fancy.bind(py).clone();

        // Build a WSGI environ dict.
        let io = py
            .import("io")
            .map_err(|e| GitStoreError::HttpError(format!("import io: {}", e)))?;
        let environ = PyDict::new(py);
        environ.set_item("REQUEST_METHOD", method).map_err(py_err)?;
        // SCRIPT_NAME anchors klaus's `url_for(...)` under the
        // per-codebase mount so links resolve back through our
        // dispatch instead of hitting the document root.
        let script_name = format!("{}/{}", path_prefix, codebase);
        environ
            .set_item("SCRIPT_NAME", script_name)
            .map_err(py_err)?;
        environ
            .set_item("janitor.path_prefix", path_prefix)
            .map_err(py_err)?;
        environ.set_item("PATH_INFO", path_info).map_err(py_err)?;
        environ
            .set_item("janitor.codebase", codebase.as_str())
            .map_err(py_err)?;
        environ.set_item("janitor.repo", &repo).map_err(py_err)?;
        environ
            .set_item("QUERY_STRING", query_string)
            .map_err(py_err)?;
        environ
            .set_item("SERVER_NAME", "localhost")
            .map_err(py_err)?;
        environ.set_item("SERVER_PORT", "80").map_err(py_err)?;
        environ
            .set_item("SERVER_PROTOCOL", "HTTP/1.1")
            .map_err(py_err)?;
        environ
            .set_item("wsgi.url_scheme", "http")
            .map_err(py_err)?;
        environ.set_item("wsgi.multithread", true).map_err(py_err)?;
        environ
            .set_item("wsgi.multiprocess", false)
            .map_err(py_err)?;
        environ.set_item("wsgi.run_once", false).map_err(py_err)?;
        environ
            .set_item("wsgi.version", (1i32, 0i32))
            .map_err(py_err)?;

        let errors_stream = io
            .getattr("StringIO")
            .and_then(|c| c.call0())
            .map_err(py_err)?;
        environ
            .set_item("wsgi.errors", errors_stream)
            .map_err(py_err)?;

        let body_py = PyBytes::new(py, body);
        let input_stream = io
            .getattr("BytesIO")
            .and_then(|c| c.call1((body_py,)))
            .map_err(py_err)?;
        environ
            .set_item("wsgi.input", input_stream)
            .map_err(py_err)?;

        // PEP 3333 wants CONTENT_LENGTH / CONTENT_TYPE as their own
        // keys, not just HTTP_*.
        if let Some(cl) = headers.get(axum::http::header::CONTENT_LENGTH) {
            if let Ok(s) = cl.to_str() {
                environ.set_item("CONTENT_LENGTH", s).map_err(py_err)?;
            }
        } else {
            environ
                .set_item("CONTENT_LENGTH", body.len().to_string())
                .map_err(py_err)?;
        }
        if let Some(ct) = headers.get(axum::http::header::CONTENT_TYPE) {
            if let Ok(s) = ct.to_str() {
                environ.set_item("CONTENT_TYPE", s).map_err(py_err)?;
            }
        }

        for (name, value) in headers.iter() {
            let name_str = name.as_str();
            if name_str.eq_ignore_ascii_case("content-length")
                || name_str.eq_ignore_ascii_case("content-type")
            {
                continue;
            }
            let Ok(value_str) = value.to_str() else {
                continue;
            };
            let wsgi_name = format!("HTTP_{}", name_str.to_ascii_uppercase().replace('-', "_"));
            environ.set_item(wsgi_name, value_str).map_err(py_err)?;
        }

        // Owned Py<PyDict> so the start_response closure is Send-safe.
        let status_holder: Py<PyDict> = PyDict::new(py).unbind();
        status_holder
            .bind(py)
            .set_item("status", py.None())
            .map_err(py_err)?;
        status_holder
            .bind(py)
            .set_item("headers", py.None())
            .map_err(py_err)?;

        let sr_holder = status_holder.clone_ref(py);
        let start_response = pyo3::types::PyCFunction::new_closure(
            py,
            None,
            None,
            move |args: &Bound<'_, pyo3::types::PyTuple>,
                  _kwargs: Option<&Bound<'_, PyDict>>|
                  -> PyResult<Py<PyAny>> {
                let py = args.py();
                let status: String = args.get_item(0)?.extract()?;
                let headers: Py<PyAny> = args.get_item(1)?.unbind();
                let bound = sr_holder.bind(py);
                bound.set_item("status", status)?;
                bound.set_item("headers", headers)?;
                Ok(py.None())
            },
        )
        .map_err(py_err)?;

        let iterable = klaus_app
            .bind(py)
            .call1((environ, start_response))
            .map_err(py_err)?;

        let read_body = || -> Result<Vec<u8>> {
            let mut body_out: Vec<u8> = Vec::new();
            for chunk in iterable.try_iter().map_err(py_err)? {
                let chunk = chunk.map_err(py_err)?;
                let bytes: &[u8] = chunk
                    .cast::<PyBytes>()
                    .map_err(|_| {
                        GitStoreError::HttpError("klaus yielded non-bytes chunk".to_string())
                    })?
                    .as_bytes();
                body_out.extend_from_slice(bytes);
            }
            Ok(body_out)
        };
        let body_out = read_body();
        // PEP 3333: close the result if it has a close method, also after an error.
        let closed = iterable
            .hasattr("close")
            .and_then(|has_close| {
                if has_close {
                    iterable.call_method0("close").map(|_| ())
                } else {
                    Ok(())
                }
            })
            .map_err(py_err);
        let body_out = with_cleanup(body_out, closed, "closing the klaus response")?;

        let status_holder_bound = status_holder.bind(py);
        let status_item = status_holder_bound
            .get_item("status")
            .map_err(py_err)?
            .ok_or_else(|| {
                GitStoreError::HttpError("klaus did not call start_response".to_string())
            })?;
        let status_str: String = status_item.extract().map_err(|_| {
            GitStoreError::HttpError("klaus returned non-string status".to_string())
        })?;
        let code_str = status_str.split_whitespace().next().unwrap_or("500");
        let status_code: u16 = code_str.parse().unwrap_or(500);
        let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

        let mut response_headers: Vec<(String, String)> = Vec::new();
        if let Some(headers_py) = status_holder_bound.get_item("headers").map_err(py_err)? {
            if !headers_py.is_none() {
                for item in headers_py.try_iter().map_err(py_err)? {
                    let item: Bound<'_, PyAny> = item.map_err(py_err)?;
                    let name_item = item.get_item(0).map_err(py_err)?;
                    let value_item = item.get_item(1).map_err(py_err)?;
                    let name: String = name_item.extract().map_err(py_err)?;
                    let value: String = value_item.extract().map_err(py_err)?;
                    if HeaderName::try_from(&name).is_err()
                        || HeaderValue::try_from(&value).is_err()
                    {
                        continue;
                    }
                    response_headers.push((name, value));
                }
            }
        }

        Ok((status, response_headers, body_out))
    });
    let released = Python::attach(|py| release_repo(py, klaus_repo));
    with_cleanup(response, released, "releasing the klaus repository")
}

/// Return `result`, or the `cleanup` error if only the cleanup failed. When
/// both failed, return the first error and log the cleanup one.
fn with_cleanup<T>(result: Result<T>, cleanup: Result<()>, what: &str) -> Result<T> {
    match (result, cleanup) {
        (Err(e), Err(cleanup_err)) => {
            warn!("{} failed too: {}", what, cleanup_err);
            Err(e)
        }
        (Err(e), Ok(())) | (Ok(_), Err(e)) => Err(e),
        (Ok(value), Ok(())) => Ok(value),
    }
}

/// A klaus `FancyRepo` and the dulwich `Repo` it opened, which klaus never
/// closes. Since klaus 2.0.3 that is its `dulwich_repo`, before it was the
/// `FancyRepo` itself.
struct KlausRepo {
    fancy: Py<PyAny>,
    dulwich: Py<PyAny>,
}

/// Most klaus repositories kept open at once. Small, as each keeps all its
/// pack files open and the calls in flight can hold as many again.
const MAX_OPEN_REPOS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// Most klaus calls at once, so cached plus in-use repositories stay bounded.
static KLAUS_CALLS: Semaphore = Semaphore::const_new(MAX_OPEN_REPOS.get());

/// Open klaus repositories by path, as klaus keeps one per path, but bounded.
static REPOS: LazyLock<Mutex<LruCache<PathBuf, Arc<KlausRepo>>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(MAX_OPEN_REPOS)));

/// Return the open klaus repository for `repo_path`, opening it if needed.
fn open_repo(py: Python<'_>, repo_path: &Path) -> Result<Arc<KlausRepo>> {
    if let Some(repo) = REPOS.lock().unwrap().get(repo_path) {
        return Ok(repo.clone());
    }
    let (_, fancy_repo) = KLAUS.get_or_try_init(py, || build_klaus_app(py))?;
    let fancy = fancy_repo
        .bind(py)
        .call1((repo_path.to_string_lossy().as_ref(), py.None()))
        .map_err(py_err)?;
    let dulwich = if fancy.hasattr("dulwich_repo").map_err(py_err)? {
        fancy.getattr("dulwich_repo").map_err(py_err)?
    } else {
        fancy.clone()
    };
    let repo = Arc::new(KlausRepo {
        fancy: fancy.unbind(),
        dulwich: dulwich.unbind(),
    });
    let evicted = REPOS
        .lock()
        .unwrap()
        .push(repo_path.to_path_buf(), repo.clone());
    if let Some((_, old)) = evicted {
        if let Err(e) = release_repo(py, old) {
            warn!("closing an evicted klaus repository failed: {}", e);
        }
    }
    Ok(repo)
}

/// Close `repo` once neither the cache nor a request still holds it.
fn release_repo(py: Python<'_>, repo: Arc<KlausRepo>) -> Result<()> {
    if let Some(repo) = Arc::into_inner(repo) {
        repo.dulwich.call_method0(py, "close").map_err(py_err)?;
    }
    Ok(())
}

/// Locate klaus's bundled `static/` directory so axum can serve it
/// directly, sharing a single cache key across all codebases.
pub fn klaus_static_dir() -> Result<std::path::PathBuf> {
    Python::attach(|py| {
        let klaus = py
            .import("klaus")
            .map_err(|e| GitStoreError::HttpError(format!("import klaus: {}", e)))?;
        let file: String = klaus
            .getattr("__file__")
            .and_then(|f| f.extract())
            .map_err(|e| GitStoreError::HttpError(format!("klaus.__file__: {}", e)))?;
        let dir = std::path::PathBuf::from(file)
            .parent()
            .ok_or_else(|| GitStoreError::HttpError("klaus.__file__ has no parent".to_string()))?
            .join("static");
        Ok(dir)
    })
}

/// Build the klaus Flask app, which serves the repository passed in the
/// WSGI environ, and return it together with klaus's `FancyRepo` class.
fn build_klaus_app(py: Python<'_>) -> Result<(Py<PyAny>, Py<PyAny>)> {
    let builtins = py
        .import("builtins")
        .map_err(|e| GitStoreError::HttpError(format!("import builtins: {}", e)))?;

    let src = r#"
def build_klaus_app():
    from flask import Flask, request
    from klaus import utils, views
    from klaus.repo import FancyRepo

    class Klaus(Flask):
        @property
        def valid_repos(self):
            environ = request.environ
            return {environ["janitor.codebase"]: environ["janitor.repo"]}

        def should_use_ctags(self, git_repo, git_commit):
            return False

        def url_for(self, endpoint, **values):
            # Rewrite the static endpoint to a shared _static/ path
            # under the prefix so all codebases hit the same cache key.
            if endpoint == "static":
                filename = values.get("filename", "")
                return f"{request.environ['janitor.path_prefix']}/_static/{filename}"
            # The codebase is in SCRIPT_NAME rather than in the routes.
            values.pop("repo", None)
            # klaus passes dulwich's bytes paths, which werkzeug would repr.
            values = {
                k: utils.force_unicode(v) if isinstance(v, bytes) else v
                for k, v in values.items()
            }
            return super().url_for(endpoint, **values)

        def create_jinja_environment(self):
            env = super().create_jinja_environment()
            for func in [
                "force_unicode",
                "timesince",
                "shorten_sha1",
                "shorten_message",
                "extract_author_name",
                "formattimestamp",
            ]:
                env.filters[func] = getattr(utils, func)
            env.globals["KLAUS_VERSION"] = getattr(__import__("klaus"), "KLAUS_VERSION", "")
            env.globals["USE_SMARTHTTP"] = False
            env.globals["SITE_NAME"] = "Codebase list"
            return env

    app = Klaus("klaus")

    @app.url_value_preprocessor
    def add_repo(endpoint, values):
        if values is not None:
            values["repo"] = request.environ["janitor.codebase"]

    for endpoint, rule in [
        ("blob", "/blob/"),
        ("blob", "/blob/<rev>/<path:path>"),
        ("blame", "/blame/"),
        ("blame", "/blame/<rev>/<path:path>"),
        ("raw", "/raw/<path:path>/"),
        ("raw", "/raw/<rev>/<path:path>"),
        ("submodule", "/submodule/<rev>/"),
        ("submodule", "/submodule/<rev>/<path:path>"),
        ("commit", "/commit/<path:rev>/"),
        ("patch", "/commit/<path:rev>.diff"),
        ("patch", "/commit/<path:rev>.patch"),
        ("index", "/"),
        ("index", "/<path:rev>"),
        ("history", "/tree/<rev>/"),
        ("history", "/tree/<rev>/<path:path>"),
        ("download", "/tarball/<path:rev>/"),
        ("repo_list", "/.."),
    ]:
        app.add_url_rule(rule, view_func=getattr(views, endpoint))

    return app, FancyRepo
"#;
    let globals = PyDict::new(py);
    globals.set_item("__builtins__", builtins).map_err(py_err)?;
    py.run(
        std::ffi::CString::new(src)
            .map_err(|e| GitStoreError::HttpError(e.to_string()))?
            .as_c_str(),
        Some(&globals),
        None,
    )
    .map_err(py_err)?;

    let builder = globals
        .get_item("build_klaus_app")
        .map_err(py_err)?
        .ok_or_else(|| GitStoreError::HttpError("build_klaus_app not defined".to_string()))?;

    builder.call0().and_then(|r| r.extract()).map_err(py_err)
}

fn py_err(e: PyErr) -> GitStoreError {
    warn!("klaus python error: {}", e);
    GitStoreError::HttpError(format!("klaus error: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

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

    /// Open `.pack` and `.idx` descriptors of this process under `dir`.
    #[cfg(target_os = "linux")]
    fn open_pack_fds(dir: &Path) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            // Other threads may close a descriptor between listing and reading it.
            .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
            .filter(|target| {
                target.starts_with(dir)
                    && matches!(
                        target.extension().and_then(|e| e.to_str()),
                        Some("pack" | "idx")
                    )
            })
            .count()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_open_repos_keep_pack_files_bounded() {
        if Python::attach(|py| py.import("klaus").is_err()) {
            assert!(
                std::env::var_os("TEST_REQUIRE_KLAUS").is_none(),
                "klaus is not importable and TEST_REQUIRE_KLAUS is set"
            );
            eprintln!("skipping: klaus not importable");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let paths: Vec<PathBuf> = (0..=MAX_OPEN_REPOS.get())
            .map(|i| {
                let path = tmp.path().join(format!("repo{}", i));
                let repo = git2::Repository::init_bare(&path).unwrap();
                let sig = git2::Signature::now("Test", "test@example.com").unwrap();
                let tree = repo.treebuilder(None).unwrap().write().unwrap();
                let tree = repo.find_tree(tree).unwrap();
                repo.commit(Some("refs/heads/main"), &sig, &sig, "c", &tree, &[])
                    .unwrap();
                let status = std::process::Command::new("git")
                    .args(["repack", "-q", "-d"])
                    .current_dir(&path)
                    .status()
                    .unwrap();
                assert!(status.success());
                path.canonicalize().unwrap()
            })
            .collect();
        let codebase = CodebaseName::new("packs").unwrap();
        let get = |path: &Path| {
            let (status, _, _) = invoke_klaus(
                &codebase,
                path,
                "GET",
                "/tree/main/",
                "",
                &HeaderMap::new(),
                b"",
            )
            .unwrap();
            assert_eq!(status, StatusCode::OK);
            open_pack_fds(path)
        };

        // One repository keeps the same pack files open across requests.
        let first = get(&paths[0]);
        assert_ne!(first, 0);
        let again: Vec<usize> = (0..10).map(|_| get(&paths[0])).collect();
        assert_eq!(again, vec![first; 10]);

        // One repository more than the bound closes the least recently used.
        for path in &paths[1..] {
            get(path);
        }
        let mut expected = vec![first; paths.len()];
        expected[0] = 0;
        let open: Vec<usize> = paths.iter().map(|p| open_pack_fds(p)).collect();
        assert_eq!(open, expected);

        // Leave no repository in the process-wide cache.
        let cached: Vec<_> = std::iter::from_fn(|| REPOS.lock().unwrap().pop_lru()).collect();
        Python::attach(|py| {
            for (_, repo) in cached {
                release_repo(py, repo).unwrap();
            }
        });
        let open: Vec<usize> = paths.iter().map(|p| open_pack_fds(p)).collect();
        assert_eq!(open, vec![0; paths.len()]);
    }

    fn http_error(msg: &str) -> Result<()> {
        Err(GitStoreError::HttpError(msg.to_string()))
    }

    fn error_text<T>(result: Result<T>) -> String {
        match result {
            Err(GitStoreError::HttpError(msg)) => msg,
            Err(e) => panic!("unexpected error: {}", e),
            Ok(_) => panic!("expected an error"),
        }
    }

    #[test]
    fn test_with_cleanup() {
        assert_eq!(with_cleanup(Ok(1), Ok(()), "cleanup").unwrap(), 1);
        assert_eq!(
            error_text(with_cleanup(Ok(1), http_error("cleanup"), "cleanup")),
            "cleanup"
        );
        assert_eq!(
            error_text(with_cleanup(http_error("result"), Ok(()), "cleanup")),
            "result"
        );
        // The cleanup error is logged, the first one returned.
        assert_eq!(
            error_text(with_cleanup(
                http_error("result"),
                http_error("cleanup"),
                "cleanup"
            )),
            "result"
        );
    }
}
