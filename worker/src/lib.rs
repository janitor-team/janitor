use breezyshim::branch::Branch;
use breezyshim::controldir::ControlDirFormat;
use breezyshim::error::Error as BrzError;
use breezyshim::transport::Transport;
use breezyshim::tree::{MutableTree, WorkingTree};
use breezyshim::workingtree::PyWorkingTree;
pub use breezyshim::RevisionId;
use reqwest::header::{HeaderMap, HeaderValue};
use std::collections::HashMap;

use dns_lookup::{getaddrinfo, LookupErrorKind};
use tokio_util::sync::CancellationToken;

use janitor_types::api::worker::{Metadata, TargetDetails, WorkerFailure};
use janitor_types::VcsType;
use janitor_types::{Campaign, CodebaseName, RunId};

use url::Url;

pub const DEFAULT_USER_AGENT: &str = concat!("janitor/worker (", env!("CARGO_PKG_VERSION"), ")");

pub mod client;

#[cfg(feature = "debian")]
pub mod debian;

pub mod generic;

pub mod vcs;

pub mod web;

mod tee;

#[derive(Clone, Default)]
pub struct AppState {
    pub output_directory: Option<std::path::PathBuf>,
    pub assignment: Option<janitor_types::api::worker::Assignment>,
    pub metadata: Option<Metadata>,
    pub kill: Option<CancellationToken>,
}

pub fn is_gce_instance() -> std::io::Result<bool> {
    match getaddrinfo(Some("metadata.google.internal"), None, None) {
        Ok(_) => Ok(true),
        Err(e) => match e.kind() {
            LookupErrorKind::NoName | LookupErrorKind::NoData => Ok(false),
            LookupErrorKind::System => Err(e.into()),
            _ => {
                log::warn!("Unable to detect whether we are on GCE: {}", e);
                Ok(false)
            }
        },
    }
}

pub async fn gce_external_ip() -> Result<Option<String>, reqwest_middleware::Error> {
    let url = "http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/0/external-ip";
    let mut headers = HeaderMap::new();
    headers.insert("Metadata-Flavor", HeaderValue::from_static("Google"));

    let client = janitor::http::client();
    let resp = client.get(url).headers(headers).send().await?;

    match resp.status().as_u16() {
        200 => Ok(Some(resp.text().await?)),
        404 => Ok(None),
        _ => panic!("Unexpected response status: {}", resp.status()),
    }
}

#[derive(Debug)]
pub enum DpkgArchitectureError {
    MissingCommand,
    Other(String),
}

impl std::fmt::Display for DpkgArchitectureError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            DpkgArchitectureError::MissingCommand => write!(
                f,
                "dpkg-architecture command not found; is dpkg-dev installed?"
            ),
            DpkgArchitectureError::Other(ref e) => write!(f, "{}", e),
        }
    }
}

/// Get the architecture dpkg is building for
pub fn get_build_arch() -> Result<String, DpkgArchitectureError> {
    let output = std::process::Command::new("dpkg-architecture")
        .arg("-qDEB_BUILD_ARCH")
        .output();

    let output = match output {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(DpkgArchitectureError::MissingCommand);
        }
        Err(e) => {
            return Err(DpkgArchitectureError::Other(format!(
                "Error running dpkg-architecture: {}",
                e
            )));
        }
    };

    String::from_utf8(output.stdout)
        .map_err(|e| DpkgArchitectureError::Other(format!("Invalid UTF-8 output: {}", e)))
        .map(|s| s.trim().to_owned())
}

/// Map an ognibuild session error to a worker failure.
pub fn session_failure(e: ognibuild::session::Error, stage: &[&str]) -> WorkerFailure {
    use ognibuild::session::{Error, ImageError};
    let stage = stage.iter().copied();
    match e {
        Error::SetupFailure(msg, output) => WorkerFailure::new(
            "session-setup-failure",
            format!("Error setting up session: {}", msg),
            stage,
        )
        .with_transient(true)
        .with_details(serde_json::json!({"output": output})),
        Error::IoError(e) => {
            WorkerFailure::new("session-io-error", e.to_string(), stage).with_transient(false)
        }
        Error::CalledProcessError(status) => {
            WorkerFailure::new("session-process-error", status.to_string(), stage)
                .with_transient(false)
        }
        Error::ImageError(e) => {
            let transient = matches!(e, ImageError::DownloadFailed { .. });
            WorkerFailure::new("session-image-error", e.to_string(), stage)
                .with_transient(transient)
        }
        e @ Error::MissingBinary { .. } => {
            WorkerFailure::new("session-missing-binary", e.to_string(), stage).with_transient(false)
        }
    }
}

/// Parse a build configuration, failing the run in `stage` if it is
/// malformed.
pub(crate) fn parse_build_config<T: serde::de::DeserializeOwned>(
    config: &serde_json::Value,
    stage: &str,
) -> Result<T, WorkerFailure> {
    serde_json::from_value(config.clone()).map_err(|e| {
        WorkerFailure::new(
            "build-config-parse-failure",
            format!("Failed to parse config: {}", e),
            [stage],
        )
        .with_transient(false)
    })
}

/// Convert a failure reported by a codemod script itself.
pub(crate) fn detailed_codemod_failure(
    result_code: String,
    description: Option<String>,
    stage: Option<Vec<String>>,
    details: Option<serde_json::Value>,
) -> WorkerFailure {
    let mut failure = WorkerFailure::new(
        result_code,
        description.unwrap_or_else(|| "Codemod failed".to_string()),
        std::iter::once("codemod".to_string()).chain(stage.into_iter().flatten()),
    );
    failure.details = details;
    failure
}

fn killed_failure(stage: Vec<String>) -> WorkerFailure {
    WorkerFailure::new("killed", "Run was manually terminated", stage).with_transient(false)
}

/// Send SIGTERM to the worker's process group, which holds the codemod or build.
fn terminate_process_group() -> nix::Result<()> {
    use nix::sys::signal::{killpg, sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
    let ignore = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    // SAFETY: SIG_IGN installs no handler, and the old action is put back unchanged.
    let previous = unsafe { sigaction(Signal::SIGTERM, &ignore) }?;
    let result = killpg(nix::unistd::Pid::from_raw(0), Signal::SIGTERM);
    unsafe { sigaction(Signal::SIGTERM, &previous) }?;
    result
}

pub fn convert_codemod_script_failed(i: i32, command: &str) -> WorkerFailure {
    match i {
        127 => WorkerFailure::new(
            "command-not-found",
            format!("Command {} not found", command),
            ["codemod"],
        ),
        137 => WorkerFailure::new("killed", "Process was killed (by OOM killer?)", ["codemod"]),
        _ => WorkerFailure::new(
            "command-failed",
            format!("Script {} failed to run with code {}", command, i),
            ["codemod"],
        ),
    }
}

fn split_codemod_command(command: &str) -> Result<Vec<String>, WorkerFailure> {
    shlex::split(command).ok_or_else(|| WorkerFailure {
        code: "invalid-command-syntax".to_string(),
        description: format!("Invalid command syntax: {}", command),
        details: None,
        stage: vec!["codemod".to_string()],
        transient: Some(false),
    })
}

type BuildConfig = serde_json::Value;
type ValidateConfig = serde_json::Value;

/// A build target
pub trait Target {
    fn name(&self) -> String;

    fn build(
        &self,
        local_tree: &breezyshim::workingtree::GenericWorkingTree,
        subpath: &std::path::Path,
        output_directory: &std::path::Path,
        config: &BuildConfig,
    ) -> Result<serde_json::Value, WorkerFailure>;

    fn validate(
        &self,
        local_tree: &breezyshim::workingtree::GenericWorkingTree,
        subpath: &std::path::Path,
        config: &ValidateConfig,
    ) -> Result<(), WorkerFailure>;

    fn make_changes(
        &self,
        local_tree: &breezyshim::workingtree::GenericWorkingTree,
        subpath: &std::path::Path,
        argv: &[&str],
        log_directory: &std::path::Path,
        resume_metadata: Option<&serde_json::Value>,
    ) -> Result<Box<dyn silver_platter::CodemodResult>, WorkerFailure>;
}

pub fn run_worker(
    codebase: &CodebaseName,
    campaign: &Campaign,
    main_branch_url: Option<&url::Url>,
    run_id: &RunId,
    build_config: &serde_json::Value,
    env: HashMap<String, String>,
    command: &str,
    output_directory: &std::path::Path,
    metadata: &mut Metadata,
    target_repo_url: &Url,
    vendor: &str,
    target: &str,
    vcs_type: Option<VcsType>,
    subpath: &std::path::Path,
    resume_branch_url: Option<&Url>,
    cached_branch_url: Option<&Url>,
    mut resume_codemod_result: Option<&serde_json::Value>,
    resume_branches: Option<Vec<(&str, &str, Option<RevisionId>, Option<RevisionId>)>>,
    possible_transports: &mut Option<Vec<Transport>>,
    force_build: Option<bool>,
    tee: Option<bool>,
    additional_colocated_branches: Option<HashMap<String, String>>,
    skip_setup_validation: Option<bool>,
    default_empty: Option<bool>,
    kill: &CancellationToken,
) -> Result<(), WorkerFailure> {
    let force_build = force_build.unwrap_or(false);
    let tee = tee.unwrap_or(false);
    let skip_setup_validation = skip_setup_validation.unwrap_or(false);
    let worker_log_path = output_directory.join("worker.log");
    log::debug!("Writing worker log to {}", worker_log_path.display());
    let copy_output = crate::tee::CopyOutput::new(&worker_log_path, tee).map_err(|e| {
        WorkerFailure::new(
            "worker-log-creation-failed",
            format!(
                "Failed to create worker log file at {}: {}",
                worker_log_path.display(),
                e
            ),
            ["setup"],
        )
    })?;
    let argv = split_codemod_command(command)?;
    let command = argv.iter().map(|s| s.as_str()).collect::<Vec<_>>();
    metadata.command = Some(command.iter().map(|s| s.to_string()).collect());
    metadata.codebase = Some(codebase.clone());

    let build_target: Box<dyn Target> = match target {
        "debian" => Box::new(crate::debian::DebianTarget::new(env)),
        "generic" => Box::new(crate::generic::GenericTarget::new(env)),
        n => {
            return Err(WorkerFailure::new(
                "target-unsupported",
                format!("The target {} is not supported", n),
                ["setup"],
            )
            .with_transient(false));
        }
    };

    let main_branch: Option<breezyshim::branch::GenericBranch>;
    let empty_format: Option<ControlDirFormat>;

    if let Some(main_branch_url) = main_branch_url {
        log::info!("Opening branch at {}", main_branch_url);
        main_branch = match janitor::vcs::open_branch_ext(
            main_branch_url,
            possible_transports.as_mut(),
            None,
        ) {
            Ok(b) => Some(b),
            Err(janitor::vcs::BranchOpenFailure {
                ref code,
                description,
                retry_after,
            }) => {
                // Surface the underlying breezy/transport error to
                // worker.log so the per-run page shows *why* the
                // open failed, not just the WorkerFailure code.
                log::error!(
                    "Failed to open branch {}: {} ({})",
                    main_branch_url,
                    description,
                    code
                );
                return Err(WorkerFailure::new(code.clone(), description, ["setup"])
                    .with_transient(code.contains("temporarily"))
                    .with_details(serde_json::json!({
                        "url": main_branch_url,
                        "retry_after": retry_after.map(|r| r.num_seconds()),
                    })));
            }
        };
        let branch_ref = main_branch.as_ref().ok_or_else(|| WorkerFailure {
            code: "main-branch-missing".to_owned(),
            description: "Main branch reference is missing".to_string(),
            details: None,
            transient: None,
            stage: vec!["setup".to_owned()],
        })?;
        metadata.branch_url = Some(branch_ref.get_user_url());
        metadata.vcs_type = Some(janitor::vcs::get_branch_vcs_type(branch_ref).map_err(|e| {
            WorkerFailure::new(
                "vcs-type-unsupported",
                format!("Unable to determine VCS type: {}", e),
                ["setup"],
            )
            .with_transient(false)
        })?);
        metadata.subpath = Some(subpath.to_string_lossy().to_string());
        empty_format = None;
    } else {
        let vcs_type = vcs_type.expect("vcs_type is required when main_branch_url is not given");
        main_branch = None;
        metadata.branch_url = None;
        metadata.vcs_type = Some(vcs_type);
        metadata.subpath = Some("".to_string());
        empty_format = if let Some(f) =
            breezyshim::controldir::FORMAT_REGISTRY.make_controldir(&vcs_type.to_string())
        {
            Some(f)
        } else {
            return Err(WorkerFailure::new(
                "vcs-type-unsupported",
                format!("Unable to find format for vcs type {}", vcs_type),
                ["setup"],
            )
            .with_transient(false)
            .with_details(serde_json::json!({"vcs_type": vcs_type})));
        };
    }

    let cached_branch = if let Some(cached_branch_url) = cached_branch_url {
        let probers =
            silver_platter::probers::select_probers(vcs_type.map(|v| v.to_string()).as_deref());
        match silver_platter::vcs::open_branch(
            cached_branch_url,
            possible_transports.as_mut(),
            Some(
                probers
                    .iter()
                    .map(|p| p.as_ref())
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
            None,
        ) {
            Ok(b) => {
                let display = silver_platter::vcs::full_branch_url(&b);
                log::info!("Using cached branch {}", display);
                Some(b)
            }
            Err(silver_platter::vcs::BranchOpenError::Missing { url, description }) => {
                log::info!("Cached branch URL {} missing: {}", url, description);
                None
            }
            Err(
                silver_platter::vcs::BranchOpenError::Unavailable { url, description }
                | silver_platter::vcs::BranchOpenError::TemporarilyUnavailable { url, description },
            ) => {
                log::info!("Cached branch URL {} unavailable: {}", url, description);
                None
            }
            Err(
                silver_platter::vcs::BranchOpenError::Unsupported { .. }
                | silver_platter::vcs::BranchOpenError::Other(..)
                | silver_platter::vcs::BranchOpenError::RateLimited { .. },
            ) => {
                log::info!("Error accessing cached branch URL {}", cached_branch_url);
                None
            }
        }
    } else {
        None
    };

    let resume_branch = if let Some(resume_branch_url) = resume_branch_url {
        log::info!("Using resume branch: {}", resume_branch_url);
        let probers =
            silver_platter::probers::select_probers(vcs_type.map(|v| v.to_string()).as_deref());
        match silver_platter::vcs::open_branch(
            resume_branch_url,
            possible_transports.as_mut(),
            Some(
                probers
                    .iter()
                    .map(|p| p.as_ref())
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
            None,
        ) {
            Err(silver_platter::vcs::BranchOpenError::TemporarilyUnavailable {
                url,
                description,
            }) => {
                log::info!(
                    "Resume branch URL {} temporarily unavailable: {}",
                    url,
                    description
                );
                return Err(WorkerFailure::new(
                    "worker-resume-branch-temporarily-unavailable",
                    description,
                    ["setup"],
                )
                .with_transient(true)
                .with_details(serde_json::json!({
                    "url": url,
                })));
            }
            Err(silver_platter::vcs::BranchOpenError::RateLimited {
                url,
                description,
                retry_after,
            }) => {
                log::info!("Resume branch URL {} rate limited: {}", url, description);
                return Err(WorkerFailure::new(
                    "worker-resume-branch-rate-limited",
                    description,
                    ["setup"],
                )
                .with_transient(true)
                .with_details(serde_json::json!({
                    "url": url,
                    "retry_after": retry_after,
                })));
            }
            Err(silver_platter::vcs::BranchOpenError::Unavailable { url, description }) => {
                log::info!("Resume branch URL {} unavailable: {}", url, description);
                return Err(WorkerFailure::new(
                    "worker-resume-branch-unavailable",
                    description,
                    ["setup"],
                )
                .with_transient(false)
                .with_details(serde_json::json!({
                    "url": url
                })));
            }
            Err(silver_platter::vcs::BranchOpenError::Missing { url, description }) => {
                log::info!("Resume branch URL {} missing: {}", url, description);
                return Err(WorkerFailure::new(
                    "worker-resume-branch-missing",
                    description,
                    ["setup"],
                )
                .with_transient(false)
                .with_details(serde_json::json!({
                    "url": url
                })));
            }
            Err(silver_platter::vcs::BranchOpenError::Unsupported { .. }) => {
                return Err(WorkerFailure::new(
                    "worker-resume-branch-unsupported",
                    "Unsupported resume branch URL",
                    ["setup"],
                )
                .with_transient(false));
            }
            Err(silver_platter::vcs::BranchOpenError::Other(..)) => {
                return Err(WorkerFailure::new(
                    "worker-resume-branch-error",
                    "Error opening resume branch",
                    ["setup"],
                )
                .with_transient(false));
            }
            Ok(b) => Some(b),
        }
    } else {
        None
    };

    let mut roles: HashMap<String, String> =
        additional_colocated_branches.clone().unwrap_or_default();

    if let Some(main_branch) = main_branch.as_ref() {
        match main_branch.name() {
            Some(name) => {
                roles.insert(name, "main".to_string());
            }
            None => {
                log::warn!("Branch name is None, using empty string");
                roles.insert("".to_string(), "main".to_string());
            }
        }
    } else {
        roles.insert("".to_string(), "main".to_string());
    }

    let directory_name = codebase.to_string();

    let mut ws_builder = silver_platter::workspace::Workspace::builder();
    if let Some(main_branch) = main_branch {
        ws_builder = ws_builder.main_branch(main_branch);
    }

    if let Some(resume_branch) = resume_branch {
        ws_builder = ws_builder.resume_branch(resume_branch);
    }

    if let Some(cached_branch) = cached_branch {
        ws_builder = ws_builder.cached_branch(cached_branch);
    }

    let ws_path = output_directory.join(directory_name);
    log::debug!("Workspace path: {}", ws_path.display());
    ws_builder = ws_builder.path(ws_path);
    if let Some(additional_colocated_branches) = additional_colocated_branches.as_ref() {
        ws_builder =
            ws_builder.additional_colocated_branches(additional_colocated_branches.clone());
    }
    if let Some(empty_format) = empty_format {
        ws_builder = ws_builder.format(&empty_format);
    }
    if let Some(resume_branches) = resume_branches.as_ref() {
        ws_builder = ws_builder.resume_branch_additional_colocated_branches(
            resume_branches
                .iter()
                .filter_map(|(role, name, _, _)| {
                    if role != &"main" {
                        Some((name.to_string(), role.to_string()))
                    } else {
                        None
                    }
                })
                .collect(),
        );
    }

    let ws = match ws_builder.build() {
        Ok(ws) => ws,
        Err(silver_platter::workspace::Error::BrzError(e @ BrzError::IncompleteRead(..))) => {
            return Err(
                WorkerFailure::new("incomplete-read", e.to_string(), ["setup", "clone"])
                    .with_transient(true),
            );
        }
        Err(silver_platter::workspace::Error::BrzError(BrzError::MalformedTransform(msg))) => {
            return Err(WorkerFailure::new(
                "malformed-transform",
                format!("Malformed transform: {:?}", msg),
                ["setup", "clone"],
            )
            .with_transient(false));
        }
        Err(silver_platter::workspace::Error::BrzError(
            e @ BrzError::TransformRenameFailed(..),
        )) => {
            return Err(WorkerFailure::new(
                "transform-rename-failed",
                e.to_string(),
                ["setup", "clone"],
            )
            .with_transient(false));
        }
        Err(silver_platter::workspace::Error::BrzError(e @ BrzError::ImmortalLimbo(..))) => {
            return Err(WorkerFailure::new(
                "transform-immortal-limbo",
                e.to_string(),
                ["setup", "clone"],
            )
            .with_transient(false));
        }
        Err(silver_platter::workspace::Error::BrzError(BrzError::UnexpectedHttpStatus {
            url,
            code,
            extra,
            headers,
        })) => {
            if code == 502 {
                return Err(WorkerFailure::new(
                    "bad-gateway",
                    if let Some(ref extra) = extra {
                        format!("Bad gateway from {}: {}", url, extra)
                    } else {
                        format!("Bad gateway from {}", url)
                    },
                    ["setup", "clone"],
                )
                .with_transient(true));
            } else {
                return Err(WorkerFailure::new(
                    format!("http-{}", code),
                    if let Some(ref extra) = extra {
                        format!(
                            "Unexpected HTTP status code {} from {}: {}",
                            code, url, extra
                        )
                    } else {
                        format!("Unexpected HTTP status code {} from {}", code, url)
                    },
                    ["setup", "clone"],
                )
                .with_details(serde_json::json!({
                    "status-code": code,
                    "url": url,
                    "extra": extra,
                    "headers": headers,
                })));
            }
        }
        Err(silver_platter::workspace::Error::BrzError(BrzError::TransportError(msg))) => {
            if msg.contains("No space left on device") {
                return Err(
                    WorkerFailure::new("no-space-on-device", msg, ["setup", "clone"])
                        .with_transient(true),
                );
            }
            if msg.contains("Too many open files") {
                return Err(
                    WorkerFailure::new("too-many-open-files", msg, ["setup", "clone"])
                        .with_transient(true),
                );
            }
            if msg.contains("Temporary failure in name resolution") {
                return Err(WorkerFailure::new(
                    "temporary-transport-error",
                    msg,
                    ["setup", "clone"],
                )
                .with_transient(true));
            }
            return Err(
                WorkerFailure::new("transport-error", msg, ["setup", "clone"])
                    .with_transient(false),
            );
        }
        Err(silver_platter::workspace::Error::BrzError(BrzError::RemoteGitError(ref msg))) => {
            return Err(
                WorkerFailure::new("git-error", msg.clone(), ["setup", "clone"])
                    .with_transient(false),
            );
        }
        Err(silver_platter::workspace::Error::BrzError(e @ BrzError::Timeout)) => {
            return Err(
                WorkerFailure::new("timeout", e.to_string(), ["setup", "clone"])
                    .with_transient(true),
            );
        }
        Err(silver_platter::workspace::Error::BrzError(BrzError::MissingNestedTree(ref msg))) => {
            return Err(WorkerFailure::new(
                "requires-nested-tree-support",
                msg.display().to_string(),
                ["setup", "clone"],
            )
            .with_transient(false));
        }
        Err(e) => {
            return Err(
                WorkerFailure::new("unexpected-error", e.to_string(), ["setup", "clone"])
                    .with_transient(false),
            );
        }
    };

    log::info!("Workspace ready - starting.");

    let has_changes = ws.local_tree().has_changes().map_err(|e| {
        WorkerFailure::new(
            "tree-check-failed",
            format!("Failed to check for changes in tree: {}", e),
            ["setup"],
        )
        .with_transient(false)
    })?;
    if has_changes {
        return Err(WorkerFailure::new(
            "unexpected-changes-in-tree",
            "The working tree has unexpected changes after initial clone",
            ["setup", "clone"],
        )
        .with_transient(false));
    }

    if !skip_setup_validation {
        build_target.validate(ws.local_tree(), subpath, build_config)?;
    }

    metadata.revision = Some(if let Some(main_branch) = ws.main_branch() {
        main_branch.last_revision()
    } else {
        breezyshim::RevisionId::null()
    });
    metadata.main_branch_revision = metadata.revision.clone();

    metadata.codemod = Some(serde_json::Value::Null);

    if ws.resume_branch().is_none() {
        // If the resume branch was discarded for whatever reason, then we
        // don't need to pass in the codemod result.
        resume_codemod_result = None;
    }

    if let Some(main_branch) = ws.main_branch() {
        metadata.add_remote("origin".to_string(), main_branch.get_user_url());
    }

    if kill.is_cancelled() {
        return Err(killed_failure(vec!["codemod".to_owned()]));
    }

    let r = build_target.make_changes(
        ws.local_tree(),
        subpath,
        &command,
        output_directory,
        resume_codemod_result,
    );
    metadata.revision = Some(ws.local_tree().branch().last_revision());

    let changer_result = match r {
        Ok(r) => {
            if !ws.any_branch_changes() {
                return Err(
                    WorkerFailure::new("nothing-to-do", "Nothing to do.", ["codemod"])
                        .with_transient(false),
                );
            }
            r
        }
        Err(
            ref e @ WorkerFailure {
                ref code,
                ref description,
                ..
            },
        ) if code.as_str() == "nothing-to-do" => {
            if ws.changes_since_main() {
                // This should only ever happen if we were resuming
                assert!(
                    ws.resume_branch().is_some(),
                    "Found existing changes despite not having resumed. Mainline: {}, local: {}",
                    ws.main_branch().unwrap().last_revision(),
                    ws.local_tree().branch().last_revision()
                );
                return Err(WorkerFailure::new(
                    "nothing-new-to-do",
                    description.clone(),
                    ["codemod"],
                )
                .with_transient(false));
            } else if force_build {
                Box::new(silver_platter::codemod::CommandResult {
                    description: Some("No change build".to_owned()),
                    context: None,
                    tags: Vec::new(),
                    value: Some(0),
                    old_revision: ws.local_tree().last_revision().unwrap(),
                    new_revision: ws.local_tree().last_revision().unwrap(),
                    title: None,
                    commit_message: None,
                    serialized_context: None,
                    target_branch_url: None,
                })
            } else {
                return Err(e.clone());
            }
        }
        Err(e) => return Err(e),
    };

    metadata.refreshed = Some(ws.refreshed());
    metadata.value = changer_result.value().map(|i| i as u64);
    metadata.codemod = Some(changer_result.context());
    metadata.target_branch_url = changer_result.target_branch_url();
    metadata.description = changer_result.description();

    let mut result_branches = vec![];
    for (name, base_revision, revision) in ws.changed_branches() {
        let role = match roles.get(&name) {
            Some(role) => role,
            None => {
                log::warn!("Unable to find role for branch {}", name);
                continue;
            }
        };
        if base_revision == revision {
            continue;
        }
        result_branches.push((role.clone(), name, base_revision, revision));
    }

    let result_branch_roles = result_branches
        .iter()
        .map(|(role, _, _, _)| role)
        .collect::<Vec<_>>();
    assert_eq!(
        result_branch_roles.len(),
        result_branch_roles
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        "Duplicate result branches: {:?}",
        result_branches
    );

    let actual_vcs_type =
        janitor::vcs::get_branch_vcs_type(&ws.local_tree().branch()).map_err(|e| {
            WorkerFailure::new(
                "vcs-type-unsupported",
                format!("Unable to determine VCS type: {}", e),
                ["result-push"],
            )
            .with_transient(false)
        })?;

    let vcs_type = match vcs_type {
        None => actual_vcs_type,
        Some(expected) if expected == actual_vcs_type => expected,
        Some(expected) => {
            return Err(WorkerFailure::new(
                "vcs-type-mismatch",
                format!("Expected VCS {}, got {}", expected, actual_vcs_type),
                ["result-push"],
            )
            .with_transient(false));
        }
    };

    crate::vcs::import_branches(
        vcs_type,
        target_repo_url,
        &ws.local_tree().branch(),
        campaign,
        run_id,
        &result_branches,
        changer_result.tags(),
        false,
        possible_transports,
    )
    .map_err(|e| push_error_to_worker_failure(e, vec!["result-push".to_string()]))?;

    for (f, n, br, r) in result_branches.iter() {
        metadata.add_branch(f.to_string(), n.to_string(), br.clone(), r.clone());
    }
    for (n, r) in changer_result.tags().iter() {
        metadata.add_tag(n.to_string(), r.clone());
    }

    let should_build = if force_build {
        true
    } else {
        result_branches
            .iter()
            .any(|(role, _name, _br, _r)| role == "main")
    };

    let target_details = if should_build {
        if kill.is_cancelled() {
            return Err(killed_failure(vec!["build".to_owned()]));
        }
        build_target.build(ws.local_tree(), subpath, output_directory, build_config)?
    } else {
        serde_json::Value::Null
    };

    metadata.target = Some(TargetDetails {
        name: build_target.name(),
        details: target_details,
    });

    log::info!("Pushing result branch to {}", target_repo_url);

    crate::vcs::import_branches(
        vcs_type,
        target_repo_url,
        &ws.local_tree().branch(),
        campaign,
        run_id,
        &result_branches,
        changer_result.tags(),
        true,
        possible_transports,
    )
    .map_err(|e| push_error_to_worker_failure(e, vec!["result-sym".to_owned()]))?;

    if let Some(cached_branch_url) = cached_branch_url.as_ref() {
        // TODO(jelmer): integrate into import_branches_git / import_branches_bzr
        log::info!("Pushing packaging branch cache to {}", cached_branch_url);

        let vendor = vendor.to_string();

        let tag_selector = move |tag_name: String| -> bool {
            tag_name.starts_with(&format!("{}/", vendor)) || tag_name.starts_with("upstream/")
        };

        if let Some(main_branch) = ws.main_branch() {
            match sort_cache_push_error(crate::vcs::push_branch(
                &ws.local_tree().branch(),
                cached_branch_url,
                Some(vcs_type),
                true,
                Some(main_branch.last_revision()),
                Some(Box::new(tag_selector)),
                possible_transports,
            )) {
                None => {
                    log::info!("Pushed packaging branch cache to {}", cached_branch_url);
                }
                Some(backoff::Error::Transient { err, .. }) => {
                    log::warn!("unable to push to cache URL {}: {}", cached_branch_url, err);
                }
                Some(backoff::Error::Permanent(err)) => {
                    return Err(push_error_to_worker_failure(
                        err,
                        vec!["result-cache".to_owned()],
                    ));
                }
            }
        }
    }

    std::mem::drop(copy_output);

    log::info!("All done.");
    Ok(())
}

fn derive_branch_name(url: &url::Url) -> String {
    let url_str = breezyshim::urlutils::split_segment_parameters(url)
        .0
        .to_string()
        .trim_end_matches('/')
        .to_string();

    url_str
        .rsplit_once('/')
        .map(|(_, name)| name.to_string())
        .unwrap_or_else(|| url_str)
}

pub enum SingleItemError {
    AssignmentFailure(String),
    EmptyQueue,
    ResultUploadFailure(String),
    WorkerPanicked(String),
}

impl From<client::AssignmentError> for SingleItemError {
    fn from(e: client::AssignmentError) -> Self {
        match e {
            client::AssignmentError::EmptyQueue => SingleItemError::EmptyQueue,
            client::AssignmentError::Failure(e) => SingleItemError::AssignmentFailure(e),
        }
    }
}

impl From<client::UploadFailure> for SingleItemError {
    fn from(e: client::UploadFailure) -> Self {
        SingleItemError::ResultUploadFailure(e.to_string())
    }
}

pub async fn process_single_item(
    client: &crate::client::Client,
    my_url: Option<&Url>,
    node_name: &str,
    jenkins_build_url: Option<&Url>,
    codebase: Option<&CodebaseName>,
    campaign: Option<&Campaign>,
    tee: bool,
    output_directory_base: Option<&std::path::Path>,
    state: std::sync::Arc<std::sync::RwLock<AppState>>,
) -> Result<(), SingleItemError> {
    let assignment = client
        .get_assignment(my_url, node_name, jenkins_build_url, codebase, campaign)
        .await?;

    let kill = CancellationToken::new();
    {
        let mut state = state.write().unwrap();
        state.assignment = Some(assignment.clone());
        // Only a worker that leads its process group can signal it without hitting its parent.
        state.kill = (nix::unistd::getpgrp() == nix::unistd::getpid()).then(|| kill.clone());
    }

    log::debug!("Got back assignment: {:?}", &assignment);

    let force_build = assignment.force_build;
    let (resume_result, resume_branch_url, resume_branches) =
        if let Some(resume) = &assignment.resume {
            (
                Some(resume.result.clone()),
                Some(resume.branch_url.clone()),
                Some(resume.branches.clone()),
            )
        } else {
            (None, None, None)
        };
    let build_environment = assignment.build.environment.clone();

    let start_time = chrono::Utc::now();

    let possible_transports = vec![];

    let mut env = assignment.env.clone();

    env.extend(build_environment.clone());

    log::debug!("Environment: {:?}", env);

    let vendor = build_environment
        .get("DEB_VENDOR")
        .map_or("debian", |x| x.as_str())
        .to_string();

    let output_directory = if let Some(output_directory_base) = output_directory_base {
        tempfile::TempDir::with_prefix_in("janitor-worker-", output_directory_base).map_err(
            |e| {
                SingleItemError::WorkerPanicked(format!(
                    "Failed to create temporary directory: {}",
                    e
                ))
            },
        )?
    } else {
        tempfile::TempDir::with_prefix("janitor-worker-").map_err(|e| {
            SingleItemError::WorkerPanicked(format!("Failed to create temporary directory: {}", e))
        })?
    };

    let assignment_ = assignment.clone();

    let output_directory_ = output_directory.path().to_path_buf();

    let kill_ = kill.clone();
    let mut job = tokio::task::spawn_blocking(move || {
        let mut metadata = Metadata {
            queue_id: Some(assignment.queue_id),
            start_time: Some(start_time),
            branch_url: assignment_.branch.url.clone(),
            vcs_type: Some(assignment.branch.vcs_type),
            ..Metadata::default()
        };

        // TODO: Update metadata in appstate while working

        let result = run_worker(
            &assignment_.codebase,
            &assignment_.campaign,
            assignment_.branch.url.as_ref(),
            &assignment_.id,
            &assignment_.build.config,
            env,
            &assignment_.codemod.command,
            output_directory_.as_path(),
            &mut metadata,
            &assignment_.target_repository.url,
            &vendor,
            &assignment_.build.target,
            Some(assignment_.branch.vcs_type),
            assignment_.branch.subpath.as_ref(),
            resume_branch_url.as_ref(),
            assignment_.branch.cached_url.as_ref(),
            resume_result.as_ref(),
            resume_branches.as_ref().map(|x| {
                {
                    x.iter().map(|(role, name, base, revision)| {
                        (role.as_str(), name.as_str(), base.clone(), revision.clone())
                    })
                }
                .collect::<Vec<_>>()
            }),
            &mut Some(possible_transports),
            Some(force_build),
            Some(tee),
            assignment.branch.additional_colocated_branches.map(|p| {
                p.into_iter()
                    .map(|k| (k.to_string(), k.to_string()))
                    .collect()
            }),
            Some(assignment_.skip_setup_validation),
            Some(assignment_.branch.default_empty),
            &kill_,
        )
        .map_err(|e| {
            if kill_.is_cancelled() {
                killed_failure(e.stage)
            } else {
                e
            }
        });

        match result {
            Ok(_) => {
                metadata.code = None;
                if let Some(description) = metadata.description.as_ref() {
                    log::info!("{}", description);
                }
                log::info!("Worker finished successfully");
            }
            Err(
                ref e @ WorkerFailure {
                    ref code,
                    ref description,
                    ref stage,
                    ..
                },
            ) => {
                metadata.update(e);
                log::info!("Worker failed in {:?} ({}): {}", stage, code, description);
                // This is a failure for the worker, but returning 0 will cause
                // jenkins to mark the job having failed, which is not really
                // true.  We're happy if we get to successfully POST to /finish
            }
        }
        let finish_time = chrono::Utc::now();
        metadata.finish_time = Some(finish_time);
        log::info!("Elapsed time: {}", finish_time - start_time);

        metadata
    });

    let metadata = match tokio::select! {
        result = &mut job => result,
        _ = kill.cancelled() => {
            log::info!("Kill requested, sending SIGTERM to the run's processes");
            if let Err(e) = terminate_process_group() {
                log::error!("Unable to signal the run's processes: {}", e);
            }
            job.await
        }
    } {
        Ok(metadata) => metadata,
        Err(e) => {
            // The build task panicked. Report the run as a worker failure;
            // returning an error here instead skips the upload, and the
            // runner then keeps the run active until the watchdog gives up.
            let description = format!("Worker task panicked: {}", e);
            log::error!("{}", description);
            Metadata {
                queue_id: Some(assignment.queue_id),
                start_time: Some(start_time),
                finish_time: Some(chrono::Utc::now()),
                branch_url: assignment.branch.url.clone(),
                vcs_type: Some(assignment.branch.vcs_type),
                code: Some("worker-panic".to_string()),
                description: Some(description),
                ..Metadata::default()
            }
        }
    };

    let result = client
        .upload_results(&assignment.id, &metadata, Some(output_directory.path()))
        .await?;

    log::info!("Results uploaded");

    log::debug!("Result: {:?}", result);

    Ok(())
}

/// Sorts the error of a cache push, if any, into transient and permanent.
/// Panics on errors of a kind not seen before.
fn sort_cache_push_error(result: Result<(), BrzError>) -> Option<backoff::Error<BrzError>> {
    match result {
        Ok(()) => None,
        Err(
            e @ (BrzError::InvalidHttpResponse(..)
            | BrzError::IncompleteRead(..)
            | BrzError::UnexpectedHttpStatus { .. }
            | BrzError::TransportError(..)
            | BrzError::TransportNotPossible(..)
            | BrzError::RemoteGitError(..)
            | BrzError::ConnectionError(..)),
        ) => Some(backoff::Error::transient(e)),
        // e.g. a TLS failure
        Err(e @ BrzError::Socket(..)) => Some(backoff::Error::permanent(e)),
        Err(e) => panic!("Unexpected error pushing to cache: {}", e),
    }
}

fn push_error_to_worker_failure(e: BrzError, stage: Vec<String>) -> WorkerFailure {
    match e {
        BrzError::UnexpectedHttpStatus {
            code: 502,
            url,
            extra,
            ..
        } => WorkerFailure::new(
            "bad-gateway",
            if let Some(extra) = extra.as_ref() {
                format!("Bad gateway from {}: {}", url, extra)
            } else {
                format!("Bad gateway from {}", url)
            },
            stage,
        )
        .with_transient(true)
        .with_details(serde_json::json!({
            "url": url,
            "extra":  extra,
        })),
        BrzError::UnexpectedHttpStatus {
            code, url, extra, ..
        } => WorkerFailure::new(
            format!("http-{}", code),
            if let Some(extra) = extra.as_ref() {
                format!("Unexpected HTTP status {} from {}: {}", code, url, extra)
            } else {
                format!("Unexpected HTTP status {} from {}", code, url)
            },
            stage,
        )
        .with_details(serde_json::json!({
            "status-code": code,
            "url": url,
            "extra": extra,
        })),
        BrzError::ConnectionError(msg) => {
            if msg.contains("Temporary failure in name resolution") {
                WorkerFailure::new(
                    "failed-temporarily",
                    format!("Failed to push result branch: {}", msg),
                    stage,
                )
                .with_transient(true)
            } else {
                WorkerFailure::new(
                    "push-failed",
                    format!("Failed to push result branch: {}", msg),
                    stage,
                )
            }
        }
        BrzError::InvalidHttpResponse(..)
        | BrzError::IncompleteRead(..)
        | BrzError::TransportError(..) => WorkerFailure::new(
            "push-failed",
            format!("Failed to push result branch: {}", e),
            stage,
        ),
        BrzError::RemoteGitError(msg) if msg == "missing necessary objects" => {
            WorkerFailure::new("git-missing-necessary-objects", msg, stage)
        }
        BrzError::RemoteGitError(msg) if msg == "failed to updated ref" => {
            WorkerFailure::new("git-ref-update-failed", msg, stage)
        }
        BrzError::RemoteGitError(msg) => WorkerFailure::new("git-error", msg, stage),
        e => WorkerFailure::new("unexpected-error", e.to_string(), stage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkerFailure;
    use breezyshim::controldir;
    use janitor_types::api::worker::*;
    use serial_test::serial;
    use std::path::{Path, PathBuf};
    use std::str::FromStr;
    use test_log::test;

    #[tokio::test]
    async fn test_kill_stops_the_codemod() {
        use axum::{body::Body, extract::Multipart, http::Request, routing::post, Json, Router};
        use std::os::unix::process::CommandExt;
        use tower::ServiceExt;

        // `/kill` signals the worker's whole process group, so run this test
        // alone, in a new process group, where the signal cannot reach the
        // children of other tests.
        const ALONE: &str = "JANITOR_WORKER_KILL_TEST_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::test_kill_stops_the_codemod",
                    "--test-threads=1",
                ])
                .env(ALONE, "1")
                .process_group(0)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert_eq!(nix::unistd::getpgrp(), nix::unistd::getpid());

        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        nix::unistd::mkfifo(&started, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let assignment = Assignment {
            id: RunId::new("test-run").unwrap(),
            queue_id: 1,
            campaign: Campaign::new("mycampaign").unwrap(),
            codebase: CodebaseName::new("mycodebase").unwrap(),
            force_build: false,
            branch: janitor_types::api::worker::Branch {
                cached_url: None,
                vcs_type: VcsType::Git,
                url: None,
                subpath: PathBuf::new(),
                additional_colocated_branches: None,
                default_empty: true,
            },
            resume: None,
            target_repository: TargetRepository {
                url: "https://example.com/".parse().unwrap(),
            },
            skip_setup_validation: false,
            codemod: Codemod {
                command: format!("sh -c 'echo $$ > {}; exec sleep 60'", started.display()),
                environment: HashMap::new(),
            },
            env: HashMap::new(),
            build: Build {
                config: serde_json::Value::Null,
                environment: HashMap::new(),
                target: "generic".to_string(),
            },
        };
        let (uploaded_tx, uploaded) = tokio::sync::oneshot::channel::<Metadata>();
        let uploaded_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(uploaded_tx)));
        let runner = Router::new()
            .route(
                "/active-runs",
                post(move || async move { (axum::http::StatusCode::CREATED, Json(assignment)) }),
            )
            .route(
                "/active-runs/{run_id}/finish",
                post(move |mut multipart: Multipart| async move {
                    while let Some(field) = multipart.next_field().await.unwrap() {
                        if field.name() == Some("metadata") {
                            let metadata = serde_json::from_slice(&field.bytes().await.unwrap());
                            let tx = uploaded_tx.lock().unwrap().take().unwrap();
                            tx.send(metadata.unwrap()).unwrap();
                        }
                    }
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
        let (result, pid) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(
                process_single_item(
                    &client,
                    None,
                    "node",
                    None,
                    None,
                    None,
                    None,
                    false,
                    Some(output_directory.path()),
                    state.clone(),
                ),
                async {
                    // Opened read-write, the FIFO neither blocks on open nor
                    // ends before the codemod has written its pid.
                    let fifo = tokio::net::unix::pipe::OpenOptions::new()
                        .read_write(true)
                        .open_receiver(&started)
                        .unwrap();
                    let mut pid = String::new();
                    tokio::io::AsyncBufReadExt::read_line(
                        &mut tokio::io::BufReader::new(fifo),
                        &mut pid,
                    )
                    .await
                    .unwrap();
                    let kill = Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/kill")
                        .body(Body::empty())
                        .unwrap();
                    let response = crate::web::app(state.clone()).oneshot(kill).await.unwrap();
                    assert_eq!(response.status(), 202);
                    nix::unistd::Pid::from_raw(pid.trim().parse().unwrap())
                }
            )
        })
        .await
        .expect("the codemod did not start or stop within 30 seconds");
        assert!(result.is_ok());
        assert_eq!(
            nix::sys::signal::kill(pid, None),
            Err(nix::errno::Errno::ESRCH)
        );
        let metadata = uploaded.await.unwrap();
        assert_eq!(metadata.code.as_deref(), Some("killed"));
        assert_eq!(
            metadata.description.as_deref(),
            Some("Run was manually terminated")
        );
        assert_eq!(metadata.stage.as_deref(), Some("codemod"));
    }

    #[test]
    fn test_session_failure() {
        use ognibuild::session::{Error, ImageError};
        use std::os::unix::process::ExitStatusExt;

        let f = session_failure(
            Error::SetupFailure(
                "E: sid: Chroot not found".to_string(),
                Some("E: sid: Chroot not found\n".to_string()),
            ),
            &["build"],
        );
        assert_eq!(f.code, "session-setup-failure");
        assert_eq!(
            f.description,
            "Error setting up session: E: sid: Chroot not found"
        );
        assert_eq!(
            f.details,
            Some(serde_json::json!({"output": "E: sid: Chroot not found\n"}))
        );
        assert_eq!(f.stage, vec!["build".to_string()]);
        assert_eq!(f.transient, Some(true));

        let cases = vec![
            (
                Error::IoError(std::io::Error::other("boom")),
                "session-io-error",
                false,
                "boom",
            ),
            (
                Error::CalledProcessError(std::process::ExitStatus::from_raw(1 << 8)),
                "session-process-error",
                false,
                "1",
            ),
            (
                Error::ImageError(ImageError::UnsupportedArchitecture {
                    arch: "s390x".to_string(),
                }),
                "session-image-error",
                false,
                "s390x",
            ),
            (
                Error::ImageError(ImageError::DownloadFailed {
                    url: "https://example.com/sid.tar.xz".to_string(),
                    error: "timed out".to_string(),
                }),
                "session-image-error",
                true,
                "https://example.com/sid.tar.xz",
            ),
            (
                Error::MissingBinary {
                    command: "schroot".to_string(),
                    source: std::io::ErrorKind::NotFound.into(),
                },
                "session-missing-binary",
                false,
                "schroot",
            ),
        ];
        for (error, code, transient, text) in cases {
            let f = session_failure(error, &[]);
            assert_eq!(f.code, code);
            assert_eq!(f.transient, Some(transient), "{}", code);
            assert_eq!(f.details, None, "{}", code);
            assert!(f.description.contains(text), "{}", f.description);
        }
    }

    #[test]
    fn test_derive_branch_name() {
        assert_eq!(
            derive_branch_name(&url::Url::parse("https://example.com/foo/bar").unwrap()),
            "bar"
        );
        assert_eq!(
            derive_branch_name(&url::Url::parse("https://example.com/foo/bar/").unwrap()),
            "bar"
        );
        assert_eq!(
            derive_branch_name(&url::Url::parse("https://example.com/").unwrap()),
            "example.com"
        );
    }

    #[test]
    fn test_split_codemod_command() {
        assert_eq!(
            split_codemod_command("lintian-brush --modern 'a b'"),
            Ok(vec![
                "lintian-brush".to_string(),
                "--modern".to_string(),
                "a b".to_string()
            ])
        );
        assert_eq!(
            split_codemod_command("echo 'oops"),
            Err(WorkerFailure {
                code: "invalid-command-syntax".to_string(),
                description: "Invalid command syntax: echo 'oops".to_string(),
                stage: vec!["codemod".to_string()],
                details: None,
                transient: Some(false),
            })
        );
    }

    #[test]
    fn test_convert_codemod_script_failed() {
        assert_eq!(
            convert_codemod_script_failed(127, "foobar"),
            WorkerFailure::new("command-not-found", "Command foobar not found", ["codemod"])
        );
        assert_eq!(
            convert_codemod_script_failed(137, "foobar"),
            WorkerFailure::new("killed", "Process was killed (by OOM killer?)", ["codemod"])
        );
        assert_eq!(
            convert_codemod_script_failed(1, "foobar"),
            WorkerFailure::new(
                "command-failed",
                "Script foobar failed to run with code 1",
                ["codemod"]
            )
        );
    }

    #[serial]
    #[test]
    fn test_run_worker_existing_git() {
        test_run_worker_existing(VcsType::Git);
    }

    #[serial]
    #[test]
    fn test_run_worker_existing_bzr() {
        test_run_worker_existing(VcsType::Bzr);
    }

    fn test_run_worker_existing(vcs_type: VcsType) {
        let env = breezyshim::testing::TestEnv::new();
        let tmp_path = env.working_dir.as_path();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            &tmp_path.join("main"),
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir(&vcs_type.to_string())
                .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp_path.join("main").join("Makefile"),
            r#"
all:

test:

check:

"#,
        )
        .unwrap();
        wt.add(&[Path::new("Makefile")]).unwrap();
        let old_revid = wt.build_commit().message("Add makefile").commit().unwrap();
        std::fs::create_dir(tmp_path.join("target")).unwrap();
        let output_dir = tmp_path.join("output");
        std::fs::create_dir(&output_dir).unwrap();
        let mut metadata = Metadata::default();
        run_worker(
            &CodebaseName::new("mycodebase").unwrap(),
            &Campaign::new("mycampaign").unwrap(),
            Some(&wt.branch().get_user_url()),
            &RunId::new("run-id").unwrap(),
            &serde_json::json!({
                "chroot": serde_json::Value::Null,
                "dep_server_url": serde_json::Value::Null,
            }),
            HashMap::new(),
            "sh -c 'echo foo > bar'",
            &output_dir,
            &mut metadata,
            &Url::from_directory_path(tmp_path.join("target")).unwrap(),
            "foo",
            "generic",
            Some(vcs_type),
            Path::new(""),
            None,
            None,
            None,
            None,
            &mut None,
            None,
            None,
            None,
            None,
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        let found_logfiles = std::fs::read_dir(&output_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().to_string())
            .collect::<std::collections::HashSet<_>>();

        assert_eq!(
            found_logfiles,
            [
                "codemod.log",
                "worker.log",
                "build.log",
                "test.log",
                "mycodebase"
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<std::collections::HashSet<_>>()
        );
        let (b, branch_name) = match vcs_type {
            VcsType::Git => {
                let cd = controldir::open(tmp_path.join("target").as_path(), None).unwrap();
                let b = cd.open_branch(Some("mycampaign/main")).unwrap();
                let branch_name = "master";
                (b, branch_name)
            }
            VcsType::Bzr => {
                let b = controldir::open(tmp_path.join("target/mycampaign").as_path(), None)
                    .unwrap()
                    .open_branch(None)
                    .unwrap();
                let branch_name = "";
                (b, branch_name)
            }
            other => unreachable!("test only parameterizes over git/bzr, got {other:?}"),
        };
        assert_eq!(
            metadata,
            Metadata {
                branch_url: Some(wt.branch().get_user_url()),
                transient: None,
                stage: None,
                branches: vec![(
                    "main".to_string(),
                    Some(branch_name.to_string()),
                    Some(old_revid.clone()),
                    Some(b.last_revision())
                )],
                campaign: None,
                code: None,
                failure_details: None,
                finish_time: None,
                codebase: Some(CodebaseName::new("mycodebase").unwrap()),
                codemod: Some(serde_json::Value::Null),
                queue_id: None,
                start_time: None,
                command: Some(vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "echo foo > bar".to_owned()
                ]),
                description: Some("".to_string()),
                main_branch_revision: Some(old_revid),
                refreshed: Some(false),
                remotes: maplit::hashmap! {
                    "origin".to_string() =>  Remote {
                        url: wt.branch().get_user_url()
                    }
                },
                revision: Some(b.last_revision()),
                subpath: Some("".to_string()),
                tags: vec![],
                target: Some(janitor_types::api::worker::TargetDetails {
                    name: "generic".to_string(),
                    details: serde_json::json!({}),
                }),
                target_branch_url: None,
                value: None,
                vcs_type: Some(vcs_type),
            }
        );
        std::mem::drop(env);
    }

    #[serial]
    #[test]
    fn test_run_worker_push_failure_git() {
        test_run_worker_push_failure(VcsType::Git);
    }

    #[serial]
    #[test]
    fn test_run_worker_push_failure_bzr() {
        test_run_worker_push_failure(VcsType::Bzr);
    }

    fn test_run_worker_push_failure(vcs_type: VcsType) {
        let env = breezyshim::testing::TestEnv::new();
        let tmp_path = env.working_dir.as_path();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            &tmp_path.join("main"),
            vcs_type.to_string().as_str(),
        )
        .unwrap();
        wt.build_commit()
            .message("Initial commit")
            .allow_pointless(true)
            .commit()
            .unwrap();
        // A file where the VCS store should be, so the push fails.
        std::fs::write(tmp_path.join("target"), "").unwrap();
        let output_dir = tmp_path.join("output");
        std::fs::create_dir(&output_dir).unwrap();
        let mut metadata = Metadata::default();
        let failure = run_worker(
            &CodebaseName::new("mycodebase").unwrap(),
            &Campaign::new("mycampaign").unwrap(),
            Some(&wt.branch().get_user_url()),
            &RunId::new("run-id").unwrap(),
            &serde_json::json!({
                "chroot": serde_json::Value::Null,
                "dep_server_url": serde_json::Value::Null,
            }),
            HashMap::new(),
            "sh -c 'echo foo > bar'",
            &output_dir,
            &mut metadata,
            &Url::from_directory_path(tmp_path.join("target")).unwrap(),
            "foo",
            "generic",
            Some(vcs_type),
            Path::new(""),
            None,
            None,
            None,
            None,
            &mut None,
            None,
            None,
            None,
            None,
            None,
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert_eq!(failure.code, "unexpected-error");
        assert_eq!(failure.stage, vec!["result-push".to_string()]);
        assert_eq!(metadata.branches, vec![]);
        assert_eq!(metadata.tags, vec![]);
        std::mem::drop(env);
    }

    /*

    #[test]
    fn test_run_worker_new_git() {
        test_run_worker_new(tempfile::tempdir().unwrap().path(), "git");
    }

    #[test]
    fn test_run_worker_new_bzr() {
        test_run_worker_new(tempfile::tempdir().unwrap().path(), "bzr");
    }

    fn test_run_worker_new(tmp_path: &std::path::Path, vcs_type: &str) {
        std::fs::create_dir(tmp_path.join("target")).unwrap();
        let output_dir = tmp_path.join("output");
        std::fs::create_dir(&output_dir).unwrap();
        let metadata = Metadata::default();
        run_worker(
            "mycodebase",
            "mycampaign",
            "run-id",
            &["sh", "-c", "echo all check test: > Makefile"],
            &metadata,
            None,
            &serde_json::Value::Null,
            "generic",
            &output_dir,
            tmp_path.join("target").to_str().unwrap(),
            "foo",
            vcs_type);

        assert {e.name for e in os.scandir(output_dir)} == {
            "codemod.log",
            "worker.log",
            "build.log",
            "test.log",
            "mycodebase",
        }
        match vcs_type {
            "git" => {
                cd = ControlDir.open(str(tmp_path / "target"))
                b = cd.open_branch(name="mycampaign/main")
                tags = b.tags.get_tag_dict()
                assert tags == {"run/run-id/main": b.last_revision()}
            }
            "bzr" => {
                b = ControlDir.open(str(tmp_path / "target" / "mycampaign")).open_branch()
                tags = b.tags.get_tag_dict()
                assert tags == {"run-id": b.last_revision()}
            }
        }
        assert metadata.json() == {
            "branch_url": None,
            "branches": [["main", "", None, b.last_revision().decode("utf-8")]],
            "codebase": "mycodebase",
            "codemod": None,
            "command": ["sh", "-c", "echo all check test: > Makefile"],
            "description": "",
            "main_branch_revision": "null:",
            "refreshed": False,
            "remotes": {},
            "revision": b.last_revision().decode("utf-8"),
            "subpath": "",
            "tags": [],
            "target": {"details": {}, "name": "generic"},
            "target_branch_url": None,
            "value": None,
            "vcs_type": vcs_type,
        }
    }

    #[serial]
    #[test]
    fn test_run_worker_build_failure_git() {
        test_run_worker_build_failure(tempfile::tempdir().unwrap().path(), "git");
    }

    #[serial]
    #[test]
    fn test_run_worker_build_failure_bzr() {
        test_run_worker_build_failure(tempfile::tempdir().unwrap().path(), "bzr");
    }

    fn test_run_worker_build_failure(path: &Path, vcs_type: &str) {
        std::fs::create_dir(path.join("target")).unwrap();
        let output_dir = path.join("output");
        std::fs::create_dir(&output_dir).unwrap();
        let metadata = Metadata::default();

        with pytest.raises(_WorkerFailure, match=".*no-build-tools.*"):
            run_worker(
                codebase="mycodebase",
                campaign="mycampaign",
                run_id="run-id",
                command=["sh", "-c", "echo foo > bar"],
                metadata=metadata,
                main_branch_url=None,
                build_config={},
                target="generic",
                output_directory=output_dir,
                target_repo_url=str(tmp_path / "target"),
                vendor="foo",
                vcs_type=vcs_type,
                env={},
            )
        assert {e.name for e in os.scandir(output_dir)} == {
            "codemod.log",
            "worker.log",
            "mycodebase",
        }
        if vcs_type == "git":
            repo = ControlDir.open(str(tmp_path / "target")).open_repository()
            assert list(repo._git.get_refs().keys()) == [b"refs/tags/run/run-id/main"]  # type: ignore
            run_id_revid = repo.lookup_foreign_revision_id(  # type: ignore
                repo._git.get_refs()[b"refs/tags/run/run-id/main"]  # type: ignore
            )
        elif vcs_type == "bzr":
            b = ControlDir.open(str(tmp_path / "target" / "mycampaign")).open_branch()
            tags = b.tags.get_tag_dict()
            assert list(tags.keys()) == ["run-id"]
            run_id_revid = tags["run-id"]
        assert metadata.json() == {
            "branch_url": None,
            "branches": [["main", "", None, run_id_revid.decode("utf-8")]],
            "codebase": "mycodebase",
            "codemod": None,
            "command": ["sh", "-c", "echo foo > bar"],
            "description": "",
            "main_branch_revision": "null:",
            "refreshed": False,
            "remotes": {},
            "revision": run_id_revid.decode("utf-8"),
            "subpath": "",
            "tags": [],
            "target": {"details": None, "name": "generic"},
            "target_branch_url": None,
            "value": None,
            "vcs_type": vcs_type,
        }
    }
    */
}
