//! Git HTTP smart protocol and range-query handlers.

use crate::error::{GitStoreError, Result};
use axum::{
    body::Body,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use futures_util::StreamExt;
use janitor::state::{is_shared_repository, shared_repository};
use janitor_types::api::git_store::{GitPerson, LogEntry, LogResponse, RevisionInfoEntry};
use janitor_types::CodebaseName;
use serde::Deserialize;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Default)]
pub struct AuthContext {
    pub worker_name: Option<String>,
    pub allow_writes: bool,
}

/// `old` and `new` are validated manually so missing values give a
/// Python-compatible 400 "need both old and new" rather than axum's
/// default 422 rejection body.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DiffQuery {
    /// Commit to diff from; required.
    old: Option<String>,
    /// Commit to diff to; required.
    new: Option<String>,
    /// Only include changes to this path.
    path: Option<String>,
}

#[utoipa::path(
    get,
    path = "/{codebase}/diff",
    params(("codebase" = CodebaseName, Path, description = "Codebase name"), DiffQuery),
    responses(
        (status = 200, description = "Diff between the two commits", body = String, content_type = "text/x-diff"),
        (status = 400, description = "Missing or invalid commit", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 404, description = "Commit not found", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 408, description = "Generating the diff took too long", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 500, description = "Generating the diff failed", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 503, description = "The repository is not available locally", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
    )
)]
pub async fn git_diff(
    State(state): State<crate::web::AppState>,
    Path(codebase): Path<CodebaseName>,
    Query(params): Query<DiffQuery>,
) -> Result<Response> {
    let (old, new) = match (params.old, params.new) {
        (Some(o), Some(n)) => (o, n),
        _ => {
            return Err(GitStoreError::BadRequest(
                "need both old and new".to_string(),
            ));
        }
    };

    let repo_path = state.repo_manager.repo_path(&codebase);

    // Python order: missing repo dir before SHA validity.
    if !repo_path.is_dir() {
        return Err(GitStoreError::LocalRepositoryUnavailable(codebase));
    }

    if !is_valid_hexsha(&old) || !is_valid_hexsha(&new) {
        return Err(GitStoreError::BadRequest(
            "invalid shas specified".to_string(),
        ));
    }

    // The diff is generated on a blocking thread and handed over in
    // chunks so large diffs stream rather than being buffered whole.
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let path = params.path;
    tokio::task::spawn_blocking(move || {
        if let Err(e) = write_diff(&repo_path, &codebase, &old, &new, path.as_deref(), &tx) {
            warn!("git diff failed: {}", e);
            // A send failure means the client has gone away.
            let _ = tx.blocking_send(Err(e));
        }
    });

    // Wait for the first chunk before writing headers so an immediate
    // failure (missing commit, broken repo) still surfaces as an error
    // status rather than a 200 with a truncated/empty body.
    let timeout = std::time::Duration::from_secs(state.config.git.git_timeout);
    let first_chunk = match tokio::time::timeout(timeout, rx.recv()).await {
        Err(_) => return Err(GitStoreError::DiffTimeout),
        // Empty diff is legitimate (identical trees).
        Ok(None) => bytes::Bytes::new(),
        Ok(Some(Err(e))) => return Err(e),
        Ok(Some(Ok(chunk))) => chunk,
    };

    let first = futures_util::stream::once(async move { Ok(first_chunk) });
    let rest = futures_util::stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item.map_err(std::io::Error::other), rx))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/x-diff")
        .body(Body::from_stream(first.chain(rest)))
        .map_err(GitStoreError::HttpLibError)
}

type DiffChunk = Result<bytes::Bytes>;

fn diff_failed(e: git2::Error) -> GitStoreError {
    GitStoreError::GitDiffFailed(e.message().to_string())
}

/// Look up the tree of the commit `sha`.
fn revision_tree<'repo>(
    repo: &'repo git2::Repository,
    codebase: &CodebaseName,
    sha: &str,
) -> Result<git2::Tree<'repo>> {
    let oid = git2::Oid::from_str(sha).map_err(diff_failed)?;
    ensure_revision_present(repo, codebase, oid)?;
    repo.find_object(oid, None)
        .and_then(|object| object.peel_to_tree())
        .map_err(diff_failed)
}

/// Write a unified diff between the trees of `old` and `new` to `tx`,
/// in chunks of roughly `DIFF_CHUNK_SIZE` bytes.
fn write_diff(
    repo_path: &std::path::Path,
    codebase: &CodebaseName,
    old: &str,
    new: &str,
    path: Option<&str>,
    tx: &tokio::sync::mpsc::Sender<DiffChunk>,
) -> Result<()> {
    const DIFF_CHUNK_SIZE: usize = 8192;

    let repo = git2::Repository::open(repo_path).map_err(diff_failed)?;
    let old_tree = revision_tree(&repo, codebase, old)?;
    let new_tree = revision_tree(&repo, codebase, new)?;
    let mut opts = git2::DiffOptions::new();
    if let Some(path) = path {
        opts.pathspec(path);
    }
    let mut diff = repo
        .diff_tree_to_tree(Some(&old_tree), Some(&new_tree), Some(&mut opts))
        .map_err(diff_failed)?;
    diff.find_similar(None).map_err(diff_failed)?;

    let mut buf = Vec::with_capacity(DIFF_CHUNK_SIZE);
    let mut client_gone = false;
    let result = diff.print(git2::DiffFormat::Patch, |_delta, _hunk, line| {
        if matches!(line.origin(), '+' | '-' | ' ') {
            buf.push(line.origin() as u8);
        }
        buf.extend_from_slice(line.content());
        if buf.len() >= DIFF_CHUNK_SIZE
            && tx
                .blocking_send(Ok(std::mem::take(&mut buf).into()))
                .is_err()
        {
            client_gone = true;
            return false;
        }
        true
    });
    if client_gone {
        return Ok(());
    }
    result.map_err(diff_failed)?;
    if !buf.is_empty() {
        let _ = tx.blocking_send(Ok(buf.into()));
    }
    Ok(())
}

/// True for a 40-char lowercase or uppercase hex string. Matches
/// dulwich's `valid_hexsha` semantics used by Python.
fn is_valid_hexsha(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Run blocking git2 work on the blocking pool, bounded by `timeout_secs`.
async fn run_blocking<T, F>(timeout_secs: u64, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        tokio::task::spawn_blocking(f),
    )
    .await
    .map_err(|_| GitStoreError::Timeout)?
    .map_err(|e| GitStoreError::Other(e.into()))?
}

fn ensure_revision_present(
    repo: &git2::Repository,
    codebase: &CodebaseName,
    revision: git2::Oid,
) -> Result<()> {
    match repo.find_object(revision, None) {
        Ok(_) => Ok(()),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Err(GitStoreError::RevisionNotFound {
            codebase: codebase.clone(),
            revision: revision.to_string(),
        }),
        Err(e) => Err(e.into()),
    }
}

/// Commits reachable from `new` but not from `old`, ordered like
/// `git log` (newest first) unless `sorting` says otherwise.
fn walk_range(
    repo: &git2::Repository,
    old: Option<git2::Oid>,
    new: git2::Oid,
    sorting: git2::Sort,
) -> std::result::Result<Vec<git2::Commit<'_>>, git2::Error> {
    let mut walk = repo.revwalk()?;
    walk.set_sorting(sorting)?;
    walk.push(new)?;
    if let Some(old) = old {
        walk.hide(old)?;
    }
    walk.map(|oid| repo.find_commit(oid?)).collect()
}

fn commit_message(commit: &git2::Commit) -> String {
    String::from_utf8_lossy(commit.message_bytes())
        .trim()
        .to_string()
}

/// `old` and `new` are validated manually so missing values give a
/// Python-compatible 400 "need both old and new" rather than axum's
/// default 422 rejection body.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RevisionInfoQuery {
    /// Exclusive lower bound; required. All zeros means "from the root".
    old: Option<String>,
    /// Inclusive upper bound; required.
    new: Option<String>,
}

/// All-zeros SHA: "walk from the root of `new`, don't exclude anything".
const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

/// Return the commits in `old..new` (newest-first) as a JSON array of
/// `{commit-id, revision-id, link, message}`, matching what
/// `py/janitor/site/cupboard/review.py::get_revision_info` expects.
#[utoipa::path(
    get,
    path = "/{codebase}/revision-info",
    params(("codebase" = CodebaseName, Path, description = "Codebase name"), RevisionInfoQuery),
    responses(
        (status = 200, description = "Commits in `old..new`, newest first", body = Vec<RevisionInfoEntry>),
        (status = 400, description = "Missing or invalid commit", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 404, description = "Commit not found", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 500, description = "Internal error", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 503, description = "The repository is not available locally", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
    )
)]
pub async fn revision_info(
    State(state): State<crate::web::AppState>,
    Path(codebase): Path<CodebaseName>,
    Query(params): Query<RevisionInfoQuery>,
) -> Result<Response> {
    let (old, new) = match (params.old, params.new) {
        (Some(o), Some(n)) => (o, n),
        _ => {
            return Err(GitStoreError::BadRequest(
                "need both old and new".to_string(),
            ));
        }
    };

    let repo_path = state.repo_manager.repo_path(&codebase);
    // Python order: check repo dir before SHA validity.
    if !repo_path.is_dir() {
        return Err(GitStoreError::LocalRepositoryUnavailable(codebase));
    }
    if !is_valid_hexsha(&old) || !is_valid_hexsha(&new) {
        return Err(GitStoreError::BadRequest(
            "invalid shas specified".to_string(),
        ));
    }

    let path_prefix = state.config.git.path_prefix.clone();
    let result = run_blocking(state.config.git.git_timeout, move || {
        let repo = git2::Repository::open(&repo_path)?;
        let new = git2::Oid::from_str(&new)?;
        ensure_revision_present(&repo, &codebase, new)?;
        let old = if old == ZERO_SHA {
            None
        } else {
            let old = git2::Oid::from_str(&old)?;
            ensure_revision_present(&repo, &codebase, old)?;
            Some(old)
        };
        let entries = walk_range(&repo, old, new, git2::Sort::TOPOLOGICAL | git2::Sort::TIME)?
            .into_iter()
            .map(|commit| {
                let sha = commit.id().to_string();
                RevisionInfoEntry {
                    revision_id: format!("git-v1:{}", sha),
                    link: format!("{}/{}/commit/{}/", path_prefix, codebase, sha),
                    message: commit_message(&commit),
                    commit_id: sha,
                }
            })
            .collect::<Vec<_>>();
        Ok(entries)
    })
    .await;

    // Mirror Python's `MissingCommitError` branch: on a missing commit
    // return 404 with a JSON body of `{}` so callers can `.json()` the
    // response uniformly.
    let entries = match result {
        Ok(entries) => entries,
        Err(GitStoreError::RevisionNotFound { .. }) => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .map_err(GitStoreError::HttpLibError);
        }
        Err(e) => return Err(e),
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&entries).map_err(|e| GitStoreError::Other(e.into()))?,
        ))
        .map_err(GitStoreError::HttpLibError)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LogQuery {
    /// Exclusive lower bound. Absent means "from the root of `new`".
    old: Option<String>,
    /// Inclusive upper bound.
    new: String,
}

/// Commits in `old..new` (or everything reachable from `new` when
/// `old` is absent), oldest first, with author info and message.
#[utoipa::path(
    get,
    path = "/{codebase}/log",
    params(("codebase" = CodebaseName, Path, description = "Codebase name"), LogQuery),
    responses(
        (status = 200, description = "Commits in `old..new`, oldest first", body = LogResponse),
        (status = 400, description = "Invalid commit", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 404, description = "Commit not found", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 500, description = "Internal error", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
        (status = 503, description = "The repository is not available locally", body = String, content_type = "text/plain", headers(("X-Janitor-Error" = String, description = "Class of the error"))),
    )
)]
pub async fn git_log(
    State(state): State<crate::web::AppState>,
    Path(codebase): Path<CodebaseName>,
    Query(params): Query<LogQuery>,
) -> Result<Response> {
    crate::repository::RepositoryManager::validate_sha(&params.new)?;
    let old = match params.old.as_deref() {
        Some(old) if !old.is_empty() => {
            crate::repository::RepositoryManager::validate_sha(old)?;
            Some(git2::Oid::from_str(old)?)
        }
        _ => None,
    };
    let new = git2::Oid::from_str(&params.new)?;

    let repo_path = state.repo_manager.repo_path(&codebase);
    if !repo_path.exists() {
        return Err(GitStoreError::LocalRepositoryUnavailable(codebase));
    }

    let commits = run_blocking(state.config.git.git_timeout, move || {
        let repo = git2::Repository::open(&repo_path)?;
        let commits = walk_range(
            &repo,
            old,
            new,
            git2::Sort::TOPOLOGICAL | git2::Sort::TIME | git2::Sort::REVERSE,
        )?
        .into_iter()
        .map(|commit| {
            let author = commit.author();
            LogEntry {
                sha: commit.id().to_string(),
                author: GitPerson {
                    name: String::from_utf8_lossy(author.name_bytes()).into_owned(),
                    email: String::from_utf8_lossy(author.email_bytes()).into_owned(),
                    timestamp: author.when().seconds(),
                },
                message: commit_message(&commit),
            }
        })
        .collect();
        Ok(commits)
    })
    .await?;

    let body = LogResponse { commits };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(&body).map_err(|e| GitStoreError::Other(e.into()))?,
        ))
        .map_err(GitStoreError::HttpLibError)
}

async fn extract_auth_context(
    headers: &HeaderMap,
    state: &crate::web::AppState,
) -> Result<AuthContext> {
    if state.role == crate::web::AppRole::Admin {
        return Ok(AuthContext {
            allow_writes: true,
            worker_name: None,
        });
    }

    let worker_name = crate::web::is_worker_request(&state.db_manager, headers).await?;
    Ok(AuthContext {
        allow_writes: worker_name.is_some(),
        worker_name,
    })
}

fn validate_git_service(service: &str, auth_context: &AuthContext) -> Result<()> {
    match service {
        "git-upload-pack" => Ok(()),
        "git-receive-pack" => {
            // Return 401 rather than 403 so clients with credentials
            // retry once challenged. Without the 401, breezy/dulwich
            // treat 403 as terminal.
            if auth_context.allow_writes {
                info!(
                    "receive-pack allowed for {}",
                    auth_context.worker_name.as_deref().unwrap_or("admin")
                );
                Ok(())
            } else {
                Err(GitStoreError::AuthenticationFailed)
            }
        }
        // Python `_git_check_service` raises HTTPForbidden here.
        _ => Err(GitStoreError::PermissionDenied),
    }
}

/// Copy the request headers into the CGI env dict as `HTTP_*`,
/// filtering out hop-by-hop headers (RFC 7230 §6.1) that describe the
/// connection to the proxy, not the end-to-end request.
///
/// `Content-Encoding` is kept: the body reaches git as the client sent
/// it, and git inflates a gzip body itself when it sees the header.
///
/// Pulled out so it can be unit-tested without spawning a real
/// subprocess.
fn forward_request_headers(headers: &HeaderMap, env_vars: &mut HashMap<String, String>) {
    for (name, value) in headers.iter() {
        if is_hop_by_hop(name.as_str()) {
            continue;
        }
        if let Ok(value_str) = value.to_str() {
            let env_name = format!("HTTP_{}", name.as_str().replace('-', "_").to_uppercase());
            env_vars.insert(env_name, value_str.to_string());
        }
    }
}

/// RFC 7230 §6.1 hop-by-hop header names. These describe the single
/// connection to the proxy and must not be forwarded to the CGI
/// program or echoed back from it.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Only the smart HTTP protocol is served: ref discovery
/// (`info/refs?service=...`) and the two RPC endpoints. `method` is the
/// request method and `subpath` is the path after the `/{codebase}/`
/// prefix (without a leading slash).
fn is_git_http_subpath(method: &axum::http::Method, subpath: &str, service: Option<&str>) -> bool {
    match (method.as_str(), subpath) {
        ("POST", "git-upload-pack") | ("POST", "git-receive-pack") => true,
        ("GET", "info/refs") => service.is_some(),
        _ => false,
    }
}

/// Strip breezy's `,branch=<role>` segment parameter (both the
/// literal and URL-encoded forms). Breezy sends these for colocated
/// branches but git-store keys codebases on the bare name.
fn strip_branch_segment(segment: &str) -> &str {
    for marker in [",branch=", "%2Cbranch%3D", "%2cbranch%3d"] {
        if let Some(idx) = segment.find(marker) {
            return &segment[..idx];
        }
    }
    segment
}

const GIT_BACKEND_CHUNK_SIZE: usize = 65536;
const GIT_BACKEND_TERM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const GIT_BACKEND_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Signal the whole process group. A missing group (ESRCH) is treated
/// as success: it just means the backend already exited. Any other
/// errno is logged and swallowed -- we never want to panic trying to
/// clean up a child.
#[cfg(unix)]
fn signal_backend_group(raw_pid: u32, signal: nix::sys::signal::Signal) {
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;
    match killpg(Pid::from_raw(raw_pid as i32), signal) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(e) => warn!(
            "git http-backend: failed to {} process group {}: {}",
            signal, raw_pid, e
        ),
    }
}

/// Wait up to `limit` for the backend to exit. Returns `true` if it
/// did.
async fn wait_backend(process: &mut tokio::process::Child, limit: std::time::Duration) -> bool {
    tokio::time::timeout(limit, process.wait()).await.is_ok()
}

/// Scope guard: on drop, if `finish` is set, read the rest of the
/// http-backend's output and wait for the backend to exit. Otherwise
/// SIGTERM its process group, wait up to `GIT_BACKEND_TERM_TIMEOUT`,
/// then SIGKILL and wait up to `GIT_BACKEND_REAP_TIMEOUT`. SIGTERM
/// first lets git remove its own ref lockfiles.
struct BackendReaper {
    process: Option<tokio::process::Child>,
    stdout: Option<tokio::io::BufReader<tokio::process::ChildStdout>>,
    finish: bool,
}

impl BackendReaper {
    fn new(
        process: tokio::process::Child,
        stdout: tokio::process::ChildStdout,
        finish: bool,
    ) -> Self {
        Self {
            process: Some(process),
            stdout: Some(tokio::io::BufReader::new(stdout)),
            finish,
        }
    }

    fn stdout(&mut self) -> &mut tokio::io::BufReader<tokio::process::ChildStdout> {
        self.stdout.as_mut().expect("only taken on drop")
    }

    /// The rest of the backend's output, in chunks. The backend is
    /// reaped once the stream ends or is dropped.
    fn into_stream(self) -> impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>> {
        futures_util::stream::try_unfold(self, |mut reaper| async move {
            let mut buf = bytes::BytesMut::with_capacity(GIT_BACKEND_CHUNK_SIZE);
            let n = reaper
                .stdout()
                .read_buf(&mut buf)
                .await
                .inspect_err(|e| warn!("read git body: {}", e))?;
            Ok((n > 0).then(|| (buf.freeze(), reaper)))
        })
    }
}

impl Drop for BackendReaper {
    fn drop(&mut self) {
        let Some(mut process) = self.process.take() else {
            return;
        };
        if matches!(process.try_wait(), Ok(Some(_))) {
            return;
        }
        let stdout = if self.finish {
            self.stdout.take()
        } else {
            None
        };
        tokio::spawn(async move { reap_backend(&mut process, stdout).await });
    }
}

async fn reap_backend(
    process: &mut tokio::process::Child,
    stdout: Option<tokio::io::BufReader<tokio::process::ChildStdout>>,
) {
    let Some(raw_pid) = process.id() else {
        // Already reaped by someone else; just surface any error.
        if let Err(e) = process.wait().await {
            warn!("git http-backend wait failed: {}", e);
        }
        return;
    };

    #[cfg(unix)]
    {
        use nix::sys::signal::Signal;
        // Drain git's output so it doesn't block on write, then wait for it to finish the push.
        if let Some(mut stdout) = stdout {
            tokio::spawn(async move {
                if let Err(e) = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await {
                    debug!("git http-backend output after the client left: {}", e);
                }
            });
            if let Err(e) = process.wait().await {
                warn!("git http-backend wait failed: {}", e);
            }
            return;
        }
        signal_backend_group(raw_pid, Signal::SIGTERM);
        if wait_backend(process, GIT_BACKEND_TERM_TIMEOUT).await {
            return;
        }
        signal_backend_group(raw_pid, Signal::SIGKILL);
        if !wait_backend(process, GIT_BACKEND_REAP_TIMEOUT).await {
            warn!(
                "git http-backend session {} still alive {}s after SIGKILL",
                raw_pid,
                GIT_BACKEND_REAP_TIMEOUT.as_secs()
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = process.start_kill();
        let _ = wait_backend(process, GIT_BACKEND_REAP_TIMEOUT).await;
    }
}

/// Write-error kinds treated as git closing the pipe.
fn is_expected_stdin_close(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
    )
}

/// Wait until `feeder` has handed the request body to git, and return
/// what git wrote in the meantime, so that it never blocks on a full pipe.
/// Returns early if git closes its output first.
async fn read_until_fed(
    reader: &mut tokio::io::BufReader<tokio::process::ChildStdout>,
    mut feeder: tokio::task::JoinHandle<()>,
) -> std::io::Result<bytes::BytesMut> {
    let mut early = bytes::BytesMut::new();
    loop {
        tokio::select! {
            fed = &mut feeder => {
                fed.map_err(std::io::Error::other)?;
                return Ok(early);
            }
            n = reader.read_buf(&mut early) => {
                if n? == 0 {
                    return Ok(early);
                }
            }
        }
    }
}

/// Delegate smart-protocol requests to `git http-backend`.
pub async fn git_backend(
    State(state): State<crate::web::AppState>,
    req: Request,
) -> Result<Response> {
    let uri = req.uri().clone();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body = req.into_body();

    // The public app serves under the path prefix, the admin app at the root.
    let path = uri.path();
    let path = match state.role {
        crate::web::AppRole::Public => path
            .strip_prefix(state.config.git.path_prefix.as_str())
            .unwrap_or(path),
        crate::web::AppRole::Admin => path,
    };
    let path_trimmed = path.trim_start_matches('/');
    let path_segments: Vec<&str> = path_trimmed.split('/').collect();

    if path_segments.is_empty() || path_segments[0].is_empty() {
        return Err(GitStoreError::HttpError(
            "Missing codebase in path".to_string(),
        ));
    }

    let mut codebase =
        crate::web::parse_codebase(strip_branch_segment(path_segments[0]).to_string())?;
    let subpath = if path_segments.len() > 1 {
        path_segments[1..].join("/")
    } else {
        String::new()
    };

    let query_string = uri.query().unwrap_or("");
    let query_params: HashMap<String, String> =
        serde_urlencoded::from_str(query_string).unwrap_or_default();
    let service = query_params.get("service");

    if !is_git_http_subpath(&method, &subpath, service.map(String::as_str)) {
        return Err(GitStoreError::GitPathNotFound(subpath));
    }

    debug!("git http-backend: {} {} {}", method, codebase, subpath);

    let auth_context = extract_auth_context(&headers, &state).await?;

    let pool = state.db_manager.pool();
    let mut is_codebase = state.db_manager.codebase_exists(&codebase).await?;
    if !is_codebase {
        // Clone URLs conventionally end in .git.
        if let Some(name) = codebase.as_str().strip_suffix(".git") {
            codebase = crate::web::parse_codebase(name.to_string())?;
            is_codebase = state.db_manager.codebase_exists(&codebase).await?;
        }
    }
    if !is_codebase && !is_shared_repository(pool, &codebase).await? {
        warn!("codebase {} not found in database", codebase);
        return Err(GitStoreError::RepositoryNotFound(codebase));
    }

    let repo_path = state.repo_manager.repo_path(&codebase);
    if !is_codebase {
        state.repo_manager.open_or_create_shared(&codebase)?;
    } else if !repo_path.exists() {
        info!("auto-creating repository for {}", codebase);
        state.repo_manager.open_or_create(&codebase)?;
    }

    // Extract request information
    let method_str = method.as_str();

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if let Some(service) = service {
        validate_git_service(service, &auth_context)?;
        if service == "git-receive-pack" && is_codebase {
            if let Some(shared) = shared_repository(pool, &codebase).await? {
                state.repo_manager.borrow_objects(&codebase, &shared)?;
            }
        }
    }

    // Setup Git HTTP backend process
    let mut cmd = Command::new("git");
    if auth_context.allow_writes {
        cmd.args(["-c", "http.receivepack=1"]);
    }
    cmd.args(["-c", "http.getanyfile=false"]);
    // Advertise just the branches of a shared repository to clients that push, not the
    // thousands of tags it may have.
    cmd.args(["-c", "core.alternateRefsPrefixes=refs/heads"]);
    cmd.arg("http-backend");

    // Setup environment variables for Git HTTP backend
    let mut env_vars = HashMap::new();
    env_vars.insert("GIT_HTTP_EXPORT_ALL".to_string(), "true".to_string());
    env_vars.insert("REQUEST_METHOD".to_string(), method_str.to_string());
    env_vars.insert("CONTENT_TYPE".to_string(), content_type.to_string());
    // Pass on only the checked service, so git reads the query as we did.
    let git_query = service
        .map(|s| format!("service={}", s))
        .unwrap_or_default();
    env_vars.insert("QUERY_STRING".to_string(), git_query);

    // Set the repository path
    let full_path = repo_path.join(subpath.trim_start_matches('/'));
    env_vars.insert(
        "PATH_TRANSLATED".to_string(),
        full_path.display().to_string(),
    );
    env_vars.insert(
        "GIT_PROJECT_ROOT".to_string(),
        repo_path.display().to_string(),
    );
    // git-http-backend refuses to run without PATH_INFO even when
    // GIT_PROJECT_ROOT is set.
    env_vars.insert(
        "PATH_INFO".to_string(),
        format!("/{}", subpath.trim_start_matches('/')),
    );

    forward_request_headers(&headers, &mut env_vars);
    // Without a body there is nothing to inflate, and git fails if told to.
    if method != axum::http::Method::POST {
        env_vars.remove("HTTP_CONTENT_ENCODING");
    }

    for (key, value) in env_vars {
        cmd.env(key, value);
    }

    // No `kill_on_drop`: SIGKILL races git's last writes and
    // truncates the response for dulwich/breezy clients. Reaped via
    // the scope guard below instead.
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own session/group so grandchildren that inherit the
    // stdout/stderr pipes are reachable via killpg.
    #[cfg(unix)]
    cmd.process_group(0);

    let mut process = cmd
        .spawn()
        .map_err(|e| GitStoreError::Other(anyhow::anyhow!("failed to spawn git: {}", e)))?;

    // Feed the request body to git's stdin, closing it on EOF. A failing
    // read and a failing write are handled separately.
    let feeder = process.stdin.take().map(|mut stdin| {
        let mut body_stream = body.into_data_stream();
        // A bounded label: is_git_http_subpath only lets a POST through to the two services.
        let service = (method == axum::http::Method::POST).then(|| subpath.clone());
        tokio::spawn(async move {
            while let Some(chunk) = body_stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        if let Err(e) = stdin.write_all(&bytes).await {
                            if is_expected_stdin_close(e.kind()) {
                                debug!("git closed its stdin before the body ended: {}", e);
                            } else {
                                warn!("Error writing to git process stdin: {}", e);
                            }
                            break;
                        }
                    }
                    Err(e) => {
                        debug!("request body did not arrive in full: {}", e);
                        if let Some(service) = service {
                            metrics::counter!(
                                crate::web_utils::INCOMPLETE_REQUEST_BODIES_TOTAL,
                                "service" => service
                            )
                            .increment(1);
                        }
                        break;
                    }
                }
            }
        })
    });

    if let Some(stderr) = process.stderr.take() {
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                warn!("git http-backend stderr: {}", line);
            }
        });
    }

    let stdout = process
        .stdout
        .take()
        .ok_or_else(|| GitStoreError::Other(anyhow::anyhow!("no stdout on git process")))?;

    // A push is left to finish even if the client goes away.
    let mut reaper = BackendReaper::new(process, stdout, subpath == "git-receive-pack");
    let reader = reaper.stdout();

    let mut response_headers = HeaderMap::new();
    let mut status_code = StatusCode::OK;
    let mut content_length: Option<usize> = None;

    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| GitStoreError::Other(anyhow::anyhow!("read git response: {}", e)))?;

        if line.trim().is_empty() {
            break;
        }

        if let Some((key, value)) = line.trim().split_once(':') {
            let key = key.trim().to_string();
            let value = value.trim().to_string();

            if key.eq_ignore_ascii_case("status") {
                // CGI `Status: 200 OK` -> HTTP status line.
                if let Some(code_str) = value.split_whitespace().next() {
                    if let Ok(code) = code_str.parse::<u16>() {
                        status_code = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
                    }
                }
                continue;
            }
            // Don't echo hop-by-hop headers back to the client; axum
            // will set them according to the response body's framing.
            if is_hop_by_hop(&key) {
                continue;
            }
            if key.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok();
                if let Ok(header_value) = value.parse::<http::HeaderValue>() {
                    response_headers.insert(header::CONTENT_LENGTH, header_value);
                }
            } else if let Ok(header_name) = key.parse::<http::HeaderName>() {
                if let Ok(header_value) = value.parse::<http::HeaderValue>() {
                    response_headers.insert(header_name, header_value);
                }
            }
        }
    }

    let mut response = Response::builder().status(status_code);
    for (name, value) in response_headers.iter() {
        response = response.header(name, value);
    }

    // git writes its headers before it has read the request, but a proxy
    // that streams the request stops forwarding it once we answer.
    let early = match feeder {
        Some(feeder) => read_until_fed(reader, feeder)
            .await
            .map_err(|e| GitStoreError::Other(anyhow::anyhow!("read git body: {}", e)))?,
        None => bytes::BytesMut::new(),
    };

    let body = if let Some(length) = content_length {
        let mut buf = vec![0u8; length];
        let have = early.len().min(length);
        buf[..have].copy_from_slice(&early[..have]);
        reader
            .read_exact(&mut buf[have..])
            .await
            .map_err(|e| GitStoreError::Other(anyhow::anyhow!("read git body: {}", e)))?;
        Body::from(buf)
    } else {
        // The stream owns the reaper, so the backend outlives this
        // handler and is only reaped once the body has been sent or
        // the client has gone away.
        let early = (!early.is_empty()).then(|| Ok(early.freeze()));
        Body::from_stream(futures_util::stream::iter(early).chain(reaper.into_stream()))
    };

    Ok(response.body(body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forward_request_headers_keeps_content_encoding() {
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", "gzip".parse().unwrap());
        headers.insert(
            "content-type",
            "application/x-git-receive-pack-request".parse().unwrap(),
        );
        headers.insert("user-agent", "git/2.55".parse().unwrap());

        let mut env = HashMap::new();
        forward_request_headers(&headers, &mut env);

        assert_eq!(
            env.get("HTTP_CONTENT_ENCODING").map(String::as_str),
            Some("gzip")
        );
        assert_eq!(
            env.get("HTTP_CONTENT_TYPE").map(String::as_str),
            Some("application/x-git-receive-pack-request")
        );
        assert_eq!(
            env.get("HTTP_USER_AGENT").map(String::as_str),
            Some("git/2.55")
        );
    }

    #[test]
    fn test_forward_request_headers_strips_hop_by_hop() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", "close".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("upgrade", "h2c".parse().unwrap());
        headers.insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());

        let mut env = HashMap::new();
        forward_request_headers(&headers, &mut env);

        for banned in ["HTTP_CONNECTION", "HTTP_TRANSFER_ENCODING", "HTTP_UPGRADE"] {
            assert!(
                !env.contains_key(banned),
                "{} is hop-by-hop and must not be forwarded: {:?}",
                banned,
                env
            );
        }
        assert_eq!(
            env.get("HTTP_AUTHORIZATION").map(String::as_str),
            Some("Basic dXNlcjpwYXNz")
        );
    }

    #[test]
    fn test_is_hop_by_hop() {
        for h in [
            "Connection",
            "connection",
            "Keep-Alive",
            "Proxy-Authenticate",
            "Proxy-Authorization",
            "TE",
            "Trailer",
            "Transfer-Encoding",
            "Upgrade",
        ] {
            assert!(is_hop_by_hop(h), "should be hop-by-hop: {}", h);
        }
        for h in [
            "Content-Type",
            "Content-Length",
            "Authorization",
            "User-Agent",
        ] {
            assert!(!is_hop_by_hop(h), "should not be hop-by-hop: {}", h);
        }
    }

    #[test]
    fn test_is_git_http_subpath_smart_only() {
        use axum::http::Method;
        let get = Method::GET;
        let post = Method::POST;
        assert!(is_git_http_subpath(&post, "git-upload-pack", None));
        assert!(is_git_http_subpath(&post, "git-receive-pack", None));
        assert!(!is_git_http_subpath(&get, "git-upload-pack", None));
        assert!(is_git_http_subpath(
            &get,
            "info/refs",
            Some("git-upload-pack")
        ));
        // Dumb HTTP is not served.
        assert!(!is_git_http_subpath(&get, "info/refs", None));
        assert!(!is_git_http_subpath(&get, "HEAD", None));
        assert!(!is_git_http_subpath(&get, "objects/info/packs", None));
        assert!(!is_git_http_subpath(
            &get,
            "objects/pack/pack-0123456789abcdef0123456789abcdef01234567.pack",
            None
        ));
        assert!(!is_git_http_subpath(
            &get,
            "objects/pack/../x-0123456789abcdef0123456789abcdef01234567.pack",
            None
        ));
        assert!(!is_git_http_subpath(&get, "config", None));
        assert!(!is_git_http_subpath(&get, "", None));
    }

    #[test]
    fn test_is_valid_hexsha() {
        assert!(is_valid_hexsha("0123456789abcdef0123456789abcdef01234567"));
        assert!(is_valid_hexsha("ABCDEF0123456789ABCDEF0123456789ABCDEF01"));
        assert!(!is_valid_hexsha("tooshort"));
        assert!(!is_valid_hexsha("0123456789abcdef0123456789abcdef0123456g"));
        assert!(!is_valid_hexsha(""));
    }

    fn writer_ctx() -> AuthContext {
        AuthContext {
            worker_name: Some("worker-1".to_string()),
            allow_writes: true,
        }
    }

    fn reader_ctx() -> AuthContext {
        AuthContext {
            worker_name: None,
            allow_writes: false,
        }
    }

    #[test]
    fn test_validate_git_service_upload_pack_always_allowed() {
        assert!(validate_git_service("git-upload-pack", &reader_ctx()).is_ok());
        assert!(validate_git_service("git-upload-pack", &writer_ctx()).is_ok());
    }

    /// Receive-pack yields 401 (not 403) when unauthenticated, so
    /// breezy/dulwich retry with credentials.
    #[test]
    fn test_validate_git_service_receive_pack_requires_writer() {
        let result = validate_git_service("git-receive-pack", &reader_ctx());
        assert!(matches!(result, Err(GitStoreError::AuthenticationFailed)));

        let result = validate_git_service("git-receive-pack", &writer_ctx());
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_git_service_unknown_rejected() {
        let result = validate_git_service("git-future-service", &writer_ctx());
        assert!(matches!(result, Err(GitStoreError::PermissionDenied)));

        let result = validate_git_service("", &writer_ctx());
        assert!(matches!(result, Err(GitStoreError::PermissionDenied)));
    }
}
