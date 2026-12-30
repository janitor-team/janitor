use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use janitor::{test_utils::TestDatabase, test_with_database};
use janitor_publish::rate_limiter::{FixedRateLimiter, RateLimiter};
use janitor_publish::web::{
    Blocker, BlockerBackoffDetails, BlockerChangeSetDetails, BlockerCommandDetails,
    BlockerInactiveDetails, BlockerInfo, BlockerPreviousMpDetails, BlockerProposeRateLimitDetails,
    BlockerPublishStatusDetails, BlockerRateLimitAllowedDetails, BlockerRateLimitExceededDetails,
    BlockerSuccessDetails, ReviewSummary,
};
use janitor_publish::{AppState, PublishWorker};
use janitor_types::api::publish::{
    EmptyResponse, ErrorResponse, NotFoundResponse, PublishNothingResponse, SuccessWithUrlResponse,
};
use janitor_types::publish::MergeProposalStatus;
use janitor_types::{Campaign, ChangeSetId, CodebaseName};
use serde::de::DeserializeOwned;
use sqlx::PgPool;
use tower::ServiceExt;

async fn seed_codebase_and_run(pool: &PgPool, codebase: &str, campaign: &str) {
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git')",
    )
    .bind(codebase)
    .bind(format!("https://example.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();

    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-1")
        .bind(campaign)
        .execute(pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO run (
            id, codebase, campaign, command, start_time, finish_time, description,
            result_code, branch_url, main_branch_revision, revision, value,
            change_set, logfilenames, vcs_type
         ) VALUES (
            $1, $2, $3, 'noop', NOW(), NOW(), 'ok', 'success', $4,
            'rev-base', 'rev-tip', 100, 'cs-1', ARRAY[]::text[], 'git'
         )",
    )
    .bind("run-1")
    .bind(codebase)
    .bind(campaign)
    .bind(format!("https://example.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();
}

async fn build_app(pool: PgPool) -> axum::Router {
    build_app_with_rate_limiter(
        pool,
        Box::new(janitor_publish::rate_limiter::NonRateLimiter),
    )
    .await
}

async fn build_state(pool: PgPool, bucket_rate_limiter: Box<dyn RateLimiter>) -> Arc<AppState> {
    let config: &'static janitor::config::Config = Box::leak(Box::new(
        janitor::config::read_string("").expect("empty config parses"),
    ));
    let publish_worker = PublishWorker::new(
        None,
        None,
        url::Url::parse("http://differ.invalid").unwrap(),
        None,
        None,
    );
    let health_checker = Arc::new(janitor_publish::health::BasicHealthChecker::with_info(
        "publish-test".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
    ));
    Arc::new(AppState {
        conn: pool,
        bucket_rate_limiter: Arc::new(Mutex::new(bucket_rate_limiter)),
        forge_rate_limiter: Arc::new(RwLock::new(HashMap::new())),
        push_limit: None,
        publish_limit: None,
        redis: None,
        redis_manager: None,
        config,
        publish_worker,
        vcs_managers: Arc::new(HashMap::new()),
        modify_mp_limit: None,
        unexpected_mp_limit: None,
        gpg: Arc::new(breezyshim::gpg::GPGContext::new()),
        require_binary_diff: false,
        auto_publish: true,
        health_checker,
        last_full_scan_at: tokio::sync::watch::channel(None).0,
        http_client: janitor_publish::http_client().unwrap(),
    })
}

async fn build_app_with_rate_limiter(
    pool: PgPool,
    bucket_rate_limiter: Box<dyn RateLimiter>,
) -> axum::Router {
    janitor_publish::web::app(build_state(pool, bucket_rate_limiter).await)
}

/// A rate limiter allowing at most `max_open` open merge proposals per
/// bucket, with `open` currently open in `bucket-a`.
fn rate_limiter(max_open: usize, open: usize) -> Box<dyn RateLimiter> {
    let mut limiter = FixedRateLimiter::new(max_open);
    limiter.set_mps_per_bucket(&HashMap::from([(
        MergeProposalStatus::Open,
        HashMap::from([("bucket-a".to_string(), open)]),
    )]));
    Box::new(limiter)
}

async fn get_blockers(app: axum::Router, run_id: &str) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .uri(format!("/blockers/{}", run_id))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post_merge_proposal_status<T: DeserializeOwned>(
    app: &axum::Router,
    url: &str,
    status: &str,
) -> (StatusCode, T) {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("url", url)
        .append_pair("status", status)
        .finish();
    let req = Request::builder()
        .method("POST")
        .uri("/merge-proposal")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn merge_proposal_status(pool: &PgPool, url: &str) -> String {
    sqlx::query_scalar("SELECT status::text FROM merge_proposal WHERE url = $1")
        .bind(url)
        .fetch_one(pool)
        .await
        .unwrap()
}

test_with_database! {
    schema = Core;
    async fn merge_proposal_status_transitions(test_db: TestDatabase) {
        let open_url = "https://forge.invalid/pv/pulls/1";
        let closed_url = "https://forge.invalid/sl/pulls/2";
        sqlx::query(
            "INSERT INTO merge_proposal (url, status)
             VALUES ($1, 'open'), ($2, 'closed')",
        )
        .bind(open_url)
        .bind(closed_url)
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app(test_db.pool().clone()).await;

        let missing_url = "https://forge.invalid/hello/pulls/3";
        assert_eq!(
            post_merge_proposal_status(&app, missing_url, "closed").await,
            (
                StatusCode::NOT_FOUND,
                NotFoundResponse {
                    reason: "No such merge proposal".to_string(),
                    url: Some(missing_url.to_string()),
                    ..Default::default()
                },
            )
        );

        assert_eq!(
            post_merge_proposal_status(&app, open_url, "open").await,
            (
                StatusCode::BAD_REQUEST,
                ErrorResponse::new("no transition from open to open"),
            )
        );
        assert_eq!(
            post_merge_proposal_status(&app, closed_url, "open").await,
            (
                StatusCode::BAD_REQUEST,
                ErrorResponse::new("no transition from closed to open"),
            )
        );
        assert_eq!(merge_proposal_status(test_db.pool(), open_url).await, "open");

        assert_eq!(
            post_merge_proposal_status(&app, closed_url, "abandoned").await,
            (
                StatusCode::OK,
                SuccessWithUrlResponse {
                    status: "success".to_string(),
                    url: closed_url.to_string(),
                },
            )
        );
        assert_eq!(
            merge_proposal_status(test_db.pool(), closed_url).await,
            "abandoned"
        );
    }
}

test_with_database! {
    schema = Core;
    async fn publish_endpoint_returns_404_when_no_policy_and_no_mode(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;

        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .method("POST")
            .uri("/lintian-fixes/cb-1/publish")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(""))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: NotFoundResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            NotFoundResponse {
                reason: "no publish policy for cb-1/lintian-fixes".to_string(),
                ..Default::default()
            }
        );
    }
}

#[tokio::test]
async fn rate_limits_reports_max_open_of_a_fixed_limit() {
    let mut limiter: Box<dyn RateLimiter> = Box::new(FixedRateLimiter::new(3));
    limiter.set_mps_per_bucket(&maplit::hashmap! {
        MergeProposalStatus::Open => maplit::hashmap! { "lintian-fixes".to_string() => 1 },
    });
    let pool = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    let app = build_app_with_rate_limiter(pool, limiter).await;

    let mut bodies = Vec::new();
    for bucket in ["lintian-fixes", "never-seen"] {
        let req = Request::builder()
            .uri(format!("/rate-limits/{bucket}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        bodies.push(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
    }
    assert_eq!(
        bodies,
        vec![
            serde_json::json!({"open": 1, "max_open": 3, "remaining": 2}),
            serde_json::json!({"open": null, "max_open": 3, "remaining": null}),
        ]
    );
}

test_with_database! {
    schema = Core;
    async fn publish_endpoint_has_nothing_to_do_for_skipped_roles(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        sqlx::raw_sql(
            "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision)
                 VALUES ('run-1', 'main', 'main', 'rev-base', 'rev-tip');
             INSERT INTO named_publish_policy (name, per_branch_policy)
                 VALUES ('skip', ARRAY[('main', 'skip', NULL)::branch_publish_policy]);
             INSERT INTO candidate (codebase, campaign, command, value, publish_policy)
                 VALUES ('cb-1', 'lintian-fixes', 'noop', 100, 'skip')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .method("POST")
            .uri("/lintian-fixes/cb-1/publish")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(""))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: PublishNothingResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            PublishNothingResponse {
                run_id: "run-1".parse().unwrap(),
                code: "done".to_string(),
                description: "Nothing to do".to_string(),
            }
        );
    }
}

test_with_database! {
    schema = Core;
    async fn publish_endpoint_rejects_invalid_mode_with_400(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;

        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .method("POST")
            .uri("/lintian-fixes/cb-1/publish")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("mode=bogus"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

test_with_database! {
    schema = Core;
    async fn publish_endpoint_rejects_invalid_role_with_400(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;

        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .method("POST")
            .uri("/lintian-fixes/cb-1/publish?role=..%2Fx")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(""))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

test_with_database! {
    schema = Core;
    async fn publish_attempt_without_forge_access_is_found(test_db: TestDatabase) {
        use janitor_publish::state::has_publish_attempt_with_result;
        use janitor_publish::NO_FORGE_ACCESS_RESULT_CODES;

        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        let revision = breezyshim::RevisionId::from(b"rev-tip".to_vec());
        sqlx::raw_sql(
            "INSERT INTO publish (id, change_set, target_branch_url, revision, mode, result_code)
                 VALUES ('p1', 'cs-1', 'https://example.invalid/cb-1', 'rev-tip', 'propose',
                         'publish-failed')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();
        assert!(
            !has_publish_attempt_with_result(
                test_db.pool(),
                &revision,
                NO_FORGE_ACCESS_RESULT_CODES
            )
            .await
            .unwrap()
        );

        sqlx::raw_sql(
            "INSERT INTO publish (id, change_set, target_branch_url, revision, mode, result_code)
                 VALUES ('p2', 'cs-1', 'https://example.invalid/cb-1', 'rev-tip', 'propose',
                         'hoster-unsupported')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();
        assert!(
            has_publish_attempt_with_result(
                test_db.pool(),
                &revision,
                NO_FORGE_ACCESS_RESULT_CODES
            )
            .await
            .unwrap()
        );
    }
}

test_with_database! {
    schema = Core;
    async fn blockers_after_failed_publish_without_rate_limit_bucket(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        sqlx::raw_sql(
            "INSERT INTO named_publish_policy (name, per_branch_policy) VALUES ('policy', ARRAY[
                 ROW('main', 'propose'::publish_mode, NULL::int)::branch_publish_policy]);
             INSERT INTO candidate (campaign, value, command, publish_policy, codebase)
                 VALUES ('lintian-fixes', 100, 'noop', 'policy', 'cb-1');
             UPDATE run SET start_time = '2026-01-02 02:04:05', finish_time = '2026-01-02 03:04:05';
             INSERT INTO publish (id, change_set, target_branch_url, revision, mode, result_code,
                                  timestamp)
                 VALUES ('p1', 'cs-1', 'https://example.invalid/cb-1', 'rev-tip', 'propose',
                         'publish-failed', '2026-01-02 03:04:05')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .uri("/blockers/run-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let blockers: BlockerInfo = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            blockers,
            BlockerInfo {
                success: Blocker {
                    result: true,
                    details: BlockerSuccessDetails {
                        result_code: "success".to_string(),
                    },
                },
                inactive: Blocker {
                    result: true,
                    details: BlockerInactiveDetails { inactive: false },
                },
                command: Blocker {
                    result: true,
                    details: BlockerCommandDetails {
                        correct: "noop".to_string(),
                        actual: "noop".to_string(),
                    },
                },
                publish_status: Blocker {
                    result: false,
                    details: BlockerPublishStatusDetails {
                        status: "unknown".to_string(),
                        reviews: HashMap::new(),
                    },
                },
                backoff: Blocker {
                    result: true,
                    details: BlockerBackoffDetails {
                        attempt_count: 1,
                        next_try_time: "2026-01-02T05:04:05Z".parse().unwrap(),
                    },
                },
                propose_rate_limit: Blocker {
                    result: true,
                    details: BlockerProposeRateLimitDetails::Allowed(
                        BlockerRateLimitAllowedDetails { bucket: None },
                    ),
                },
                change_set: Blocker {
                    result: true,
                    details: BlockerChangeSetDetails {
                        change_set_id: ChangeSetId::new("cs-1").unwrap(),
                        change_set_state: "ready".to_string(),
                    },
                },
                previous_mp: Blocker {
                    result: true,
                    details: vec![],
                },
            }
        );
    }
}

test_with_database! {
    schema = Core;
    async fn blockers_for_publishable_run(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        sqlx::raw_sql(
            "INSERT INTO named_publish_policy (name, per_branch_policy, rate_limit_bucket)
                 VALUES ('policy', ARRAY[
                     ROW('main', 'propose'::publish_mode, NULL::int)::branch_publish_policy],
                     'bucket-a');
             INSERT INTO candidate (campaign, value, command, publish_policy, codebase)
                 VALUES ('lintian-fixes', 100, 'noop', 'policy', 'cb-1');
             UPDATE run SET start_time = '2026-01-02 02:04:05',
                            finish_time = '2026-01-02 03:04:05',
                            publish_status = 'approved';
             UPDATE change_set SET state = 'publishing';
             INSERT INTO merge_proposal (url, status, revision)
                 VALUES ('https://forge.invalid/cb-1/pulls/1', 'merged', 'rev-tip');
             INSERT INTO review (run_id, comment, reviewer, verdict, reviewed_at) VALUES
                 ('run-1', 'looks good', 'alice', 'approved', '2026-01-02 04:00:00'),
                 ('run-1', NULL, 'bob', 'abstained', '2026-01-02 05:00:00')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app_with_rate_limiter(test_db.pool().clone(), rate_limiter(5, 1)).await;
        let (status, body) = get_blockers(app, "run-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_value::<BlockerInfo>(body).unwrap(),
            BlockerInfo {
                success: Blocker {
                    result: true,
                    details: BlockerSuccessDetails {
                        result_code: "success".to_string(),
                    },
                },
                inactive: Blocker {
                    result: true,
                    details: BlockerInactiveDetails { inactive: false },
                },
                command: Blocker {
                    result: true,
                    details: BlockerCommandDetails {
                        correct: "noop".to_string(),
                        actual: "noop".to_string(),
                    },
                },
                publish_status: Blocker {
                    result: true,
                    details: BlockerPublishStatusDetails {
                        status: "approved".to_string(),
                        reviews: HashMap::from([
                            (
                                "alice".to_string(),
                                ReviewSummary {
                                    timestamp: "2026-01-02T04:00:00Z".parse().unwrap(),
                                    comment: Some("looks good".to_string()),
                                    verdict: "approved".to_string(),
                                },
                            ),
                            (
                                "bob".to_string(),
                                ReviewSummary {
                                    timestamp: "2026-01-02T05:00:00Z".parse().unwrap(),
                                    comment: None,
                                    verdict: "abstained".to_string(),
                                },
                            ),
                        ]),
                    },
                },
                backoff: Blocker {
                    result: true,
                    details: BlockerBackoffDetails {
                        attempt_count: 0,
                        next_try_time: "2026-01-02T03:04:05Z".parse().unwrap(),
                    },
                },
                propose_rate_limit: Blocker {
                    result: true,
                    details: BlockerProposeRateLimitDetails::Allowed(
                        BlockerRateLimitAllowedDetails {
                            bucket: Some("bucket-a".to_string()),
                        },
                    ),
                },
                change_set: Blocker {
                    result: true,
                    details: BlockerChangeSetDetails {
                        change_set_id: ChangeSetId::new("cs-1").unwrap(),
                        change_set_state: "publishing".to_string(),
                    },
                },
                previous_mp: Blocker {
                    result: true,
                    details: vec![BlockerPreviousMpDetails {
                        url: "https://forge.invalid/cb-1/pulls/1".to_string(),
                        status: MergeProposalStatus::Merged,
                    }],
                },
            }
        );
    }
}

test_with_database! {
    schema = Core;
    async fn blockers_for_blocked_run(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        // run-1 failed and comes after run-0, the last successful run,
        // whose merge proposal was rejected.
        sqlx::raw_sql(
            "INSERT INTO named_publish_policy (name, per_branch_policy, rate_limit_bucket)
                 VALUES ('policy', ARRAY[
                     ROW('main', 'propose'::publish_mode, NULL::int)::branch_publish_policy],
                     'bucket-a');
             INSERT INTO candidate (campaign, value, command, publish_policy, codebase)
                 VALUES ('lintian-fixes', 100, 'other', 'policy', 'cb-1');
             UPDATE codebase SET inactive = true;
             UPDATE run SET start_time = '2100-01-01 02:04:05',
                            finish_time = '2100-01-01 03:04:05',
                            result_code = 'build-failed',
                            publish_status = 'rejected';
             UPDATE change_set SET state = 'done';
             INSERT INTO run (id, codebase, campaign, command, start_time, finish_time,
                              result_code, revision, change_set, logfilenames)
                 VALUES ('run-0', 'cb-1', 'lintian-fixes', 'noop', '2026-01-01 02:00:00',
                         '2026-01-01 03:00:00', 'success', 'rev-old', 'cs-1',
                         ARRAY[]::text[]);
             INSERT INTO merge_proposal (url, status, revision)
                 VALUES ('https://forge.invalid/cb-1/pulls/1', 'rejected', 'rev-old');
             INSERT INTO publish (id, change_set, target_branch_url, revision, mode,
                                  result_code, timestamp) VALUES
                 ('p1', 'cs-1', 'https://example.invalid/cb-1', 'rev-tip', 'propose',
                  'publish-failed', '2100-01-01 03:04:05'),
                 ('p2', 'cs-1', 'https://example.invalid/cb-1', 'rev-tip', 'propose',
                  'publish-failed', '2100-01-01 03:04:05');
             INSERT INTO review (run_id, comment, reviewer, verdict, reviewed_at) VALUES
                 ('run-1', 'broken', 'carol', 'rejected', '2100-01-01 04:00:00')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app_with_rate_limiter(test_db.pool().clone(), rate_limiter(1, 1)).await;
        let (status, body) = get_blockers(app, "run-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_value::<BlockerInfo>(body).unwrap(),
            BlockerInfo {
                success: Blocker {
                    result: false,
                    details: BlockerSuccessDetails {
                        result_code: "build-failed".to_string(),
                    },
                },
                inactive: Blocker {
                    result: false,
                    details: BlockerInactiveDetails { inactive: true },
                },
                command: Blocker {
                    result: false,
                    details: BlockerCommandDetails {
                        correct: "other".to_string(),
                        actual: "noop".to_string(),
                    },
                },
                publish_status: Blocker {
                    result: false,
                    details: BlockerPublishStatusDetails {
                        status: "rejected".to_string(),
                        reviews: HashMap::from([(
                            "carol".to_string(),
                            ReviewSummary {
                                timestamp: "2100-01-01T04:00:00Z".parse().unwrap(),
                                comment: Some("broken".to_string()),
                                verdict: "rejected".to_string(),
                            },
                        )]),
                    },
                },
                backoff: Blocker {
                    result: false,
                    details: BlockerBackoffDetails {
                        attempt_count: 2,
                        next_try_time: "2100-01-01T07:04:05Z".parse().unwrap(),
                    },
                },
                propose_rate_limit: Blocker {
                    result: false,
                    details: BlockerProposeRateLimitDetails::Exceeded(
                        BlockerRateLimitExceededDetails {
                            open: Some(1),
                            max_open: Some(1),
                        },
                    ),
                },
                change_set: Blocker {
                    result: false,
                    details: BlockerChangeSetDetails {
                        change_set_id: ChangeSetId::new("cs-1").unwrap(),
                        change_set_state: "done".to_string(),
                    },
                },
                previous_mp: Blocker {
                    result: false,
                    details: vec![BlockerPreviousMpDetails {
                        url: "https://forge.invalid/cb-1/pulls/1".to_string(),
                        status: MergeProposalStatus::Rejected,
                    }],
                },
            }
        );
    }
}

test_with_database! {
    schema = Core;
    async fn blockers_need_publish_ready_run(test_db: TestDatabase) {
        // run-1 has no candidate with a publish policy.
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;

        let app = build_app(test_db.pool().clone()).await;
        let mut got = vec![];
        for run_id in ["run-1", "run-2"] {
            let (status, body) = get_blockers(app.clone(), run_id).await;
            got.push((status, body["reason"].clone()));
        }
        assert_eq!(
            got,
            vec![
                (
                    StatusCode::NOT_FOUND,
                    serde_json::json!("No such publish-ready run")
                ),
                (
                    StatusCode::NOT_FOUND,
                    serde_json::json!("No such publish-ready run")
                ),
            ]
        );
    }
}

test_with_database! {
    schema = Core;
    async fn invalid_identifiers_in_path_are_rejected(test_db: TestDatabase) {
        let app = build_app(test_db.pool().clone()).await;
        for (method, uri) in [
            ("POST", "/lintian-fixes/Foo/publish"),
            ("POST", "/lintian_fixes/cb-1/publish"),
            ("GET", "/-foo/merge-proposals"),
            ("GET", "/c/foo%2Fbar/merge-proposals"),
            ("POST", "/consider/a.b"),
            ("GET", "/blockers/a%2Fb"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(""))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{} {}", method, uri);
        }
    }
}

test_with_database! {
    schema = Core;
    async fn previous_mp_status_reads_a_closed_merge_proposal(test_db: TestDatabase) {
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        sqlx::query(
            "INSERT INTO merge_proposal (codebase, url, status, revision) \
             VALUES ('cb-1', 'https://example.invalid/mp/1', 'closed', 'rev-tip')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let status = janitor_publish::state::get_previous_mp_status(
            test_db.pool(),
            &CodebaseName::new("cb-1").unwrap(),
            &Campaign::new("lintian-fixes").unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(
            status,
            vec![(
                "https://example.invalid/mp/1".to_string(),
                janitor_types::publish::MergeProposalStatus::Closed
            )]
        );
    }
}

async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn get_absorbed(app: axum::Router, query: &str) -> (StatusCode, serde_json::Value) {
    let uri = if query.is_empty() {
        "/absorbed".to_string()
    } else {
        format!("/absorbed?{}", query)
    };
    get_json(app, &uri).await
}

/// Seed the full `merge_proposal + run(codebase, campaign)` fixture
/// used by the merge-proposals list tests.
#[allow(clippy::too_many_arguments)]
async fn seed_mp_with_run(
    pool: &PgPool,
    codebase: &str,
    campaign: &str,
    cs_id: &str,
    run_id: &str,
    revision: &str,
    mp_url: &str,
    status: &str,
) {
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git') ON CONFLICT DO NOTHING",
    )
    .bind(codebase)
    .bind(format!("https://example.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(cs_id)
        .bind(campaign)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO run (
             id, codebase, campaign, command, start_time, finish_time, description,
             result_code, branch_url, main_branch_revision, revision, value,
             change_set, logfilenames, vcs_type
         ) VALUES (
             $1, $2, $3, 'noop', NOW() - INTERVAL '1 minute', NOW(), 'ok',
             'success', $4, 'rev-base', $5, 100, $6, ARRAY[]::text[], 'git'
         )",
    )
    .bind(run_id)
    .bind(codebase)
    .bind(campaign)
    .bind(format!("https://example.invalid/{}", codebase))
    .bind(revision)
    .bind(cs_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO merge_proposal (url, status, revision)
         VALUES ($1, $2::merge_proposal_status, $3)",
    )
    .bind(mp_url)
    .bind(status)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
}

/// Seed one absorbed run (via the `absorbed_runs` view's `merge_proposal`
/// branch) for `(codebase, campaign)`, merged at `merged_at`.
async fn seed_absorbed_run(
    pool: &PgPool,
    run_id: &str,
    codebase: &str,
    campaign: &str,
    revision: &str,
    merged_at: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git') ON CONFLICT DO NOTHING",
    )
    .bind(codebase)
    .bind(format!("https://example.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind("cs-absorbed")
        .bind(campaign)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO run (
             id, codebase, campaign, command, start_time, finish_time, description,
             result_code, branch_url, main_branch_revision, revision, value,
             change_set, logfilenames, vcs_type
         ) VALUES (
             $1, $2, $3, 'noop', NOW() - INTERVAL '1 minute', NOW(), 'ok',
             'success', $4, 'rev-base', $5, 100,
             'cs-absorbed', ARRAY[]::text[], 'git'
         )",
    )
    .bind(run_id)
    .bind(codebase)
    .bind(campaign)
    .bind(format!("https://example.invalid/{}", codebase))
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO merge_proposal (url, status, revision, merged_at, merged_by)
         VALUES ($1, 'merged', $2, $3, 'reviewer@example.invalid')",
    )
    .bind(format!(
        "https://forge.invalid/{}/pulls/{}",
        codebase, run_id
    ))
    .bind(revision)
    .bind(merged_at)
    .execute(pool)
    .await
    .unwrap();
}

/// Seed a codebase, change_set, and `publish` row with the given
/// scalar fields. The web_url is derived from the codebase name.
#[allow(clippy::too_many_arguments)]
async fn seed_publish(
    pool: &PgPool,
    publish_id: &str,
    codebase: &str,
    mp_url: Option<&str>,
    mode: &str,
    result_code: &str,
    description: &str,
    revision: Option<&str>,
    timestamp: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type, web_url)
         VALUES ($1, $2, $2, 'git', $3) ON CONFLICT DO NOTHING",
    )
    .bind(codebase)
    .bind(format!("https://example.invalid/{}", codebase))
    .bind(format!("https://browse.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES ('cs-publishes', 'lintian-fixes') \
         ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .unwrap();
    if let Some(url) = mp_url {
        sqlx::query(
            "INSERT INTO merge_proposal (url, status, revision) \
             VALUES ($1, 'open', $2) ON CONFLICT DO NOTHING",
        )
        .bind(url)
        .bind(revision)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO publish \
         (id, codebase, change_set, mode, result_code, description, \
          merge_proposal_url, revision, timestamp) \
         VALUES ($1, $2, 'cs-publishes', $3::publish_mode, $4, $5, $6, $7, $8)",
    )
    .bind(publish_id)
    .bind(codebase)
    .bind(mode)
    .bind(result_code)
    .bind(description)
    .bind(mp_url)
    .bind(revision)
    .bind(timestamp)
    .execute(pool)
    .await
    .unwrap();
}

test_with_database! {
    schema = Core;
    async fn merge_proposals_list_includes_codebase_and_campaign(test_db: TestDatabase) {
        seed_mp_with_run(
            test_db.pool(),
            "alpha",
            "lintian-fixes",
            "cs-alpha",
            "run-alpha",
            "rev-alpha",
            "https://forge.invalid/alpha/pulls/1",
            "open",
        )
        .await;
        seed_mp_with_run(
            test_db.pool(),
            "beta",
            "other-campaign",
            "cs-beta",
            "run-beta",
            "rev-beta",
            "https://forge.invalid/beta/pulls/2",
            "merged",
        )
        .await;

        let app = build_app(test_db.pool().clone()).await;
        let (status, body) = get_json(app, "/merge-proposals").await;
        assert_eq!(status, StatusCode::OK);
        let mut entries: Vec<(String, String, String, String)> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["url"].as_str().unwrap().to_string(),
                    e["status"].as_str().unwrap().to_string(),
                    e["codebase"].as_str().unwrap().to_string(),
                    e["campaign"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                (
                    "https://forge.invalid/alpha/pulls/1".to_string(),
                    "open".to_string(),
                    "alpha".to_string(),
                    "lintian-fixes".to_string(),
                ),
                (
                    "https://forge.invalid/beta/pulls/2".to_string(),
                    "merged".to_string(),
                    "beta".to_string(),
                    "other-campaign".to_string(),
                ),
            ]
        );
    }
}

test_with_database! {
    schema = Core;
    async fn list_publishes_returns_newest_first_with_codebase_web_url(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let early = Utc.with_ymd_and_hms(2026, 1, 10, 12, 0, 0).unwrap();
        let mid = Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap();
        let late = Utc.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();

        seed_publish(test_db.pool(), "p-early", "alpha", None, "push",
                     "success", "pushed", Some("rev-1"), early).await;
        seed_publish(test_db.pool(), "p-mid", "alpha",
                     Some("https://forge.invalid/alpha/pulls/1"),
                     "propose", "success", "proposed", Some("rev-2"), mid).await;
        seed_publish(test_db.pool(), "p-late", "beta", None, "push",
                     "publish-failed", "retry", Some("rev-3"), late).await;

        let app = build_app(test_db.pool().clone()).await;

        // Unfiltered: three rows, newest first.
        let (status, body) = get_json(app.clone(), "/publish").await;
        assert_eq!(status, StatusCode::OK);
        let publishes = body["publishes"].as_array().unwrap();
        let ids: Vec<&str> = publishes.iter().map(|p| p["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["p-late", "p-mid", "p-early"]);
        assert_eq!(publishes[0]["codebase"], "beta");
        assert_eq!(publishes[0]["codebase_web_url"], "https://browse.invalid/beta");
        assert_eq!(publishes[0]["result_code"], "publish-failed");

        let req = Request::builder().uri("/publish?limit=-1").body(Body::empty()).unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // limit=1 returns only the newest row.
        let (status, body) = get_json(app.clone(), "/publish?limit=1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["publishes"].as_array().unwrap().len(), 1);
        assert_eq!(body["publishes"][0]["id"], "p-late");
    }
}

test_with_database! {
    schema = Core;
    async fn list_publishes_filters_by_codebase_result_code_and_time(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let day = |d| Utc.with_ymd_and_hms(2026, 2, d, 12, 0, 0).unwrap();
        seed_publish(test_db.pool(), "p-1", "alpha", None, "push",
                     "success", "pushed", Some("rev-1"), day(1)).await;
        seed_publish(test_db.pool(), "p-2", "alpha", None, "push",
                     "permission-denied", "no access", Some("rev-2"), day(2)).await;
        seed_publish(test_db.pool(), "p-3", "beta", None, "push",
                     "permission-denied", "no access", Some("rev-3"), day(3)).await;
        seed_publish(test_db.pool(), "p-4", "beta", None, "push",
                     "permission-denied", "no access", Some("rev-4"), day(5)).await;

        let app = build_app(test_db.pool().clone()).await;
        let ids = |body: &serde_json::Value| -> Vec<String> {
            body["publishes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["id"].as_str().unwrap().to_string())
                .collect()
        };

        let (status, body) = get_json(app.clone(), "/publish?codebase=alpha").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), vec!["p-2", "p-1"]);

        let (_, body) = get_json(app.clone(), "/publish?result_code=permission-denied").await;
        assert_eq!(ids(&body), vec!["p-4", "p-3", "p-2"]);

        let (_, body) = get_json(
            app.clone(),
            "/publish?result_code=permission-denied&codebase=beta&since=2026-02-04T00:00:00Z",
        )
        .await;
        assert_eq!(ids(&body), vec!["p-4"]);

        let (status, body) = get_json(app.clone(), "/publish/result-codes").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({"result_codes": [
                {"result_code": "permission-denied", "count": 3, "codebases": 2,
                 "last_timestamp": "2026-02-05T12:00:00Z"},
                {"result_code": "success", "count": 1, "codebases": 1,
                 "last_timestamp": "2026-02-01T12:00:00Z"},
            ]})
        );

        let (_, body) = get_json(app, "/publish/result-codes?since=2026-02-04T00:00:00Z").await;
        assert_eq!(
            body,
            serde_json::json!({"result_codes": [
                {"result_code": "permission-denied", "count": 1, "codebases": 1,
                 "last_timestamp": "2026-02-05T12:00:00Z"},
            ]})
        );
    }
}

test_with_database! {
    schema = Core;
    async fn get_merge_proposal_returns_detail_joined_with_run(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let pool = test_db.pool();

        sqlx::query(
            "INSERT INTO codebase (name, branch_url, url, vcs_type)
             VALUES ('alpha', 'https://example.invalid/alpha', 'https://example.invalid/alpha', 'git')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-detail', 'lintian-fixes')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO run (
                 id, codebase, campaign, command, start_time, finish_time, description,
                 result_code, branch_url, main_branch_revision, revision, value,
                 change_set, logfilenames, vcs_type
             ) VALUES (
                 'run-detail', 'alpha', 'lintian-fixes', 'noop',
                 NOW() - INTERVAL '1 minute', NOW(), 'ok',
                 'success', 'https://example.invalid/alpha', 'rev-base', 'rev-tip',
                 100, 'cs-detail', ARRAY[]::text[], 'git'
             )",
        )
        .execute(pool)
        .await
        .unwrap();
        let merged_at = Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap();
        let last_scanned = Utc.with_ymd_and_hms(2026, 3, 2, 9, 30, 0).unwrap();
        let mp_url = "https://forge.invalid/alpha/pulls/42";
        sqlx::query(
            "INSERT INTO merge_proposal \
             (url, status, revision, merged_at, merged_by, last_scanned, can_be_merged) \
             VALUES ($1, 'merged', 'rev-tip', $2, 'reviewer@example.invalid', $3, true)",
        )
        .bind(mp_url)
        .bind(merged_at)
        .bind(last_scanned)
        .execute(pool)
        .await
        .unwrap();

        let app = build_app(pool.clone()).await;
        let (status, body) = get_json(
            app,
            &format!(
                "/merge-proposal?url={}",
                url::form_urlencoded::byte_serialize(mp_url.as_bytes()).collect::<String>()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["url"], mp_url);
        assert_eq!(body["status"], "merged");
        assert_eq!(body["codebase"], "alpha");
        assert_eq!(body["campaign"], "lintian-fixes");
        assert_eq!(body["merged_by"], "reviewer@example.invalid");
        assert_eq!(body["can_be_merged"], true);
        assert_eq!(
            body["merged_at"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
            merged_at
        );
        assert_eq!(
            body["last_scanned"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap(),
            last_scanned
        );
    }
}

test_with_database! {
    schema = Core;
    async fn merge_proposals_by_codebase_filters_by_campaign(test_db: TestDatabase) {
        for (campaign, cs, run, rev, mp) in [
            ("lintian-fixes", "cs-a", "run-a", "rev-a", "https://forge.invalid/alpha/pulls/1"),
            ("other-campaign", "cs-b", "run-b", "rev-b", "https://forge.invalid/alpha/pulls/2"),
        ] {
            seed_mp_with_run(
                test_db.pool(),
                "alpha",
                campaign,
                cs,
                run,
                rev,
                mp,
                "open",
            )
            .await;
        }

        let app = build_app(test_db.pool().clone()).await;

        // No campaign filter: both proposals come back.
        let (status, body) = get_json(app.clone(), "/c/alpha/merge-proposals").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_array().unwrap().len(), 2);

        // Campaign filter narrows to one.
        let (status, body) =
            get_json(app, "/c/alpha/merge-proposals?campaign=lintian-fixes").await;
        assert_eq!(status, StatusCode::OK);
        let arr = body.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["url"], "https://forge.invalid/alpha/pulls/1");
        assert_eq!(arr[0]["campaign"], "lintian-fixes");
    }
}

test_with_database! {
    schema = Core;
    async fn absorbed_filters_by_campaign_and_returns_oldest(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let early = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        let mid = Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap();
        let late = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();

        seed_absorbed_run(test_db.pool(), "r-early-lf", "alpha", "lintian-fixes", "rev-early", early).await;
        seed_absorbed_run(test_db.pool(), "r-mid-lf", "beta", "lintian-fixes", "rev-mid", mid).await;
        seed_absorbed_run(test_db.pool(), "r-late-other", "gamma", "other-campaign", "rev-late", late).await;
        seed_absorbed_run(test_db.pool(), "r-open-lf", "delta", "lintian-fixes", "rev-open", late).await;
        // A proposal that is still open is not absorbed.
        sqlx::query("UPDATE merge_proposal SET status = 'open', merged_at = NULL, merged_by = NULL WHERE revision = 'rev-open'")
            .execute(test_db.pool())
            .await
            .unwrap();

        let app = build_app(test_db.pool().clone()).await;

        // Without a filter: all three rows, oldest from the full set.
        let (status, body) = get_absorbed(app.clone(), "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["runs"].as_array().unwrap().len(), 3);
        assert_eq!(
            body["oldest"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<Utc>>()
                .unwrap(),
            early
        );

        // Filter by campaign: only rows for that campaign, oldest scoped to it.
        let (status, body) = get_absorbed(app.clone(), "campaign=lintian-fixes").await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        for run in runs {
            assert_eq!(run["campaign"], "lintian-fixes");
        }
        assert_eq!(
            body["oldest"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<Utc>>()
                .unwrap(),
            early
        );

        // `since` narrows the runs list, but `oldest` stays scoped by
        // campaign so the UI's min-date bound doesn't shift.
        let since_encoded = url::form_urlencoded::byte_serialize(mid.to_rfc3339().as_bytes())
            .collect::<String>();
        let (status, body) = get_absorbed(
            app.clone(),
            &format!("campaign=lintian-fixes&since={}", since_encoded),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], "r-mid-lf");
        assert_eq!(
            body["oldest"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<Utc>>()
                .unwrap(),
            early
        );

        // Campaign with no absorbed runs: empty list, null oldest.
        let (status, body) = get_absorbed(app, "campaign=no-such-campaign").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["runs"].as_array().unwrap().len(), 0);
        assert!(body["oldest"].is_null());
    }
}

test_with_database! {
    schema = Core;
    async fn list_publishes_filters_by_merge_proposal_url(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 2, 2, 12, 0, 0).unwrap();

        let mp = "https://forge.invalid/alpha/pulls/1";
        seed_publish(test_db.pool(), "p-match-1", "alpha", Some(mp),
                     "propose", "success", "ok", Some("rev-1"), t0).await;
        seed_publish(test_db.pool(), "p-match-2", "alpha", Some(mp),
                     "propose", "success", "ok", Some("rev-2"), t1).await;
        seed_publish(test_db.pool(), "p-other", "alpha",
                     Some("https://forge.invalid/alpha/pulls/99"),
                     "propose", "success", "ok", Some("rev-3"), t0).await;

        let app = build_app(test_db.pool().clone()).await;
        let (status, body) = get_json(
            app,
            &format!(
                "/publish?merge_proposal_url={}",
                url::form_urlencoded::byte_serialize(mp.as_bytes()).collect::<String>()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let publishes = body["publishes"].as_array().unwrap();
        assert_eq!(publishes.len(), 2);
        for row in publishes {
            assert_eq!(row["merge_proposal_url"], mp);
        }
        // Newest first.
        assert_eq!(publishes[0]["id"], "p-match-2");
        assert_eq!(publishes[1]["id"], "p-match-1");
    }
}

test_with_database! {
    schema = Core;
    async fn list_publishes_filters_by_revision(test_db: TestDatabase) {
        use chrono::{TimeZone, Utc};
        let t0 = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 2, 2, 12, 0, 0).unwrap();

        // Two publishes for rev-target (in different modes); one
        // publish for rev-other.
        seed_publish(test_db.pool(), "p-prop", "alpha",
                     Some("https://forge.invalid/alpha/pulls/1"),
                     "propose", "success", "proposed",
                     Some("rev-target"), t0).await;
        seed_publish(test_db.pool(), "p-push", "alpha", None,
                     "push", "success", "pushed",
                     Some("rev-target"), t1).await;
        seed_publish(test_db.pool(), "p-other", "alpha", None,
                     "push", "success", "pushed",
                     Some("rev-other"), t0).await;

        let app = build_app(test_db.pool().clone()).await;
        let (status, body) = get_json(app, "/publish?revision=rev-target").await;
        assert_eq!(status, StatusCode::OK);
        let publishes = body["publishes"].as_array().unwrap();
        assert_eq!(publishes.len(), 2);
        for row in publishes {
            assert_eq!(row["revision"], "rev-target");
        }
        // Newest first.
        assert_eq!(publishes[0]["id"], "p-push");
        assert_eq!(publishes[1]["id"], "p-prop");
    }
}

test_with_database! {
    schema = Core;
    async fn get_merge_proposal_missing_returns_404(test_db: TestDatabase) {
        let app = build_app(test_db.pool().clone()).await;
        let (status, body) = get_json(app, "/merge-proposal?url=https://none.invalid/x").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["reason"], "No such merge proposal");
        assert_eq!(body["url"], "https://none.invalid/x");
    }
}

/// Seed a full `publish_ready`-visible row: codebase, change_set,
/// run, named_publish_policy, candidate, and a `new_result_branch`
/// whose revision has no matching `merge_proposal` (so the view's
/// unpublished_branches array is non-empty and the Python/Rust
/// `generate_ready_list` predicate passes).
async fn seed_publish_ready_row(
    pool: &PgPool,
    codebase: &str,
    campaign: &str,
    run_id: &str,
    revision: &str,
) {
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git') ON CONFLICT DO NOTHING",
    )
    .bind(codebase)
    .bind(format!("https://example.invalid/{}", codebase))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(format!("cs-{}", run_id))
        .bind(campaign)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO run (
             id, codebase, campaign, command, start_time, finish_time, description,
             result_code, branch_url, main_branch_revision, revision, value,
             change_set, logfilenames, vcs_type, result
         ) VALUES (
             $1, $2, $3, 'noop', NOW() - INTERVAL '1 minute', NOW(), 'ok',
             'success', $4, 'rev-base', $5, 100, $6, ARRAY[]::text[], 'git',
             '{\"ok\": true}'::json
         )",
    )
    .bind(run_id)
    .bind(codebase)
    .bind(campaign)
    .bind(format!("https://example.invalid/{}", codebase))
    .bind(revision)
    .bind(format!("cs-{}", run_id))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision)
         VALUES ($1, 'main', 'main', 'rev-base', $2)",
    )
    .bind(run_id)
    .bind(revision)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO named_publish_policy (name, per_branch_policy, rate_limit_bucket)
         VALUES ($1, ARRAY[ROW('main', 'propose'::publish_mode, NULL::int)::branch_publish_policy],
                 'bucket-a')
         ON CONFLICT DO NOTHING",
    )
    .bind(format!("policy-{}", run_id))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO candidate (campaign, value, command, publish_policy, codebase)
         VALUES ($1, 100, 'noop', $2, $3)",
    )
    .bind(campaign)
    .bind(format!("policy-{}", run_id))
    .bind(codebase)
    .execute(pool)
    .await
    .unwrap();
}

test_with_database! {
    schema = Core;
    async fn publish_ready_lists_rows_ordered_by_codebase(test_db: TestDatabase) {
        seed_publish_ready_row(test_db.pool(), "beta", "lintian-fixes", "run-beta", "rev-beta").await;
        seed_publish_ready_row(test_db.pool(), "alpha", "other-campaign", "run-alpha", "rev-alpha").await;

        let app = build_app(test_db.pool().clone()).await;

        // No filters: both rows, ordered by codebase ASC.
        let (status, body) = get_json(app.clone(), "/publish-ready").await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["codebase"], "alpha");
        assert_eq!(runs[0]["campaign"], "other-campaign");
        assert_eq!(runs[0]["id"], "run-alpha");
        assert_eq!(runs[0]["command"], "noop");
        assert_eq!(runs[0]["result"], serde_json::json!({"ok": true}));
        assert_eq!(runs[1]["codebase"], "beta");

        // Campaign filter narrows to one.
        let (status, body) = get_json(app.clone(), "/publish-ready?campaign=lintian-fixes").await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], "run-beta");

        // publish_status filter: default is 'unknown', so 'approved' excludes everything.
        let (status, body) = get_json(app.clone(), "/publish-ready?publish_status=approved").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["runs"].as_array().unwrap().len(), 0);

        let (status, body) = get_json(app, "/publish-ready?publish_status=unknown").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["runs"].as_array().unwrap().len(), 2);
    }
}

test_with_database! {
    schema = Core;
    async fn publish_ready_excludes_rows_with_existing_merge_proposal(test_db: TestDatabase) {
        seed_publish_ready_row(test_db.pool(), "alpha", "lintian-fixes", "run-a", "rev-a").await;
        seed_publish_ready_row(test_db.pool(), "beta", "lintian-fixes", "run-b", "rev-b").await;
        // beta's branch already has a merge proposal for its revision -
        // it must drop out of the listing.
        sqlx::query(
            "INSERT INTO merge_proposal (url, status, revision)
             VALUES ('https://forge.invalid/beta/pulls/1', 'open', 'rev-b')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_app(test_db.pool().clone()).await;
        let (status, body) = get_json(app, "/publish-ready").await;
        assert_eq!(status, StatusCode::OK);
        let runs = body["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["id"], "run-a");
    }
}

test_with_database! {
    schema = Core;
    async fn openapi_json_is_served(test_db: TestDatabase) {
        let app = build_app(test_db.pool().clone()).await;
        let req = Request::builder()
            .method("GET")
            .uri("/openapi.json")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["info"]["title"], serde_json::json!("janitor-publish"));
        assert!(
            body["paths"]["/blockers/{id}"]["get"].is_object(),
            "{body}"
        );
    }
}

test_with_database! {
    schema = Core;
    async fn publish_ready_run_without_a_rate_limit_bucket(test_db: TestDatabase) {
        let pool = test_db.pool();
        sqlx::raw_sql(
            "INSERT INTO codebase (name, branch_url, url, vcs_type)
                 VALUES ('cb-1', 'https://example.invalid/cb-1', 'https://example.invalid/cb-1', 'git');
             INSERT INTO change_set (id, campaign, state) VALUES ('cs-1', 'lintian-fixes', 'ready');
             INSERT INTO named_publish_policy (name, per_branch_policy)
                 VALUES ('nobucket', ARRAY[ROW('main', 'propose', NULL)::branch_publish_policy]);
             INSERT INTO candidate (campaign, command, publish_policy, codebase, value)
                 VALUES ('lintian-fixes', 'noop', 'nobucket', 'cb-1', 100);
             INSERT INTO run (
                 id, codebase, campaign, command, start_time, finish_time, result_code, branch_url,
                 main_branch_revision, revision, change_set, logfilenames, vcs_type, publish_status
             ) VALUES (
                 'run-1', 'cb-1', 'lintian-fixes', 'noop', NOW(), NOW(), 'success',
                 'https://example.invalid/cb-1', 'rev-base', 'rev-tip', 'cs-1', ARRAY[]::text[],
                 'git', 'approved'
             );
             INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision)
                 VALUES ('run-1', 'main', 'main', 'rev-base', 'rev-tip');",
        )
        .execute(pool)
        .await
        .unwrap();

        let ready = janitor_publish::state::iter_publish_ready(pool, None)
            .await
            .unwrap();
        assert_eq!(ready.len(), 1);
        let (run, bucket, command, branches) = &ready[0];
        assert_eq!(run.id.as_str(), "run-1");
        assert_eq!(bucket, &None);
        assert_eq!(command, "noop");
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].role, "main");
        assert_eq!(branches[0].publish_mode.as_deref(), Some("propose"));
    }
}

test_with_database! {
    schema = Core;
    async fn test_refresh_bucket_mp_counts_counts_open_per_bucket(test_db: TestDatabase) {
        let pool = test_db.pool();
        let rows = [
            (MergeProposalStatus::Open, Some("a")),
            (MergeProposalStatus::Open, Some("a")),
            (MergeProposalStatus::Open, Some("b")),
            (MergeProposalStatus::Merged, Some("a")),
            (MergeProposalStatus::Open, None),
        ];
        for (i, (status, bucket)) in rows.into_iter().enumerate() {
            sqlx::query("INSERT INTO merge_proposal (url, status, rate_limit_bucket) VALUES ($1, $2, $3)")
                .bind(format!("https://example.invalid/mp/{i}"))
                .bind(status)
                .bind(bucket)
                .execute(pool)
                .await
                .unwrap();
        }

        let state = build_state(pool.clone(), Box::new(FixedRateLimiter::new(5))).await;
        janitor_publish::refresh_bucket_mp_counts(state.clone())
            .await
            .unwrap();
        let limiter = state.bucket_rate_limiter.lock().unwrap();
        assert_eq!(
            limiter.get_stats().map(|stats| stats.per_bucket),
            Some(maplit::hashmap! {"a".to_string() => 2, "b".to_string() => 1})
        );
    }
}

test_with_database! {
    schema = Core;
    async fn refresh_status_only_refreshes_recorded_proposals(test_db: TestDatabase) {
        let recorded = "https://example.invalid/proposal/1";
        let unrecorded = "https://example.invalid/proposal/2";
        sqlx::query("INSERT INTO merge_proposal (url, status) VALUES ($1, 'open')")
            .bind(recorded)
            .execute(test_db.pool())
            .await
            .unwrap();
        let app = build_app(test_db.pool().clone()).await;

        for (url, expected) in [
            (recorded, StatusCode::ACCEPTED),
            (unrecorded, StatusCode::NOT_FOUND),
        ] {
            let body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("url", url)
                .finish();
            let req = Request::builder()
                .method("POST")
                .uri("/refresh-status")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), expected, "{}", url);
        }
    }
}

async fn policy_request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&serde_json::Value>,
) -> (StatusCode, axum::body::Bytes) {
    let req = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(body) => req
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes)
}

async fn policy_json<T: DeserializeOwned>(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&serde_json::Value>,
) -> (StatusCode, T) {
    let (status, bytes) = policy_request(app, method, uri, body).await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

test_with_database! {
    schema = Core;
    async fn policy_endpoints(test_db: TestDatabase) {
        let app = build_app(test_db.pool().clone()).await;
        let ok = (StatusCode::OK, EmptyResponse {});

        let full = serde_json::json!({
            "rate_limit_bucket": "bucket-a",
            "per_branch": {
                "main": {"mode": "propose", "max_frequency_days": 7},
                "pristine-tar": {"mode": "push", "max_frequency_days": null},
            },
        });
        let bucket_only = serde_json::json!({"rate_limit_bucket": "bucket-b", "per_branch": {}});
        let no_entries = serde_json::json!({"rate_limit_bucket": null, "per_branch": {}});
        assert_eq!(policy_json(&app, "PUT", "/policy/full", Some(&full)).await, ok);
        assert_eq!(
            policy_json(&app, "PUT", "/policy/bucket-only", Some(&bucket_only)).await,
            ok
        );
        // PUT always stores an array, so a NULL column only comes from SQL.
        sqlx::query(
            "INSERT INTO named_publish_policy (name, per_branch_policy) VALUES ('null-column', NULL)",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        for (name, policy) in [
            ("full", &full),
            ("bucket-only", &bucket_only),
            ("null-column", &no_entries),
        ] {
            assert_eq!(
                policy_json(&app, "GET", &format!("/policy/{name}"), None).await,
                (StatusCode::OK, policy.clone())
            );
        }
        assert_eq!(
            policy_json(&app, "GET", "/policy/missing", None).await,
            (
                StatusCode::NOT_FOUND,
                NotFoundResponse {
                    reason: "Publish policy not found".to_string(),
                    name: Some("missing".to_string()),
                    ..Default::default()
                },
            )
        );
        assert_eq!(
            policy_json(&app, "GET", "/policy", None).await,
            (
                StatusCode::OK,
                serde_json::json!({
                    "full": full,
                    "bucket-only": bucket_only,
                    "null-column": no_entries,
                })
            )
        );

        // PUT /policy replaces every policy and drops the ones it does not list.
        let full = serde_json::json!({
            "rate_limit_bucket": "bucket-a",
            "per_branch": {"main": {"mode": "attempt-push", "max_frequency_days": null}},
        });
        let all = serde_json::json!({"full": full, "new": no_entries});
        assert_eq!(policy_json(&app, "PUT", "/policy", Some(&all)).await, ok);
        assert_eq!(
            policy_json(&app, "GET", "/policy", None).await,
            (StatusCode::OK, all)
        );

        // A policy that a candidate uses is not deleted.
        seed_codebase_and_run(test_db.pool(), "cb-1", "lintian-fixes").await;
        sqlx::query(
            "INSERT INTO candidate (campaign, value, command, publish_policy, codebase)
             VALUES ('lintian-fixes', 100, 'noop', 'full', 'cb-1')",
        )
        .execute(test_db.pool())
        .await
        .unwrap();
        assert_eq!(
            policy_json(&app, "DELETE", "/policy/full", None).await,
            (StatusCode::PRECONDITION_FAILED, EmptyResponse {})
        );
        assert_eq!(policy_json(&app, "DELETE", "/policy/new", None).await, ok);
        assert_eq!(
            policy_json(&app, "GET", "/policy", None).await,
            (StatusCode::OK, serde_json::json!({"full": full}))
        );

        // An entry without a mode is an error: the listing stops there
        // instead of leaving the entry out.
        sqlx::query(
            "INSERT INTO named_publish_policy (name, per_branch_policy)
             VALUES ('without-mode', ARRAY[ROW('main', NULL, 7::int)::branch_publish_policy])",
        )
        .execute(test_db.pool())
        .await
        .unwrap();
        let (status, bytes) = policy_request(&app, "GET", "/policy", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            r#"{"full":{"rate_limit_bucket":"bucket-a","per_branch":{"main":{"mode":"attempt-push","max_frequency_days":null}}}"#
        );
    }
}

const FAKE_FORGE_PY: &std::ffi::CStr = cr#"
from breezy.forge import UnsupportedForge, forges


def register(forge_hostname, description_format):
    class FakeForge:
        merge_proposal_description_format = description_format

        @classmethod
        def iter_instances(cls):
            yield cls()

        @classmethod
        def probe_from_hostname(cls, hostname, possible_transports=None):
            if hostname != forge_hostname:
                raise UnsupportedForge(hostname)
            return cls()

        def get_proposal_by_url(self, url):
            raise UnsupportedForge(url)

    forges.register(forge_hostname, FakeForge)


def unregister(forge_hostname):
    forges.remove(forge_hostname)
"#;

struct FakeForgeGuard(String);

impl Drop for FakeForgeGuard {
    fn drop(&mut self) {
        use pyo3::prelude::*;

        Python::attach(|py| {
            PyModule::from_code(
                py,
                FAKE_FORGE_PY,
                c"janitor_publish_fake_forge.py",
                c"janitor_publish_fake_forge",
            )
            .unwrap()
            .getattr("unregister")
            .unwrap()
            .call1((&self.0,))
            .unwrap();
        });
    }
}

/// Register a forge for `hostname` until the returned guard is dropped.
fn register_fake_forge(hostname: &str, description_format: &str) -> FakeForgeGuard {
    use pyo3::prelude::*;

    Python::attach(|py| {
        PyModule::from_code(
            py,
            FAKE_FORGE_PY,
            c"janitor_publish_fake_forge.py",
            c"janitor_publish_fake_forge",
        )
        .unwrap()
        .getattr("register")
        .unwrap()
        .call1((hostname, description_format))
        .unwrap();
    });
    FakeForgeGuard(hostname.to_string())
}

/// An app with a lintian-fixes campaign that has templates in `templates`.
async fn build_proposal_app(
    pool: PgPool,
    templates: &std::path::Path,
    merge_proposal: &str,
) -> axum::Router {
    std::fs::write(
        templates.join("lintian-fixes.md"),
        "Fix `{{ tag }}` in {{ codebase }}. See {{ external_url }}/{{ log_id }}\n",
    )
    .unwrap();
    std::fs::write(
        templates.join("lintian-fixes.txt"),
        "Fix {{ tag }} in {{ codebase }}. Role {{ role }}\n",
    )
    .unwrap();
    let config = janitor::config::read_string(&format!(
        r#"campaign {{ name: "lintian-fixes" merge_proposal {{ {merge_proposal} }} }}"#
    ))
    .unwrap();
    let state = build_state(
        pool,
        Box::new(janitor_publish::rate_limiter::NonRateLimiter),
    )
    .await;
    let mut state = Arc::into_inner(state).unwrap();
    state.config = Box::leak(Box::new(config));
    state.publish_worker.template_env_path = Some(templates.to_path_buf());
    state.publish_worker.external_url = Some("https://janitor.invalid/".parse().unwrap());
    janitor_publish::web::app(Arc::new(state))
}

/// Seed run-1 with a main result branch that targets a branch at `target`.
async fn seed_proposal_run(pool: &PgPool, target: &str) {
    seed_codebase_and_run(pool, "cb-1", "lintian-fixes").await;
    sqlx::query(
        "UPDATE run SET target_branch_url = $1, result = '{\"tag\": \"some-tag\"}' WHERE id = 'run-1'",
    )
    .bind(target)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision)
         VALUES ('run-1', 'main', '', 'rev-base', 'rev-tip')",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn get_text(app: &axum::Router, uri: &str) -> (StatusCode, String, String) {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let content_type = resp.headers()["content-type"].to_str().unwrap().to_string();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

test_with_database! {
    schema = Core;
    async fn proposal_description_uses_the_format_of_the_forge(test_db: TestDatabase) {
        breezyshim::init();
        let templates = tempfile::tempdir().unwrap();
        let app = build_proposal_app(test_db.pool().clone(), templates.path(), "").await;
        seed_proposal_run(test_db.pool(), "https://example.invalid/cb-1").await;

        for (format, content_type, description) in [
            (
                "markdown",
                "text/markdown; charset=utf-8",
                "Fix `some-tag` in cb-1. See https://janitor.invalid/run-1",
            ),
            (
                "plain",
                "text/plain; charset=utf-8",
                "Fix some-tag in cb-1. Role main",
            ),
        ] {
            let hostname = format!("{format}.invalid");
            let _forge = register_fake_forge(&hostname, format);
            sqlx::query("UPDATE run SET target_branch_url = $1 WHERE id = 'run-1'")
                .bind(format!("https://{hostname}/cb-1"))
                .execute(test_db.pool())
                .await
                .unwrap();

            assert_eq!(
                get_text(&app, "/runs/run-1/proposal-description").await,
                (StatusCode::OK, content_type.to_string(), description.to_string())
            );
        }
    }
}

test_with_database! {
    schema = Core;
    async fn proposal_description_without_a_supported_forge(test_db: TestDatabase) {
        breezyshim::init();
        let templates = tempfile::tempdir().unwrap();
        let app = build_proposal_app(test_db.pool().clone(), templates.path(), "").await;
        seed_proposal_run(test_db.pool(), "file:///srv/cb-1").await;

        let (status, body) = get_json(app, "/runs/run-1/proposal-description").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            serde_json::from_value::<ErrorResponse>(body).unwrap(),
            ErrorResponse::new("Forge unsupported: unknown.").with_code("hoster-unsupported")
        );
    }
}

test_with_database! {
    schema = Core;
    async fn proposal_title_from_template_or_description(test_db: TestDatabase) {
        seed_proposal_run(test_db.pool(), "https://example.invalid/cb-1").await;
        let templates = tempfile::tempdir().unwrap();

        let app = build_proposal_app(test_db.pool().clone(), templates.path(), "").await;
        assert_eq!(
            get_text(&app, "/runs/run-1/proposal-title").await,
            (
                StatusCode::OK,
                "text/plain; charset=utf-8".to_string(),
                "Fix some-tag in cb-1".to_string()
            )
        );

        // With an unchanged run present and an unreachable differ, rendering a
        // configured title template must still succeed without contacting the
        // differ.
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-unchanged', 'unchanged')")
            .execute(test_db.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO run (
                id, codebase, campaign, command, start_time, finish_time, description,
                result_code, branch_url, main_branch_revision, revision, value,
                change_set, logfilenames, vcs_type
             ) VALUES (
                'run-unchanged', 'cb-1', 'unchanged', 'noop', NOW(), NOW(), 'ok', 'success',
                'https://example.invalid/cb-1', 'rev-base', 'rev-base', 0, 'cs-unchanged',
                ARRAY[]::text[], 'git'
             )",
        )
        .execute(test_db.pool())
        .await
        .unwrap();

        let app = build_proposal_app(
            test_db.pool().clone(),
            templates.path(),
            r#"title: "Fix {{ tag }} & more""#,
        )
        .await;
        assert_eq!(
            get_text(&app, "/runs/run-1/proposal-title").await,
            (
                StatusCode::OK,
                "text/plain; charset=utf-8".to_string(),
                "Fix some-tag & more".to_string()
            )
        );
    }
}

test_with_database! {
    schema = Core;
    async fn proposal_of_unknown_run_campaign_or_role(test_db: TestDatabase) {
        seed_proposal_run(test_db.pool(), "https://example.invalid/cb-1").await;
        let templates = tempfile::tempdir().unwrap();
        let app = build_proposal_app(test_db.pool().clone(), templates.path(), "").await;
        let app_without_campaigns = build_app(test_db.pool().clone()).await;

        for endpoint in ["proposal-title", "proposal-description"] {
            for (app, run_id, query, reason, name) in [
                (&app, "run-2", "", "No such run", None),
                (
                    &app,
                    "run-1",
                    "?role=other",
                    "No result branch for role",
                    Some("other"),
                ),
                (
                    &app_without_campaigns,
                    "run-1",
                    "",
                    "No such campaign",
                    Some("lintian-fixes"),
                ),
            ] {
                let (status, body) =
                    get_json(app.clone(), &format!("/runs/{run_id}/{endpoint}{query}")).await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(
                    serde_json::from_value::<NotFoundResponse>(body).unwrap(),
                    NotFoundResponse {
                        reason: reason.to_string(),
                        name: name.map(str::to_string),
                        run_id: Some(janitor_types::RunId::new(run_id).unwrap()),
                        ..Default::default()
                    }
                );
            }
        }
    }
}
