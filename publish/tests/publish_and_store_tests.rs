use std::collections::HashMap;
use std::sync::Mutex;

use breezyshim::RevisionId;
use janitor::test_with_database;
use janitor::vcs::VcsManager;
use janitor_publish::rate_limiter::{NonRateLimiter, RateLimiter};
use janitor_publish::{
    handle_publish_failure, publish_and_store, unchanged_run_at, PublishError, PublishWorker,
};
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

async fn seed_run(
    pool: &PgPool,
    id: &str,
    campaign: &str,
    revision: &str,
    result_code: &str,
    age: i32,
) {
    sqlx::query(
        "INSERT INTO run (id, codebase, campaign, command, start_time, finish_time,
             result_code, revision, change_set, logfilenames)
         VALUES ($1, 'cb-1', $5, 'brz up', NOW() - make_interval(mins => $4),
             NOW() - make_interval(mins => $4), $3, $2, 'cs-' || $5, '{}')",
    )
    .bind(id)
    .bind(revision)
    .bind(result_code)
    .bind(age)
    .bind(campaign)
    .execute(pool)
    .await
    .unwrap();
}

async fn queued_control_command(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar("DELETE FROM queue WHERE campaign = 'control' RETURNING command")
        .fetch_optional(pool)
        .await
        .unwrap()
}

test_with_database! {
    schema = Core;
    async fn missing_control_diff_uses_control_run_at_main_branch_revision(test_db: TestDatabase) {
        let pool = test_db.pool();
        for statement in [
            "INSERT INTO codebase (name, branch_url, url, vcs_type)
             VALUES ('cb-1', 'https://example.invalid/cb-1', 'https://example.invalid/cb-1', 'git')",
            "INSERT INTO change_set (id, campaign) VALUES ('cs-control', 'control')",
            "INSERT INTO change_set (id, campaign) VALUES ('cs-lintian-fixes', 'lintian-fixes')",
        ] {
            sqlx::query(statement).execute(pool).await.unwrap();
        }
        seed_run(pool, "ctl-a", "control", "rev-a", "debian-upstream-metadata-invalid", 10).await;
        seed_run(pool, "ctl-b", "control", "rev-b", "success", 5).await;
        let error = PublishError::Failure {
            code: "missing-build-diff-control".to_string(),
            description: "Missing binary diff".to_string(),
        };
        let mut run = make_run("main", Some("rev-tip"));

        // The newer control run at rev-b does not hide the failed one at rev-a.
        let rev_a = RevisionId::from(b"rev-a".to_vec());
        run.main_branch_revision = Some(rev_a.clone());
        assert_eq!(
            unchanged_run_at(pool, &run.codebase, &rev_a).await.unwrap(),
            Some((
                RunId::new("ctl-a").unwrap(),
                "debian-upstream-metadata-invalid".to_string()
            ))
        );
        let (_, description) = handle_publish_failure(&error, pool, &run, "default")
            .await
            .unwrap();
        assert_eq!(
            description,
            "Missing build diff; last control run failed (debian-upstream-metadata-invalid)."
        );
        assert_eq!(queued_control_command(pool).await, None);

        // A successful control run at rev-a counts over a later failed one.
        seed_run(pool, "ctl-a2", "control", "rev-a", "success", 20).await;
        let (_, description) = handle_publish_failure(&error, pool, &run, "default")
            .await
            .unwrap();
        assert_eq!(
            description,
            "Missing build diff due to control run, but successful control run exists. Rescheduling."
        );
        assert_eq!(
            queued_control_command(pool).await.as_deref(),
            Some("brz up '--revision=rev-a'")
        );

        // A failed run of another campaign is no control run.
        seed_run(pool, "lf-c", "lintian-fixes", "rev-c", "nothing-to-do", 5).await;
        // No control run at rev-c yet.
        run.main_branch_revision = Some(RevisionId::from(b"rev-c".to_vec()));
        let (_, description) = handle_publish_failure(&error, pool, &run, "default")
            .await
            .unwrap();
        assert_eq!(description, "Missing binary diff; requesting control run.");
        assert_eq!(
            queued_control_command(pool).await.as_deref(),
            Some("brz up '--revision=rev-c'")
        );

        // A successful run of any campaign is a baseline, as before.
        seed_run(pool, "lf-d", "lintian-fixes", "rev-d", "success", 5).await;
        let rev_d = RevisionId::from(b"rev-d".to_vec());
        assert_eq!(
            unchanged_run_at(pool, &run.codebase, &rev_d).await.unwrap(),
            Some((RunId::new("lf-d").unwrap(), "success".to_string()))
        );
    }
}
