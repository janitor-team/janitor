//! Integration tests that need a real bzr branch on disk.
//!
//! These are the end-to-end checks for the admin diff /
//! revision-info / set-remote endpoints. They build a bzr branch
//! with a couple of commits via breezyshim and then drive the
//! admin app via HTTP.

mod common;

use axum::body::Body;
use axum::http::Request;
use breezyshim::branch::Branch;
use breezyshim::tree::{MutableTree, WorkingTree};
use common::*;
use janitor::test_with_database;
use janitor_bzr_store::{
    repository::{RepositoryInfo, RevisionInfo},
    web::create_applications,
};
use janitor_types::api::bzr_store::RemoteConfiguredResponse;
use tempfile::TempDir;

/// Build a bzr branch with two commits at `branch_path` and return
/// their revision ids.
fn build_two_commit_branch(branch_path: &std::path::Path) -> (String, String) {
    std::fs::create_dir_all(branch_path).unwrap();
    let env = breezyshim::testing::TestEnv::new();
    let wt = breezyshim::controldir::create_standalone_workingtree(branch_path, "2a").unwrap();
    std::fs::write(branch_path.join("README"), "r1\n").unwrap();
    wt.add(&[std::path::Path::new("README")]).unwrap();
    let rev1 = wt.build_commit().message("first").commit().unwrap();
    std::fs::write(branch_path.join("README"), "r2\n").unwrap();
    let rev2 = wt.build_commit().message("second").commit().unwrap();
    std::mem::drop(env);
    (rev1.as_str().to_string(), rev2.as_str().to_string())
}

test_with_database! {
    schema = Core;
    async fn test_admin_diff_two_revisions(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        let branch_path = tmp.path().join("foo");
        let (rev1, rev2) = build_two_commit_branch(&branch_path);

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        let resp = send(&admin, get(&format!("/foo/diff?old={}&new={}", rev1, rev2))).await;
        assert_eq!(resp.status(), 200);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            ct.starts_with("text/x-diff"),
            "expected text/x-diff content-type, got {}",
            ct
        );
        let text = body_text(resp).await;
        // A real bzr diff should mention README on one side.
        assert!(
            text.contains("README"),
            "diff body missing README: {}",
            text
        );
    }
}

test_with_database! {
    schema = Core;
    async fn test_admin_revision_info_two_revisions(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        let branch_path = tmp.path().join("foo");
        let (rev1, rev2) = build_two_commit_branch(&branch_path);

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        let resp = send(
            &admin,
            get(&format!("/foo/revision-info?old={}&new={}", rev1, rev2)),
        )
        .await;
        assert_eq!(resp.status(), 200);
        let revs: Vec<RevisionInfo> = body_json(resp).await;
        // The ancestry walk between rev1 and rev2 includes exactly
        // one revision (rev2 itself; rev1 is the stop node).
        assert_eq!(revs.len(), 1, "expected one revision between r1 and r2, got {:?}", revs);
        assert_eq!(revs[0].revision_id, rev2);
        assert_eq!(revs[0].message, "second");
    }
}

test_with_database! {
    schema = Core;
    async fn test_admin_unknown_revision_404(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        let (rev1, _rev2) = build_two_commit_branch(&tmp.path().join("foo"));

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        for path in [
            format!("/foo/diff?old=missing&new={rev1}"),
            format!("/foo/diff?old={rev1}&new=missing"),
            format!("/foo/revision-info?old=missing&new={rev1}"),
            format!("/foo/revision-info?old={rev1}&new=missing"),
        ] {
            let resp = send(&admin, get(&path)).await;
            let status = resp.status();
            let body: serde_json::Value = body_json(resp).await;
            assert_eq!(
                (status.as_u16(), body),
                (
                    404,
                    serde_json::json!({
                        "error": "Revision not found",
                        "details": "Revision not found: missing",
                    })
                ),
                "{path}"
            );
        }
    }
}

test_with_database! {
    schema = Core;
    async fn test_admin_set_remote_persists_parent_location(test_db: TestDatabase) {
        // `handle_set_bzr_remote` writes `parent_location` on the
        // branch at <codebase>/<remote>. Verify the value sticks by
        // reading it back afterwards.
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        // The handler operates on <codebase>/<remote> as a branch,
        // not the shared repo. Make `main` a real branch directly.
        let branch_path = tmp.path().join("foo").join("main");
        build_two_commit_branch(&branch_path);

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        let req = Request::post("/foo/remotes/main")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from("url=bzr%2Bssh%3A%2F%2Fupstream.invalid%2Ffoo"))
            .unwrap();
        let resp = send(&admin, req).await;
        assert_eq!(resp.status(), 200);
        let body: RemoteConfiguredResponse = body_json(resp).await;
        assert_eq!(body.status, "configured");
        assert_eq!(body.remote_url, "bzr+ssh://upstream.invalid/foo");

        // TestEnv keeps the user's locations.conf out of the config stack.
        let env = breezyshim::testing::TestEnv::new();
        let branch = breezyshim::branch::open_as_generic(
            &url::Url::from_directory_path(&branch_path).unwrap(),
        )
        .unwrap();
        assert_eq!(
            branch.get_parent(),
            Some("bzr+ssh://upstream.invalid/foo".to_string())
        );
        std::mem::drop(env);

        let resp = send(&admin, get("/foo/remotes")).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = body_json(resp).await;
        assert_eq!(
            body,
            serde_json::json!({
                "repository": "foo",
                "remotes": [{"name": "main", "url": "bzr+ssh://upstream.invalid/foo"}],
            })
        );
    }
}

test_with_database! {
    schema = Core;
    async fn test_admin_diff_missing_params_rejected(test_db: TestDatabase) {
        // old= and new= are required query params. axum's Query
        // extractor rejects the request before our handler sees it.
        let tmp = TempDir::new().unwrap();
        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        let resp = send(&admin, get("/foo/diff")).await;
        // Deserialize failure -> 400 (axum default).
        assert!(resp.status().is_client_error(), "status={}", resp.status());
    }
}

test_with_database! {
    schema = Core;
    async fn test_admin_repo_info_for_real_branch(test_db: TestDatabase) {
        // When the repo exists on disk, repository_info reports
        // exists=true and its last_revision.
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        let branch_path = tmp.path().join("foo");
        let (_, rev2) = build_two_commit_branch(&branch_path);

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (admin, _public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();

        let resp = send(&admin, get("/foo/info")).await;
        assert_eq!(resp.status(), 200);
        let body: RepositoryInfo = body_json(resp).await;
        assert_eq!(body.path.codebase, "foo");
        assert!(body.exists);
        assert_eq!(body.branch_count, 1);
        assert_eq!(body.last_revision.as_deref(), Some(rev2.as_str()));
    }
}

test_with_database! {
    schema = Core;
    async fn test_public_smart_protocol_open_branch(test_db: TestDatabase) {
        seed_codebase(test_db.pool(), "foo").await;

        let tmp = TempDir::new().unwrap();
        let (_rev1, rev2) = build_two_commit_branch(&tmp.path().join("foo"));

        let cfg = build_config(tmp.path(), test_db_url(&test_db));
        let (_admin, public) = create_applications(cfg, janitor_config_with_campaign())
            .await
            .unwrap();
        let (addr, handle) = spawn(public).await;

        // The client blocks, so run it off the runtime that serves its requests.
        let url: url::Url = format!("bzr+http://{}/bzr/foo", addr).parse().unwrap();
        let last_revision = tokio::task::spawn_blocking(move || {
            let branch = breezyshim::branch::open_as_generic(&url).unwrap();
            branch.last_revision().as_str().to_string()
        })
        .await
        .unwrap();
        assert_eq!(last_revision, rev2);

        handle.abort();
    }
}
