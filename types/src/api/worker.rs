//! API for the worker to communicate with the runner.

use crate::vcs::VcsType;
use crate::{Campaign, CodebaseName, RunId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use url::Url;

/// Request body for the worker's `POST /terminate` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminateRequest {
    /// Run that should be terminated.
    pub log_id: RunId,
}

#[cfg(feature = "breezyshim")]
type RevisionId = breezyshim::RevisionId;
#[cfg(not(feature = "breezyshim"))]
type RevisionId = Vec<u8>;

/// Build metadata as produced by the worker.
#[derive(Debug, Serialize, Deserialize, Default, Clone, PartialEq, Eq)]
pub struct Metadata {
    /// The ID of the item in the runner's queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<u64>,
    /// Campaign name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub campaign: Option<Campaign>,
    /// Error code, if any. None for success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Description of the result.
    pub description: Option<String>,

    /// Start time of the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<chrono::DateTime<chrono::Utc>>,

    /// Finish time of the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_time: Option<chrono::DateTime<chrono::Utc>>,

    /// The command that was run.
    pub command: Option<Vec<String>>,

    /// Name of the codebase.
    pub codebase: Option<CodebaseName>,

    /// VCS Type
    pub vcs_type: Option<VcsType>,

    /// URL of the branch.
    pub branch_url: Option<Url>,

    /// Subpath of the branch.
    pub subpath: Option<String>,

    /// Revision ID of the base branch.
    pub main_branch_revision: Option<RevisionId>,

    /// Revision ID of the resulting branch.
    pub revision: Option<RevisionId>,

    /// Codemod result.
    pub codemod: Option<serde_json::Value>,

    /// Remotes.
    pub remotes: HashMap<String, Remote>,

    /// Whether the branch was refreshed, i.e. old resume branch was discarded.
    pub refreshed: Option<bool>,

    /// Value of the branch.
    pub value: Option<u64>,

    /// Target branch URL.
    pub target_branch_url: Option<Url>,

    /// Branches that were created.
    pub branches: Vec<(
        String,
        Option<String>,
        Option<RevisionId>,
        Option<RevisionId>,
    )>,

    /// Tags that were created.
    pub tags: Vec<(String, RevisionId)>,
    #[serde(skip_serializing_if = "Option::is_none")]

    /// Details about the target.
    pub target: Option<TargetDetails>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "details")]
    pub failure_details: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transient: Option<bool>,
}

impl Metadata {
    pub fn update(&mut self, failure: &WorkerFailure) {
        self.code = Some(failure.code.clone());
        self.description = Some(failure.description.clone());
        self.failure_details.clone_from(&failure.details);
        self.stage = Some(failure.stage.join("/"));
        self.transient = failure.transient;
    }

    pub fn add_branch(
        &mut self,
        function: String,
        name: String,
        base_revision: Option<RevisionId>,
        revision: Option<RevisionId>,
    ) {
        self.branches
            .push((function, Some(name), base_revision, revision));
    }

    pub fn add_tag(&mut self, name: String, revision: Option<RevisionId>) {
        self.tags.push((name, revision.unwrap()));
    }

    pub fn add_remote(&mut self, name: String, url: Url) {
        self.remotes.insert(name, Remote { url });
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Remote {
    pub url: Url,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone)]
pub struct WorkerFailure {
    pub code: String,
    pub description: String,
    pub details: Option<serde_json::Value>,
    pub stage: Vec<String>,
    pub transient: Option<bool>,
}

impl WorkerFailure {
    /// A failure without details whose transience is unknown.
    pub fn new(
        code: impl Into<String>,
        description: impl Into<String>,
        stage: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            code: code.into(),
            description: description.into(),
            details: None,
            stage: stage.into_iter().map(Into::into).collect(),
            transient: None,
        }
    }

    /// Record whether retrying the run may succeed.
    pub fn with_transient(mut self, transient: bool) -> Self {
        self.transient = Some(transient);
        self
    }

    /// Attach machine-readable details.
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// An `io-error` failure for an operation on a specific path.
    pub fn io_error(
        description: impl Into<String>,
        path: impl std::fmt::Display,
        err: impl std::fmt::Display,
        stage: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let err_str = err.to_string();
        Self::new(
            "io-error",
            format!("{}: {}", description.into(), err_str),
            stage,
        )
        .with_transient(true)
        .with_details(serde_json::json!({
            "path": path.to_string(),
            "error": err_str,
        }))
    }
}

impl std::fmt::Display for WorkerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.description)
    }
}

impl std::error::Error for WorkerFailure {}

/// Target build result reported by the worker in [`Metadata::target`].
///
/// Serialises on the wire as `{"name": "debian" | "generic", "details": ...}`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(tag = "name", content = "details", rename_all = "lowercase")]
pub enum TargetDetails {
    Debian(DebianTargetDetails),
    Generic(GenericTargetDetails),
}

/// Wire shape for `target.details` when `target.name == "generic"`.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct GenericTargetDetails {}

/// Wire shape for `target.details` when `target.name == "debian"`.
///
/// Shared between worker and runner via [`TargetDetails::Debian`]. Matches the
/// Python original `worker.debian.build.build()` which returns only
/// `{"lintian": <lintian_result>}` -- the per-package metadata (source name,
/// build version, distribution, changes-file list, binary packages) is
/// reconstructed at upload time by parsing the `.changes` files the worker
/// uploaded, not transmitted over the wire.
///
/// `lintian` is left as `serde_json::Value` because the lintian schema
/// (groups -> input_files -> hints) is owned by `janitor-worker`'s `lintian`
/// module and re-modelling it here would duplicate that maintenance burden.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct DebianTargetDetails {
    /// Source package name from the produced `.changes` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Source-package version from the produced `.changes` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
    /// Distribution the build targeted (`Distribution:` in the
    /// `.changes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_distribution: Option<String>,
    /// Names of the `.changes` files produced. Multi-arch builds
    /// produce one per arch; the runner indexes them all into
    /// `debian_build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_filenames: Option<Vec<String>>,
    /// Binary package names listed in the produced `.changes` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_packages: Option<Vec<String>>,
    /// Raw lintian output (the `LintianResult` from the worker's
    /// `lintian.rs`). `None` when the build never reached lintian
    /// -- e.g. the codemod stage failed before sbuild ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lintian: Option<serde_json::Value>,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Codemod {
    pub command: String,
    pub environment: HashMap<String, String>,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Build {
    pub target: String,
    #[cfg_attr(feature = "utoipa", schema(value_type = Object))]
    pub config: serde_json::Value,
    pub environment: HashMap<String, String>,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Branch {
    pub cached_url: Option<Url>,
    pub vcs_type: VcsType,

    // The URL for the branch. Note that this can be None for nascent branches.
    pub url: Option<Url>,

    /// Path inside of the branch
    #[cfg_attr(feature = "utoipa", schema(value_type = String))]
    pub subpath: std::path::PathBuf,

    /// Any additional branches that are colocated with this branch that should be checked out.
    pub additional_colocated_branches: Option<Vec<String>>,

    #[serde(rename = "default-empty")]
    pub default_empty: bool,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TargetRepository {
    pub url: Url,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ResumeBranch {
    #[cfg_attr(feature = "utoipa", schema(value_type = Object))]
    pub result: serde_json::Value,
    pub branch_url: Url,
    #[cfg_attr(feature = "utoipa", schema(value_type = Vec<Vec<Option<String>>>))]
    pub branches: Vec<(String, String, Option<RevisionId>, Option<RevisionId>)>,
}

#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Assignment {
    pub id: RunId,
    pub queue_id: u64,
    pub campaign: Campaign,
    pub codebase: CodebaseName,
    #[serde(rename = "force-build")]
    pub force_build: bool,
    pub branch: Branch,
    pub resume: Option<ResumeBranch>,
    pub target_repository: TargetRepository,
    #[serde(rename = "skip-setup-validation")]
    pub skip_setup_validation: bool,
    pub codemod: Codemod,
    /// Environment used for both the build and the codemod.
    pub env: HashMap<String, String>,
    pub build: Build,
}

#[derive(serde::Deserialize, serde::Serialize, Default)]
pub struct GenericBuildConfig {
    pub chroot: Option<String>,
    pub dep_server_url: Option<url::Url>,
}

#[cfg(feature = "debian")]
#[derive(serde::Deserialize, serde::Serialize, Debug, Default)]
pub struct LintianConfig {
    pub profile: Option<String>,
    #[serde(rename = "suppress-tags")]
    pub suppress_tags: Option<Vec<String>>,
}

#[cfg(feature = "debian")]
#[derive(serde::Deserialize, serde::Serialize, Debug, Default)]
pub struct DebianBuildConfig {
    #[serde(rename = "build-distribution")]
    pub build_distribution: Option<String>,
    #[serde(rename = "build-command")]
    pub build_command: Option<String>,
    #[serde(rename = "build-suffix")]
    pub build_suffix: Option<String>,
    #[serde(rename = "last-build-version")]
    pub last_build_version: Option<debversion::Version>,
    pub chroot: Option<String>,
    // Campaigns that ship no `lintian:` block (e.g. multiarch-fixes,
    // some fresh-* configs) would otherwise fail deserialisation with
    // "missing field `lintian`" before the run could start.
    #[serde(default)]
    pub lintian: LintianConfig,
    #[serde(rename = "base-apt-repository")]
    pub apt_repository: Option<String>,
    #[serde(rename = "base-apt-repository-signed-by")]
    pub apt_repository_key: Option<String>,
    #[serde(rename = "build-extra-repositories")]
    pub extra_repositories: Option<Vec<String>>,
    #[serde(rename = "dep_server_url")]
    pub dep_server_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metadata_default() {
        let m = Metadata::default();
        assert_eq!(m.code, None);
        assert_eq!(m.description, None);
        assert_eq!(m.branches.len(), 0);
        assert_eq!(m.tags.len(), 0);
        assert_eq!(m.remotes.len(), 0);
    }

    #[test]
    fn test_metadata_update_from_failure() {
        let mut m = Metadata::default();
        let failure = WorkerFailure {
            code: "build-failed".to_string(),
            description: "compilation error".to_string(),
            details: Some(serde_json::json!({"file": "main.rs"})),
            stage: vec!["build".to_string(), "compile".to_string()],
            transient: Some(false),
        };
        m.update(&failure);
        assert_eq!(m.code, Some("build-failed".to_string()));
        assert_eq!(m.description, Some("compilation error".to_string()));
        assert_eq!(
            m.failure_details,
            Some(serde_json::json!({"file": "main.rs"}))
        );
        assert_eq!(m.stage, Some("build/compile".to_string()));
        assert_eq!(m.transient, Some(false));
    }

    #[test]
    fn test_metadata_add_branch() {
        let mut m = Metadata::default();
        m.add_branch(
            "main".to_string(),
            "lintian-fixes".to_string(),
            Some(RevisionId::from(b"base-rev".to_vec())),
            Some(RevisionId::from(b"new-rev".to_vec())),
        );
        assert_eq!(m.branches.len(), 1);
        assert_eq!(m.branches[0].0, "main");
        assert_eq!(m.branches[0].1, Some("lintian-fixes".to_string()));
        assert_eq!(
            m.branches[0].2,
            Some(RevisionId::from(b"base-rev".to_vec()))
        );
        assert_eq!(m.branches[0].3, Some(RevisionId::from(b"new-rev".to_vec())));
    }

    #[test]
    fn test_metadata_add_remote() {
        let mut m = Metadata::default();
        m.add_remote(
            "origin".to_string(),
            Url::parse("https://salsa.debian.org/foo/bar").unwrap(),
        );
        assert_eq!(m.remotes.len(), 1);
        assert_eq!(
            m.remotes["origin"].url,
            Url::parse("https://salsa.debian.org/foo/bar").unwrap()
        );
    }

    #[test]
    fn test_metadata_serde_roundtrip() {
        let mut m = Metadata::default();
        m.campaign = Some(Campaign::new("lintian-fixes").unwrap());
        m.code = Some("success".to_string());
        m.vcs_type = Some(VcsType::Git);
        m.branch_url = Some(Url::parse("https://salsa.debian.org/foo/bar").unwrap());

        let json = serde_json::to_string(&m).unwrap();
        let roundtripped: Metadata = serde_json::from_str(&json).unwrap();
        assert_eq!(
            roundtripped.campaign,
            Some(Campaign::new("lintian-fixes").unwrap())
        );
        assert_eq!(roundtripped.code, Some("success".to_string()));
        assert_eq!(roundtripped.vcs_type, Some(VcsType::Git));
    }

    #[test]
    fn test_worker_failure_display() {
        let f = WorkerFailure {
            code: "build-failed".to_string(),
            description: "compilation error".to_string(),
            details: None,
            stage: vec!["build".to_string()],
            transient: None,
        };
        assert_eq!(f.to_string(), "build-failed: compilation error");
    }

    #[test]
    fn test_worker_failure_serde_roundtrip() {
        let f = WorkerFailure {
            code: "command-not-found".to_string(),
            description: "Command foo not found".to_string(),
            details: Some(serde_json::json!({"command": "foo"})),
            stage: vec!["codemod".to_string()],
            transient: Some(true),
        };
        let json = serde_json::to_string(&f).unwrap();
        let roundtripped: WorkerFailure = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtripped, f);
    }

    #[test]
    fn test_target_details_serde() {
        let debian = TargetDetails::Debian(DebianTargetDetails {
            build_distribution: Some("unstable".to_string()),
            lintian: Some(serde_json::json!({"groups": []})),
            ..Default::default()
        });
        let value = serde_json::to_value(&debian).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "name": "debian",
                "details": {
                    "build_distribution": "unstable",
                    "lintian": {"groups": []},
                },
            })
        );
        assert_eq!(
            serde_json::from_value::<TargetDetails>(value).unwrap(),
            debian
        );

        let generic = TargetDetails::Generic(GenericTargetDetails::default());
        let value = serde_json::to_value(&generic).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "name": "generic",
                "details": {},
            })
        );
        assert_eq!(
            serde_json::from_value::<TargetDetails>(value).unwrap(),
            generic
        );

        let unknown = serde_json::json!({
            "name": "unknown",
            "details": {},
        });
        assert!(serde_json::from_value::<TargetDetails>(unknown).is_err());
    }

    #[test]
    fn test_generic_build_config_default() {
        let config = GenericBuildConfig::default();
        assert_eq!(config.chroot, None);
        assert_eq!(config.dep_server_url, None);
    }

    #[test]
    fn test_generic_build_config_serde() {
        let json = r#"{"chroot": "unstable-amd64-sbuild"}"#;
        let config: GenericBuildConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.chroot, Some("unstable-amd64-sbuild".to_string()));
        assert_eq!(config.dep_server_url, None);
    }

    #[test]
    fn test_assignment_serde() {
        let json = r#"{
            "id": "assign-1",
            "queue_id": 42,
            "campaign": "lintian-fixes",
            "codebase": "mycodebase",
            "force-build": false,
            "branch": {
                "cached_url": null,
                "vcs_type": "git",
                "url": "https://salsa.debian.org/foo/bar",
                "subpath": ".",
                "additional_colocated_branches": null,
                "default-empty": false
            },
            "resume": null,
            "target_repository": {
                "url": "https://vcs.example.com/git/mycodebase"
            },
            "skip-setup-validation": false,
            "codemod": {
                "command": "lintian-brush",
                "environment": {}
            },
            "env": {},
            "build": {
                "target": "debian",
                "config": {},
                "environment": {}
            }
        }"#;
        let assignment: Assignment = serde_json::from_str(json).unwrap();
        assert_eq!(assignment.id, "assign-1");
        assert_eq!(assignment.queue_id, 42);
        assert_eq!(assignment.campaign, "lintian-fixes");
        assert_eq!(assignment.codebase, "mycodebase");
        assert_eq!(assignment.force_build, false);
        assert_eq!(assignment.skip_setup_validation, false);
        assert_eq!(assignment.branch.vcs_type, VcsType::Git);
        assert!(assignment.resume.is_none());
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_debian_build_config_lintian_missing() {
        let json = r#"{
            "build-distribution": "unstable",
            "chroot": "unstable-amd64-sbuild"
        }"#;
        let cfg: DebianBuildConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.build_distribution.as_deref(), Some("unstable"));
        assert_eq!(cfg.lintian.profile, None);
        assert_eq!(cfg.lintian.suppress_tags, None);
    }

    #[cfg(feature = "debian")]
    #[test]
    fn test_debian_build_config_lintian_present() {
        let json = r#"{
            "lintian": {
                "profile": "debian",
                "suppress-tags": ["malformed-debian-changelog-version"]
            }
        }"#;
        let cfg: DebianBuildConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.lintian.profile.as_deref(), Some("debian"));
        assert_eq!(
            cfg.lintian.suppress_tags.as_deref(),
            Some(&["malformed-debian-changelog-version".to_string()][..])
        );
    }
}
