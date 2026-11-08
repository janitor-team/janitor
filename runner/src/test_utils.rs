//! Test utilities for the runner crate: a `TestConfigBuilder` and a
//! handful of `AppState`-building helpers. The ephemeral-database
//! pieces (`TestDatabase`, `TestSchema`, `test_with_database!`) are
//! re-exported from `janitor::test_utils`.

use crate::database::RunnerDatabase;
use crate::{
    auth::{SecurityService, WorkerAuthService},
    metrics::MetricsCollector,
    upload::UploadProcessor,
    vcs::RunnerVcsManager,
    AppState,
};
use janitor::database::Database;
pub use janitor::test_utils::{TestDatabase, TestDatabaseConfig, TestSchema};
use sqlx::PgPool;
use std::sync::Arc;

/// Turn `test_db` into a janitor [`Database`]. The underlying
/// per-test database is dropped once the pool is gone, so it stays usable
/// for the rest of the test (the `AppState` typically owns it until the test ends).
fn into_janitor_database(test_db: TestDatabase) -> Database {
    Database::from_pool(test_db.into_pool())
}

/// Build a test-flavoured `janitor::config::Config` with sensible
/// temp-directory defaults.
#[derive(Default)]
pub struct TestConfigBuilder {
    campaigns: Vec<janitor::config::Campaign>,
    artifact_manager: Option<Arc<janitor::artifacts::ArtifactManager>>,
    backup_artifact_manager: Option<Arc<janitor::artifacts::ArtifactManager>>,
    redirect_artifact_downloads: Option<bool>,
    vcs_manager: Option<Arc<RunnerVcsManager>>,
    without_committer: bool,
    distributions: Vec<janitor::config::Distribution>,
    public_apt_archive_location: Option<String>,
}

impl TestConfigBuilder {
    /// Create a builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a campaign with the given name and command so tests
    /// can hit the `POST /candidates` success path (which validates
    /// candidates against `config.campaign`).
    pub fn with_campaign(mut self, name: &str, command: &str) -> Self {
        let mut campaign = janitor::config::Campaign::default();
        campaign.name = Some(name.to_string());
        campaign.command = Some(command.to_string());
        campaign.set_generic_build(Default::default());
        self.campaigns.push(campaign);
        self
    }

    /// Register an arbitrary campaign.
    pub fn with_campaign_config(mut self, campaign: janitor::config::Campaign) -> Self {
        self.campaigns.push(campaign);
        self
    }

    /// Use `manager` instead of a mock as the main artifact manager.
    pub fn with_artifact_manager(
        mut self,
        manager: Arc<janitor::artifacts::ArtifactManager>,
    ) -> Self {
        self.artifact_manager = Some(manager);
        self
    }

    /// Register a distribution.
    pub fn with_distribution(mut self, distribution: janitor::config::Distribution) -> Self {
        self.distributions.push(distribution);
        self
    }

    /// Set `AppState::public_apt_archive_location`.
    pub fn with_public_apt_archive_location(mut self, location: &str) -> Self {
        self.public_apt_archive_location = Some(location.to_string());
        self
    }

    /// Set the backup artifact manager.
    pub fn with_backup_artifact_manager(
        mut self,
        manager: Arc<janitor::artifacts::ArtifactManager>,
    ) -> Self {
        self.backup_artifact_manager = Some(manager);
        self
    }

    /// Set `AppState::redirect_artifact_downloads`; it defaults to true.
    pub fn with_redirect_artifact_downloads(mut self, redirect: bool) -> Self {
        self.redirect_artifact_downloads = Some(redirect);
        self
    }

    /// Use `manager` instead of the default empty VCS manager.
    pub fn with_vcs_manager(mut self, manager: Arc<RunnerVcsManager>) -> Self {
        self.vcs_manager = Some(manager);
        self
    }

    /// Leave `committer` unset in the config.
    pub fn without_committer(mut self) -> Self {
        self.without_committer = true;
        self
    }

    /// Register a campaign that builds Debian packages for
    /// `distribution`, along with that distribution.
    pub fn with_debian_campaign(
        mut self,
        name: &str,
        command: &str,
        distribution: janitor::config::Distribution,
    ) -> Self {
        let mut campaign = janitor::config::Campaign {
            name: Some(name.to_string()),
            command: Some(command.to_string()),
            ..Default::default()
        };
        campaign.set_debian_build(janitor::config::DebianBuild {
            base_distribution: distribution.name.clone(),
            ..Default::default()
        });
        self.campaigns.push(campaign);
        self.distributions.push(distribution);
        self
    }

    /// Build a janitor `Config` for tests.
    pub fn build_janitor_config(self) -> janitor::config::Config {
        let mut config = janitor::config::Config::new();
        config.database_location = Some(
            std::env::var("TEST_DATABASE_URL")
                .unwrap_or_else(|_| "postgresql://localhost/janitor_test".to_string()),
        );
        config.logs_location = Some(
            std::env::temp_dir()
                .join("janitor_test_logs")
                .to_string_lossy()
                .to_string(),
        );
        config.artifact_location = Some(
            std::env::temp_dir()
                .join("janitor_test_artifacts")
                .to_string_lossy()
                .to_string(),
        );
        if !self.without_committer {
            config.committer = Some("Test Runner <test@example.com>".to_string());
        }
        config.campaign = self.campaigns;
        config.distribution = self.distributions;
        config
    }
}

/// Create a wired-up test `AppState`.
///
/// Errors if no database or Redis is available; use
/// `create_test_app_state_if_available` for the skip-on-missing form.
pub async fn create_test_app_state(
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    create_test_app_state_with_config(TestConfigBuilder::new()).await
}

/// Like [`create_test_app_state`] but with a caller-provided
/// [`TestConfigBuilder`], so tests can register campaigns and other
/// config knobs the handlers read.
pub async fn create_test_app_state_with_config(
    config_builder: TestConfigBuilder,
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    // Load the production schema via the shared template database so
    // write-path tests hit the same tables (with the same constraints
    // and types) as production.
    let config = TestDatabaseConfig {
        schema: TestSchema::Core,
        ..Default::default()
    };
    let test_db = TestDatabase::with_config(config).await?;
    let janitor_db = into_janitor_database(test_db);
    let runner_db = RunnerDatabase::from_database(janitor_db);
    let runner_db_arc = Arc::new(runner_db);

    let redis_url =
        std::env::var("TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let redis_client = redis::Client::open(redis_url.clone())
        .map_err(|e| format!("Failed to open test redis at {}: {}", redis_url, e))?;
    let mut conn = redis_client
        .get_multiplexed_async_connection()
        .await
        .map_err(|e| format!("Test redis at {} not reachable: {}", redis_url, e))?;
    let _: String = redis::cmd("PING")
        .query_async(&mut conn)
        .await
        .map_err(|e| format!("Test redis PING failed: {}", e))?;

    Ok(assemble_app_state(
        runner_db_arc,
        redis_client,
        config_builder,
    ))
}

/// Build an `AppState` whose database and Redis are never connected.
///
/// Handlers that reject a request before touching either (e.g. axum
/// extractor validation) can be tested with this without any external
/// services; anything that does reach the database or Redis fails.
pub fn create_offline_test_app_state() -> Arc<AppState> {
    create_offline_test_app_state_with_config(TestConfigBuilder::new())
}

/// Like [`create_offline_test_app_state`] but with a caller-provided
/// [`TestConfigBuilder`].
pub fn create_offline_test_app_state_with_config(
    config_builder: TestConfigBuilder,
) -> Arc<AppState> {
    let pool = PgPool::connect_lazy("postgresql://localhost:1/unused")
        .expect("static database URL parses");
    let redis_client = redis::Client::open("redis://127.0.0.1:1").expect("static redis URL parses");
    assemble_app_state(
        Arc::new(RunnerDatabase::new(pool)),
        redis_client,
        config_builder,
    )
}

/// Build a test `AppState` around `test_db` whose Redis is never
/// reachable, so no run is ever active.
pub fn create_test_app_state_without_redis(test_db: TestDatabase) -> Arc<AppState> {
    let runner_db = RunnerDatabase::from_database(into_janitor_database(test_db));
    let redis_client = redis::Client::open("redis://127.0.0.1:1").expect("static redis URL parses");
    assemble_app_state(Arc::new(runner_db), redis_client, TestConfigBuilder::new())
}

fn assemble_app_state(
    runner_db_arc: Arc<RunnerDatabase>,
    redis_client: redis::Client,
    mut config_builder: TestConfigBuilder,
) -> Arc<AppState> {
    let log_manager = Arc::new(janitor::logs::LogFileManager::in_memory());
    let artifact_manager: Arc<janitor::artifacts::ArtifactManager> = config_builder
        .artifact_manager
        .take()
        .unwrap_or_else(|| Arc::new(janitor::artifacts::ArtifactManager::in_memory()));
    let backup_artifact_manager = config_builder.backup_artifact_manager.take();
    let redirect_artifact_downloads = config_builder.redirect_artifact_downloads.unwrap_or(true);
    let public_apt_archive_location = config_builder.public_apt_archive_location.take();
    let vcs_manager = config_builder
        .vcs_manager
        .take()
        .unwrap_or_else(|| Arc::new(RunnerVcsManager::new(std::collections::HashMap::new())));
    let config = Arc::new(config_builder.build_janitor_config());
    crate::metrics::install();
    let metrics = Arc::new(MetricsCollector);

    let upload_processor = Arc::new(UploadProcessor::new());

    let auth_service = Arc::new(WorkerAuthService::new(runner_db_arc.clone()));

    let active_runs = crate::active_runs::ActiveRunStore::with_key(
        redis_client,
        format!("runner:active-runs:test:{}", uuid::Uuid::new_v4().simple()),
    );

    let security_service = Arc::new(SecurityService::new(
        runner_db_arc.clone(),
        active_runs.clone(),
    ));
    let resume_service = Arc::new(crate::resume::ResumeService::new((*runner_db_arc).clone()));

    let health_checker = Arc::new(crate::HealthChecker::new(
        runner_db_arc.clone(),
        vcs_manager.clone(),
        log_manager.clone(),
        artifact_manager.clone(),
    ));

    let public_vcs_managers =
        janitor::vcs::get_vcs_managers("http://localhost:9923/").expect("valid test VCS location");

    Arc::new(AppState {
        database: runner_db_arc,
        active_runs,
        vcs_manager,
        log_manager,
        artifact_manager,
        backup_log_manager: None,
        backup_artifact_manager,
        metrics,
        config,
        upload_processor,
        auth_service,
        security_service,
        resume_service,
        health_checker,
        public_apt_archive_location,
        public_vcs_managers: Arc::new(public_vcs_managers),
        public_dep_server_url: None,
        avoid_hosts: Vec::new(),
        redirect_artifact_downloads,
        run_timeout_minutes: 60,
    })
}

/// Copy of `state` whose database publishes to, and records queue
/// assignments in, the test Redis. Other tests share that Redis, so
/// callers must keep their queue ids from colliding.
pub fn with_database_redis(
    state: &AppState,
) -> Result<Arc<AppState>, Box<dyn std::error::Error + Send + Sync>> {
    let redis_url =
        std::env::var("TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
    let redis_client = redis::Client::open(redis_url)?;
    Ok(Arc::new(AppState {
        database: Arc::new(RunnerDatabase::new_with_redis(
            state.database.pool().clone(),
            redis_client,
        )),
        ..state.clone()
    }))
}

/// Build a test `AppState`, returning `Ok(None)` when the underlying
/// resources (database, redis) are unavailable.
pub async fn create_test_app_state_if_available(
) -> Result<Option<Arc<AppState>>, Box<dyn std::error::Error + Send + Sync>> {
    create_test_app_state_with_config_if_available(TestConfigBuilder::new()).await
}

/// Like [`create_test_app_state_if_available`] but with a
/// caller-provided [`TestConfigBuilder`].
pub async fn create_test_app_state_with_config_if_available(
    config_builder: TestConfigBuilder,
) -> Result<Option<Arc<AppState>>, Box<dyn std::error::Error + Send + Sync>> {
    match create_test_app_state_with_config(config_builder).await {
        Ok(state) => Ok(Some(state)),
        Err(e) => {
            eprintln!("skipping test: could not create app state: {}", e);
            Ok(None)
        }
    }
}

/// Build a test router around a real `AppState`.
pub async fn create_test_app() -> Result<axum::Router, Box<dyn std::error::Error + Send + Sync>> {
    let state = create_test_app_state().await?;
    Ok(crate::web::app(state))
}

/// Build a test router, returning `Ok(None)` when app state is unavailable.
pub async fn create_test_app_if_available(
) -> Result<Option<axum::Router>, Box<dyn std::error::Error + Send + Sync>> {
    match create_test_app_state_if_available().await? {
        Some(state) => Ok(Some(crate::web::app(state))),
        None => Ok(None),
    }
}

/// Router + `AppState` pair for tests that need to seed the database
/// through the same pool the handlers use. Returns `Ok(None)` when
/// no test resources are available.
pub async fn create_test_app_with_state_if_available(
) -> Result<Option<(axum::Router, Arc<AppState>)>, Box<dyn std::error::Error + Send + Sync>> {
    create_test_app_with_state_with_config_if_available(TestConfigBuilder::new()).await
}

/// Like [`create_test_app_with_state_if_available`] but with a
/// caller-provided [`TestConfigBuilder`], so tests can register
/// campaigns and other config knobs the handlers read.
pub async fn create_test_app_with_state_with_config_if_available(
    config_builder: TestConfigBuilder,
) -> Result<Option<(axum::Router, Arc<AppState>)>, Box<dyn std::error::Error + Send + Sync>> {
    ensure_redis().await;
    match create_test_app_state_with_config_if_available(config_builder).await? {
        Some(state) => {
            let router = crate::web::app(state.clone());
            Ok(Some((router, state)))
        }
        None => Ok(None),
    }
}

/// Public router + `AppState` pair, mirroring
/// [`create_test_app_with_state_if_available`] for the public
/// (worker-facing) side of the runner.
pub async fn create_public_test_app_with_state_if_available(
) -> Result<Option<(axum::Router, Arc<AppState>)>, Box<dyn std::error::Error + Send + Sync>> {
    ensure_redis().await;
    match create_test_app_state_if_available().await? {
        Some(state) => {
            let router = crate::web::public_app(state.clone()).with_state(state.clone());
            Ok(Some((router, state)))
        }
        None => Ok(None),
    }
}

#[cfg(feature = "testing")]
mod redis_container {
    use std::sync::OnceLock;
    use testcontainers::{runners::AsyncRunner, ContainerAsync};
    use testcontainers_modules::redis::Redis;
    use tokio::sync::Mutex;

    /// A running Redis container that survives for the process's
    /// lifetime. Held in a `Mutex<Option<...>>` so all tests share the
    /// same container and its port stays valid until the process
    /// exits.
    static REDIS_CONTAINER: OnceLock<Mutex<Option<ContainerAsync<Redis>>>> = OnceLock::new();

    /// Ensure a Redis container is running for this test process, and
    /// set `TEST_REDIS_URL` to its address.
    ///
    /// Idempotent: only the first call spins up a container.
    /// Respects `TEST_REDIS_URL` if the environment already sets it.
    /// If Docker is unavailable, returns quietly so `create_test_app`
    /// can skip cleanly -- unless `TEST_REQUIRE_REDIS=1` is set, in
    /// which case a failed container start panics so CI signals loud.
    pub async fn ensure_redis() {
        if std::env::var_os("TEST_REDIS_URL").is_some() {
            return;
        }

        let cell = REDIS_CONTAINER.get_or_init(|| Mutex::new(None));
        let mut guard = cell.lock().await;
        if guard.is_some() {
            return;
        }

        let container = match Redis::default().start().await {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("could not start Redis test container: {e}");
                if std::env::var_os("TEST_REQUIRE_REDIS").is_some() {
                    panic!("{msg}");
                }
                eprintln!("{msg}");
                return;
            }
        };
        let port = match container.get_host_port_ipv4(6379).await {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("could not read Redis test container port: {e}");
                if std::env::var_os("TEST_REQUIRE_REDIS").is_some() {
                    panic!("{msg}");
                }
                eprintln!("{msg}");
                return;
            }
        };
        // env::set_var is safe on Rust 2021 (edition currently used
        // by this workspace) but becomes an unsafe op under 2024's
        // stricter concurrency rules. Wrap early so the crate keeps
        // compiling when the workspace upgrades.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("TEST_REDIS_URL", format!("redis://127.0.0.1:{port}"));
        }
        *guard = Some(container);
    }
}

/// Ensure a Redis container is running for this test process, and set
/// `TEST_REDIS_URL` to its address. See [`redis_container::ensure_redis`].
///
/// This is the "testing" feature entry point; without the feature it
/// is a no-op so callers can be written uniformly.
#[cfg(feature = "testing")]
pub async fn ensure_redis() {
    redis_container::ensure_redis().await
}

/// No-op fallback for when the `testing` feature is not enabled.
#[cfg(not(feature = "testing"))]
pub async fn ensure_redis() {}
