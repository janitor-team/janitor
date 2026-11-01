use axum::{body::Body, http::Request, routing::post, Json, Router};
use janitor_types::api::worker::{Assignment, Branch, Build, Codemod, TargetRepository};
use janitor_types::{Campaign, CodebaseName, RunId, VcsType};
use janitor_worker::{client, process_single_item, AppState};
use std::collections::HashMap;
use tower::ServiceExt;

#[tokio::test]
async fn test_kill_stops_the_codemod() {
    // `/kill` signals the worker's whole process group. This is the only test
    // in this binary, so a group of its own holds nothing else.
    nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let assignment = Assignment {
        id: RunId::new("test-run").unwrap(),
        queue_id: 1,
        campaign: Campaign::new("mycampaign").unwrap(),
        codebase: CodebaseName::new("mycodebase").unwrap(),
        force_build: false,
        branch: Branch {
            cached_url: None,
            vcs_type: VcsType::Git,
            url: None,
            subpath: Default::default(),
            additional_colocated_branches: None,
            default_empty: true,
        },
        resume: None,
        target_repository: TargetRepository {
            url: "https://example.com/".parse().unwrap(),
        },
        skip_setup_validation: false,
        codemod: Codemod {
            command: format!("sh -c 'touch {} && exec sleep 60'", started.display()),
            environment: HashMap::new(),
        },
        env: HashMap::new(),
        build: Build {
            config: serde_json::Value::Null,
            environment: HashMap::new(),
            target: "generic".to_string(),
        },
    };
    let (uploaded_tx, mut uploaded) = tokio::sync::mpsc::unbounded_channel();
    let runner = Router::new()
        .route(
            "/active-runs",
            post(move || async move { (axum::http::StatusCode::CREATED, Json(assignment)) }),
        )
        .route(
            "/active-runs/{run_id}/finish",
            post(move |body: axum::body::Bytes| async move {
                uploaded_tx
                    .send(String::from_utf8_lossy(&body).into_owned())
                    .unwrap();
                Json(janitor_types::api::runner::FinishResponse {
                    id: RunId::new("test-run").unwrap(),
                    filenames: vec![],
                    logs: vec![],
                    artifacts: Some(vec![]),
                    result: serde_json::Value::Null,
                })
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let runner_url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, runner).await.unwrap() });
    let client = client::Client::new(
        runner_url.parse().unwrap(),
        client::Credentials::None,
        "test",
    )
    .unwrap();

    let state = std::sync::Arc::new(std::sync::RwLock::new(AppState::default()));
    let output_directory = tempfile::tempdir().unwrap();
    // Fail rather than hang if the codemod never starts or never stops.
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(
            process_single_item(
                &client,
                None,
                "node",
                None,
                None,
                None,
                false,
                Some(output_directory.path()),
                state.clone(),
            ),
            async {
                while !started.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let kill = Request::post("/kill").body(Body::empty()).unwrap();
                let response = janitor_worker::web::app(state.clone())
                    .oneshot(kill)
                    .await
                    .unwrap();
                assert_eq!(response.status(), 202);
            }
        )
    })
    .await
    .expect("the codemod did not start or stop within 30 seconds");
    assert!(result.is_ok());
    assert!(state.read().unwrap().assignment.is_none());
    let uploaded = uploaded.recv().await.unwrap();
    assert!(uploaded.contains(r#""code":"killed""#), "{uploaded}");
    assert!(uploaded.contains(r#""stage":"codemod""#), "{uploaded}");
}
