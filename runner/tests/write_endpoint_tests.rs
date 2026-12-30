//! HTTP-level tests for the runner's write endpoints.
//!
//! Each test drives a route through the real axum router, then checks
//! the response body AND the database state so a passing test proves
//! the endpoint actually did what it claims. Skipped cleanly when
//! there's no test database or Redis available.

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use futures::TryStreamExt;
use janitor_runner::database::CodebaseRow;
use janitor_runner::{test_utils, ActiveRun, AppState, Backchannel};
use janitor_types::api::runner::{
    AssignmentResponse, BuildAssignmentConfig, CandidateUpload, CodebaseUpload,
    DebianBuildAssignment, ReasonResponse, ScheduledCandidate, UploadCandidatesResponse,
};
use janitor_types::api::worker::{Build, Codemod};
use janitor_types::api::VcsInfo;
use janitor_types::{Campaign, ChangeSetId, CodebaseName};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tower::ServiceExt;

/// Set up the test router + AppState, or skip if no DB/Redis.
/// `create_test_app_with_state_if_available` starts an ephemeral
/// Redis container itself when Docker is available, so tests need no
/// preinstalled Redis.
async fn setup() -> Option<(axum::Router, Arc<AppState>)> {
    test_utils::create_test_app_with_state_if_available()
        .await
        .expect("test app setup should either succeed or return None cleanly")
}

/// Like `setup()` but registers `test-campaign` (command: `true`) in
/// the config so the `POST /candidates` handler's campaign validation
/// accepts candidates targeting it.
async fn setup_with_campaign() -> Option<(axum::Router, Arc<AppState>)> {
    let builder = test_utils::TestConfigBuilder::new().with_campaign("test-campaign", "true");
    test_utils::create_test_app_with_state_with_config_if_available(builder)
        .await
        .expect("test app setup should either succeed or return None cleanly")
}

async fn get_body(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body should be JSON")
    }
}

/// Insert a codebase row directly against the test pool. Callers use
/// this to build the referenced state that a write endpoint expects.
///
/// The `codebase` table's check constraint requires
/// `(branch_url IS NULL) = (url IS NULL)`, so set both.
async fn insert_codebase(pool: &sqlx::PgPool, name: &str) {
    let url = format!("https://example.invalid/{name}");
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type)
         VALUES ($1, $2, $2, 'git')
         ON CONFLICT DO NOTHING",
    )
    .bind(name)
    .bind(&url)
    .execute(pool)
    .await
    .expect("codebase insert");
}

/// POST `codebases` to `/codebases` and return the status and JSON body.
async fn post_codebases(app: &axum::Router, codebases: &[CodebaseUpload]) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/codebases")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(codebases).unwrap()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    (status, get_body(response).await)
}

/// `DELETE /candidates/{id}` on a non-numeric id must reject with
/// 400. Verifies the parse-guard before we ever touch the DB.
#[tokio::test]
async fn delete_candidate_rejects_non_numeric_id() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::DELETE)
        .uri("/candidates/not-a-number")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = get_body(response).await;
    assert_eq!(body["reason"], "Invalid candidate ID");
}

/// `DELETE /candidates/{id}` on a missing id returns 404 with the
/// `{reason}` body.
#[tokio::test]
async fn delete_candidate_missing_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::DELETE)
        .uri("/candidates/999999")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert_eq!(body["reason"], "No such candidate");
}

/// `POST /codebases` upserts the given codebases and a subsequent
/// `GET /codebases` returns them. Verifies both the write and the
/// visible side-effect through the database.
#[tokio::test]
async fn post_codebases_upserts_and_is_visible_via_get() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let body = json!([
        {
            "name": "test-codebase-a",
            "branch_url": "https://example.invalid/a",
            "vcs_type": "git"
        },
        {
            "name": "test-codebase-b",
            "branch_url": "https://example.invalid/b",
            "vcs_type": "git"
        }
    ]);

    let req = Request::builder()
        .method(Method::POST)
        .uri("/codebases")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Confirm the rows landed via a direct query, not via
    // `GET /codebases` -- the latter would just re-run the same code
    // path we already exercised in the POST.
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM codebase WHERE name IN ('test-codebase-a', 'test-codebase-b')
         ORDER BY name",
    )
    .fetch_all(state.database.pool())
    .await
    .expect("query codebases");
    assert_eq!(
        names,
        vec!["test-codebase-a".to_string(), "test-codebase-b".to_string()]
    );
}

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

/// An upload of codebase `cb` with every field but `url` set.
fn full_upload() -> CodebaseUpload {
    CodebaseUpload {
        name: Some(CodebaseName::new("cb").unwrap()),
        branch_url: some("https://example.invalid/cb"),
        branch: some("dev"),
        subpath: some("sub"),
        vcs_type: some("git"),
        web_url: some("https://example.invalid/web/cb"),
        vcs_last_revision: some("abc"),
        value: Some(5),
        ..Default::default()
    }
}

#[tokio::test]
async fn post_codebases_stores_fields() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    assert_eq!(
        post_codebases(&app, &[full_upload()]).await,
        (StatusCode::OK, json!({}))
    );
    assert_eq!(
        state.database.get_codebases().await.unwrap(),
        vec![CodebaseRow {
            name: Some(CodebaseName::new("cb").unwrap()),
            branch_url: some("https://example.invalid/cb"),
            url: some("https://example.invalid/cb"),
            branch: some("dev"),
            subpath: some("sub"),
            vcs_type: some("git"),
            web_url: some("https://example.invalid/web/cb"),
            vcs_last_revision: some("abc"),
            value: Some(5),
        }]
    );
}

#[tokio::test]
async fn post_codebases_replaces_fields_of_existing_codebase() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let second = CodebaseUpload {
        name: Some(CodebaseName::new("cb").unwrap()),
        url: some("https://example.invalid/new"),
        vcs_type: some("bzr"),
        ..Default::default()
    };
    let pool = state.database.pool().clone();
    assert_eq!(
        post_codebases(&app, &[full_upload()]).await,
        (StatusCode::OK, json!({}))
    );
    sqlx::query("INSERT INTO candidate (codebase, campaign, command) VALUES ('cb', 'one', 'true')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        post_codebases(&app, std::slice::from_ref(&second)).await,
        (StatusCode::OK, json!({}))
    );
    // The new branch URL queues the codebase's candidate.
    let queue_rows = || {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT campaign::text, bucket::text, requester FROM queue",
        )
        .fetch_all(&pool)
    };
    let queued = vec![(
        "one".to_string(),
        "default".to_string(),
        "codebase update".to_string(),
    )];
    assert_eq!(queue_rows().await.unwrap(), queued);
    // vcs_last_revision is kept when the upload leaves it out.
    let expected = CodebaseRow {
        name: Some(CodebaseName::new("cb").unwrap()),
        branch_url: some("https://example.invalid/new"),
        url: some("https://example.invalid/new"),
        branch: None,
        subpath: some(""),
        vcs_type: some("bzr"),
        web_url: None,
        vcs_last_revision: some("abc"),
        value: None,
    };
    assert_eq!(
        state.database.get_codebases().await.unwrap(),
        vec![expected.clone()]
    );

    let third = CodebaseUpload {
        vcs_last_revision: some("def"),
        ..second
    };
    sqlx::query("DELETE FROM queue")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        post_codebases(&app, &[third]).await,
        (StatusCode::OK, json!({}))
    );
    // Same branch URL and subpath: nothing is queued.
    assert_eq!(queue_rows().await.unwrap(), vec![]);
    assert_eq!(
        state.database.get_codebases().await.unwrap(),
        vec![CodebaseRow {
            vcs_last_revision: some("def"),
            ..expected
        }]
    );
}

#[tokio::test]
async fn post_codebases_with_a_bad_entry_stores_none() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let bad = CodebaseUpload {
        name: Some(CodebaseName::new("bad").unwrap()),
        vcs_type: some("nope"),
        ..full_upload()
    };
    assert_eq!(
        post_codebases(&app, &[full_upload(), bad]).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "Database error"})
        )
    );
    assert_eq!(state.database.get_codebases().await.unwrap(), vec![]);
}

#[tokio::test]
async fn post_codebases_rejects_branch_of_other_codebase() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let other = CodebaseUpload {
        name: Some(CodebaseName::new("other").unwrap()),
        ..full_upload()
    };
    assert_eq!(
        post_codebases(&app, &[full_upload(), other]).await,
        (
            StatusCode::CONFLICT,
            json!({
                "reason": "codebase other has the same branch URL and subpath as another codebase"
            })
        )
    );
    assert_eq!(state.database.get_codebases().await.unwrap(), vec![]);
}

#[tokio::test]
async fn post_codebases_rejects_javascript_web_url() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let upload = CodebaseUpload {
        web_url: some("javascript:alert(1)"),
        ..full_upload()
    };
    assert_eq!(
        post_codebases(&app, &[upload]).await,
        (
            StatusCode::BAD_REQUEST,
            serde_json::to_value(ReasonResponse::new(
                "web_url javascript:alert(1) cannot be linked to"
            ))
            .unwrap()
        )
    );
    assert_eq!(state.database.get_codebases().await.unwrap(), vec![]);
}

/// `GET /codebases?branch_url=...` filters to codebases whose
/// `branch_url` matches any supplied value. Repeated keys are
/// honoured.
#[tokio::test]
async fn get_codebases_filters_by_branch_url() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    for name in ["cb-a", "cb-b", "cb-c"] {
        insert_codebase(state.database.pool(), name).await;
    }

    let req = Request::builder()
        .method(Method::GET)
        .uri(
            "/codebases?branch_url=https%3A%2F%2Fexample.invalid%2Fcb-a\
              &branch_url=https%3A%2F%2Fexample.invalid%2Fcb-c",
        )
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let mut names: Vec<String> = body
        .as_array()
        .expect("array")
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["cb-a".to_string(), "cb-c".to_string()]);
}

/// `GET /codebases` with no `branch_url` still returns every codebase.
#[tokio::test]
async fn get_codebases_without_filter_returns_all() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    for name in ["cb-a", "cb-b"] {
        insert_codebase(state.database.pool(), name).await;
    }

    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let mut names: Vec<String> = body
        .as_array()
        .expect("array")
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["cb-a".to_string(), "cb-b".to_string()]);
}

/// `GET /codebases?branch_url=...` with a URL that matches nothing
/// returns an empty list, not a 404.
#[tokio::test]
async fn get_codebases_filter_with_no_match_returns_empty() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    insert_codebase(state.database.pool(), "cb-a").await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases?branch_url=https%3A%2F%2Fnope.invalid%2Fx")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body, json!([]));
}

/// `POST /schedule` with a nonexistent `run_id` returns 404 with the
/// `{reason}` body.
#[tokio::test]
async fn post_schedule_with_missing_run_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let body = json!({"run_id": "no-such-run"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/schedule")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert_eq!(body["reason"], "Run not found");
}

/// `POST /schedule` without any of `run_id`, `campaign`, `codebase`
/// returns 400 with `{reason: "missing campaign"}` -- the handler
/// gates on `campaign` first when no `run_id` is provided.
#[tokio::test]
async fn post_schedule_missing_campaign_returns_400() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::POST)
        .uri("/schedule")
        .header("content-type", "application/json")
        .body(Body::from(json!({}).to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = get_body(response).await;
    assert_eq!(body["reason"], "missing campaign");
}

/// `POST /runs/{id}` on an unknown run returns 404 with a
/// `{reason}` body.
#[tokio::test]
async fn post_update_run_missing_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let body = json!({"publish_status": "approved"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/runs/no-such-run")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(
        body["reason"]
            .as_str()
            .is_some_and(|s| s.contains("no such run")),
        "expected `no such run` in reason, got {}",
        body
    );
}

/// `POST /runs/{id}` on an existing run updates `publish_status` and
/// returns a payload echoing the change. Verifies through a direct DB
/// query that the row was actually mutated.
#[tokio::test]
async fn post_update_run_persists_publish_status() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();

    // Seed: one codebase, one change_set, one run row.
    insert_codebase(&pool, "update-run-codebase").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-upd")
        .bind("test-campaign")
        .execute(&pool)
        .await
        .expect("insert change_set");
    // `revision` must be set so publish_status='approved' satisfies
    // the run check `publish_status != 'approved' or revision is not null`.
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code, revision,
             start_time, finish_time, logfilenames, change_set
         )
         VALUES ($1, '', $2, $3, $4, $5,
                 NOW() - INTERVAL '1 minute', NOW(), '{}', $6)",
    )
    .bind("run-upd-1")
    .bind("test-campaign")
    .bind("update-run-codebase")
    .bind("success")
    .bind("rev-upd-1")
    .bind("cs-upd")
    .execute(&pool)
    .await
    .expect("insert run");

    let body = json!({"publish_status": "approved"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/runs/run-upd-1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["run_id"], "run-upd-1");
    assert_eq!(body["publish_status"], "approved");
    assert_eq!(body["campaign"], "test-campaign");
    assert_eq!(body["codebase"], "update-run-codebase");

    // publish_status is a Postgres ENUM; cast to text so
    // query_scalar<String> can decode it.
    let stored: Option<String> =
        sqlx::query_scalar("SELECT publish_status::text FROM run WHERE id = 'run-upd-1'")
            .fetch_one(&pool)
            .await
            .expect("fetch stored publish_status");
    assert_eq!(stored.as_deref(), Some("approved"));
}

/// `POST /kill/{id}` on an unknown run returns 404 with the
/// `{reason}` body.
#[tokio::test]
async fn post_kill_missing_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::POST)
        .uri("/kill/no-such-run")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(
        body["reason"]
            .as_str()
            .is_some_and(|s| s.contains("No such current run")),
        "expected `No such current run` in reason, got {}",
        body
    );
}

/// `POST /active-runs/{id}/finish` on an unknown run returns 404
/// with the `{reason}` shape Python emits.
#[tokio::test]
async fn post_finish_missing_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    // Real `/finish` expects multipart; a plain empty body reaches the
    // "no such run" branch first because the run-id lookup happens
    // before multipart parsing.
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/no-such-run/finish")
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Body::from("--x--\r\n"))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(
        body["reason"]
            .as_str()
            .is_some_and(|s| s.contains("no such run")),
        "expected `no such run` in reason, got {}",
        body
    );
}

/// `POST /candidates` accepts an empty list and returns a success
/// response with all buckets empty. Sanity check on the request
/// shape and the response envelope.
#[tokio::test]
async fn post_candidates_empty_list_returns_success_envelope() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(json!([]).to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    // Empty list -> nothing succeeded, nothing rejected. All buckets
    // are present in the envelope even when empty so callers can
    // parse a fixed shape.
    assert_eq!(body["success"], json!([]));
    assert_eq!(body["unknown_campaigns"], json!([]));
    assert_eq!(body["unknown_codebases"], json!([]));
    assert_eq!(body["invalid_command"], json!([]));
    assert_eq!(body["invalid_value"], json!([]));
    assert_eq!(body["unknown_publish_policies"], json!([]));
    assert_eq!(body["unknown_change_sets"], json!([]));
}

/// `POST /candidates` with a candidate for an unknown campaign
/// records it in `unknown_campaigns` and skips it.
#[tokio::test]
async fn post_candidates_records_unknown_campaign() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-unk-campaign-cb").await;

    let body = json!([{
        "codebase": "cand-unk-campaign-cb",
        "campaign": "not-a-real-campaign",
        "command": "true",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["success"], json!([]));
    assert_eq!(
        body["unknown_campaigns"],
        json!(["not-a-real-campaign"]),
        "candidate for unknown campaign should be listed in unknown_campaigns"
    );
    assert_eq!(body["unknown_codebases"], json!([]));
}

/// `POST /candidates` on a candidate whose codebase does not exist
/// returns 422. Ours diverges from Python here (Python collects it in
/// `unknown_codebases` via the FK-violation path); this test pins the
/// Rust-side gate so we do not regress silently.
#[tokio::test]
async fn post_candidates_missing_codebase_field_is_unprocessable() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let body = json!([{
        "campaign": "any-campaign",
        "command": "true",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

/// A candidate field with the wrong type rejects the whole upload
/// before anything is written, including the candidates before it.
#[tokio::test]
async fn post_candidates_wrong_field_type_is_unprocessable() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-type-cb").await;

    let body = json!([
        {"codebase": "cand-type-cb", "campaign": "test-campaign"},
        {"codebase": "cand-type-cb", "campaign": "test-campaign", "value": "5"},
    ]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let candidates: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM candidate WHERE codebase = 'cand-type-cb'")
            .fetch_one(&pool)
            .await
            .expect("candidate count");
    assert_eq!(candidates, 0);
}

/// `GET /runs/{id}` on an existing run returns `{codebase, campaign,
/// publish_status}`.
#[tokio::test]
async fn get_run_returns_codebase_campaign_publish_status() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "get-run-cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-get")
        .bind("test-campaign")
        .execute(&pool)
        .await
        .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code,
             start_time, finish_time, logfilenames, change_set
         )
         VALUES ($1, '', $2, $3, $4,
                 NOW() - INTERVAL '1 minute', NOW(), '{}', $5)",
    )
    .bind("run-get-1")
    .bind("test-campaign")
    .bind("get-run-cb")
    .bind("success")
    .bind("cs-get")
    .execute(&pool)
    .await
    .expect("insert run");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-get-1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["codebase"], "get-run-cb");
    assert_eq!(body["campaign"], "test-campaign");
    // publish_status is nullable until set; either JSON null or a
    // string is acceptable, but the key must be present so clients
    // can rely on the shape.
    assert!(
        body.get("publish_status").is_some(),
        "publish_status key must be present, got {body}"
    );
}

/// `GET /runs/{id}` returns the run's result code, revisions, VCS
/// metadata and the `new_result_branch` entries so site callers can
/// stop reading the `run` table directly.
#[tokio::test]
async fn get_run_returns_run_detail_with_result_branches() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "get-run-detail-cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-detail")
        .bind("test-campaign")
        .execute(&pool)
        .await
        .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code,
             main_branch_revision, revision,
             vcs_type, branch_url,
             start_time, finish_time, logfilenames, change_set
         )
         VALUES ($1, '', $2, $3, $4, $5, $6, $7::vcs_type, $8,
                 NOW() - INTERVAL '1 minute', NOW(), '{}', $9)",
    )
    .bind("run-detail-1")
    .bind("test-campaign")
    .bind("get-run-detail-cb")
    .bind("success")
    .bind("base-rev")
    .bind("tip-rev")
    .bind("git")
    .bind("https://example.invalid/get-run-detail-cb")
    .bind("cs-detail")
    .execute(&pool)
    .await
    .expect("insert run");
    sqlx::query(
        "INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind("run-detail-1")
    .bind("main")
    .bind("origin/main")
    .bind("base-rev")
    .bind("tip-rev")
    .execute(&pool)
    .await
    .expect("insert new_result_branch");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-detail-1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["id"], "run-detail-1");
    assert_eq!(body["codebase"], "get-run-detail-cb");
    assert_eq!(body["campaign"], "test-campaign");
    assert_eq!(body["result_code"], "success");
    assert_eq!(body["main_branch_revision"], "base-rev");
    assert_eq!(body["revision"], "tip-rev");
    assert_eq!(body["vcs_type"], "git");
    assert_eq!(
        body["branch_url"],
        "https://example.invalid/get-run-detail-cb"
    );
    assert_eq!(body["publish_status"], "unknown");
    assert_eq!(
        body["result_branches"],
        json!([{
            "role": "main",
            "remote_name": "origin/main",
            "base_revision": "base-rev",
            "revision": "tip-rev",
        }])
    );
}

/// `GET /runs/{id}` on an unknown run returns 404 with the
/// `{reason}` body.
#[tokio::test]
async fn get_run_missing_returns_404() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/no-such-run")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(
        body["reason"]
            .as_str()
            .is_some_and(|s| s.contains("no such run")),
        "expected `no such run` in reason, got {body}"
    );
}

/// Seed a run with the extra fields the /runs list surfaces. Also
/// upserts the `worker-a` row the FK points at.
#[allow(clippy::too_many_arguments)]
async fn insert_run(
    pool: &sqlx::PgPool,
    id: &str,
    codebase: &str,
    campaign: &str,
    change_set: &str,
    result_code: &str,
    finish_time: chrono::DateTime<chrono::Utc>,
    revision: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO worker (name, password) VALUES ('worker-a', 'x') \
         ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .expect("insert worker");
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code,
             start_time, finish_time, logfilenames,
             change_set, revision, main_branch_revision,
             worker, worker_link, failure_transient, description
         )
         VALUES ($1, '', $2::campaign_name, $3, $4,
                 $5 - INTERVAL '30 seconds', $5, '{}',
                 $6, $7, 'base-rev',
                 'worker-a', 'https://worker.invalid/a', false, 'ok')",
    )
    .bind(id)
    .bind(campaign)
    .bind(codebase)
    .bind(result_code)
    .bind(finish_time)
    .bind(change_set)
    .bind(revision)
    .execute(pool)
    .await
    .expect("insert run");
}

/// `GET /runs` filters by codebase+campaign and returns the newest row
/// first, with the fields the site callers need.
#[tokio::test]
async fn list_runs_filters_by_codebase_and_campaign() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "alpha").await;
    insert_codebase(&pool, "beta").await;
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES \
         ('cs-list-a', 'test-campaign'), ('cs-list-b', 'other-campaign')",
    )
    .execute(&pool)
    .await
    .expect("insert change_sets");

    let older = Utc.with_ymd_and_hms(2026, 1, 10, 12, 0, 0).unwrap();
    let newer = Utc.with_ymd_and_hms(2026, 2, 10, 12, 0, 0).unwrap();

    insert_run(
        &pool,
        "r-alpha-old",
        "alpha",
        "test-campaign",
        "cs-list-a",
        "success",
        older,
        Some("rev-1"),
    )
    .await;
    insert_run(
        &pool,
        "r-alpha-new",
        "alpha",
        "test-campaign",
        "cs-list-a",
        "success",
        newer,
        Some("rev-2"),
    )
    .await;
    insert_run(
        &pool,
        "r-beta",
        "beta",
        "test-campaign",
        "cs-list-a",
        "success",
        newer,
        Some("rev-3"),
    )
    .await;
    insert_run(
        &pool,
        "r-other",
        "alpha",
        "other-campaign",
        "cs-list-b",
        "success",
        newer,
        Some("rev-4"),
    )
    .await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs?codebase=alpha&campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = get_body(response).await;
    let runs = body["runs"].as_array().expect("runs array");
    let ids: Vec<&str> = runs.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["r-alpha-new", "r-alpha-old"]);

    let newest = &runs[0];
    assert_eq!(newest["codebase"], "alpha");
    assert_eq!(newest["campaign"], "test-campaign");
    assert_eq!(newest["result_code"], "success");
    assert_eq!(newest["revision"], "rev-2");
    assert_eq!(newest["main_branch_revision"], "base-rev");
    assert_eq!(newest["worker_name"], "worker-a");
    assert_eq!(newest["worker_link"], "https://worker.invalid/a");
    assert_eq!(newest["failure_transient"], false);
    assert_eq!(newest["description"], "ok");
    assert_eq!(newest["duration_seconds"], 30);
    assert!(newest["start_time"].as_str().is_some());
    assert!(newest["finish_time"].as_str().is_some());
}

/// `GET /runs?revision=...&result_code=success&limit=1` finds the
/// unchanged-baseline run that handle_archive_diff currently looks up
/// directly against the `run` table.
#[tokio::test]
async fn list_runs_finds_unchanged_baseline() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-base', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");

    let earlier = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
    let later = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();

    insert_run(
        &pool,
        "r-base-old",
        "cb",
        "test-campaign",
        "cs-base",
        "success",
        earlier,
        Some("tgt-rev"),
    )
    .await;
    insert_run(
        &pool,
        "r-base-new",
        "cb",
        "test-campaign",
        "cs-base",
        "success",
        later,
        Some("tgt-rev"),
    )
    .await;
    insert_run(
        &pool,
        "r-failed",
        "cb",
        "test-campaign",
        "cs-base",
        "build-failed",
        later,
        Some("tgt-rev"),
    )
    .await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs?codebase=cb&revision=tgt-rev&result_code=success&limit=1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let runs = body["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["id"], "r-base-new");
}

/// `GET /runs` with no filters returns every run; `offset` skips
/// leading rows so paginators can walk history.
#[tokio::test]
async fn list_runs_paginates_with_offset() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-page', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    for (i, id) in ["r-1", "r-2", "r-3"].iter().enumerate() {
        let ft = Utc
            .with_ymd_and_hms(2026, 1, (i + 1) as u32 * 2, 12, 0, 0)
            .unwrap();
        insert_run(
            &pool,
            id,
            "cb",
            "test-campaign",
            "cs-page",
            "success",
            ft,
            None,
        )
        .await;
    }

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs?codebase=cb&limit=1&offset=1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let runs = body["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["id"], "r-2");
}

/// `GET /runs/result-codes` counts runs per result code and honours the
/// `campaign` and `since` filters.
#[tokio::test]
async fn result_codes_counts_runs() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "cb").await;
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES \
         ('cs-a', 'test-campaign'), ('cs-b', 'other-campaign')",
    )
    .execute(&pool)
    .await
    .expect("insert change_set");
    let day = |d| Utc.with_ymd_and_hms(2026, 1, d, 12, 0, 0).unwrap();
    insert_run(
        &pool,
        "r-1",
        "cb",
        "test-campaign",
        "cs-a",
        "success",
        day(1),
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-2",
        "cb",
        "test-campaign",
        "cs-a",
        "build-failed",
        day(2),
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-3",
        "cb",
        "test-campaign",
        "cs-a",
        "build-failed",
        day(4),
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-4",
        "cb",
        "other-campaign",
        "cs-b",
        "success",
        day(5),
        None,
    )
    .await;
    sqlx::query("UPDATE run SET failure_transient = true WHERE id = 'r-3'")
        .execute(&pool)
        .await
        .expect("mark transient");

    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            let req = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            get_body(response).await
        }
    };

    assert_eq!(
        get("/runs/result-codes").await,
        serde_json::json!({"result_codes": [
            {"result_code": "build-failed", "count": 2, "transient": 1,
             "last_finish_time": "2026-01-04T12:00:00Z"},
            {"result_code": "success", "count": 2, "transient": 0,
             "last_finish_time": "2026-01-05T12:00:00Z"},
        ]})
    );
    assert_eq!(
        get("/runs/result-codes?campaign=test-campaign&since=2026-01-03T00:00:00Z").await,
        serde_json::json!({"result_codes": [
            {"result_code": "build-failed", "count": 1, "transient": 1,
             "last_finish_time": "2026-01-04T12:00:00Z"},
        ]})
    );
}

/// `GET /queue/buckets` counts queued items per bucket and campaign, in the
/// order the buckets are served.
#[tokio::test]
async fn queue_buckets_counts_items() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    for (codebase, campaign, bucket) in [
        ("cb-1", "test-campaign", "default"),
        ("cb-2", "test-campaign", "default"),
        ("cb-3", "other-campaign", "default"),
        ("cb-1", "control", "control"),
    ] {
        insert_codebase(&pool, codebase).await;
        sqlx::query(
            "INSERT INTO queue (codebase, campaign, command, bucket) \
             VALUES ($1, $2::campaign_name, 'true', $3::queue_bucket)",
        )
        .bind(codebase)
        .bind(campaign)
        .bind(bucket)
        .execute(&pool)
        .await
        .expect("insert queue row");
    }

    let req = Request::builder()
        .method(Method::GET)
        .uri("/queue/buckets")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        get_body(response).await,
        serde_json::json!({"buckets": [
            {"bucket": "control", "campaign": "control", "count": 1},
            {"bucket": "default", "campaign": "test-campaign", "count": 2},
            {"bucket": "default", "campaign": "other-campaign", "count": 1},
        ]})
    );
}

/// Seed one candidate row for (codebase, campaign).
async fn insert_candidate(pool: &sqlx::PgPool, codebase: &str, campaign: &str) {
    sqlx::query(
        "INSERT INTO candidate (codebase, campaign, command) \
         VALUES ($1, $2::campaign_name, 'true')",
    )
    .bind(codebase)
    .bind(campaign)
    .execute(pool)
    .await
    .expect("insert candidate");
}

/// `GET /candidates/unprocessed` returns candidates with no run,
/// filterable by campaign.
#[tokio::test]
async fn list_unprocessed_candidates_filters_by_campaign() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    for cb in ["alpha", "beta"] {
        insert_codebase(&pool, cb).await;
    }
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES \
         ('cs-unproc', 'test-campaign'), ('cs-unproc-other', 'other-campaign')",
    )
    .execute(&pool)
    .await
    .expect("insert change_sets");
    // alpha/test-campaign has a run; alpha/other-campaign does not;
    // beta/test-campaign does not; beta/other-campaign does not. All
    // four have candidates.
    insert_candidate(&pool, "alpha", "test-campaign").await;
    insert_candidate(&pool, "alpha", "other-campaign").await;
    insert_candidate(&pool, "beta", "test-campaign").await;
    insert_candidate(&pool, "beta", "other-campaign").await;
    insert_run(
        &pool,
        "r-alpha-tc",
        "alpha",
        "test-campaign",
        "cs-unproc",
        "success",
        Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap(),
        None,
    )
    .await;

    // No filter: three unprocessed pairs.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates/unprocessed")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let got: Vec<(String, String)> = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["codebase"].as_str().unwrap().to_string(),
                c["campaign"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("alpha".to_string(), "other-campaign".to_string()),
            ("beta".to_string(), "other-campaign".to_string()),
            ("beta".to_string(), "test-campaign".to_string()),
        ]
    );

    // Filter to a single campaign.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates/unprocessed?campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let got: Vec<(String, String)> = body["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["codebase"].as_str().unwrap().to_string(),
                c["campaign"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![("beta".to_string(), "test-campaign".to_string()),]
    );
}

/// `GET /runs/current` returns the newest run per (codebase, campaign)
/// from the `last_effective_runs` view (default) and filters by
/// campaign.
#[tokio::test]
async fn list_current_runs_returns_newest_per_codebase_campaign() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "alpha").await;
    insert_codebase(&pool, "beta").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-latest', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    insert_candidate(&pool, "alpha", "test-campaign").await;
    insert_candidate(&pool, "beta", "test-campaign").await;

    let older = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
    let newer = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
    // alpha: two success runs, only the newer should appear.
    insert_run(
        &pool,
        "r-alpha-old",
        "alpha",
        "test-campaign",
        "cs-latest",
        "success",
        older,
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-alpha-new",
        "alpha",
        "test-campaign",
        "cs-latest",
        "success",
        newer,
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-beta",
        "beta",
        "test-campaign",
        "cs-latest",
        "build-failed",
        newer,
        None,
    )
    .await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/current?campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let mut got: Vec<(String, String)> = body["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_string(),
                r["result_code"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("r-alpha-new".to_string(), "success".to_string()),
            ("r-beta".to_string(), "build-failed".to_string()),
        ]
    );
}

/// `GET /runs/current/stats?group_by=result_code` aggregates runs by
/// result code and can include a synthetic `never-processed` bucket
/// counting candidates without runs.
#[tokio::test]
async fn list_current_run_stats_group_by_result_code() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "alpha").await;
    insert_codebase(&pool, "beta").await;
    insert_codebase(&pool, "gamma").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-stats', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    for cb in ["alpha", "beta", "gamma"] {
        insert_candidate(&pool, cb, "test-campaign").await;
    }
    let ts = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
    insert_run(
        &pool,
        "r-alpha",
        "alpha",
        "test-campaign",
        "cs-stats",
        "success",
        ts,
        None,
    )
    .await;
    insert_run(
        &pool,
        "r-beta",
        "beta",
        "test-campaign",
        "cs-stats",
        "build-failed",
        ts,
        None,
    )
    .await;
    // gamma has a candidate but no run.

    // Without include_never_processed: only alpha and beta are counted.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/current/stats?group_by=result_code&campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let got: std::collections::BTreeMap<String, i64> = body["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["label"].as_str().unwrap().to_string(),
                b["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        std::collections::BTreeMap::from([
            ("success".to_string(), 1),
            ("build-failed".to_string(), 1),
        ])
    );

    // With include_never_processed=1: gamma shows up.
    let req = Request::builder()
        .method(Method::GET)
        .uri(
            "/runs/current/stats?group_by=result_code&campaign=test-campaign\
             &include_never_processed=true",
        )
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let got: std::collections::BTreeMap<String, i64> = body["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["label"].as_str().unwrap().to_string(),
                b["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        std::collections::BTreeMap::from([
            ("success".to_string(), 1),
            ("build-failed".to_string(), 1),
            ("never-processed".to_string(), 1),
        ])
    );
}

/// `GET /runs/current/stats?group_by=failure_stage` groups by failure
/// stage (NULL for runs that didn't fail).
#[tokio::test]
async fn list_current_run_stats_group_by_failure_stage() {
    use chrono::{TimeZone, Utc};
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();

    insert_codebase(&pool, "alpha").await;
    insert_codebase(&pool, "beta").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-stages', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    insert_candidate(&pool, "alpha", "test-campaign").await;
    insert_candidate(&pool, "beta", "test-campaign").await;
    let ts = Utc.with_ymd_and_hms(2026, 2, 1, 12, 0, 0).unwrap();
    // Two runs failed at the same stage.
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code,
             start_time, finish_time, logfilenames,
             change_set, failure_stage
         )
         VALUES ($1, '', 'test-campaign'::campaign_name, $2, 'build-failed',
                 $3 - INTERVAL '30 seconds', $3, '{}', 'cs-stages', $4)",
    )
    .bind("r-alpha")
    .bind("alpha")
    .bind(ts)
    .bind("build")
    .execute(&pool)
    .await
    .expect("insert run");
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code,
             start_time, finish_time, logfilenames,
             change_set, failure_stage
         )
         VALUES ($1, '', 'test-campaign'::campaign_name, $2, 'build-failed',
                 $3 - INTERVAL '30 seconds', $3, '{}', 'cs-stages', $4)",
    )
    .bind("r-beta")
    .bind("beta")
    .bind(ts)
    .bind("build")
    .execute(&pool)
    .await
    .expect("insert run");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/current/stats?group_by=failure_stage&campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let got: std::collections::BTreeMap<String, i64> = body["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["label"].as_str().unwrap().to_string(),
                b["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        std::collections::BTreeMap::from([("build".to_string(), 2),])
    );
}

/// `GET /status` returns the three fields the Python handler emits:
/// `processing`, `avoid_hosts`, `rate_limit_hosts`. With an empty
/// active-runs set and no env overrides, all three come back empty.
#[tokio::test]
async fn get_status_returns_python_shape() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/status")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert!(body["processing"].is_array(), "processing must be an array");
    assert!(
        body["avoid_hosts"].is_array(),
        "avoid_hosts must be an array"
    );
    assert!(
        body["rate_limit_hosts"].is_object(),
        "rate_limit_hosts must be an object"
    );
}

/// `GET /queue` returns the entries currently in the queue table.
#[tokio::test]
async fn get_queue_returns_scheduled_entries() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "queue-listing-cb").await;
    sqlx::query(
        "INSERT INTO queue (codebase, campaign, command, context)
         VALUES ($1, $2, $3, $4)",
    )
    .bind("queue-listing-cb")
    .bind("test-campaign")
    .bind("true")
    .bind("some-context")
    .execute(&pool)
    .await
    .expect("insert queue row");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/queue")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let entries = body.as_array().expect("body should be an array");
    let found = entries
        .iter()
        .find(|e| e["codebase"] == "queue-listing-cb" && e["campaign"] == "test-campaign");
    let entry = found.expect("expected our seeded row to appear in /queue");
    assert_eq!(entry["command"], "true");
    assert_eq!(entry["context"], "some-context");
    assert!(entry["queue_id"].is_i64(), "queue_id must be a number");
}

/// `POST /kill/{id}` on a run whose backchannel does not support
/// killing returns 501. Jenkins backchannel always returns
/// `PingError::NotSupported`.
#[tokio::test]
async fn post_kill_jenkins_run_returns_501() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let active_run = ActiveRun {
        worker_name: "jenkins-worker".to_string(),
        worker_link: None,
        queue_id: 1,
        log_id: janitor_types::RunId::new("run-kill-not-supported").unwrap(),
        start_time: Utc::now(),
        finish_time: None,
        estimated_duration: None,
        campaign: janitor_types::Campaign::new("test-campaign").unwrap(),
        change_set: None,
        command: "true".to_string(),
        codebase: janitor_types::CodebaseName::new("kill-cb").unwrap(),
        backchannel: Backchannel::Jenkins {
            my_url: "http://jenkins.example.invalid/".to_string(),
            jenkins: Some(json!({})),
        },
        vcs_info: VcsInfo::default(),
        instigated_context: None,
        resume_from: None,
    };
    state.active_runs.store(active_run).await;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/kill/run-kill-not-supported")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let body = get_body(response).await;
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|s| s.contains("Jenkins")),
        "expected error to mention Jenkins, got {body}"
    );

    // Cleanup so the row does not leak across serial tests.
    let _ = state
        .active_runs
        .remove(&janitor_types::RunId::new("run-kill-not-supported").unwrap())
        .await;
}

/// `GET /active-runs` returns the empty list when no run is active.
#[tokio::test]
async fn get_active_runs_returns_empty_array_when_idle() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    // Each test uses a UUID-namespaced ActiveRunStore key, so no
    // other test's runs are visible here.
    assert_eq!(body, json!([]));
}

/// `POST /schedule` for an existing candidate returns the four
/// scheduling-envelope fields plus `queue_position` and
/// `queue_wait_time`.
#[tokio::test]
async fn post_schedule_returns_queue_position() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "sched-pos-cb").await;
    sqlx::query(
        "INSERT INTO candidate (codebase, campaign, command)
         VALUES ($1, $2, $3)",
    )
    .bind("sched-pos-cb")
    .bind("test-campaign")
    .bind("true")
    .execute(&pool)
    .await
    .expect("insert candidate");

    let body = json!({
        "codebase": "sched-pos-cb",
        "campaign": "test-campaign",
    });
    let req = Request::builder()
        .method(Method::POST)
        .uri("/schedule")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["campaign"], "test-campaign");
    assert_eq!(body["codebase"], "sched-pos-cb");
    for key in [
        "offset",
        "bucket",
        "queue_id",
        "estimated_duration_seconds",
        "queue_position",
        "queue_wait_time",
    ] {
        assert!(
            body.get(key).is_some(),
            "response must include `{key}`, got {body}"
        );
    }
}

/// `POST /candidates` for a known campaign with a known codebase
/// lands in the `success` bucket and writes a `queue` row.
#[tokio::test]
async fn post_candidates_success_path_writes_queue_row() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-ok-cb").await;

    let body = json!([{
        "codebase": "cand-ok-cb",
        "campaign": "test-campaign",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let success = body["success"]
        .as_array()
        .expect("success must be an array");
    assert_eq!(success.len(), 1, "expected one success entry: {body}");
    let entry = &success[0];
    assert_eq!(entry["codebase"], "cand-ok-cb");
    assert_eq!(entry["campaign"], "test-campaign");
    for key in ["bucket", "change_set", "offset", "queue-id", "refresh"] {
        assert!(
            entry.get(key).is_some(),
            "success entry must include `{key}`, got {entry}"
        );
    }
    assert_eq!(body["unknown_campaigns"], json!([]));
    assert_eq!(body["unknown_codebases"], json!([]));
    assert_eq!(body["invalid_value"], json!([]));

    // The candidate row must be in the queue table now.
    let queue_row: Option<(String, String)> =
        sqlx::query_as("SELECT codebase, campaign::text FROM queue WHERE codebase = 'cand-ok-cb'")
            .fetch_optional(&pool)
            .await
            .expect("queue lookup");
    let (codebase, campaign) = queue_row.expect("expected queue row for cand-ok-cb");
    assert_eq!(codebase, "cand-ok-cb");
    assert_eq!(campaign, "test-campaign");
}

/// `POST /candidates` with `value: 0` records the candidate in
/// `invalid_value` and does not queue it.
#[tokio::test]
async fn post_candidates_records_invalid_value() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-invalid-cb").await;

    let body = json!([{
        "codebase": "cand-invalid-cb",
        "campaign": "test-campaign",
        "value": 0,
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["success"], json!([]));
    assert_eq!(
        body["invalid_value"],
        json!([0]),
        "value=0 must land in invalid_value, got {body}"
    );

    // Nothing should have been queued.
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM queue WHERE codebase = 'cand-invalid-cb'")
            .fetch_one(&pool)
            .await
            .expect("queue count");
    assert_eq!(count, 0, "invalid-value candidate must not enter the queue");
}

/// `POST /candidates` referencing an unknown `publish-policy` records
/// the policy name in `unknown_publish_policies` (FK-violation
/// branch).
#[tokio::test]
async fn post_candidates_records_unknown_publish_policy() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-unk-pp-cb").await;

    let body = json!([{
        "codebase": "cand-unk-pp-cb",
        "campaign": "test-campaign",
        "publish-policy": "no-such-policy",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["success"], json!([]));
    assert_eq!(
        body["unknown_publish_policies"],
        json!(["no-such-policy"]),
        "unknown publish policy must land in unknown_publish_policies, got {body}"
    );
}

/// `POST /candidates` for a known campaign but a codebase that does
/// not have a row in the `codebase` table records it in
/// `unknown_codebases` via the FK-violation branch.
#[tokio::test]
async fn post_candidates_records_unknown_codebase_via_fk_violation() {
    let Some((app, _state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    // Note: no insert_codebase() -- we WANT the FK to fail.
    let body = json!([{
        "codebase": "codebase-that-does-not-exist",
        "campaign": "test-campaign",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["success"], json!([]));
    assert_eq!(
        body["unknown_codebases"],
        json!(["codebase-that-does-not-exist"]),
        "candidate for missing codebase FK must land in unknown_codebases, got {body}"
    );
}

/// `POST /candidates` stores the known candidate and lists every unknown name.
#[tokio::test]
async fn post_candidates_records_unknowns() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    for codebase in ["cand-unk-a", "cand-unk-b", "cand-unk-c"] {
        insert_codebase(&pool, codebase).await;
    }
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind("cand-unk-known")
    .bind("test-campaign")
    .execute(&pool)
    .await
    .expect("insert change_set");

    let candidate = |codebase: &str, campaign: &str| CandidateUpload {
        codebase: CodebaseName::new(codebase).unwrap(),
        campaign: Campaign::new(campaign).unwrap(),
        command: None,
        change_set: None,
        value: None,
        success_chance: None,
        context: None,
        publish_policy: None,
        bucket: None,
        requester: None,
        followup_for: None,
    };
    let body = vec![
        CandidateUpload {
            change_set: Some(ChangeSetId::new("cand-unk-known").unwrap()),
            ..candidate("cand-unk-a", "test-campaign")
        },
        candidate("cand-unk-a", "no-such-campaign"),
        candidate("cand-unk-missing", "test-campaign"),
        CandidateUpload {
            publish_policy: Some("no-such-policy".to_string()),
            ..candidate("cand-unk-b", "test-campaign")
        },
        CandidateUpload {
            change_set: Some(ChangeSetId::new("no-such-change-set").unwrap()),
            ..candidate("cand-unk-c", "test-campaign")
        },
    ];
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let response: UploadCandidatesResponse =
        serde_json::from_value(get_body(response).await).unwrap();
    assert_eq!(
        response,
        UploadCandidatesResponse {
            success: vec![ScheduledCandidate {
                campaign: Campaign::new("test-campaign").unwrap(),
                codebase: CodebaseName::new("cand-unk-a").unwrap(),
                bucket: "default".to_string(),
                change_set: Some(ChangeSetId::new("cand-unk-known").unwrap()),
                offset: 35000.0,
                estimated_duration: 15,
                queue_id: 1,
                refresh: false,
            }],
            invalid_command: vec![],
            invalid_value: vec![],
            unknown_campaigns: vec![Campaign::new("no-such-campaign").unwrap()],
            unknown_codebases: vec![CodebaseName::new("cand-unk-missing").unwrap()],
            unknown_publish_policies: vec!["no-such-policy".to_string()],
            unknown_change_sets: vec![ChangeSetId::new("no-such-change-set").unwrap()],
        }
    );

    let candidates: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT codebase, change_set FROM candidate
         WHERE starts_with(codebase, 'cand-unk-') ORDER BY codebase",
    )
    .fetch_all(&pool)
    .await
    .expect("candidate lookup");
    assert_eq!(
        candidates,
        vec![("cand-unk-a".to_string(), Some("cand-unk-known".to_string()))]
    );
}

/// `GET /health` returns the full JSON health report with the four
/// component checks (database, vcs, logs, artifacts) and an overall
/// `status`. Rust-side probe -- Python's /health returns plain "ok".
#[tokio::test]
async fn get_health_returns_component_report() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["service"], "janitor-runner");
    let checks = body["checks"].as_array().expect("checks must be an array");
    let names: Vec<&str> = checks.iter().filter_map(|c| c["name"].as_str()).collect();
    assert!(
        names.contains(&"database"),
        "expected database check, got {body}"
    );
    assert!(names.contains(&"logs"), "expected logs check, got {body}");
    assert!(names.contains(&"vcs"), "expected vcs check, got {body}");
    assert!(
        names.contains(&"artifacts"),
        "expected artifacts check, got {body}"
    );
}

/// `GET /health/live` is a cheap liveness probe: 200 + "alive" text.
#[tokio::test]
async fn get_health_live_returns_alive() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/health/live")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"alive");
}

/// `GET /health/ready` returns "ready" (200) when every component
/// health check reports healthy. The mock log manager always reports
/// healthy in tests, so this should be the expected state.
#[tokio::test]
async fn get_health_ready_returns_ready_when_healthy() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/health/ready")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"ready");
}

/// `GET /metrics` returns 200 with a Prometheus text-format response.
#[tokio::test]
async fn get_metrics_returns_prometheus_text() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/metrics")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        janitor_service::metrics::CONTENT_TYPE
    );
}

/// `GET /queue/stats` (public router) returns the four counters the
/// operator UI expects plus a `status` string.
#[tokio::test]
async fn get_public_queue_stats_returns_expected_fields() {
    let Some((app, _state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/queue/stats")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    for key in [
        "queue_length",
        "active_runs",
        "succeeded",
        "failed",
        "status",
    ] {
        assert!(
            body.get(key).is_some(),
            "expected `{key}` in /queue/stats response, got {body}"
        );
    }
}

/// A worker-authenticated route on the public router returns 401
/// when the client sends no `Authorization` header. Verifies the
/// `authenticate_worker` middleware refuses to fall through.
#[tokio::test]
async fn public_authed_route_without_auth_header_returns_401() {
    let Some((app, _state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/any-id")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// A worker-authenticated route returns 401 when the client sends
/// credentials that don't match any row in the `worker` table.
#[tokio::test]
async fn public_authed_route_with_bad_credentials_returns_401() {
    let Some((app, _state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    // "nosuch:wrong" base64-encoded.
    let auth = format!(
        "Basic {}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"nosuch:wrong")
    );
    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/any-id")
        .header("authorization", auth)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// `POST /active-runs/{id}/finish` on the public router returns 403
/// when the authenticated worker is different from the worker the
/// run is assigned to. Guards the cross-worker authorization branch.
#[tokio::test]
async fn public_finish_returns_403_when_worker_does_not_own_run() {
    let Some((app, state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    // Seed two worker accounts; alice owns the run, bob will try to
    // finish it.
    state
        .auth_service
        .create_worker("alice", "alice-pw", None)
        .await
        .expect("create alice");
    state
        .auth_service
        .create_worker("bob", "bob-pw", None)
        .await
        .expect("create bob");

    let active_run = ActiveRun {
        worker_name: "alice".to_string(),
        worker_link: None,
        queue_id: 1,
        log_id: janitor_types::RunId::new("run-owned-by-alice").unwrap(),
        start_time: Utc::now(),
        finish_time: None,
        estimated_duration: None,
        campaign: janitor_types::Campaign::new("test-campaign").unwrap(),
        change_set: None,
        command: "true".to_string(),
        codebase: janitor_types::CodebaseName::new("auth-test-cb").unwrap(),
        backchannel: Backchannel::None {},
        vcs_info: VcsInfo::default(),
        instigated_context: None,
        resume_from: None,
    };
    state.active_runs.store(active_run).await;

    // Bob attempts the finish -- the mismatch check runs before any
    // multipart parsing, so an empty body still reaches the 403 branch.
    let auth = format!(
        "Basic {}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"bob:bob-pw")
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/run-owned-by-alice/finish")
        .header("authorization", auth)
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Body::from("--x--\r\n"))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = get_body(response).await;
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|s| s.contains("Not authorized")),
        "expected `Not authorized` in error, got {body}"
    );

    let _ = state
        .active_runs
        .remove(&janitor_types::RunId::new("run-owned-by-alice").unwrap())
        .await;
}

/// `POST /active-runs/{id}/finish` on the public router returns 404 for
/// a run that is not active, with the `reason` that workers log.
#[tokio::test]
async fn public_finish_missing_returns_404_with_reason() {
    let Some((app, state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };
    state
        .auth_service
        .create_worker("alice", "alice-pw", None)
        .await
        .expect("create alice");

    let auth = format!(
        "Basic {}",
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"alice:alice-pw"
        )
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/no-such-run/finish")
        .header("authorization", auth)
        .header("content-type", "multipart/form-data; boundary=x")
        .body(Body::from("--x--\r\n"))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(get_body(response).await, json!({"reason": "Run not found"}));
}

/// End-to-end lifecycle test: seed a codebase and campaign, enqueue
/// via POST /candidates, assign via POST /active-runs, then finish
/// via POST /active-runs/{id}/finish. Verifies the four handlers
/// agree on state shapes across the whole worker interaction.
///
/// This is the parity guard for the `test_submit_candidate` flow in
/// Python's `test_runner.py`.
#[tokio::test]
async fn end_to_end_assignment_lifecycle() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "e2e-cb").await;
    state
        .auth_service
        .create_worker("e2e-worker", "e2e-pw", None)
        .await
        .expect("create worker");

    // Step 1: POST /candidates enqueues the candidate.
    let candidate_body = json!([{
        "codebase": "e2e-cb",
        "campaign": "test-campaign",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(candidate_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = get_body(response).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "candidate upload should succeed, body: {body}"
    );

    // Step 2: POST /active-runs (private route) pulls the queue item
    // and hands the worker an assignment envelope.
    let assign_body = json!({"worker": "e2e-worker"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(assign_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "assignment should succeed after candidate upload; got {:?}",
        response.status()
    );
    let assignment = get_body(response).await;
    // Every field Python's assign response contract promises must
    // be present, so worker code that reads any of them will work
    // against this runner.
    for key in [
        "id",
        "queue_id",
        "campaign",
        "codebase",
        "branch",
        "resume",
        "target_repository",
        "codemod",
        "env",
        "build",
    ] {
        assert!(
            assignment.get(key).is_some(),
            "assignment must include `{key}`, got {assignment}"
        );
    }
    assert_eq!(assignment["campaign"], "test-campaign");
    assert_eq!(assignment["codebase"], "e2e-cb");
    let branch = &assignment["branch"];
    assert!(
        branch.get("default-empty").is_some(),
        "assignment.branch must include `default-empty`, got {branch}"
    );
    let run_id = assignment["id"].as_str().expect("id must be a string");

    // Step 3: POST /active-runs/{id}/finish with a minimal multipart
    // body containing just the JSON metadata. The upload processor
    // accepts a bare `metadata` field with the worker result JSON.
    let boundary = "e2e-boundary";
    let worker_result = r#"{"code":"success","description":"e2e"}"#;
    let multipart_body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"metadata\"; filename=\"result.json\"\r\n\
         Content-Type: application/json\r\n\r\n\
         {worker_result}\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/active-runs/{run_id}/finish"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(multipart_body))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let body = get_body(response).await;
    assert!(
        status == StatusCode::CREATED || status == StatusCode::OK,
        "finish should succeed, got {status} with body {body}"
    );

    // The run row is now in the database; verify the code we sent
    // in the worker result landed in `run.result_code`.
    let (result_code, codebase, campaign): (String, String, String) =
        sqlx::query_as("SELECT result_code, codebase, campaign::text FROM run WHERE id = $1")
            .bind(run_id)
            .fetch_one(&pool)
            .await
            .expect("run row must exist after finish");
    assert_eq!(result_code, "success");
    assert_eq!(codebase, "e2e-cb");
    assert_eq!(campaign, "test-campaign");

    // ActiveRun should be gone from Redis after finish -- the run is
    // no longer in-flight, so /kill and /active-runs/{id} must 404.
    assert!(
        state
            .active_runs
            .get(&janitor_types::RunId::new(run_id).unwrap())
            .await
            .is_none(),
        "active run should be dropped from Redis after finish"
    );
}

/// Seed a candidate ready to be assigned, then walk the setup that
/// `end_to_end_assignment_lifecycle` uses, and return the parsed
/// assignment body. Used by the tests below that assert on the wire
/// shape of the assign response without caring about the finish half.
async fn assign_one(app: axum::Router, state: &Arc<AppState>, codebase: &str) -> Value {
    schedule_candidate(&app, state, codebase, "test-campaign").await;
    request_assignment(app).await
}

async fn schedule_candidate(
    app: &axum::Router,
    state: &Arc<AppState>,
    codebase: &str,
    campaign: &str,
) {
    let pool = state.database.pool().clone();
    insert_codebase(&pool, codebase).await;
    state
        .auth_service
        .create_worker("envelope-worker", "envelope-pw", None)
        .await
        .expect("create worker");

    let candidate_body = json!([{ "codebase": codebase, "campaign": campaign }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(candidate_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

async fn request_assignment(app: axum::Router) -> Value {
    let assign_body = json!({"worker": "envelope-worker"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(assign_body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get("location")
        .map(|l| l.to_str().unwrap().to_string());
    let body = get_body(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        location.as_deref(),
        Some(format!("/active-runs/{}", body["id"].as_str().unwrap()).as_str())
    );
    body
}

/// `POST /active-runs` response envelope contract: every documented
/// top-level field must be present with the right JSON type, and the
/// nested `branch` and `build` objects must have their subfields.
/// This is the parity guard for the highest-traffic route -- if a
/// field is renamed or dropped the worker breaks silently.
#[tokio::test]
async fn assign_response_envelope_has_all_documented_fields() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let assignment = assign_one(app, &state, "assign-envelope-cb").await;

    // Top-level fields.
    assert!(assignment["id"].is_string(), "id: {assignment}");
    assert!(assignment["queue_id"].is_number(), "queue_id: {assignment}");
    assert!(assignment["campaign"].is_string(), "campaign: {assignment}");
    assert!(assignment["codebase"].is_string(), "codebase: {assignment}");
    assert!(
        assignment["force-build"].is_boolean(),
        "force-build: {assignment}"
    );
    assert!(assignment["branch"].is_object(), "branch: {assignment}");
    assert!(
        assignment["resume"].is_object() || assignment["resume"].is_null(),
        "resume: {assignment}"
    );
    assert!(
        assignment["target_repository"].is_object(),
        "target_repository: {assignment}"
    );
    assert!(
        assignment["skip-setup-validation"].is_boolean(),
        "skip-setup-validation: {assignment}"
    );
    assert!(assignment["codemod"].is_object(), "codemod: {assignment}");
    assert!(assignment["env"].is_object(), "env: {assignment}");
    assert!(assignment["build"].is_object(), "build: {assignment}");
    // Python always sent dep_server_url, null when unset.
    assert_eq!(
        assignment["build"]["config"].get("dep_server_url"),
        Some(&serde_json::Value::Null),
        "build.config: {assignment}"
    );

    assert_eq!(
        assignment["description"],
        json!("test-campaign on assign-envelope-cb")
    );
    assert_eq!(assignment["command"], json!("true"));
    assert_eq!(assignment["skip-setup-validation"], json!(false));

    // Python never sent these.
    for key in ["queue_item", "vcs_info", "active_run", "build_config"] {
        assert!(
            assignment.get(key).is_none(),
            "unexpected `{key}` in assign envelope, got {assignment}"
        );
    }

    // Branch subfields the worker's `DebianBuildConfig` reads. Types
    // may be null (branch_url can be absent for default_empty
    // campaigns) but the keys must be present.
    let branch = &assignment["branch"];
    for key in [
        "cached_url",
        "vcs_type",
        "url",
        "subpath",
        "additional_colocated_branches",
        "default-empty",
    ] {
        assert!(
            branch.get(key).is_some(),
            "branch.{key} must be present, got {branch}"
        );
    }
    assert!(
        branch["default-empty"].is_boolean(),
        "branch.default-empty must be a bool"
    );

    let build: Build =
        serde_json::from_value(assignment["build"].clone()).expect("build must parse as Build");
    assert!(
        build.config.is_object(),
        "build.config must be an object, got {:?}",
        build.config
    );

    // Python sent the codemod an empty environment; the command
    // environment goes in the top-level `env`.
    let codemod: Codemod = serde_json::from_value(assignment["codemod"].clone())
        .expect("codemod must parse as Codemod");
    assert_eq!(
        codemod,
        Codemod {
            command: "true".to_string(),
            environment: HashMap::new(),
        }
    );
}

/// `skip-setup-validation` comes from the campaign.
#[tokio::test]
async fn assign_sends_campaign_skip_setup_validation() {
    let mut campaign = janitor::config::Campaign {
        name: Some("test-campaign".to_string()),
        command: Some("true".to_string()),
        skip_setup_validation: Some(true),
        ..Default::default()
    };
    campaign.set_generic_build(Default::default());
    let builder = test_utils::TestConfigBuilder::new().with_campaign_config(campaign);
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let assignment = assign_one(app, &state, "assign-skip-validation-cb").await;
    assert_eq!(assignment["skip-setup-validation"], json!(true));
}

/// The `debian` build config sent to the worker comes from the campaign's
/// `debian_build`, falling back to its base distribution for the build
/// command and chroot, and to the campaign name for the distribution.
/// Settings neither of them has are left out.
#[tokio::test]
async fn assign_sends_debian_build_config() {
    let config = janitor::config::read_string(
        r#"
distribution {
  name: "unstable"
  build_command: "sbuild -A"
  chroot: "unstable-amd64-sbuild"
}
campaign {
  name: "test-campaign"
  command: "true"
  debian_build {
    base_distribution: "unstable"
    build_distribution: "lintian-fixes"
    build_suffix: "jan+lint"
    build_command: "sbuild -A -v"
    chroot: "lintian-fixes-amd64-sbuild"
    extra_build_distribution: "unstable-extra"
  }
}
campaign {
  name: "test-campaign"
  command: "true"
  debian_build {
    base_distribution: "unstable"
  }
}
campaign {
  name: "test-campaign"
  command: "true"
  debian_build {
    base_distribution: "experimental"
  }
}
"#,
    )
    .expect("test config parses");
    let distribution = config.distribution[0].clone();
    let expected = [
        DebianBuildAssignment {
            lintian: Default::default(),
            last_build_version: None,
            base_apt_repository: None,
            base_apt_repository_signed_by: None,
            build_distribution: "lintian-fixes".to_string(),
            build_suffix: Some("jan+lint".to_string()),
            build_command: Some("sbuild -A -v".to_string()),
            chroot: Some("lintian-fixes-amd64-sbuild".to_string()),
            extra_repositories: vec![
                "deb [trusted=yes] https://apt.example.org unstable-extra main".to_string(),
            ],
            dep_server_url: None,
        },
        DebianBuildAssignment {
            lintian: Default::default(),
            last_build_version: None,
            base_apt_repository: None,
            base_apt_repository_signed_by: None,
            build_distribution: "test-campaign".to_string(),
            build_suffix: None,
            build_command: Some("sbuild -A".to_string()),
            chroot: Some("unstable-amd64-sbuild".to_string()),
            extra_repositories: vec![],
            dep_server_url: None,
        },
        DebianBuildAssignment {
            lintian: Default::default(),
            last_build_version: None,
            base_apt_repository: None,
            base_apt_repository_signed_by: None,
            build_distribution: "test-campaign".to_string(),
            build_suffix: None,
            build_command: None,
            chroot: None,
            extra_repositories: vec![],
            dep_server_url: None,
        },
    ];

    for (campaign, expected) in config.campaign.into_iter().zip(expected) {
        let builder = test_utils::TestConfigBuilder::new()
            .with_campaign_config(campaign)
            .with_distribution(distribution.clone())
            .with_public_apt_archive_location("https://apt.example.org/");
        let Some((app, state)) =
            test_utils::create_test_app_with_state_with_config_if_available(builder)
                .await
                .expect("test app setup should either succeed or return None cleanly")
        else {
            eprintln!("skipping: no test resources");
            return;
        };

        let assignment: AssignmentResponse =
            serde_json::from_value(assign_one(app, &state, "assign-debian-build-cb").await)
                .expect("assignment parses");
        assert_eq!(assignment.build.target, "debian");
        let BuildAssignmentConfig::Debian(debian) = assignment.build.config else {
            panic!("expected a Debian build config");
        };
        assert_eq!(*debian, expected);
    }
}

/// Like Python, `branch.url` is the URL of the main branch as opened,
/// without a trailing slash.
#[tokio::test]
async fn assign_sends_opened_branch_url() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("main");
    breezyshim::controldir::create_standalone_workingtree(
        &path,
        &breezyshim::controldir::FORMAT_REGISTRY
            .make_controldir("bzr")
            .unwrap(),
    )
    .unwrap();
    let url = url::Url::from_directory_path(&path).unwrap();
    assert!(url.as_str().ends_with('/'));

    let pool = state.database.pool().clone();
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES ($1, $2, $2, 'bzr')",
    )
    .bind("assign-branch-url-cb")
    .bind(url.as_str())
    .execute(&pool)
    .await
    .expect("codebase insert");

    let assignment = assign_one(app, &state, "assign-branch-url-cb").await;
    assert_eq!(
        assignment["branch"]["url"],
        json!(url.as_str().trim_end_matches('/'))
    );
}

/// Like Python, `additional_colocated_branches` comes from the branches
/// that exist next to the opened main branch.
#[tokio::test]
async fn assign_picks_existing_colocated_branches() {
    use breezyshim::branch::Branch;
    use breezyshim::workingtree::WorkingTree;

    let mut campaign = janitor::config::Campaign {
        name: Some("test-campaign".to_string()),
        command: Some("true".to_string()),
        ..Default::default()
    };
    campaign.set_debian_build(janitor::config::DebianBuild {
        base_distribution: Some("unstable".to_string()),
        ..Default::default()
    });
    let builder = test_utils::TestConfigBuilder::new().with_campaign_config(campaign);
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let td = tempfile::tempdir().unwrap();
    let wt = breezyshim::controldir::create_standalone_workingtree(td.path(), "git").unwrap();
    let revid = wt
        .build_commit()
        .message("initial")
        .committer("Test <test@example.com>")
        .allow_pointless(true)
        .commit()
        .unwrap();
    let controldir = wt.branch().controldir();
    for name in ["upstream", "pristine-tar", "unrelated"] {
        controldir
            .create_branch(Some(name))
            .unwrap()
            .generate_revision_history(&revid)
            .unwrap();
    }

    let pool = state.database.pool().clone();
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES ($1, $2, $2, 'git')",
    )
    .bind("assign-colocated-cb")
    .bind(wt.branch().get_user_url().as_str())
    .execute(&pool)
    .await
    .expect("codebase insert");

    let assignment = assign_one(app, &state, "assign-colocated-cb").await;
    assert_eq!(
        assignment["branch"]["additional_colocated_branches"],
        json!(["pristine-tar", "upstream"])
    );
}

/// If the forge finds no resume branch and the VCS manager's
/// `<campaign>/main` lookup also returns `Ok(None)`, we still kept the
/// colocated branches picked off the opened main branch -- otherwise
/// the worker is told to guess, and silver-platter 0.8.6 then errors
/// out on any missing colocated branch.
#[tokio::test]
async fn assign_keeps_colocated_branches_when_vcs_manager_has_no_resume() {
    use breezyshim::branch::Branch;
    use breezyshim::workingtree::WorkingTree;
    use std::collections::HashMap;

    let mut campaign = janitor::config::Campaign {
        name: Some("test-campaign".to_string()),
        command: Some("true".to_string()),
        ..Default::default()
    };
    campaign.set_debian_build(janitor::config::DebianBuild {
        base_distribution: Some("unstable".to_string()),
        ..Default::default()
    });

    // Point the runner's VCS manager at an empty directory so the
    // fallback `<campaign>/main` lookup hits `Ok(None)` (no branch).
    let empty_vcs_root = tempfile::tempdir().unwrap();
    let mut managers: HashMap<janitor_types::VcsType, Box<dyn janitor::vcs::VcsManager>> =
        HashMap::new();
    managers.insert(
        janitor_types::VcsType::Git,
        Box::new(janitor::vcs::LocalGitVcsManager::new(
            empty_vcs_root.path().to_path_buf(),
        )),
    );
    let vcs_manager = std::sync::Arc::new(janitor_runner::vcs::RunnerVcsManager::new(managers));

    let builder = test_utils::TestConfigBuilder::new()
        .with_campaign_config(campaign)
        .with_vcs_manager(vcs_manager);
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    // Real on-disk codebase with two colocated branches, so the main
    // branch opens and `additional_colocated_branches` gets populated.
    let td = tempfile::tempdir().unwrap();
    let wt = breezyshim::controldir::create_standalone_workingtree(td.path(), "git").unwrap();
    let revid = wt
        .build_commit()
        .message("initial")
        .committer("Test <test@example.com>")
        .allow_pointless(true)
        .commit()
        .unwrap();
    let controldir = wt.branch().controldir();
    for name in ["upstream", "pristine-tar"] {
        controldir
            .create_branch(Some(name))
            .unwrap()
            .generate_revision_history(&revid)
            .unwrap();
    }

    let pool = state.database.pool().clone();
    sqlx::query(
        "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES ($1, $2, $2, 'git')",
    )
    .bind("assign-colocated-no-resume-cb")
    .bind(wt.branch().get_user_url().as_str())
    .execute(&pool)
    .await
    .expect("codebase insert");

    let assignment = assign_one(app, &state, "assign-colocated-no-resume-cb").await;
    assert_eq!(
        assignment["branch"]["additional_colocated_branches"],
        json!(["pristine-tar", "upstream"])
    );
}

#[tokio::test]
async fn assign_sends_no_colocated_branches_for_unopenable_branch() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    // example.invalid can not be opened.
    let assignment = assign_one(app, &state, "assign-colocated-unreachable-cb").await;
    assert_eq!(
        assignment["branch"]["additional_colocated_branches"],
        Value::Null
    );
}

/// A Debian campaign's `build.config` must match Python's
/// `DebianBuilder.config()` and deserialise into the worker's
/// `DebianBuildConfig`; `build.environment` is the builder's build env.
#[tokio::test]
async fn assign_debian_build_config_matches_python() {
    let distribution = janitor::config::Distribution {
        name: Some("unstable".to_string()),
        archive_mirror_uri: Some("http://deb.debian.org/debian".to_string()),
        component: vec!["main".to_string()],
        chroot: Some("unstable-amd64-sbuild".to_string()),
        lintian_profile: Some("debian".to_string()),
        lintian_suppress_tag: vec!["bad-distribution-in-changes-file".to_string()],
        build_command: Some("sbuild -A -s -v".to_string()),
        vendor: Some("debian".to_string()),
        ..Default::default()
    };
    let builder = test_utils::TestConfigBuilder::new().with_debian_campaign(
        "debian-campaign",
        "true",
        distribution,
    );
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    // Use text for the version in the core schema, which lacks the debversion extension.
    sqlx::query(
        "CREATE TABLE debian_build (
            run_id text NOT NULL REFERENCES run (id),
            version text NOT NULL,
            distribution text NOT NULL,
            source text NOT NULL,
            binary_packages text[],
            lintian_result json
        )",
    )
    .execute(&pool)
    .await
    .expect("create debian_build");
    schedule_candidate(&app, &state, "assign-debian-cb", "debian-campaign").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-debian', 'debian-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (id, campaign, codebase, command, result_code, start_time, finish_time,
                          logfilenames, change_set)
         VALUES ('run-debian-1', 'debian-campaign', 'assign-debian-cb', 'true', 'success',
                 NOW() - INTERVAL '1 minute', NOW(), '{}', 'cs-debian')",
    )
    .execute(&pool)
    .await
    .expect("insert run");
    sqlx::query(
        "INSERT INTO debian_build (run_id, version, distribution, source)
         VALUES ('run-debian-1', '1.0-1', 'debian-campaign', 'assign-debian-cb')",
    )
    .execute(&pool)
    .await
    .expect("insert debian_build");

    let assignment = request_assignment(app).await;

    assert_eq!(assignment["build"]["target"], json!("debian"));
    assert_eq!(
        assignment["build"]["config"],
        json!({
            "lintian": {
                "profile": "debian",
                "suppress-tags": ["bad-distribution-in-changes-file"],
            },
            "build-extra-repositories": [],
            "build-distribution": "debian-campaign",
            "build-command": "sbuild -A -s -v",
            "last-build-version": "1.0-1",
            "chroot": "unstable-amd64-sbuild",
            "base-apt-repository": "http://deb.debian.org/debian unstable main",
            "base-apt-repository-signed-by": null,
            "dep_server_url": null,
        })
    );
    let config: janitor_types::api::worker::DebianBuildConfig =
        serde_json::from_value(assignment["build"]["config"].clone())
            .expect("build.config must deserialise into DebianBuildConfig");
    assert_eq!(config.lintian.profile.as_deref(), Some("debian"));
    assert_eq!(config.last_build_version, Some("1.0-1".parse().unwrap()));

    let build_env = json!({
        "DISTRIBUTION": "unstable",
        "DEB_VENDOR": "debian",
        "CHROOT": "unstable-amd64-sbuild",
        "APT_REPOSITORY": "http://deb.debian.org/debian unstable main",
    });
    assert_eq!(assignment["build"]["environment"], build_env);

    let mut env = build_env.as_object().unwrap().clone();
    for (k, v) in janitor_runner::committer_env(Some("Test Runner <test@example.com>")) {
        env.insert(k, json!(v));
    }
    assert_eq!(assignment["env"], Value::Object(env));
}

/// `GET /active-runs/+peek` returns 201 + the peek envelope when a
/// queue item is available, and 503 with `{reason: "queue empty"}`
/// when it isn't. The peek shape is
/// `{queue_item, vcs_info, build_config, estimated_duration}` --
/// smaller than a full assign response because peek doesn't reserve
/// or wire up a worker.
#[tokio::test]
async fn peek_returns_queue_item_shape_when_available() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "peek-cb").await;
    // Enqueue via POST /candidates so the queue row + campaign
    // config are wired the same way an assign would see them.
    let body = json!([{ "codebase": "peek-cb", "campaign": "test-campaign" }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );

    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/+peek")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = get_body(response).await;
    for key in ["queue_item", "vcs_info", "build_config"] {
        assert!(
            body.get(key).is_some(),
            "peek envelope missing `{key}`, got {body}"
        );
    }
    // estimated_duration is optional (null when the queue row hasn't
    // been through a run yet), but the key must be present.
    assert!(
        body.get("estimated_duration").is_some(),
        "peek envelope missing `estimated_duration`, got {body}"
    );
    let queue_item = &body["queue_item"];
    assert_eq!(queue_item["codebase"], "peek-cb");
    assert_eq!(queue_item["campaign"], "test-campaign");
}

#[tokio::test]
async fn peek_returns_503_when_queue_empty() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/+peek")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = get_body(response).await;
    assert_eq!(body["reason"], "queue empty");
}

/// Helper: seed an ActiveRun so a `POST /finish` gets past the
/// run-lookup gate and into the multipart-parsing branch we want to
/// exercise. Returns the run_id.
async fn seed_active_run_for_finish(state: &Arc<AppState>, log_id: &str) {
    seed_active_run_on_branch(state, log_id, None).await;
}

/// Store an active run like `seed_active_run_for_finish`, on `branch_url`.
async fn seed_active_run_on_branch(state: &Arc<AppState>, log_id: &str, branch_url: Option<&str>) {
    let run = ActiveRun {
        worker_name: "finish-worker".to_string(),
        worker_link: None,
        queue_id: 1,
        log_id: janitor_types::RunId::new(log_id).unwrap(),
        start_time: Utc::now(),
        finish_time: None,
        estimated_duration: None,
        campaign: janitor_types::Campaign::new("test-campaign").unwrap(),
        change_set: None,
        command: "true".to_string(),
        codebase: janitor_types::CodebaseName::new("finish-neg-cb").unwrap(),
        backchannel: Backchannel::None {},
        vcs_info: VcsInfo {
            branch_url: branch_url.map(str::to_string),
            ..VcsInfo::default()
        },
        instigated_context: None,
        resume_from: None,
    };
    state.active_runs.store(run).await;
}

/// `POST /finish` with a multipart body that has no `metadata` /
/// `worker_result` part must be rejected as 400. This is the
/// upload-processor `Missing worker_result field` validation branch.
#[tokio::test]
async fn finish_multipart_without_metadata_returns_400() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "finish-neg-cb").await;
    seed_active_run_for_finish(&state, "run-no-metadata").await;

    // Multipart with a single unrelated `file` part -- no `metadata`
    // or `worker_result` field.
    let boundary = "no-metadata-boundary";
    let body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"file\"; filename=\"stray.log\"\r\n\
         Content-Type: text/plain\r\n\r\n\
         hello\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/run-no-metadata/finish")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = get_body(response).await;
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|s| s.contains("worker_result") || s.contains("Missing")),
        "expected `worker_result`/`Missing` in error, got {body}"
    );

    let _ = state
        .active_runs
        .remove(&janitor_types::RunId::new("run-no-metadata").unwrap())
        .await;
}

/// Finish a seeded run on `branch_url` with `worker_result`, and
/// return the app state and the finish response body.
async fn finish_seeded_run(
    run_id: &str,
    branch_url: Option<&str>,
    worker_result: &str,
) -> Option<(Arc<AppState>, Value)> {
    let (app, state) = setup_with_campaign().await?;
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "finish-neg-cb").await;
    state
        .auth_service
        .create_worker("finish-worker", "pw", None)
        .await
        .expect("create worker");
    seed_active_run_on_branch(&state, run_id, branch_url).await;

    let boundary = "target-boundary";
    let body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"metadata\"; filename=\"result.json\"\r\n\
         Content-Type: application/json\r\n\r\n\
         {worker_result}\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/active-runs/{run_id}/finish"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = get_body(response).await;
    Some((state, body))
}

/// Finish a run with `worker_result` and return the finish response's `target`.
async fn finish_result_target(run_id: &str, worker_result: &str) -> Option<Value> {
    let (_, body) = finish_seeded_run(run_id, None, worker_result).await?;
    Some(body["result"]["target"].clone())
}

/// `POST /active-runs/{id}/finish` stores the branch URL the worker
/// reports, and NULL when the worker reports none, also for a run on a
/// branch.
#[tokio::test]
async fn finish_stores_branch_url() {
    let reported =
        r#"{"code":"success","description":"ok","branch_url":"https://example.invalid/reported"}"#;
    let without = r#"{"code":"worker-failure","description":"failed"}"#;
    for (run_id, run_branch_url, worker_result, expected) in [
        (
            "run-reports-url",
            Some("https://example.invalid/cb"),
            reported,
            Some("https://example.invalid/reported".to_string()),
        ),
        (
            "run-on-branch-reports-none",
            Some("https://example.invalid/cb"),
            without,
            None,
        ),
        ("run-without-url", None, without, None),
    ] {
        let Some((state, _)) = finish_seeded_run(run_id, run_branch_url, worker_result).await
        else {
            eprintln!("skipping: no test resources");
            return;
        };
        let branch_url: Option<String> =
            sqlx::query_scalar("SELECT branch_url FROM run WHERE id = $1")
                .bind(run_id)
                .fetch_one(state.database.pool())
                .await
                .expect("run row must exist after finish");
        assert_eq!(branch_url, expected, "{run_id}");
    }
}

/// `POST /active-runs` records a queued codebase without a branch URL
/// as a `not-in-vcs` run without a branch URL, and assigns nothing.
#[tokio::test]
async fn assign_records_codebase_without_branch_url_as_not_in_vcs() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    sqlx::query("INSERT INTO codebase (name) VALUES ('no-vcs-cb')")
        .execute(&pool)
        .await
        .expect("codebase insert");
    state
        .auth_service
        .create_worker("no-vcs-worker", "pw", None)
        .await
        .expect("create worker");

    let candidate_body = json!([{ "codebase": "no-vcs-cb", "campaign": "test-campaign" }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(candidate_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(json!({"worker": "no-vcs-worker"}).to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let branch_urls: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT branch_url FROM run WHERE codebase = 'no-vcs-cb' AND result_code = 'not-in-vcs'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(branch_urls, vec![None]);
}

/// The archive reads the target from the published result to regenerate its repository.
#[tokio::test]
async fn finish_result_carries_build_target() {
    let worker_result = r#"{"code":"success","description":"ok","target":{"name":"debian","details":{"build_version":"1.0-1"}}}"#;
    let Some(target) = finish_result_target("run-with-target", worker_result).await else {
        eprintln!("skipping: no test resources");
        return;
    };
    assert_eq!(target["name"], "debian");
    assert_eq!(target["details"]["build_version"], "1.0-1");
}

#[tokio::test]
async fn finish_result_without_build_target_sends_null_target() {
    let worker_result = r#"{"code":"success","description":"ok"}"#;
    let Some(target) = finish_result_target("run-without-target", worker_result).await else {
        eprintln!("skipping: no test resources");
        return;
    };
    assert_eq!(target, Value::Null);
}

/// `POST /finish` with malformed multipart (unterminated body) yields
/// a 400 with the multipart-parse error, not a 500 or a hang.
#[tokio::test]
async fn finish_malformed_multipart_returns_400() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "finish-neg-cb").await;
    seed_active_run_for_finish(&state, "run-malformed").await;

    // Boundary declared but body doesn't contain it -- axum's
    // multipart reader raises the parse error we translate to 400.
    let boundary = "malformed-boundary";
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/run-malformed/finish")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from("this is not a valid multipart body"))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = state
        .active_runs
        .remove(&janitor_types::RunId::new("run-malformed").unwrap())
        .await;
}

/// `POST /finish` with a multipart part that has no `name=` in the
/// Content-Disposition header returns 400. Guards the upload
/// processor's `Field missing name` branch.
#[tokio::test]
async fn finish_multipart_field_without_name_returns_400() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "finish-neg-cb").await;
    seed_active_run_for_finish(&state, "run-no-field-name").await;

    // Content-Disposition without a `name=` attribute -- axum returns
    // None from field.name(), and upload_processor rejects it.
    let boundary = "no-name-boundary";
    let body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data\r\n\r\n\
         orphan payload\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs/run-no-field-name/finish")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let _ = state
        .active_runs
        .remove(&janitor_types::RunId::new("run-no-field-name").unwrap())
        .await;
}

/// Assignment scoring by priority: given three candidates with the
/// same success_chance but different `queue.priority`, the assign
/// call picks the LOWEST priority number first (`ORDER BY priority
/// ASC`). Guards the SQL scoring in `next_queue_item_with_scoring`.
#[tokio::test]
async fn assign_picks_lowest_priority_first() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "prio-a").await;
    insert_codebase(&pool, "prio-b").await;
    insert_codebase(&pool, "prio-c").await;
    state
        .auth_service
        .create_worker("prio-worker", "pw", None)
        .await
        .expect("create worker");

    // Insert queue rows directly with explicit priorities. b has the
    // lowest priority so it should be picked first.
    for (cb, prio) in [("prio-a", 100i64), ("prio-b", 1), ("prio-c", 50)] {
        sqlx::query(
            "INSERT INTO queue (codebase, campaign, command, priority)
             VALUES ($1, 'test-campaign', 'true', $2)",
        )
        .bind(cb)
        .bind(prio)
        .execute(&pool)
        .await
        .expect("insert queue row");
    }

    let assign_body = json!({"worker": "prio-worker"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(assign_body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let assignment = get_body(response).await;
    assert_eq!(
        assignment["codebase"], "prio-b",
        "lowest-priority row (`prio-b`) should be picked first, got {assignment}"
    );
}

/// Assignment scoring by success_chance: three candidates with the
/// same priority but different `candidate.success_chance`. Score is
/// `success_chance * 100 + (100 - priority)`, so higher
/// success_chance wins. Guards the scoring join.
#[tokio::test]
async fn assign_prefers_higher_success_chance_within_same_priority() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    for cb in ["score-a", "score-b", "score-c"] {
        insert_codebase(&pool, cb).await;
    }
    state
        .auth_service
        .create_worker("score-worker", "pw", None)
        .await
        .expect("create worker");

    // Candidates carry the success_chance the scoring SQL joins on.
    // score-b has the highest -> should win despite identical priority.
    for (cb, chance) in [("score-a", 0.1f64), ("score-b", 0.9), ("score-c", 0.5)] {
        sqlx::query(
            "INSERT INTO candidate (codebase, campaign, command, success_chance)
             VALUES ($1, 'test-campaign', 'true', $2)",
        )
        .bind(cb)
        .bind(chance)
        .execute(&pool)
        .await
        .expect("insert candidate");
        sqlx::query(
            "INSERT INTO queue (codebase, campaign, command, priority)
             VALUES ($1, 'test-campaign', 'true', 50)",
        )
        .bind(cb)
        .execute(&pool)
        .await
        .expect("insert queue row");
    }

    let assign_body = json!({"worker": "score-worker"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(assign_body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let assignment = get_body(response).await;
    assert_eq!(
        assignment["codebase"], "score-b",
        "highest-success_chance row (`score-b`) should be picked first, got {assignment}"
    );
}

/// Redis HSETNX-backed claim on `assign_queue_item` is atomic: if
/// two callers race to claim the same queue_id, exactly one gets
/// Ok and the other gets an `already assigned` error. Exercises
/// the DB layer directly rather than the HTTP path, both because
/// production wiring includes Redis (test_utils' default does not,
/// to avoid contaminating the process-shared `assigned-queue-items`
/// hash across parallel tests) and because the invariant we care
/// about is at the storage boundary.
#[tokio::test]
async fn concurrent_assign_queue_item_never_double_claims() {
    // Redis is auto-provisioned by `ensure_redis` -- the same code
    // path `create_test_app_with_state_if_available` uses.
    test_utils::ensure_redis().await;
    let redis_url = match std::env::var("TEST_REDIS_URL") {
        Ok(url) => url,
        Err(_) => {
            eprintln!("skipping: TEST_REDIS_URL unset and no container");
            return;
        }
    };
    let Ok(redis_client) = redis::Client::open(redis_url.as_str()) else {
        eprintln!("skipping: cannot open redis at {redis_url}");
        return;
    };

    // Use a queue_id that is very unlikely to collide with anything
    // else parallel tests write to the shared `assigned-queue-items`
    // hash (production would namespace differently or reset between
    // deploys; tests share the hash so we pick a big prime).
    let queue_id: i64 = 99991;

    // Clean any leftover from a previous run so the first claim
    // actually observes an empty slot.
    if let Ok(mut conn) = redis_client.get_multiplexed_async_connection().await {
        use redis::AsyncCommands;
        let _: redis::RedisResult<i64> = conn
            .hdel("assigned-queue-items", queue_id.to_string())
            .await;
    } else {
        eprintln!("skipping: cannot reach redis to preclean");
        return;
    }

    // Build two DBs that share the underlying Redis so their HSETNX
    // targets collide (production wires one DB per process; the two
    // DBs here simulate two racing tasks in the same process).
    let pg_url =
        std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "postgresql:///postgres".to_string());
    let Ok(pool) = sqlx::PgPool::connect(&pg_url).await else {
        eprintln!("skipping: no postgres");
        return;
    };
    let db1 = janitor_runner::database::RunnerDatabase::new_with_redis(
        pool.clone(),
        redis_client.clone(),
    );
    let db2 = janitor_runner::database::RunnerDatabase::new_with_redis(pool, redis_client);

    let log1 = janitor_types::RunId::new("log1").unwrap();
    let log2 = janitor_types::RunId::new("log2").unwrap();
    let (r1, r2) = tokio::join!(
        db1.assign_queue_item(queue_id, "race-w1", &log1),
        db2.assign_queue_item(queue_id, "race-w2", &log2),
    );

    let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    let errs = [&r1, &r2].iter().filter(|r| r.is_err()).count();
    assert_eq!(
        oks, 1,
        "exactly one claim should succeed; r1={r1:?} r2={r2:?}"
    );
    assert_eq!(
        errs, 1,
        "exactly one claim should fail; r1={r1:?} r2={r2:?}"
    );
    let losing_err = if r1.is_err() { &r1 } else { &r2 };
    let msg = losing_err.as_ref().err().unwrap().to_string();
    assert!(
        msg.contains("already assigned"),
        "loser error should mention `already assigned`, got: {msg}"
    );
}

/// `POST /runs/{id}` publishes a `publish-status` message on Redis so
/// the publish service can react. Subscribe first, then POST, then
/// pull one message and assert its payload. Uses tokio::spawn for the
/// subscriber so it's listening before the publish fires.
#[tokio::test]
async fn post_update_run_publishes_publish_status_event() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "pubsub-cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs-pubsub', 'test-campaign')")
        .execute(&pool)
        .await
        .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (
             id, command, campaign, codebase, result_code, revision,
             start_time, finish_time, logfilenames, change_set
         )
         VALUES ('run-pubsub-1', '', 'test-campaign', 'pubsub-cb',
                 'success', 'rev-pubsub',
                 NOW() - INTERVAL '1 minute', NOW(), '{}', 'cs-pubsub')",
    )
    .execute(&pool)
    .await
    .expect("insert run");

    let Some(redis_client) = state.database.redis().cloned() else {
        eprintln!("skipping: no redis client on state");
        return;
    };

    // Subscribe on a dedicated connection BEFORE we publish. The
    // subscriber must be ready to see the message, so we drive it in
    // a spawned task and hand back a oneshot for the received payload.
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<String>>();
    let sub_client = redis_client.clone();
    tokio::spawn(async move {
        use futures::StreamExt;
        let Ok(mut pubsub_conn) = sub_client.get_async_pubsub().await else {
            let _ = tx.send(None);
            return;
        };
        if pubsub_conn.subscribe("publish-status").await.is_err() {
            let _ = tx.send(None);
            return;
        }
        let mut stream = pubsub_conn.on_message();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
            .await
            .ok()
            .flatten()
            .and_then(|msg| msg.get_payload::<String>().ok());
        let _ = tx.send(payload);
    });

    // Give the subscriber a moment to register with the redis server
    // before we fire the publish. Without this the SUBSCRIBE ack may
    // land after PUBLISH and the message is dropped.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let body = json!({"publish_status": "rejected"});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/runs/run-pubsub-1")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let payload = rx
        .await
        .expect("subscriber task should send a result")
        .expect("expected a publish-status message within 3s");
    let parsed: Value = serde_json::from_str(&payload).expect("payload is JSON");
    assert_eq!(parsed["run_id"], "run-pubsub-1");
    assert_eq!(parsed["publish_status"], "rejected");
    assert_eq!(parsed["codebase"], "pubsub-cb");
    assert_eq!(parsed["campaign"], "test-campaign");
}

/// `GET /active-runs/{id}` on an unknown id returns 404 with
/// `{reason}`. The success path is covered indirectly by the assign
/// tests, which retrieve the newly-stored run via this endpoint.
#[tokio::test]
async fn get_active_run_returns_404_for_unknown_id() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/does-not-exist")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(body["reason"]
        .as_str()
        .map(|s| s.contains("does-not-exist"))
        .unwrap_or(false));
}

/// `GET /active-runs/{id}/current-stage` on an unknown id returns 404
/// with `{reason}`. Rust-only endpoint (no Python parity) -- worth
/// nailing the shape now so future callers can rely on it.
#[tokio::test]
async fn current_stage_returns_404_for_unknown_id() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/does-not-exist/current-stage")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(body["reason"]
        .as_str()
        .map(|s| s.contains("does-not-exist"))
        .unwrap_or(false));
}

/// When the active run exists but its backchannel is `None`, the
/// current-stage endpoint returns 200 with `{current_stage: null}`.
/// `Backchannel::None` succeeds with `Ok(None)` -- it doesn't
/// generate an error field. Contrast with the retriable/timeout paths
/// that only Polling backchannels can hit.
#[tokio::test]
async fn current_stage_returns_null_for_none_backchannel() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "finish-neg-cb").await;
    seed_active_run_for_finish(&state, "run-current-stage").await;

    let req = Request::builder()
        .method(Method::GET)
        .uri("/active-runs/run-current-stage/current-stage")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert!(body["current_stage"].is_null());
    assert!(
        body.get("error").is_none(),
        "None backchannel is a soft success, not an error"
    );
}

/// `GET /admin/workers` leaves out `last_seen` for a worker that was
/// never seen.
#[tokio::test]
async fn admin_workers_never_seen_has_no_last_seen() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    state
        .auth_service
        .create_worker("never-seen", "pw", None)
        .await
        .expect("create worker");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/admin/workers")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(
        body["workers"],
        json!([{"name": "never-seen", "status": "failed", "link": null, "run_count": 0}])
    );
}

/// `GET /workers` returns the summary envelope even when the workers
/// table is empty: `{workers:[], total_workers:0, active_workers:0,
/// idle_workers:0, summary:{...}, timestamp}`.
#[tokio::test]
async fn get_workers_returns_summary_envelope_when_empty() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/workers")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert!(body["workers"].is_array());
    assert_eq!(body["total_workers"], 0);
    assert_eq!(body["active_workers"], 0);
    assert_eq!(body["idle_workers"], 0);
    assert_eq!(body["summary"]["total"], 0);
    assert_eq!(body["summary"]["active"], 0);
    assert_eq!(body["summary"]["idle"], 0);
    assert!(
        body["timestamp"].as_str().is_some(),
        "expected timestamp string"
    );
}

/// `GET /workers` returns `run_count` for each worker, counting rows
/// in the `run` table attributed to it. Workers that have never
/// executed a run must still appear with `run_count` set to zero.
#[tokio::test]
async fn get_workers_reports_run_count_per_worker() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "worker-count-cb").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-worker-count")
        .bind("test-campaign")
        .execute(&pool)
        .await
        .expect("insert change_set");
    for name in ["busy-worker", "quiet-worker"] {
        sqlx::query(
            "INSERT INTO worker (name, password) \
             VALUES ($1, crypt('pw', gen_salt('bf')))",
        )
        .bind(name)
        .execute(&pool)
        .await
        .expect("insert worker");
    }
    for id in ["run-a", "run-b"] {
        sqlx::query(
            "INSERT INTO run (
                 id, command, campaign, codebase, worker, result_code,
                 start_time, finish_time, logfilenames, change_set
             )
             VALUES ($1, '', 'test-campaign', 'worker-count-cb', 'busy-worker', 'success',
                     NOW() - INTERVAL '1 minute', NOW(), '{}', 'cs-worker-count')",
        )
        .bind(id)
        .execute(&pool)
        .await
        .expect("insert run");
    }

    let req = Request::builder()
        .method(Method::GET)
        .uri("/workers")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let workers = body["workers"].as_array().expect("workers array");
    let mut counts: Vec<(String, i64)> = workers
        .iter()
        .map(|w| {
            (
                w["name"].as_str().unwrap().to_string(),
                w["run_count"].as_i64().unwrap(),
            )
        })
        .collect();
    counts.sort();
    assert_eq!(
        counts,
        vec![
            ("busy-worker".to_string(), 2),
            ("quiet-worker".to_string(), 0),
        ]
    );
}

/// `POST /resume/check` for a nonexistent (campaign, revision) returns
/// `{resume_available: false, message: ...}`.
#[tokio::test]
async fn resume_check_returns_not_available_for_unknown_revision() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let body = json!({
        "campaign": "nonexistent-campaign",
        "resume_revision": "rev-does-not-exist",
        "codebase": "any",
    });
    let req = Request::builder()
        .method(Method::POST)
        .uri("/resume/check")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["resume_available"], false);
    assert!(body["message"].as_str().is_some());
}

/// `GET /resume/validate` on a fresh empty DB reports `consistent`.
#[tokio::test]
async fn resume_validate_returns_consistent_on_empty_db() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/resume/validate")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["status"], "consistent");
}

/// `GET /resume/chain/{run_id}` on an unknown run should return a
/// well-formed JSON object with `run_id` echoed back and either an
/// empty chain or an error field. This is a Rust-only endpoint so
/// there's no Python behavior to match -- pin the shape.
#[tokio::test]
async fn resume_chain_returns_shape_for_unknown_run() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/resume/chain/unknown-run")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert!(body.is_object());
    // Either the run_id echoes back with an (empty) chain, or the
    // handler reports an error field. Both are valid outputs.
    let has_run_id = body["run_id"].as_str() == Some("unknown-run");
    let has_error = body["error"].is_string();
    assert!(has_run_id || has_error, "unexpected body shape: {body}");
}

/// `POST /admin/runs/cleanup?result_code=X&dry_run=1` on an empty DB
/// returns a JSON envelope describing zero matches. Exercises the
/// dry-run query parameter parsing and the empty-result envelope
/// shape.
#[tokio::test]
async fn admin_cleanup_runs_dry_run_returns_empty_matches() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/runs/cleanup?result_code=lintian&dry_run=1")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    // Handler should succeed (2xx). Exact shape is up to the impl,
    // but the response must be JSON.
    assert!(
        response.status().is_success(),
        "expected 2xx, got {}",
        response.status()
    );
    let body = get_body(response).await;
    assert!(body.is_object(), "expected JSON object, got {body}");
}

/// `POST /admin/runs/cleanup` without the required `result_code`
/// query param must be rejected as 4xx (axum's Query extractor
/// rejects when the required field is missing).
#[tokio::test]
async fn admin_cleanup_runs_missing_result_code_is_bad_request() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::POST)
        .uri("/admin/runs/cleanup")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert!(
        response.status().is_client_error(),
        "expected 4xx, got {}",
        response.status()
    );
}

/// The caller sends `exclude_hosts` containing the only candidate's
/// host; the queue filter must skip the candidate and the response
/// must be 503 (queue empty).
#[tokio::test]
async fn post_active_runs_honours_client_exclude_hosts() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "excl-host-cb").await;
    state
        .auth_service
        .create_worker("excl-worker", "excl-pw", None)
        .await
        .expect("create worker");

    let candidate_body = json!([{
        "codebase": "excl-host-cb",
        "campaign": "test-campaign",
    }]);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/candidates")
        .header("content-type", "application/json")
        .body(Body::from(candidate_body.to_string()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK,
    );

    let assign_body = json!({
        "worker": "excl-worker",
        "exclude_hosts": ["example.invalid"],
    });
    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(assign_body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "queue should look empty when the only candidate's host is excluded"
    );
}

/// Seed an active run for `worker` and finish it with a worker result
/// and a single artifact, returning the status and response body.
async fn finish_with_artifact(
    app: axum::Router,
    state: &Arc<AppState>,
    run_id: &str,
    codebase: &str,
    worker: &str,
) -> (StatusCode, Value) {
    let pool = state.database.pool().clone();
    insert_codebase(&pool, codebase).await;
    state
        .auth_service
        .create_worker(worker, "pw", None)
        .await
        .expect("create worker");
    state
        .active_runs
        .store(ActiveRun {
            worker_name: worker.to_string(),
            worker_link: None,
            queue_id: 1,
            log_id: janitor_types::RunId::new(run_id).unwrap(),
            start_time: Utc::now(),
            finish_time: None,
            estimated_duration: None,
            campaign: janitor_types::Campaign::new("test-campaign").unwrap(),
            change_set: None,
            command: "true".to_string(),
            codebase: janitor_types::CodebaseName::new(codebase).unwrap(),
            backchannel: Backchannel::None {},
            vcs_info: VcsInfo::default(),
            instigated_context: None,
            resume_from: None,
        })
        .await;

    let boundary = "artifact-boundary";
    let multipart_body = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"metadata\"; filename=\"result.json\"\r\n\
         Content-Type: application/json\r\n\r\n\
         {{\"code\":\"success\",\"description\":\"done\"}}\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"file\"; filename=\"foo.deb\"\r\n\
         Content-Type: application/octet-stream\r\n\r\n\
         deb contents\r\n\
         --{boundary}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/active-runs/{run_id}/finish"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(multipart_body))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    (status, get_body(response).await)
}

/// An artifact manager whose root directory has been replaced by a regular
/// file, so storing artifacts in it fails. The returned directory must be
/// kept alive for as long as the manager is used.
fn broken_artifact_manager() -> (tempfile::TempDir, Arc<janitor::artifacts::ArtifactManager>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("artifacts");
    let manager = janitor::artifacts::ArtifactManager::local(&root).unwrap();
    std::fs::remove_dir(&root).unwrap();
    std::fs::write(&root, b"").unwrap();
    (dir, Arc::new(manager))
}

/// Like Python, a run whose artifacts can't be stored is recorded as
/// `artifact-upload-failed` and reports no artifacts.
#[tokio::test]
async fn finish_marks_artifact_upload_failed() {
    let (_broken_dir, broken) = broken_artifact_manager();
    let builder = test_utils::TestConfigBuilder::new()
        .with_campaign("test-campaign", "true")
        .with_artifact_manager(broken);
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let (status, body) = finish_with_artifact(
        app,
        &state,
        "run-upload-fails",
        "upload-fails-cb",
        "uf-worker",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["artifacts"], Value::Null);
    assert_eq!(body["result"]["code"], "artifact-upload-failed");

    let result_code: String = sqlx::query_scalar("SELECT result_code FROM run WHERE id = $1")
        .bind("run-upload-fails")
        .fetch_one(state.database.pool())
        .await
        .expect("run row must exist after finish");
    assert_eq!(result_code, "artifact-upload-failed");
}

/// When the main artifact manager fails, artifacts go to the backup
/// artifact manager and the run keeps its result code.
#[tokio::test]
async fn finish_stores_artifacts_in_backup() {
    let backup_dir = tempfile::tempdir().unwrap();
    let backup = Arc::new(janitor::artifacts::ArtifactManager::local(backup_dir.path()).unwrap());
    let (_broken_dir, broken) = broken_artifact_manager();
    let builder = test_utils::TestConfigBuilder::new()
        .with_campaign("test-campaign", "true")
        .with_artifact_manager(broken)
        .with_backup_artifact_manager(backup.clone());
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let (status, body) =
        finish_with_artifact(app, &state, "run-backup", "backup-cb", "backup-worker").await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    assert_eq!(body["artifacts"], json!(["foo.deb"]));
    assert_eq!(body["result"]["code"], "success");

    let contents: Vec<u8> = backup
        .get_artifact(&janitor_types::RunId::new("run-backup").unwrap(), "foo.deb")
        .await
        .expect("artifact in backup")
        .map_ok(|chunk| chunk.to_vec())
        .try_concat()
        .await
        .unwrap();
    assert_eq!(contents, b"deb contents");
}

/// `GET /openapi.json` on the private app describes the private routes.
#[tokio::test]
async fn private_openapi_json_is_served() {
    let Some((app, _state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/openapi.json")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["info"]["title"], json!("janitor-runner"));
    assert!(body["paths"]["/schedule"]["post"].is_object(), "{body}");
    assert_eq!(body["paths"].get("/watchdog/health"), None);
}

/// `GET /openapi.json` on the public app needs no worker credentials and
/// marks the worker routes as authenticated.
#[tokio::test]
async fn public_openapi_json_is_served_without_auth() {
    let Some((app, _state)) = test_utils::create_public_test_app_with_state_if_available()
        .await
        .expect("public app setup should either succeed or return None cleanly")
    else {
        eprintln!("skipping: no test resources");
        return;
    };
    let req = Request::builder()
        .method(Method::GET)
        .uri("/openapi.json")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(
        body["paths"]["/active-runs"]["post"]["security"],
        json!([{"worker_auth": []}])
    );
    assert_eq!(body["paths"]["/health"]["get"].get("security"), None);
    assert_eq!(body["paths"].get("/schedule"), None);
}

/// `GET /candidates/{codebase}/{campaign}` returns the matching row
/// or 404 if there's no candidate.
#[tokio::test]
async fn get_candidate_returns_row_or_404() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cand-cb").await;
    sqlx::query(
        "INSERT INTO candidate (codebase, campaign, command, context, value, success_chance)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind("cand-cb")
    .bind("test-campaign")
    .bind("true")
    .bind("some context")
    .bind(42)
    .bind(0.5_f64)
    .execute(&pool)
    .await
    .expect("insert candidate");

    // Hit: returns the candidate.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates/cand-cb/test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["codebase"], "cand-cb");
    assert_eq!(body["campaign"], "test-campaign");
    assert_eq!(body["command"], "true");
    assert_eq!(body["context"], "some context");
    assert_eq!(body["value"], 42);
    assert_eq!(body["success_chance"], 0.5);

    // Miss: 404.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates/cand-cb/other-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = get_body(response).await;
    assert!(
        body["reason"]
            .as_str()
            .is_some_and(|s| s.contains("cand-cb/other-campaign")),
        "expected codebase+campaign in reason, got {body}"
    );
}

/// `GET /codebases/{name}` returns the row plus (optionally) the
/// per-branch publish policy resolved via the candidate on
/// `?campaign=`.
#[tokio::test]
async fn get_codebase_detail_returns_row_and_policy() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "cb-detail").await;
    sqlx::query(
        "INSERT INTO named_publish_policy (name, per_branch_policy) \
         VALUES ('policy-a', ARRAY[\
             ROW('main', 'propose', 7)::branch_publish_policy, \
             ROW('upstream', 'push', NULL)::branch_publish_policy\
         ])",
    )
    .execute(&pool)
    .await
    .expect("insert policy");
    sqlx::query(
        "INSERT INTO candidate (codebase, campaign, command, publish_policy) \
         VALUES ($1, $2, 'true', 'policy-a')",
    )
    .bind("cb-detail")
    .bind("test-campaign")
    .execute(&pool)
    .await
    .expect("insert candidate");

    // Without campaign: no policy.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases/cb-detail")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["name"], "cb-detail");
    assert_eq!(body.get("publish_policy"), None);

    // With campaign: policy resolved.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases/cb-detail?campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body["name"], "cb-detail");
    let policy = body["publish_policy"].as_array().expect("publish_policy");
    assert_eq!(policy.len(), 2);
    let roles: Vec<&str> = policy.iter().map(|p| p["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["main", "upstream"]);
    assert_eq!(policy[0]["mode"], "propose");
    assert_eq!(policy[0]["frequency_days"], 7);
    assert_eq!(policy[1]["mode"], "push");
    assert!(policy[1]["frequency_days"].is_null());

    // Campaign with no matching candidate: no policy.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases/cb-detail?campaign=other-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let body = get_body(response).await;
    assert_eq!(body.get("publish_policy"), None);

    // Unknown codebase: 404.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/codebases/no-such-cb")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// `GET /runs/{id}/followups` returns the candidate pairs scheduled
/// off the run, in codebase/campaign order. An empty list is returned
/// for runs with no followups.
#[tokio::test]
async fn get_run_followups_returns_candidate_pairs() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    for cb in ["alpha", "beta", "gamma"] {
        insert_codebase(&pool, cb).await;
    }
    sqlx::query(
        "INSERT INTO change_set (id, campaign) VALUES \
         ('cs-followup', 'test-campaign')",
    )
    .execute(&pool)
    .await
    .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (id, command, campaign, codebase, result_code, \
                          start_time, finish_time, logfilenames, change_set) \
         VALUES ('run-origin', '', 'test-campaign', 'alpha', 'success', \
                 NOW() - INTERVAL '1 minute', NOW(), '{}', 'cs-followup')",
    )
    .execute(&pool)
    .await
    .expect("insert run");

    // Two candidates for alpha and beta are follow-ups of run-origin;
    // gamma is its own candidate but not a follow-up.
    let followup_ids: Vec<i32> = Vec::from_iter(
        futures::future::join_all(
            [("beta", "test-campaign"), ("alpha", "other-campaign")]
                .iter()
                .map(|(cb, campaign)| {
                    let pool = pool.clone();
                    async move {
                        let row: (i32,) = sqlx::query_as(
                            "INSERT INTO candidate (codebase, campaign, command) \
                         VALUES ($1, $2, 'true') RETURNING id",
                        )
                        .bind(cb)
                        .bind(campaign)
                        .fetch_one(&pool)
                        .await
                        .expect("insert candidate");
                        row.0
                    }
                }),
        )
        .await,
    );
    sqlx::query(
        "INSERT INTO candidate (codebase, campaign, command) \
         VALUES ('gamma', 'test-campaign', 'true')",
    )
    .execute(&pool)
    .await
    .expect("insert unrelated candidate");
    for cid in &followup_ids {
        sqlx::query("INSERT INTO followup (origin, candidate) VALUES ($1, $2)")
            .bind("run-origin")
            .bind(cid)
            .execute(&pool)
            .await
            .expect("insert followup");
    }

    // Run with followups.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-origin/followups")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let pairs: Vec<(String, String)> = body["followups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["codebase"].as_str().unwrap().to_string(),
                f["campaign"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("alpha".to_string(), "other-campaign".to_string()),
            ("beta".to_string(), "test-campaign".to_string()),
        ]
    );

    // Run without followups: empty list, not 404.
    sqlx::query(
        "INSERT INTO run (id, command, campaign, codebase, result_code, \
                          start_time, finish_time, logfilenames, change_set) \
         VALUES ('run-lonely', '', 'test-campaign', 'alpha', 'success', \
                 NOW() - INTERVAL '1 minute', NOW(), '{}', 'cs-followup')",
    )
    .execute(&pool)
    .await
    .expect("insert run");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-lonely/followups")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert!(body["followups"].as_array().unwrap().is_empty());
}

/// `GET /runs/{id}/reviews` returns the review rows for a run ordered
/// by `reviewed_at` ascending. An empty list is returned when the run
/// has no reviews recorded.
#[tokio::test]
async fn get_run_reviews_returns_rows_in_order() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    insert_codebase(&pool, "alpha").await;
    sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2)")
        .bind("cs-review")
        .bind("test-campaign")
        .execute(&pool)
        .await
        .expect("insert change_set");
    sqlx::query(
        "INSERT INTO run (id, command, campaign, codebase, result_code, \
                          start_time, finish_time, logfilenames, change_set) \
         VALUES ('run-review', '', 'test-campaign', 'alpha', 'success', \
                 NOW() - INTERVAL '2 minute', NOW() - INTERVAL '1 minute', '{}', 'cs-review')",
    )
    .execute(&pool)
    .await
    .expect("insert run");
    sqlx::query(
        "INSERT INTO run (id, command, campaign, codebase, result_code, \
                          start_time, finish_time, logfilenames, change_set) \
         VALUES ('run-empty', '', 'test-campaign', 'alpha', 'success', \
                 NOW() - INTERVAL '2 minute', NOW() - INTERVAL '1 minute', '{}', 'cs-review')",
    )
    .execute(&pool)
    .await
    .expect("insert empty run");

    sqlx::query(
        "INSERT INTO review (run_id, verdict, comment, reviewer, reviewed_at) VALUES \
         ('run-review', 'approved', 'lgtm', 'alice', '2024-01-15 10:00:00'), \
         ('run-review', 'rejected', NULL, 'bob', '2024-01-15 11:00:00')",
    )
    .execute(&pool)
    .await
    .expect("insert reviews");

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-review/reviews")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(
        body,
        json!({
            "reviews": [
                {
                    "run_id": "run-review",
                    "verdict": "approved",
                    "comment": "lgtm",
                    "reviewer": "alice",
                    "reviewed_at": "2024-01-15T10:00:00Z",
                },
                {
                    "run_id": "run-review",
                    "verdict": "rejected",
                    "comment": null,
                    "reviewer": "bob",
                    "reviewed_at": "2024-01-15T11:00:00Z",
                },
            ],
        }),
    );

    let req = Request::builder()
        .method(Method::GET)
        .uri("/runs/run-empty/reviews")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body, json!({"reviews": []}));
}

/// `GET /candidates` accepts repeatable `codebase` and `campaign`
/// filters and intersects them.
#[tokio::test]
async fn get_candidates_filters_by_codebase_and_campaign() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let pool = state.database.pool().clone();
    for cb in ["alpha", "beta", "gamma"] {
        insert_codebase(&pool, cb).await;
    }
    for (cb, campaign) in [
        ("alpha", "test-campaign"),
        ("alpha", "other-campaign"),
        ("beta", "test-campaign"),
        ("gamma", "test-campaign"),
    ] {
        sqlx::query(
            "INSERT INTO candidate (codebase, campaign, command)
             VALUES ($1, $2, 'true')",
        )
        .bind(cb)
        .bind(campaign)
        .execute(&pool)
        .await
        .expect("insert candidate");
    }

    // No filter: all four.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    assert_eq!(body.as_array().unwrap().len(), 4);

    // Codebase filter alone.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates?codebase=alpha")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let body = get_body(response).await;
    let mut pairs: Vec<(String, String)> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["codebase"].as_str().unwrap().to_string(),
                c["campaign"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("alpha".to_string(), "other-campaign".to_string()),
            ("alpha".to_string(), "test-campaign".to_string()),
        ]
    );

    // Campaign + multiple codebase filters.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/candidates?codebase=alpha&codebase=beta&campaign=test-campaign")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    let body = get_body(response).await;
    let mut pairs: Vec<(String, String)> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["codebase"].as_str().unwrap().to_string(),
                c["campaign"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("alpha".to_string(), "test-campaign".to_string()),
            ("beta".to_string(), "test-campaign".to_string()),
        ]
    );
}

/// The configured committer ends up in the worker environment.
#[tokio::test]
async fn assign_env_includes_committer() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };

    let assignment = assign_one(app, &state, "committer-cb").await;
    let env = &assignment["env"];
    assert_eq!(env["COMMITTER"], "Test Runner <test@example.com>");
    assert_eq!(env["BRZ_EMAIL"], "Test Runner <test@example.com>");
    assert_eq!(env["DEBFULLNAME"], "Test Runner");
    assert_eq!(env["DEBEMAIL"], "test@example.com");
}

/// Like Python, no committer variables are set when `committer` is
/// not configured.
#[tokio::test]
async fn assign_env_without_committer() {
    let builder = test_utils::TestConfigBuilder::new()
        .with_campaign("test-campaign", "true")
        .without_committer();
    let Some((app, state)) =
        test_utils::create_test_app_with_state_with_config_if_available(builder)
            .await
            .expect("test app setup")
    else {
        eprintln!("skipping: no test resources");
        return;
    };

    let assignment = assign_one(app, &state, "no-committer-cb").await;
    let env = assignment["env"]
        .as_object()
        .expect("env must be an object");
    for key in [
        "COMMITTER",
        "BRZ_EMAIL",
        "DEBFULLNAME",
        "DEBEMAIL",
        "EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
    ] {
        assert!(!env.contains_key(key), "unexpected {key} in env: {env:?}");
    }
}

/// `GET /status` reports each run's keepalive like Python's
/// `status_json`.
#[tokio::test]
async fn get_status_includes_keepalives() {
    let Some((app, state)) = setup().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let run = ActiveRun {
        worker_name: "status-worker".to_string(),
        worker_link: None,
        queue_id: 1,
        log_id: janitor_types::RunId::new("status-run").unwrap(),
        start_time: Utc::now(),
        finish_time: None,
        estimated_duration: None,
        campaign: janitor_types::Campaign::new("test-campaign").unwrap(),
        change_set: None,
        command: "true".to_string(),
        backchannel: Backchannel::default(),
        vcs_info: Default::default(),
        codebase: janitor_types::CodebaseName::new("status-cb").unwrap(),
        instigated_context: None,
        resume_from: None,
    };
    state.active_runs.store(run).await;
    let last_keepalive = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.678Z")
        .unwrap()
        .with_timezone(&Utc);
    state
        .active_runs
        .record_keepalive(
            &janitor_types::RunId::new("status-run").unwrap(),
            last_keepalive,
        )
        .await
        .unwrap();

    let req = Request::builder()
        .method(Method::GET)
        .uri("/status")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = get_body(response).await;
    let processing = body["processing"].as_array().unwrap();
    assert_eq!(processing.len(), 1);
    assert_eq!(processing[0]["id"], "status-run");
    assert_eq!(processing[0]["last-keepalive"], "2026-01-02T03:04:05");
    assert_eq!(processing[0]["mia"], true);
    let age = processing[0]["keepalive_age"].as_f64().unwrap();
    let expected = (Utc::now() - last_keepalive).as_seconds_f64();
    assert!((expected - age).abs() < 60.0, "{} vs {}", age, expected);
}

/// A queue item for an unknown campaign is aborted the way Python's
/// `next_item` does: as a run by the requesting worker, with no
/// transient flag.
#[tokio::test]
async fn assign_aborts_unknown_campaign_as_requesting_worker() {
    let Some((app, state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let pool = state.database.pool().clone();
    insert_codebase(&pool, "unknown-campaign-cb").await;
    state
        .auth_service
        .create_worker("abort-worker", "abort-pw", None)
        .await
        .expect("create worker");
    sqlx::query("INSERT INTO queue (codebase, campaign, command) VALUES ($1, $2, 'true')")
        .bind("unknown-campaign-cb")
        .bind("no-such-campaign")
        .execute(&pool)
        .await
        .expect("insert queue row");

    let req = Request::builder()
        .method(Method::POST)
        .uri("/active-runs")
        .header("content-type", "application/json")
        .body(Body::from(json!({"worker": "abort-worker"}).to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    type RunRow = (String, Option<String>, Option<String>, Option<bool>);
    let rows: Vec<RunRow> = sqlx::query_as(
        "SELECT result_code, description, worker, failure_transient FROM run
         WHERE codebase = 'unknown-campaign-cb'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "unknown-campaign".to_string(),
            Some("Campaign no-such-campaign unknown".to_string()),
            Some("abort-worker".to_string()),
            None
        )]
    );
    assert!(state.active_runs.list().await.is_empty());
}

/// Wait for the next message on `channel` that satisfies `pred`.
async fn next_message(
    messages: &mut (impl futures::Stream<Item = redis::Msg> + Unpin),
    channel: &str,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    use futures::StreamExt;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let msg = messages.next().await.expect("pubsub stream ended");
            if msg.get_channel_name() != channel {
                continue;
            }
            let payload: String = msg.get_payload().unwrap();
            let js: Value = serde_json::from_str(&payload).unwrap();
            if pred(&js) {
                return js;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no matching message on {}", channel))
}

fn processing_ids(status: &Value) -> Vec<String> {
    status["processing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// Assigning a run publishes the queue status, and aborting it from
/// the watchdog publishes the result and the queue status again, as
/// Python's `register_run` and `finish_run` do.
#[tokio::test]
async fn assign_and_watchdog_abort_publish_events() {
    let Some((_app, base_state)) = setup_with_campaign().await else {
        eprintln!("skipping: no test resources");
        return;
    };
    let state = test_utils::with_database_redis(&base_state).unwrap();
    let app = janitor_runner::web::app(state.clone());
    let pool = state.database.pool().clone();
    // The assigned-queue-items hash is shared with other tests.
    let first_queue_id = 1_000_000 + (rand_u32() % 1_000_000_000) as i64;
    sqlx::query("SELECT setval('queue_id_seq', $1)")
        .bind(first_queue_id)
        .execute(&pool)
        .await
        .unwrap();

    let redis_url = std::env::var("TEST_REDIS_URL").unwrap();
    let mut pubsub = redis::Client::open(redis_url)
        .unwrap()
        .get_async_pubsub()
        .await
        .unwrap();
    pubsub.subscribe(&["queue", "result"]).await.unwrap();
    let mut messages = pubsub.on_message();

    let assignment = assign_one(app, &state, "publish-cb").await;
    let run_id = assignment["id"].as_str().unwrap().to_string();
    let rid = janitor_types::RunId::new(run_id.as_str()).unwrap();
    let status = next_message(&mut messages, "queue", |js| {
        processing_ids(js).contains(&run_id)
    })
    .await;
    assert!(status["avoid_hosts"].is_array());
    assert!(status["rate_limit_hosts"].is_object());

    state
        .active_runs
        .record_keepalive(&rid, Utc::now() - chrono::Duration::minutes(61))
        .await
        .unwrap();
    janitor_runner::watchdog::Watchdog::new(state.clone())
        .check_active_runs()
        .await
        .unwrap();

    let result = next_message(&mut messages, "result", |js| {
        js["log_id"] == run_id.as_str()
    })
    .await;
    assert_eq!(result["code"], "worker-timeout");
    assert_eq!(result["transient"], true);
    next_message(&mut messages, "queue", |js| {
        !processing_ids(js).contains(&run_id)
    })
    .await;
    assert!(state.active_runs.get(&rid).await.is_none());
}

fn rand_u32() -> u32 {
    uuid::Uuid::new_v4().as_u128() as u32
}
