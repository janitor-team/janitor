use std::collections::HashMap;
use std::sync::Mutex;

use breezyshim::RevisionId;
use janitor::test_with_database;
use janitor::vcs::{LocalGitVcsManager, VcsManager};
use janitor_publish::rate_limiter::{NonRateLimiter, RateLimiter};
use janitor_publish::{publish_and_store, publish_from_policy, PublishWorker};
use janitor_types::publish::Mode;
use janitor_types::{Campaign, CodebaseName, RunId, VcsType};
use sqlx::PgPool;

/// A run with a single result branch for `role`.
fn make_run(role: &str, revision: Option<&str>) -> janitor::state::Run {
    janitor::state::Run {
        id: RunId::new("run-1").unwrap(),
        command: "noop".to_string(),
        description: None,
        result_code: "success".to_string(),
        main_branch_revision: None,
        revision: None,
        context: None,
        result: None,
        campaign: Campaign::new("lintian-fixes").unwrap(),
        instigated_context: None,
        vcs_type: Some(janitor_types::VcsType::Git),
        branch_url: Some("https://example.invalid/cb-1".to_string()),
        logfilenames: None,
        worker_name: None,
        result_branches: Some(vec![(
            role.to_string(),
            role.to_string(),
            None,
            revision.map(|r| RevisionId::from(r.as_bytes().to_vec())),
        )]),
        result_tags: None,
        target_branch_url: None,
        change_set: janitor_types::ChangeSetId::new("cs-1").unwrap(),
        failure_details: None,
        failure_transient: None,
        failure_stage: None,
        codebase: CodebaseName::new("cb-1").unwrap(),
        start_time: chrono::Utc::now(),
        finish_time: chrono::Utc::now(),
        value: None,
    }
}

async fn publish_main_role(
    pool: &PgPool,
    run: &janitor::state::Run,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let campaign: janitor::config::Campaign =
        protobuf::text_format::parse_from_str(r#"name: "lintian-fixes" command: "noop""#).unwrap();
    let publish_worker = PublishWorker::new(
        None,
        None,
        url::Url::parse("http://differ.invalid").unwrap(),
        None,
        None,
    );
    let vcs_managers: HashMap<VcsType, Box<dyn VcsManager>> = HashMap::new();
    let bucket_rate_limiter: Mutex<Box<dyn RateLimiter>> = Mutex::new(Box::new(NonRateLimiter));
    publish_and_store(
        pool,
        None,
        &campaign,
        &publish_worker,
        &janitor_types::PublishId::new("publish-1").unwrap(),
        run,
        Mode::Propose,
        "main",
        None,
        &vcs_managers,
        &bucket_rate_limiter,
        Some(true),
        false,
        None,
    )
    .await
}

// These checks happen before the database is touched, so a lazy pool
// that never connects is enough.
fn unconnected_pool() -> PgPool {
    PgPool::connect_lazy("postgres://localhost/unused").unwrap()
}

#[tokio::test]
async fn publish_and_store_errors_without_result_branch_for_role() {
    let run = make_run("other", Some("rev-tip"));
    let err = publish_main_role(&unconnected_pool(), &run)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "run run-1 has no result branch for role main"
    );
}

#[tokio::test]
async fn publish_and_store_errors_without_tip_revision() {
    let run = make_run("main", None);
    let err = publish_main_role(&unconnected_pool(), &run)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "run run-1 role main has no tip revision");
}

#[tokio::test]
async fn publish_and_store_errors_without_branch_url() {
    let mut run = make_run("main", Some("rev-tip"));
    run.branch_url = None;
    let err = publish_main_role(&unconnected_pool(), &run)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "run run-1 has no target branch URL");
}

test_with_database! {
    schema = Core;
    async fn publish_and_store_errors_without_vcs_manager(test_db: TestDatabase) {
        let run = make_run("main", Some("rev-tip"));
        let err = publish_main_role(test_db.pool(), &run).await.unwrap_err();
        assert_eq!(err.to_string(), "no VcsManager registered for vcs_type Some(Git)");
    }
}

test_with_database! {
    schema = Core;
    async fn publish_from_policy_retries_a_failure_but_not_a_success(test_db: TestDatabase) {
        let pool = test_db.pool();
        for query in [
            "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES ('cb-1', 'https://example.invalid/cb-1', 'https://example.invalid/cb-1', 'git')",
            "INSERT INTO change_set (id, campaign) VALUES ('cs-1', 'lintian-fixes')",
            "INSERT INTO run (id, codebase, campaign, command, result_code, change_set, logfilenames)
             VALUES ('run-1', 'cb-1', 'lintian-fixes', 'noop', 'success', 'cs-1', '{}')",
        ] {
            sqlx::query(query).execute(pool).await.unwrap();
        }
        let run = make_run("main", Some("rev-tip"));
        // No branch_name: the derived name comes from the campaign name.
        let campaign: janitor::config::Campaign =
            protobuf::text_format::parse_from_str(r#"name: "lintian-fixes" command: "noop""#)
                .unwrap();
        let publish_worker = PublishWorker::new(
            None,
            None,
            url::Url::parse("http://differ.invalid").unwrap(),
            None,
            None,
        );
        // An empty VCS store: every attempt fails on the missing result branch.
        let store = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("empty-vcs-store");
        let vcs_managers: HashMap<VcsType, Box<dyn VcsManager>> = HashMap::from([(
            VcsType::Git,
            Box::new(LocalGitVcsManager::new(store)) as Box<dyn VcsManager>,
        )]);
        let bucket_rate_limiter: Mutex<Box<dyn RateLimiter>> = Mutex::new(Box::new(NonRateLimiter));
        let target_url = url::Url::parse("https://example.invalid/cb-1").unwrap();
        let publish_and_count = || async {
            let mode = publish_from_policy(
                pool,
                None,
                &campaign,
                &publish_worker,
                &bucket_rate_limiter,
                &vcs_managers,
                &run,
                "main",
                None,
                &target_url,
                Mode::Push,
                None,
                "noop",
                false,
                false,
                None,
            )
            .await
            .unwrap();
            assert_eq!(mode, None);
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM publish")
                .fetch_one(pool)
                .await
                .unwrap()
        };

        assert_eq!(publish_and_count().await, 1);
        assert_eq!(publish_and_count().await, 2, "a failure is retried");
        sqlx::query("UPDATE publish SET result_code = 'success'")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(publish_and_count().await, 2, "a success is not repeated");
    }
}
