//! Publish crate for the Janitor project.
//!
//! This crate provides functionality for publishing changes and managing merge proposals.

#![deny(missing_docs)]

use crate::health::BasicHealthChecker;
use breezyshim::branch::Branch;
use breezyshim::error::Error as BrzError;
use breezyshim::forge::Forge;
use breezyshim::RevisionId;
use chrono::{DateTime, Utc};
use janitor::config::Campaign;
use janitor::state::Run;
use janitor::vcs::VcsManager;
use janitor_types::publish::{MergeProposalStatus, Mode};
use janitor_types::{CodebaseName, PublishId, RunId, VcsType};
use serde::ser::SerializeStruct;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Request and response types for the HTTP API.
/// Types and axum handlers for the `/health` and `/ready` endpoints.
pub mod health;
/// Prometheus metrics.
pub mod metrics;
/// Axum middleware.
pub mod middleware;
/// Read and update the `merge_proposal` rows the publisher scans.
pub mod proposal_info;
/// Drive a single publish attempt (worker-side, one revision at a time).
pub mod publish_one;
/// Background loops: `publish_pending_ready` and `check_stragglers`.
pub mod queue;
/// Bucket and forge rate limiters.
pub mod rate_limiter;
/// Redis pub/sub for the runner -> publisher approval hop.
pub mod redis;
/// Persist and query the `publish` / `merge_proposal` tables.
pub mod state;
/// Axum router and HTTP handlers.
pub mod web;

use rate_limiter::RateLimiter;

// Re-export from redis module to avoid import issues
pub use crate::redis::RedisConnectionManager;
// Import pyo3 for PyErr
use pyo3::{exceptions::PyRuntimeError, PyErr};

/// Generate a fresh publish id.
pub fn new_publish_id() -> PublishId {
    PublishId::new(uuid::Uuid::new_v4().to_string()).expect("a UUID is a valid publish id")
}

/// Calculate the next time to try publishing based on previous attempts.
///
/// This implements an exponential backoff strategy with a maximum delay.
///
/// # Arguments
/// * `finish_time` - The time of the last attempt
/// * `attempt_count` - The number of previous attempts
///
/// # Returns
/// The next time to try publishing
#[must_use = "the returned retry time should be stored on the run or used to gate the next attempt"]
pub fn calculate_next_try_time(finish_time: DateTime<Utc>, attempt_count: usize) -> DateTime<Utc> {
    if attempt_count == 0 {
        finish_time
    } else {
        // Use saturating arithmetic to prevent overflow
        let hours = if attempt_count >= 8 {
            // Cap at 7 days (168 hours) for attempt_count >= 8
            7 * 24
        } else {
            // 2^attempt_count hours, but cap at 7 days
            (2usize.pow(attempt_count as u32)).min(7 * 24)
        };
        let delta = chrono::Duration::hours(hours as i64);

        finish_time + delta
    }
}

/// When a run that finished at `finish_time` may next be published.
///
/// The delay counts from the most recent attempt; counting from the finish
/// time would let a run that is over a week old be retried without any delay.
#[must_use]
pub fn next_publish_try_time(
    finish_time: DateTime<Utc>,
    attempts: &crate::state::PublishAttempts,
) -> DateTime<Utc> {
    calculate_next_try_time(attempts.last.unwrap_or(finish_time), attempts.count)
}

/// Pure classification of a publish-failure code into the action
/// the caller should take. The original `handle_publish_failure`
/// branches on `code` and possibly on `unchanged_run`/`run.result_code`,
/// then performs DB rescheduling and rewrites the description.
/// Pull just the decision out so each branch can be unit-tested.
///
/// The classifier returns:
///
/// - `RescheduleRegular { refresh }` - call `do_schedule` for this run
/// - `RescheduleControl { revision, refresh }` - call
///   `do_schedule_control` for the given (unchanged) revision
/// - `RewriteDescription { new_description }` - only update the
///   description; do not reschedule
/// - `NoAction` - neither reschedule nor rewrite (the default for
///   codes the publisher doesn't have a recovery for)
#[derive(Debug, PartialEq)]
pub(crate) enum PublishFailureAction {
    /// Reschedule a regular run for the same campaign/codebase,
    /// with an explanatory requester string.
    RescheduleRegular {
        /// Optional rewritten description.
        description: Option<String>,
        /// Requester string for the reschedule.
        requester: &'static str,
        /// Whether to set the refresh flag.
        refresh: bool,
    },
    /// Reschedule a control run targeting a specific (unchanged)
    /// revision.
    RescheduleControl {
        /// Rewritten description (always set in this branch).
        description: String,
        /// Whether to set the refresh flag.
        refresh: bool,
        /// Requester string for the reschedule.
        requester: &'static str,
        /// The revision the control run should target. `None` when
        /// the caller should use `run.main_branch_revision`.
        explicit_revision: Option<String>,
    },
    /// Rewrite the description only - no reschedule.
    RewriteDescription {
        /// The new description text.
        description: String,
    },
    /// No action needed.
    NoAction,
}

/// Pure classifier for `handle_publish_failure`. Inputs are the
/// failure `code`, the run's own `result_code` (used for the
/// missing-build-diff-self branch), and the result of looking up
/// an unchanged/control run at the same upstream revision (passed
/// as `(result_code, revision)`). Returns a [`PublishFailureAction`]
/// describing what the caller should do.
pub(crate) fn classify_publish_failure_action(
    code: &str,
    run_result_code: &str,
    unchanged_run: Option<(&str, &str)>,
) -> PublishFailureAction {
    match code {
        "merge-conflict" => PublishFailureAction::RescheduleRegular {
            description: None,
            requester: "publisher (pre-creation merge conflict)",
            refresh: false,
        },
        "diverged-branches" => PublishFailureAction::RescheduleRegular {
            description: None,
            requester: "publisher (diverged branches)",
            refresh: false,
        },
        "missing-build-diff-self" => {
            if run_result_code != "success" {
                PublishFailureAction::RewriteDescription {
                    description: "Missing build diff; run was not actually successful?".to_string(),
                }
            } else {
                PublishFailureAction::RescheduleRegular {
                    description: Some("Missing build artifacts, rescheduling".to_string()),
                    requester: "publisher (missing build artifacts - self)",
                    refresh: true,
                }
            }
        }
        "missing-build-diff-control" => match unchanged_run {
            Some((unchanged_code, _)) if unchanged_code != "success" => {
                PublishFailureAction::RewriteDescription {
                    description: format!(
                        "Missing build diff; last control run failed ({}).",
                        unchanged_code
                    ),
                }
            }
            Some((_, unchanged_revision)) => PublishFailureAction::RescheduleControl {
                description: "Missing build diff due to control run, but successful \
                     control run exists. Rescheduling."
                    .to_string(),
                refresh: true,
                requester: "publisher (missing build artifacts - control)",
                explicit_revision: Some(unchanged_revision.to_string()),
            },
            None => PublishFailureAction::RescheduleControl {
                description: "Missing binary diff; requesting control run.".to_string(),
                refresh: false,
                requester: "publisher (missing control run for diff)",
                explicit_revision: None,
            },
        },
        _ => PublishFailureAction::NoAction,
    }
}

/// Classify a [`PublishError`] and, for failures that warrant a rerun,
/// reschedule the run so the next attempt picks up a fresh build.
///
/// Returns the effective `(code, description)` to record with the run;
/// for some codes the description is rewritten to explain what was
/// rescheduled.
pub async fn handle_publish_failure(
    e: &PublishError,
    conn: &sqlx::PgPool,
    run: &janitor::state::Run,
    bucket: &str,
) -> Result<(String, String), sqlx::Error> {
    let code = e.code().to_string();
    let mut description = e.description().to_string();

    let main_branch_revision_str = run.main_branch_revision.as_ref().map(|r| r.to_string());

    // Lookup the most recent successful unchanged/control run for this
    // codebase at the same upstream revision, used by the
    // missing-build-diff-control branch below.
    let unchanged_run: Option<(String, String)> = if let Some(rev) = &main_branch_revision_str {
        sqlx::query_as::<_, (String, String)>(
            "SELECT result_code, revision FROM last_runs \
             WHERE revision = $2 AND codebase = $1 AND result_code = 'success'",
        )
        .bind(&run.codebase)
        .bind(rev)
        .fetch_optional(conn)
        .await?
    } else {
        None
    };

    let action = classify_publish_failure_action(
        &code,
        &run.result_code,
        unchanged_run
            .as_ref()
            .map(|(c, r)| (c.as_str(), r.as_str())),
    );

    match action {
        PublishFailureAction::NoAction => {}
        PublishFailureAction::RewriteDescription {
            description: new_description,
        } => {
            description = new_description;
        }
        PublishFailureAction::RescheduleRegular {
            description: new_description,
            requester,
            refresh,
        } => {
            if let Some(d) = new_description {
                description = d;
            }
            log::info!("{}: rescheduling for {}", run.id, requester);
            if let Err(err) = janitor::schedule::do_schedule(
                conn,
                &run.campaign,
                &run.codebase,
                bucket,
                Some(&run.change_set),
                None,
                refresh,
                Some(requester),
                None,
                None,
            )
            .await
            {
                log::warn!("Failed to reschedule {}: {}", run.id, err);
            }
        }
        PublishFailureAction::RescheduleControl {
            description: new_description,
            refresh,
            requester,
            explicit_revision,
        } => {
            description = new_description;
            // Pick the revision: explicit one from the action, or
            // fall back to the run's main_branch_revision.
            let owned_explicit =
                explicit_revision.map(|s| breezyshim::RevisionId::from(s.into_bytes()));
            let revision_ref: Option<&breezyshim::RevisionId> = owned_explicit
                .as_ref()
                .or(run.main_branch_revision.as_ref());
            if let Some(revision) = revision_ref {
                if let Err(err) = janitor::schedule::do_schedule_control(
                    conn,
                    &run.codebase,
                    None,
                    Some(revision),
                    None,
                    refresh,
                    Some(bucket),
                    Some(requester),
                    None,
                )
                .await
                {
                    log::warn!("Failed to reschedule control run for {}: {}", run.id, err);
                }
            } else {
                log::warn!(
                    "Successful run ({}) does not have main branch revision set",
                    run.id
                );
            }
        }
    }

    Ok((code, description))
}

/// Errors that can occur when retrieving a debdiff.
#[derive(Debug)]
pub enum DebdiffError {
    /// An HTTP error occurred.
    Http(reqwest::Error),
    /// The run ID was missing.
    MissingRun(String),
    /// There is no unchanged/control run to compare against yet, e.g. a
    /// codebase's first run. Distinct from `MissingRun`: no request was
    /// made, and this is an expected state rather than a differ failure.
    NoUnchangedRun,
    /// The debdiff is unavailable.
    Unavailable(String),
}

impl DebdiffError {
    pub(crate) fn into_publish_error(self, log_id: &RunId) -> PublishError {
        match self {
            DebdiffError::Unavailable(e) => PublishError::Failure {
                description: format!("Unable to contact differ for build diff: {}", e),
                code: "differ-unreachable".to_string(),
            },
            DebdiffError::MissingRun(missing_run_id) if missing_run_id == *log_id => {
                PublishError::Failure {
                    description: format!(
                        "Build diff is not available. Run ({}) not yet published?",
                        log_id
                    ),
                    code: "missing-build-diff-self".to_string(),
                }
            }
            DebdiffError::MissingRun(missing_run_id) => PublishError::Failure {
                description: format!(
                    "Binary debdiff is not available. Control run ({}) not published?",
                    missing_run_id
                ),
                code: "missing-build-diff-control".to_string(),
            },
            DebdiffError::NoUnchangedRun => PublishError::Failure {
                description: "Binary debdiff is not available: no earlier run exists yet \
                         to compare against."
                    .to_string(),
                code: "missing-build-diff-control".to_string(),
            },
            DebdiffError::Http(e) => PublishError::Failure {
                description: format!("Error from differ for build diff: HTTP {}", e),
                code: "differ-http-error".to_string(),
            },
        }
    }
}

impl From<reqwest::Error> for DebdiffError {
    fn from(e: reqwest::Error) -> Self {
        DebdiffError::Http(e)
    }
}

impl std::fmt::Display for DebdiffError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            DebdiffError::Http(e) => write!(f, "HTTP error: {}", e),
            DebdiffError::MissingRun(e) => write!(f, "Missing run: {}", e),
            DebdiffError::NoUnchangedRun => {
                write!(f, "No unchanged run to compare against yet")
            }
            DebdiffError::Unavailable(e) => write!(f, "Unavailable: {}", e),
        }
    }
}

impl std::error::Error for DebdiffError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DebdiffError::Http(e) => Some(e),
            _ => None,
        }
    }
}

/// Get a debdiff between two runs.
///
/// # Arguments
/// * `differ_url` - The URL of the differ service
/// * `unchanged_id` - The ID of the unchanged run, or `None` if there is no
///   unchanged run to compare against
/// * `log_id` - The ID of the changed run
///
/// # Returns
/// The debdiff as a byte vector, or an error
pub fn get_debdiff(
    differ_url: &url::Url,
    unchanged_id: Option<&RunId>,
    log_id: &RunId,
) -> Result<Vec<u8>, DebdiffError> {
    // The differ's /debdiff/{old_id}/{new_id} route has no representation
    // for "no control run" - an empty or missing old_id segment doesn't
    // match the route at all, so there's nothing useful to request.
    let Some(unchanged_id) = unchanged_id else {
        return Err(DebdiffError::NoUnchangedRun);
    };

    let debdiff_url = differ_url
        .join(&format!(
            "/debdiff/{}/{}?filter_boring=true",
            unchanged_id, log_id
        ))
        .map_err(|_e| DebdiffError::Unavailable("Invalid URL format".to_string()))?;

    let response = reqwest::blocking::Client::new()
        .get(debdiff_url)
        .header("Accept", "text/plain")
        .send()?;

    match response.status() {
        reqwest::StatusCode::OK => Ok(response.bytes()?.to_vec()),
        reqwest::StatusCode::NOT_FOUND => {
            let run_id = response
                .headers()
                .get("unavailable_run_id")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("unknown");
            Err(DebdiffError::MissingRun(run_id.to_string()))
        }
        reqwest::StatusCode::BAD_REQUEST
        | reqwest::StatusCode::INTERNAL_SERVER_ERROR
        | reqwest::StatusCode::BAD_GATEWAY
        | reqwest::StatusCode::SERVICE_UNAVAILABLE
        | reqwest::StatusCode::GATEWAY_TIMEOUT => {
            let error_text = response
                .text()
                .unwrap_or_else(|_| "Failed to read error response".to_string());
            Err(DebdiffError::Unavailable(error_text))
        }
        _e => Err(DebdiffError::Http(response.error_for_status().unwrap_err())),
    }
}

/// Request to publish a single run.
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub struct PublishOneRequest {
    /// The campaign name.
    pub campaign: janitor_types::Campaign,
    /// The URL of the target branch.
    pub target_branch_url: url::Url,
    /// The role of the publisher.
    pub role: String,
    /// The ID of the run being published.
    pub log_id: RunId,
    /// Optional list of reviewers.
    pub reviewers: Option<Vec<String>>,
    /// The revision ID of the change.
    pub revision_id: RevisionId,
    /// The ID of the unchanged run.
    pub unchanged_id: Option<RunId>,
    /// Whether to require a binary diff.
    #[serde(rename = "require-binary-diff")]
    pub require_binary_diff: bool,
    /// The URL of the differ service.
    pub differ_url: url::Url,
    /// The name of the derived branch.
    pub derived_branch_name: String,
    /// Optional map of tags to revision IDs.
    pub tags: Option<HashMap<String, RevisionId>>,
    /// Whether to allow creating a new proposal.
    pub allow_create_proposal: bool,
    /// The URL of the source branch.
    pub source_branch_url: url::Url,
    /// The result of the codemod.
    pub codemod_result: serde_json::Value,
    /// Optional template for the commit message.
    pub commit_message_template: Option<String>,
    /// Optional template for the title.
    pub title_template: Option<String>,
    /// Labels for the merge proposal, besides the campaign name.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Optional URL of an existing merge proposal.
    pub existing_mp_url: Option<url::Url>,
    /// Optional extra context for the templates.
    pub extra_context: Option<serde_json::Value>,
    /// The mode of the publish operation.
    pub mode: Mode,
    /// The command that was run.
    pub command: String,
    /// Optional external URL for the publish operation.
    pub external_url: Option<url::Url>,
    /// Optional owner of the derived branch.
    pub derived_owner: Option<String>,
    /// Optional flag to automatically merge the proposal.
    pub auto_merge: Option<bool>,
}

/// Errors that can occur during publishing.
#[derive(Debug)]
pub enum PublishError {
    /// A failure occurred with a specific code and description.
    Failure {
        /// Error code that indicates the type of failure.
        code: String,
        /// Detailed description of the failure.
        description: String,
    },
    /// Nothing to do, with a reason.
    NothingToDo(String),
    /// The branch is already being used.
    BranchBusy(url::Url),
    /// Database error occurred.
    DatabaseError(sqlx::Error),
    /// Service temporarily unavailable.
    ServiceUnavailable(String),
}

impl PublishError {
    /// Get the error code.
    ///
    /// # Returns
    /// The error code as a string
    pub fn code(&self) -> &str {
        match self {
            PublishError::Failure { code, .. } => code,
            PublishError::NothingToDo(_) => "nothing-to-do",
            PublishError::BranchBusy(_) => "branch-busy",
            PublishError::DatabaseError(_) => "database-error",
            PublishError::ServiceUnavailable(_) => "service-unavailable",
        }
    }

    /// Get the error description.
    ///
    /// # Returns
    /// The error description as a string
    pub fn description(&self) -> &str {
        match self {
            PublishError::Failure { description, .. } => description,
            PublishError::NothingToDo(description) => description,
            PublishError::BranchBusy(_) => "Branch is busy",
            PublishError::DatabaseError(_) => "Database error",
            PublishError::ServiceUnavailable(msg) => msg,
        }
    }
}

impl serde::Serialize for PublishError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            PublishError::Failure { code, description } => {
                let mut state = serializer.serialize_struct("PublishError", 2)?;
                state.serialize_field("code", code)?;
                state.serialize_field("description", description)?;
                state.end()
            }
            PublishError::NothingToDo(description) => {
                let mut state = serializer.serialize_struct("PublishError", 2)?;
                state.serialize_field("code", "nothing-to-do")?;
                state.serialize_field("description", description)?;
                state.end()
            }
            PublishError::BranchBusy(url) => {
                let mut state = serializer.serialize_struct("PublishError", 2)?;
                state.serialize_field("code", "branch-busy")?;
                state.serialize_field("description", &format!("Branch is busy: {}", url))?;
                state.end()
            }
            PublishError::DatabaseError(e) => {
                let mut state = serializer.serialize_struct("PublishError", 2)?;
                state.serialize_field("code", "database-error")?;
                state.serialize_field("description", &e.to_string())?;
                state.end()
            }
            PublishError::ServiceUnavailable(msg) => {
                let mut state = serializer.serialize_struct("PublishError", 2)?;
                state.serialize_field("code", "service-unavailable")?;
                state.serialize_field("description", msg)?;
                state.end()
            }
        }
    }
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            PublishError::Failure { code, description } => {
                write!(f, "PublishError::Failure: {}: {}", code, description)
            }
            PublishError::NothingToDo(description) => {
                write!(f, "PublishError::PublishNothingToDo: {}", description)
            }
            PublishError::BranchBusy(url) => {
                write!(f, "PublishError::BranchBusy: Branch is busy: {}", url)
            }
            PublishError::DatabaseError(e) => {
                write!(f, "PublishError::DatabaseError: {}", e)
            }
            PublishError::ServiceUnavailable(msg) => {
                write!(f, "PublishError::ServiceUnavailable: {}", msg)
            }
        }
    }
}

impl std::error::Error for PublishError {}

impl From<sqlx::Error> for PublishError {
    fn from(e: sqlx::Error) -> Self {
        PublishError::DatabaseError(e)
    }
}

/// Result of a publish operation.
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub struct PublishOneResult {
    /// The URL of the created merge proposal, if any.
    proposal_url: Option<url::Url>,
    /// The web URL of the created merge proposal, if any.
    proposal_web_url: Option<url::Url>,
    /// Whether the merge proposal is new.
    is_new: Option<bool>,
    /// The name of the branch.
    branch_name: String,
    /// The URL of the target branch.
    target_branch_url: url::Url,
    /// The web URL of the target branch, if any.
    target_branch_web_url: Option<url::Url>,
    /// The mode of the publish operation.
    mode: Mode,
}

impl PublishOneResult {
    /// URL of the created or updated merge proposal, if any.
    pub fn proposal_url(&self) -> Option<&url::Url> {
        self.proposal_url.as_ref()
    }

    /// Whether the proposal is brand new (vs. updated in place).
    pub fn is_new(&self) -> Option<bool> {
        self.is_new
    }

    /// Branch name on the source side.
    pub fn branch_name(&self) -> &str {
        &self.branch_name
    }

    /// Target branch URL after publishing.
    pub fn target_branch_url(&self) -> &url::Url {
        &self.target_branch_url
    }

    /// Optional human-friendly web URL of the target branch.
    pub fn target_branch_web_url(&self) -> Option<&url::Url> {
        self.target_branch_web_url.as_ref()
    }

    /// Mode the publisher actually used.
    pub fn mode(&self) -> Mode {
        self.mode
    }
}

/// Worker for publishing changes.
#[derive(Clone)]
pub struct PublishWorker {
    /// Optional path to the template environment.
    pub template_env_path: Option<PathBuf>,
    /// Optional external URL for the publish operation.
    pub external_url: Option<url::Url>,
    /// URL of the differ service.
    pub differ_url: url::Url,
    /// Redis manager for pub/sub operations.
    pub redis_manager: Option<Arc<janitor::redis::RedisManager>>,
    /// Optional lock manager for coordinating publish operations.
    pub lock_manager: Option<rslock::LockManager>,
}

impl PublishWorker {
    /// Create a new publish worker.
    ///
    /// # Arguments
    /// * `template_env_path` - Optional path to the template environment
    /// * `external_url` - Optional external URL for the publish operation
    /// * `differ_url` - URL of the differ service
    /// * `lock_manager` - Optional lock manager for coordinating publish operations
    ///
    /// # Returns
    /// A new PublishWorker instance
    pub fn new(
        template_env_path: Option<PathBuf>,
        external_url: Option<url::Url>,
        differ_url: url::Url,
        redis_manager: Option<Arc<janitor::redis::RedisManager>>,
        lock_manager: Option<rslock::LockManager>,
    ) -> Self {
        Self {
            template_env_path,
            external_url,
            differ_url,
            redis_manager,
            lock_manager,
        }
    }

    /// Publish a single run in some form.
    ///
    /// # Arguments
    /// * `campaign` - The campaign name
    /// * `command` - Command that was run
    /// Publish a single run.
    ///
    /// Takes `&self` rather than `&mut self`: the body only reads
    /// from `self.template_env_path`, `self.lock_manager`, and
    /// `self.redis_manager`. Keeping the receiver immutable lets
    /// callers like `check_existing_mp` hold a `&PublishWorker` from
    /// `AppState` without needing exclusive access.
    #[allow(clippy::too_many_arguments)]
    pub async fn publish_one(
        &self,
        campaign: &janitor_types::Campaign,
        codebase: &CodebaseName,
        command: &str,
        target_branch_url: &url::Url,
        mode: Mode,
        role: &str,
        revision: &RevisionId,
        log_id: &RunId,
        unchanged_id: Option<&RunId>,
        derived_branch_name: &str,
        rate_limit_bucket: Option<&str>,
        vcs_manager: &dyn VcsManager,
        mut bucket_rate_limiter: Option<&mut dyn RateLimiter>,
        require_binary_diff: bool,
        allow_create_proposal: bool,
        reviewers: Option<Vec<&str>>,
        tags: Option<Vec<(String, RevisionId)>>,
        commit_message_template: Option<&str>,
        title_template: Option<&str>,
        labels: &[String],
        codemod_result: &serde_json::Value,
        existing_mp_url: Option<&url::Url>,
        extra_context: Option<&serde_json::Value>,
        derived_owner: Option<&str>,
        auto_merge: Option<bool>,
    ) -> Result<PublishOneResult, PublishError> {
        let local_branch_url =
            vcs_manager.get_branch_url(codebase, &format!("{}/{}", campaign, role));

        let request = PublishOneRequest {
            campaign: campaign.clone(),
            command: command.to_owned(),
            codemod_result: codemod_result.clone(),
            target_branch_url: target_branch_url.clone(),
            source_branch_url: local_branch_url,
            existing_mp_url: existing_mp_url.cloned(),
            derived_branch_name: derived_branch_name.to_owned(),
            mode,
            role: role.to_owned(),
            log_id: log_id.clone(),
            unchanged_id: unchanged_id.cloned(),
            require_binary_diff,
            allow_create_proposal,
            external_url: self.external_url.clone(),
            differ_url: self.differ_url.clone(),
            revision_id: revision.clone(),
            reviewers: reviewers.map(|r| r.iter().map(|s| s.to_string()).collect()),
            commit_message_template: commit_message_template.map(|s| s.to_string()),
            title_template: title_template.map(|s| s.to_string()),
            labels: labels.to_vec(),
            extra_context: extra_context.cloned(),
            tags: tags.map(|t| t.into_iter().collect()),
            derived_owner: derived_owner.map(|s| s.to_string()),
            auto_merge,
        };

        let template_env_path = self.template_env_path.clone();
        let lock_manager = self.lock_manager.clone();
        // Keep the lock owned by the task while blocking work is in progress,
        // even if the caller stops waiting for the result.
        let result = tokio::spawn(async move {
            if let Some(lock_manager) = lock_manager {
                let target_branch_url = request.target_branch_url.clone();
                lock_manager
                    .using(
                        format!("publish:{}", target_branch_url).as_bytes(),
                        std::time::Duration::from_secs(60),
                        async || publish_one::run_publish_task(template_env_path, request).await,
                    )
                    .await
                    .map_err(|_| PublishError::BranchBusy(target_branch_url))?
            } else {
                publish_one::run_publish_task(template_env_path, request).await
            }
        })
        .await
        .map_err(|e| PublishError::Failure {
            code: "publisher-invalid-response".to_string(),
            description: e.to_string(),
        })??;

        if result.proposal_url.is_some() && result.is_new.unwrap_or(false) {
            // Publish merge proposal event to Redis
            if let Some(redis_manager) = self.redis_manager.as_ref() {
                let event = crate::redis::MergeProposalEvent {
                    url: result
                        .proposal_url
                        .clone()
                        .expect("proposal_url just checked to be Some"),
                    web_url: result.proposal_web_url.clone(),
                    status: janitor_types::publish::MergeProposalStatus::Open,
                    codebase: codebase.clone(),
                    campaign: campaign.clone(),
                    target_branch_url: Some(result.target_branch_url.clone()),
                    target_branch_web_url: result.target_branch_web_url.clone(),
                    timestamp: chrono::Utc::now(),
                };

                let publisher = crate::redis::RedisPublisher::new(redis_manager.clone());
                if let Err(e) = publisher.publish_merge_proposal(&event).await {
                    log::warn!("Failed to publish merge proposal event to Redis: {}", e);
                }
            }

            if let Some(bucket) = rate_limit_bucket {
                if let Some(rate_limiter) = bucket_rate_limiter.as_mut() {
                    rate_limiter.inc(bucket);
                }
            }
        }

        Ok(result)
    }
}

/// Check if a run is sufficient to create a merge proposal based on its value.
///
/// # Arguments
/// * `campaign_config` - The campaign configuration
/// * `run_value` - The value associated with the run
///
/// # Returns
/// `true` if the run is sufficient to create a merge proposal, `false` otherwise
pub fn run_sufficient_for_proposal(campaign_config: &Campaign, run_value: Option<i32>) -> bool {
    if let (Some(run_value), Some(threshold)) =
        (run_value, &campaign_config.merge_proposal.value_threshold)
    {
        run_value >= *threshold
    } else {
        // Assume yes, if the run doesn't have an associated value or if there is no threshold configured.
        true
    }
}

/// Compute the derived branch name to use for a published run.
///
/// * Single-branch runs use `campaign.branch_name`.
/// * Multi-branch runs append `/<role>` to disambiguate.
/// * When the codebase shares a hosting URL with another codebase,
///   append `/<codebase>` so the names don't collide on the forge.
pub async fn derived_branch_name(
    conn: &sqlx::PgPool,
    campaign_config: &Campaign,
    run: &janitor::state::Run,
    role: &str,
) -> Result<String, sqlx::Error> {
    let campaign_branch = campaign_config
        .branch_name
        .clone()
        .or_else(|| campaign_config.name.clone())
        .unwrap_or_default();

    let result_branch_count = run.result_branches.as_ref().map(|b| b.len()).unwrap_or(0);
    let base = if result_branch_count == 1 {
        campaign_branch
    } else {
        format!("{}/{}", campaign_branch, role)
    };

    let cotenants = match run.branch_url.as_deref() {
        Some(branch_url) => has_cotenants(conn, &run.codebase, branch_url).await?,
        None => Some(false),
    };

    if cotenants == Some(true) {
        Ok(format!("{}/{}", base, run.codebase))
    } else {
        Ok(base)
    }
}

/// Return whether `codebase` shares its branch URL with any other codebase.
///
/// * `Some(true)`: the URL is reused by a different codebase (either
///   several rows match, or the single matching row is a different name).
/// * `Some(false)`: the URL is uniquely owned by `codebase`.
/// * `None`: no rows matched, so we can't tell.
async fn has_cotenants(
    conn: &sqlx::PgPool,
    codebase: &CodebaseName,
    branch_url: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let url = match url::Url::parse(branch_url) {
        Ok(u) => breezyshim::urlutils::split_segment_parameters(&u)
            .0
            .to_string(),
        Err(_) => branch_url.to_string(),
    };

    let rows: Vec<(CodebaseName,)> =
        sqlx::query_as("SELECT name FROM codebase WHERE branch_url = $1 OR url = $1")
            .bind(url.trim_end_matches('/'))
            .fetch_all(conn)
            .await?;

    Ok(match rows.len() {
        0 => {
            log::warn!(
                "Unable to figure out if {} has cotenants on {}",
                codebase,
                url
            );
            None
        }
        1 => Some(&rows[0].0 != codebase),
        _ => Some(true),
    })
}

/// Get the URL for a role branch.
///
/// # Arguments
/// * `url` - The base URL
/// * `remote_branch_name` - Optional name of the remote branch
///
/// # Returns
/// The URL for the role branch
pub fn role_branch_url(url: &url::Url, remote_branch_name: Option<&str>) -> url::Url {
    if let Some(remote_branch_name) = remote_branch_name {
        let Some((base_url, mut params)) = split_segment_parameters(url) else {
            return url.clone();
        };

        params.insert(
            "branch".to_owned(),
            breezyshim::urlutils::escape_utf8(remote_branch_name, Some("")),
        );

        breezyshim::urlutils::join_segment_parameters(&base_url, params)
    } else {
        url.clone()
    }
}

/// Split the segment parameters off `url`, ignoring any trailing slash.
fn split_segment_parameters(url: &url::Url) -> Option<(url::Url, HashMap<String, String>)> {
    let url = url.as_str().trim_end_matches('/').parse().ok()?;
    Some(breezyshim::urlutils::split_segment_parameters(&url))
}

/// Build the HTTP client the publisher shares between requests.
///
/// Wraps the inner reqwest client with middleware that records a span
/// per request and injects the W3C traceparent header so downstream
/// services can continue the trace.
pub fn http_client() -> reqwest::Result<reqwest_middleware::ClientWithMiddleware> {
    let inner = reqwest::Client::builder()
        .user_agent(janitor::utils::service_user_agent("publish"))
        .build()?;
    Ok(janitor::http::client_from(inner))
}

/// Resolve redirects for a URL to get the canonical URL.
///
/// # Arguments
/// * `client` - The HTTP client to send the request with
/// * `url` - The URL to resolve
///
/// # Returns
/// The canonical URL after following redirects, or the original URL if resolution fails
async fn resolve_redirects(
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &url::Url,
) -> url::Url {
    // Only attempt redirect resolution for HTTP/HTTPS URLs
    if !url.scheme().starts_with("http") {
        return url.clone();
    }

    if let Ok(response) = client.head(url.as_str()).send().await {
        if let Ok(final_url) = url::Url::parse(response.url().as_str()) {
            return final_url;
        }
    }

    // Return original URL if redirect resolution fails
    url.clone()
}

/// Check if two branch URLs refer to the same branch.
///
/// # Arguments
/// * `url_a` - The first branch URL
/// * `url_b` - The second branch URL
/// * `possible_transports` - Optional list of transports to reuse
/// * `client` - The HTTP client to follow redirects with
///
/// # Returns
/// `Ok(true)` if the branches match, `Ok(false)` if not or if one is missing,
/// or the error from opening either branch
#[allow(clippy::result_large_err)] // BranchOpenError comes from silver-platter, not our choice.
pub async fn branches_match(
    url_a: Option<&url::Url>,
    url_b: Option<&url::Url>,
    mut possible_transports: Option<&mut Vec<breezyshim::transport::Transport>>,
    client: &reqwest_middleware::ClientWithMiddleware,
) -> Result<bool, silver_platter::vcs::BranchOpenError> {
    use silver_platter::vcs::{open_branch, BranchOpenError};
    if url_a == url_b {
        return Ok(true);
    }
    let (url_a, url_b) = match (url_a, url_b) {
        (Some(a), Some(b)) => (a, b),
        _ => return Ok(false),
    };
    let (Some((base_url_a, _)), Some((base_url_b, _))) = (
        split_segment_parameters(url_a),
        split_segment_parameters(url_b),
    ) else {
        return Ok(false);
    };
    // Support following redirects by normalizing URLs
    let normalized_url_a = resolve_redirects(client, &base_url_a).await;
    let normalized_url_b = resolve_redirects(client, &base_url_b).await;

    if normalized_url_a.to_string().trim_end_matches('/')
        != normalized_url_b.to_string().trim_end_matches('/')
    {
        return Ok(false);
    }
    let branch_a = match open_branch(url_a, possible_transports.as_deref_mut(), None, None) {
        Ok(branch) => branch,
        Err(BranchOpenError::Missing { .. }) => return Ok(false),
        Err(e) => return Err(e),
    };
    let branch_b = match open_branch(url_b, possible_transports, None, None) {
        Ok(branch) => branch,
        Err(BranchOpenError::Missing { .. }) => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(branch_a.name() == branch_b.name())
}

/// Get the URL for a user who merged a branch.
///
/// # Arguments
/// * `url` - The branch URL
/// * `user` - The username
///
/// # Returns
/// The user's URL, or None if not available
pub fn get_merged_by_user_url(url: &url::Url, user: &str) -> Result<Option<url::Url>, BrzError> {
    let hostname = if let Some(host) = url.host_str() {
        host
    } else {
        return Ok(None);
    };

    let forge = match breezyshim::forge::get_forge_by_hostname(hostname) {
        Ok(forge) => forge,
        Err(BrzError::UnsupportedForge(..)) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(forge.get_user_url(user)?))
}

/// Process the publish queue in a loop.
///
/// # Arguments
/// * `state` - The application state
/// * `interval` - The interval at which to process the queue
/// * `auto_publish` - Whether to automatically publish changes
/// * `push_limit` - Optional limit on the number of pushes
/// * `modify_mp_limit` - Optional limit on the number of merge proposals to modify
/// * `require_binary_diff` - Whether to require binary diffs
pub async fn process_queue_loop(
    state: Arc<AppState>,
    interval: chrono::Duration,
    auto_publish: bool,
    push_limit: Option<usize>,
    modify_mp_limit: Option<i32>,
    require_binary_diff: bool,
) {
    queue::process_queue_loop(
        state,
        interval,
        auto_publish,
        push_limit,
        modify_mp_limit,
        require_binary_diff,
    )
    .await;
}

/// Publish all pending ready changes.
///
/// # Arguments
/// * `state` - The application state
/// * `push_limit` - Optional limit on the number of pushes
/// * `require_binary_diff` - Whether to require binary diffs
///
/// # Returns
/// Ok(()) if successful, or a PublishError
pub async fn publish_pending_ready(
    state: Arc<AppState>,
    push_limit: Option<usize>,
    require_binary_diff: bool,
) -> Result<(), PublishError> {
    queue::publish_pending_ready(state, push_limit, require_binary_diff).await
}

/// Refresh the counts of merge proposals per bucket.
///
/// # Arguments
/// * `state` - The application state
///
/// # Returns
/// Ok(()) if successful, or a sqlx::Error
pub async fn refresh_bucket_mp_counts(state: Arc<AppState>) -> Result<(), sqlx::Error> {
    let mut per_bucket: HashMap<
        janitor_types::publish::MergeProposalStatus,
        HashMap<String, usize>,
    > = HashMap::new();

    let rows = sqlx::query_as::<_, (Option<String>, MergeProposalStatus, i64)>(
        r#"
        SELECT
        rate_limit_bucket AS rate_limit_bucket,
        status AS status,
        count(*) as c
        FROM merge_proposal
        GROUP BY 1, 2
        "#,
    )
    .fetch_all(&state.conn)
    .await?;

    for (bucket, status, count) in rows {
        let counts = per_bucket.entry(status).or_default();
        if let Some(bucket) = bucket {
            counts.insert(bucket, count as usize);
        }
    }
    if let Ok(mut limiter) = state.bucket_rate_limiter.lock() {
        limiter.set_mps_per_bucket(&per_bucket);
    } else {
        log::error!("Failed to acquire bucket rate limiter lock");
    }
    Ok(())
}

/// Listen to the runner for new changes to publish.
///
/// # Arguments
/// * `state` - The application state
pub async fn listen_to_runner(
    state: Arc<AppState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let redis_manager = state
        .redis_manager
        .clone()
        .ok_or_else(|| "Redis manager not configured")?;
    let subscriber = redis::RedisSubscriber::new(redis_manager);
    subscriber.listen_to_runner(state).await?;
    Ok(())
}

fn join_err(e: tokio::task::JoinError) -> BrzError {
    log::warn!("Task join error: {}", e);
    BrzError::Other(PyErr::new::<PyRuntimeError, _>("Task join error"))
}

/// Post `comment` (if any) on a merge proposal and close it.
///
/// A failure to post the comment is logged but non-fatal; errors closing
/// the proposal, including PermissionDenied, are returned.
pub async fn post_comment_and_close(
    mp: &breezyshim::forge::MergeProposal,
    mp_url: &url::Url,
    comment: Option<&str>,
) -> Result<(), BrzError> {
    if let Some(comment_text) = comment {
        log::info!("{}: {}", mp_url, comment_text);
        let post_result = tokio::task::spawn_blocking({
            let mp = mp.clone();
            let comment = comment_text.to_string();
            move || mp.post_comment(&comment)
        })
        .await
        .map_err(join_err)?;
        match post_result {
            Ok(()) => {}
            Err(BrzError::PermissionDenied(_, msg)) => {
                log::warn!(
                    "Permission denied posting comment to {}: {}",
                    mp_url,
                    msg.unwrap_or_default()
                );
            }
            Err(e) => log::warn!("Failed to post comment to {}: {}", mp_url, e),
        }
    }

    let close_result = tokio::task::spawn_blocking({
        let mp = mp.clone();
        move || mp.close()
    })
    .await
    .map_err(join_err)?;
    if let Err(BrzError::PermissionDenied(_, msg)) = &close_result {
        log::warn!(
            "Permission denied closing merge request {}: {}",
            mp_url,
            msg.as_deref().unwrap_or("")
        );
    }
    close_result
}

/// Record a merge proposal as `status` (abandoned or applied), then
/// post `comment` on it and close it.
#[allow(clippy::too_many_arguments)]
pub async fn close_mp(
    proposal_info_manager: &mut proposal_info::ProposalInfoManager,
    mp: &breezyshim::forge::MergeProposal,
    status: janitor_types::publish::MergeProposalStatus,
    revision: &RevisionId,
    codebase: Option<&CodebaseName>,
    target_branch_url: &str,
    campaign: Option<&janitor_types::Campaign>,
    can_be_merged: Option<bool>,
    rate_limit_bucket: Option<&str>,
    comment: Option<&str>,
) -> Result<(), BrzError> {
    let mp_url = mp.url()?;

    proposal_info_manager
        .update_proposal_info(
            mp,
            status,
            Some(revision),
            codebase,
            &url::Url::parse(target_branch_url).map_err(|e| {
                BrzError::Other(PyErr::new::<PyRuntimeError, _>(format!(
                    "URL parse error: {}",
                    e
                )))
            })?,
            campaign,
            can_be_merged,
            rate_limit_bucket,
        )
        .await
        .map_err(|e| {
            BrzError::Other(PyErr::new::<PyRuntimeError, _>(format!(
                "Database error: {}",
                e
            )))
        })?;

    post_comment_and_close(mp, &mp_url, comment).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn test_next_publish_try_time() {
        let finish_time = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(
            next_publish_try_time(finish_time, &crate::state::PublishAttempts::default()),
            finish_time
        );
        // Long after the run finished, the delay still applies.
        let last = Utc.with_ymd_and_hms(2024, 3, 1, 12, 0, 0).unwrap();
        assert_eq!(
            next_publish_try_time(
                finish_time,
                &crate::state::PublishAttempts {
                    count: 2,
                    last: Some(last),
                }
            ),
            Utc.with_ymd_and_hms(2024, 3, 1, 16, 0, 0).unwrap()
        );
    }

    #[test]
    fn test_calculate_next_try_time_zero_attempts() {
        let finish_time = Utc::now();
        let next_try_time = calculate_next_try_time(finish_time, 0);
        assert_eq!(finish_time, next_try_time);
    }

    #[test]
    fn test_calculate_next_try_time_exponential_backoff() {
        let finish_time = Utc::now();
        assert_eq!(
            calculate_next_try_time(finish_time, 1),
            finish_time + chrono::Duration::hours(2)
        );
        assert_eq!(
            calculate_next_try_time(finish_time, 2),
            finish_time + chrono::Duration::hours(4)
        );
        assert_eq!(
            calculate_next_try_time(finish_time, 3),
            finish_time + chrono::Duration::hours(8)
        );
        assert_eq!(
            calculate_next_try_time(finish_time, 4),
            finish_time + chrono::Duration::hours(16)
        );
    }

    #[test]
    fn test_calculate_next_try_time_max_7_days() {
        let finish_time = Utc::now();
        // 2^10 = 1024 hours, but capped at 7*24 = 168 hours
        let next_try_time = calculate_next_try_time(finish_time, 10);
        assert_eq!(next_try_time, finish_time + chrono::Duration::days(7));
        // Even higher attempts should also be capped
        let next_try_time = calculate_next_try_time(finish_time, 20);
        assert_eq!(next_try_time, finish_time + chrono::Duration::days(7));
    }

    #[test]
    fn test_calculate_next_try_time_monotonically_increasing() {
        let finish_time = Utc::now();
        let mut prev = finish_time;
        for i in 0..=10 {
            let next = calculate_next_try_time(finish_time, i);
            assert!(
                next >= prev,
                "attempt {} should be >= attempt {}",
                i,
                i.saturating_sub(1)
            );
            prev = next;
        }
    }

    #[test]
    fn test_publish_error_failure_code() {
        let err = PublishError::Failure {
            code: "merge-conflict".to_string(),
            description: "Could not merge".to_string(),
        };
        assert_eq!(err.code(), "merge-conflict");
        assert_eq!(err.description(), "Could not merge");
    }

    #[test]
    fn test_publish_error_nothing_to_do() {
        let err = PublishError::NothingToDo("No changes detected".to_string());
        assert_eq!(err.code(), "nothing-to-do");
        assert_eq!(err.description(), "No changes detected");
    }

    #[test]
    fn test_publish_error_branch_busy() {
        let url = url::Url::parse("https://github.com/foo/bar").unwrap();
        let err = PublishError::BranchBusy(url);
        assert_eq!(err.code(), "branch-busy");
        assert_eq!(err.description(), "Branch is busy");
    }

    #[test]
    fn test_publish_error_display() {
        let err = PublishError::Failure {
            code: "merge-conflict".to_string(),
            description: "Could not merge".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "PublishError::Failure: merge-conflict: Could not merge"
        );

        let err = PublishError::NothingToDo("No changes".to_string());
        assert_eq!(
            err.to_string(),
            "PublishError::PublishNothingToDo: No changes"
        );

        let url = url::Url::parse("https://github.com/foo/bar").unwrap();
        let err = PublishError::BranchBusy(url);
        assert_eq!(
            err.to_string(),
            "PublishError::BranchBusy: Branch is busy: https://github.com/foo/bar"
        );
    }

    #[test]
    fn test_publish_error_serialize() {
        let err = PublishError::Failure {
            code: "merge-conflict".to_string(),
            description: "Could not merge".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"code":"merge-conflict","description":"Could not merge"}"#
        );

        let err = PublishError::NothingToDo("No changes".to_string());
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"code":"nothing-to-do","description":"No changes"}"#
        );

        let url = url::Url::parse("https://github.com/foo/bar").unwrap();
        let err = PublishError::BranchBusy(url);
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"code":"branch-busy","description":"Branch is busy: https://github.com/foo/bar"}"#
        );
    }

    #[test]
    fn test_publish_one_request_serde() {
        let request = PublishOneRequest {
            campaign: janitor_types::Campaign::new("lintian-fixes").unwrap(),
            target_branch_url: url::Url::parse("https://salsa.debian.org/foo/bar").unwrap(),
            role: "main".to_string(),
            log_id: RunId::new("log-123").unwrap(),
            reviewers: Some(vec!["alice".to_string()]),
            revision_id: breezyshim::RevisionId::from(b"rev-1".to_vec()),
            unchanged_id: Some(RunId::new("unchanged-456").unwrap()),
            require_binary_diff: true,
            differ_url: url::Url::parse("https://differ.example.com").unwrap(),
            derived_branch_name: "lintian-fixes".to_string(),
            tags: None,
            allow_create_proposal: true,
            source_branch_url: url::Url::parse("https://salsa.debian.org/fork/bar").unwrap(),
            codemod_result: serde_json::json!({"applied": 3}),
            commit_message_template: Some("Fix lintian issues".to_string()),
            title_template: Some("Fix lintian issues in {{source}}".to_string()),
            labels: vec!["automated".to_string()],
            existing_mp_url: None,
            extra_context: None,
            mode: Mode::Propose,
            command: "lintian-brush".to_string(),
            external_url: None,
            derived_owner: None,
            auto_merge: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        let roundtripped: PublishOneRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtripped.campaign, "lintian-fixes");
        assert_eq!(roundtripped.mode, Mode::Propose);
        assert_eq!(roundtripped.require_binary_diff, true);
        assert_eq!(roundtripped.reviewers, Some(vec!["alice".to_string()]));
    }

    #[test]
    fn test_publish_one_result_serde() {
        let result = PublishOneResult {
            proposal_url: Some(url::Url::parse("https://github.com/foo/bar/pull/1").unwrap()),
            proposal_web_url: Some(url::Url::parse("https://github.com/foo/bar/pull/1").unwrap()),
            is_new: Some(true),
            branch_name: "lintian-fixes".to_string(),
            target_branch_url: url::Url::parse("https://github.com/foo/bar").unwrap(),
            target_branch_web_url: None,
            mode: Mode::Propose,
        };
        let json = serde_json::to_string(&result).unwrap();
        let roundtripped: PublishOneResult = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtripped.branch_name, "lintian-fixes");
        assert_eq!(roundtripped.is_new, Some(true));
        assert_eq!(roundtripped.mode, Mode::Propose);
        assert!(roundtripped.proposal_url.is_some());
    }

    #[test]
    fn test_check_mp_error_display() {
        let err = CheckMpError::NoRunForMergeProposal(
            url::Url::parse("https://github.com/foo/bar/pull/1").unwrap(),
        );
        assert_eq!(
            err.to_string(),
            "No run for merge proposal: https://github.com/foo/bar/pull/1"
        );

        let err = CheckMpError::BranchRateLimited {
            retry_after: Some(chrono::Duration::minutes(30)),
        };
        assert_eq!(err.to_string(), "Branch is rate limited");

        let err = CheckMpError::UnexpectedHttpStatus;
        assert_eq!(err.to_string(), "Unexpected HTTP status");

        let err = CheckMpError::ForgeLoginRequired;
        assert_eq!(err.to_string(), "Forge login required");
    }

    #[test]
    fn test_debdiff_error_display() {
        let err = DebdiffError::MissingRun("run-123".to_string());
        assert_eq!(err.to_string(), "Missing run: run-123");

        let err = DebdiffError::NoUnchangedRun;
        assert_eq!(err.to_string(), "No unchanged run to compare against yet");

        let err = DebdiffError::Unavailable("service down".to_string());
        assert_eq!(err.to_string(), "Unavailable: service down");
    }

    #[test]
    fn test_get_debdiff_without_unchanged_id_skips_the_request() {
        // The differ has no route for a missing control run, so get_debdiff
        // must report it directly rather than making a request that can
        // only ever come back as an unrelated 404. A URL that refuses
        // connections proves no request was attempted: any other error
        // variant here would mean one was. This is also the normal state
        // for a codebase's first-ever run, not a differ failure, so it
        // gets its own variant rather than an empty MissingRun id.
        let differ_url = url::Url::parse("http://127.0.0.1:1").unwrap();
        let err = get_debdiff(&differ_url, None, &RunId::new("log-123").unwrap()).unwrap_err();
        assert!(matches!(err, DebdiffError::NoUnchangedRun));
        assert_eq!(err.to_string(), "No unchanged run to compare against yet");
    }

    #[test]
    fn test_run_sufficient_for_proposal_no_threshold() {
        // When there's no threshold configured, should always be sufficient
        let config_text = r#"name: "test" command: "test-cmd""#;
        let config: janitor::config::Campaign =
            protobuf::text_format::parse_from_str(config_text).unwrap();
        assert!(run_sufficient_for_proposal(&config, Some(0)));
        assert!(run_sufficient_for_proposal(&config, Some(100)));
        assert!(run_sufficient_for_proposal(&config, None));
    }

    #[test]
    fn test_run_sufficient_for_proposal_with_threshold() {
        let config_text =
            r#"name: "test" command: "test-cmd" merge_proposal { value_threshold: 50 }"#;
        let config: janitor::config::Campaign =
            protobuf::text_format::parse_from_str(config_text).unwrap();
        assert!(run_sufficient_for_proposal(&config, Some(50)));
        assert!(run_sufficient_for_proposal(&config, Some(100)));
        assert!(!run_sufficient_for_proposal(&config, Some(10)));
        // None value with threshold should still be true (assume yes)
        assert!(run_sufficient_for_proposal(&config, None));
    }

    #[test]
    fn test_role_branch_url_no_branch() {
        let url = url::Url::parse("https://example.com/repo").unwrap();
        let result = role_branch_url(&url, None);
        assert_eq!(result, url);
    }

    // --- consider_publish_run pure helper tests ---

    fn ub(role: &str, mode: Option<&str>) -> crate::state::UnpublishedBranch {
        crate::state::UnpublishedBranch {
            role: role.to_string(),
            remote_name: None,
            base_revision: None,
            revision: None,
            publish_mode: mode.map(str::to_string),
            max_frequency_days: None,
            name: None,
        }
    }

    #[test]
    fn test_wants_push_mode_empty() {
        assert!(!wants_push_mode(&[]));
    }

    #[test]
    fn test_wants_push_mode_only_propose() {
        assert!(!wants_push_mode(&[ub("main", Some("propose"))]));
    }

    #[test]
    fn test_wants_push_mode_push() {
        assert!(wants_push_mode(&[ub("main", Some("push"))]));
    }

    #[test]
    fn test_wants_push_mode_attempt_push() {
        assert!(wants_push_mode(&[ub("main", Some("attempt-push"))]));
    }

    #[test]
    fn test_wants_push_mode_mixed_picks_up_push() {
        assert!(wants_push_mode(&[
            ub("aux", Some("propose")),
            ub("main", Some("push")),
        ]));
    }

    #[test]
    fn test_wants_push_mode_none_mode_is_ignored() {
        assert!(!wants_push_mode(&[ub("main", None)]));
    }

    #[test]
    fn test_should_skip_for_push_limit_no_limit() {
        assert!(!should_skip_for_push_limit(true, None));
        assert!(!should_skip_for_push_limit(false, None));
    }

    #[test]
    fn test_should_skip_for_push_limit_zero_with_push() {
        assert!(should_skip_for_push_limit(true, Some(0)));
    }

    #[test]
    fn test_should_skip_for_push_limit_zero_without_push() {
        // No branch wants push -> the budget doesn't matter.
        assert!(!should_skip_for_push_limit(false, Some(0)));
    }

    #[test]
    fn test_should_skip_for_push_limit_positive() {
        // Positive limit means budget remaining, never skip.
        assert!(!should_skip_for_push_limit(true, Some(5)));
        assert!(!should_skip_for_push_limit(false, Some(5)));
    }

    #[test]
    fn test_previous_mp_blocks_publish_empty() {
        assert!(!previous_mp_blocks_publish(&[]));
    }

    #[test]
    fn test_previous_mp_blocks_publish_rejected() {
        let statuses = vec![("https://mp/1".to_string(), MergeProposalStatus::Rejected)];
        assert!(previous_mp_blocks_publish(&statuses));
    }

    #[test]
    fn test_previous_mp_blocks_publish_closed() {
        let statuses = vec![("https://mp/1".to_string(), MergeProposalStatus::Closed)];
        assert!(previous_mp_blocks_publish(&statuses));
    }

    #[test]
    fn test_previous_mp_blocks_publish_open_does_not_block() {
        let statuses = vec![
            ("https://mp/1".to_string(), MergeProposalStatus::Open),
            ("https://mp/2".to_string(), MergeProposalStatus::Merged),
        ];
        assert!(!previous_mp_blocks_publish(&statuses));
    }

    #[test]
    fn test_previous_mp_blocks_publish_any_blocking_wins() {
        // If one MP was rejected and another is still open, we
        // should still skip - Python checks `any`.
        let statuses = vec![
            ("https://mp/1".to_string(), MergeProposalStatus::Open),
            ("https://mp/2".to_string(), MergeProposalStatus::Rejected),
        ];
        assert!(previous_mp_blocks_publish(&statuses));
    }

    #[test]
    fn test_resolve_target_branch_url_explicit() {
        assert_eq!(
            resolve_target_branch_url(Some("https://target/r"), "https://run/r"),
            "https://target/r"
        );
    }

    #[test]
    fn test_resolve_target_branch_url_falls_back_when_none() {
        assert_eq!(
            resolve_target_branch_url(None, "https://run/r"),
            "https://run/r"
        );
    }

    #[test]
    fn test_should_skip_main_after_aux_failure_no_aux() {
        let modes: HashMap<String, Option<Mode>> = HashMap::new();
        assert!(!should_skip_main_after_aux_failure("main", &modes));
    }

    #[test]
    fn test_should_skip_main_after_aux_failure_aux_succeeded() {
        let mut modes: HashMap<String, Option<Mode>> = HashMap::new();
        modes.insert("aux".to_string(), Some(Mode::Push));
        assert!(!should_skip_main_after_aux_failure("main", &modes));
    }

    #[test]
    fn test_should_skip_main_after_aux_failure_aux_failed() {
        let mut modes: HashMap<String, Option<Mode>> = HashMap::new();
        modes.insert("aux".to_string(), None);
        assert!(should_skip_main_after_aux_failure("main", &modes));
    }

    #[test]
    fn test_should_skip_main_after_aux_failure_role_is_aux() {
        // The guard is main-only: an aux role iterating after
        // another failed aux is fine.
        let mut modes: HashMap<String, Option<Mode>> = HashMap::new();
        modes.insert("aux1".to_string(), None);
        assert!(!should_skip_main_after_aux_failure("aux2", &modes));
    }

    // --- classify_publish_failure_action tests ---

    #[test]
    fn test_classify_merge_conflict_reschedules_regular() {
        let action = classify_publish_failure_action("merge-conflict", "success", None);
        match action {
            PublishFailureAction::RescheduleRegular {
                description,
                requester,
                refresh,
            } => {
                assert!(description.is_none());
                assert!(requester.contains("merge conflict"));
                assert!(!refresh);
            }
            other => panic!("expected RescheduleRegular, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_diverged_branches_reschedules_regular() {
        let action = classify_publish_failure_action("diverged-branches", "success", None);
        match action {
            PublishFailureAction::RescheduleRegular {
                description,
                requester,
                refresh,
            } => {
                assert!(description.is_none());
                assert!(requester.contains("diverged"));
                assert!(!refresh);
            }
            other => panic!("expected RescheduleRegular, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_missing_build_diff_self_success_reschedules_refresh() {
        let action = classify_publish_failure_action("missing-build-diff-self", "success", None);
        match action {
            PublishFailureAction::RescheduleRegular {
                description,
                requester,
                refresh,
            } => {
                assert_eq!(
                    description.as_deref(),
                    Some("Missing build artifacts, rescheduling")
                );
                assert!(requester.contains("self"));
                assert!(refresh);
            }
            other => panic!("expected RescheduleRegular, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_missing_build_diff_self_failed_only_rewrites() {
        // When the run itself isn't actually success, the right
        // action is to rewrite the description, not reschedule.
        let action = classify_publish_failure_action("missing-build-diff-self", "failure", None);
        match action {
            PublishFailureAction::RewriteDescription { description } => {
                assert!(description.contains("not actually successful"));
            }
            other => panic!("expected RewriteDescription, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_missing_build_diff_control_failed_unchanged_only_rewrites() {
        // Control run for the same upstream revision exists but
        // failed -> just rewrite, don't reschedule.
        let action = classify_publish_failure_action(
            "missing-build-diff-control",
            "success",
            Some(("failure", "rev-abc")),
        );
        match action {
            PublishFailureAction::RewriteDescription { description } => {
                assert!(description.contains("last control run failed"));
                assert!(description.contains("failure"));
            }
            other => panic!("expected RewriteDescription, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_missing_build_diff_control_success_unchanged_reschedules_control() {
        // Control run exists and succeeded -> reschedule with refresh.
        let action = classify_publish_failure_action(
            "missing-build-diff-control",
            "success",
            Some(("success", "rev-abc")),
        );
        match action {
            PublishFailureAction::RescheduleControl {
                description,
                refresh,
                explicit_revision,
                requester,
            } => {
                assert!(description.contains("Rescheduling"));
                assert!(refresh);
                assert_eq!(explicit_revision, Some("rev-abc".to_string()));
                assert!(requester.contains("control"));
            }
            other => panic!("expected RescheduleControl, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_missing_build_diff_control_no_unchanged_requests_control() {
        // No control run yet -> schedule one without refresh, using
        // the run's own main_branch_revision (signaled by
        // explicit_revision: None).
        let action = classify_publish_failure_action("missing-build-diff-control", "success", None);
        match action {
            PublishFailureAction::RescheduleControl {
                description,
                refresh,
                explicit_revision,
                requester,
            } => {
                assert!(description.contains("requesting control run"));
                assert!(!refresh);
                assert_eq!(explicit_revision, None);
                assert!(requester.contains("control run"));
            }
            other => panic!("expected RescheduleControl, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_unknown_code_is_no_action() {
        assert_eq!(
            classify_publish_failure_action("some-other-error", "success", None),
            PublishFailureAction::NoAction
        );
        assert_eq!(
            classify_publish_failure_action("", "success", None),
            PublishFailureAction::NoAction
        );
    }

    // --- change_set_state_allows_publish ---

    #[test]
    fn test_change_set_state_allows_publish_publishing() {
        assert!(change_set_state_allows_publish("publishing"));
    }

    #[test]
    fn test_change_set_state_allows_publish_ready() {
        assert!(change_set_state_allows_publish("ready"));
    }

    #[test]
    fn test_change_set_state_allows_publish_other_states_block() {
        // Any state other than publishing/ready should block.
        assert!(!change_set_state_allows_publish("done"));
        assert!(!change_set_state_allows_publish("working"));
        assert!(!change_set_state_allows_publish("draft"));
        assert!(!change_set_state_allows_publish(""));
        assert!(!change_set_state_allows_publish("PUBLISHING")); // case-sensitive
    }

    // --- rate_limit_remaining ---

    #[test]
    fn test_rate_limit_remaining_both_known() {
        assert_eq!(rate_limit_remaining(Some(3), Some(10)), Some(7));
        assert_eq!(rate_limit_remaining(Some(0), Some(10)), Some(10));
        assert_eq!(rate_limit_remaining(Some(10), Some(10)), Some(0));
    }

    #[test]
    fn test_rate_limit_remaining_current_missing() {
        assert_eq!(rate_limit_remaining(None, Some(10)), None);
    }

    #[test]
    fn test_rate_limit_remaining_max_missing() {
        assert_eq!(rate_limit_remaining(Some(3), None), None);
    }

    #[test]
    fn test_rate_limit_remaining_both_missing() {
        assert_eq!(rate_limit_remaining(None, None), None);
    }

    #[test]
    fn test_rate_limit_remaining_saturates_when_current_exceeds_max() {
        // A slow race could let current_open exceed max_open
        // momentarily. Don't underflow usize - clamp at 0.
        assert_eq!(rate_limit_remaining(Some(15), Some(10)), Some(0));
    }

    // Note: The new functions (get_mp_status, abandon_mp, close_applied_mp) require
    // actual MergeProposal instances from breezyshim, which cannot be easily mocked
    // in unit tests. These functions should be tested with integration tests that
    // have access to real forge connections and database instances.

    // #[test]
    // fn test_merge_proposal_status_functions_exist() {
    //     // This test simply verifies the functions can be referenced and have the correct signatures
    //     // Actual testing requires integration tests with forge connections
    //
    //     // Verify function signatures by creating function pointers
    //     // NOTE: These are async functions, so we can't create simple function pointers
    //     // This test is disabled as it's not meaningful for async functions
    //
    //     // If we get here, the functions exist with the expected signatures
    //     assert!(true);
    // }

    // --- check_existing_mp freshness gate ---

    /// No persisted record -> can't skip; we have nothing to trust.
    #[test]
    fn test_check_existing_mp_should_skip_no_last_scanned() {
        let now = chrono::Utc::now();
        assert!(!check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Open,
            "open",
            None,
            now,
            chrono::Duration::hours(24),
        ));
    }

    /// Recent scan + matching status -> skip. The fast path that
    /// keeps the cycle sub-linear in the number of MPs we own.
    #[test]
    fn test_check_existing_mp_should_skip_recent_matching_open() {
        let now = chrono::Utc::now();
        let last = now - chrono::Duration::hours(1);
        assert!(check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Open,
            "open",
            Some(last),
            now,
            chrono::Duration::hours(24),
        ));
    }

    /// Recent scan but the forge says the MP is now Merged while
    /// our DB still has it as `open` -> can't skip: we need the
    /// per-MP fetch so we update the row + record the merge.
    #[test]
    fn test_check_existing_mp_should_not_skip_when_status_changed() {
        let now = chrono::Utc::now();
        let last = now - chrono::Duration::hours(1);
        assert!(!check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Merged,
            "open",
            Some(last),
            now,
            chrono::Duration::hours(24),
        ));
    }

    /// Persisted scan older than the threshold -> can't skip,
    /// re-scan to refresh the local view of forge state.
    #[test]
    fn test_check_existing_mp_should_not_skip_stale() {
        let now = chrono::Utc::now();
        let last = now - chrono::Duration::days(3);
        assert!(!check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Open,
            "open",
            Some(last),
            now,
            chrono::Duration::hours(24),
        ));
    }

    /// Carry-forward variants (`abandoned|applied|rejected`) are
    /// the publisher's interpretation of a `closed` forge status,
    /// so a recent scan with one of those + forge=Closed is still
    /// a match. Without this branch every `applied` MP would be
    /// re-scanned every cycle for no reason.
    #[test]
    fn test_check_existing_mp_should_skip_closed_family_carry_forward() {
        let now = chrono::Utc::now();
        let last = now - chrono::Duration::hours(1);
        for persisted in &["closed", "abandoned", "applied", "rejected"] {
            assert!(
                check_existing_mp_should_skip_per_mp_fetch(
                    breezyshim::forge::MergeProposalStatus::Closed,
                    persisted,
                    Some(last),
                    now,
                    chrono::Duration::hours(24),
                ),
                "persisted={} should match forge Closed",
                persisted
            );
        }
    }

    /// A terminal status (merged/closed) that agrees with the
    /// persisted record is skipped regardless of `last_scanned` age -
    /// a merged MP can't un-merge, and the enumeration already
    /// re-confirms the status. Without this the ~17k merged/closed MPs
    /// we own re-run the full per-MP fetch every pass once their
    /// imported timestamps age out, and a scan never completes.
    #[test]
    fn test_check_existing_mp_should_skip_terminal_regardless_of_age() {
        let now = chrono::Utc::now();
        let stale = now - chrono::Duration::days(90);
        // Stale merged.
        assert!(check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Merged,
            "merged",
            Some(stale),
            now,
            chrono::Duration::hours(24),
        ));
        // Merged with no recorded scan at all (historical import).
        assert!(check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Merged,
            "merged",
            None,
            now,
            chrono::Duration::hours(24),
        ));
        // Stale closed-family variants.
        for persisted in &["closed", "abandoned", "applied", "rejected"] {
            assert!(
                check_existing_mp_should_skip_per_mp_fetch(
                    breezyshim::forge::MergeProposalStatus::Closed,
                    persisted,
                    Some(stale),
                    now,
                    chrono::Duration::hours(24),
                ),
                "persisted={} + stale forge Closed should still skip",
                persisted
            );
        }
    }

    /// Unknown persisted status (a future enum value, a typo in
    /// the DB) -> don't skip. Treat unknown as "we don't recognise
    /// this; better do the full fetch and let the rest of
    /// `check_existing_mp` make sense of it" rather than silently
    /// stop refreshing the row.
    #[test]
    fn test_check_existing_mp_should_not_skip_unknown_persisted_status() {
        let now = chrono::Utc::now();
        let last = now - chrono::Duration::hours(1);
        assert!(!check_existing_mp_should_skip_per_mp_fetch(
            breezyshim::forge::MergeProposalStatus::Open,
            "deleted",
            Some(last),
            now,
            chrono::Duration::hours(24),
        ));
    }

    mod lib_tests {
        use super::super::*;
        use chrono::{DateTime, Utc};

        #[test]
        fn test_calculate_next_try_time_no_attempts() {
            let finish_time = Utc::now();
            let next_time = calculate_next_try_time(finish_time, 0);
            assert_eq!(next_time, finish_time);
        }

        #[test]
        fn test_calculate_next_try_time_exponential_backoff() {
            let finish_time = DateTime::parse_from_rfc3339("2023-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc);

            // First attempt: 2 hours
            let next_time = calculate_next_try_time(finish_time, 1);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(2));

            // Second attempt: 4 hours
            let next_time = calculate_next_try_time(finish_time, 2);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(4));

            // Third attempt: 8 hours
            let next_time = calculate_next_try_time(finish_time, 3);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(8));

            // Fourth attempt: 16 hours
            let next_time = calculate_next_try_time(finish_time, 4);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(16));

            // Fifth attempt: 32 hours
            let next_time = calculate_next_try_time(finish_time, 5);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(32));

            // Sixth attempt: 64 hours
            let next_time = calculate_next_try_time(finish_time, 6);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(64));

            // Seventh attempt: 128 hours
            let next_time = calculate_next_try_time(finish_time, 7);
            assert_eq!(next_time, finish_time + chrono::Duration::hours(128));

            // Eighth attempt and beyond: capped at 168 hours (7 days)
            let next_time = calculate_next_try_time(finish_time, 8);
            assert_eq!(next_time, finish_time + chrono::Duration::days(7));

            let next_time = calculate_next_try_time(finish_time, 10);
            assert_eq!(next_time, finish_time + chrono::Duration::days(7));

            let next_time = calculate_next_try_time(finish_time, 100);
            assert_eq!(next_time, finish_time + chrono::Duration::days(7));
        }

        #[test]
        fn test_debdiff_error_display() {
            // Skip testing HTTP error as creating a reqwest::Error requires complex setup

            let err = DebdiffError::MissingRun("run-123".to_string());
            assert_eq!(err.to_string(), "Missing run: run-123");

            let err = DebdiffError::Unavailable("No debdiff available".to_string());
            assert_eq!(err.to_string(), "Unavailable: No debdiff available");
        }

        #[test]
        fn test_publish_error_code() {
            let err = PublishError::Failure {
                code: "test-code".to_string(),
                description: "Test description".to_string(),
            };
            assert_eq!(err.code(), "test-code");

            let err = PublishError::NothingToDo("Nothing to do".to_string());
            assert_eq!(err.code(), "nothing-to-do");

            let err = PublishError::BranchBusy(url::Url::parse("https://example.com").unwrap());
            assert_eq!(err.code(), "branch-busy");

            let err = PublishError::DatabaseError(sqlx::Error::RowNotFound);
            assert_eq!(err.code(), "database-error");
        }

        #[test]
        fn test_publish_error_description() {
            let err = PublishError::Failure {
                code: "test-code".to_string(),
                description: "Test description".to_string(),
            };
            assert_eq!(err.description(), "Test description");

            let err = PublishError::NothingToDo("Nothing to do".to_string());
            assert_eq!(err.description(), "Nothing to do");

            let err = PublishError::BranchBusy(url::Url::parse("https://example.com").unwrap());
            assert_eq!(err.description(), "Branch is busy");

            let err = PublishError::DatabaseError(sqlx::Error::RowNotFound);
            assert_eq!(err.description(), "Database error");
        }

        #[test]
        fn test_publish_error_display() {
            let err = PublishError::Failure {
                code: "test-code".to_string(),
                description: "Test description".to_string(),
            };
            assert_eq!(
                err.to_string(),
                "PublishError::Failure: test-code: Test description"
            );

            let err = PublishError::NothingToDo("Nothing to do".to_string());
            assert_eq!(
                err.to_string(),
                "PublishError::PublishNothingToDo: Nothing to do"
            );

            let err = PublishError::BranchBusy(url::Url::parse("https://example.com").unwrap());
            assert_eq!(
                err.to_string(),
                "PublishError::BranchBusy: Branch is busy: https://example.com/"
            );
        }

        // Skip tests for functions that require complex protobuf-generated structs (Campaign)
        // or external dependencies (breezyshim). These would be better as integration tests.

        #[test]
        fn test_role_branch_url_without_branch_name() {
            let base_url = url::Url::parse("https://example.com/repo").unwrap();
            let result = role_branch_url(&base_url, None);
            assert_eq!(result, base_url);
        }

        #[test]
        fn test_role_branch_url_with_branch_name() {
            let base_url = url::Url::parse("https://example.com/repo").unwrap();
            let result = role_branch_url(&base_url, Some("feature-branch"));

            // Should add branch parameter
            assert!(result.to_string().contains("branch="));
            assert!(result.to_string().contains("feature-branch"));
        }

        #[test]
        fn test_role_branch_url_with_special_characters() {
            let base_url = url::Url::parse("https://example.com/repo").unwrap();
            let result = role_branch_url(&base_url, Some("feature/branch-name"));

            // Should properly escape special characters
            let result_str = result.to_string();
            assert!(result_str.contains("branch="));
            // The exact encoding may vary, but it should be encoded
            assert!(result_str.contains("feature") && result_str.contains("branch-name"));
        }

        /// Serve /old (redirects to /new), /new and /other; record each User-Agent.
        async fn serve_redirect() -> (String, Arc<Mutex<Vec<Option<String>>>>) {
            use axum::{http::HeaderMap, response::Redirect, routing::get, Router};
            let agents = Arc::new(Mutex::new(Vec::new()));
            let seen = agents.clone();
            let app = Router::new()
                .route("/old", get(|| async { Redirect::permanent("/new") }))
                .route("/new", get(|| async { "" }))
                .route("/other", get(|| async { "" }))
                .layer(axum::middleware::from_fn(
                    move |headers: HeaderMap,
                          req: axum::extract::Request,
                          next: axum::middleware::Next| {
                        let seen = seen.clone();
                        async move {
                            let agent = headers
                                .get("user-agent")
                                .map(|v| v.to_str().unwrap().to_string());
                            seen.lock().unwrap().push(agent);
                            next.run(req).await
                        }
                    },
                ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (base, agents)
        }

        #[tokio::test]
        async fn test_resolve_redirects_follows_http_redirect() {
            let (base, agents) = serve_redirect().await;
            let old = url::Url::parse(&format!("{}/old", base)).unwrap();
            let client = http_client().unwrap();
            assert_eq!(
                resolve_redirects(&client, &old).await.as_str(),
                format!("{}/new", base)
            );
            let agent = janitor::utils::service_user_agent("publish");
            assert_eq!(
                *agents.lock().unwrap(),
                vec![Some(agent.clone()), Some(agent)]
            );
        }

        #[tokio::test]
        async fn test_branches_match_different_http_branches() {
            let (base, _agents) = serve_redirect().await;
            let old = url::Url::parse(&format!("{}/old", base)).unwrap();
            let other = url::Url::parse(&format!("{}/other", base)).unwrap();
            let client = http_client().unwrap();
            assert!(!branches_match(Some(&old), Some(&other), None, &client)
                .await
                .unwrap());
        }

        /// Answer every request with 429 and `Retry-After: 60`. Not axum: it lowercases
        /// header names, and silver-platter matches `Retry-After` case-sensitively.
        fn serve_rate_limited() -> String {
            use std::io::{BufRead, BufReader, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut line = String::new();
                    let mut reader = BufReader::new(&stream);
                    while reader.read_line(&mut line).unwrap_or(0) > 2 {
                        line.clear();
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\n\
                          Content-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            });
            base
        }

        #[tokio::test]
        async fn test_branches_match_rate_limited() {
            let base = serve_rate_limited();
            let a = url::Url::parse(&format!("{}/repo,branch=a", base)).unwrap();
            let b = url::Url::parse(&format!("{}/repo,branch=b", base)).unwrap();
            let err = branches_match(Some(&a), Some(&b), None, &http_client().unwrap())
                .await
                .unwrap_err();
            let CheckMpError::BranchRateLimited { retry_after } = CheckMpError::from(err) else {
                panic!("expected BranchRateLimited");
            };
            assert_eq!(retry_after, Some(chrono::Duration::seconds(60)));
        }

        // Skip get_merged_by_user_url tests as they require breezyshim forge operations

        #[test]
        fn test_check_mp_error_display() {
            let err = CheckMpError::NoRunForMergeProposal(
                url::Url::parse("https://example.com/mp/1").unwrap(),
            );
            assert_eq!(
                err.to_string(),
                "No run for merge proposal: https://example.com/mp/1"
            );

            let err = CheckMpError::BranchRateLimited { retry_after: None };
            assert_eq!(err.to_string(), "Branch is rate limited");

            let err = CheckMpError::UnexpectedHttpStatus;
            assert_eq!(err.to_string(), "Unexpected HTTP status");

            let err = CheckMpError::ForgeLoginRequired;
            assert_eq!(err.to_string(), "Forge login required");
        }

        #[test]
        fn test_check_mp_error_from_branch_open_error() {
            let err = silver_platter::vcs::BranchOpenError::Unavailable {
                url: url::Url::parse("https://example.com/repo").unwrap(),
                description: "Connection refused".to_string(),
            };
            assert!(matches!(CheckMpError::from(err), CheckMpError::Brz(_)));
        }

        #[test]
        fn test_publish_one_result_fields() {
            let result = PublishOneResult {
                proposal_url: Some(url::Url::parse("https://example.com/mp/1").unwrap()),
                proposal_web_url: Some(url::Url::parse("https://example.com/web/mp/1").unwrap()),
                is_new: Some(true),
                branch_name: "feature-branch".to_string(),
                target_branch_url: url::Url::parse("https://example.com/repo").unwrap(),
                target_branch_web_url: Some(
                    url::Url::parse("https://example.com/web/repo").unwrap(),
                ),
                mode: Mode::Propose,
            };

            // Test serialization works
            let serialized = serde_json::to_string(&result).unwrap();
            assert!(serialized.contains("proposal_url"));
            assert!(serialized.contains("feature-branch"));

            // Test deserialization works
            let deserialized: PublishOneResult = serde_json::from_str(&serialized).unwrap();
            assert_eq!(deserialized.branch_name, "feature-branch");
            assert_eq!(deserialized.is_new, Some(true));
        }

        #[test]
        fn classify_forge_rate_limit_no_entry_is_not_limited() {
            let now = Utc::now();
            assert_eq!(
                classify_forge_rate_limit(None, now),
                ForgeRateLimitDecision::NotLimited,
            );
        }

        #[test]
        fn classify_forge_rate_limit_future_deadline_is_backoff() {
            let now = Utc::now();
            let deadline = now + chrono::Duration::minutes(5);
            assert_eq!(
                classify_forge_rate_limit(Some(deadline), now),
                ForgeRateLimitDecision::Backoff,
            );
        }

        #[test]
        fn classify_forge_rate_limit_past_deadline_is_expired() {
            let now = Utc::now();
            let deadline = now - chrono::Duration::minutes(5);
            assert_eq!(
                classify_forge_rate_limit(Some(deadline), now),
                ForgeRateLimitDecision::Expired,
            );
        }

        fn worker_request() -> PublishOneRequest {
            PublishOneRequest {
                campaign: janitor_types::Campaign::new("lintian-fixes").unwrap(),
                target_branch_url: url::Url::parse("https://example.com/target").unwrap(),
                role: "main".to_string(),
                log_id: RunId::new("run-1").unwrap(),
                reviewers: None,
                revision_id: breezyshim::RevisionId::from(b"rev".to_vec()),
                unchanged_id: None,
                require_binary_diff: false,
                differ_url: url::Url::parse("http://localhost:1/").unwrap(),
                derived_branch_name: "b".to_string(),
                tags: None,
                allow_create_proposal: false,
                source_branch_url: url::Url::parse("https://example.com/source").unwrap(),
                codemod_result: serde_json::json!({}),
                commit_message_template: None,
                title_template: None,
                labels: vec![],
                existing_mp_url: None,
                extra_context: None,
                mode: Mode::Propose,
                command: "true".to_string(),
                external_url: None,
                derived_owner: None,
                auto_merge: None,
            }
        }

        #[tokio::test]
        async fn publish_task_returns_publish_failure() {
            let mut request = worker_request();
            request.command = "'unterminated".to_string();

            let error = publish_one::run_publish_task(Some(PathBuf::from(".")), request)
                .await
                .unwrap_err();
            assert_eq!(error.code(), "invalid-command-syntax");
        }

        const FAKE_FORGES_PY: &std::ffi::CStr = cr#"
from breezy.errors import BzrError, UnexpectedHttpStatus
from breezy.forge import ForgeLoginRequired, UnsupportedForge


class FakeProposal:
    def __init__(
        self,
        url,
        source_revision=b"rev-1",
        source_branch_url=None,
        target_branch_url=None,
        can_be_merged=True,
    ):
        self.url = url
        self._source_revision = source_revision
        self._source_branch_url = source_branch_url
        self._target_branch_url = target_branch_url
        self._can_be_merged = can_be_merged

    def get_source_revision(self):
        return self._source_revision

    def get_source_branch_url(self):
        return self._source_branch_url

    def can_be_merged(self):
        return self._can_be_merged

    def get_target_branch_url(self):
        return self._target_branch_url


class LoginRequiredProposal:
    @property
    def url(self):
        raise ForgeLoginRequired(self)


class BrzErrorProposal:
    @property
    def url(self):
        raise BzrError("boom")


class StaticForge:
    def __init__(self, name, base_url, proposals_by_status):
        self.name = name
        self.base_url = base_url
        self._proposals_by_status = proposals_by_status

    def iter_my_proposals(self, status="open", author=None):
        return iter(self._proposals_by_status.get(status, []))


class ListingFailureForge:
    name = "ListingFailureForge"
    base_url = "https://example.com/"
    listings = 0

    def iter_my_proposals(self, status="open", author=None):
        self.listings += 1
        raise UnexpectedHttpStatus(self.base_url, 502, extra="Bad Gateway")


class PartialClosedForge:
    name = "PartialClosedForge"
    base_url = "https://forge-a.example/"

    def __init__(self, url):
        self.url = url

    def iter_my_proposals(self, status="open", author=None):
        if status == "closed":
            yield FakeProposal(self.url)
            raise UnexpectedHttpStatus(
                "https://forge-a.example/api/closed?page=2", 502, extra="Bad Gateway"
            )


class EagerErrorForge:
    def iter_my_proposals(self, status="open", author=None):
        if status == "open":
            return iter([FakeProposal("https://example.com/mp/open-1")])
        if status == "closed":
            raise UnexpectedHttpStatus(
                "https://example.com/api/closed", 502, extra="Bad Gateway"
            )
        if status == "merged":
            return iter([FakeProposal("https://example.com/mp/merged-1")])
        return iter([])


class MidstreamErrorForge:
    def iter_my_proposals(self, status="open", author=None):
        if status == "open":
            yield FakeProposal("https://example.com/mp/open-1")
            raise UnexpectedHttpStatus(
                "https://example.com/api/open?page=2", 502, extra="Bad Gateway"
            )
        if status == "closed":
            yield FakeProposal("https://example.com/mp/closed-1")
        if status == "merged":
            yield FakeProposal("https://example.com/mp/merged-1")


class LoginRequiredForge:
    name = "LoginRequiredForge"

    def iter_my_proposals(self, status="open", author=None):
        raise ForgeLoginRequired(self)


class UnsupportedForgeFake:
    name = "UnsupportedForgeFake"

    def iter_my_proposals(self, status="open", author=None):
        raise UnsupportedForge("https://example.com/")


class LazyLoginRequiredForge(LoginRequiredForge):
    def iter_my_proposals(self, status="open", author=None):
        yield from super().iter_my_proposals(status, author)


class LazyUnsupportedForge(UnsupportedForgeFake):
    def iter_my_proposals(self, status="open", author=None):
        yield from super().iter_my_proposals(status, author)


class PartialLoginRequiredForge:
    def iter_my_proposals(self, status="open", author=None):
        if status == "open":
            yield FakeProposal("https://example.com/mp/open-1")
            raise ForgeLoginRequired(self)


class PartialUnsupportedForge(UnsupportedForgeFake):
    def iter_my_proposals(self, status="open", author=None):
        if status == "open":
            return iter([FakeProposal("https://example.com/mp/open-1")])
        return super().iter_my_proposals(status, author)
"#;

        fn make_fake_forge_from_python<F>(build: F) -> Forge
        where
            F: for<'py> FnOnce(
                pyo3::Python<'py>,
                &pyo3::Bound<'py, pyo3::types::PyModule>,
            ) -> pyo3::Py<pyo3::PyAny>,
        {
            use pyo3::prelude::*;

            let obj = Python::attach(|py| {
                let module = PyModule::from_code(
                    py,
                    FAKE_FORGES_PY,
                    c"janitor_publish_fake_forges.py",
                    c"janitor_publish_fake_forges",
                )
                .unwrap();
                build(py, &module)
            });
            Forge::from(obj)
        }

        fn make_fake_forge(class_name: &str) -> Forge {
            use pyo3::prelude::*;

            make_fake_forge_from_python(|_py, module| {
                module
                    .getattr(class_name)
                    .unwrap()
                    .call0()
                    .unwrap()
                    .unbind()
            })
        }

        struct RecordingRateLimiter {
            recorded: Arc<Mutex<Option<HashMap<MergeProposalStatus, HashMap<String, usize>>>>>,
        }

        impl crate::rate_limiter::RateLimiter for RecordingRateLimiter {
            fn set_mps_per_bucket(
                &mut self,
                mps_per_bucket: &HashMap<MergeProposalStatus, HashMap<String, usize>>,
            ) {
                *self.recorded.lock().unwrap() = Some(mps_per_bucket.clone());
            }

            fn check_allowed(&self, _bucket: &str) -> crate::rate_limiter::RateLimitStatus {
                crate::rate_limiter::RateLimitStatus::Allowed
            }

            fn inc(&mut self, _bucket: &str) {}

            fn get_stats(&self) -> Option<crate::rate_limiter::RateLimitStats> {
                None
            }
        }

        #[derive(Debug, PartialEq, Eq)]
        enum ListedItem {
            Proposal(String, breezyshim::forge::MergeProposalStatus),
            HttpError(u16),
            OtherError(String),
        }

        fn collect_listed(
            forge: Forge,
            statuses: Option<&[breezyshim::forge::MergeProposalStatus]>,
        ) -> Vec<ListedItem> {
            iter_forge_mps(forge, statuses)
                .map(|item| match item {
                    Ok((_forge, mp, status)) => {
                        ListedItem::Proposal(mp.url().unwrap().to_string(), status)
                    }
                    Err(BrzError::UnexpectedHttpStatus { code, .. }) => ListedItem::HttpError(code),
                    Err(e) => ListedItem::OtherError(e.to_string()),
                })
                .collect()
        }

        #[tokio::test]
        async fn scan_forge_checks_cancellation_and_backoff_before_listing() {
            use pyo3::prelude::*;

            let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused").unwrap();
            let worker = PublishWorker::new(
                None,
                None,
                url::Url::parse("https://example.com/").unwrap(),
                None,
                None,
            );
            let bucket_rate_limiter: Mutex<Box<dyn crate::rate_limiter::RateLimiter>> =
                Mutex::new(Box::new(crate::rate_limiter::FixedRateLimiter::new(1)));
            let client = http_client().unwrap();
            let forge_rate_limiter = RwLock::new(maplit::hashmap! {
                "https://example.com/".to_string() => chrono::DateTime::<Utc>::MAX_UTC,
            });
            let limits = ScanLimits::default();

            for cancelled in [false, true] {
                limits.give_up.store(cancelled, Ordering::SeqCst);
                let mut listing_forge = None;
                let forge = make_fake_forge_from_python(|py, module| {
                    let obj = module
                        .getattr("ListingFailureForge")
                        .unwrap()
                        .call0()
                        .unwrap()
                        .unbind();
                    listing_forge = Some(obj.clone_ref(py));
                    obj
                });
                let scan = scan_forge(
                    &tokio::runtime::Handle::current(),
                    forge,
                    &pool,
                    None,
                    &janitor::config::Config::default(),
                    &worker,
                    &bucket_rate_limiter,
                    &forge_rate_limiter,
                    &HashMap::new(),
                    None,
                    None,
                    &limits,
                    &client,
                );
                assert_eq!(scan.gave_up, cancelled);
                assert_eq!(scan.was_forge_ratelimited, !cancelled);
                assert_eq!(limits.give_up.load(Ordering::SeqCst), cancelled);
                let listings = Python::attach(|py| {
                    listing_forge
                        .unwrap()
                        .getattr(py, "listings")
                        .unwrap()
                        .extract::<usize>(py)
                        .unwrap()
                });
                assert_eq!(listings, 0);
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_existing_forges_runs_scan_threads_through_check_existing_mp() {
            use pyo3::prelude::*;
            use pyo3::types::PyDict;

            let forge_ok = make_fake_forge_from_python(|py, module| {
                let proposal = module
                    .getattr("LoginRequiredProposal")
                    .unwrap()
                    .call0()
                    .unwrap();
                let by_status = PyDict::new(py);
                by_status.set_item("open", vec![proposal]).unwrap();
                module
                    .getattr("StaticForge")
                    .unwrap()
                    .call1(("ForgeOk", "https://forge-ok.example/", by_status))
                    .unwrap()
                    .unbind()
            });

            let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused").unwrap();
            let worker = PublishWorker::new(
                None,
                None,
                url::Url::parse("https://example.com/").unwrap(),
                None,
                None,
            );
            let recorded = Arc::new(Mutex::new(None));
            let bucket_rate_limiter: Mutex<Box<dyn crate::rate_limiter::RateLimiter>> =
                Mutex::new(Box::new(RecordingRateLimiter {
                    recorded: recorded.clone(),
                }));
            let client = http_client().unwrap();

            let completed = check_existing_forges(
                vec![forge_ok],
                pool.clone(),
                None,
                &janitor::config::Config::default(),
                &worker,
                &bucket_rate_limiter,
                Arc::new(RwLock::new(HashMap::new())),
                &HashMap::new(),
                None,
                Some(0),
                &client,
            )
            .await;

            assert!(completed);
            assert!(recorded.lock().unwrap().is_some());

            // CheckMpError::Brz counts toward the failure limit and abandons the pass.
            let forge_err = make_fake_forge_from_python(|py, module| {
                let proposal = module.getattr("BrzErrorProposal").unwrap().call0().unwrap();
                let by_status = PyDict::new(py);
                by_status.set_item("open", vec![proposal]).unwrap();
                module
                    .getattr("StaticForge")
                    .unwrap()
                    .call1(("ForgeErr", "https://forge-err.example/", by_status))
                    .unwrap()
                    .unbind()
            });

            let completed = check_existing_forges(
                vec![forge_err],
                pool,
                None,
                &janitor::config::Config::default(),
                &worker,
                &bucket_rate_limiter,
                Arc::new(RwLock::new(HashMap::new())),
                &HashMap::new(),
                None,
                Some(0),
                &client,
            )
            .await;

            assert!(!completed);

            // Also verify the FakeProposal bindings used by get_mp_forge_info.
            let mp = Python::attach(|py| {
                let module = PyModule::from_code(
                    py,
                    FAKE_FORGES_PY,
                    c"janitor_publish_fake_forges.py",
                    c"janitor_publish_fake_forges",
                )
                .unwrap();
                let obj = module
                    .getattr("FakeProposal")
                    .unwrap()
                    .call1((
                        "https://forge-a.example/repo/mp/1",
                        b"rev-a".as_slice(),
                        "https://forge-a.example/src-a",
                        "https://forge-a.example/target-a",
                        true,
                    ))
                    .unwrap()
                    .unbind();
                breezyshim::forge::MergeProposal::from(obj)
            });
            let (rev, src, can_merge, target) = get_mp_forge_info(&mp).await.unwrap();
            assert_eq!(rev.unwrap(), Some(RevisionId::from(b"rev-a".to_vec())));
            assert_eq!(
                src.unwrap(),
                Some(url::Url::parse("https://forge-a.example/src-a").unwrap())
            );
            assert!(can_merge.unwrap());
            assert_eq!(
                target.unwrap(),
                Some(url::Url::parse("https://forge-a.example/target-a").unwrap())
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_existing_forges_backs_off_a_forge_that_rate_limits_a_branch_open() {
            use janitor::test_utils::{TestDatabase, TestSchema};
            use pyo3::prelude::*;
            use pyo3::types::PyDict;

            let Ok(Some(db)) = TestDatabase::new_optional_with_schema(TestSchema::Core).await
            else {
                return;
            };
            // No source revision from the forge, so the scan opens the source branch.
            let source = format!("{}/src", serve_rate_limited());
            let forge = make_fake_forge_from_python(|py, module| {
                let proposal = module
                    .getattr("FakeProposal")
                    .unwrap()
                    .call1(("https://forge-a.example/repo/mp/1", py.None(), source))
                    .unwrap();
                let by_status = PyDict::new(py);
                by_status.set_item("open", vec![proposal]).unwrap();
                module
                    .getattr("StaticForge")
                    .unwrap()
                    .call1(("ForgeA", "https://forge-a.example/", by_status))
                    .unwrap()
                    .unbind()
            });
            let differ = url::Url::parse("https://example.com/").unwrap();
            let forge_rate_limiter = Arc::new(RwLock::new(HashMap::new()));
            let before = Utc::now();

            check_existing_forges(
                vec![forge],
                db.pool.clone(),
                None,
                &janitor::config::Config::default(),
                &PublishWorker::new(None, None, differ, None, None),
                &Mutex::new(Box::new(crate::rate_limiter::NonRateLimiter)),
                forge_rate_limiter.clone(),
                &HashMap::new(),
                None,
                None,
                &http_client().unwrap(),
            )
            .await;

            let until = forge_rate_limiter.read().unwrap()["https://forge-a.example/"];
            assert!(until >= before + chrono::Duration::seconds(60));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn check_existing_forges_walks_proposals_across_forges() {
            use janitor::test_utils::{TestDatabase, TestSchema};
            use pyo3::prelude::*;
            use pyo3::types::PyDict;

            if std::env::var("SKIP_DATABASE_TESTS").is_ok() {
                return;
            }
            let db = match TestDatabase::new_optional_with_schema(TestSchema::Core).await {
                Ok(Some(db)) => db,
                _ => {
                    eprintln!("Skipping: no Postgres available");
                    return;
                }
            };

            let url_a = "https://forge-a.example/repo/mp/1";
            let url_b = "https://forge-b.example/repo/mp/2";
            for (url, bucket) in [(url_a, "bucket-a"), (url_b, "bucket-b")] {
                sqlx::query(
                    "INSERT INTO merge_proposal (url, status, rate_limit_bucket) \
                     VALUES ($1, 'open', $2)",
                )
                .bind(url)
                .bind(bucket)
                .execute(&db.pool)
                .await
                .unwrap();
            }

            fn make_closed_forge(
                name: &str,
                base_url: &str,
                mp_url: &str,
                rev: &[u8],
                src: &str,
                target: &str,
            ) -> Forge {
                make_fake_forge_from_python(|py, module| {
                    let proposal = module
                        .getattr("FakeProposal")
                        .unwrap()
                        .call1((mp_url, rev, src, target, true))
                        .unwrap();
                    let by_status = PyDict::new(py);
                    by_status.set_item("closed", vec![proposal]).unwrap();
                    module
                        .getattr("StaticForge")
                        .unwrap()
                        .call1((name, base_url, by_status))
                        .unwrap()
                        .unbind()
                })
            }

            let forges = vec![
                make_closed_forge(
                    "ForgeA",
                    "https://forge-a.example/",
                    url_a,
                    b"rev-a",
                    "https://forge-a.example/src-a",
                    "https://forge-a.example/target-a",
                ),
                make_closed_forge(
                    "ForgeB",
                    "https://forge-b.example/",
                    url_b,
                    b"rev-b",
                    "https://forge-b.example/src-b",
                    "https://forge-b.example/target-b",
                ),
            ];

            let worker = PublishWorker::new(
                None,
                None,
                url::Url::parse("https://example.com/").unwrap(),
                None,
                None,
            );
            let recorded = Arc::new(Mutex::new(None));
            let bucket_rate_limiter: Mutex<Box<dyn crate::rate_limiter::RateLimiter>> =
                Mutex::new(Box::new(RecordingRateLimiter {
                    recorded: recorded.clone(),
                }));
            let client = http_client().unwrap();

            let completed = check_existing_forges(
                forges,
                db.pool.clone(),
                None,
                &janitor::config::Config::default(),
                &worker,
                &bucket_rate_limiter,
                Arc::new(RwLock::new(HashMap::new())),
                &HashMap::new(),
                None,
                None,
                &client,
            )
            .await;

            assert!(completed);

            let rows: Vec<(String, String, Option<String>, bool)> = sqlx::query_as(
                "SELECT url, status::text, revision, last_scanned IS NOT NULL \
                 FROM merge_proposal ORDER BY url",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap();
            assert_eq!(
                rows,
                vec![
                    (
                        url_a.to_string(),
                        "closed".to_string(),
                        Some("rev-a".to_string()),
                        true,
                    ),
                    (
                        url_b.to_string(),
                        "closed".to_string(),
                        Some("rev-b".to_string()),
                        true,
                    ),
                ]
            );

            let buckets = recorded.lock().unwrap().clone().unwrap();
            assert_eq!(
                buckets.get(&MergeProposalStatus::Closed),
                Some(&maplit::hashmap! {
                    "bucket-a".to_string() => 1,
                    "bucket-b".to_string() => 1,
                })
            );

            // The next pass checks the first closed proposal, then fails
            // during pagination. Keep the previous complete bucket counts.
            sqlx::query("UPDATE merge_proposal SET last_scanned = NULL WHERE url = $1")
                .bind(url_a)
                .execute(&db.pool)
                .await
                .unwrap();
            let forge = make_fake_forge_from_python(|_, module| {
                module
                    .getattr("PartialClosedForge")
                    .unwrap()
                    .call1((url_a,))
                    .unwrap()
                    .unbind()
            });
            let completed = check_existing_forges(
                vec![forge],
                db.pool.clone(),
                None,
                &janitor::config::Config::default(),
                &worker,
                &bucket_rate_limiter,
                Arc::new(RwLock::new(HashMap::new())),
                &HashMap::new(),
                None,
                None,
                &client,
            )
            .await;

            assert!(!completed);
            assert_eq!(*recorded.lock().unwrap(), Some(buckets));
            let scanned: bool = sqlx::query_scalar(
                "SELECT last_scanned IS NOT NULL FROM merge_proposal WHERE url = $1",
            )
            .bind(url_a)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            assert!(scanned);
        }

        #[test]
        fn iter_forge_mps_eager_listing_error_leaves_other_statuses_walkable() {
            use breezyshim::forge::MergeProposalStatus as BrzStatus;

            let items = collect_listed(make_fake_forge("EagerErrorForge"), None);
            assert_eq!(
                items,
                vec![
                    ListedItem::Proposal(
                        "https://example.com/mp/open-1".to_string(),
                        BrzStatus::Open
                    ),
                    ListedItem::HttpError(502),
                    ListedItem::Proposal(
                        "https://example.com/mp/merged-1".to_string(),
                        BrzStatus::Merged,
                    ),
                ],
            );
        }

        #[test]
        fn iter_forge_mps_midstream_listing_error_leaves_other_statuses_walkable() {
            use breezyshim::forge::MergeProposalStatus as BrzStatus;

            let items = collect_listed(make_fake_forge("MidstreamErrorForge"), None);
            assert_eq!(
                items,
                vec![
                    ListedItem::Proposal(
                        "https://example.com/mp/open-1".to_string(),
                        BrzStatus::Open
                    ),
                    ListedItem::HttpError(502),
                    ListedItem::Proposal(
                        "https://example.com/mp/closed-1".to_string(),
                        BrzStatus::Closed,
                    ),
                    ListedItem::Proposal(
                        "https://example.com/mp/merged-1".to_string(),
                        BrzStatus::Merged,
                    ),
                ],
            );
        }

        #[test]
        fn iter_forge_mps_skips_login_required_and_unsupported_forge() {
            assert_eq!(
                collect_listed(make_fake_forge("LoginRequiredForge"), None),
                vec![]
            );
            assert_eq!(
                collect_listed(make_fake_forge("UnsupportedForgeFake"), None),
                vec![]
            );
        }

        #[test]
        fn iter_forge_mps_skips_login_required_and_unsupported_forge_during_iteration() {
            for forge in ["LazyLoginRequiredForge", "LazyUnsupportedForge"] {
                assert!(
                    collect_listed(make_fake_forge(forge), None).is_empty(),
                    "{forge}"
                );
            }
        }

        #[test]
        fn iter_forge_mps_reports_access_errors_after_yielding_proposals() {
            let mut proposals = iter_forge_mps(make_fake_forge("PartialLoginRequiredForge"), None);
            assert!(matches!(proposals.next(), Some(Ok(_))));
            assert!(matches!(
                proposals.next(),
                Some(Err(BrzError::ForgeLoginRequired))
            ));

            let mut proposals = iter_forge_mps(make_fake_forge("PartialUnsupportedForge"), None);
            assert!(matches!(proposals.next(), Some(Ok(_))));
            assert!(matches!(
                proposals.next(),
                Some(Err(BrzError::UnsupportedForge(_)))
            ));
        }

        #[test]
        fn iter_forge_mps_respects_explicit_statuses() {
            use breezyshim::forge::MergeProposalStatus as BrzStatus;

            let items = collect_listed(
                make_fake_forge("EagerErrorForge"),
                Some(&[BrzStatus::Merged]),
            );
            assert_eq!(
                items,
                vec![ListedItem::Proposal(
                    "https://example.com/mp/merged-1".to_string(),
                    BrzStatus::Merged,
                )],
            );
        }

        #[tokio::test]
        async fn modification_budget_waits_for_in_flight_attempts() {
            // With the serial cutoff, a limit of zero admits one update.
            let budget = ModificationBudget::new(0);
            let mut first = budget.attempt();
            assert!(first.reserve().await);

            let mut second = budget.attempt();
            let mut third = budget.attempt();
            let mut second_reservation = Box::pin(second.reserve());
            let mut third_reservation = Box::pin(third.reserve());
            assert!(futures::poll!(&mut second_reservation).is_pending());
            assert!(futures::poll!(&mut third_reservation).is_pending());

            // The first action did nothing. Only one waiter can take its slot.
            drop(first);
            assert!(second_reservation.await);
            assert!(futures::poll!(&mut third_reservation).is_pending());
            second.record_update();
            assert!(!third_reservation.await);
        }
    }
}

/// Application state for the publish service.
#[derive(Clone)]
pub struct AppState {
    /// Database connection pool.
    pub conn: sqlx::PgPool,
    /// Rate limiter for buckets.
    pub bucket_rate_limiter: Arc<Mutex<Box<dyn rate_limiter::RateLimiter>>>,
    /// Rate limiter for forges.
    pub forge_rate_limiter: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
    /// Optional limit on the number of pushes.
    pub push_limit: Option<usize>,
    /// Optional limit on the number of runs published per cycle.
    pub publish_limit: Option<usize>,
    /// Optional Redis connection manager.
    pub redis: Option<RedisConnectionManager>,
    /// Redis manager for pub/sub operations.
    pub redis_manager: Option<Arc<janitor::redis::RedisManager>>,
    /// Configuration for the service.
    pub config: &'static janitor::config::Config,
    /// Worker for publishing changes.
    pub publish_worker: PublishWorker,
    /// Map of VCS managers by type.
    pub vcs_managers: Arc<HashMap<VcsType, Box<dyn VcsManager>>>,
    /// Optional limit on the number of merge proposals to modify.
    pub modify_mp_limit: Option<i32>,
    /// Optional limit on the number of unexpected errors.
    pub unexpected_mp_limit: Option<i32>,
    /// GPG context for signing commits.
    pub gpg: Arc<breezyshim::gpg::GPGContext>,
    /// Whether to require binary diffs.
    pub require_binary_diff: bool,
    /// Whether the periodic loop publishes approved runs (off with --no-auto-publish).
    pub auto_publish: bool,
    /// Health checker.
    pub health_checker: Arc<BasicHealthChecker>,
    /// Completion time of the most recent *full* `check_existing` pass
    /// (one that walked every merge proposal we own and refreshed the
    /// bucket rate limiter). The publish loop only creates proposals
    /// while this is recent - so it never rate-limits against a stale or
    /// incomplete view of the proposals we already own. The scan runs on
    /// its own loop and refreshes this on every completed pass; if scans
    /// stop completing, the timestamp ages out and publishing pauses
    /// until a fresh scan lands. `None` until the first pass completes.
    pub last_full_scan_at: tokio::sync::watch::Sender<Option<chrono::DateTime<chrono::Utc>>>,
    /// HTTP client shared between requests.
    pub http_client: reqwest_middleware::ClientWithMiddleware,
}

/// Errors that can occur when checking a merge proposal.
#[derive(Debug)]
pub enum CheckMpError {
    /// No run was found for the merge proposal.
    NoRunForMergeProposal(url::Url),
    /// The branch is rate limited.
    BranchRateLimited {
        /// Optional duration after which to retry.
        retry_after: Option<chrono::Duration>,
    },
    /// An unexpected HTTP status was received.
    UnexpectedHttpStatus,
    /// Login is required for the forge.
    ForgeLoginRequired,
    /// A database operation failed.
    Database(sqlx::Error),
    /// A breezyshim/forge call failed in a way we couldn't classify.
    Brz(String),
    /// A campaign or codebase name from the configuration is invalid.
    InvalidIdentifier(janitor_types::InvalidIdentifier),
}

impl From<BrzError> for CheckMpError {
    fn from(e: BrzError) -> Self {
        match e {
            BrzError::UnexpectedHttpStatus { .. } => CheckMpError::UnexpectedHttpStatus,
            BrzError::ForgeLoginRequired => CheckMpError::ForgeLoginRequired,
            other => CheckMpError::Brz(other.to_string()),
        }
    }
}

impl From<silver_platter::vcs::BranchOpenError> for CheckMpError {
    fn from(e: silver_platter::vcs::BranchOpenError) -> Self {
        match e {
            silver_platter::vcs::BranchOpenError::RateLimited { ref url, .. } => {
                let url = url.clone();
                CheckMpError::BranchRateLimited {
                    retry_after: janitor::vcs::convert_branch_exception(&url, e).retry_after,
                }
            }
            other => CheckMpError::Brz(other.to_string()),
        }
    }
}

impl From<janitor_types::InvalidIdentifier> for CheckMpError {
    fn from(e: janitor_types::InvalidIdentifier) -> Self {
        CheckMpError::InvalidIdentifier(e)
    }
}

impl From<sqlx::Error> for CheckMpError {
    fn from(e: sqlx::Error) -> Self {
        CheckMpError::Database(e)
    }
}

impl std::fmt::Display for CheckMpError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            CheckMpError::NoRunForMergeProposal(url) => {
                write!(f, "No run for merge proposal: {}", url)
            }
            CheckMpError::BranchRateLimited { retry_after: _ } => {
                write!(f, "Branch is rate limited")
            }
            CheckMpError::UnexpectedHttpStatus => write!(f, "Unexpected HTTP status"),
            CheckMpError::ForgeLoginRequired => write!(f, "Forge login required"),
            CheckMpError::Database(e) => write!(f, "Database error: {}", e),
            CheckMpError::Brz(msg) => write!(f, "Forge error: {}", msg),
            CheckMpError::InvalidIdentifier(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for CheckMpError {}

/// Number of days after which a previously-failed run is eligible to
/// be retried by `check_existing_mp`. Matches
/// `py/janitor/publish.py::EXISTING_RUN_RETRY_INTERVAL`.
const EXISTING_RUN_RETRY_INTERVAL_DAYS: i64 = 30;

/// Template variables a run's publish templates get on top of its codemod result.
pub(crate) fn template_extra_context(run: &janitor::state::Run) -> serde_json::Value {
    serde_json::json!({"codebase": run.codebase})
}

/// Find the successful run to compare a role of `run` against: the one in
/// `last_runs` at the role's base revision.
pub(crate) async fn get_unchanged_run(
    conn: &sqlx::PgPool,
    run: &janitor::state::Run,
    base_revision: Option<&RevisionId>,
) -> Result<Option<(RunId, String)>, sqlx::Error> {
    let Some(base_revision) = base_revision else {
        return Ok(None);
    };
    sqlx::query_as::<_, (RunId, String)>(
        "SELECT id, result_code FROM last_runs \
         WHERE codebase = $1 AND revision = $2 AND result_code = 'success'",
    )
    .bind(&run.codebase)
    .bind(base_revision.to_string())
    .fetch_optional(conn)
    .await
}

/// The run's target branch URL (or its branch URL as fallback), with the
/// role's remote branch name as a segment parameter.
pub(crate) fn run_target_branch_url(
    run: &janitor::state::Run,
    remote_branch_name: &str,
) -> Result<url::Url, String> {
    let base_target_url: url::Url = run
        .target_branch_url
        .as_deref()
        .or(run.branch_url.as_deref())
        .ok_or_else(|| format!("run {} has no target branch URL", run.id))?
        .parse()
        .map_err(|e| format!("invalid target/branch URL for run {}: {}", run.id, e))?;
    Ok(role_branch_url(&base_target_url, Some(remote_branch_name)))
}

/// Publish a single (run, role) under a campaign policy. Faithful
/// port of `py/janitor/publish.py::publish_from_policy`.
///
/// The entry point for both `consider_publish_run` (when the main
/// queue loop decides a run is ready) and the publish-status Redis
/// listener (when the runner approves a run for immediate publish).
/// Unlike `publish_and_store`, this function applies the full policy
/// gauntlet:
///
///   * If the run's command no longer matches the campaign's current
///     command, reschedule under the new command and skip publishing.
///   * Drop BuildOnly / Skip / unset modes at the top.
///   * `already_published` short-circuit.
///   * For Propose / AttemptPush: check the bucket rate limit and
///     `max_frequency_days` and downgrade to BuildOnly if either
///     guard fires.
///   * Look up `unchanged_run_id` from `last_runs` at `base_revision`
///     (not `main_branch_revision` - this one takes the role's base,
///     mirroring Python).
///
/// Returns the effective mode on success (which may differ from the
/// requested mode - e.g. AttemptPush collapses to Propose/Push), or
/// None when nothing was published.
#[allow(clippy::too_many_arguments)]
pub async fn publish_from_policy(
    conn: &sqlx::PgPool,
    redis_manager: Option<&Arc<janitor::redis::RedisManager>>,
    campaign_config: &Campaign,
    publish_worker: &PublishWorker,
    bucket_rate_limiter: &Mutex<Box<dyn rate_limiter::RateLimiter>>,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    run: &janitor::state::Run,
    role: &str,
    rate_limit_bucket: Option<&str>,
    target_branch_url: &url::Url,
    mode: Mode,
    max_frequency_days: Option<i32>,
    command: &str,
    require_binary_diff: bool,
    force: bool,
    requester: Option<&str>,
) -> Result<Option<Mode>, Box<dyn std::error::Error + Send + Sync>> {
    if command.is_empty() {
        log::warn!("no command set for {}", run.id);
        return Ok(None);
    }
    if command != run.command {
        log::warn!(
            "Not publishing {}/{}: command has changed. Build used {:?}, now: {:?}. Rescheduling.",
            run.codebase,
            run.campaign,
            run.command,
            command
        );
        ::metrics::counter!(crate::metrics::COMMAND_CHANGED_TOTAL).increment(1);
        let reschedule_requester = format!(
            "publisher (changed policy: {:?} -> {:?})",
            run.command, command
        );
        if let Err(e) = janitor::schedule::do_schedule(
            conn,
            &run.campaign,
            &run.codebase,
            "update-new-mp",
            Some(&run.change_set),
            None,
            true,
            Some(&reschedule_requester),
            None,
            Some(command),
        )
        .await
        {
            log::warn!("Failed to reschedule after command change: {}", e);
        }
        return Ok(None);
    }

    let publish_id = new_publish_id();
    if matches!(mode, Mode::BuildOnly | Mode::Skip) {
        return Ok(None);
    }

    if run.result_branches.is_none() {
        log::warn!("no result branches for {}", run.id);
        ::metrics::counter!(crate::metrics::NO_RESULT_BRANCHES_TOTAL).increment(1);
        return Ok(None);
    }
    let (remote_branch_name, base_revision, revision) = match run.get_result_branch(role) {
        Some(t) => t,
        None => {
            log::warn!("unable to find branch with role {}: {}", role, run.id);
            ::metrics::counter!(crate::metrics::MISSING_MAIN_RESULT_BRANCH_TOTAL).increment(1);
            return Ok(None);
        }
    };
    let revision = match revision {
        Some(r) => r,
        None => {
            log::warn!(
                "run {} role {} has no tip revision; skipping publish",
                run.id,
                role
            );
            return Ok(None);
        }
    };
    let target_branch_url = role_branch_url(target_branch_url, Some(&remote_branch_name));

    // Bail if this run has already been published for this
    // (target_url, branch_name, revision) tuple.
    if !force {
        let modes_to_check: Vec<Mode> = if mode == Mode::AttemptPush {
            vec![Mode::Propose, Mode::Push]
        } else {
            vec![mode]
        };
        let branch_name_for_lookup = campaign_config.branch_name.as_deref().unwrap_or("");
        if crate::state::already_published(
            conn,
            &target_branch_url,
            branch_name_for_lookup,
            &revision,
            &modes_to_check,
        )
        .await?
        {
            return Ok(None);
        }
    }

    // Propose / AttemptPush policy guards: downgrade to BuildOnly
    // when the bucket is over its limit or we published too recently.
    let mut mode = mode;
    if matches!(mode, Mode::Propose | Mode::AttemptPush) {
        let open_mp =
            crate::state::get_open_merge_proposal(conn, &run.codebase, &run.campaign).await?;
        if open_mp.is_none() {
            if let Some(bucket) = rate_limit_bucket {
                let limiter_decision = {
                    match bucket_rate_limiter.lock() {
                        Ok(guard) => Some(guard.check_allowed(bucket)),
                        Err(e) => {
                            log::error!(
                                "publish_from_policy: bucket_rate_limiter mutex poisoned: {}",
                                e
                            );
                            None
                        }
                    }
                };
                if let Some(decision) = limiter_decision {
                    if !decision.is_allowed() {
                        log::debug!(
                            "Not creating proposal for {}/{}: bucket {} rate-limited",
                            run.codebase,
                            run.campaign,
                            bucket
                        );
                        mode = Mode::BuildOnly;
                    }
                }
            }
            if let Some(max_days) = max_frequency_days {
                if let Some(last_published) =
                    crate::state::check_last_published(conn, &run.campaign, &run.codebase).await?
                {
                    let age = chrono::Utc::now() - last_published;
                    if age.num_days() < max_days as i64 {
                        log::debug!(
                            "Not creating proposal for {}/{}: was published already in last {} days (at {})",
                            run.codebase,
                            run.campaign,
                            max_days,
                            last_published
                        );
                        mode = Mode::BuildOnly;
                    }
                }
            }
        }
    }
    if matches!(mode, Mode::BuildOnly | Mode::Skip) {
        return Ok(None);
    }

    let unchanged_run = get_unchanged_run(conn, run, base_revision.as_ref()).await?;

    // Scoped hack: skip the binary diff requirement when the control run
    // failed with the metadata-invalid error on the lintian-fixes campaign.
    let mut require_binary_diff = require_binary_diff;
    if let Some((_, ref code)) = unchanged_run {
        if code == "debian-upstream-metadata-invalid" && run.campaign == "lintian-fixes" {
            require_binary_diff = false;
        }
    }

    let derived_name = derived_branch_name(conn, campaign_config, run, role).await?;

    let vcs_manager = match run.vcs_type.and_then(|v| vcs_managers.get(&v)) {
        Some(m) => m.as_ref(),
        None => {
            log::warn!(
                "publish_from_policy: no VcsManager registered for vcs_type {:?}",
                run.vcs_type
            );
            return Ok(None);
        }
    };

    let tags: Option<Vec<(String, RevisionId)>> = run.result_tags.as_ref().map(|t| {
        t.iter()
            .map(|tag| (tag.actual_name.clone(), tag.revision.clone()))
            .collect()
    });
    let codemod_result = run.result.clone().unwrap_or(serde_json::Value::Null);
    let extra_context = template_extra_context(run);

    log::info!(
        "Publishing {} / {:?} / {} (mode: {})",
        run.codebase,
        run.command,
        role,
        mode
    );

    let publish_outcome = publish_worker
        .publish_one(
            &run.campaign,
            &run.codebase,
            &run.command,
            &target_branch_url,
            mode,
            role,
            &revision,
            &run.id,
            unchanged_run.as_ref().map(|(id, _)| id),
            &derived_name,
            rate_limit_bucket,
            vcs_manager,
            None, // bucket_rate_limiter: !Send guard would poison the future
            require_binary_diff,
            run_sufficient_for_proposal(campaign_config, run.value),
            None, // reviewers
            tags,
            campaign_config.merge_proposal.commit_message.as_deref(),
            campaign_config.merge_proposal.title.as_deref(),
            &campaign_config.merge_proposal.label,
            &codemod_result,
            None, // existing_mp_url
            Some(&extra_context),
            None, // derived_owner
            None, // auto_merge
        )
        .await;

    // Fold the outcome into (code, description, Option<publish_result>).
    // On PublishFailure, Python routes the exception through
    // handle_publish_failure and then creates a synthetic PublishResult
    // with description "Nothing to do" before falling through to
    // store_publish and pubsub. We do the same, except we track the
    // fact that there's no real PublishOneResult and fill the
    // store_publish fields with our known locals.
    let (code, description, publish_result_opt) = match publish_outcome {
        Ok(r) => ("success".to_string(), None, Some(r)),
        Err(PublishError::BranchBusy(url)) => {
            log::info!("Branch {} was busy", url);
            return Ok(None);
        }
        Err(e @ PublishError::Failure { .. }) => {
            let (code, description) =
                handle_publish_failure(&e, conn, run, "update-new-mp").await?;
            if code == "nothing-to-do" {
                log::info!("Nothing to do.");
            } else {
                log::info!("Failed({}): {}", code, description);
            }
            (code, Some(description), None)
        }
        Err(other) => return Err(Box::new(other)),
    };

    // MODE_ATTEMPT_PUSH collapses now that we know whether a
    // proposal was created.
    let effective_mode = if mode == Mode::AttemptPush {
        if publish_result_opt
            .as_ref()
            .and_then(|r| r.proposal_url())
            .is_some()
        {
            Mode::Propose
        } else {
            Mode::Push
        }
    } else {
        mode
    };

    // Persist the outcome. Fields that only exist on a real
    // PublishOneResult are pulled from it when available; otherwise
    // we fall back to the locals we used to call publish_one.
    let branch_name_for_store = publish_result_opt
        .as_ref()
        .map(|r| r.branch_name().to_string())
        .or_else(|| campaign_config.branch_name.clone());
    let target_url_for_store = publish_result_opt
        .as_ref()
        .map(|r| r.target_branch_url().clone())
        .unwrap_or_else(|| target_branch_url.clone());
    let target_web_url_for_store: Option<url::Url> = publish_result_opt
        .as_ref()
        .and_then(|r| r.target_branch_web_url().cloned());
    let proposal_url_for_store: Option<url::Url> = publish_result_opt
        .as_ref()
        .and_then(|r| r.proposal_url().cloned());

    crate::state::store_publish(
        conn,
        &run.change_set,
        &run.codebase,
        branch_name_for_store.as_deref(),
        Some(&target_url_for_store),
        target_web_url_for_store.as_ref().map(|u| u.as_str()),
        base_revision.as_ref(),
        Some(&revision),
        role,
        effective_mode,
        &code,
        description.as_deref(),
        proposal_url_for_store.as_ref(),
        rate_limit_bucket,
        Some(&publish_id),
        requester,
        Some(&run.id),
    )
    .await?;

    // Bucket bump: matches publish_one's internal behavior when
    // is_new=true. We still do it here because we pass None for
    // bucket_rate_limiter into publish_one (see the !Send note).
    // Matches the Prometheus counter bumps at
    // py/janitor/publish.py:414-420 (new_merge_proposal_count,
    // merge_proposal_count{status=open}, open_proposal_count,
    // bucket_proposal_count{bucket}) - each `.inc()` fires once
    // per successful new proposal.
    if let Some(r) = publish_result_opt.as_ref() {
        if r.is_new().unwrap_or(false) && r.proposal_url().is_some() {
            ::metrics::counter!(crate::metrics::NEW_MERGE_PROPOSALS_TOTAL).increment(1);
            ::metrics::gauge!(crate::metrics::MERGE_PROPOSALS, "status" => "open").increment(1.0);
            ::metrics::gauge!(crate::metrics::OPEN_PROPOSALS).increment(1.0);
            if let Some(bucket) = rate_limit_bucket {
                if let Ok(mut guard) = bucket_rate_limiter.lock() {
                    guard.inc(bucket);
                } else {
                    log::error!("publish_from_policy: bucket_rate_limiter mutex poisoned");
                }
                ::metrics::gauge!(
                    crate::metrics::BUCKET_PROPOSALS,
                    "bucket" => bucket.to_string()
                )
                .increment(1.0);
            }
        }
    }

    let publish_delay_secs: Option<f64> = if code == "success" {
        let secs = (chrono::Utc::now() - run.finish_time).num_milliseconds() as f64 / 1000.0;
        ::metrics::histogram!(crate::metrics::PUBLISH_LATENCY_SECONDS).record(secs);
        Some(secs)
    } else {
        None
    };

    if let Some(manager) = redis_manager {
        let entry = janitor_types::api::publish::PublishedEntry {
            id: publish_id.clone(),
            codebase: run.codebase.clone(),
            campaign: run.campaign.clone(),
            proposal_url: proposal_url_for_store.clone(),
            mode: effective_mode,
            main_branch_url: target_url_for_store.clone(),
            main_branch_browse_url: target_web_url_for_store.clone(),
            branch_name: branch_name_for_store.clone(),
            result_code: code.clone(),
            result: run.result.clone(),
            role: role.to_string(),
            run_id: run.id.clone(),
            publish_delay: publish_delay_secs,
        };
        let payload = serde_json::to_string(&entry)?;
        manager
            .publisher()
            .publish_to_channel("publish", &payload)
            .await?;
    }

    if code == "success" {
        Ok(Some(effective_mode))
    } else {
        Ok(None)
    }
}

/// Publish a single run under a given mode/role and persist the result.
///
/// Looks up the role-specific branch, resolves an `unchanged_run_id`
/// from the main-branch revision, calls `publish_worker.publish_one`,
/// writes the outcome to the `publish` / `merge_proposal` tables via
/// `state::store_publish`, and publishes a JSON entry on the `"publish"`
/// Redis channel for the site service's pubsub forwarder. On
/// `BranchBusy`, returns Ok(()) without writing anything.
#[allow(clippy::too_many_arguments)]
pub async fn publish_and_store(
    conn: &sqlx::PgPool,
    redis_manager: Option<&Arc<janitor::redis::RedisManager>>,
    campaign_config: &Campaign,
    publish_worker: &PublishWorker,
    publish_id: &PublishId,
    run: &janitor::state::Run,
    mode: Mode,
    role: &str,
    rate_limit_bucket: Option<&str>,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    bucket_rate_limiter: &Mutex<Box<dyn rate_limiter::RateLimiter>>,
    allow_create_proposal: Option<bool>,
    require_binary_diff: bool,
    requester: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (remote_branch_name, _base_revision, revision) = run
        .get_result_branch(role)
        .ok_or_else(|| format!("run {} has no result branch for role {}", run.id, role))?;
    let revision =
        revision.ok_or_else(|| format!("run {} role {} has no tip revision", run.id, role))?;

    let target_branch_url = run_target_branch_url(run, &remote_branch_name)?;

    // Python: `if allow_create_proposal is None: allow_create_proposal = run_sufficient_for_proposal(...)`.
    // In practice callers always pass a concrete bool, but preserve
    // the fallback for parity.
    let allow_create_proposal = allow_create_proposal
        .unwrap_or_else(|| run_sufficient_for_proposal(campaign_config, run.value));

    // Most recent successful run on the same codebase at the same
    // main-branch revision. Used as `unchanged_id` so the publisher
    // can diff against the pre-codemod tree. Matches the inline SQL
    // in py/janitor/publish.py::publish_and_store.
    let unchanged_run_id: Option<RunId> = if let Some(main_rev) = run.main_branch_revision.as_ref()
    {
        sqlx::query_scalar::<_, RunId>(
            "SELECT id FROM run \
                 WHERE codebase = $1 AND revision = $2 AND result_code = 'success' \
                 ORDER BY finish_time DESC LIMIT 1",
        )
        .bind(&run.codebase)
        .bind(main_rev.to_string())
        .fetch_optional(conn)
        .await?
    } else {
        None
    };

    let derived_name = derived_branch_name(conn, campaign_config, run, role).await?;

    let vcs_manager = run
        .vcs_type
        .and_then(|v| vcs_managers.get(&v))
        .ok_or_else(|| format!("no VcsManager registered for vcs_type {:?}", run.vcs_type))?
        .as_ref();

    let tags: Option<Vec<(String, RevisionId)>> = run.result_tags.as_ref().map(|t| {
        t.iter()
            .map(|tag| (tag.actual_name.clone(), tag.revision.clone()))
            .collect()
    });

    let codemod_result = run.result.clone().unwrap_or(serde_json::Value::Null);
    let extra_context = template_extra_context(run);

    // Don't pass the bucket_rate_limiter through publish_one: its
    // std::sync::Mutex guard is !Send and can't be held across the
    // publish_one .await without poisoning the surrounding future.
    // Instead, on a successful publish that created a new proposal,
    // increment the bucket counter below in a tight sync scope.
    let publish_outcome = publish_worker
        .publish_one(
            &run.campaign,
            &run.codebase,
            &run.command,
            &target_branch_url,
            mode,
            role,
            &revision,
            &run.id,
            unchanged_run_id.as_ref(),
            &derived_name,
            rate_limit_bucket,
            vcs_manager,
            None, // bucket_rate_limiter: bumped below on success
            require_binary_diff,
            allow_create_proposal,
            None, // reviewers
            tags,
            campaign_config.merge_proposal.commit_message.as_deref(),
            campaign_config.merge_proposal.title.as_deref(),
            &campaign_config.merge_proposal.label,
            &codemod_result,
            None, // existing_mp_url
            Some(&extra_context),
            None, // derived_owner
            None, // auto_merge
        )
        .await;

    match publish_outcome {
        Err(PublishError::BranchBusy(url)) => {
            log::debug!("Branch {} was busy while publishing", url);
            Ok(())
        }
        Err(PublishError::Failure { code, description }) => {
            crate::state::store_publish(
                conn,
                &run.change_set,
                &run.codebase,
                campaign_config.branch_name.as_deref(),
                Some(&target_branch_url),
                None, // target_branch_web_url
                run.main_branch_revision.as_ref(),
                run.revision.as_ref(),
                role,
                mode,
                &code,
                Some(&description),
                None, // merge_proposal_url
                None, // rate_limit_bucket
                Some(publish_id),
                requester,
                Some(&run.id),
            )
            .await?;

            if let Some(manager) = redis_manager {
                let entry = janitor_types::api::publish::PublishFailedEntry {
                    id: publish_id.clone(),
                    mode,
                    result_code: code.clone(),
                    description: description.clone(),
                    campaign: run.campaign.clone(),
                    main_branch_url: target_branch_url.clone(),
                    result: run.result.clone(),
                    codebase: run.codebase.clone(),
                };
                let payload = serde_json::to_string(&entry)?;
                manager
                    .publisher()
                    .publish_to_channel("publish", &payload)
                    .await?;
            }
            Ok(())
        }
        Err(other) => Err(Box::new(other)),
        Ok(publish_result) => {
            // MODE_ATTEMPT_PUSH collapses to propose or push based on
            // whether publish_one ended up creating a proposal.
            let effective_mode = if mode == Mode::AttemptPush {
                if publish_result.proposal_url().is_some() {
                    Mode::Propose
                } else {
                    Mode::Push
                }
            } else {
                mode
            };

            crate::state::store_publish(
                conn,
                &run.change_set,
                &run.codebase,
                Some(publish_result.branch_name()),
                Some(publish_result.target_branch_url()),
                publish_result.target_branch_web_url().map(|u| u.as_str()),
                run.main_branch_revision.as_ref(),
                run.revision.as_ref(),
                role,
                effective_mode,
                "success",
                None,
                publish_result.proposal_url(),
                rate_limit_bucket,
                Some(publish_id),
                requester,
                Some(&run.id),
            )
            .await?;

            // Rate-limiter bump: match publish_one's internal behavior
            // in Python (is_new=True + proposal_url + bucket set).
            if publish_result.is_new().unwrap_or(false) && publish_result.proposal_url().is_some() {
                if let Some(bucket) = rate_limit_bucket {
                    if let Ok(mut guard) = bucket_rate_limiter.lock() {
                        guard.inc(bucket);
                    } else {
                        log::error!("publish_and_store: bucket_rate_limiter mutex poisoned");
                    }
                }
            }

            let publish_delay_secs =
                (chrono::Utc::now() - run.finish_time).num_milliseconds() as f64 / 1000.0;
            ::metrics::histogram!(crate::metrics::PUBLISH_LATENCY_SECONDS)
                .record(publish_delay_secs);

            if let Some(manager) = redis_manager {
                let entry = janitor_types::api::publish::PublishedEntry {
                    id: publish_id.clone(),
                    campaign: run.campaign.clone(),
                    proposal_url: publish_result.proposal_url().cloned(),
                    mode: effective_mode,
                    main_branch_url: publish_result.target_branch_url().clone(),
                    main_branch_browse_url: publish_result.target_branch_web_url().cloned(),
                    branch_name: Some(publish_result.branch_name().to_string()),
                    result_code: "success".to_string(),
                    result: run.result.clone(),
                    role: role.to_string(),
                    publish_delay: Some(publish_delay_secs),
                    run_id: run.id.clone(),
                    codebase: run.codebase.clone(),
                };
                let payload = serde_json::to_string(&entry)?;
                manager
                    .publisher()
                    .publish_to_channel("publish", &payload)
                    .await?;
            }
            Ok(())
        }
    }
}

/// Source revision, source branch URL, can_be_merged and target branch URL.
type MpForgeInfo = (
    Result<Option<RevisionId>, BrzError>,
    Result<Option<url::Url>, BrzError>,
    Result<bool, BrzError>,
    Result<Option<url::Url>, BrzError>,
);

/// Ask the forge about `mp` one call at a time: the calls share one HTTP connection.
async fn get_mp_forge_info(
    mp: &breezyshim::forge::MergeProposal,
) -> Result<MpForgeInfo, CheckMpError> {
    let mp = mp.clone();
    tokio::task::spawn_blocking(move || {
        (
            mp.get_source_revision(),
            mp.get_source_branch_url(),
            mp.can_be_merged(),
            mp.get_target_branch_url(),
        )
    })
    .await
    .map_err(|_| CheckMpError::Brz("forge call task join error".to_string()))
}

/// Verify a previously-published merge proposal is still in good shape,
/// updating our local state and republishing if a newer run has arrived.
///
/// Walks the proposal's source revision / target branch / can_be_merged
/// state, recovers the codebase + rate-limit bucket through several
/// progressively-weaker fallbacks, carries forward any
/// abandoned/applied/rejected status from the publisher's own state,
/// and either bumps `last_scanned` or pushes a full update through
/// `ProposalInfoManager::update_proposal_info`. For open proposals
/// with modification capacity the function then runs the action loop:
/// orphaned-MP recovery, last-run failure handling, abandon on
/// insufficient value, role / target rename, and (when a newer run
/// is available) the `publish_one` republish path.
async fn check_existing_mp(
    conn: &sqlx::PgPool,
    redis: Option<RedisConnectionManager>,
    config: &janitor::config::Config,
    publish_worker: &crate::PublishWorker,
    mp: &breezyshim::forge::MergeProposal,
    status: breezyshim::forge::MergeProposalStatus,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    bucket_rate_limiter: &Mutex<Box<dyn crate::rate_limiter::RateLimiter>>,
    modification: Option<&mut ModificationAttempt<'_>>,
    mps_per_bucket: Option<
        &mut HashMap<janitor_types::publish::MergeProposalStatus, HashMap<String, usize>>,
    >,
    mut possible_transports: Option<&mut Vec<breezyshim::transport::Transport>>,
    http_client: &reqwest_middleware::ClientWithMiddleware,
) -> Result<bool, CheckMpError> {
    let mp_url = mp.url().map_err(CheckMpError::from)?;
    log::debug!("Checking existing merge proposal: {}", mp_url);

    // Load whatever we already know about this proposal.
    let mut proposal_info_manager =
        crate::proposal_info::ProposalInfoManager::new(conn.clone(), redis.clone()).await;
    let old_proposal_info = proposal_info_manager.get_proposal_info(&mp_url).await?;

    let (mut codebase, mut rate_limit_bucket) = if let Some(info) = &old_proposal_info {
        // info.codebase is Option<CodebaseName> - the merge_proposal
        // row's codebase can be NULL for forge-discovered proposals
        // we haven't matched to a candidate yet. Pass through as-is;
        // the guess-from-revision pass below will populate it.
        (info.codebase.clone(), info.rate_limit_bucket.clone())
    } else {
        (None, None)
    };

    // Freshness gate: skip the per-MP forge fetches + source
    // branch open when we already have a recent persisted record
    // and the forge-reported status matches the persisted family.
    // Without this, every cycle re-runs ~5 forge API calls and a
    // network branch open for every one of ~14k MPs we own -
    // consistently outpacing the configured cycle interval and
    // starving `publish_pending_ready` (the step that actually
    // creates new proposals). A 24h staleness window means a
    // forge-side status flip is reflected at most one threshold
    // late, which is acceptable for the MP lifecycle (open ->
    // merged/closed). Express the threshold as a function so the
    // pure helper below stays unit-testable without a clock.
    if let Some(info) = &old_proposal_info {
        if check_existing_mp_should_skip_per_mp_fetch(
            status,
            &info.status,
            info.last_scanned,
            chrono::Utc::now(),
            CHECK_EXISTING_MP_FRESH_THRESHOLD,
        ) {
            log::debug!(
                "Skipping per-MP forge fetch for {} (already scanned recently with matching status)",
                mp_url
            );
            bump_last_scanned(conn, &mp_url).await?;
            // The persisted status string maps to one of the
            // publisher-level enum variants - fall back to Open if
            // it's an unknown value (the gate above already
            // rejected such rows, but keep the parse infallible).
            let effective_status = info
                .status
                .parse::<janitor_types::publish::MergeProposalStatus>()
                .unwrap_or(janitor_types::publish::MergeProposalStatus::Open);
            return finish_check_existing_mp_no_action(
                effective_status,
                rate_limit_bucket.as_deref(),
                mps_per_bucket,
            );
        }
    }

    // Forge calls: source revision, source branch URL, can_be_merged,
    // target branch URL. See get_mp_forge_info.
    //
    // Log-and-continue on failure: bailing out of the whole MP would
    // mean last_scanned never gets updated and the next scan retries
    // the same broken MP forever.
    let (revision_res, source_branch_url_res, can_be_merged_res, target_branch_url_res) =
        get_mp_forge_info(mp).await?;

    let mut revision: Option<RevisionId> = revision_res.unwrap_or_else(|e| {
        log::debug!("Failed to get source revision for {}: {}", mp_url, e);
        None
    });
    let source_branch_url = source_branch_url_res.unwrap_or_else(|e| {
        log::debug!("Failed to get source branch URL for {}: {}", mp_url, e);
        None
    });
    let can_be_merged = can_be_merged_res.ok();
    let target_branch_url = target_branch_url_res.unwrap_or_else(|e| {
        log::debug!("Failed to get target branch URL for {}: {}", mp_url, e);
        None
    });

    // Resolve the source branch name. Python prefers the
    // opened branch's `.name` (set in the silver_platter fallback
    // below) over the URL segment params, so leave this None for
    // now - the fallback may fill it in.
    let mut source_branch_name: Option<String> = None;

    // If get_source_revision returned None, try to open the source branch
    // directly and read its tip revision and name. open_branch is
    // synchronous and blocks briefly on the network round-trip; threading
    // possible_transports through lets repeated calls in the same scan
    // reuse forge transports.
    if revision.is_none() {
        if let Some(source_url) = source_branch_url.as_ref() {
            let result = silver_platter::vcs::open_branch(
                source_url,
                possible_transports.as_deref_mut(),
                None,
                None,
            );
            match result {
                Ok(branch) => {
                    revision = Some(branch.last_revision());
                    source_branch_name = branch.name();
                }
                Err(e @ silver_platter::vcs::BranchOpenError::RateLimited { .. }) => {
                    return Err(e.into());
                }
                Err(silver_platter::vcs::BranchOpenError::Missing { .. })
                | Err(silver_platter::vcs::BranchOpenError::Unavailable { .. })
                | Err(silver_platter::vcs::BranchOpenError::TemporarilyUnavailable { .. }) => {
                    // Branch missing or unavailable: leave revision unset.
                }
                Err(e) => log::warn!("Failed to open source branch for {}: {}", mp_url, e),
            }
        }
    }

    // If the source branch name is still unknown but we know
    // the source URL, fall back to the URL's segment params.
    if source_branch_name.is_none() {
        if let Some(url) = &source_branch_url {
            let segment_params = breezyshim::urlutils::split_segment_parameters(url).1;
            source_branch_name = segment_params
                .get("branch")
                .map(|b| breezyshim::urlutils::unescape_utf8(b));
        }
    }

    // Final revision fallback: when neither the forge nor an
    // open of the source branch produced a revision, fall back to
    // the persisted proposal_info.revision.
    if revision.is_none() {
        if let Some(info) = &old_proposal_info {
            if let Some(rev_str) = &info.revision {
                revision = Some(RevisionId::from(rev_str.as_bytes().to_vec()));
            }
        }
    }

    // Codebase + bucket fallback chain. Note: Python tries the
    // *target* branch URL here, not the source - that's the URL
    // codebase rows are keyed on. We keep parity.
    if rate_limit_bucket.is_none() {
        if let Some(target_url) = &target_branch_url {
            match crate::state::guess_codebase_from_branch_url(
                conn,
                target_url,
                possible_transports.as_deref_mut(),
            )
            .await
            {
                Ok(Some(cb)) => {
                    log::info!(
                        "Guessed codebase ({}) for {} from target branch URL.",
                        cb,
                        mp_url
                    );
                    codebase = Some(cb);
                }
                Ok(None) => {}
                Err(e) => log::warn!(
                    "guess_codebase_from_branch_url failed for {}: {}",
                    mp_url,
                    e
                ),
            }
        }
        if codebase.is_none() {
            if let Some(rev) = &revision {
                match crate::state::guess_proposal_info_from_revision(conn, rev).await {
                    Ok((Some(cb), bucket)) => {
                        log::info!(
                            "Guessed codebase ({}) for {} based on revision.",
                            cb,
                            mp_url
                        );
                        codebase = Some(cb);
                        rate_limit_bucket = bucket;
                    }
                    Ok((None, _)) => {
                        log::warn!("No codebase known for {} ({:?})", mp_url, target_branch_url);
                    }
                    Err(e) => log::warn!(
                        "guess_proposal_info_from_revision failed for {}: {}",
                        mp_url,
                        e
                    ),
                }
            }
        } else if let (Some(cb), Some(branch_name)) = (&codebase, source_branch_name.as_deref()) {
            match crate::state::guess_rate_limit_bucket(conn, cb, branch_name).await {
                Ok(bucket) => rate_limit_bucket = bucket,
                Err(e) => log::warn!("guess_rate_limit_bucket failed for {}: {}", mp_url, e),
            }
        }
    }

    // Status carry-forward. Map the forge status into our richer
    // enum, then promote it back to whatever publisher-level status
    // we had previously persisted (abandoned / applied / rejected)
    // when the forge has merely told us the proposal is closed.
    let mut effective_status: janitor_types::publish::MergeProposalStatus = match status {
        breezyshim::forge::MergeProposalStatus::Open => {
            janitor_types::publish::MergeProposalStatus::Open
        }
        breezyshim::forge::MergeProposalStatus::Merged => {
            janitor_types::publish::MergeProposalStatus::Merged
        }
        breezyshim::forge::MergeProposalStatus::Closed => {
            janitor_types::publish::MergeProposalStatus::Closed
        }
        breezyshim::forge::MergeProposalStatus::All => {
            janitor_types::publish::MergeProposalStatus::Open
        }
    };
    if let Some(info) = &old_proposal_info {
        if effective_status == janitor_types::publish::MergeProposalStatus::Closed
            && matches!(info.status.as_str(), "abandoned" | "applied" | "rejected")
        {
            if let Ok(richer) = info
                .status
                .parse::<janitor_types::publish::MergeProposalStatus>()
            {
                effective_status = richer;
            }
        }
    }

    // Decide whether the persisted state needs an update or just a
    // last_scanned bump.
    let needs_update = match &old_proposal_info {
        None => true,
        Some(info) => {
            info.status != effective_status.to_string()
                || info.revision != revision.as_ref().map(|r| r.to_string())
                || info.target_branch_url != target_branch_url.as_ref().map(|u| u.to_string())
                || info.rate_limit_bucket != rate_limit_bucket
                || info.can_be_merged != can_be_merged
        }
    };

    // Look up the run that produced this proposal - it's needed
    // here even when no update is required so the bottom half can
    // know whether to act on an open MP.
    let mut mp_run = if needs_update {
        // `merge_proposal.codebase` has a FK to codebase(name); empty
        // string fails the FK. Pass None when we couldn't identify
        // the local codebase so sqlx binds NULL - schema allows it
        // (`codebase text references codebase(name) on delete set null`).
        // Python passes Optional[str] here for the same reason.
        let codebase_for_update: Option<&CodebaseName> = codebase.as_ref();
        let mp_run = crate::state::get_merge_proposal_run(conn, &mp_url).await?;
        let campaign_for_update = mp_run.as_ref().map(|r| &r.campaign);
        let target_url_for_update = match &target_branch_url {
            Some(u) => u.clone(),
            None => {
                // Without a target branch URL we can't update the
                // ProposalInfoManager row; fall back to bumping last_scanned
                // only and treat this like the unchanged path.
                log::warn!(
                    "No target branch URL for {}, skipping ProposalInfoManager update",
                    mp_url
                );
                bump_last_scanned(conn, &mp_url).await?;
                return finish_check_existing_mp_no_action(
                    effective_status,
                    rate_limit_bucket.as_deref(),
                    mps_per_bucket,
                );
            }
        };
        proposal_info_manager
            .update_proposal_info(
                mp,
                effective_status,
                revision.as_ref(),
                codebase_for_update,
                &target_url_for_update,
                campaign_for_update,
                can_be_merged,
                rate_limit_bucket.as_deref(),
            )
            .await?;
        mp_run
    } else {
        bump_last_scanned(conn, &mp_url).await?;
        None
    };

    // Update the bucket counter.
    if let (Some(mps_per_bucket), Some(bucket)) = (mps_per_bucket, rate_limit_bucket.as_deref()) {
        *mps_per_bucket
            .entry(effective_status)
            .or_default()
            .entry(bucket.to_string())
            .or_insert(0) += 1;
    }

    if status != breezyshim::forge::MergeProposalStatus::Open {
        return Ok(false);
    }
    if let Some(attempt) = modification {
        if !attempt.reserve().await {
            return Ok(false);
        }
    }

    // Active loop entry. Make sure mp_run is loaded - it might
    // not have been if the diff-detection skipped the update path.
    if mp_run.is_none() {
        mp_run = crate::state::get_merge_proposal_run(conn, &mp_url).await?;
    }

    // Orphaned-MP recovery. If there's no run row but we know the
    // codebase + source_branch_name, look up the matching campaign by
    // branch name and either reschedule a fresh run for it or fall
    // through with a synthetic mp_run so the republish path can act.
    // Without those we cannot proceed and raise NoRunForMergeProposal.
    if mp_run.is_none() {
        let cb = codebase.as_ref();
        let branch = source_branch_name.as_deref();
        match (cb, branch) {
            (Some(cb), Some(branch_name)) => {
                if let Some((campaign_name, role)) =
                    config.find_campaign_by_branch_name(branch_name)
                {
                    let campaign_name = janitor_types::Campaign::new(campaign_name)?;
                    log::warn!(
                        "Recovered orphaned merge proposal {} (codebase={}, campaign={})",
                        mp_url,
                        cb,
                        campaign_name
                    );
                    let last_run =
                        crate::state::get_last_effective_run(conn, cb, &campaign_name).await?;
                    if last_run.is_none() {
                        match janitor::schedule::do_schedule(
                            conn,
                            &campaign_name,
                            cb,
                            "update-existing-mp",
                            None,
                            None,
                            true,
                            Some("publisher (orphaned merge proposal)"),
                            None,
                            None,
                        )
                        .await
                        {
                            Ok(_) => {
                                log::warn!("Rescheduled orphaned merge proposal {}", mp_url);
                                return Ok(false);
                            }
                            Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
                                log::warn!(
                                    "Candidate unavailable while attempting to reschedule \
                                     orphaned {} ({}/{})",
                                    mp_url,
                                    cb,
                                    campaign_name
                                );
                                return Err(CheckMpError::NoRunForMergeProposal(mp_url.clone()));
                            }
                            Err(e) => {
                                log::warn!(
                                    "Failed to reschedule orphaned merge proposal {}: {}",
                                    mp_url,
                                    e
                                );
                                return Err(CheckMpError::NoRunForMergeProposal(mp_url.clone()));
                            }
                        }
                    }
                    // We have a last_run but no mp_run. Python builds
                    // a synthetic mp_run dict from the campaign + role
                    // it just recovered, the proposal's forge state,
                    // and the source revision, and lets the republish
                    // path take over.
                    let synth_revision = match revision.as_ref() {
                        Some(r) => r.clone(),
                        None => {
                            log::warn!(
                                "Recovered orphan {} has no source revision; not acting",
                                mp_url
                            );
                            return Ok(false);
                        }
                    };
                    let synth_branch_url = match target_branch_url.as_ref() {
                        Some(u) => u.to_string(),
                        None => {
                            log::warn!(
                                "Recovered orphan {} has no target branch URL; not acting",
                                mp_url
                            );
                            return Ok(false);
                        }
                    };
                    log::warn!("Going ahead with dummy old run for {}", mp_url);
                    mp_run = Some(crate::state::MergeProposalRun {
                        id: None,
                        campaign: campaign_name,
                        branch_url: Some(synth_branch_url),
                        value: None,
                        role: role.to_string(),
                        remote_branch_name: String::new(),
                        revision: synth_revision,
                        codebase: cb.clone(),
                        change_set: None,
                    });
                } else {
                    return Err(CheckMpError::NoRunForMergeProposal(mp_url.clone()));
                }
            }
            _ => return Err(CheckMpError::NoRunForMergeProposal(mp_url.clone())),
        }
    }

    let mp_run = mp_run.expect("checked above that mp_run is Some");
    let mp_run_branch_url = mp_run.branch_url.as_deref().map(|u| {
        u.parse::<url::Url>()
            .expect("run has an invalid branch URL")
    });

    // Resolve mp_remote_branch_name. Prefer the value the run recorded;
    // if it's empty, fall back to opening the target branch and reading
    // its `.name`.
    let mut mp_remote_branch_name: Option<String> = if mp_run.remote_branch_name.is_empty() {
        None
    } else {
        Some(mp_run.remote_branch_name.clone())
    };
    if mp_remote_branch_name.is_none() {
        let candidate_target = target_branch_url.clone().or(mp_run_branch_url.clone());
        if let Some(target_url) = candidate_target {
            match silver_platter::vcs::open_branch(
                &target_url,
                possible_transports.as_deref_mut(),
                None,
                None,
            ) {
                Ok(branch) => {
                    mp_remote_branch_name = branch.name();
                }
                Err(e @ silver_platter::vcs::BranchOpenError::RateLimited { .. }) => {
                    return Err(e.into());
                }
                Err(silver_platter::vcs::BranchOpenError::Missing { .. })
                | Err(silver_platter::vcs::BranchOpenError::Unavailable { .. })
                | Err(silver_platter::vcs::BranchOpenError::TemporarilyUnavailable { .. }) => {
                    // Branch missing or unavailable: leave revision unset.
                }
                Err(e) => log::warn!("Failed to open target branch for {}: {}", mp_url, e),
            }
        } else {
            log::warn!(
                "{}: no target branch URL available to resolve remote branch name",
                mp_url
            );
        }
    }

    // Fetch the latest effective run for this campaign +
    // codebase so we can compare it against the run that produced
    // the proposal.
    let last_run =
        match crate::state::get_last_effective_run(conn, &mp_run.codebase, &mp_run.campaign).await?
        {
            Some(run) => run,
            None => {
                log::warn!(
                    "{}: Unable to find any relevant runs (codebase={}, campaign={}).",
                    mp_url,
                    mp_run.codebase,
                    mp_run.campaign
                );
                return Ok(false);
            }
        };

    // Resolve campaign config (needed both for value-threshold and
    // commit-message templating downstream).
    let campaign_config = match config.get_campaign(&mp_run.campaign) {
        Some(c) => c,
        None => {
            log::warn!(
                "Campaign {} no longer in config, leaving merge proposal {} alone",
                mp_run.campaign,
                mp_url
            );
            return Ok(false);
        }
    };

    let mut target_branch_url = target_branch_url.clone().or(mp_run_branch_url.clone());

    // Closed-as-applied: a follow-up run came in and produced
    // nothing, meaning the changes have already been merged in some
    // other way. Close the proposal as "applied".
    if last_run.result_code == "nothing-to-do" {
        log::info!(
            "{}: Last run produced no changes; closing proposal as applied.",
            mp_url
        );
        if let (Some(rev), Some(target)) = (revision.as_ref(), target_branch_url.as_ref()) {
            return Ok(try_close_mp(
                &mut proposal_info_manager,
                mp,
                &mp_url,
                janitor_types::publish::MergeProposalStatus::Applied,
                rev,
                &mp_run.codebase,
                target,
                &mp_run.campaign,
                can_be_merged,
                rate_limit_bucket.as_deref(),
                "This merge proposal will be closed, since all remaining changes have been applied independently.",
            )
            .await);
        } else {
            log::warn!(
                "{}: Cannot close-as-applied without revision + target URL",
                mp_url
            );
            return Ok(false);
        }
    }

    // Last run failed: reschedule transient or long-ago
    // failures, otherwise leave the proposal alone.
    if last_run.result_code != "success" {
        let last_run_age = chrono::Utc::now() - last_run.finish_time;
        let transient = last_run.failure_transient.unwrap_or(false);
        let reschedule_reason: Option<&'static str> = if transient {
            log::info!(
                "{}: Last run failed with transient error ({}). Rescheduling.",
                mp_url,
                last_run.result_code
            );
            Some("publisher (transient error)")
        } else if last_run_age.num_days() > EXISTING_RUN_RETRY_INTERVAL_DAYS {
            log::info!(
                "{}: Last run failed ({}) {} days ago. Rescheduling.",
                mp_url,
                last_run.result_code,
                last_run_age.num_days()
            );
            Some("publisher (retrying old failed run)")
        } else {
            log::info!(
                "{}: Last run failed ({}). Not touching merge proposal.",
                mp_url,
                last_run.result_code
            );
            None
        };
        if let Some(requester) = reschedule_reason {
            if let Err(e) = janitor::schedule::do_schedule(
                conn,
                &last_run.campaign,
                &last_run.codebase,
                "update-existing-mp",
                Some(&last_run.change_set),
                None,
                false,
                Some(requester),
                None,
                None,
            )
            .await
            {
                log::warn!(
                    "Failed to reschedule {}/{} after failed run: {}",
                    last_run.codebase,
                    last_run.campaign,
                    e
                );
            }
        }
        return Ok(false);
    }

    // Insufficient value: the run still succeeds but the value
    // dropped below the campaign threshold (e.g. only trivial fixes
    // are left). Abandon the proposal politely.
    if !run_sufficient_for_proposal(campaign_config, mp_run.value) {
        log::info!(
            "{}: Run value {:?} fell below threshold; abandoning.",
            mp_url,
            mp_run.value
        );
        if let (Some(rev), Some(target)) = (revision.as_ref(), target_branch_url.as_ref()) {
            return Ok(try_close_mp(
                &mut proposal_info_manager,
                mp,
                &mp_url,
                janitor_types::publish::MergeProposalStatus::Abandoned,
                rev,
                &mp_run.codebase,
                target,
                &mp_run.campaign,
                can_be_merged,
                rate_limit_bucket.as_deref(),
                "This merge proposal will be closed, since only trivial changes are left.",
            )
            .await);
        } else {
            log::warn!("{}: Cannot abandon without revision + target URL", mp_url);
            return Ok(false);
        }
    }

    // Resolve the result branch matching this proposal's role.
    let (last_run_remote_branch_name, last_run_base_revision, last_run_revision) =
        match last_run.get_result_branch(&mp_run.role) {
            Some(t) => t,
            None => {
                log::warn!(
                    "{}: merge proposal run {:?} had role {} but it is gone now ({})",
                    mp_url,
                    mp_run.id,
                    mp_run.role,
                    last_run.id
                );
                return Ok(false);
            }
        };

    // Role / remote-branch-name change. Match Python: enter whenever
    // the two names differ and last_run_remote_branch_name is present.
    // Inside, when mp_run.remote_branch_name is empty we refuse to act
    // (Python's `return False` branch) rather than falling through into
    // downstream comparisons with a missing value.
    if last_run_remote_branch_name.as_str() != mp_run.remote_branch_name
        && !last_run_remote_branch_name.is_empty()
    {
        log::warn!(
            "{}: Remote branch name has changed: {} -> {}",
            mp_url,
            mp_run.remote_branch_name,
            last_run_remote_branch_name
        );
        if mp_run.remote_branch_name.is_empty() {
            return Ok(false);
        }
        let new_name = last_run_remote_branch_name.clone();
        let rename_result = tokio::task::spawn_blocking({
            let mp = mp.clone();
            let new_name = new_name.clone();
            move || mp.set_target_branch_name(&new_name)
        })
        .await
        .map_err(|_| CheckMpError::Brz("set_target_branch_name task join error".to_string()))?;
        match rename_result {
            Ok(()) => {
                log::info!(
                    "{}: Updated proposal target branch name to {}",
                    mp_url,
                    new_name
                );
                // Point the working target URL at the new branch, so
                // any downstream forge comparisons see the repointed
                // value. Python does the equivalent
                // `target_branch_url = role_branch_url(mp_run["branch_url"], mp_remote_branch_name)`
                // right here.
                if let Some(base) = mp_run_branch_url.as_ref() {
                    target_branch_url =
                        Some(role_branch_url(base, Some(&mp_run.remote_branch_name)));
                }
            }
            Err(_) => {
                log::info!(
                    "{}: Forge does not support renaming target branch; closing proposal.",
                    mp_url
                );
                if let (Some(rev), Some(target)) = (revision.as_ref(), target_branch_url.as_ref()) {
                    let comment = format!(
                        "This merge proposal will be closed, since the branch for the role '{}' has changed from {} to {}.",
                        mp_run.role, mp_run.remote_branch_name, new_name
                    );
                    return Ok(try_close_mp(
                        &mut proposal_info_manager,
                        mp,
                        &mp_url,
                        janitor_types::publish::MergeProposalStatus::Abandoned,
                        rev,
                        &mp_run.codebase,
                        target,
                        &mp_run.campaign,
                        can_be_merged,
                        rate_limit_bucket.as_deref(),
                        &comment,
                    )
                    .await);
                }
                return Ok(false);
            }
        }
    }

    // Branch-URL drift between the run that produced the proposal and
    // the latest run for the same codebase/campaign. When the new run
    // points to a different branch, we can't republish the same
    // proposal against it, so skip.
    let mp_branch = mp_run_branch_url;
    let last_run_branch = last_run.branch_url.as_deref().map(|u| {
        u.parse::<url::Url>()
            .expect("run has an invalid branch URL")
    });
    if !branches_match(
        mp_branch.as_ref(),
        last_run_branch.as_ref(),
        possible_transports.as_deref_mut(),
        http_client,
    )
    .await?
    {
        log::warn!(
            "{}: Remote branch URL appears to have moved: {:?} -> {:?}",
            mp_url,
            mp_run.branch_url,
            last_run.branch_url,
        );
        return Ok(false);
    }

    // New run available: republish the proposal.
    if mp_run.id.as_ref() != Some(&last_run.id) {
        if last_run_revision.as_ref().map(|r| r.to_string()) == Some(mp_run.revision.to_string()) {
            log::warn!(
                "{} ({}): old run ({:?}/{}) has same revision as new run ({}/{}): {:?}",
                mp_url,
                mp_run.codebase,
                mp_run.id,
                mp_run.role,
                last_run.id,
                mp_run.role,
                mp_run.revision
            );
            return Ok(false);
        }

        let publish_id = new_publish_id();
        log::info!(
            "{} ({}) needs to be updated ({:?} -> {}).",
            mp_url,
            mp_run.codebase,
            mp_run.id,
            last_run.id
        );

        // Resolve target_branch_url - we need a real URL here to call
        // publish_one. If the proposal didn't carry one we already
        // bailed out earlier in section (7i)'s branches_match check,
        // but be defensive.
        let target_branch_url_for_publish = match target_branch_url.as_ref() {
            Some(u) => u.clone(),
            None => {
                log::warn!(
                    "{}: no target branch URL available for republish; skipping",
                    mp_url
                );
                return Ok(false);
            }
        };

        // The revision passed to publish_one is the revision of the
        // result branch for this role on the new run. We already
        // computed last_run_revision above but it may be None for
        // legacy rows; without it we can't proceed.
        let last_run_revision_value = match last_run_revision.as_ref() {
            Some(r) => r.clone(),
            None => {
                log::warn!(
                    "{}: new run {} has no revision for role {}; skipping",
                    mp_url,
                    last_run.id,
                    mp_run.role
                );
                return Ok(false);
            }
        };

        // derived_branch_name: prefer the source branch name we
        // extracted from the MP earlier; fall back to computing it
        // from the new run + campaign config.
        let derived_name = match source_branch_name.as_deref() {
            Some(name) => name.to_string(),
            None => derived_branch_name(conn, campaign_config, &last_run, &mp_run.role).await?,
        };

        // unchanged_run_id: most recent successful run on the same
        // codebase + main_branch_revision.
        let unchanged_run_id: Option<RunId> =
            if let Some(main_rev) = last_run.main_branch_revision.as_ref() {
                sqlx::query_scalar::<_, RunId>(
                    "SELECT id FROM run \
                     WHERE codebase = $1 AND revision = $2 AND result_code = 'success' \
                     ORDER BY finish_time DESC LIMIT 1",
                )
                .bind(&last_run.codebase)
                .bind(main_rev.to_string())
                .fetch_optional(conn)
                .await?
            } else {
                None
            };

        // Resolve the right VcsManager for the new run's vcs_type.
        let vcs_manager_for_publish = match last_run.vcs_type.and_then(|v| vcs_managers.get(&v)) {
            Some(m) => m.as_ref(),
            None => {
                log::warn!(
                    "{}: no VcsManager registered for vcs_type {:?}",
                    mp_url,
                    last_run.vcs_type
                );
                return Ok(false);
            }
        };

        let tags_for_publish: Option<Vec<(String, RevisionId)>> =
            last_run.result_tags.as_ref().map(|tags| {
                tags.iter()
                    .map(|tag| (tag.actual_name.clone(), tag.revision.clone()))
                    .collect()
            });

        let codemod_result = last_run.result.clone().unwrap_or(serde_json::Value::Null);
        let extra_context = template_extra_context(&last_run);

        // Don't pass the bucket_rate_limiter through publish_one
        // here: the std::sync::Mutex guard around it is !Send and
        // can't be held across the publish_one .await without making
        // the entire check_existing_mp future !Send. publish_one
        // only ever increments the rate limiter when it creates a
        // brand-new proposal (is_new=true), which in the
        // check_existing_mp republish path is the rare "default
        // branch changed" edge case rather than the common path.
        // Skipping the increment here means that one edge case
        // doesn't count toward the rate-limit budget; the regular
        // open-new-proposal path elsewhere still does.
        let publish_outcome = publish_worker
            .publish_one(
                &last_run.campaign,
                &last_run.codebase,
                &last_run.command,
                &target_branch_url_for_publish,
                Mode::Propose,
                &mp_run.role,
                &last_run_revision_value,
                &last_run.id,
                unchanged_run_id.as_ref(),
                &derived_name,
                rate_limit_bucket.as_deref(),
                vcs_manager_for_publish,
                None,  // bucket_rate_limiter: see comment above
                false, // require_binary_diff
                true,  // allow_create_proposal
                None,  // reviewers
                tags_for_publish,
                campaign_config.merge_proposal.commit_message.as_deref(),
                campaign_config.merge_proposal.title.as_deref(),
                &campaign_config.merge_proposal.label,
                &codemod_result,
                Some(&mp_url),
                Some(&extra_context),
                None, // derived_owner
                None, // auto_merge
            )
            .await;

        // Route the publish_one outcome through store_publish - and,
        // for the empty-merge-proposal failure code, close the
        // proposal as applied like Python does.
        match publish_outcome {
            Ok(publish_result) => {
                let description = "Successfully updated".to_string();
                if let Err(e) = crate::state::store_publish(
                    conn,
                    &last_run.change_set,
                    &last_run.codebase,
                    Some(publish_result.branch_name()),
                    Some(publish_result.target_branch_url()),
                    publish_result.target_branch_web_url().map(|u| u.as_str()),
                    last_run_base_revision.as_ref(),
                    last_run_revision.as_ref(),
                    &mp_run.role,
                    Mode::Propose,
                    "success",
                    Some(&description),
                    publish_result.proposal_url(),
                    rate_limit_bucket.as_deref(),
                    Some(&publish_id),
                    Some("publisher (regular refresh)"),
                    Some(&last_run.id),
                )
                .await
                {
                    log::warn!("store_publish failed for {}: {}", mp_url, e);
                }
                if publish_result.is_new() == Some(true) {
                    log::warn!(
                        "Intended to update proposal {}, but created {:?}",
                        mp_url,
                        publish_result.proposal_url()
                    );
                }
                return Ok(true);
            }
            Err(PublishError::BranchBusy(busy_url)) => {
                log::info!("{}: Branch {} was busy while publishing", mp_url, busy_url);
                return Ok(false);
            }
            Err(publish_err) => {
                let (mut code, mut description) = crate::handle_publish_failure(
                    &publish_err,
                    conn,
                    &last_run,
                    "update-existing-mp",
                )
                .await?;
                if code == "empty-merge-proposal" {
                    log::info!("{}: Empty merge proposal; closing as applied.", mp_url);
                    if let Some(rev) = revision.as_ref() {
                        match close_mp(
                            &mut proposal_info_manager,
                            mp,
                            janitor_types::publish::MergeProposalStatus::Applied,
                            rev,
                            codebase.as_ref(),
                            target_branch_url_for_publish.as_str(),
                            Some(&mp_run.campaign),
                            can_be_merged,
                            rate_limit_bucket.as_deref(),
                            Some(
                                "This merge proposal will be closed, since all remaining changes have been applied independently.",
                            ),
                        )
                        .await
                        {
                            Ok(()) => {
                                code = "success".to_string();
                                description =
                                    "Closing merge request for which changes were applied independently"
                                        .to_string();
                            }
                            Err(BrzError::PermissionDenied(_, msg)) => {
                                let msg = msg.unwrap_or_default();
                                code = "empty-failed-to-close".to_string();
                                description = format!(
                                    "Permission denied closing merge request: {}",
                                    msg
                                );
                            }
                            Err(e) => {
                                log::warn!(
                                    "Failed to close empty merge proposal {}: {}",
                                    mp_url,
                                    e
                                );
                            }
                        }
                    }
                }
                if code != "success" {
                    log::info!(
                        "{}: Updating merge proposal failed: {} ({})",
                        mp_url,
                        code,
                        description
                    );
                }
                if let Err(e) = crate::state::store_publish(
                    conn,
                    &last_run.change_set,
                    &last_run.codebase,
                    campaign_config.branch_name.as_deref(),
                    Some(&target_branch_url_for_publish),
                    None,
                    last_run_base_revision.as_ref(),
                    last_run_revision.as_ref(),
                    &mp_run.role,
                    Mode::Propose,
                    &code,
                    Some(&description),
                    Some(&mp_url),
                    rate_limit_bucket.as_deref(),
                    Some(&publish_id),
                    Some("publisher (regular refresh)"),
                    Some(&last_run.id),
                )
                .await
                {
                    log::warn!("store_publish failed for {}: {}", mp_url, e);
                }
                return Ok(code == "success");
            }
        }
    }

    // Same run as before. If the proposal can't currently be
    // merged we treat it as a conflict and reschedule.
    if can_be_merged == Some(false) {
        log::info!("{} can not be merged (conflict?). Rescheduling.", mp_url);
        if let Err(e) = janitor::schedule::do_schedule(
            conn,
            &mp_run.campaign,
            &mp_run.codebase,
            "update-existing-mp",
            mp_run.change_set.as_ref(),
            None,
            true,
            Some("publisher (merge conflict)"),
            None,
            None,
        )
        .await
        {
            log::warn!(
                "Failed to reschedule {}/{} after merge conflict: {}",
                mp_run.codebase,
                mp_run.campaign,
                e
            );
        }
    }

    Ok(false)
}

/// Like [`close_mp`], but log failures and report whether the proposal
/// was closed.
#[allow(clippy::too_many_arguments)]
async fn try_close_mp(
    proposal_info_manager: &mut proposal_info::ProposalInfoManager,
    mp: &breezyshim::forge::MergeProposal,
    mp_url: &url::Url,
    status: janitor_types::publish::MergeProposalStatus,
    revision: &RevisionId,
    codebase: &CodebaseName,
    target_branch_url: &url::Url,
    campaign: &janitor_types::Campaign,
    can_be_merged: Option<bool>,
    rate_limit_bucket: Option<&str>,
    comment: &str,
) -> bool {
    match close_mp(
        proposal_info_manager,
        mp,
        status,
        revision,
        Some(codebase),
        target_branch_url.as_str(),
        Some(campaign),
        can_be_merged,
        rate_limit_bucket,
        Some(comment),
    )
    .await
    {
        Ok(()) => true,
        Err(BrzError::PermissionDenied(_, _)) => false,
        Err(e) => {
            log::warn!(
                "Failed to close merge proposal {} as {}: {}",
                mp_url,
                status,
                e
            );
            false
        }
    }
}

/// Helper: bump `merge_proposal.last_scanned` for a proposal that
/// didn't need a full update_proposal_info refresh.
async fn bump_last_scanned(conn: &sqlx::PgPool, mp_url: &url::Url) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE merge_proposal SET last_scanned = NOW() WHERE url = $1")
        .bind(mp_url.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

/// Freshness window for the `check_existing_mp` skip gate. MPs
/// whose persisted `last_scanned` is within this window and whose
/// persisted status still matches the forge-reported one bypass
/// the per-MP forge fetches. 24h is conservative - long enough
/// to amortise the scan cost across multiple cycles, short enough
/// that a maintainer's merge action lands in our DB the next day.
const CHECK_EXISTING_MP_FRESH_THRESHOLD: chrono::Duration = chrono::Duration::hours(24);

/// Pure helper: should `check_existing_mp` skip the expensive
/// per-MP forge fetches because the persisted state is recent and
/// the forge-reported status still matches?
///
/// `forge_status` is the coarse `Open / Merged / Closed` flavour
/// the forge yields. `persisted_status` is whichever
/// publisher-level value (`open|merged|closed|abandoned|applied|
/// rejected`) the publisher last persisted - `closed` and the
/// closed-family values (`abandoned|applied|rejected`) all map to
/// the forge's `Closed`.
///
/// Returning `true` means "trust the persisted record; just bump
/// last_scanned and move on". `false` means we need the full scan
/// (no record, missing timestamp, stale, mismatched status, or
/// unknown persisted value).
pub(crate) fn check_existing_mp_should_skip_per_mp_fetch(
    forge_status: breezyshim::forge::MergeProposalStatus,
    persisted_status: &str,
    last_scanned: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    threshold: chrono::Duration,
) -> bool {
    let persisted_kind = match persisted_status {
        "open" => breezyshim::forge::MergeProposalStatus::Open,
        "merged" => breezyshim::forge::MergeProposalStatus::Merged,
        // Forge `Closed` is the publisher's `closed` plus the
        // carry-forward variants (the publisher can never tell
        // them apart from the forge alone, so we treat them as
        // the same family for skip purposes).
        "closed" | "abandoned" | "applied" | "rejected" => {
            breezyshim::forge::MergeProposalStatus::Closed
        }
        _ => return false,
    };
    // The persisted status has to agree with what the forge is
    // reporting on this pass; a mismatch is a transition we still need
    // the per-MP fetch to record.
    if persisted_kind != forge_status {
        return false;
    }
    // Terminal statuses (merged/closed and the carry-forward variants)
    // never change again, and `iter_forge_mps` already re-confirms the
    // current status on every pass - so once we hold a persisted record
    // there is nothing left to fetch per-MP. Skip regardless of age
    // (and regardless of a missing `last_scanned`). This is what keeps
    // a full scan tractable: the ~17k merged/closed proposals we own
    // would otherwise each re-run ~5 network round-trips whenever their
    // (historically imported) last_scanned aged past the freshness
    // window, so a single pass never finished and the bucket counts
    // that gate publishing were never refreshed.
    if forge_status != breezyshim::forge::MergeProposalStatus::Open {
        return true;
    }
    // Open proposals are volatile (new revisions, can_be_merged, an
    // impending merge/close): re-fetch once the record ages past the
    // freshness window.
    match last_scanned {
        Some(last_scanned) => now.signed_duration_since(last_scanned) <= threshold,
        None => false,
    }
}

/// Count a proposal when there is no further action to take.
fn finish_check_existing_mp_no_action(
    effective_status: janitor_types::publish::MergeProposalStatus,
    rate_limit_bucket: Option<&str>,
    mps_per_bucket: Option<
        &mut HashMap<janitor_types::publish::MergeProposalStatus, HashMap<String, usize>>,
    >,
) -> Result<bool, CheckMpError> {
    if let (Some(mps_per_bucket), Some(bucket)) = (mps_per_bucket, rate_limit_bucket) {
        *mps_per_bucket
            .entry(effective_status)
            .or_default()
            .entry(bucket.to_string())
            .or_insert(0) += 1;
    }
    Ok(false)
}

/// The merge-proposal statuses a scan walks when none are given.
const DEFAULT_SCAN_STATUSES: &[breezyshim::forge::MergeProposalStatus] = &[
    breezyshim::forge::MergeProposalStatus::Open,
    breezyshim::forge::MergeProposalStatus::Closed,
    breezyshim::forge::MergeProposalStatus::Merged,
];

/// Iterate over the merge proposals we own on one forge.
///
/// # Arguments
/// * `forge` - The forge to list proposals on
/// * `statuses` - Optional list of statuses to filter by
///
/// # Returns
/// An iterator over results containing the forge, merge proposal, and status
pub fn iter_forge_mps(
    forge: Forge,
    statuses: Option<&[breezyshim::forge::MergeProposalStatus]>,
) -> impl Iterator<
    Item = Result<
        (
            Forge,
            breezyshim::forge::MergeProposal,
            breezyshim::forge::MergeProposalStatus,
        ),
        BrzError,
    >,
> + '_ {
    let mut yielded_proposal = false;
    let listing_forge = forge.clone();
    statuses
        .unwrap_or(DEFAULT_SCAN_STATUSES)
        .iter()
        .flat_map(move |&status| -> Box<dyn Iterator<Item = _>> {
            match listing_forge.iter_my_proposals_lazy(Some(status), None) {
                Ok(proposals) => {
                    let forge = listing_forge.clone();
                    Box::new(
                        proposals.map(move |item| {
                            item.map(|proposal| (forge.clone(), proposal, status))
                        }),
                    )
                }
                Err(e) => Box::new(std::iter::once(Err(e))),
            }
        })
        .map_while(move |item| match item {
            Ok(proposal) => {
                yielded_proposal = true;
                Some(Ok(proposal))
            }
            // Skip an inaccessible forge only before it has contributed
            // any proposals, including under a previous status.
            Err(BrzError::ForgeLoginRequired) if !yielded_proposal => {
                log::info!(
                    "Skipping forge {}, no credentials known",
                    forge.forge_name()
                );
                None
            }
            Err(BrzError::UnsupportedForge(msg)) if !yielded_proposal => {
                log::warn!("Unsupported forge {}: {}", forge.forge_name(), msg);
                None
            }
            Err(e) => Some(Err(e)),
        })
        .fuse()
}

/// What one forge's scan thread found during a `check_existing` pass.
#[derive(Default)]
struct ForgeScan {
    mps_per_bucket: HashMap<MergeProposalStatus, HashMap<String, usize>>,
    status_count: HashMap<MergeProposalStatus, i32>,
    // Count MPs whose `revision` doesn't join to any `run` row and log
    // one summary warning at the end of the scan instead of ~1 warn per
    // MP. Production scans emitted >1300 such lines per 6h, drowning
    // every other publish signal in the logs (BUGS.md #6). Keeps the
    // first-offender url so a quick `grep -F` still hits a sample.
    no_run_for_mp: usize,
    no_run_first: Option<url::Url>,
    was_forge_ratelimited: bool,
    /// The scan stopped before walking every proposal on the forge.
    gave_up: bool,
}

/// Capacity shared by all proposal actions in a scan pass.
struct ModificationBudget {
    slots: tokio::sync::Semaphore,
    capacity: usize,
    used: AtomicUsize,
}

impl ModificationBudget {
    fn new(limit: i32) -> Self {
        // The serial scan switched to check-only after exceeding the limit.
        let capacity = (i64::from(limit) + 1).max(0) as usize;
        let slots = tokio::sync::Semaphore::new(capacity);
        if capacity == 0 {
            slots.close();
        }
        Self {
            slots,
            capacity,
            used: AtomicUsize::new(0),
        }
    }

    fn attempt(&self) -> ModificationAttempt<'_> {
        ModificationAttempt {
            budget: self,
            slot: None,
        }
    }
}

struct ModificationAttempt<'a> {
    budget: &'a ModificationBudget,
    slot: Option<tokio::sync::SemaphorePermit<'a>>,
}

impl ModificationAttempt<'_> {
    async fn reserve(&mut self) -> bool {
        self.slot = match self.budget.slots.acquire().await {
            Ok(slot) => Some(slot),
            Err(_) => None, // The pass has exhausted the budget.
        };
        self.slot.is_some()
    }

    fn record_update(self) {
        if let Some(slot) = self.slot {
            slot.forget();
            let used = self.budget.used.fetch_add(1, Ordering::Relaxed) + 1;
            if used == self.budget.capacity {
                self.budget.slots.close();
                log::warn!(
                    "Already modified {} merge proposals, waiting with the rest.",
                    used,
                );
            }
        }
    }
}

/// Failure limits shared by the forge scan threads.
#[derive(Default)]
struct ScanLimits {
    /// Merge proposals that could not be checked.
    failed: AtomicI32,
    /// Set once the pass has failed (a listing failed or too many
    /// proposals could not be checked): every forge thread stops at its
    /// next proposal.
    give_up: AtomicBool,
}

/// Walk the merge proposals we own on one forge, one at a time.
///
/// Runs on that forge's own thread: proposals on the same forge are
/// checked sequentially (they share the forge's connection), while
/// different forges are scanned at the same time.
#[allow(clippy::too_many_arguments)]
fn scan_forge(
    handle: &tokio::runtime::Handle,
    forge: Forge,
    conn: &sqlx::PgPool,
    redis: Option<RedisConnectionManager>,
    config: &janitor::config::Config,
    publish_worker: &crate::PublishWorker,
    bucket_rate_limiter: &Mutex<Box<dyn crate::rate_limiter::RateLimiter>>,
    forge_rate_limiter: &RwLock<HashMap<String, chrono::DateTime<Utc>>>,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    modification_budget: Option<&ModificationBudget>,
    failure_limit: Option<i32>,
    limits: &ScanLimits,
    http_client: &reqwest_middleware::ClientWithMiddleware,
) -> ForgeScan {
    let mut scan = ForgeScan::default();
    // Transports opened while checking this forge's proposals; private to
    // this scan rather than shared across forges, so no cached transport is
    // used concurrently even when `check_existing_mp` moves it across
    // `spawn_blocking` calls. Cross-forge safety for forge API calls relies
    // on each `Forge` owning its own HTTP connection and this loop checking
    // one proposal at a time.
    let mut possible_transports = Vec::new();
    let forge_name = forge.forge_name();
    // Forge names can be shared by independent enterprise deployments.
    let forge_key = forge.base_url().to_string();
    let mut proposals = iter_forge_mps(forge, None);
    loop {
        if limits.give_up.load(Ordering::SeqCst) {
            scan.gave_up = true;
            break;
        }
        let retry_after = match forge_rate_limiter.read() {
            Ok(guard) => guard.get(&forge_key).copied(),
            Err(e) => {
                log::error!("Forge rate limiter lock poisoned: {}", e);
                limits.give_up.store(true, Ordering::SeqCst);
                scan.gave_up = true;
                break;
            }
        };
        match classify_forge_rate_limit(retry_after, chrono::Utc::now()) {
            ForgeRateLimitDecision::Backoff => {
                ::metrics::counter!(
                    crate::metrics::FORGE_RATE_LIMITED_TOTAL,
                    "forge" => forge_name.clone()
                )
                .increment(1);
                scan.was_forge_ratelimited = true;
                break;
            }
            ForgeRateLimitDecision::Expired => {
                match forge_rate_limiter.write() {
                    Ok(mut guard) => {
                        if guard.get(&forge_key).copied() == retry_after {
                            guard.remove(&forge_key);
                        }
                    }
                    Err(e) => {
                        log::error!("Forge rate limiter lock poisoned: {}", e);
                        limits.give_up.store(true, Ordering::SeqCst);
                        scan.gave_up = true;
                        break;
                    }
                }
                continue;
            }
            ForgeRateLimitDecision::NotLimited => {}
        }
        let Some(item) = proposals.next() else {
            break;
        };
        if limits.give_up.load(Ordering::SeqCst) {
            scan.gave_up = true;
            break;
        }
        let (forge, mp, status) = match item {
            Ok(t) => t,
            Err(e) => {
                // The forge's listing failed, outright or part-way, so
                // this pass has an incomplete view of it: fail the pass.
                log::error!(
                    "Listing merge proposals on forge {} failed, abandoning this scan: {}",
                    forge_name,
                    e
                );
                limits.give_up.store(true, Ordering::SeqCst);
                scan.gave_up = true;
                break;
            }
        };
        *scan.status_count.entry(status.into()).or_insert(0) += 1;
        let mut modification = modification_budget.map(ModificationBudget::attempt);
        let result = handle.block_on(check_existing_mp(
            conn,
            redis.clone(),
            config,
            publish_worker,
            &mp,
            status,
            vcs_managers,
            bucket_rate_limiter,
            modification.as_mut(),
            Some(&mut scan.mps_per_bucket),
            Some(&mut possible_transports),
            http_client,
        ));
        if let (Ok(true), Some(attempt)) = (&result, modification) {
            attempt.record_update();
        }
        match result {
            Ok(_) => {}
            Err(CheckMpError::NoRunForMergeProposal(url)) => {
                scan.no_run_for_mp += 1;
                if scan.no_run_first.is_none() {
                    scan.no_run_first = Some(url.clone());
                }
                log::debug!("Unable to find metadata for {}, skipping.", url);
            }
            Err(CheckMpError::ForgeLoginRequired) => {
                log::warn!("Login required, skipping.");
            }
            Err(CheckMpError::BranchRateLimited { retry_after }) => {
                let mp_url_str = mp
                    .url()
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| "<unknown URL>".to_string());
                log::warn!(
                    "Rate-limited accessing {}. Skipping {:?} for this cycle.",
                    mp_url_str,
                    forge
                );
                let retry_after = if let Some(retry_after) = retry_after {
                    retry_after
                } else {
                    chrono::Duration::minutes(30)
                };
                match forge_rate_limiter.write() {
                    Ok(mut limiter) => {
                        let now = chrono::Utc::now();
                        let until = now
                            .checked_add_signed(retry_after)
                            .unwrap_or(now + chrono::Duration::minutes(30));
                        limiter.insert(forge_key.clone(), until);
                    }
                    Err(e) => {
                        log::error!("Failed to acquire write lock on rate limiter: {}", e);
                    }
                }
                ::metrics::counter!(
                    crate::metrics::FORGE_RATE_LIMITED_TOTAL,
                    "forge" => forge.forge_name()
                )
                .increment(1);
                scan.was_forge_ratelimited = true;
                break;
            }
            Err(CheckMpError::UnexpectedHttpStatus) => {
                let mp_url = mp
                    .url()
                    .map(|u| u.to_string())
                    .unwrap_or_else(|_| "unknown".to_string());
                log::warn!("Got unexpected HTTP status for {}", mp_url);
                // Enhanced error logging with available context information
                log::debug!(
                    "Unexpected HTTP status context: MP URL: {}, Forge: {}",
                    mp_url,
                    forge.forge_name()
                );
                ::metrics::counter!(crate::metrics::UNEXPECTED_HTTP_RESPONSES_TOTAL).increment(1);
                limits.failed.fetch_add(1, Ordering::SeqCst);
            }
            Err(CheckMpError::Database(e)) => {
                log::error!("Database error checking merge proposal: {}", e);
                limits.failed.fetch_add(1, Ordering::SeqCst);
            }
            Err(CheckMpError::Brz(msg)) => {
                log::warn!("Forge call failed checking merge proposal: {}", msg);
                limits.failed.fetch_add(1, Ordering::SeqCst);
            }
            Err(CheckMpError::InvalidIdentifier(e)) => {
                log::error!("Invalid identifier checking merge proposal: {}", e);
                limits.failed.fetch_add(1, Ordering::SeqCst);
            }
        }

        if let Some(limit) = failure_limit {
            let failed = limits.failed.load(Ordering::SeqCst);
            if failed > limit {
                log::warn!(
                    "Failed to check {} merge proposals, over threshold of {}. Giving up for now.",
                    failed,
                    limit,
                );
                // Bailed mid-pass: bucket counts are incomplete, so this
                // is not a full scan and must not open the publish gate.
                limits.give_up.store(true, Ordering::SeqCst);
                scan.gave_up = true;
                break;
            }
        }
    }
    scan
}

#[allow(clippy::too_many_arguments)]
async fn check_existing(
    conn: sqlx::PgPool,
    redis: Option<RedisConnectionManager>,
    config: &janitor::config::Config,
    publish_worker: &crate::PublishWorker,
    bucket_rate_limiter: &Mutex<Box<dyn crate::rate_limiter::RateLimiter>>,
    forge_rate_limiter: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    modify_limit: Option<i32>,
    unexpected_limit: Option<i32>,
    http_client: &reqwest_middleware::ClientWithMiddleware,
) -> bool {
    let forges: Vec<Forge> = breezyshim::forge::iter_forge_instances().collect();
    check_existing_forges(
        forges,
        conn,
        redis,
        config,
        publish_worker,
        bucket_rate_limiter,
        forge_rate_limiter,
        vcs_managers,
        modify_limit,
        unexpected_limit,
        http_client,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn check_existing_forges(
    forges: Vec<Forge>,
    conn: sqlx::PgPool,
    redis: Option<RedisConnectionManager>,
    config: &janitor::config::Config,
    publish_worker: &crate::PublishWorker,
    bucket_rate_limiter: &Mutex<Box<dyn crate::rate_limiter::RateLimiter>>,
    forge_rate_limiter: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    modify_limit: Option<i32>,
    unexpected_limit: Option<i32>,
    http_client: &reqwest_middleware::ClientWithMiddleware,
) -> bool {
    let handle = tokio::runtime::Handle::current();
    let limits = ScanLimits::default();
    let modification_budget = modify_limit.map(ModificationBudget::new);

    // One thread per forge. Scanning blocks on forge calls, so take this
    // task off the async runtime while the threads run.
    let scans: Vec<ForgeScan> = tokio::task::block_in_place(|| {
        std::thread::scope(|scope| {
            let mut threads = Vec::with_capacity(forges.len());
            for forge in forges {
                if limits.give_up.load(Ordering::SeqCst) {
                    break;
                }
                let base_url = forge.base_url();
                let name = format!("{} ({})", forge.forge_name(), base_url);
                // Truncate the hostname to Linux's 15-byte thread name limit.
                let host = base_url.host_str().unwrap_or("forge-scan");
                let thread_name = &host[..host.floor_char_boundary(15)];
                let (handle, conn, redis, limits) = (&handle, &conn, redis.clone(), &limits);
                let modification_budget = modification_budget.as_ref();
                let forge_rate_limiter = &*forge_rate_limiter;
                let spawned = std::thread::Builder::new()
                    .name(thread_name.to_owned())
                    .spawn_scoped(scope, move || {
                        // Signal peers immediately, even if the coordinator is
                        // still waiting to join an earlier worker.
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            scan_forge(
                                handle,
                                forge,
                                conn,
                                redis,
                                config,
                                publish_worker,
                                bucket_rate_limiter,
                                forge_rate_limiter,
                                vcs_managers,
                                modification_budget,
                                unexpected_limit,
                                limits,
                                http_client,
                            )
                        }));
                        result.unwrap_or_else(|panic| {
                            limits.give_up.store(true, Ordering::SeqCst);
                            std::panic::resume_unwind(panic);
                        })
                    });
                match spawned {
                    Ok(thread) => threads.push((name, thread)),
                    Err(e) => {
                        log::error!(
                            "Failed to spawn scan thread for forge {}, abandoning this scan: {}",
                            name,
                            e
                        );
                        limits.give_up.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
            threads
                .into_iter()
                .map(|(name, thread)| {
                    thread.join().unwrap_or_else(|panic| {
                        log::error!("Scan thread for forge {} panicked", name);
                        limits.give_up.store(true, Ordering::SeqCst);
                        std::panic::resume_unwind(panic);
                    })
                })
                .collect()
        })
    });

    let mut mps_per_bucket = maplit::hashmap! {
        MergeProposalStatus::Open => maplit::hashmap! {},
        MergeProposalStatus::Closed => maplit::hashmap! {},
        MergeProposalStatus::Merged => maplit::hashmap! {},
        MergeProposalStatus::Applied => maplit::hashmap! {},
        MergeProposalStatus::Abandoned => maplit::hashmap! {},
        MergeProposalStatus::Rejected => maplit::hashmap! {},
    };
    let mut status_count: HashMap<MergeProposalStatus, i32> = HashMap::new();
    let mut no_run_for_mp = 0;
    let mut no_run_first: Option<url::Url> = None;
    let mut was_forge_ratelimited = false;
    let mut gave_up = limits.give_up.load(Ordering::SeqCst);
    for scan in scans {
        for (status, buckets) in scan.mps_per_bucket {
            let merged = mps_per_bucket.entry(status).or_default();
            for (bucket, count) in buckets {
                *merged.entry(bucket).or_insert(0) += count;
            }
        }
        for (status, count) in scan.status_count {
            *status_count.entry(status).or_insert(0) += count;
        }
        no_run_for_mp += scan.no_run_for_mp;
        if no_run_first.is_none() {
            no_run_first = scan.no_run_first;
        }
        was_forge_ratelimited |= scan.was_forge_ratelimited;
        gave_up |= scan.gave_up;
    }
    if gave_up {
        return false;
    }

    let scanned_total: i32 = status_count.values().sum();
    log::info!(
        "Successfully scanned {} existing merge proposals ({} could not be checked)",
        scanned_total,
        limits.failed.load(Ordering::SeqCst),
    );
    if no_run_for_mp > 0 {
        log::warn!(
            "{} merge proposal(s) have no matching run row in this scan (e.g. {}); \
             candidates for reaping or schema cascade (BUGS.md #6).",
            no_run_for_mp,
            no_run_first
                .as_ref()
                .map(|u| u.as_str())
                .unwrap_or("<none>"),
        );
    }
    // Unix seconds since epoch. Safe to set before or after the
    // rate-limit branch: dashboards plotting "time since last
    // successful scan" only care about the timestamp.
    ::metrics::gauge!(crate::metrics::LAST_SCAN_EXISTING_SUCCESS_TIMESTAMP_SECONDS)
        .set(chrono::Utc::now().timestamp() as f64);

    if !was_forge_ratelimited {
        // Push the fresh bucket counts into the rate limiter so future
        // publish attempts see an up-to-date view of open proposals
        // per bucket. Python does this at publish.py:3328 after the
        // check_existing walk; without it, FixedRateLimiter /
        // SlowStartRateLimiter stay in their conservative initial
        // state and gate off publishes that would otherwise be
        // allowed.
        match bucket_rate_limiter.lock() {
            Ok(mut limiter) => limiter.set_mps_per_bucket(&mps_per_bucket),
            Err(e) => log::error!("check_existing: bucket_rate_limiter mutex poisoned: {}", e),
        }

        // Republish Prometheus gauges. Matches Python
        // publish.py:3325-3334: merge_proposal_count{status} for
        // every status bucket, bucket_proposal_count{bucket} for
        // the open buckets, and open_proposal_count as the sum.
        for (status, bucket_counts) in &mps_per_bucket {
            let total_for_status: usize = bucket_counts.values().sum();
            ::metrics::gauge!(crate::metrics::MERGE_PROPOSALS, "status" => status.to_string())
                .set(total_for_status as f64);
        }
        let mut total_open = 0usize;
        if let Some(open_buckets) =
            mps_per_bucket.get(&janitor_types::publish::MergeProposalStatus::Open)
        {
            for (bucket, count) in open_buckets {
                total_open += count;
                ::metrics::gauge!(
                    crate::metrics::BUCKET_PROPOSALS,
                    "bucket" => bucket.to_string()
                )
                .set(*count as f64);
            }
        }
        ::metrics::gauge!(crate::metrics::OPEN_PROPOSALS).set(total_open as f64);
        log::debug!("Total open merge proposals across buckets: {}", total_open);
    } else {
        log::info!(
            "Rate-Limited for forges {:?}. Not updating stats",
            forge_rate_limiter
        );
    }

    // A pass counts as complete only when we walked the whole
    // enumeration without a forge rate-limit cutting it short; only then
    // is `mps_per_bucket` a full picture the rate limiter (and the
    // publish gate) can trust.
    !was_forge_ratelimited
}

/// Whether any of the run's branches wants a push.
#[must_use]
pub(crate) fn wants_push_mode(branches: &[crate::state::UnpublishedBranch]) -> bool {
    branches.iter().any(|b| {
        matches!(
            b.publish_mode.as_deref(),
            Some("push") | Some("attempt-push")
        )
    })
}

/// Skip this run because the global push budget is exhausted: at least
/// one branch wants push and the limit is zero.
#[must_use]
pub(crate) fn should_skip_for_push_limit(wants_push: bool, push_limit: Option<usize>) -> bool {
    matches!(push_limit, Some(0)) && wants_push
}

/// Is the change_set in a state that allows publication? Only
/// `publishing` and `ready` do.
#[must_use]
pub(crate) fn change_set_state_allows_publish(state: &str) -> bool {
    matches!(state, "publishing" | "ready")
}

/// Compute `remaining` for the rate-limit endpoint:
/// `Some(max.saturating_sub(current))` when both are known, `None`
/// otherwise. Saturating matters: a slow race can let `current` exceed
/// `max` momentarily, and we don't want to underflow `usize`.
pub(crate) fn rate_limit_remaining(
    current_open: Option<usize>,
    max_open: Option<usize>,
) -> Option<usize> {
    match (current_open, max_open) {
        (Some(c), Some(m)) => Some(m.saturating_sub(c)),
        _ => None,
    }
}

/// Does the previous merge-proposal status block a republish? Any prior
/// MP marked `rejected` or `closed` blocks. Empty input returns false.
#[must_use]
pub(crate) fn previous_mp_blocks_publish(statuses: &[(String, MergeProposalStatus)]) -> bool {
    statuses.iter().any(|(_url, status)| {
        matches!(
            status,
            MergeProposalStatus::Rejected | MergeProposalStatus::Closed
        )
    })
}

/// What a per-forge backoff entry means at the moment of the check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ForgeRateLimitDecision {
    /// No backoff recorded.
    NotLimited,
    /// Backoff still active; caller should skip this forge.
    Backoff,
    /// Backoff expired; caller should drop the entry.
    Expired,
}

#[must_use]
pub(crate) fn classify_forge_rate_limit(
    retry_after: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
) -> ForgeRateLimitDecision {
    match retry_after {
        None => ForgeRateLimitDecision::NotLimited,
        Some(deadline) if now < deadline => ForgeRateLimitDecision::Backoff,
        Some(_) => ForgeRateLimitDecision::Expired,
    }
}

/// Pick the URL to publish a run to: its `target_branch_url`, else its `branch_url`.
pub(crate) fn resolve_target_branch_url<'a>(
    target_branch_url: Option<&'a str>,
    branch_url: &'a str,
) -> &'a str {
    target_branch_url.unwrap_or(branch_url)
}

/// Should the per-branch loop skip the `main` role because an earlier
/// auxiliary branch failed? True when `role == "main"` and any
/// previously-published branch in this run came back with no effective
/// mode.
#[must_use]
pub(crate) fn should_skip_main_after_aux_failure(
    role: &str,
    actual_modes: &HashMap<String, Option<Mode>>,
) -> bool {
    role == "main" && actual_modes.values().any(|v| v.is_none())
}

/// Why [`consider_publish_run`] stopped a run before considering its
/// branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    NoRevision,
    NoCampaignConfig,
    ExponentialBackoff,
    PushLimitReached,
    MissingBranchUrl,
    RejectedLastMp,
    InvalidBranchUrl,
    NoForgeAccess,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            SkipReason::NoRevision => "no_revision",
            SkipReason::NoCampaignConfig => "no_campaign_config",
            SkipReason::ExponentialBackoff => "exponential_backoff",
            SkipReason::PushLimitReached => "push_limit_reached",
            SkipReason::MissingBranchUrl => "missing_branch_url",
            SkipReason::RejectedLastMp => "rejected_last_mp",
            SkipReason::InvalidBranchUrl => "invalid_branch_url",
            SkipReason::NoForgeAccess => "no_forge_access",
        })
    }
}

/// Result codes of publish attempts that failed because we have no access to
/// the forge; such attempts are not retried.
pub const NO_FORGE_ACCESS_RESULT_CODES: &[&str] = &["hoster-unsupported", "hoster-no-login"];

/// What [`consider_publish_run`] did with a run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PublishRunOutcome {
    /// A pre-flight check stopped the run before any branch was
    /// considered.
    Skipped(SkipReason),
    /// The effective mode per branch role. `Some(mode)` means
    /// `publish_from_policy` published that branch (AttemptPush may
    /// collapse to Propose or Push). `None` means the publish was gated
    /// off (rate-limited, max frequency, already published, etc.), not
    /// that it failed.
    Published(HashMap<String, Option<Mode>>),
}

/// Decide whether to publish a single publish-ready run, then dispatch
/// one `publish_from_policy` call per role.
///
/// Returns [`PublishRunOutcome::Published`] with a `role -> Option<mode>`
/// map once the branches were considered, or [`PublishRunOutcome::Skipped`]
/// when a pre-flight check stopped the run before that.
#[allow(clippy::too_many_arguments)]
async fn consider_publish_run(
    conn: &sqlx::PgPool,
    config: &janitor::config::Config,
    publish_worker: &crate::PublishWorker,
    vcs_managers: &HashMap<VcsType, Box<dyn VcsManager>>,
    bucket_rate_limiter: &Mutex<Box<dyn crate::rate_limiter::RateLimiter>>,
    run: &janitor::state::Run,
    rate_limit_bucket: Option<&str>,
    unpublished_branches: &[crate::state::UnpublishedBranch],
    command: &str,
    push_limit: Option<usize>,
    require_binary_diff: bool,
) -> Result<PublishRunOutcome, PublishError> {
    log::info!(
        "Considering publish for run {} (campaign: {}, codebase: {})",
        run.id,
        run.campaign,
        run.codebase
    );

    if run.revision.is_none() {
        log::warn!(
            "Run {} is publish ready, but does not have revision set.",
            run.id
        );
        return Ok(PublishRunOutcome::Skipped(SkipReason::NoRevision));
    }

    let campaign_config = match config.campaign.iter().find(|c| c.name() == run.campaign) {
        Some(c) => c,
        None => {
            log::warn!("No campaign configuration found for {}", run.campaign);
            return Ok(PublishRunOutcome::Skipped(SkipReason::NoCampaignConfig));
        }
    };

    // Retrying does not help when the forge is one we can not publish to.
    if let Some(rev) = run.revision.as_ref() {
        if crate::state::has_publish_attempt_with_result(conn, rev, NO_FORGE_ACCESS_RESULT_CODES)
            .await?
        {
            log::debug!(
                "Not retrying {} / {} ({}): no access to its forge",
                run.codebase,
                run.campaign,
                run.id
            );
            return Ok(PublishRunOutcome::Skipped(SkipReason::NoForgeAccess));
        }
    }

    // Exponential backoff: skip the run if the previous attempt was
    // too recent. Matches py/janitor/publish.py::consider_publish_run.
    let attempts = match run.revision.as_ref() {
        Some(rev) => crate::state::get_publish_attempts(conn, rev, &["differ-unreachable"]).await?,
        None => crate::state::PublishAttempts::default(),
    };
    let next_try_time = next_publish_try_time(run.finish_time, &attempts);
    if chrono::Utc::now() < next_try_time {
        log::info!(
            "Not attempting to push {} / {} ({}) due to exponential backoff. Next try at {}.",
            run.codebase,
            run.campaign,
            run.id,
            next_try_time
        );
        ::metrics::counter!(crate::metrics::EXPONENTIAL_BACKOFF_TOTAL).increment(1);
        return Ok(PublishRunOutcome::Skipped(SkipReason::ExponentialBackoff));
    }

    // Push limit: if any branch wants push/attempt-push and the
    // caller has burned through its push budget, bail out.
    let wants_push = wants_push_mode(unpublished_branches);
    if should_skip_for_push_limit(wants_push, push_limit) {
        log::info!(
            "Not pushing {} / {}: push limit reached",
            run.codebase,
            run.campaign
        );
        ::metrics::counter!(crate::metrics::PUSH_LIMIT_TOTAL).increment(1);
        return Ok(PublishRunOutcome::Skipped(SkipReason::PushLimitReached));
    }

    // Missing branch_url: can't publish anywhere.
    let branch_url = match run.branch_url.as_deref() {
        // The runner stores '' for a codebase without a branch URL.
        None | Some("") => {
            log::warn!(
                "{}: considering publishing for branch without branch url ({:?})",
                run.id,
                run.branch_url
            );
            ::metrics::counter!(crate::metrics::MISSING_BRANCH_URL_TOTAL).increment(1);
            return Ok(PublishRunOutcome::Skipped(SkipReason::MissingBranchUrl));
        }
        Some(branch_url) => branch_url,
    };

    // Rejected/closed previous MP: the maintainer has explicitly
    // said no, so don't try again for this campaign/codebase.
    let previous_mp_status =
        crate::state::get_previous_mp_status(conn, &run.codebase, &run.campaign).await?;
    if previous_mp_blocks_publish(&previous_mp_status) {
        log::warn!(
            "{}: last merge proposal was rejected by maintainer: {:?}",
            run.id,
            previous_mp_status
        );
        ::metrics::counter!(crate::metrics::REJECTED_LAST_MP_TOTAL).increment(1);
        return Ok(PublishRunOutcome::Skipped(SkipReason::RejectedLastMp));
    }

    // Resolve the target branch URL that publish_from_policy will
    // feed into role_branch_url for each role. Python uses
    // `run.target_branch_url or run.branch_url`.
    let target_branch_url_str =
        resolve_target_branch_url(run.target_branch_url.as_deref(), branch_url);
    let target_branch_url: url::Url = match target_branch_url_str.parse() {
        Ok(u) => u,
        Err(e) => {
            log::warn!(
                "{}: invalid branch_url {:?}: {}",
                run.id,
                target_branch_url_str,
                e
            );
            return Ok(PublishRunOutcome::Skipped(SkipReason::InvalidBranchUrl));
        }
    };

    let mut actual_modes: HashMap<String, Option<Mode>> = HashMap::new();

    for branch in unpublished_branches {
        let role = &branch.role;
        let mode_str = match branch.publish_mode.as_deref() {
            Some(m) if !m.is_empty() => m,
            _ => {
                log::warn!("{}: No publish mode for branch with role {}", run.id, role);
                ::metrics::counter!(
                    crate::metrics::MISSING_PUBLISH_MODE_TOTAL,
                    "role" => role.clone()
                )
                .increment(1);
                continue;
            }
        };

        // Main-branch-after-aux-failed guard: if any earlier aux branch
        // recorded a None outcome (failed or no-op), skip main.
        if should_skip_main_after_aux_failure(role, &actual_modes) {
            log::warn!(
                "{}: Skipping branch with role main, as not all auxiliary branches were published.",
                run.id
            );
            ::metrics::counter!(
                crate::metrics::UNPUBLISHED_AUX_BRANCHES_TOTAL,
                "role" => role.clone()
            )
            .increment(1);
            continue;
        }

        let policy_mode = match <Mode as std::str::FromStr>::from_str(mode_str) {
            Ok(m) => m,
            Err(e) => {
                log::warn!(
                    "{}: unknown publish mode {:?} for role {}: {}",
                    run.id,
                    mode_str,
                    role,
                    e
                );
                continue;
            }
        };

        let outcome = publish_from_policy(
            conn,
            publish_worker.redis_manager.as_ref(),
            campaign_config,
            publish_worker,
            bucket_rate_limiter,
            vcs_managers,
            run,
            role,
            rate_limit_bucket,
            &target_branch_url,
            policy_mode,
            branch.max_frequency_days,
            command,
            require_binary_diff,
            false, // force: main queue loop is not an override
            Some("publisher (publish pending)"),
        )
        .await;

        match outcome {
            Ok(Some(effective_mode)) => {
                actual_modes.insert(role.clone(), Some(effective_mode));
            }
            Ok(None) => {
                actual_modes.insert(role.clone(), None);
            }
            Err(e) => {
                log::warn!(
                    "publish_from_policy failed for {}/{}/{}: {}",
                    run.codebase,
                    run.campaign,
                    role,
                    e
                );
                return Err(PublishError::ServiceUnavailable(format!(
                    "publish_from_policy failed for {}/{}/{}: {}",
                    run.codebase, run.campaign, role, e
                )));
            }
        }
    }

    Ok(PublishRunOutcome::Published(actual_modes))
}

/// Fetch the publish policy for a (codebase, campaign) pair: the
/// per-branch `role -> (mode, frequency_days)` map, the campaign's
/// current command, and the rate-limit bucket key.
///
/// `named_publish_policy.per_branch_policy` is a PostgreSQL composite
/// array (`branch_publish_policy[]`), not JSON: `UNNEST` at the SQL
/// level so each row comes back as `(role, mode, frequency_days)`.
pub async fn get_publish_policy(
    conn: &sqlx::PgPool,
    codebase: &CodebaseName,
    campaign: &janitor_types::Campaign,
) -> Result<
    Option<(
        HashMap<String, (String, Option<i32>)>,
        Option<String>,
        Option<String>,
    )>,
    sqlx::Error,
> {
    // First resolve command + rate_limit_bucket from the join, and
    // confirm a candidate row exists. Missing candidate -> None.
    let head: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        r#"
        SELECT candidate.command, named_publish_policy.rate_limit_bucket
        FROM candidate
        LEFT JOIN named_publish_policy
          ON named_publish_policy.name = candidate.publish_policy
        WHERE codebase = $1 AND campaign = $2
        "#,
    )
    .bind(codebase)
    .bind(campaign)
    .fetch_optional(conn)
    .await?;

    let (command, rate_limit_bucket) = match head {
        Some(t) => t,
        None => return Ok(None),
    };

    // Expand per_branch_policy into rows via UNNEST. publish_mode
    // is a custom enum; read it as text and rebuild the map.
    let rows: Vec<(String, String, Option<i32>)> = sqlx::query_as(
        r#"
        SELECT pp.role, pp.mode::text, pp.frequency_days
        FROM candidate
        JOIN named_publish_policy
          ON named_publish_policy.name = candidate.publish_policy
        CROSS JOIN UNNEST(named_publish_policy.per_branch_policy) AS pp
        WHERE candidate.codebase = $1 AND candidate.campaign = $2
        "#,
    )
    .bind(codebase)
    .bind(campaign)
    .fetch_all(conn)
    .await?;

    let mut policy_map: HashMap<String, (String, Option<i32>)> = HashMap::new();
    for (role, mode, frequency_days) in rows {
        policy_map.insert(role, (mode, frequency_days));
    }

    Ok(Some((policy_map, command, rate_limit_bucket)))
}

// Re-export the test module for testing
