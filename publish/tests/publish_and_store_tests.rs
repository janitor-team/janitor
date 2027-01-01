use std::collections::HashMap;
use std::sync::Mutex;

use breezyshim::RevisionId;
use janitor::test_with_database;
use janitor::vcs::VcsManager;
use janitor_publish::rate_limiter::{NonRateLimiter, RateLimiter};
use janitor_publish::{publish_and_store, PublishWorker};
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
    async fn store_publish_keeps_the_rate_limit_bucket(test_db: TestDatabase) {
        let pool = test_db.pool();
        sqlx::raw_sql(
            "INSERT INTO codebase (name, branch_url, url, vcs_type) \
                 VALUES ('cb-1', 'https://example.invalid/cb-1', 'https://example.invalid/cb-1', 'git');
             INSERT INTO change_set (id, campaign) VALUES ('cs-1', 'lintian-fixes');",
        )
        .execute(pool)
        .await
        .unwrap();
        let url = "https://example.invalid/cb-1/merge/1".parse().unwrap();

        for (id, bucket) in [("publish-1", Some("maintainer")), ("publish-2", None)] {
            janitor_publish::state::store_publish(
                pool,
                &janitor_types::ChangeSetId::new("cs-1").unwrap(),
                &CodebaseName::new("cb-1").unwrap(),
                None,
                None,
                None,
                None,
                None,
                "main",
                Mode::Propose,
                "success",
                None,
                Some(&url),
                bucket,
                Some(&janitor_types::PublishId::new(id).unwrap()),
                None,
                None,
            )
            .await
            .unwrap();
            let stored: Option<String> =
                sqlx::query_scalar("SELECT rate_limit_bucket FROM merge_proposal")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert_eq!(stored.as_deref(), Some("maintainer"));
        }
    }
}
