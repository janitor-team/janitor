//! Bazaar smart protocol handler.
//!
//! Port of `py/janitor/bzr_store.py::bzr_backend`. Each request:
//!
//! 1. Checks the codebase exists in the `codebase` table (404 otherwise).
//! 2. When the request may write, opens the shared bzr repository at
//!    `<vcs_path>/<codebase>`, creating one via
//!    `ControlDir.create(...).create_repository(shared=True)` on
//!    `NotBranchError`. A read-only request never creates anything.
//! 3. Serves the request from a [`ChrootServer`] rooted at the codebase
//!    directory, the same jail `brz serve` uses, so `..` is clamped
//!    to that directory. When a campaign (and role) is given, the
//!    transport is cloned into the campaign/role sub-paths; the
//!    directories are created with `ensure_base()` only on a
//!    write-enabled request.
//! 4. When `allow_writes` is false, wraps the backing and jail
//!    transports in `readonly+<url>` so writes are rejected at the
//!    transport layer.
//! 5. Feeds the HTTP request body through
//!    [`breezyshim::bazaar::smart::detect_protocol_factory`],
//!    builds the protocol with the backing + jail transports, and
//!    runs `accept_bytes(unused)`.
//! 6. If `next_read_size() != 0` after `accept_bytes`, returns the
//!    canonical incomplete-request body
//!    `b"error\x01incomplete request\n"`; otherwise returns the
//!    contents of the `BytesIO` buffer.
//!
//! The whole handler goes through typed `breezyshim` wrappers now —
//! no raw PyO3 remains outside the `BytesIO` wiring (which exists
//! only because the protocol writes to a Python-callable sink).

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use breezyshim::bazaar::smart;
use breezyshim::transport::chroot::ChrootServer;
use breezyshim::transport::Transport;
use janitor_types::{Campaign, CodebaseName, Role};
use tracing::{debug, info, warn};

use crate::error::{BzrError, Result};
use crate::web::AppState;

/// Canonical incomplete-request error body emitted by Python.
const INCOMPLETE_REQUEST_ERROR: &[u8] = b"error\x01incomplete request\n";

/// Open the shared bzr repo at `repo_path`, creating one on
/// `NotBranchError`. Matches Python's `_bzr_open_repo` logic.
#[allow(clippy::result_large_err)] // breezyshim::error::Error is intentionally large; not our choice.
fn open_or_create_shared_repo(
    repo_path: &std::path::Path,
) -> std::result::Result<breezyshim::repository::GenericRepository, breezyshim::error::Error> {
    match breezyshim::repository::open(repo_path) {
        Ok(repo) => Ok(repo),
        Err(breezyshim::error::Error::NotBranchError(_, _)) => {
            let controldir = breezyshim::controldir::create(repo_path, "2a", None)?;
            controldir.create_repository(Some(true))
        }
        Err(other) => Err(other),
    }
}

/// Run one smart protocol exchange for the given on-disk repo path
/// and optional campaign/role transport sub-paths. Returns the raw
/// response bytes to send back with
/// `content-type: application/octet-stream`.
fn handle_exchange(
    repo_path: &std::path::Path,
    campaign: Option<&str>,
    role: Option<&str>,
    allow_writes: bool,
    body: &[u8],
) -> Result<Vec<u8>> {
    // Only a write-enabled request may create the shared repo.
    if allow_writes {
        open_or_create_shared_repo(repo_path)?;
    }

    // A relative --vcs-path must still give a file URL.
    let abs_path = std::path::absolute(repo_path)?;
    let root_url = url::Url::from_directory_path(&abs_path).map_err(|_| {
        BzrError::internal(format!(
            "repository path is not absolute: {}",
            abs_path.display()
        ))
    })?;
    let root = breezyshim::transport::get_transport(&root_url, None)?;

    let server = ChrootServer::new(&root)?;
    server.start_server()?;
    let result = chrooted_exchange(&server, campaign, role, allow_writes, body);
    if let Err(e) = server.stop_server() {
        warn!("ChrootServer::stop_server: {}", e);
    }
    result
}

/// Run the exchange inside the chroot of `server`.
fn chrooted_exchange(
    server: &ChrootServer,
    campaign: Option<&str>,
    role: Option<&str>,
    allow_writes: bool,
    body: &[u8],
) -> Result<Vec<u8>> {
    let chroot_url = server.get_url()?;
    let jail = breezyshim::transport::get_transport(&chroot_url, None)?;

    // Walk from the chroot root into the campaign (and role) sub-paths.
    let mut transport: Transport = jail
        .clone(".")
        .map_err(|e| BzrError::Python(format!("initial transport.clone(.): {}", e)))?;
    if let Some(c) = campaign {
        transport = transport
            .clone(c)
            .map_err(|e| BzrError::Python(format!("transport.clone({}): {}", c, e)))?;
        if allow_writes {
            // ensure_base can fail if the parent is missing; log and
            // continue, matching Python's `transport.ensure_base()`
            // which also swallows a FileExists race.
            if let Err(e) = transport.ensure_base() {
                debug!("ensure_base({}): {}", c, e);
            }
        }
    }
    if let Some(r) = role {
        transport = transport
            .clone(r)
            .map_err(|e| BzrError::Python(format!("transport.clone({}): {}", r, e)))?;
        if allow_writes {
            if let Err(e) = transport.ensure_base() {
                debug!("ensure_base({}): {}", r, e);
            }
        }
    }

    // The jail needs the same `readonly+` scheme as the backing transport.
    let (backing_transport, jail) = if allow_writes {
        (transport, jail)
    } else {
        (readonly(&transport)?, readonly(&jail)?)
    };

    let buffer = smart::ResponseBuffer::new()
        .map_err(|e| BzrError::Python(format!("ResponseBuffer::new: {}", e)))?;
    let write_func = buffer
        .write_func()
        .map_err(|e| BzrError::Python(format!("ResponseBuffer::write_func: {}", e)))?;

    let (factory, unused) = smart::detect_protocol_factory(body)
        .map_err(|e| BzrError::Python(format!("detect_protocol_factory: {}", e)))?;

    let proto = factory
        .build(&backing_transport, write_func, Some("/"), &jail)
        .map_err(|e| BzrError::Python(format!("build smart protocol: {}", e)))?;

    proto
        .accept_bytes(&unused)
        .map_err(|e| BzrError::Python(format!("accept_bytes: {}", e)))?;

    let next_size = proto
        .next_read_size()
        .map_err(|e| BzrError::Python(format!("next_read_size: {}", e)))?;
    if next_size != 0 {
        debug!(
            "incomplete smart protocol request (next_read_size={})",
            next_size
        );
        return Ok(INCOMPLETE_REQUEST_ERROR.to_vec());
    }

    buffer
        .into_bytes()
        .map_err(|e| BzrError::Python(format!("ResponseBuffer::into_bytes: {}", e)))
}

/// Open `readonly+<base>` of `transport`, so writes are rejected.
fn readonly(transport: &Transport) -> Result<Transport> {
    let readonly_url = url::Url::parse(&format!("readonly+{}", transport.base()))
        .map_err(|e| BzrError::internal(format!("readonly url parse: {}", e)))?;
    Ok(breezyshim::transport::get_transport(&readonly_url, None)?)
}

/// Internal dispatch shared by the three route shapes. Checks the
/// codebase in the DB and runs the smart protocol exchange with per-app
/// `allow_writes` semantics.
pub async fn smart_protocol_dispatch(
    state: AppState,
    codebase: CodebaseName,
    campaign: Option<Campaign>,
    role: Option<Role>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    info!(
        "smart protocol request codebase={} campaign={:?} role={:?}",
        codebase, campaign, role
    );

    if !state.database.validate_codebase(&codebase).await? {
        warn!("unknown codebase: {}", codebase);
        return Err(BzrError::PathNotFound {
            path: codebase.into_string(),
        });
    }

    let allow_writes = state.resolve_allow_writes(&headers).await?;
    let repo_path = state.config.repository_path.join(&codebase);

    // Only a write-enabled request creates the shared repo on demand.
    let body_vec = body.to_vec();
    let response_bytes = tokio::task::spawn_blocking(move || {
        handle_exchange(
            &repo_path,
            campaign.as_deref(),
            role.as_deref(),
            allow_writes,
            &body_vec,
        )
    })
    .await
    .map_err(|e| BzrError::internal(format!("smart protocol task join: {}", e)))??;

    debug!("smart protocol response: {} bytes", response_bytes.len());

    Ok((
        StatusCode::OK,
        [("content-type", "application/octet-stream")],
        response_bytes,
    )
        .into_response())
}

/// `POST /:codebase/.bzr/smart`
pub async fn smart_protocol_codebase_handler(
    State(state): State<AppState>,
    Path(codebase): Path<CodebaseName>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    smart_protocol_dispatch(state, codebase, None, None, headers, body).await
}

/// `POST /:codebase/:campaign/.bzr/smart`
pub async fn smart_protocol_campaign_handler(
    State(state): State<AppState>,
    Path((codebase, campaign)): Path<(CodebaseName, Campaign)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    smart_protocol_dispatch(state, codebase, Some(campaign), None, headers, body).await
}

/// `POST /:codebase/:campaign/:role/.bzr/smart`
pub async fn smart_protocol_role_handler(
    State(state): State<AppState>,
    Path((codebase, campaign, role)): Path<(CodebaseName, Campaign, Role)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    smart_protocol_dispatch(state, codebase, Some(campaign), Some(role), headers, body).await
}

#[cfg(test)]
mod tests {
    //! End-to-end integration tests for the bzr-store public app.
    //!
    //! These boot the real `create_applications(...)` stack against a throw-
    //! away Postgres database and a throw-away vcs directory, then send HTTP
    //! requests directly to the router. They're the Rust counterpart
    //! to Python `tests/test_bzr_store.py`.
    //!
    //! The tests exercise:
    //!
    //! * `GET /bzr/` content-negotiation (JSON, plain text, and HTML).
    //! * Smart protocol `POST /bzr/{codebase}/.bzr/smart` for a codebase
    //!   that exists in the `codebase` table: asserts a 200, and that an
    //!   anonymous read creates no shared repo at `<vcs_path>/{codebase}/.bzr`.
    //! * Smart protocol `POST /bzr/{codebase}/.bzr/smart` for an unknown
    //!   codebase — asserts a 404.

    use crate::test_helpers::*;
    use crate::web::create_applications;
    use axum::body::Body;
    use axum::http::Request;
    use janitor::test_with_database;
    use tempfile::TempDir;

    test_with_database! {
        schema = Core;
        async fn test_public_repo_list_json(test_db: TestDatabase) {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir_all(tmp.path().join("alpha")).unwrap();
            std::fs::create_dir_all(tmp.path().join("beta")).unwrap();

            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let resp = send(&public, get_accept("/bzr/", "application/json")).await;
            assert_eq!(resp.status(), 200);
            let body: Vec<String> = body_json(resp).await;
            assert_eq!(body, vec!["alpha".to_string(), "beta".to_string()]);
        }
    }

    test_with_database! {
        schema = Core;
        async fn test_public_repo_list_text(test_db: TestDatabase) {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir_all(tmp.path().join("gamma")).unwrap();

            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let resp = send(&public, get_accept("/bzr/", "text/plain")).await;
            assert_eq!(resp.status(), 200);
            let text = body_text(resp).await;
            assert_eq!(text, "gamma\n");
        }
    }

    test_with_database! {
        schema = Core;
        async fn test_public_repo_list_html(test_db: TestDatabase) {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir_all(tmp.path().join("foo")).unwrap();

            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            // Accept */* should pick HTML.
            let resp = send(&public, get_accept("/bzr/", "*/*")).await;
            assert_eq!(resp.status(), 200);
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            assert!(
                content_type.starts_with("text/html"),
                "expected text/html for Accept */*, got {}",
                content_type
            );
            let text = body_text(resp).await;
            assert!(text.contains("Bazaar Repositories"), "body: {}", text);
            assert!(
                text.contains("foo"),
                "expected codebase 'foo' listed in HTML: {}",
                text
            );
            // Loggerhead-browseable: links point at /bzr/<codebase>/.
            assert!(
                text.contains("/bzr/foo/"),
                "expected href=\"/bzr/foo/\" in HTML: {}",
                text
            );
        }
    }

    test_with_database! {
        schema = Core;
        async fn test_public_smart_protocol_unknown_codebase_404(test_db: TestDatabase) {
            let tmp = TempDir::new().unwrap();
            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let resp = send(&public, post("/bzr/ghost/.bzr/smart", b"hello".to_vec())).await;
            assert_eq!(resp.status(), 404);
        }
    }

    // Public smart protocol with HTTP Basic credentials for a known worker
    // reaches the write path without panicking. Complementary to the
    // anonymous test above — here we exercise `is_worker_request` +
    // `resolve_allow_writes` flowing through to the PyO3 handler with
    // `allow_writes=true` (which means the `transport.ensure_base()` calls
    // on the campaign/role sub-paths run, so the directory structure is
    // created on disk).
    test_with_database! {
        schema = Core;
        async fn test_public_smart_protocol_worker_auth_creates_subpaths(test_db: TestDatabase) {
            seed_codebase(test_db.pool(), "foo").await;
            seed_worker(test_db.pool(), "alice", "s3cret").await;

            let tmp = TempDir::new().unwrap();
            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let req = Request::post("/bzr/foo/campaign/main/.bzr/smart")
                .header("Authorization", basic_auth("alice", "s3cret"))
                .body(Body::from(b"bzr request 3\nhello\n".to_vec()))
                .unwrap();
            let resp = send(&public, req).await;
            assert_eq!(resp.status(), 200);

            // With allow_writes=true the campaign/role transport sub-paths
            // get created via `ensure_base()`. With the shared repo's layout
            // that means `<tmp>/foo/campaign/main/` exists on disk.
            let sub = tmp.path().join("foo").join("campaign").join("main");
            assert!(
                sub.exists(),
                "expected write path to create {}",
                sub.display()
            );
        }
    }

    // End-to-end smoke test equivalent to Python `test_fetch_format`: a
    // known codebase + known campaign + known role returns 200 when the
    // smart protocol runs to completion, even if the client's payload is
    // malformed — Breezy's factory returns a smart-protocol-framed error
    // body rather than surfacing as an HTTP error. This proves (1) the
    // PyO3 -> Breezy happy path runs without panicking, (2) a read-only
    // (anonymous) request creates nothing under `<vcs_path>/foo`, and (3)
    // unknown protocol payloads round-trip as smart-protocol error responses.
    test_with_database! {
        schema = Core;
        async fn test_public_smart_protocol_runs_to_completion(test_db: TestDatabase) {
            seed_codebase(test_db.pool(), "foo").await;

            let tmp = TempDir::new().unwrap();
            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let resp = send(
                &public,
                post("/bzr/foo/campaign/main/.bzr/smart", b"bzr request 3\nhello\n".to_vec()),
            )
            .await;
            assert_eq!(resp.status(), 200);
            let body = body_bytes(resp).await;
            // Smart-protocol error responses start with the literal `b"error\x01"`
            // (see `breezy.bzr.smart.message`). Assert on the prefix only —
            // the textual part is emitted by Breezy and may drift.
            let prefix = b"error\x01";
            assert_eq!(&body[..prefix.len()], prefix, "body did not start with smart-protocol error framing: {:?}", body);

            // An anonymous request is read-only and must create nothing on disk.
            assert_eq!(dir_names(tmp.path()), Vec::<String>::new());
        }
    }

    /// Sorted names of the entries in `dir`.
    fn dir_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Lay out `store/{foo,two}` and `canary/secret.txt` next to the store.
    fn make_store_with_canary(tmp: &std::path::Path) -> std::path::PathBuf {
        let store = tmp.join("store");
        std::fs::create_dir_all(store.join("foo")).unwrap();
        std::fs::write(store.join("foo").join("README"), "hello\n").unwrap();
        std::fs::create_dir_all(store.join("two")).unwrap();
        std::fs::write(store.join("two").join("t"), "SIBLING\n").unwrap();
        std::fs::create_dir_all(tmp.join("canary")).unwrap();
        std::fs::write(tmp.join("canary").join("secret.txt"), "CANARY\n").unwrap();
        store
    }

    test_with_database! {
        schema = Core;
        async fn test_public_smart_protocol_get_stays_in_codebase(test_db: TestDatabase) {
            seed_codebase(test_db.pool(), "foo").await;

            let tmp = TempDir::new().unwrap();
            let store = make_store_with_canary(tmp.path());
            let cfg = build_config(&store, test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let url = "/bzr/foo/.bzr/smart";
            let resp = send(&public, post(url, b"get\x01./README\n".to_vec())).await;
            assert_eq!(resp.status(), 200);
            assert_eq!(body_text(resp).await, "ok\n6\nhello\ndone\n");
            for (req, tail) in [
                (&b"get\x01./%2e%2e/two/t\n"[..], "/foo/two/t\n"),
                (
                    b"get\x01./%2e%2e/%2e%2e/canary/secret.txt\n",
                    "/foo/canary/secret.txt\n",
                ),
            ] {
                let resp = send(&public, post(url, req.to_vec())).await;
                assert_eq!(resp.status(), 200);
                let body = body_text(resp).await;
                assert!(
                    body.starts_with("NoSuchFile\x01") && body.ends_with(tail),
                    "{body:?}"
                );
            }
        }
    }

    test_with_database! {
        schema = Core;
        async fn test_admin_smart_protocol_mkdir_stays_in_codebase(test_db: TestDatabase) {
            seed_codebase(test_db.pool(), "foo").await;

            let tmp = TempDir::new().unwrap();
            let store = make_store_with_canary(tmp.path());
            let cfg = build_config(&store, test_db_url(&test_db));
            let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            let resp = send(
                &admin,
                post(
                    "/foo/.bzr/smart",
                    b"mkdir\x01./%2e%2e/%2e%2e/canary/evildir\x01\n".to_vec(),
                ),
            )
            .await;
            assert_eq!(resp.status(), 200);
            let body = body_text(resp).await;
            assert!(
                body.starts_with("NoSuchFile\x01") && body.ends_with("/foo/canary/evildir\n"),
                "{body:?}"
            );
            assert_eq!(dir_names(&tmp.path().join("canary")), vec!["secret.txt"]);
        }
    }

    test_with_database! {
        schema = Core;
        async fn test_public_invalid_identifiers_400(test_db: TestDatabase) {
            seed_codebase(test_db.pool(), "foo").await;

            let tmp = TempDir::new().unwrap();
            let cfg = build_config(tmp.path(), test_db_url(&test_db));
            let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
                .await
                .unwrap();

            for path in [
                "/bzr/Ghost/.bzr/smart",
                "/bzr/foo/..%2Fetc/.bzr/smart",
                "/bzr/foo/Campaign/main/.bzr/smart",
                "/bzr/foo/campaign//.bzr/smart",
                "/bzr/foo/campaign/Main/.bzr/smart",
                "/bzr/foo/campaign/main_1/.bzr/smart",
            ] {
                let resp = send(&public, post(path, b"hello".to_vec())).await;
                assert_eq!(resp.status(), 400, "{}", path);
            }
            for path in ["/bzr/Ghost", "/bzr/Ghost/changes"] {
                let resp = send(&public, get(path)).await;
                assert_eq!(resp.status(), 400, "{}", path);
            }
        }
    }
}
