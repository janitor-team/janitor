//! Integration tests exercising the admin and public apps end-to-end
//! against a throwaway Postgres database.
//!
//! The postgres backend is chosen at runtime:
//! * `TEST_DATABASE_URL` set -> connect to that URL (CI, local dev).
//! * Otherwise -> spin up a shared testcontainers postgres. Requires
//!   a working Docker daemon; tests skip cleanly if it can't start.
//! * `SKIP_DATABASE_TESTS=1` -> skip unconditionally.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body, Bytes};
use axum::http::Request;
use axum::response::Response;
use axum::Router;
use base64::Engine;
use futures_util::StreamExt as _;
use janitor::state::shared_repository;
use janitor_git_store::{
    browse::Browser,
    config::Config,
    database::DatabaseManager,
    repository::RepositoryManager,
    web::{self, AppRole, AppState},
    web_utils::HealthChecker,
};
use janitor_types::api::git_store::{LogResponse, RevisionInfoEntry};
use janitor_types::CodebaseName;
use sqlx::PgPool;
use tempfile::TempDir;
use testcontainers_modules::{
    postgres::Postgres as PostgresImage,
    testcontainers::{runners::AsyncRunner, ContainerAsync, ImageExt},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::OnceCell;
use tower::ServiceExt;
use uuid::Uuid;

/// Backend that admin databases are created in. Either an external
/// URL from `TEST_DATABASE_URL` or a testcontainers-managed instance
/// (kept alive for the whole test run via `OnceCell`).
struct PgBackend {
    admin_url: String,
    // Kept alive for the duration of the test binary; dropped when
    // the process exits so the container gets torn down.
    _container: Option<ContainerAsync<PostgresImage>>,
}

static BACKEND: OnceCell<Option<PgBackend>> = OnceCell::const_new();
static CORE_TEMPLATE: OnceCell<&'static str> = OnceCell::const_new();

const CORE_TEMPLATE_NAME: &str = "janitor_test_template_core";

/// Lazily create a template database with the core schema loaded.
/// Returns the template name, or `None` if setup failed. On failure the
/// cache is *not* poisoned, so a subsequent test may retry; the error is
/// logged so a schema regression doesn't masquerade as "no Postgres".
async fn ensure_core_template(backend: &PgBackend) -> Option<&'static str> {
    CORE_TEMPLATE
        .get_or_try_init(|| async {
            use sqlx::Executor;

            let admin_pool = PgPool::connect(&backend.admin_url).await?;
            let drop = format!("DROP DATABASE IF EXISTS \"{}\"", CORE_TEMPLATE_NAME);
            sqlx::query(sqlx::AssertSqlSafe(drop.as_str()))
                .execute(&admin_pool)
                .await?;
            let create = format!("CREATE DATABASE \"{}\"", CORE_TEMPLATE_NAME);
            sqlx::query(sqlx::AssertSqlSafe(create.as_str()))
                .execute(&admin_pool)
                .await?;

            let template_url = replace_db(&backend.admin_url, CORE_TEMPLATE_NAME);
            let template_pool = PgPool::connect(&template_url).await?;
            template_pool
                .execute(sqlx::raw_sql("CREATE EXTENSION IF NOT EXISTS pgcrypto"))
                .await?;
            template_pool
                .execute(sqlx::raw_sql(janitor::schema::CORE_SCHEMA))
                .await?;
            // Postgres refuses to use a template that has open
            // connections; close ours before any test clones it.
            template_pool.close().await;
            Ok::<_, sqlx::Error>(CORE_TEMPLATE_NAME)
        })
        .await
        .map_err(|e| eprintln!("ensure_core_template failed: {}", e))
        .ok()
        .copied()
}

async fn backend() -> Option<&'static PgBackend> {
    BACKEND
        .get_or_init(|| async {
            if std::env::var("SKIP_DATABASE_TESTS").is_ok() {
                return None;
            }
            if let Ok(url) = std::env::var("TEST_DATABASE_URL") {
                return Some(PgBackend {
                    admin_url: url,
                    _container: None,
                });
            }
            let container = PostgresImage::default()
                // pgcrypto is used by our worker-auth query.
                .with_init_sql(b"CREATE EXTENSION IF NOT EXISTS pgcrypto;".to_vec())
                // testcontainers-modules defaults to postgres:11-alpine
                // which is too old for `GENERATED ... AS () STORED`
                // in schema/state.sql. Pin a version that supports it.
                .with_tag("15-alpine")
                .start()
                .await
                .ok()?;
            let host = container.get_host().await.ok()?;
            let port = container.get_host_port_ipv4(5432).await.ok()?;
            let admin_url = format!("postgres://postgres:postgres@{}:{}/postgres", host, port);
            Some(PgBackend {
                admin_url,
                _container: Some(container),
            })
        })
        .await
        .as_ref()
}

/// Per-test Postgres database, dropped when this guard is dropped.
struct TestDatabase {
    pool: PgPool,
    name: String,
    admin_pool: PgPool,
    url: String,
}

impl TestDatabase {
    async fn new() -> Option<Self> {
        let backend = backend().await?;
        let template = ensure_core_template(backend).await?;
        let admin_pool = PgPool::connect(&backend.admin_url).await.ok()?;
        let name = format!("janitor_test_{}", Uuid::new_v4().simple());
        // Name is a locally generated hex UUID; sqlx can't parameterise
        // DDL identifiers, so wrap in AssertSqlSafe.
        let create = format!("CREATE DATABASE \"{}\" TEMPLATE \"{}\"", name, template);
        if sqlx::query(sqlx::AssertSqlSafe(create))
            .execute(&admin_pool)
            .await
            .is_err()
        {
            return None;
        }
        let url = replace_db(&backend.admin_url, &name);
        let pool = PgPool::connect(&url).await.ok()?;
        Some(Self {
            pool,
            name,
            admin_pool,
            url,
        })
    }

    fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn url(&self) -> String {
        self.url.clone()
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        janitor::test_utils::drop_test_database(&self.admin_pool.connect_options(), &self.name);
    }
}

fn replace_db(url: &str, name: &str) -> String {
    match url.rsplit_once('/') {
        Some((prefix, _)) => format!("{}/{}", prefix, name),
        None => format!("{}/{}", url, name),
    }
}

fn build_config(tmp_dir: &std::path::Path, database_url: String) -> Config {
    let mut cfg = Config::default();
    cfg.git.local_path = tmp_dir.to_path_buf();
    cfg.database = Some(janitor::shared_config::DatabaseConfig {
        url: database_url,
        ..janitor::shared_config::DatabaseConfig::default()
    });
    cfg
}

async fn build_state(tmp: &TempDir, test_db: &TestDatabase, role: AppRole) -> AppState {
    let cfg = Arc::new(build_config(tmp.path(), test_db.url()));
    let repo_manager = Arc::new(RepositoryManager::new(cfg.git.local_path.clone()));

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect(&cfg.database.as_ref().unwrap().url)
        .await
        .unwrap();
    let db_manager = Arc::new(DatabaseManager::new(pool));

    let tera = Arc::new(web::init_templates(None).unwrap());
    let health_checker = Arc::new(HealthChecker::new());

    AppState {
        repo_manager,
        config: cfg,
        tera,
        db_manager,
        health_checker,
        role,
        browser: Arc::new(Browser::new(janitor_service::loggerhead::static_dir())),
    }
}

/// Only for tests that need a real socket, such as the `git` CLI; everything else uses [`call`].
async fn spawn(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (addr, handle)
}

async fn call(app: &Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn get(app: &Router, uri: &str) -> Response {
    call(app, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn body_bytes(resp: Response) -> Bytes {
    to_bytes(resp.into_body(), usize::MAX).await.unwrap()
}

async fn body_text(resp: Response) -> String {
    String::from_utf8(body_bytes(resp).await.to_vec()).unwrap()
}

/// The `href` of every link in an HTML page, with entities such as
/// `&#x2F;` decoded as a browser does.
fn hrefs(html: &str) -> Vec<String> {
    select::document::Document::from(html)
        .find(select::predicate::Name("a"))
        .filter_map(|a| a.attr("href").map(str::to_string))
        .collect()
}

/// The stylesheets, icons and scripts that a page loads.
fn assets(html: &str) -> Vec<String> {
    use select::predicate::Name;
    let document = select::document::Document::from(html);
    let links = document.find(Name("link")).filter_map(|n| n.attr("href"));
    let scripts = document.find(Name("script")).filter_map(|n| n.attr("src"));
    links.chain(scripts).map(str::to_string).collect()
}

async fn body_json<T: serde::de::DeserializeOwned>(resp: Response) -> T {
    serde_json::from_slice(&body_bytes(resp).await).unwrap()
}

/// Browser-style request, so `is_git_client_request` routes to loggerhead
/// rather than the smart-HTTP backend.
fn browser_get(uri: &str) -> Request<Body> {
    Request::get(uri)
        .header("User-Agent", "Mozilla/5.0 (test)")
        .header("Accept", "text/html")
        .body(Body::empty())
        .unwrap()
}

fn basic_auth(user: &str, password: &str) -> String {
    let creds = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", user, password));
    format!("Basic {}", creds)
}

async fn seed_codebase(pool: &PgPool, name: &str) {
    let url = format!("https://example.invalid/{}", name);
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git')
         ON CONFLICT DO NOTHING",
    )
    .bind(name)
    .bind(&url)
    .execute(pool)
    .await
    .unwrap();
}

/// Create a bare repo with one empty commit so `list_repositories`
/// picks it up (it filters out ref-less placeholders).
fn populated_bare_repo(path: &std::path::Path) {
    let repo = git2::Repository::init_bare(path).unwrap();
    let sig = git2::Signature::now("test", "test@example.com").unwrap();
    let tree_oid = {
        let tb = repo.treebuilder(None).unwrap();
        tb.write().unwrap()
    };
    let tree = repo.find_tree(tree_oid).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
}

async fn seed_worker(pool: &PgPool, name: &str, password: &str) {
    sqlx::query(
        "INSERT INTO worker (name, password, link)
         VALUES ($1, crypt($2, gen_salt('bf')), NULL)
         ON CONFLICT DO NOTHING",
    )
    .bind(name)
    .bind(password)
    .execute(pool)
    .await
    .unwrap();
}

/// `#[tokio::test]` wrapper that skips cleanly when Postgres isn't
/// reachable.
macro_rules! db_test {
    (async fn $name:ident($db:ident: TestDatabase) $body:block) => {
        // Multi-threaded runtime so blocking work in the test body
        // (`std::process::Command::output`, PyO3 `spawn_blocking`) can
        // run alongside the in-process axum server task.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial_test::serial]
        async fn $name() {
            let Some($db) = TestDatabase::new().await else {
                eprintln!("skipping {}: no test database available", stringify!($name));
                return;
            };
            $body
        }
    };
}

db_test! {
    async fn test_admin_health(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/health").await;
        assert_eq!(resp.status(), 200);
    }
}

db_test! {
    async fn test_admin_openapi(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/openapi.json").await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = body_json(resp).await;
        let mut paths: Vec<&String> = body["paths"].as_object().unwrap().keys().collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "/",
                "/health",
                "/metrics",
                "/ready",
                "/{codebase}/diff",
                "/{codebase}/log",
                "/{codebase}/remotes/{name}",
                "/{codebase}/revision-info",
            ]
        );
    }
}

db_test! {
    async fn test_admin_ready(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/ready").await;
        assert_eq!(resp.status(), 200);
    }
}

db_test! {
    async fn test_public_repo_list_json(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        populated_bare_repo(&tmp.path().join("alpha"));
        populated_bare_repo(&tmp.path().join("beta"));

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);
        let resp = call(
            &app,
            Request::get("/git/")
                .header("Accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body: Vec<String> = body_json(resp).await;
        assert_eq!(body, vec!["alpha".to_string(), "beta".to_string()]);
    }
}

db_test! {
    async fn test_public_repo_list_text(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        populated_bare_repo(&tmp.path().join("gamma"));

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);
        let resp = call(
            &app,
            Request::get("/git/")
                .header("Accept", "text/plain")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let text = body_text(resp).await;
        assert_eq!(text, "gamma\n");
    }
}

db_test! {
    async fn test_public_home_empty_200(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = get(&app, "/").await;
        assert_eq!(resp.status(), 200);
        let text = body_text(resp).await;
        assert_eq!(text, "");
    }
}

db_test! {
    async fn test_admin_diff_503_when_repo_absent(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        // Valid SHAs but no on-disk repo: 503 with the
        // local-repository-unavailable error class, matching Python.
        let old = "0000000000000000000000000000000000000001";
        let new = "0000000000000000000000000000000000000002";
        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", old, new
        )).await;
        assert_eq!(resp.status(), 503);
        assert_eq!(
            resp.headers()
                .get("X-Janitor-Error")
                .and_then(|v| v.to_str().ok()),
            Some("local-repository-unavailable")
        );
    }
}

db_test! {
    async fn test_admin_diff_200_with_real_commits(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        let repo = git2::Repository::init_bare(&repo_path).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();

        let tree_id = {
            let mut idx = repo.index().unwrap();
            idx.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let c1_oid = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        let parent = repo.find_commit(c1_oid).unwrap();
        let c2_oid = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "second", &tree, &[&parent])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", c1_oid, c2_oid
        )).await;
        assert_eq!(resp.status(), 200);
    }
}

db_test! {
    async fn test_admin_revision_info_missing_params_400(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/codebase/revision-info?new=abc").await;
        assert_eq!(resp.status(), 400);
        let body = body_text(resp).await;
        assert_eq!(body, "need both old and new");
    }
}

db_test! {
    async fn test_admin_revision_info_missing_commit_returns_empty_json(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        // Real bare repo but the SHAs we'll query don't exist.
        let repo_path = tmp.path().join("codebase");
        git2::Repository::init_bare(&repo_path).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let missing = "0000000000000000000000000000000000000000abcdef";
        let missing = &missing[..40];
        let resp = get(&app, &format!("/codebase/revision-info?old={}&new={}", missing, missing
        )).await;
        assert_eq!(resp.status(), 404);
        let body: serde_json::Value = body_json(resp).await;
        assert_eq!(body, serde_json::json!({}));
    }
}

db_test! {
    async fn test_public_smart_protocol_unknown_codebase_404(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = get(&app, "/git/ghost/info/refs?service=git-upload-pack").await;
        assert_eq!(resp.status(), 404);
        // Body must match Python's `_git_open_repo` exactly.
        let body = body_text(resp).await;
        assert_eq!(body, "no such codebase: ghost");
    }
}

db_test! {
    async fn test_public_smart_protocol_dot_git(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "foo").await;
        seed_codebase(test_db.pool(), "bar.git").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let mut statuses = Vec::new();
        for name in ["foo.git", "foo.git,branch=main", "bar.git", "bar", "ghost.git"] {
            let path = format!("/git/{}/info/refs?service=git-upload-pack", name);
            statuses.push((name, get(&app, &path).await.status().as_u16()));
        }
        assert_eq!(
            statuses,
            vec![
                ("foo.git", 200),
                ("foo.git,branch=main", 200),
                ("bar.git", 200),
                ("bar", 404),
                ("ghost.git", 404),
            ]
        );
        // The repository is shared with the plain name.
        assert!(tmp.path().join("foo").exists());
        assert!(!tmp.path().join("foo.git").exists());
        assert!(tmp.path().join("bar.git").exists());
    }
}

db_test! {
    async fn test_public_serves_only_the_smart_protocol(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "dumb").await;
        let tmp = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(tmp.path().join("dumb")).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let commit = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap()
            .to_string();
        // What `git update-server-info` writes for dumb clients.
        std::fs::write(tmp.path().join("dumb/info/refs"), "refs\n").unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);
        let mut answers = Vec::new();
        for path in [
            "HEAD".to_string(),
            "info/refs".to_string(),
            format!("objects/{}/{}", &commit[..2], &commit[2..]),
            "info/refs?x&service=git-upload-pack".to_string(),
            "info/refs?service=git-upload-pack".to_string(),
        ] {
            let resp = call(
                &app,
                Request::get(format!("/git/dumb/{}", path))
                    .header("User-Agent", "git/2.47.3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            let content_type = resp
                .headers()
                .get("content-type")
                .map(|v| v.to_str().unwrap().to_string());
            answers.push((path, resp.status().as_u16(), content_type));
        }

        let smart = Some("application/x-git-upload-pack-advertisement".to_string());
        assert_eq!(
            answers,
            vec![
                ("HEAD".to_string(), 404, None),
                ("info/refs".to_string(), 404, None),
                (format!("objects/{}/{}", &commit[..2], &commit[2..]), 404, None),
                ("info/refs?x&service=git-upload-pack".to_string(), 200, smart.clone()),
                ("info/refs?service=git-upload-pack".to_string(), 200, smart),
            ]
        );
    }
}

// Drive `git push` through the smart-HTTP backend end-to-end. Guards
// against pack-framing regressions in `git_backend`'s CGI bridge
// (stdin streaming, stdout header parsing, body buffering).
db_test! {
    async fn test_admin_smart_protocol_git_push_end_to_end(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "pushtest").await;

        let tmp = TempDir::new().unwrap();
        // Pre-create the bare target so `git http-backend` has a repo
        // to push into (auto-creation via `open_or_create` is fine
        // too, but pinning it here keeps the test deterministic).
        let bare = tmp.path().join("pushtest");
        git2::Repository::init_bare(&bare).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        let (addr, handle) = spawn(app).await;

        // Build a source repo with one commit in a scratch dir and
        // push it.
        let src = TempDir::new().unwrap();
        let src_repo = git2::Repository::init(src.path()).unwrap();
        std::fs::write(src.path().join("hello.txt"), "hi\n").unwrap();
        let mut index = src_repo.index().unwrap();
        index.add_path(std::path::Path::new("hello.txt")).unwrap();
        let tree = src_repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        src_repo
            .commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        // libgit2 blocks on the network, so keep it off the runtime
        // threads serving the request.
        let remote_url = format!("http://{}/pushtest", addr);
        let src_path = src.path().to_path_buf();
        let rejections = tokio::task::spawn_blocking(move || {
            let repo = git2::Repository::open(&src_path).unwrap();
            let mut remote = repo.remote_anonymous(&remote_url).unwrap();
            let mut rejections = Vec::new();
            let mut callbacks = git2::RemoteCallbacks::new();
            callbacks.push_update_reference(|refname, status| {
                if let Some(status) = status {
                    rejections.push(format!("{}: {}", refname, status));
                }
                Ok(())
            });
            let mut opts = git2::PushOptions::new();
            opts.remote_callbacks(callbacks);
            remote
                .push(&["refs/heads/main:refs/heads/main"], Some(&mut opts))
                .unwrap();
            drop(opts);
            rejections
        })
        .await
        .unwrap();
        assert_eq!(rejections, Vec::<String>::new());

        // Verify server-side: the pushed ref should now be present.
        let server_repo = git2::Repository::open_bare(&bare).unwrap();
        let head = server_repo
            .find_reference("refs/heads/main")
            .expect("refs/heads/main missing on server after push");
        assert!(head.target().is_some());

        handle.abort();
    }
}

// A client that goes away once git has its push must not lose the push.
db_test! {
    async fn test_admin_git_push_lands_after_client_leaves(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "pushtest").await;

        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("pushtest");
        git2::Repository::init_bare(&bare).unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let src = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(src.path()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let blob_oid = repo.blob(b"hi\n").unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert("hello.txt", blob_oid, 0o100644).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let commit = repo.commit(None, &sig, &sig, "init", &tree, &[]).unwrap();

        let command = format!(
            "{} {} refs/heads/main\0report-status\n",
            git2::Oid::zero(),
            commit
        );
        let mut request = format!("{:04x}{}0000", command.len() + 4, command).into_bytes();
        let mut pack = git2::Buf::new();
        let mut packbuilder = repo.packbuilder().unwrap();
        packbuilder.insert_commit(commit).unwrap();
        packbuilder.write_buf(&mut pack).unwrap();
        request.extend_from_slice(&pack);

        // Leave once git starts reading the request, as a client that hangs up would.
        let (sent, started) = tokio::sync::oneshot::channel();
        let body = futures_util::stream::once(async move {
            sent.send(()).unwrap();
            Ok::<_, std::io::Error>(Bytes::from(request))
        });
        let req = Request::post("/pushtest/git-receive-pack")
            .header("Content-Type", "application/x-git-receive-pack-request")
            .body(Body::from_stream(body))
            .unwrap();
        let mut response = Box::pin(app.oneshot(req));
        tokio::select! {
            resp = &mut response => panic!("push answered before git read it: {:?}", resp),
            started = started => started.unwrap(),
        }
        drop(response);

        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let head = loop {
            match git2::Repository::open_bare(&bare)
                .unwrap()
                .find_reference("refs/heads/main")
            {
                Ok(r) => break r.target().unwrap(),
                Err(e) if e.code() == git2::ErrorCode::NotFound => {}
                Err(e) => panic!("{e}"),
            }
            assert!(std::time::Instant::now() < deadline, "the push never landed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(head, commit);
        let quarantines: Vec<String> = std::fs::read_dir(bare.join("objects"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("tmp_objdir"))
            .collect();
        assert_eq!(quarantines, Vec::<String>::new());
    }
}

// A proxy that streams the request stops forwarding it once the answer
// starts, so the answer must wait until the whole request has arrived.
db_test! {
    async fn test_admin_git_push_answered_after_request_body(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "slowpush").await;

        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("slowpush");
        git2::Repository::init_bare(&bare).unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let src = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(src.path()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let blob_oid = repo.blob(b"hi\n").unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert("hello.txt", blob_oid, 0o100644).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let commit = repo.commit(None, &sig, &sig, "init", &tree, &[]).unwrap();

        let command = format!(
            "{} {} refs/heads/main\0report-status\n",
            git2::Oid::zero(),
            commit
        );
        let head = format!("{:04x}{}0000", command.len() + 4, command).into_bytes();
        let mut pack = git2::Buf::new();
        let mut packbuilder = repo.packbuilder().unwrap();
        packbuilder.insert_commit(commit).unwrap();
        packbuilder.write_buf(&mut pack).unwrap();
        let pack = pack.to_vec();

        // The commands arrive at once, the pack only when released.
        let (sent, started) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let body = futures_util::stream::once(async move {
            sent.send(()).unwrap();
            Ok::<_, std::io::Error>(Bytes::from(head))
        })
        .chain(futures_util::stream::once(async move {
            released.await.unwrap();
            Ok(Bytes::from(pack))
        }));
        let req = Request::post("/slowpush/git-receive-pack")
            .header("Content-Type", "application/x-git-receive-pack-request")
            .body(Body::from_stream(body))
            .unwrap();
        let mut response = Box::pin(app.oneshot(req));
        tokio::select! {
            resp = &mut response => panic!("push answered before git read it: {:?}", resp),
            started = started => started.unwrap(),
        }
        if let Ok(resp) = tokio::time::timeout(Duration::from_secs(2), &mut response).await {
            panic!("push answered before the pack arrived: {:?}", resp);
        }
        release.send(()).unwrap();

        let resp = response.await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            body_text(resp).await,
            "000eunpack ok\n0017ok refs/heads/main\n0000"
        );
        assert_eq!(
            git2::Repository::open_bare(&bare)
                .unwrap()
                .find_reference("refs/heads/main")
                .unwrap()
                .target()
                .unwrap(),
            commit
        );
    }
}

db_test! {
    async fn test_public_worker_auth_flows_through(test_db: TestDatabase) {
        // Checks the auth + codebase-exists gate; does not drive a
        // full push.
        seed_codebase(test_db.pool(), "foo").await;
        seed_worker(test_db.pool(), "alice", "s3cret").await;

        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);
        let resp = call(
            &app,
            Request::get("/git/foo/info/refs?service=git-upload-pack")
                .header("Authorization", basic_auth("alice", "s3cret"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        // Whatever git http-backend returns downstream, the gate passed
        // if we're neither 404 nor 401.
        assert_ne!(resp.status(), 404, "codebase-exists check failed");
        assert_ne!(resp.status(), 401, "worker auth failed");
    }
}

db_test! {
    async fn test_admin_metrics_returns_prometheus_text(test_db: TestDatabase) {
        janitor_git_store::web_utils::install_metrics();
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/metrics").await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            janitor_service::metrics::CONTENT_TYPE
        );
    }
}

/// POST `body` to the `service` of codebase `trunc` with a `Content-Length`
/// of `length`, close the sending side and read the whole answer.
async fn post_with_length(addr: SocketAddr, service: &str, length: usize, body: &str) {
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST /trunc/{service} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/x-{service}-request\r\n\
         Content-Length: {length}\r\n\r\n{body}"
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    sock.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(60), sock.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();
}

/// The `git_incomplete_request_bodies_total` lines of `/metrics`, sorted.
async fn incomplete_request_body_counts(app: &Router) -> Vec<String> {
    let mut lines: Vec<String> = body_text(get(app, "/metrics").await)
        .await
        .lines()
        .filter(|line| line.starts_with("git_incomplete_request_bodies_total{"))
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

db_test! {
    async fn test_admin_counts_incomplete_request_bodies(test_db: TestDatabase) {
        janitor_git_store::web_utils::install_metrics();
        seed_codebase(test_db.pool(), "trunc").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        let (addr, handle) = spawn(app.clone()).await;

        // A body that arrives in full is not counted, whatever git makes of it.
        post_with_length(addr, "git-receive-pack", 4, "0000").await;
        assert_eq!(incomplete_request_body_counts(&app).await, Vec::<String>::new());

        // A pkt-line header promising 0x78 bytes, then the client goes away.
        for service in ["git-receive-pack", "git-upload-pack"] {
            post_with_length(addr, service, 4096, "0078").await;
        }
        assert_eq!(
            incomplete_request_body_counts(&app).await,
            vec![
                r#"git_incomplete_request_bodies_total{service="git-receive-pack"} 1"#,
                r#"git_incomplete_request_bodies_total{service="git-upload-pack"} 1"#,
            ]
        );

        handle.abort();
    }
}

db_test! {
    async fn test_public_app_does_not_expose_admin_endpoints(test_db: TestDatabase) {
        // /health, /ready, /metrics must stay admin-only, matching
        // Python's `create_web_app` in `py/janitor/git_store.py`.
        // Hitting them on the public port should 404.
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        for path in ["/health", "/ready", "/metrics"] {
            let resp = get(&app, path).await;
            assert_eq!(
                resp.status(),
                404,
                "public app should not expose {}, got {}",
                path,
                resp.status()
            );
        }
    }
}

db_test! {
    async fn test_admin_repo_list_at_root(test_db: TestDatabase) {
        // The admin app exposes `list_repositories` at `/`.
        let tmp = TempDir::new().unwrap();
        populated_bare_repo(&tmp.path().join("only-one"));
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = call(
            &app,
            Request::get("/")
                .header("Accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body: Vec<String> = body_json(resp).await;
        assert_eq!(body, vec!["only-one".to_string()]);
    }
}

db_test! {
    async fn test_admin_diff_streams_large_body(test_db: TestDatabase) {
        // Build a repo whose second commit introduces a ~400 KB file.
        // The response must arrive chunked (no Content-Length) and
        // the full body must round-trip without truncation.
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        let repo = git2::Repository::init_bare(&repo_path).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();

        let empty_tree = {
            let mut idx = repo.index().unwrap();
            let id = idx.write_tree().unwrap();
            repo.find_tree(id).unwrap()
        };
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "empty", &empty_tree, &[])
            .unwrap();

        // Second commit: a single text file of ~400 KB (50 lines * 8 KB)
        // guaranteed to spill past the 8 KB first-chunk peek and
        // exercise the streaming path.
        let payload = (0..50)
            .map(|i| format!("line {} {}\n", i, "x".repeat(8000)))
            .collect::<String>();
        let blob_oid = repo.blob(payload.as_bytes()).unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert("big.txt", blob_oid, 0o100644).unwrap();
        let tree2 = repo.find_tree(tb.write().unwrap()).unwrap();
        let parent = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "big", &tree2, &[&parent])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", c1, c2
        )).await;
        assert_eq!(resp.status(), 200);
        // Streaming responses have no exact size, so hyper won't set
        // a Content-Length.
        assert_eq!(resp.headers().get("content-length"), None);
        assert_eq!(axum::body::HttpBody::size_hint(resp.body()).exact(), None);
        let body = body_bytes(resp).await;
        // Body must contain the payload line markers end-to-end.
        let s = std::str::from_utf8(&body).unwrap();
        assert!(s.contains("line 0 "), "first line missing");
        assert!(s.contains("line 49 "), "last line missing (truncated?)");
        assert!(body.len() > 300_000, "body suspiciously small: {}", body.len());
    }
}

db_test! {
    async fn test_admin_diff_empty_still_200(test_db: TestDatabase) {
        // Same tree on both commits -> empty diff. Streaming must
        // still produce a clean 200 rather than hanging or 500ing.
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        let repo = git2::Repository::init_bare(&repo_path).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let mut idx = repo.index().unwrap();
            idx.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        let parent = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "second", &tree, &[&parent])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", c1, c2
        )).await;
        assert_eq!(resp.status(), 200);
        let body = body_bytes(resp).await;
        assert_eq!(body.len(), 0, "identical trees should produce empty diff");
    }
}

db_test! {
    async fn test_admin_diff_missing_commit_404(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        git2::Repository::init_bare(&repo_path).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let missing = "0123456789abcdef0123456789abcdef01234567";
        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", missing, missing
        )).await;
        assert_eq!(resp.status(), 404);
        assert_eq!(
            resp.headers().get("X-Janitor-Error").unwrap(),
            "revision-not-found"
        );
        assert_eq!(
            body_text(resp).await,
            format!("Revision not found in codebase: {}", missing)
        );
    }
}

db_test! {
    async fn test_admin_diff_invalid_sha_400(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        // Repo dir exists; invalid SHAs.
        std::fs::create_dir_all(tmp.path().join("codebase")).unwrap();
        let resp = get(&app, "/codebase/diff?old=notasha&new=notasha").await;
        assert_eq!(resp.status(), 400);
        let body = body_text(resp).await;
        assert_eq!(body, "invalid shas specified");
    }
}

db_test! {
    async fn test_admin_revision_info_happy_path(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        let repo = git2::Repository::init_bare(&repo_path).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let mut idx = repo.index().unwrap();
            idx.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        let parent = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "second", &tree, &[&parent])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/revision-info?old={}&new={}", c1, c2
        )).await;
        assert_eq!(resp.status(), 200);
        let body: Vec<RevisionInfoEntry> = body_json(resp).await;
        // One commit in the exclusive `c1..c2` range.
        assert_eq!(body.len(), 1, "expected one commit, got {:?}", body);
        let entry = &body[0];
        assert_eq!(entry.commit_id, c2.to_string());
        assert_eq!(entry.revision_id, format!("git-v1:{}", c2));
        assert_eq!(entry.link, format!("/git/codebase/commit/{}/", c2));
        assert!(entry.message.contains("second"));
    }
}

db_test! {
    async fn test_admin_log_happy_path(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        let repo = git2::Repository::init_bare(&repo_path).unwrap();
        let sig = git2::Signature::now("Alice", "alice@example.com").unwrap();
        let tree_id = {
            let mut idx = repo.index().unwrap();
            idx.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let c1 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "first", &tree, &[])
            .unwrap();
        let parent = repo.find_commit(c1).unwrap();
        let c2 = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "second", &tree, &[&parent])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/log?old={}&new={}", c1, c2
        )).await;
        assert_eq!(resp.status(), 200);
        let body: LogResponse = body_json(resp).await;
        let commits = body.commits;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].sha, c2.to_string());
        assert_eq!(commits[0].author.name, "Alice");
        assert_eq!(commits[0].author.email, "alice@example.com");
    }
}

/// Commit a tree containing `files` on top of `parents` in `repo`.
fn commit_files(
    repo: &git2::Repository,
    files: &[(&str, &str)],
    message: &str,
    parents: &[git2::Oid],
) -> git2::Oid {
    let sig = git2::Signature::now("Alice", "alice@example.com").unwrap();
    let mut tb = repo.treebuilder(None).unwrap();
    for (name, content) in files {
        let blob = repo.blob(content.as_bytes()).unwrap();
        tb.insert(name, blob, 0o100644).unwrap();
    }
    let tree = repo.find_tree(tb.write().unwrap()).unwrap();
    let parents: Vec<git2::Commit> = parents
        .iter()
        .map(|oid| repo.find_commit(*oid).unwrap())
        .collect();
    let parents: Vec<&git2::Commit> = parents.iter().collect();
    repo.commit(None, &sig, &sig, message, &tree, &parents)
        .unwrap()
}

db_test! {
    async fn test_admin_diff_matches_git_cli_output(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(tmp.path().join("codebase")).unwrap();
        let c1 = commit_files(
            &repo,
            &[
                ("a.txt", "one\ntwo\nthree\n"),
                ("b.txt", "line1\nline2\nline3\nline4\nline5\n"),
                ("e.txt", "x"),
            ],
            "first",
            &[],
        );
        let c2 = commit_files(
            &repo,
            &[
                ("a.txt", "one\n2\nthree\n"),
                ("c.txt", "line1\nline2\nline3\nline4\nline5\n"),
                ("d.txt", "new\n"),
                ("e.txt", "y"),
            ],
            "second",
            &[c1],
        );

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/diff?old={}&new={}", c1, c2)).await;
        assert_eq!(resp.status(), 200);
        // Output of `git diff` for the same trees.
        assert_eq!(
            body_text(resp).await,
            "diff --git a/a.txt b/a.txt
index 4cb29ea..f04eb26 100644
--- a/a.txt
+++ b/a.txt
@@ -1,3 +1,3 @@
 one
-two
+2
 three
diff --git a/b.txt b/c.txt
similarity index 100%
rename from b.txt
rename to c.txt
diff --git a/d.txt b/d.txt
new file mode 100644
index 0000000..3e75765
--- /dev/null
+++ b/d.txt
@@ -0,0 +1 @@
+new
diff --git a/e.txt b/e.txt
index c1b0730..e25f181 100644
--- a/e.txt
+++ b/e.txt
@@ -1 +1 @@
-x
\\ No newline at end of file
+y
\\ No newline at end of file
"
        );

        let resp = get(
            &app,
            &format!("/codebase/diff?old={}&new={}&path=d.txt", c1, c2),
        )
        .await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            body_text(resp).await,
            "diff --git a/d.txt b/d.txt
new file mode 100644
index 0000000..3e75765
--- /dev/null
+++ b/d.txt
@@ -0,0 +1 @@
+new
"
        );
    }
}

db_test! {
    async fn test_admin_log_and_revision_info_ordering(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(tmp.path().join("codebase")).unwrap();
        let c1 = commit_files(&repo, &[("a", "1\n")], "first", &[]);
        let c2 = commit_files(&repo, &[("a", "2\n")], "second\n\nwith a body\n", &[c1]);
        let c3 = commit_files(&repo, &[("a", "3\n")], "third", &[c2]);

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, &format!("/codebase/log?new={}", c3)).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = body_json(resp).await;
        let summary: Vec<(String, String)> = body["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["sha"].as_str().unwrap().to_string(),
                    c["message"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (c1.to_string(), "first".to_string()),
                (c2.to_string(), "second\n\nwith a body".to_string()),
                (c3.to_string(), "third".to_string()),
            ]
        );

        let resp = get(
            &app,
            &format!("/codebase/revision-info?old={}&new={}", c1, c3),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body: Vec<serde_json::Value> = body_json(resp).await;
        let ids: Vec<&str> = body
            .iter()
            .map(|e| e["commit-id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![c3.to_string(), c2.to_string()]);

        let resp = get(
            &app,
            &format!(
                "/codebase/revision-info?old=0000000000000000000000000000000000000000&new={}",
                c2
            ),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body: Vec<serde_json::Value> = body_json(resp).await;
        let ids: Vec<&str> = body
            .iter()
            .map(|e| e["commit-id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![c2.to_string(), c1.to_string()]);
    }
}

db_test! {
    async fn test_admin_set_remote_writes_config(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;

        let tmp = TempDir::new().unwrap();
        let repo_path = tmp.path().join("codebase");
        git2::Repository::init_bare(&repo_path).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = call(
            &app,
            Request::post("/codebase/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from("url=https%3A%2F%2Fexample.com%2Frepo.git"))
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);

        // Server-side: `git config remote.upstream.url` should return
        // the URL, and `.fetch` should have the default refspec.
        let repo = git2::Repository::open_bare(&repo_path).unwrap();
        let remote = repo.find_remote("upstream").unwrap();
        assert_eq!(remote.url(), Some("https://example.com/repo.git"));
        let fetch_specs: Vec<String> = remote
            .fetch_refspecs()
            .unwrap()
            .iter()
            .flatten()
            .map(String::from)
            .collect();
        assert_eq!(fetch_specs, vec!["+refs/heads/*:refs/remotes/upstream/*"]);
    }
}

db_test! {
    async fn test_admin_set_remote_missing_url_400(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = call(
            &app,
            Request::post("/codebase/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from("wrongfield=x"))
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 400);
    }
}

db_test! {
    async fn test_admin_set_remote_unknown_codebase_404(test_db: TestDatabase) {
        // Matches Python `_git_open_repo`: unknown codebase must 404.
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = call(
            &app,
            Request::post("/ghost/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from("url=https%3A%2F%2Fexample.com%2Fr.git"))
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 404);
        let body = body_text(resp).await;
        assert_eq!(body, "no such codebase: ghost");
    }
}

db_test! {
    async fn test_admin_smart_protocol_clone_end_to_end(test_db: TestDatabase) {
        // Push once, then clone via the same admin server. Exercises
        // git-upload-pack, which the push test doesn't cover.
        seed_codebase(test_db.pool(), "cloneme").await;

        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("cloneme");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let mut idx = repo.index().unwrap();
            idx.write_tree().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        let (addr, handle) = spawn(app).await;

        let dst = TempDir::new().unwrap();
        let dst_path = dst.path().join("clone");
        let out = std::process::Command::new("git")
            .args(["clone", "-q", &format!("http://{}/cloneme", addr)])
            .arg(&dst_path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git clone spawn");
        assert!(
            out.status.success(),
            "git clone failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(dst_path.join(".git").exists());

        handle.abort();
    }
}

db_test! {
    async fn test_shared_repository(test_db: TestDatabase) {
        for name in ["foo", "bar"] {
            sqlx::query(
                "INSERT INTO codebase (name, branch_url, url, subpath, vcs_type)
                 VALUES ($1, 'https://example.invalid/all', 'https://example.invalid/all', $1, 'git')",
            )
            .bind(name)
            .execute(test_db.pool())
            .await
            .unwrap();
        }
        seed_codebase(test_db.pool(), "alone").await;
        let foo = CodebaseName::new("foo").unwrap();
        let shared = shared_repository(test_db.pool(), &foo).await.unwrap().unwrap();

        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        let (addr, handle) = spawn(app.clone()).await;

        let src = TempDir::new().unwrap();
        let repo = git2::Repository::init(src.path()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let base = repo.commit(None, &sig, &sig, "base", &tree, &[]).unwrap();
        let parent = repo.find_commit(base).unwrap();
        let change = repo
            .commit(None, &sig, &sig, "change", &tree, &[&parent])
            .unwrap();
        let push = |name: &str, commit: git2::Oid, target: &str| {
            std::process::Command::new("git")
                .args(["push", "-q", &format!("http://{}/{}", addr, name)])
                .arg(format!("{}:{}", commit, target))
                .current_dir(src.path())
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .unwrap()
                .success()
        };
        assert!(push(shared.as_str(), base, "refs/heads/main"));
        for name in ["foo", "bar", "alone"] {
            assert!(push(name, change, "refs/heads/fix/main"));
        }
        assert!(!push("shared-unknown", base, "refs/heads/main"));

        // Clients that push learn about the branches of the shared repository, not its tags.
        assert!(push(shared.as_str(), change, "refs/tags/1.0"));
        let advertised = body_text(
            get(&app, "/foo/info/refs?service=git-receive-pack").await,
        )
        .await;
        assert_eq!(
            advertised
                .lines()
                .filter_map(|l| l.split('\0').next()?.strip_suffix(" .have"))
                .map(|l| l[l.len() - 40..].to_string())
                .collect::<Vec<_>>(),
            [base.to_string()]
        );

        // Each repository can read all commits, but only has those of its own.
        for (name, own) in [("foo", false), ("bar", false), ("alone", true)] {
            let path = tmp.path().join(name);
            let repo = git2::Repository::open(&path).unwrap();
            assert_eq!(
                repo.find_reference("refs/heads/fix/main").unwrap().target(),
                Some(change)
            );
            assert!(repo.find_commit(base).is_ok());
            let base = base.to_string();
            let object = path.join("objects").join(&base[..2]).join(&base[2..]);
            assert_eq!(object.exists(), own, "{name}");
        }

        handle.abort();
    }
}

db_test! {
    async fn test_admin_smart_protocol_clone_many_refs(test_db: TestDatabase) {
        // 50 branches push the fetch request over 1024 bytes, where git starts to gzip it.
        seed_codebase(test_db.pool(), "manyrefs").await;

        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("manyrefs");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let tb = repo.treebuilder(None).unwrap();
            tb.write().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        let mut parent: Option<git2::Oid> = None;
        for i in 0..50 {
            let parents: Vec<git2::Commit> = parent
                .iter()
                .map(|id| repo.find_commit(*id).unwrap())
                .collect();
            let parent_refs: Vec<&git2::Commit> = parents.iter().collect();
            let id = repo
                .commit(
                    Some("refs/heads/main"),
                    &sig,
                    &sig,
                    &format!("commit {}", i),
                    &tree,
                    &parent_refs,
                )
                .unwrap();
            repo.reference(&format!("refs/heads/topic-{}", i), id, false, "test")
                .unwrap();
            parent = Some(id);
        }

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        let (addr, handle) = spawn(app).await;

        let dst = TempDir::new().unwrap();
        let dst_path = dst.path().join("clone");
        let out = std::process::Command::new("git")
            .args(["clone", "-q", &format!("http://{}/manyrefs", addr)])
            .arg(&dst_path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git clone spawn");
        assert!(
            out.status.success(),
            "git clone failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cloned = git2::Repository::open(&dst_path).unwrap();
        let topics = cloned
            .references_glob("refs/remotes/origin/topic-*")
            .unwrap()
            .count();
        assert_eq!(topics, 50, "every branch should have been fetched");

        handle.abort();
    }
}

db_test! {
    async fn test_admin_upload_pack_streams_pack(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "bigpack").await;

        let tmp = TempDir::new().unwrap();
        let repo = git2::Repository::init_bare(tmp.path().join("bigpack")).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        // Incompressible, so the pack is far larger than a pipe buffer.
        let mut seed: u64 = 88172645463325252;
        let data: Vec<u8> = (0..2 << 20)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let blob_oid = repo.blob(&data).unwrap();
        let mut tb = repo.treebuilder(None).unwrap();
        tb.insert("big.bin", blob_oid, 0o100644).unwrap();
        let tree = repo.find_tree(tb.write().unwrap()).unwrap();
        let commit = repo
            .commit(Some("refs/heads/main"), &sig, &sig, "big", &tree, &[])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let want = format!("want {}\n", commit);
        let request = format!("{:04x}{}00000009done\n", want.len() + 4, want);
        let req = Request::post("/bigpack/git-upload-pack")
            .header("Content-Type", "application/x-git-upload-pack-request")
            .body(Body::from(request))
            .unwrap();
        let resp = call(&app, req).await;
        assert_eq!(resp.status(), 200);
        // The body must arrive in pieces, not as one buffer holding the whole pack.
        let mut chunks = resp.into_body().into_data_stream();
        let mut body = chunks.next().await.unwrap().unwrap().to_vec();
        assert!(body.len() <= 65536, "first chunk is {} bytes", body.len());
        while let Some(chunk) = chunks.next().await {
            body.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(&body[..12], b"0008NAK\nPACK");
        assert!(body.len() > data.len(), "pack was cut short: {}", body.len());
    }
}

db_test! {
    async fn test_public_receive_pack_denied_without_auth(test_db: TestDatabase) {
        // On the public app an unauthenticated receive-pack advertisement
        // request must be challenged with 401 (not silently allowed and
        // not 403). Matches Python's `_git_check_service`.
        seed_codebase(test_db.pool(), "gated").await;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("gated")).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = get(&app, "/git/gated/info/refs?service=git-receive-pack").await;
        assert_eq!(resp.status(), 401);
        let www = resp
            .headers()
            .get("WWW-Authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            www.contains("realm=\"Janitor\""),
            "expected Janitor realm in {}",
            www
        );
    }
}

db_test! {
    async fn test_public_receive_pack_bad_credentials_401(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "gated2").await;
        seed_worker(test_db.pool(), "alice", "s3cret").await;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("gated2")).unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = call(
            &app,
            Request::get("/git/gated2/info/refs?service=git-receive-pack")
                .header("Authorization", basic_auth("alice", "wrong"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 401);
    }
}

db_test! {
    async fn test_admin_client_max_size_enforced(test_db: TestDatabase) {
        // A cap of 1 KiB should reject a POST body of 100 KiB with 413.
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("codebase")).unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        // set_remote is the simplest POST handler we have; hit it with
        // an oversized body.
        let app = web::create_admin_app(state, 1024);

        let big = vec![b'x'; 100 * 1024];
        let resp = call(
            &app,
            Request::post("/codebase/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from(big))
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 413);
    }
}

db_test! {
    async fn test_admin_client_max_size_zero_is_unlimited(test_db: TestDatabase) {
        // A cap of 0 must mean "unlimited" (matches Python's aiohttp
        // convention). The push test already runs with `client_max_size
        // = 0` and pushes a real pack, but pin the invariant here too.
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("codebase")).unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let big = vec![b'x'; 5 * 1024 * 1024];
        let resp = call(
            &app,
            Request::post("/codebase/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from(big))
                .unwrap(),
        )
        .await;
        // The body is malformed form-urlencoded so the handler will
        // fail parsing, but the important assertion is that we didn't
        // 413 before even reaching the handler.
        assert_ne!(resp.status(), 413);
    }
}

db_test! {
    async fn test_public_browse_auto_creates_repo_for_known_codebase(test_db: TestDatabase) {
        // Mirror Python `_git_open_repo`: browsing a codebase that's in
        // the DB but has no local clone creates the repository.
        seed_codebase(test_db.pool(), "auto").await;

        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = call(&app, browser_get("/git/auto/changes")).await;
        assert_eq!(resp.status(), 200);
        assert!(tmp.path().join("auto").join("HEAD").exists());
    }
}

db_test! {
    async fn test_public_browse_unknown_codebase_404(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = call(&app, browser_get("/git/ghost/")).await;
        assert_eq!(resp.status(), 404);
        let body = body_text(resp).await;
        assert_eq!(body, "no such codebase: ghost");
        assert!(!tmp.path().join("ghost").exists());
    }
}

/// Create a bare repository at `path` whose `main` branch has a single
/// commit of `files` (path, content).
fn init_repo(path: &std::path::Path, message: &str, files: &[(&str, &str)]) -> git2::Oid {
    let mut opts = git2::RepositoryInitOptions::new();
    opts.bare(true).initial_head("refs/heads/main");
    let repo = git2::Repository::init_opts(path, &opts).unwrap();
    let mut index = git2::Index::new().unwrap();
    for (name, content) in files {
        let entry = git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            file_size: 0,
            id: repo.blob(content.as_bytes()).unwrap(),
            flags: 0,
            flags_extended: 0,
            path: name.as_bytes().to_vec(),
        };
        index.add(&entry).unwrap();
    }
    let tree = repo.find_tree(index.write_tree_to(&repo).unwrap()).unwrap();
    let sig = git2::Signature::now("Test", "test@example.com").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[])
        .unwrap()
}

db_test! {
    async fn test_public_browse_pages(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "browse").await;

        let tmp = TempDir::new().unwrap();
        let files = [
            ("README", "hello\n"),
            ("debian/control", "Source: browse\n"),
            ("debian/ünïcode.txt", "unicode\n"),
            ("debian/€uro.txt", "euro\n"),
        ];
        let commit = init_repo(&tmp.path().join("browse"), "init", &files);

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        // loggerhead redirects the branch root to its changes page.
        for root in ["/git/browse", "/git/browse/"] {
            let resp = call(&app, browser_get(root)).await;
            assert_eq!(resp.status(), 307, "{}", root);
            assert_eq!(resp.headers()["Location"], "/git/browse/changes", "{}", root);
        }

        for page in [
            "changes".to_string(),
            "changes/1".to_string(),
            "files".to_string(),
            "files/1/debian".to_string(),
            "revision/1".to_string(),
            format!("revision/git-v1:{}", commit),
            "atom".to_string(),
        ] {
            let resp = call(&app, browser_get(&format!("/git/browse/{}", page))).await;
            assert_eq!(resp.status(), 200, "/git/browse/{}", page);
        }

        let resp = call(&app, browser_get("/git/browse/tarball/1")).await;
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()["Content-Disposition"],
            "attachment; filename*=utf-8''main%2Dr1%2Etgz"
        );
        assert_eq!(body_bytes(resp).await[..2], [0x1f, 0x8b]);

        for (name, content) in files {
            for view in ["view", "annotate"] {
                let path = format!("/git/browse/{}/1/{}", view, name);
                let resp = call(&app, browser_get(&path)).await;
                assert_eq!(resp.status(), 200, "{}", path);
            }
            let path = format!("/git/browse/download/1/{}", name);
            let resp = call(&app, browser_get(&path)).await;
            assert_eq!(
                (resp.status().as_u16(), body_text(resp).await),
                (200, content.to_string()),
                "{}",
                path
            );
        }
    }
}

db_test! {
    async fn test_public_browse_branches(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "branches").await;

        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("branches");
        let head = init_repo(&path, "head commit", &[("README", "hello\n")]);
        let repo = git2::Repository::open_bare(&path).unwrap();
        let head = repo.find_commit(head).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(
            Some("refs/heads/lintian-fixes/main"),
            &sig,
            &sig,
            "campaign commit",
            &head.tree().unwrap(),
            &[&head],
        )
        .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        for (page, campaign) in [
            ("/git/branches/changes", false),
            ("/git/branches/+branch/lintian-fixes%2Fmain/changes", true),
        ] {
            let resp = call(&app, browser_get(page)).await;
            assert_eq!(resp.status(), 200, "{}", page);
            let body = body_text(resp).await;
            assert!(body.contains("head commit"), "{}: {}", page, body);
            assert_eq!(body.contains("campaign commit"), campaign, "{}: {}", page, body);
        }

        let resp = call(&app, browser_get("/git/branches/+branch/nonexistent/changes")).await;
        assert_eq!(resp.status(), 404);

        let resp = call(&app, browser_get("/git/branches/+json/refs")).await;
        assert_eq!(resp.status(), 200);
        let refs: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(
            refs,
            serde_json::json!({
                "branches": [
                    {
                        "current": false,
                        "name": "lintian-fixes/main",
                        "url": "/git/branches/+branch/lintian-fixes%2Fmain/changes",
                    },
                    {
                        "current": true,
                        "name": "main",
                        "url": "/git/branches/+branch/main/changes",
                    },
                ],
                "current": "main",
                "tags": [],
            })
        );

        // The run page of the site links here.
        let resp = call(&app, browser_get("/git/branches/+branch/lintian-fixes%2Fmain/")).await;
        assert_eq!(resp.status(), 307);
        assert_eq!(
            resp.headers()["Location"],
            "/git/branches/+branch/lintian-fixes%2Fmain/changes"
        );
    }
}

db_test! {
    async fn test_public_browse_serves_each_codebase(test_db: TestDatabase) {
        // Each codebase has its own loggerhead router; its pages must show
        // its own history and link back to it.
        let tmp = TempDir::new().unwrap();
        let names = ["alpha", "beta"];
        for name in names {
            seed_codebase(test_db.pool(), name).await;
            let message = format!("{} commit", name);
            init_repo(&tmp.path().join(name), &message, &[("README", name)]);
        }

        for prefix in ["/git", "/janitor/git", ""] {
            let mut state = build_state(&tmp, &test_db, AppRole::Public).await;
            let mut config = (*state.config).clone();
            config.git.path_prefix = prefix.to_string();
            state.config = Arc::new(config);
            let app = web::create_public_app(state, 0);

            let resp = call(&app, browser_get(&format!("{}/", prefix))).await;
            assert_eq!(resp.status(), 200);
            let body = body_text(resp).await;
            let link = format!("{}/alpha/", prefix);
            assert!(hrefs(&body).contains(&link), "list lacks {}: {}", link, body);

            for name in names.iter().chain(names.iter()) {
                let resp = call(&app, browser_get(&format!("{}/{}/changes", prefix, name))).await;
                assert_eq!(resp.status(), 200);
                let body = body_text(resp).await;
                for other in names {
                    assert_eq!(
                        body.contains(&format!("{} commit", other)),
                        other == *name,
                        "{} on the page of {}: {}",
                        other,
                        name,
                        body
                    );
                }
                let link = format!("{}/{}/revision/1", prefix, name);
                assert!(hrefs(&body).contains(&link), "{} page lacks {}: {}", name, link, body);
                let assets = assets(&body);
                let stylesheet = format!("{}/static/css/global.css", prefix);
                assert!(assets.contains(&stylesheet), "{:?}", assets);
                for asset in assets {
                    let resp = call(&app, browser_get(&asset)).await;
                    assert_eq!(resp.status(), 200, "{}", asset);
                }
            }
        }
    }
}

db_test! {
    async fn test_admin_smart_protocol_strips_content_encoding(test_db: TestDatabase) {
        // Prove end-to-end that `Content-Encoding: gzip` on a request
        // without a body doesn't make it into git-http-backend's env
        // (which would otherwise fail to inflate the empty body). We
        // hit info/refs with a bogus `Content-Encoding: gzip` header;
        // the handler must still 200 instead of producing a corrupted
        // response or 500ing.
        seed_codebase(test_db.pool(), "ce").await;
        let tmp = TempDir::new().unwrap();
        // Pre-create a bare repo with one commit so info/refs is
        // non-empty and reproducible.
        let bare = tmp.path().join("ce");
        let repo = git2::Repository::init_bare(&bare).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = {
            let tb = repo.treebuilder(None).unwrap();
            tb.write().unwrap()
        };
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
            .unwrap();

        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = call(
            &app,
            Request::get("/ce/info/refs?service=git-upload-pack")
                .header("Content-Encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        // Response body should be the real refs advertisement: the
        // first pkt-line marker starts with four hex chars.
        let body = body_bytes(resp).await;
        assert!(
            body.len() > 20 && body.iter().take(4).all(|b| b.is_ascii_hexdigit()),
            "expected pkt-line prefix, got: {:?}",
            &body[..body.len().min(80)]
        );
        assert!(
            String::from_utf8_lossy(&body).contains("refs/heads/main"),
            "expected the refs in the advertisement, got: {:?}",
            &body[..body.len().min(80)]
        );
    }
}

db_test! {
    async fn test_admin_smart_protocol_rejects_arbitrary_path(test_db: TestDatabase) {
        // Previously the catch-all let any path through to git-http-backend.
        // Now unknown paths must 404 before shelling out.
        seed_codebase(test_db.pool(), "codebase").await;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("codebase")).unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);

        let resp = get(&app, "/codebase/config").await;
        assert_eq!(resp.status(), 404);
    }
}

db_test! {
    async fn test_public_repo_list_406_on_unmatchable_accept(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = call(
            &app,
            Request::get("/git/")
                .header("Accept", "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 406);
    }
}

db_test! {
    async fn test_public_repo_list_html(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        populated_bare_repo(&tmp.path().join("alpha"));
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);

        let resp = call(
            &app,
            Request::get("/git/")
                .header("Accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let body = body_text(resp).await;
        // Regression for janitor.debian.net#112: link must be
        // /git/<repo>/ with the /git/ prefix and trailing slash.
        assert!(
            hrefs(&body).contains(&"/git/alpha/".to_string()),
            "body missing canonical link:\n{}",
            body
        );
    }
}

db_test! {
    async fn test_admin_invalid_codebase_400(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Admin).await;
        let app = web::create_admin_app(state, 0);
        for path in [
            "/Upper/diff?old=a&new=b",
            "/under_score/revision-info?old=a&new=b",
            "/x/log?new=0000000000000000000000000000000000000000",
            "/..%2F..%2Fetc/info/refs?service=git-upload-pack",
        ] {
            let resp = call(&app, Request::get(path).body(Body::empty()).unwrap()).await;
            assert_eq!(resp.status(), 400, "{}", path);
        }
        let resp = call(
            &app,
            Request::post("/Bad/remotes/upstream")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from("url=https%3A%2F%2Fexample.com%2Fr.git"))
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 400);
    }
}

db_test! {
    async fn test_public_invalid_codebase_400(test_db: TestDatabase) {
        let tmp = TempDir::new().unwrap();
        let state = build_state(&tmp, &test_db, AppRole::Public).await;
        let app = web::create_public_app(state, 0);
        let resp = call(
            &app,
            Request::get("/git/Ghost/info/refs?service=git-upload-pack")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 400);

        // Browsing is validated before touching the filesystem.
        for path in ["/git/Ghost/", "/git/Ghost/changes"] {
            let resp = call(
                &app,
                Request::get(path)
                    .header("User-Agent", "Mozilla/5.0 (test)")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(resp.status(), 400, "{}", path);
        }
        assert!(!tmp.path().join("Ghost").exists());
    }
}
