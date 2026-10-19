use async_trait::async_trait;
use breezyshim::branch::Branch;
use breezyshim::error::Error as BrzError;
use breezyshim::repository::{GenericRepository, Repository};
use breezyshim::RevisionId;
use janitor_types::{CodebaseName, VcsType};
use serde::{Deserialize, Serialize};
use silver_platter::vcs::BranchOpenError;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use url::Url;

/// Error types for VCS configuration and setup
#[derive(Debug)]
pub enum VcsConfigError {
    /// URL parsing failed
    InvalidUrl(url::ParseError),
    /// File URL could not be converted to file path
    InvalidFilePath,
    /// Plain path could not be made absolute
    InvalidPath(std::io::Error),
}

impl std::fmt::Display for VcsConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VcsConfigError::InvalidUrl(e) => write!(f, "Invalid VCS URL: {}", e),
            VcsConfigError::InvalidFilePath => {
                write!(f, "VCS file URL cannot be converted to file path")
            }
            VcsConfigError::InvalidPath(e) => write!(f, "Invalid VCS path: {}", e),
        }
    }
}

impl std::error::Error for VcsConfigError {}

/// Error retrieving a diff or revision information from a VCS store.
#[derive(Debug)]
pub enum VcsRequestError {
    /// The store answered with a non-success status.
    Status {
        url: Url,
        status: reqwest::StatusCode,
    },
    /// The request failed, or its response could not be read or decoded.
    Request(reqwest_middleware::Error),
    /// The revision id does not map to a full hex git sha.
    InvalidRevision(RevisionId),
    /// Breezy could not look up the revision id in a local repository.
    Breezy(BrzError),
}

impl VcsRequestError {
    /// HTTP status returned by the store, if it answered at all.
    pub fn status(&self) -> Option<reqwest::StatusCode> {
        match self {
            VcsRequestError::Status { status, .. } => Some(*status),
            VcsRequestError::Request(e) => e.status(),
            VcsRequestError::InvalidRevision(_) | VcsRequestError::Breezy(_) => None,
        }
    }
}

impl std::fmt::Display for VcsRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VcsRequestError::Status { url, status } => {
                write!(f, "{} returned {}", sanitise_for_log(url), status)
            }
            VcsRequestError::Request(e) => write!(f, "VCS store request failed: {}", e),
            VcsRequestError::InvalidRevision(revid) => {
                write!(f, "Invalid git revision id: {}", revid)
            }
            VcsRequestError::Breezy(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for VcsRequestError {}

impl From<reqwest_middleware::Error> for VcsRequestError {
    fn from(err: reqwest_middleware::Error) -> Self {
        VcsRequestError::Request(err)
    }
}

impl From<reqwest::Error> for VcsRequestError {
    fn from(err: reqwest::Error) -> Self {
        VcsRequestError::Request(reqwest_middleware::Error::Reqwest(err))
    }
}

/// GET `url` from a VCS store, failing on a non-success status.
async fn fetch_from_store(url: Url) -> Result<reqwest::Response, VcsRequestError> {
    let resp = crate::http::client().get(url.clone()).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(VcsRequestError::Status { url, status });
    }
    Ok(resp)
}

impl From<url::ParseError> for VcsConfigError {
    fn from(err: url::ParseError) -> Self {
        VcsConfigError::InvalidUrl(err)
    }
}

pub fn is_authenticated_url(url: &Url) -> bool {
    ["git+ssh", "bzr+ssh"].contains(&url.scheme())
}

/// Return a copy of `url` with any embedded basic-auth userinfo stripped,
/// suitable for logging. Worker credentials are embedded in cache URLs so
/// HTTP git push can authenticate, but they must never reach a log line.
pub fn sanitise_for_log(url: &Url) -> Url {
    let mut out = url.clone();
    let _ = out.set_password(None);
    let _ = out.set_username("");
    out
}

pub fn get_branch_vcs_type(branch: &dyn Branch) -> Result<VcsType, BrzError> {
    let repository = branch.repository();
    match repository.vcs_type() {
        breezyshim::foreign::VcsType::Git => Ok(VcsType::Git),
        breezyshim::foreign::VcsType::Bazaar => Ok(VcsType::Bzr),
        other => Err(BrzError::UnsupportedVcs(format!("{:?}", other))),
    }
}

/// Ensure a URL ends in `/` so that `.join(segment)` on it appends
/// rather than replacing the last path segment.
pub fn ensure_trailing_slash(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let new_path = format!("{}/", url.path());
        url.set_path(&new_path);
    }
    url
}

pub fn is_alioth_url(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("svn.debian.org")
            | Some("bzr.debian.org")
            | Some("anonscm.debian.org")
            | Some("hg.debian.org")
            | Some("git.debian.org")
            | Some("alioth.debian.org")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_authenticated_urls() {
        assert!(is_authenticated_url(
            &Url::parse("git+ssh://example.com").unwrap()
        ));
        assert!(is_authenticated_url(
            &Url::parse("bzr+ssh://example.com").unwrap()
        ));
        assert!(is_authenticated_url(
            &Url::parse("git+ssh://git.example.com/repo.git").unwrap()
        ));
    }

    #[test]
    fn test_not_authenticated_urls() {
        assert!(!is_authenticated_url(
            &Url::parse("http://example.com").unwrap()
        ));
        assert!(!is_authenticated_url(
            &Url::parse("https://example.com").unwrap()
        ));
        assert!(!is_authenticated_url(
            &Url::parse("git://example.com/repo.git").unwrap()
        ));
    }

    #[test]
    fn test_alioth_urls() {
        assert!(is_alioth_url(
            &Url::parse("https://anonscm.debian.org/cgit/pkg-ocaml-maint/packages/ocamlbuild.git")
                .unwrap()
        ));
        assert!(is_alioth_url(
            &Url::parse("https://git.debian.org/git/pkg-ocaml-maint/packages/ocamlbuild.git")
                .unwrap()
        ));
        assert!(is_alioth_url(
            &Url::parse(
                "https://alioth.debian.org/anonscm/git/pkg-ocaml-maint/packages/ocamlbuild.git"
            )
            .unwrap()
        ));
        assert!(is_alioth_url(
            &Url::parse("https://svn.debian.org/svn/some-pkg").unwrap()
        ));
        assert!(is_alioth_url(
            &Url::parse("https://bzr.debian.org/bzr/some-pkg").unwrap()
        ));
        assert!(is_alioth_url(
            &Url::parse("https://hg.debian.org/hg/some-pkg").unwrap()
        ));
    }

    #[test]
    fn test_not_alioth_urls() {
        assert!(!is_alioth_url(&Url::parse("https://example.com").unwrap()));
        assert!(!is_alioth_url(
            &Url::parse("https://salsa.debian.org/foo/bar").unwrap()
        ));
        assert!(!is_alioth_url(
            &Url::parse("https://github.com/foo/bar").unwrap()
        ));
    }

    #[test]
    fn test_sanitise_for_log_strips_password() {
        let url = Url::parse("https://worker:secret@vcs.example.com/git/mycodebase").unwrap();
        let sanitised = sanitise_for_log(&url);
        assert_eq!(sanitised.as_str(), "https://vcs.example.com/git/mycodebase");
    }

    #[test]
    fn test_sanitise_for_log_strips_username_only() {
        let url = Url::parse("https://worker@vcs.example.com/git/mycodebase").unwrap();
        let sanitised = sanitise_for_log(&url);
        assert_eq!(sanitised.as_str(), "https://vcs.example.com/git/mycodebase");
    }

    #[test]
    fn test_sanitise_for_log_leaves_clean_url_unchanged() {
        let url = Url::parse("https://vcs.example.com/git/mycodebase").unwrap();
        let sanitised = sanitise_for_log(&url);
        assert_eq!(sanitised, url);
    }

    #[test]
    fn test_sanitise_for_log_preserves_path_and_query() {
        let url = Url::parse("https://worker:secret@vcs.example.com/git/mycodebase?ref=main#frag")
            .unwrap();
        let sanitised = sanitise_for_log(&url);
        assert_eq!(
            sanitised.as_str(),
            "https://vcs.example.com/git/mycodebase?ref=main#frag"
        );
    }

    #[test]
    fn test_sanitise_for_log_file_url_unchanged() {
        let url = Url::parse("file:///srv/git/mycodebase").unwrap();
        let sanitised = sanitise_for_log(&url);
        assert_eq!(sanitised, url);
    }

    #[test]
    fn test_vcs_type_from_str() {
        for (s, expected) in [
            ("git", VcsType::Git),
            ("bzr", VcsType::Bzr),
            ("svn", VcsType::Svn),
            ("mtn", VcsType::Mtn),
            ("hg", VcsType::Hg),
            ("arch", VcsType::Arch),
            ("cvs", VcsType::Cvs),
            ("darcs", VcsType::Darcs),
        ] {
            assert_eq!(s.parse::<VcsType>().unwrap(), expected);
        }
        assert!("".parse::<VcsType>().is_err());
        assert!("perforce".parse::<VcsType>().is_err());
    }

    #[test]
    fn test_vcs_type_display() {
        for (expected, vt) in [
            ("git", VcsType::Git),
            ("bzr", VcsType::Bzr),
            ("svn", VcsType::Svn),
            ("mtn", VcsType::Mtn),
            ("hg", VcsType::Hg),
            ("arch", VcsType::Arch),
            ("cvs", VcsType::Cvs),
            ("darcs", VcsType::Darcs),
        ] {
            assert_eq!(vt.to_string(), expected);
        }
    }

    #[test]
    fn test_vcs_type_serde_roundtrip() {
        for (vt, expected_json) in [
            (VcsType::Git, r#""git""#),
            (VcsType::Bzr, r#""bzr""#),
            (VcsType::Svn, r#""svn""#),
            (VcsType::Hg, r#""hg""#),
        ] {
            let json = serde_json::to_string(&vt).unwrap();
            assert_eq!(json, expected_json);
            let roundtripped: VcsType = serde_json::from_str(&json).unwrap();
            assert_eq!(roundtripped, vt);
        }
    }

    #[test]
    fn test_vcs_type_serde_invalid() {
        assert!(serde_json::from_str::<VcsType>(r#""perforce""#).is_err());
        assert!(serde_json::from_str::<VcsType>(r#""""#).is_err());
    }

    #[test]
    fn test_convert_branch_exception_rate_limited() {
        let err = BranchOpenError::RateLimited {
            url: Url::parse("https://example.com").unwrap(),
            description: "Too many requests".to_string(),
            retry_after: Some(60.0),
        };
        let failure = convert_branch_exception(&Url::parse("https://example.com").unwrap(), err);
        assert_eq!(failure.code, "too-many-requests");
        assert_eq!(failure.retry_after, Some(chrono::Duration::seconds(60)));
    }

    #[test]
    fn test_convert_branch_exception_missing() {
        let err = BranchOpenError::Missing {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Not found".to_string(),
        };
        let failure =
            convert_branch_exception(&Url::parse("https://example.com/repo").unwrap(), err);
        assert_eq!(failure.code, "branch-missing");
    }

    #[test]
    fn test_convert_branch_exception_missing_alioth() {
        let err = BranchOpenError::Missing {
            url: Url::parse("https://anonscm.debian.org/repo").unwrap(),
            description: "Branch does not exist: Not a branch: \"https://anonscm.debian.org/repo\""
                .to_string(),
        };
        let failure =
            convert_branch_exception(&Url::parse("https://anonscm.debian.org/repo").unwrap(), err);
        assert_eq!(failure.code, "hosted-on-alioth");
    }

    #[test]
    fn test_convert_branch_exception_unavailable_alioth() {
        let err = BranchOpenError::Unavailable {
            url: Url::parse("https://anonscm.debian.org/repo").unwrap(),
            description: "Connection refused".to_string(),
        };
        let failure =
            convert_branch_exception(&Url::parse("https://anonscm.debian.org/repo").unwrap(), err);
        assert_eq!(failure.code, "hosted-on-alioth");
    }

    #[test]
    fn test_convert_branch_exception_unavailable_401() {
        let err = BranchOpenError::Unavailable {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Unable to handle http code 401: Unauthorized".to_string(),
        };
        let failure =
            convert_branch_exception(&Url::parse("https://example.com/repo").unwrap(), err);
        assert_eq!(failure.code, "401-unauthorized");
    }

    #[test]
    fn test_convert_branch_exception_unsupported_svn() {
        let err = BranchOpenError::Unsupported {
            url: Url::parse("svn://example.com/repo").unwrap(),
            description: "Unsupported protocol for url svn://example.com/repo".to_string(),
            vcs: None,
        };
        let failure = convert_branch_exception(&Url::parse("svn://example.com/repo").unwrap(), err);
        assert_eq!(failure.code, "unsupported-vcs-svn");
    }

    #[test]
    fn test_convert_branch_exception_temporarily_unavailable() {
        let err = BranchOpenError::TemporarilyUnavailable {
            url: Url::parse("https://example.com/repo").unwrap(),
            description: "Server busy".to_string(),
        };
        let failure =
            convert_branch_exception(&Url::parse("https://example.com/repo").unwrap(), err);
        assert_eq!(failure.code, "branch-temporarily-unavailable");
    }

    #[test]
    fn test_convert_branch_exception_other() {
        let err = BranchOpenError::Other("something weird".to_string());
        let failure = convert_branch_exception(&Url::parse("https://example.com").unwrap(), err);
        assert_eq!(failure.code, "unknown");
        assert_eq!(failure.description, "something weird");
    }

    #[test]
    fn test_get_vcs_managers_simple_url() {
        let managers = get_vcs_managers("https://vcs.example.com/").unwrap();
        assert!(managers.contains_key(&VcsType::Git));
        assert!(managers.contains_key(&VcsType::Bzr));
    }

    #[test]
    fn test_get_vcs_managers_explicit() {
        let managers =
            get_vcs_managers("git=https://git.example.com/,bzr=https://bzr.example.com/").unwrap();
        assert!(managers.contains_key(&VcsType::Git));
        assert!(managers.contains_key(&VcsType::Bzr));
    }

    #[test]
    fn test_get_vcs_managers_git_only() {
        let managers = get_vcs_managers("git=https://git.example.com/").unwrap();
        assert!(managers.contains_key(&VcsType::Git));
        assert!(!managers.contains_key(&VcsType::Bzr));
    }

    #[test]
    fn test_parse_location() {
        let cwd = std::env::current_dir().unwrap();
        let cases = [
            ("/srv/git", Ok(Url::parse("file:///srv/git/").unwrap())),
            (
                "git",
                Ok(Url::from_directory_path(cwd.join("git")).unwrap()),
            ),
            (
                "file:///srv/git",
                Ok(Url::parse("file:///srv/git").unwrap()),
            ),
            (
                "https://git.example.com/",
                Ok(Url::parse("https://git.example.com/").unwrap()),
            ),
            (
                "http://[::1",
                Err("Invalid VCS URL: invalid IPv6 address".to_string()),
            ),
        ];
        for (location, expected) in cases {
            assert_eq!(
                parse_location(location).map_err(|e| e.to_string()),
                expected,
                "{}",
                location
            );
        }
    }

    #[test]
    fn test_branch_open_failure_display() {
        let failure = BranchOpenFailure {
            code: "branch-missing".to_string(),
            description: "Not found".to_string(),
            retry_after: None,
        };
        assert_eq!(
            failure.to_string(),
            "BranchOpenFailure(code=branch-missing, description=Not found)"
        );

        let failure_with_retry = BranchOpenFailure {
            code: "too-many-requests".to_string(),
            description: "Slow down".to_string(),
            retry_after: Some(chrono::Duration::seconds(60)),
        };
        assert_eq!(
            failure_with_retry.to_string(),
            "BranchOpenFailure(code=too-many-requests, description=Slow down, retry_after=PT60S)"
        );
    }

    #[test]
    fn test_remote_git_vcs_manager_diff_url() {
        let mgr = RemoteGitVcsManager::new(Url::parse("https://vcs.example.com/git/").unwrap());
        let old = RevisionId::from(b"git-v1:aaaa".to_vec());
        let new = RevisionId::from(b"git-v1:bbbb".to_vec());
        let url = mgr.get_diff_url(&CodebaseName::new("mycodebase").unwrap(), &old, &new);
        assert_eq!(
            url.as_str(),
            "https://vcs.example.com/git/mycodebase/diff?old=aaaa&new=bbbb"
        );
    }

    #[test]
    fn test_remote_bzr_vcs_manager_branch_url() {
        let mgr = RemoteBzrVcsManager::new(Url::parse("https://vcs.example.com/bzr/").unwrap());
        let url = mgr.get_branch_url(&CodebaseName::new("mycodebase").unwrap(), "main");
        assert_eq!(url.as_str(), "https://vcs.example.com/bzr/mycodebase/main");
    }

    #[test]
    fn test_remote_bzr_vcs_manager_diff_url() {
        let mgr = RemoteBzrVcsManager::new(Url::parse("https://vcs.example.com/bzr/").unwrap());
        let old = RevisionId::from(b"old-revid".to_vec());
        let new = RevisionId::from(b"new-revid".to_vec());
        let url = mgr.get_diff_url(&CodebaseName::new("mycodebase").unwrap(), &old, &new);
        assert_eq!(
            url.as_str(),
            "https://vcs.example.com/bzr/mycodebase/diff?old=old-revid&new=new-revid"
        );
    }

    #[test]
    fn test_remote_git_vcs_manager_repository_url() {
        let mgr = RemoteGitVcsManager::new(Url::parse("https://vcs.example.com/git/").unwrap());
        assert_eq!(
            mgr.get_repository_url(&CodebaseName::new("mycodebase").unwrap())
                .as_str(),
            "https://vcs.example.com/git/mycodebase"
        );
    }

    #[test]
    fn test_remote_git_vcs_manager_branch_url_escapes_name() {
        let mgr = RemoteGitVcsManager::new(Url::parse("https://vcs.example.com/git/").unwrap());
        let url = mgr.get_branch_url(
            &CodebaseName::new("mycodebase").unwrap(),
            "lintian-fixes/main",
        );
        assert_eq!(
            url.as_str(),
            "https://vcs.example.com/git/mycodebase,branch=lintian-fixes%2Fmain"
        );
    }

    #[test]
    fn test_is_valid_hexsha() {
        assert!(is_valid_hexsha("0123456789abcdef0123456789abcdef01234567"));
        assert!(is_valid_hexsha("ABCDEF0123456789ABCDEF0123456789ABCDEF01"));
        assert!(!is_valid_hexsha("tooshort"));
        assert!(!is_valid_hexsha("0123456789abcdef0123456789abcdef0123456g"));
        assert!(!is_valid_hexsha(""));
    }

    #[test]
    fn test_local_git_vcs_manager_branch_url_with_slash() {
        breezyshim::init();
        let td = tempfile::tempdir().unwrap();
        let repo_path = td.path().join("mycodebase");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo_path)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        std::fs::create_dir(&repo_path).unwrap();
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "initial"]);
        git(&["branch", "lintian-fixes/main"]);

        let mgr = LocalGitVcsManager::new(td.path().to_path_buf());
        let url = mgr.get_branch_url(
            &CodebaseName::new("mycodebase").unwrap(),
            "lintian-fixes/main",
        );
        let branch = breezyshim::branch::open_as_generic(&url).unwrap();
        assert_eq!(branch.name().as_deref(), Some("lintian-fixes/main"));
    }

    #[tokio::test]
    async fn test_local_git_vcs_manager_revision_info() {
        use breezyshim::branch::Branch;
        use breezyshim::workingtree::WorkingTree;

        breezyshim::init();
        let td = tempfile::tempdir().unwrap();
        let repo_path = td.path().join("mycodebase");
        std::fs::create_dir(&repo_path).unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(&repo_path, "git").unwrap();
        let commit = |message: &str| {
            wt.build_commit()
                .message(message)
                .committer("Test <test@example.com>")
                .allow_pointless(true)
                .commit()
                .unwrap()
        };
        let old_revid = commit("Initial packaging.");
        let new_revid = commit("Set Rules-Requires-Root: no.");
        wt.branch()
            .controldir()
            .create_branch(Some("lintian-fixes/main"))
            .unwrap()
            .generate_revision_history(&new_revid)
            .unwrap();
        // HEAD gets a commit that is not on the new branch.
        wt.set_last_revision(&old_revid).unwrap();
        let head_revid = commit("Only on main.");

        let mgr = LocalGitVcsManager::new(td.path().to_path_buf());
        let codebase = CodebaseName::new("mycodebase").unwrap();
        let messages = |infos: Vec<RevisionInfo>| {
            infos
                .into_iter()
                .map(|info| info.message)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            messages(
                mgr.get_revision_info(&codebase, &RevisionId::null(), &new_revid)
                    .await
                    .unwrap()
            ),
            vec!["Set Rules-Requires-Root: no.", "Initial packaging."]
        );
        assert_eq!(
            messages(
                mgr.get_revision_info(&codebase, &old_revid, &new_revid)
                    .await
                    .unwrap()
            ),
            vec!["Set Rules-Requires-Root: no."]
        );
        assert_eq!(
            messages(
                mgr.get_revision_info(&codebase, &new_revid, &new_revid)
                    .await
                    .unwrap()
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            messages(
                mgr.get_revision_info(&codebase, &RevisionId::null(), &head_revid)
                    .await
                    .unwrap()
            ),
            vec!["Only on main.", "Initial packaging."]
        );
        assert_eq!(
            mgr.get_diff(&codebase, &old_revid, &new_revid)
                .await
                .unwrap(),
            b""
        );

        let revid = |s: &str| RevisionId::from(s.as_bytes().to_vec());
        for (old, new) in [
            (revid("git-v1:--"), new_revid.clone()),
            (RevisionId::null(), revid("git-v1:--")),
            (revid("git-v1:"), new_revid.clone()),
            (RevisionId::null(), revid("git-v1:HEAD")),
            (RevisionId::null(), revid("git-v1:--output=out")),
        ] {
            let diff = mgr.get_diff(&codebase, &old, &new).await;
            assert!(
                matches!(diff, Err(VcsRequestError::InvalidRevision(_))),
                "{:?}",
                diff
            );
            let info = mgr.get_revision_info(&codebase, &old, &new).await;
            assert!(
                matches!(info, Err(VcsRequestError::InvalidRevision(_))),
                "{:?}",
                info
            );
        }
        assert!(matches!(
            mgr.get_diff(&codebase, &revid("not-a-git-revid"), &new_revid)
                .await,
            Err(VcsRequestError::Breezy(_))
        ));
    }

    /// Serve a single HTTP response with `status` and `body`, returning the base URL.
    async fn serve_once(status: &'static str, body: &'static str) -> Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        Url::parse(&format!("http://{}/", addr)).unwrap()
    }

    #[tokio::test]
    async fn test_remote_git_revision_info_not_found() {
        let mgr = RemoteGitVcsManager::new(serve_once("404 Not Found", "{}").await);
        let err = mgr
            .get_revision_info(
                &CodebaseName::new("mycodebase").unwrap(),
                &RevisionId::null(),
                &RevisionId::from(b"git-v1:0123456789012345678901234567890123456789".to_vec()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status(), Some(reqwest::StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn test_remote_git_diff_not_found() {
        let mgr = RemoteGitVcsManager::new(serve_once("404 Not Found", "{}").await);
        let err = mgr
            .get_diff(
                &CodebaseName::new("mycodebase").unwrap(),
                &RevisionId::null(),
                &RevisionId::from(b"git-v1:0123456789012345678901234567890123456789".to_vec()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status(), Some(reqwest::StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn test_remote_bzr_revision_info_invalid_json() {
        let mgr = RemoteBzrVcsManager::new(serve_once("200 OK", "<html></html>").await);
        let err = mgr
            .get_revision_info(
                &CodebaseName::new("mycodebase").unwrap(),
                &RevisionId::null(),
                &RevisionId::from(b"jelmer@example.com-1".to_vec()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, VcsRequestError::Request(_)), "{:?}", err);
        assert_eq!(err.status(), None);
    }

    #[test]
    fn test_remote_bzr_vcs_manager_repository_url() {
        let mgr = RemoteBzrVcsManager::new(Url::parse("https://vcs.example.com/bzr/").unwrap());
        assert_eq!(
            mgr.get_repository_url(&CodebaseName::new("mycodebase").unwrap())
                .as_str(),
            "https://vcs.example.com/bzr/mycodebase"
        );
    }

    #[test]
    fn test_get_vcs_managers_base_without_trailing_slash_is_fixed_up() {
        let managers = get_vcs_managers("https://vcs.example.com/api").unwrap();
        let git = managers.get(&VcsType::Git).unwrap();
        assert_eq!(
            git.get_repository_url(&CodebaseName::new("pkg").unwrap())
                .as_str(),
            "https://vcs.example.com/api/git/pkg",
        );
        let bzr = managers.get(&VcsType::Bzr).unwrap();
        assert_eq!(
            bzr.get_repository_url(&CodebaseName::new("pkg").unwrap())
                .as_str(),
            "https://vcs.example.com/api/bzr/pkg",
        );
    }
}

/// Add a `,branch=` segment parameter for a colocated git branch. The
/// name is escaped like breezy does, since it may contain slashes.
fn join_branch_parameter(url: &Url, branch_name: &str) -> Url {
    let params = HashMap::from([(
        "branch".to_string(),
        breezyshim::urlutils::escape_utf8(branch_name, Some("")),
    )]);
    breezyshim::urlutils::join_segment_parameters(url, params)
}

#[derive(Debug)]
pub struct BranchOpenFailure {
    pub code: String,
    pub description: String,
    pub retry_after: Option<chrono::Duration>,
}

impl std::fmt::Display for BranchOpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(retry_after) = self.retry_after {
            write!(
                f,
                "BranchOpenFailure(code={}, description={}, retry_after={})",
                self.code, self.description, retry_after
            )
        } else {
            write!(
                f,
                "BranchOpenFailure(code={}, description={})",
                self.code, self.description
            )
        }
    }
}

impl std::error::Error for BranchOpenFailure {}

pub fn open_branch_ext(
    vcs_url: &Url,
    possible_transports: Option<&mut Vec<breezyshim::transport::Transport>>,
    probers: Option<&[&dyn breezyshim::controldir::PyProber]>,
) -> Result<breezyshim::branch::GenericBranch, BranchOpenFailure> {
    match silver_platter::vcs::open_branch(vcs_url, possible_transports, probers, None) {
        Ok(branch) => Ok(branch),
        Err(e) => Err(convert_branch_exception(vcs_url, e)),
    }
}

/// Map breezy's "<VCS> branches are not yet supported" messages to a result code.
fn unsupported_vcs_code(description: &str) -> Option<&'static str> {
    [
        ("Subversion", "unsupported-vcs-svn"),
        ("Mercurial", "unsupported-vcs-hg"),
        ("Darcs", "unsupported-vcs-darcs"),
        ("Fossil", "unsupported-vcs-fossil"),
    ]
    .into_iter()
    .find(|(vcs, _)| description.contains(&format!("{} branches are not yet", vcs)))
    .map(|(_, code)| code)
}

fn convert_branch_exception(vcs_url: &Url, e: BranchOpenError) -> BranchOpenFailure {
    match e {
        BranchOpenError::RateLimited {
            retry_after,
            description,
            ..
        } => BranchOpenFailure {
            code: "too-many-requests".to_string(),
            description,
            retry_after: retry_after.map(|x| chrono::Duration::seconds(x as i64)),
        },
        BranchOpenError::Unavailable {
            ref description, ..
        } => {
            let code = if description.contains("http code 429: Too Many Requests") {
                "too-many-requests"
            } else if is_alioth_url(vcs_url) {
                "hosted-on-alioth"
            } else if description.contains("Unable to handle http code 401: Unauthorized")
                || description.contains("Unexpected HTTP status 401 for ")
            {
                "401-unauthorized"
            } else if description.contains("Unable to handle http code 502: Bad Gateway")
                || description.contains("Unexpected HTTP status 502 for ")
            {
                "502-bad-gateway"
            } else {
                unsupported_vcs_code(description).unwrap_or("branch-unavailable")
            };
            BranchOpenFailure {
                code: code.to_string(),
                description: description.to_string(),
                retry_after: None,
            }
        }
        BranchOpenError::TemporarilyUnavailable { url, description } => BranchOpenFailure {
            code: "branch-temporarily-unavailable".to_string(),
            description: format!("{} ({})", description, url),
            retry_after: None,
        },
        BranchOpenError::Missing {
            url,
            ref description,
            ..
        } => {
            let code = if description
                .starts_with("Branch does not exist: Not a branch: \"https://anonscm.debian.org")
            {
                "hosted-on-alioth"
            } else {
                "branch-missing"
            };
            BranchOpenFailure {
                code: code.to_string(),
                description: format!("{} ({})", description, url),
                retry_after: None,
            }
        }
        BranchOpenError::Unsupported { description, .. } => {
            let code = if description.contains("Unsupported protocol for url ") {
                if description.contains("anonscm.debian.org")
                    || description.contains("svn.debian.org")
                {
                    "hosted-on-alioth"
                } else if description.contains("svn://") {
                    "unsupported-vcs-svn"
                } else if description.contains("cvs+pserver://") {
                    "unsupported-vcs-cvs"
                } else {
                    "unsupported-vcs-protocol"
                }
            } else {
                unsupported_vcs_code(&description).unwrap_or("unsupported-vcs")
            };
            BranchOpenFailure {
                code: code.to_string(),
                description,
                retry_after: None,
            }
        }
        BranchOpenError::Other(description) => BranchOpenFailure {
            code: "unknown".to_string(),
            description,
            retry_after: None,
        },
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RevisionInfo {
    pub commit_id: Option<Vec<u8>>,
    pub revision_id: RevisionId,
    pub message: String,
    pub link: Option<Url>,
}

pub const EMPTY_GIT_TREE: &[u8] = b"4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[async_trait]
pub trait VcsManager: Send + Sync {
    fn get_branch(
        &self,
        codebase: &CodebaseName,
        branch_name: &str,
    ) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError>;

    /// Get the URL for the branch.
    fn get_branch_url(&self, codebase: &CodebaseName, branch_name: &str) -> Url;

    /// Get the repository for the codebase.
    fn get_repository(
        &self,
        codebase: &CodebaseName,
    ) -> Result<Option<GenericRepository>, BrzError> {
        let url = self.get_repository_url(codebase);
        match breezyshim::repository::open(&url) {
            Ok(repo) => Ok(Some(repo)),
            Err(BrzError::NotBranchError(..)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Get the URL for the repository.
    fn get_repository_url(&self, codebase: &CodebaseName) -> Url;

    /// List all repositories.
    fn list_repositories(&self) -> Vec<String>;

    /// Get the diff between two revisions.
    async fn get_diff(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<u8>, VcsRequestError>;

    async fn get_revision_info(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<RevisionInfo>, VcsRequestError>;
}

fn local_repository_url(base_path: &Path, codebase: &CodebaseName) -> Url {
    std::fs::create_dir_all(base_path).unwrap();
    let base_path = base_path.canonicalize().unwrap();
    Url::from_directory_path(base_path)
        .unwrap()
        .join(codebase)
        .unwrap()
}

fn list_local_repositories(base_path: &Path) -> Vec<String> {
    base_path
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect()
}

/// Open a branch in a local store, treating a missing or unavailable branch as absent.
fn open_local_branch(
    url: &Url,
    vcs: &str,
) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError> {
    let probers = silver_platter::probers::select_probers(Some(vcs));
    let probers = probers.iter().map(AsRef::as_ref).collect::<Vec<_>>();
    match silver_platter::vcs::open_branch(url, None, Some(probers.as_slice()), None) {
        Ok(branch) => Ok(Some(branch)),
        Err(BranchOpenError::Unavailable { .. }) | Err(BranchOpenError::Missing { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// True for a 40-char lowercase or uppercase hex string. Matches
/// dulwich's `valid_hexsha` semantics used by Python.
pub fn is_valid_hexsha(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Look up the git sha of `revid`, refusing anything but a full hex sha.
fn lookup_git_sha(
    repo: &GenericRepository,
    revid: &RevisionId,
) -> Result<Vec<u8>, VcsRequestError> {
    let (sha,) = repo
        .lookup_bzr_revision_id(revid)
        .map_err(VcsRequestError::Breezy)?;
    if std::str::from_utf8(&sha).is_ok_and(is_valid_hexsha) {
        Ok(sha)
    } else {
        Err(VcsRequestError::InvalidRevision(revid.clone()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalGitVcsManager {
    base_path: PathBuf,
}

impl LocalGitVcsManager {
    pub fn new(base_path: PathBuf) -> Self {
        Self { base_path }
    }

    pub fn base_path(&self) -> &Path {
        &self.base_path
    }
}

#[async_trait]
impl VcsManager for LocalGitVcsManager {
    fn get_branch(
        &self,
        codebase: &CodebaseName,
        branch_name: &str,
    ) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError> {
        open_local_branch(&self.get_branch_url(codebase, branch_name), "git")
    }

    fn get_branch_url(&self, codebase: &CodebaseName, branch_name: &str) -> Url {
        let url = Url::from_directory_path(&self.base_path)
            .expect("LocalGitVcsManager base_path must be an absolute path");
        let url = url.join(codebase).expect(&format!(
            "Failed to join codebase '{}' to base URL",
            codebase
        ));
        join_branch_parameter(&url, branch_name)
    }

    fn get_repository_url(&self, codebase: &CodebaseName) -> Url {
        local_repository_url(&self.base_path, codebase)
    }

    fn list_repositories(&self) -> Vec<String> {
        list_local_repositories(&self.base_path)
    }

    async fn get_diff(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<u8>, VcsRequestError> {
        if old_revid == new_revid {
            return Ok(vec![]);
        }
        let repo = self.get_repository(codebase).unwrap().unwrap();
        let old_sha = if old_revid.is_null() {
            EMPTY_GIT_TREE.to_vec()
        } else {
            lookup_git_sha(&repo, old_revid)?
        };
        let new_sha = if new_revid.is_null() {
            EMPTY_GIT_TREE.to_vec()
        } else {
            lookup_git_sha(&repo, new_revid)?
        };
        let current_dir = repo.user_transport().local_abspath(Path::new(".")).unwrap();
        drop(repo); // Drop repo before await
        let output = tokio::process::Command::new("git")
            .arg("diff")
            .arg(std::str::from_utf8(&old_sha).unwrap())
            .arg(std::str::from_utf8(&new_sha).unwrap())
            .arg("--")
            .current_dir(current_dir)
            .output()
            .await
            .unwrap();
        if !output.status.success() {
            panic!(
                "git diff failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output.stdout)
    }

    async fn get_revision_info(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<RevisionInfo>, VcsRequestError> {
        let repo = self.get_repository(codebase).unwrap().unwrap();
        let new_sha = lookup_git_sha(&repo, new_revid)?;
        let new_sha_str = std::str::from_utf8(&new_sha).unwrap();
        let range = if old_revid.is_null() {
            new_sha_str.to_string()
        } else {
            let old_sha = lookup_git_sha(&repo, old_revid)?;
            let old_sha_str = std::str::from_utf8(&old_sha).unwrap();
            format!("{}..{}", old_sha_str, new_sha_str)
        };
        let repo_path = repo.user_transport().local_abspath(Path::new(".")).unwrap();

        // Use git log with a format that separates commit hash and message with a NUL byte
        let output = tokio::process::Command::new("git")
            .arg("log")
            .arg("--format=%H%x00%s")
            .arg(&range)
            .arg("--")
            .current_dir(&repo_path)
            .output()
            .await
            .unwrap();

        if !output.status.success() {
            panic!(
                "git log failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let lock = repo.lock_read().unwrap();
        let ret = stdout
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (commit_hex, message) = line.split_once('\0').unwrap();
                let commit_id = commit_hex.as_bytes().to_vec();
                let revision_id = repo.lookup_foreign_revision_id(&commit_id).unwrap();
                RevisionInfo {
                    commit_id: Some(commit_id),
                    revision_id,
                    message: message.to_string(),
                    link: None,
                }
            })
            .collect();
        std::mem::drop(lock);
        Ok(ret)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalBzrVcsManager {
    base_path: PathBuf,
}

impl LocalBzrVcsManager {
    pub fn new(base_path: PathBuf) -> Self {
        Self { base_path }
    }

    pub fn base_path(&self) -> &Path {
        &self.base_path
    }
}

#[async_trait]
impl VcsManager for LocalBzrVcsManager {
    fn get_branch(
        &self,
        codebase: &CodebaseName,
        branch_name: &str,
    ) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError> {
        open_local_branch(&self.get_branch_url(codebase, branch_name), "bzr")
    }

    fn get_branch_url(&self, codebase: &CodebaseName, branch_name: &str) -> Url {
        let url = Url::from_directory_path(&self.base_path).unwrap();
        url.join(&format!("{}/", codebase))
            .unwrap()
            .join(branch_name)
            .unwrap()
    }

    fn get_repository_url(&self, codebase: &CodebaseName) -> Url {
        local_repository_url(&self.base_path, codebase)
    }

    fn list_repositories(&self) -> Vec<String> {
        list_local_repositories(&self.base_path)
    }

    async fn get_diff(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<u8>, VcsRequestError> {
        if old_revid == new_revid {
            return Ok(vec![]);
        }
        let repo = self.get_repository(codebase).unwrap().unwrap();
        let old_tree = repo.revision_tree(old_revid).unwrap();
        let new_tree = repo.revision_tree(new_revid).unwrap();
        let mut diff = vec![];
        breezyshim::diff::show_diff_trees(&old_tree, &new_tree, &mut diff, None, None).unwrap();
        Ok(diff)
    }

    async fn get_revision_info(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<RevisionInfo>, VcsRequestError> {
        let repo = self.get_repository(codebase).unwrap().unwrap();

        let lock = repo.lock_read().unwrap();
        let mut ret = vec![];

        let graph = repo.get_graph();
        let revids = graph
            .iter_lefthand_ancestry(new_revid, Some(&[old_revid.clone()]))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for (_revid, rev) in repo.iter_revisions(revids) {
            if let Some(rev) = rev {
                ret.push(RevisionInfo {
                    revision_id: rev.revision_id,
                    link: None,
                    message: rev.message.to_string(),
                    commit_id: None,
                });
            }
        }

        std::mem::drop(lock);
        Ok(ret)
    }
}

#[cfg(test)]
mod local_repository_url_tests {
    use super::*;

    #[tokio::test]
    async fn local_bzr_diff_from_shared_repository() {
        use breezyshim::controldir::{create, create_branch_convenience_as_generic};
        use breezyshim::tree::MutableTree;
        use breezyshim::workingtree::WorkingTree;

        breezyshim::init();
        let base = tempfile::tempdir().unwrap();
        let repo_path = base.path().join("mycodebase");
        std::fs::create_dir(&repo_path).unwrap();
        create(repo_path.as_path(), "2a", None)
            .unwrap()
            .create_repository(Some(true))
            .unwrap();
        let branch_path = repo_path.join("mycampaign/main");
        std::fs::create_dir_all(&branch_path).unwrap();
        create_branch_convenience_as_generic(
            &Url::from_directory_path(&branch_path).unwrap(),
            Some(true),
            "2a",
        )
        .unwrap();
        let tree = breezyshim::workingtree::open(&branch_path).unwrap();
        let commit = |contents: &str| {
            std::fs::write(branch_path.join("hello"), contents).unwrap();
            tree.add(&[Path::new("hello")]).unwrap();
            tree.build_commit()
                .message("Change")
                .committer("Joe <joe@example.com>")
                .commit()
                .unwrap()
        };
        let old_revid = commit("old\n");
        let new_revid = commit("new\n");

        let diff = LocalBzrVcsManager::new(base.path().to_path_buf())
            .get_diff(
                &CodebaseName::new("mycodebase").unwrap(),
                &old_revid,
                &new_revid,
            )
            .await
            .unwrap();
        let diff = String::from_utf8(diff).unwrap();
        assert_eq!(
            diff.lines()
                .filter(|line| !line.starts_with("---") && !line.starts_with("+++"))
                .collect::<Vec<_>>(),
            vec![
                "=== modified file 'hello'",
                "@@ -1,1 +1,1 @@",
                "-old",
                "+new",
                ""
            ]
        );
    }

    #[test]
    fn get_repository_url_does_not_require_existing_directory() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("not-created-yet");

        let git_manager = LocalGitVcsManager::new(missing.clone());
        let git_url = git_manager.get_repository_url(&CodebaseName::new("mycodebase").unwrap());
        assert!(git_url.as_str().ends_with("/not-created-yet/mycodebase"));

        let bzr_manager = LocalBzrVcsManager::new(missing.clone());
        let bzr_url = bzr_manager.get_repository_url(&CodebaseName::new("mycodebase").unwrap());
        assert!(bzr_url.as_str().ends_with("/not-created-yet/mycodebase"));
    }

    #[test]
    fn get_repository_url_accepts_relative_base_path() {
        let git_manager = LocalGitVcsManager::new(PathBuf::from("."));
        let git_url = git_manager.get_repository_url(&CodebaseName::new("mycodebase").unwrap());
        assert!(git_url.as_str().starts_with("file://"));
        assert!(git_url.as_str().ends_with("/mycodebase"));

        let bzr_manager = LocalBzrVcsManager::new(PathBuf::from("."));
        let bzr_url = bzr_manager.get_repository_url(&CodebaseName::new("mycodebase").unwrap());
        assert!(bzr_url.as_str().starts_with("file://"));
        assert!(bzr_url.as_str().ends_with("/mycodebase"));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteGitVcsManager {
    base_url: Url,
}

impl RemoteGitVcsManager {
    pub fn new(base_url: Url) -> Self {
        // Normalize to a trailing slash so `base.join(codebase)`
        // appends instead of replacing the last path segment. Without
        // this, a caller that passes `https://host/git` (no trailing
        // slash) gets `https://host/codebase` - silently wrong.
        Self {
            base_url: ensure_trailing_slash(base_url),
        }
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn lookup_revid<'a>(revid: &'a RevisionId, default: &'a [u8]) -> &'a [u8] {
        if revid.is_null() {
            default
        } else {
            revid.as_bytes().strip_prefix(b"git-v1:").unwrap()
        }
    }

    pub fn get_diff_url(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Url {
        self.base_url
            .join(&format!(
                "{}/diff?old={}&new={}",
                codebase,
                std::str::from_utf8(RemoteGitVcsManager::lookup_revid(old_revid, EMPTY_GIT_TREE))
                    .unwrap(),
                std::str::from_utf8(RemoteGitVcsManager::lookup_revid(new_revid, EMPTY_GIT_TREE))
                    .unwrap()
            ))
            .unwrap()
    }
}

#[async_trait]
impl VcsManager for RemoteGitVcsManager {
    async fn get_diff(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<u8>, VcsRequestError> {
        if old_revid == new_revid {
            return Ok(vec![]);
        }
        let url = self.get_diff_url(codebase, old_revid, new_revid);
        Ok(fetch_from_store(url).await?.bytes().await?.to_vec())
    }

    async fn get_revision_info(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<RevisionInfo>, VcsRequestError> {
        let url = self
            .base_url
            .join(&format!(
                "{}/revision-info?old={}&new={}",
                codebase,
                std::str::from_utf8(RemoteGitVcsManager::lookup_revid(
                    old_revid,
                    breezyshim::git::ZERO_SHA
                ))
                .unwrap(),
                std::str::from_utf8(RemoteGitVcsManager::lookup_revid(
                    new_revid,
                    breezyshim::git::ZERO_SHA
                ))
                .unwrap()
            ))
            .unwrap();
        Ok(fetch_from_store(url).await?.json().await?)
    }

    fn get_branch_url(&self, codebase: &CodebaseName, branch_name: &str) -> Url {
        let url = self.base_url.join(codebase).unwrap();
        join_branch_parameter(&url, branch_name)
    }

    fn get_branch(
        &self,
        codebase: &CodebaseName,
        branch_name: &str,
    ) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError> {
        let url = self.get_branch_url(codebase, branch_name);
        // TODO: plumb tracing::Span::current() into `open_cached_branch`
        // as an `x-trace-span-id` header so upstream git-store logs can
        // be correlated with our spans.
        open_cached_branch(&url).map_err(|e| BranchOpenError::from_err(url, &e))
    }

    fn get_repository_url(&self, codebase: &CodebaseName) -> Url {
        self.base_url.join(codebase).unwrap()
    }

    fn list_repositories(&self) -> Vec<String> {
        // For remote Git VCS manager, try to query the repository list endpoint
        let list_url = match self.base_url.join("repositories") {
            Ok(url) => url,
            Err(_) => return Vec::new(),
        };

        // Use blocking HTTP request since this is a sync method
        if let Ok(rt) = tokio::runtime::Runtime::new() {
            let client = crate::http::client();
            if let Ok(response) = rt.block_on(client.get(list_url).send()) {
                if response.status().is_success() {
                    if let Ok(repos) = rt.block_on(response.json::<Vec<String>>()) {
                        return repos;
                    }
                }
            }
        }

        // Return empty list if API call fails
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBzrVcsManager {
    base_url: Url,
}

impl RemoteBzrVcsManager {
    pub fn new(base_url: Url) -> Self {
        // Normalize to a trailing slash - see RemoteGitVcsManager::new.
        Self {
            base_url: ensure_trailing_slash(base_url),
        }
    }

    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    pub fn get_diff_url(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Url {
        self.base_url
            .join(&format!(
                "{}/diff?old={}&new={}",
                codebase, old_revid, new_revid
            ))
            .unwrap()
    }
}

#[async_trait]
impl VcsManager for RemoteBzrVcsManager {
    async fn get_diff(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<u8>, VcsRequestError> {
        if old_revid == new_revid {
            return Ok(vec![]);
        }
        let url = self.get_diff_url(codebase, old_revid, new_revid);
        Ok(fetch_from_store(url).await?.bytes().await?.to_vec())
    }

    async fn get_revision_info(
        &self,
        codebase: &CodebaseName,
        old_revid: &RevisionId,
        new_revid: &RevisionId,
    ) -> Result<Vec<RevisionInfo>, VcsRequestError> {
        let url = self
            .base_url
            .join(&format!(
                "{}/revision-info?old={}&new={}",
                codebase, old_revid, new_revid
            ))
            .unwrap();
        Ok(fetch_from_store(url).await?.json().await?)
    }

    fn get_branch_url(&self, codebase: &CodebaseName, branch_name: &str) -> Url {
        self.base_url
            .join(&format!("{}/", codebase))
            .unwrap()
            .join(branch_name)
            .unwrap()
    }

    fn get_branch(
        &self,
        codebase: &CodebaseName,
        branch_name: &str,
    ) -> Result<Option<breezyshim::branch::GenericBranch>, BranchOpenError> {
        let url = self.get_branch_url(codebase, branch_name);
        // TODO: plumb tracing::Span::current() into `open_cached_branch`
        // as an `x-trace-span-id` header for cross-service correlation.
        open_cached_branch(&url).map_err(|e| BranchOpenError::from_err(url, &e))
    }

    fn get_repository_url(&self, codebase: &CodebaseName) -> Url {
        self.base_url.join(codebase).unwrap()
    }

    fn list_repositories(&self) -> Vec<String> {
        // For remote Bzr VCS manager, try to query the repository list endpoint
        let list_url = match self.base_url.join("repositories") {
            Ok(url) => url,
            Err(_) => return Vec::new(),
        };

        // Use blocking HTTP request since this is a sync method
        if let Ok(rt) = tokio::runtime::Runtime::new() {
            let client = crate::http::client();
            if let Ok(response) = rt.block_on(client.get(list_url).send()) {
                if response.status().is_success() {
                    if let Ok(repos) = rt.block_on(response.json::<Vec<String>>()) {
                        return repos;
                    }
                }
            }
        }

        // Return empty list if API call fails
        Vec::new()
    }
}

fn open_cached_branch(url: &Url) -> Result<Option<breezyshim::branch::GenericBranch>, BrzError> {
    fn convert_error(e: BrzError) -> Option<BrzError> {
        match e {
            BrzError::NotBranchError(..) => None,
            BrzError::RemoteGitError(..) => None,
            BrzError::InvalidHttpResponse(..) => None,
            BrzError::ConnectionError(e) => {
                log::info!("Unable to reach cache server: {}", e);
                None
            }
            BrzError::BranchReferenceLoop => None,
            e => Some(e),
        }
    }

    match breezyshim::transport::get_transport(url, None) {
        Ok(transport) => match breezyshim::branch::open_from_transport_as_generic(&transport) {
            Ok(branch) => Ok(Some(branch)),
            Err(e) => match convert_error(e) {
                Some(e) => Err(e),
                None => Ok(None),
            },
        },
        Err(e) => match convert_error(e) {
            Some(e) => Err(e),
            None => Ok(None),
        },
    }
}

pub fn get_vcs_managers(
    location: &str,
) -> Result<HashMap<VcsType, Box<dyn VcsManager>>, url::ParseError> {
    if !location.contains("=") {
        // Trailing slash so `.join("git/")` appends instead of replacing.
        let base_url = ensure_trailing_slash(Url::parse(location)?);
        let git_url = base_url.join("git/")?;
        let bzr_url = base_url.join("bzr/")?;

        Ok(vec![
            (
                VcsType::Git,
                Box::new(RemoteGitVcsManager::new(git_url)) as Box<dyn VcsManager>,
            ),
            (
                VcsType::Bzr,
                Box::new(RemoteBzrVcsManager::new(bzr_url)) as Box<dyn VcsManager>,
            ),
        ]
        .into_iter()
        .collect())
    } else {
        let mut ret: HashMap<VcsType, Box<dyn VcsManager>> = HashMap::new();
        for p in location.split(",") {
            match p.split_once("=") {
                Some(("git", v)) => {
                    let url = Url::parse(v)?;
                    ret.insert(VcsType::Git, Box::new(RemoteGitVcsManager::new(url)));
                }
                Some(("bzr", v)) => {
                    let url = Url::parse(v)?;
                    ret.insert(VcsType::Bzr, Box::new(RemoteBzrVcsManager::new(url)));
                }
                _ => return Err(url::ParseError::EmptyHost), // Better than panic
            }
        }
        Ok(ret)
    }
}

/// Parse a `git_location`/`bzr_location`; a plain path is a local directory.
fn parse_location(location: &str) -> Result<Url, VcsConfigError> {
    match Url::parse(location) {
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            let path = std::path::absolute(location).map_err(VcsConfigError::InvalidPath)?;
            Url::from_directory_path(path).map_err(|_| VcsConfigError::InvalidFilePath)
        }
        result => Ok(result?),
    }
}

/// Parse a store location: the path for a `file:` URL or plain path, otherwise the URL itself.
fn local_path(location: &str) -> Result<Result<PathBuf, Url>, VcsConfigError> {
    let url = parse_location(location)?;
    if url.scheme() == "file" {
        url.to_file_path()
            .map(Ok)
            .map_err(|_| VcsConfigError::InvalidFilePath)
    } else {
        Ok(Err(url))
    }
}

pub fn get_vcs_managers_from_config(
    config: &crate::config::Config,
) -> Result<HashMap<VcsType, Box<dyn VcsManager>>, VcsConfigError> {
    let mut ret: HashMap<VcsType, Box<dyn VcsManager>> = HashMap::new();

    if let Some(location) = config.git_location.as_ref() {
        let manager: Box<dyn VcsManager> = match local_path(location)? {
            Ok(path) => Box::new(LocalGitVcsManager::new(path)),
            Err(url) => Box::new(RemoteGitVcsManager::new(url)),
        };
        ret.insert(VcsType::Git, manager);
    }

    if let Some(location) = config.bzr_location.as_ref() {
        let manager: Box<dyn VcsManager> = match local_path(location)? {
            Ok(path) => Box::new(LocalBzrVcsManager::new(path)),
            Err(url) => Box::new(RemoteBzrVcsManager::new(url)),
        };
        ret.insert(VcsType::Bzr, manager);
    }

    Ok(ret)
}
