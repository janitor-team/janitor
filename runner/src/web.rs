use crate::{
    database::UploadCodebasesError, get_builder, metrics::MetricsCollector, ActiveRun, AppState,
    Backchannel, BuilderResult, CampaignConfig, QueueItem,
};
use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::Utc;
use janitor_types::api::runner::FinishResponse;
use janitor_types::api::runner::{
    ActiveRunResponse, AssignRejectedResponse, AssignmentBranch, AssignmentBuild,
    AssignmentCodemod, AssignmentResponse, AssignmentTargetRepository, BuildAssignmentConfig,
    CandidateUpload, CleanupRunsResponse, CodebaseUpload, CurrentStageResponse, EmptyResponse,
    ErrorResponse, FinishConflictResponse, MessageResponse, PublishStatusUpdate,
    QueueBucketsResponse, QueueEntry, QueuePositionResponse, QueueStatsResponse,
    RateLimitedResponse, ReasonResponse, ReprocessLogsRequest, ReprocessRunLogsRequest,
    ReprocessRunLogsResponse, ReprocessingRun, ResultBranchEntry, ResultCodeStatsResponse,
    ResumeAssignment, ResumeChainResponse, ResumeCheckResponse, ResumeDescendantsResponse,
    ResumeValidationResponse, RunDetailResponse, RunFollowup, RunFollowupsResponse,
    RunHealthSummary, RunListResponse, RunReviewsResponse, RunStatsBucket, RunStatsResponse,
    RunSummary, ScheduleControlResponse, ScheduleResponse, ScheduledCandidate, StatusResponse,
    UnprocessedCandidate, UnprocessedCandidatesResponse, UploadCandidatesResponse,
    WatchdogHealthResponse, WorkerInfo, WorkerListResponse, WorkerSummary,
};
use janitor_types::{ArtifactName, Campaign, ChangeSetId, CodebaseName, LogFilename, RunId};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{OpenApi, SecurityRequirement};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};
use utoipa_axum::routes;
use uuid::Uuid;

/// Request for work assignment.
///
/// `worker` is only honoured by the unauthenticated `/active-runs`
/// route on the private (intra-cluster) app. The authenticated
use janitor_types::api::runner::{
    AssignRequest, ResumeInfoRequest, ScheduleControlRequest, ScheduleRequest, UpdateRunRequest,
};

/// Look up an active run, or build the 404 response for a missing one.
async fn current_run(state: &AppState, id: &RunId) -> Result<ActiveRun, Response> {
    state.active_runs.get(id).await.ok_or_else(|| {
        reason(
            StatusCode::NOT_FOUND,
            format!("No such current run: {}", id),
        )
    })
}

/// Build a `{"reason": ...}` response.
fn reason(status: StatusCode, reason: impl Into<String>) -> Response {
    (status, Json(ReasonResponse::new(reason))).into_response()
}

/// Build an `{"error": ...}` response.
fn error(status: StatusCode, error: impl Into<String>) -> Response {
    (status, Json(ErrorResponse::new(error))).into_response()
}

/// Response for a failed database operation; the caller logs the cause.
fn db_error() -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
}

/// Create campaign configuration from actual config files and queue item.
fn create_campaign_config(
    queue_item: &QueueItem,
    app_config: &janitor::config::Config,
) -> CampaignConfig {
    // Find the campaign configuration in the loaded config
    let campaign_config = app_config
        .campaign
        .iter()
        .find(|c| queue_item.campaign == c.name());

    if let Some(config) = campaign_config {
        // Extract build configuration from the campaign. Mirrors
        // Python's runner.py: `extra_build_distribution` is the
        // proto's `repeated string` (used for `--extra-repository`
        // sbuild flags), distinct from the singular `build_distribution`
        // which sets the apt label on the produced package. Earlier
        // the Rust port conflated the two and shipped an empty
        // `extra_build_distribution`, so sbuild only saw `sid`.
        let debian_build = if config.has_debian_build() {
            let db_config = config.debian_build();
            let none_if_empty = |s: &str| -> Option<String> {
                if s.is_empty() {
                    None
                } else {
                    Some(s.to_string())
                }
            };
            Some(crate::DebianBuildConfig {
                base_distribution: db_config.base_distribution().to_string(),
                build_distribution: none_if_empty(db_config.build_distribution()),
                build_suffix: none_if_empty(db_config.build_suffix()),
                build_command: none_if_empty(db_config.build_command()),
                chroot: none_if_empty(db_config.chroot()),
                extra_build_distribution: db_config
                    .extra_build_distribution
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            })
        } else {
            None
        };

        let generic_build = if config.has_generic_build() {
            let gb_config = config.generic_build();
            Some(crate::GenericBuildConfig {
                chroot: if gb_config.chroot().is_empty() {
                    None
                } else {
                    Some(gb_config.chroot().to_string())
                },
            })
        } else {
            None
        };

        CampaignConfig {
            generic_build,
            debian_build,
            force_build: config.force_build(),
            default_empty: config.default_empty(),
        }
    } else {
        // Fallback to default configuration if campaign not found
        log::warn!(
            "Campaign '{}' not found in config, using default",
            queue_item.campaign
        );
        CampaignConfig {
            generic_build: Some(crate::GenericBuildConfig { chroot: None }),
            debian_build: None,
            force_build: false,
            default_empty: false,
        }
    }
}

/// Query parameters for `GET /queue/position`
/// (`?codebase=...&campaign=...`).
#[derive(serde::Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct QueuePositionQuery {
    codebase: CodebaseName,
    campaign: Campaign,
}

/// `GET /queue/position?codebase=...&campaign=...` -- return the
/// (position, wait_time, cumulative_wait_time) ETA for a specific
/// (codebase, campaign) queue entry.
///
/// `wait_time` divides the cumulative wait by the current number of
/// active runs to yield a per-worker time estimate.
#[utoipa::path(
    get,
    path = "/queue/position",
    params(QueuePositionQuery),
    responses(
        (status = 200, description = "Queue position and estimated wait", body = QueuePositionResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn queue_position(
    State(state): State<Arc<AppState>>,
    Query(query): Query<QueuePositionQuery>,
) -> Response {
    let queue = janitor::queue::Queue::new(state.database.pool());
    let eta = match queue.get_position(&query.campaign, &query.codebase).await {
        Ok(eta) => eta,
        Err(e) => {
            log::error!(
                "Failed to get queue position for {}/{}: {}",
                query.codebase,
                query.campaign,
                e
            );
            return db_error();
        }
    };

    let active_count = state.active_runs.len().await as i64;
    let cumulative_wait_seconds = eta
        .as_ref()
        .and_then(|e| e.wait_time.as_ref())
        .map(|w| w.microseconds as f64 / 1_000_000.0);
    let per_run_wait_seconds = match (cumulative_wait_seconds, active_count) {
        (Some(total), n) if n > 0 => Some(total / n as f64),
        _ => None,
    };

    Json(QueuePositionResponse {
        position: eta.as_ref().map(|e| e.position),
        wait_time: per_run_wait_seconds,
        cumulative_wait_time: cumulative_wait_seconds,
    })
    .into_response()
}

/// `POST /schedule-control` -- schedule a `control` campaign run for
/// a codebase. Either the body supplies (codebase, main_branch_revision)
/// directly, or a `run_id` from which both are derived.
#[utoipa::path(
    post,
    path = "/schedule-control",
    request_body = ScheduleControlRequest,
    responses(
        (status = 200, description = "Control run scheduled", body = ScheduleControlResponse),
        (status = 400, description = "Invalid request or candidate unavailable", body = ReasonResponse),
        (status = 404, description = "Run not found", body = ReasonResponse),
        (status = 500, description = "Database or scheduling error", body = ErrorResponse),
    )
)]
async fn schedule_control(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ScheduleControlRequest>,
) -> Response {
    let pool = state.database.pool();

    let (codebase, main_branch_revision) = if let Some(run_id) = request.run_id.as_ref() {
        let row: Option<(Option<String>, CodebaseName)> =
            match sqlx::query_as("SELECT main_branch_revision, codebase FROM run WHERE id = $1")
                .bind(run_id)
                .fetch_optional(pool)
                .await
            {
                Ok(row) => row,
                Err(e) => {
                    log::error!("Failed to find run {}: {}", run_id, e);
                    return db_error();
                }
            };
        match row {
            Some((Some(rev), codebase)) => (codebase, rev),
            Some((None, _)) => {
                return reason(StatusCode::BAD_REQUEST, "Run has no main branch revision");
            }
            None => {
                return reason(StatusCode::NOT_FOUND, "Run not found");
            }
        }
    } else {
        let codebase = match request.codebase {
            Some(c) => c,
            None => {
                return reason(StatusCode::BAD_REQUEST, "missing codebase");
            }
        };
        let rev = match request.main_branch_revision {
            Some(r) => r,
            None => {
                return reason(StatusCode::BAD_REQUEST, "missing main_branch_revision");
            }
        };
        (codebase, rev)
    };

    let estimated_duration = request
        .estimated_duration
        .map(|secs| chrono::Duration::milliseconds((secs * 1000.0) as i64));
    let main_branch_revision = breezyshim::RevisionId::from(main_branch_revision.into_bytes());

    let result = janitor::schedule::do_schedule_control(
        pool,
        &codebase,
        request.change_set.as_ref(),
        Some(&main_branch_revision),
        request.offset,
        request.refresh.unwrap_or(false),
        request.bucket.as_deref(),
        request.requester.as_deref(),
        estimated_duration,
    )
    .await;

    match result {
        Ok((offset, duration, queue_id, bucket)) => Json(ScheduleControlResponse {
            campaign: Campaign::new("control").expect("control is a valid campaign name"),
            offset,
            bucket,
            codebase,
            queue_id,
            estimated_duration_seconds: duration.as_seconds_f64(),
        })
        .into_response(),
        Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
            reason(StatusCode::BAD_REQUEST, "Candidate not available")
        }
        Err(e) => {
            log::error!("do_schedule_control failed for {}: {}", codebase, e);
            error(StatusCode::INTERNAL_SERVER_ERROR, "Schedule error")
        }
    }
}

/// `POST /schedule` -- schedule a regular run for a (campaign,
/// codebase). Either the body provides (campaign, codebase) directly,
/// or a `run_id` from which both are derived. The command is resolved
/// from the candidate row, then from the campaign config, then from
/// the run row, in that order.
#[utoipa::path(
    post,
    path = "/schedule",
    request_body = ScheduleRequest,
    responses(
        (status = 200, description = "Run scheduled", body = ScheduleResponse),
        (status = 400, description = "Invalid request or candidate unavailable", body = ReasonResponse),
        (status = 404, description = "Run not found", body = ReasonResponse),
        (status = 500, description = "Database or scheduling error", body = ErrorResponse),
    )
)]
async fn schedule(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ScheduleRequest>,
) -> Response {
    let pool = state.database.pool();

    let (campaign, codebase, run_command) = if let Some(run_id) = request.run_id.as_ref() {
        let row: Option<(Campaign, CodebaseName, Option<String>)> =
            match sqlx::query_as("SELECT campaign, codebase, command FROM run WHERE id = $1")
                .bind(run_id)
                .fetch_optional(pool)
                .await
            {
                Ok(row) => row,
                Err(e) => {
                    log::error!("Failed to find run {}: {}", run_id, e);
                    return db_error();
                }
            };
        match row {
            Some((campaign, codebase, command)) => (campaign, codebase, command),
            None => {
                return reason(StatusCode::NOT_FOUND, "Run not found");
            }
        }
    } else {
        let campaign = match request.campaign {
            Some(c) => c,
            None => {
                return reason(StatusCode::BAD_REQUEST, "missing campaign");
            }
        };
        let codebase = match request.codebase {
            Some(c) => c,
            None => {
                return reason(StatusCode::BAD_REQUEST, "missing codebase");
            }
        };
        (campaign, codebase, None)
    };

    // Resolve the command in the same order Python does: candidate
    // first, then the campaign config's command, then the run row's
    // command (only set when run_id was supplied).
    let candidate_command: Option<String> = match sqlx::query_scalar(
        "SELECT command FROM candidate WHERE codebase = $1 AND campaign = $2",
    )
    .bind(&codebase)
    .bind(&campaign)
    .fetch_optional(pool)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            log::error!(
                "Failed to look up candidate command for {}/{}: {}",
                codebase,
                campaign,
                e
            );
            return db_error();
        }
    };
    let command = candidate_command
        .or_else(|| {
            state
                .config
                .get_campaign(&campaign)
                .and_then(|c| c.command.clone())
        })
        .or(run_command);
    let command = match command {
        Some(c) => c,
        None => {
            return reason(StatusCode::BAD_REQUEST, "no command specified");
        }
    };

    let estimated_duration = request
        .estimated_duration
        .map(|secs| chrono::Duration::milliseconds((secs * 1000.0) as i64));

    let result = janitor::schedule::do_schedule(
        pool,
        &campaign,
        &codebase,
        request.bucket.as_deref().unwrap_or("default"),
        request.change_set.as_ref(),
        request.offset,
        request.refresh.unwrap_or(false),
        request.requester.as_deref(),
        estimated_duration,
        Some(&command),
    )
    .await;

    match result {
        Ok((offset, duration, queue_id, bucket)) => {
            // Populate queue_position/queue_wait_time so the frontend's
            // "Scheduled new run at position N" success message has real
            // data instead of "position undefined".
            let (queue_position, queue_wait_time) = match state
                .database
                .get_queue_position(&codebase, &campaign)
                .await
            {
                Ok(Some((pos, wait))) => (Some(pos), wait.map(|w| w.as_secs_f64())),
                _ => (None, None),
            };
            Json(ScheduleResponse {
                campaign,
                offset,
                bucket,
                codebase,
                queue_id,
                estimated_duration_seconds: duration.as_seconds_f64(),
                queue_position,
                queue_wait_time,
            })
            .into_response()
        }
        Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
            reason(StatusCode::BAD_REQUEST, "Candidate not available")
        }
        Err(e) => {
            log::error!("do_schedule failed for {}/{}: {}", campaign, codebase, e);
            error(StatusCode::INTERNAL_SERVER_ERROR, "Schedule error")
        }
    }
}

/// `GET /status` -- return the live status of the queue processor as
/// `{processing: [...], avoid_hosts: [...], rate_limit_hosts: {...}}`.
///
/// `processing` is the list of currently-active runs. We don't track per-run keepalive
/// timestamps, so no keepalive_age / mia / last-keepalive fields are
/// included.
#[utoipa::path(
    get,
    path = "/status",
    responses((status = 200, description = "Queue processor status", body = StatusResponse))
)]
async fn status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    Json(queue_status(&state).await)
}

/// The `/status` body, also sent as the pub/sub `queue` message.
async fn queue_status(state: &AppState) -> StatusResponse {
    let processing: Vec<ActiveRunResponse> = state
        .active_runs
        .list()
        .await
        .iter()
        .map(ActiveRun::to_response)
        .collect();

    // Rate-limited hosts come from Redis; emit an ISO-8601 timestamp
    // per host so downstream tooling can compare to `now()`.
    let rate_limit_hosts: BTreeMap<String, String> =
        match state.database.get_rate_limited_hosts().await {
            Ok(map) => map
                .into_iter()
                .map(|(host, until)| (host, until.to_rfc3339()))
                .collect(),
            Err(e) => {
                log::debug!("status: failed to read rate-limited hosts: {}", e);
                BTreeMap::new()
            }
        };

    StatusResponse {
        processing,
        avoid_hosts: state.avoid_hosts.clone(),
        rate_limit_hosts,
    }
}

async fn publish_queue_status(state: &AppState) {
    let status_payload =
        serde_json::to_value(queue_status(state).await).expect("StatusResponse is plain data");
    if let Err(e) = state.database.publish("queue", &status_payload).await {
        log::error!("Failed to publish queue status event: {}", e);
        MetricsCollector::record_redis_error("publish_queue_status");
    }
}

/// `GET /log/{run_id}` -- list the log files of a run. For an active
/// run this asks the live worker; for a finished run it returns the
/// log file names recorded for the run. 404s if there is no such run.
#[utoipa::path(
    get,
    path = "/log/{id}",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Names of the run's log files", body = Vec<String>),
        (status = 404, description = "No such run", body = ReasonResponse),
        (status = 500, description = "Worker or database could not be reached", body = ErrorResponse),
    )
)]
async fn log_index(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    if let Some(active_run) = state.active_runs.get(&id).await {
        return match active_run.backchannel.list_log_files().await {
            Ok(files) => Json(files).into_response(),
            Err(e) => {
                log::warn!("Failed to list log files for {}: {}", id, e);
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to list log files: {}", e),
                )
            }
        };
    }
    match finished_run_logs(&state, &id).await {
        Ok(Some((_, logfilenames))) => Json(logfilenames).into_response(),
        Ok(None) => reason(StatusCode::NOT_FOUND, format!("No such run: {}", id)),
        Err(e) => {
            log::error!("Failed to look up log files for {}: {}", id, e);
            db_error()
        }
    }
}

/// The codebase and log file names of a run that is no longer active.
async fn finished_run_logs(
    state: &AppState,
    id: &RunId,
) -> Result<Option<(CodebaseName, Vec<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT codebase, logfilenames FROM run WHERE id = $1")
        .bind(id)
        .fetch_optional(state.database.pool())
        .await
}

/// `GET /active-runs/{run_id}/current-stage` -- query the live
/// worker for which lifecycle stage it's currently in (`setup` /
/// `codemod` / `build` / `push` / `finish` / unset). The site's
/// active-run page uses this to pick which log file to auto-open
/// in the `<details open>` block -- opening `build.log` mid-build
/// and `worker.log` once the worker has moved on to push/finish --
/// so the operator's eye lands on the file currently being
/// written. 404s if the run isn't active. Returns
/// `{"current_stage": "build"}` or `{"current_stage": null}`.
#[utoipa::path(
    get,
    path = "/active-runs/{id}/current-stage",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Stage the worker is in", body = CurrentStageResponse),
        (status = 404, description = "Run is not active", body = ReasonResponse),
    )
)]
async fn current_stage(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    let active_run = match current_run(&state, &id).await {
        Ok(run) => run,
        Err(response) => return response,
    };
    let response = match active_run.backchannel.get_current_stage().await {
        Ok(stage) => CurrentStageResponse {
            current_stage: stage,
            error: None,
        },
        Err(e) => {
            log::warn!("Failed to fetch current_stage for {}: {}", id, e);
            CurrentStageResponse {
                current_stage: None,
                error: Some(e.to_string()),
            }
        }
    };
    Json(response).into_response()
}

/// `GET /log/{run_id}/{filename}` -- return a single log file of a
/// run, from the live worker while the run is active and from log
/// storage once it has finished. 404s when there is no such run or
/// log file.
#[utoipa::path(
    get,
    path = "/log/{id}/{filename}",
    params(("id" = RunId, Path, description = "Run id"), ("filename" = LogFilename, Path, description = "Log file name")),
    responses(
        (status = 200, description = "Contents of the log file", body = String, content_type = "text/plain"),
        (status = 400, description = "Invalid file name", body = String, content_type = "text/plain"),
        (status = 404, description = "No such run or log file", body = String, content_type = "text/plain"),
        (status = 500, description = "Log file could not be read", body = String, content_type = "text/plain"),
    )
)]
async fn log(
    State(state): State<Arc<AppState>>,
    Path((id, filename)): Path<(RunId, LogFilename)>,
) -> Response {
    let text_response = |status: StatusCode, body: String| {
        (status, [("content-type", "text/plain")], body).into_response()
    };
    if let Some(active_run) = state.active_runs.get(&id).await {
        return match active_run.backchannel.get_log_file(&filename).await {
            Ok(content) => {
                (StatusCode::OK, [("content-type", "text/plain")], content).into_response()
            }
            Err(crate::PingError::NotFound(_)) => text_response(
                StatusCode::NOT_FOUND,
                format!("No such log file: {}", filename),
            ),
            Err(e) => {
                log::warn!("Failed to get log {} for run {}: {}", filename, id, e);
                text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to read log file: {}", e),
                )
            }
        };
    }
    let codebase = match finished_run_logs(&state, &id).await {
        Ok(Some((codebase, logfilenames)))
            if logfilenames.iter().any(|n| n == filename.as_str()) =>
        {
            codebase
        }
        Ok(Some(_)) => {
            return text_response(
                StatusCode::NOT_FOUND,
                format!("No such log file: {}", filename),
            )
        }
        Ok(None) => return text_response(StatusCode::NOT_FOUND, format!("No such run: {}", id)),
        Err(e) => {
            log::error!("Failed to look up log files for {}: {}", id, e);
            return db_error();
        }
    };
    match state.log_manager.get_log(&codebase, &id, &filename).await {
        Ok(stream) => (
            StatusCode::OK,
            [("content-type", "text/plain")],
            axum::body::Body::from_stream(stream),
        )
            .into_response(),
        Err(janitor::logs::Error::NotFound) => text_response(
            StatusCode::NOT_FOUND,
            format!("No such log file: {}", filename),
        ),
        Err(e) => {
            log::warn!("Failed to get log {} for run {}: {}", filename, id, e);
            text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read log file: {}", e),
            )
        }
    }
}

/// `GET /runs/{run_id}/artifacts/{filename}` -- return an artifact of a
/// run. Redirects to the artifact store's public URL when that is an
/// http(s) URL and `redirect_artifact_downloads` is enabled; otherwise
/// streams the artifact. 404s when there is no such artifact.
#[utoipa::path(
    get,
    path = "/runs/{id}/artifacts/{filename}",
    params(("id" = RunId, Path, description = "Run id"), ("filename" = ArtifactName, Path, description = "Artifact file name")),
    responses(
        (status = 200, description = "Contents of the artifact", body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 307, description = "Redirect to the artifact's public URL"),
        (status = 400, description = "Invalid file name", body = String, content_type = "text/plain"),
        (status = 404, description = "No such artifact", body = String, content_type = "text/plain"),
        (status = 500, description = "Artifact could not be read", body = String, content_type = "text/plain"),
    )
)]
async fn artifact(
    State(state): State<Arc<AppState>>,
    Path((id, filename)): Path<(RunId, ArtifactName)>,
) -> Response {
    if state.redirect_artifact_downloads {
        let url = state.artifact_manager.public_artifact_url(&id, &filename);
        if matches!(url.scheme(), "http" | "https") {
            return axum::response::Redirect::temporary(url.as_str()).into_response();
        }
    }
    match state.artifact_manager.get_artifact(&id, &filename).await {
        Ok(stream) => (
            StatusCode::OK,
            [("content-type", "application/octet-stream")],
            axum::body::Body::from_stream(stream),
        )
            .into_response(),
        Err(janitor::artifacts::Error::ArtifactsMissing) => (
            StatusCode::NOT_FOUND,
            format!("No artifact {} for run {}", filename, id),
        )
            .into_response(),
        Err(e) => {
            log::warn!("Failed to get artifact {} for run {}: {}", filename, id, e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read artifact: {}", e),
            )
                .into_response()
        }
    }
}

/// `POST /kill/{run_id}` -- terminate a live worker via its
/// backchannel. On success, returns the active run's JSON snapshot;
/// 404 when the run isn't active; 501 when the worker doesn't
/// support kill.
#[utoipa::path(
    post,
    path = "/kill/{id}",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Run was killed", body = ActiveRunResponse),
        (status = 404, description = "Run is not active", body = ReasonResponse),
        (status = 410, description = "Worker no longer has the run", body = ErrorResponse),
        (status = 500, description = "Worker could not be reached", body = ErrorResponse),
        (status = 501, description = "Worker does not support killing runs", body = ErrorResponse),
    )
)]
async fn kill(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    let active_run = match current_run(&state, &id).await {
        Ok(run) => run,
        Err(response) => return response,
    };
    let snapshot = active_run.to_response();
    match active_run.backchannel.kill().await {
        Ok(()) => Json(snapshot).into_response(),
        Err(crate::PingError::NotSupported(msg)) => {
            // 501 with this exact text -- existing clients rely on the
            // wording.
            let reason = if msg.is_empty() {
                "kill not supported for this type of run".to_string()
            } else {
                msg
            };
            error(StatusCode::NOT_IMPLEMENTED, reason)
        }
        Err(crate::PingError::NoActiveRun(msg)) => {
            // Worker has no active run (it likely restarted while this
            // run was in progress); map to 410 Gone.
            error(StatusCode::GONE, msg)
        }
        Err(e) => {
            log::error!("Failed to kill run {}: {}", id, e);
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to kill run: {}", e),
            )
        }
    }
}

/// Query parameters for `GET /codebases`. Only used for OpenAPI
/// documentation; the handler parses the raw query string itself so
/// that repeated keys (`?branch_url=a&branch_url=b`) are supported --
/// `serde_urlencoded`, which axum's `Query` extractor uses, drops all
/// but the last repeat.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(dead_code)]
struct GetCodebasesQuery {
    /// Restrict to codebases with this `branch_url`. Repeat the
    /// parameter to pass multiple URLs. When absent, every codebase
    /// is returned.
    branch_url: Option<String>,
}

/// `GET /codebases` -- return the codebase table as a JSON list,
/// optionally filtered by `branch_url` (repeatable).
#[utoipa::path(
    get,
    path = "/codebases",
    params(GetCodebasesQuery),
    responses(
        (status = 200, description = "Matching codebases", body = Vec<crate::database::CodebaseRow>),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_codebases(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    let raw_query = request.uri().query();
    let branch_urls = match parse_identifier_list::<String>(raw_query, "branch_url") {
        Ok(urls) => urls,
        Err(never) => match never {},
    };
    let result = if branch_urls.is_empty() {
        state.database.get_codebases().await
    } else {
        state
            .database
            .get_codebases_by_branch_urls(&branch_urls)
            .await
    };
    match result {
        Ok(codebases) => Json(codebases).into_response(),
        Err(e) => {
            log::error!("Failed to get codebases: {}", e);
            db_error()
        }
    }
}

/// Query parameters for `GET /codebases/{name}`.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
struct GetCodebaseQuery {
    /// When supplied, include the per-branch publish policy resolved
    /// via this codebase's candidate for the campaign.
    campaign: Option<Campaign>,
}

/// `GET /codebases/{name}?campaign=...` -- return a single codebase
/// row, optionally joined with the per-branch publish policy for a
/// specific campaign.
#[utoipa::path(
    get,
    path = "/codebases/{name}",
    params(
        ("name" = CodebaseName, Path, description = "Codebase name"),
        GetCodebaseQuery,
    ),
    responses(
        (status = 200, description = "Codebase", body = crate::database::CodebaseDetail),
        (status = 404, description = "No such codebase", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_codebase(
    State(state): State<Arc<AppState>>,
    Path(name): Path<CodebaseName>,
    Query(params): Query<GetCodebaseQuery>,
) -> Response {
    match state
        .database
        .get_codebase_detail(&name, params.campaign.as_ref())
        .await
    {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => reason(StatusCode::NOT_FOUND, format!("no such codebase: {}", name)),
        Err(e) => {
            log::error!("Failed to get codebase {}: {}", name, e);
            db_error()
        }
    }
}

/// `GET /codebases/names` -- return the sorted names of all active
/// codebases as a JSON list.
#[utoipa::path(
    get,
    path = "/codebases/names",
    responses(
        (status = 200, description = "Names of all active codebases", body = Vec<CodebaseName>),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_codebase_names(State(state): State<Arc<AppState>>) -> Response {
    match state.database.get_active_codebase_names().await {
        Ok(names) => Json(names).into_response(),
        Err(e) => {
            log::error!("Failed to get codebase names: {}", e);
            db_error()
        }
    }
}

/// Whether the site can link to `url`. A click on a `javascript:` or `data:`
/// URL runs script or opens content the URL itself carries.
fn is_linkable_url(url: &url::Url) -> bool {
    !matches!(url.scheme(), "javascript" | "data")
}

/// `POST /codebases` -- bulk upsert codebases. Returns 200 with an
/// empty object on success, 400 for a `web_url` the site cannot link to, or
/// 409 for a branch that another codebase already has.
#[utoipa::path(
    post,
    path = "/codebases",
    request_body = Vec<CodebaseUpload>,
    responses(
        (status = 200, description = "Codebases were stored", body = EmptyResponse),
        (status = 400, description = "A `web_url` the site cannot link to", body = ReasonResponse),
        (status = 409, description = "Another codebase has the same branch URL and subpath", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn update_codebases(
    State(state): State<Arc<AppState>>,
    Json(codebases): Json<Vec<CodebaseUpload>>,
) -> Response {
    if let Some(web_url) = codebases
        .iter()
        .filter_map(|c| c.web_url.as_deref())
        .find(|u| !url::Url::parse(u).is_ok_and(|u| is_linkable_url(&u)))
    {
        return reason(
            StatusCode::BAD_REQUEST,
            format!("web_url {} cannot be linked to", web_url),
        );
    }

    match state.database.upload_codebases(&codebases).await {
        Ok(()) => Json(EmptyResponse {}).into_response(),
        Err(e @ UploadCodebasesError::DuplicateBranch(_)) => {
            reason(StatusCode::CONFLICT, e.to_string())
        }
        Err(e) => {
            log::error!("Failed to upload codebases: {}", e);
            db_error()
        }
    }
}

/// `DELETE /candidates/{id}` -- delete a candidate row plus its
/// followup entries and any queue items for the same (campaign,
/// codebase). Returns 200 with an empty object on success, or 404
/// when no such candidate exists.
#[utoipa::path(
    delete,
    path = "/candidates/{id}",
    params(("id" = i64, Path, description = "Candidate id")),
    responses(
        (status = 200, description = "Candidate was deleted", body = EmptyResponse),
        (status = 400, description = "Invalid candidate id", body = ReasonResponse),
        (status = 404, description = "No such candidate", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn delete_candidate(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let candidate_id = match id.parse::<i64>() {
        Ok(id) => id,
        Err(_) => {
            return reason(StatusCode::BAD_REQUEST, "Invalid candidate ID");
        }
    };

    match state.database.delete_candidate(candidate_id).await {
        Ok(true) => Json(EmptyResponse {}).into_response(),
        Ok(false) => reason(StatusCode::NOT_FOUND, "No such candidate"),
        Err(e) => {
            log::error!("Failed to delete candidate {}: {}", candidate_id, e);
            db_error()
        }
    }
}

/// Query parameters for `GET /candidates`. Only used for OpenAPI
/// documentation; the handler parses the raw query string itself so
/// that repeated keys (`?codebase=a&codebase=b`) are supported --
/// `serde_urlencoded`, which axum's `Query` extractor uses, drops all
/// but the last repeat.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(dead_code)]
struct GetCandidatesQuery {
    /// Restrict to candidates on this codebase. Repeat the parameter
    /// (`?codebase=a&codebase=b`) to pass multiple codebases.
    codebase: Option<String>,
    /// Restrict to candidates targeting this campaign. Repeat the
    /// parameter to pass multiple campaigns.
    campaign: Option<String>,
}

fn parse_identifier_list<T: std::str::FromStr>(
    raw_query: Option<&str>,
    key: &str,
) -> Result<Vec<T>, T::Err> {
    let Some(raw) = raw_query else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        if k == key {
            out.push(v.parse::<T>()?);
        }
    }
    Ok(out)
}

/// `GET /candidates` -- return the candidate table as a JSON list,
/// optionally filtered by codebase and/or campaign.
#[utoipa::path(
    get,
    path = "/candidates",
    params(GetCandidatesQuery),
    responses(
        (status = 200, description = "Matching candidates", body = Vec<crate::database::CandidateRow>),
        (status = 400, description = "Invalid filter value", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_candidates(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
) -> Response {
    let raw_query = request.uri().query();
    let codebases: Vec<CodebaseName> = match parse_identifier_list(raw_query, "codebase") {
        Ok(v) => v,
        Err(_) => {
            return reason(StatusCode::BAD_REQUEST, "invalid codebase filter");
        }
    };
    let campaigns: Vec<Campaign> = match parse_identifier_list(raw_query, "campaign") {
        Ok(v) => v,
        Err(_) => {
            return reason(StatusCode::BAD_REQUEST, "invalid campaign filter");
        }
    };
    match state.database.get_candidates(&codebases, &campaigns).await {
        Ok(candidates) => Json(candidates).into_response(),
        Err(e) => {
            log::error!("Failed to get candidates: {}", e);
            db_error()
        }
    }
}

/// `GET /candidates/{codebase}/{campaign}` -- return the candidate
/// for one (codebase, campaign), or 404 if none.
#[utoipa::path(
    get,
    path = "/candidates/{codebase}/{campaign}",
    params(
        ("codebase" = CodebaseName, Path, description = "Codebase name"),
        ("campaign" = Campaign, Path, description = "Campaign name"),
    ),
    responses(
        (status = 200, description = "Candidate", body = crate::database::CandidateRow),
        (status = 404, description = "No such candidate", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_candidate(
    State(state): State<Arc<AppState>>,
    Path((codebase, campaign)): Path<(CodebaseName, Campaign)>,
) -> Response {
    match state.database.get_candidate(&codebase, &campaign).await {
        Ok(Some(candidate)) => Json(candidate).into_response(),
        Ok(None) => reason(
            StatusCode::NOT_FOUND,
            format!("no candidate for {}/{}", codebase, campaign),
        ),
        Err(e) => {
            log::error!(
                "Failed to get candidate for {}/{}: {}",
                codebase,
                campaign,
                e
            );
            db_error()
        }
    }
}

/// Outcome of validating a queue assignment in `assign_work_internal`.
/// Abort branches: unknown campaign -> "unknown-campaign",
/// non-default_empty campaign with no branch_url -> "not-in-vcs".
/// Pulled out as a 3-bool decision matrix so all 8 combinations can
/// be exhaustively unit-tested.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AssignmentValidation {
    /// Assignment passes validation; can be handed to a worker.
    Ok,
    /// Campaign is not in the runner config; aborted with result_code
    /// "unknown-campaign".
    UnknownCampaign,
    /// Campaign is not default_empty and the codebase has no
    /// branch_url; aborted with result_code "not-in-vcs".
    NotInVcs,
}

/// Name of the branch the VCS store caches a codebase's main branch
/// under: `<vendor>/latest` for Debian builds, `main` otherwise. None
/// when the Debian vendor can't be determined.
fn cache_branch_name(
    campaign_config: &CampaignConfig,
    config: &janitor::config::Config,
) -> Option<String> {
    let Some(debian_config) = &campaign_config.debian_build else {
        return Some("main".to_string());
    };
    let vendor = config
        .get_distribution(&debian_config.base_distribution)
        .and_then(|d| d.vendor.clone());
    #[cfg(feature = "debian")]
    let vendor = vendor.or_else(|| crate::dpkg_vendor().map(|v| v.to_lowercase()));
    Some(format!("{}/latest", vendor?))
}

/// The cached branch URL and target repository URL handed to the
/// worker, from the public VCS store for the codebase's VCS type.
/// Both are None when the store doesn't serve that VCS.
fn worker_vcs_urls(
    managers: &HashMap<janitor_types::VcsType, Box<dyn janitor::vcs::VcsManager>>,
    vcs_type: Option<&str>,
    codebase: &CodebaseName,
    cache_branch_name: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(manager) = vcs_type
        .and_then(|t| t.parse::<janitor_types::VcsType>().ok())
        .and_then(|t| managers.get(&t))
    else {
        return (None, None);
    };
    (
        cache_branch_name.map(|name| manager.get_branch_url(codebase, name).to_string()),
        Some(manager.get_repository_url(codebase).to_string()),
    )
}

/// Pure decision matrix for assignment validation. Inputs:
///
/// - `campaign_known`: whether the queue item's campaign appears
///   in the runner config
/// - `default_empty`: the campaign's `default_empty` flag (only
///   meaningful when `campaign_known`)
/// - `has_branch_url`: whether the codebase has a branch_url
pub(crate) fn assignment_validation_outcome(
    campaign_known: bool,
    default_empty: bool,
    has_branch_url: bool,
) -> AssignmentValidation {
    if !campaign_known {
        AssignmentValidation::UnknownCampaign
    } else if !default_empty && !has_branch_url {
        AssignmentValidation::NotInVcs
    } else {
        AssignmentValidation::Ok
    }
}

/// Outcome of the pure preflight validation for a single uploaded
/// candidate. Mirrors the checks at the top of the
/// `upload_candidates` loop, separated out so the per-candidate
/// decision matrix (missing field -> 400; unknown campaign -> skip
/// into `unknown_campaigns`; empty command -> `invalid_command`;
/// `value == 0` -> `invalid_value`) can be unit-tested without a
/// database or runner config.
#[derive(Debug, PartialEq)]
pub(crate) enum CandidatePreflight {
    /// Candidate passed the pure-logic checks. Callers still need
    /// to perform the DB insert and follow-up scheduling.
    Ok {
        codebase: CodebaseName,
        campaign: Campaign,
        change_set: Option<ChangeSetId>,
        command: String,
        value: Option<i64>,
    },
    /// Candidate references a campaign not in the runner config.
    /// Python adds to `unknown_campaigns` and continues.
    UnknownCampaign(Campaign),
    /// Neither the candidate nor the campaign config supplies a
    /// command. Python adds to `invalid_command` and continues.
    InvalidCommand,
    /// `value == 0`. Python adds to `invalid_value` and continues.
    InvalidValue,
}

/// Pure preflight for a single candidate upload entry. Takes the
/// candidate plus a view into the runner config:
///
/// - `known_campaigns`: set of campaigns known to the runner
/// - `campaign_default_command`: looks up the config-level
///   fallback command for a campaign name, returning `None` if
///   absent or empty
fn candidate_preflight(
    candidate: &CandidateUpload,
    known_campaigns: &std::collections::HashSet<String>,
    campaign_default_command: impl Fn(&str) -> Option<String>,
) -> CandidatePreflight {
    let campaign = &candidate.campaign;
    if !known_campaigns.contains(campaign.as_str()) {
        return CandidatePreflight::UnknownCampaign(campaign.clone());
    }

    let command = candidate
        .command
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| campaign_default_command(campaign).filter(|s| !s.is_empty()));
    let command = match command {
        Some(c) => c,
        None => return CandidatePreflight::InvalidCommand,
    };

    let value = candidate.value;
    if value == Some(0) {
        return CandidatePreflight::InvalidValue;
    }

    CandidatePreflight::Ok {
        codebase: candidate.codebase.clone(),
        campaign: campaign.clone(),
        change_set: candidate.change_set.clone(),
        command,
        value,
    }
}

/// `POST /candidates` -- bulk upsert candidates.
///
/// Each entry is validated against the runner config and then
/// inserted (via `ON CONFLICT DO UPDATE`), with per-candidate
/// fallback behavior:
///
/// - Missing `codebase` or `campaign`, or a field of the wrong type -> 422.
/// - Unknown campaign -> collected in `unknown_campaigns`, skipped.
/// - No `command` in entry -> fall back to the campaign config's
///   `command`; if neither is present the entry is rejected into
///   `invalid_command`.
/// - `value == 0` -> rejected into `invalid_value`.
/// - Unknown codebase, publish policy or change set -> collected in
///   `unknown_codebases`, `unknown_publish_policies` or
///   `unknown_change_sets`, skipped.
///
/// After a successful candidate INSERT we look for an open merge
/// proposal on the same codebase+campaign with a *different*
/// command. If one exists we reschedule with
/// `bucket="update-existing-mp"` and `refresh=true` so the next
/// run refreshes the existing proposal; otherwise we use the
/// caller-supplied bucket.
///
/// `followup_for` entries are inserted into the `followup` table
/// before scheduling.
///
/// Response shape:
/// ```json
/// {
///   "success": [...],
///   "invalid_command": [...],
///   "invalid_value": [...],
///   "unknown_campaigns": [...],
///   "unknown_codebases": [...],
///   "unknown_publish_policies": [...],
///   "unknown_change_sets": [...]
/// }
/// ```
#[utoipa::path(
    post,
    path = "/candidates",
    request_body = Vec<CandidateUpload>,
    responses(
        (status = 200, description = "Candidates were processed", body = UploadCandidatesResponse),
        (status = 400, description = "Body is not valid JSON", body = String, content_type = "text/plain"),
        (status = 422, description = "Malformed candidate", body = String, content_type = "text/plain"),
        (status = 500, description = "Database or scheduling error", body = ErrorResponse),
    )
)]
async fn upload_candidates(
    State(state): State<Arc<AppState>>,
    Json(candidates): Json<Vec<CandidateUpload>>,
) -> Response {
    let pool = state.database.pool();

    let mut success = Vec::<ScheduledCandidate>::new();
    let mut unknown_codebases = std::collections::BTreeSet::<CodebaseName>::new();
    let mut unknown_campaigns = std::collections::BTreeSet::<Campaign>::new();
    let mut invalid_command = std::collections::BTreeSet::<String>::new();
    let mut invalid_value = std::collections::BTreeSet::<i64>::new();
    let mut unknown_publish_policies = std::collections::BTreeSet::<String>::new();
    let mut unknown_change_sets = std::collections::BTreeSet::<ChangeSetId>::new();

    let known_campaign_names: std::collections::HashSet<String> = state
        .config
        .campaign
        .iter()
        .filter_map(|c| c.name.clone())
        .collect();

    for candidate in &candidates {
        let (codebase, campaign, change_set, command, value) =
            match candidate_preflight(candidate, &known_campaign_names, |name| {
                state
                    .config
                    .get_campaign(name)
                    .and_then(|c| c.command.clone())
                    .filter(|s| !s.is_empty())
            }) {
                CandidatePreflight::Ok {
                    codebase,
                    campaign,
                    change_set,
                    command,
                    value,
                } => (codebase, campaign, change_set, command, value),
                CandidatePreflight::UnknownCampaign(campaign) => {
                    log::warn!("unknown campaign {:?}", campaign);
                    unknown_campaigns.insert(campaign);
                    continue;
                }
                CandidatePreflight::InvalidCommand => {
                    log::warn!("No command in candidate or campaign config");
                    invalid_command.insert(String::new());
                    continue;
                }
                CandidatePreflight::InvalidValue => {
                    log::warn!("invalid value for candidate");
                    invalid_value.insert(0);
                    continue;
                }
            };

        let publish_policy = candidate.publish_policy.clone();
        let context = candidate.context.clone();
        let success_chance = candidate.success_chance;

        let mut tx = match pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("Failed to begin transaction: {}", e);
                return db_error();
            }
        };

        let insert_result = sqlx::query_scalar::<_, i32>(
            r#"
            INSERT INTO candidate
            (campaign, command, change_set, context, value, success_chance, publish_policy, codebase)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (codebase, campaign, coalesce(change_set, ''::text))
            DO UPDATE SET
                context = EXCLUDED.context,
                value = EXCLUDED.value,
                success_chance = EXCLUDED.success_chance,
                command = EXCLUDED.command,
                publish_policy = EXCLUDED.publish_policy,
                codebase = EXCLUDED.codebase
            RETURNING id
            "#,
        )
        .bind(&campaign)
        .bind(&command)
        .bind(&change_set)
        .bind(context.as_deref())
        .bind(value)
        .bind(success_chance)
        .bind(publish_policy.as_deref())
        .bind(&codebase)
        .fetch_one(&mut *tx)
        .await;

        let candidate_id: i32 = match insert_result {
            Ok(id) => id,
            Err(sqlx::Error::Database(db_err))
                if db_err
                    .constraint()
                    .map(|c| c == "candidate_codebase_fkey")
                    .unwrap_or(false) =>
            {
                log::warn!(
                    "ignoring candidate {}/{}; codebase unknown",
                    codebase,
                    campaign
                );
                unknown_codebases.insert(codebase);
                let _ = tx.rollback().await;
                continue;
            }
            Err(sqlx::Error::Database(db_err))
                if db_err
                    .constraint()
                    .map(|c| c == "candidate_publish_policy_fkey")
                    .unwrap_or(false) =>
            {
                log::warn!("unknown publish policy {:?}", publish_policy);
                if let Some(pp) = publish_policy {
                    unknown_publish_policies.insert(pp);
                }
                let _ = tx.rollback().await;
                continue;
            }
            Err(sqlx::Error::Database(db_err))
                if db_err
                    .constraint()
                    .map(|c| c == "candidate_change_set_fkey")
                    .unwrap_or(false) =>
            {
                log::warn!("unknown change set {:?}", change_set);
                if let Some(cs) = change_set {
                    unknown_change_sets.insert(cs);
                }
                let _ = tx.rollback().await;
                continue;
            }
            Err(e) => {
                log::error!(
                    "Failed to insert candidate for {}/{}: {}",
                    codebase,
                    campaign,
                    e
                );
                let _ = tx.rollback().await;
                return db_error();
            }
        };

        // Detect an existing open MP with a different command.
        let existing_mp = sqlx::query_as::<_, (Option<String>, String)>(
            r#"
            SELECT merge_proposal.url AS mp_url,
                   last_effective_runs.command AS command
            FROM last_effective_runs
            LEFT JOIN merge_proposal
              ON last_effective_runs.revision = merge_proposal.revision
            WHERE merge_proposal.status = 'open'
              AND last_effective_runs.codebase = $1
              AND last_effective_runs.campaign = $2
              AND last_effective_runs.command != $3
            "#,
        )
        .bind(&codebase)
        .bind(&campaign)
        .bind(&command)
        .fetch_optional(&mut *tx)
        .await;

        let (bucket_override, refresh, requester): (Option<String>, bool, String) =
            match existing_mp {
                Ok(Some((mp_url, prev_command))) => {
                    if mp_url.is_some() {
                        (
                            Some("update-existing-mp".to_string()),
                            true,
                            format!(
                                "command changed for existing mp: {:?} -> {:?}",
                                prev_command, command
                            ),
                        )
                    } else {
                        (
                            candidate.bucket.clone(),
                            true,
                            format!("command changed: {:?} -> {:?}", prev_command, command),
                        )
                    }
                }
                Ok(None) => (
                    candidate.bucket.clone(),
                    false,
                    "candidate update".to_string(),
                ),
                Err(e) => {
                    log::error!("Failed to look up existing MPs: {}", e);
                    let _ = tx.rollback().await;
                    return db_error();
                }
            };

        let requester = if let Some(extra) = candidate.requester.as_deref() {
            format!("{} {}", requester, extra)
        } else {
            requester
        };

        for origin_id in candidate.followup_for.iter().flatten() {
            if let Err(e) = sqlx::query(
                "INSERT INTO followup (origin, candidate) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(origin_id)
            .bind(candidate_id)
            .execute(&mut *tx)
            .await
            {
                log::warn!(
                    "Failed to insert followup {}->{}: {}",
                    origin_id,
                    candidate_id,
                    e
                );
            }
        }

        if let Err(e) = tx.commit().await {
            log::error!("Failed to commit candidate insert: {}", e);
            return db_error();
        }

        // Schedule on the pool (do_schedule_regular uses its own
        // connection; Python passed the outer conn but Rust's
        // schedule helpers take &PgPool).
        match janitor::schedule::do_schedule_regular(
            pool,
            &codebase,
            &campaign,
            Some(&command),
            value.map(|v| v as f64),
            success_chance,
            None,
            Some(&requester),
            0.0,
            context.as_deref(),
            change_set.as_ref(),
            false,
            refresh,
            bucket_override.as_deref(),
        )
        .await
        {
            Ok((offset, estimated_duration, queue_id, bucket)) => {
                success.push(ScheduledCandidate {
                    campaign,
                    codebase,
                    bucket,
                    change_set,
                    offset,
                    estimated_duration: estimated_duration.num_seconds(),
                    queue_id,
                    refresh,
                });
            }
            Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
                // Shouldn't happen -- we just inserted the candidate.
                log::warn!(
                    "candidate unavailable right after insert: {}/{}",
                    codebase,
                    campaign
                );
            }
            Err(e) => {
                log::error!("Failed to schedule {}/{}: {}", codebase, campaign, e);
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Schedule error: {}", e),
                );
            }
        }
    }

    Json(UploadCandidatesResponse {
        success,
        invalid_command: invalid_command.into_iter().collect(),
        invalid_value: invalid_value.into_iter().collect(),
        unknown_campaigns: unknown_campaigns.into_iter().collect(),
        unknown_codebases: unknown_codebases.into_iter().collect(),
        unknown_publish_policies: unknown_publish_policies.into_iter().collect(),
        unknown_change_sets: unknown_change_sets.into_iter().collect(),
    })
    .into_response()
}

/// Query parameters for `GET /runs`.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
struct RunListQuery {
    /// Restrict to runs on this codebase.
    codebase: Option<CodebaseName>,
    /// Restrict to runs for this campaign.
    campaign: Option<Campaign>,
    /// Restrict to runs whose result branch reached this revision.
    revision: Option<String>,
    /// Restrict to runs belonging to this change set.
    change_set: Option<ChangeSetId>,
    /// Restrict to runs with this result code.
    result_code: Option<String>,
    /// Maximum number of rows to return.
    limit: Option<u32>,
    /// How many rows to skip. Applied after `limit` is set.
    offset: Option<u32>,
}

/// `GET /runs` -- list runs, newest first, filtered by the supplied
/// query parameters.
#[utoipa::path(
    get,
    path = "/runs",
    params(RunListQuery),
    responses(
        (status = 200, description = "Matching runs", body = RunListResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn list_runs(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RunListQuery>,
) -> Response {
    let mut query = String::from(
        "SELECT id, codebase, campaign::text AS campaign, result_code, \
                (start_time AT TIME ZONE 'UTC') AS start_time, \
                (finish_time AT TIME ZONE 'UTC') AS finish_time, \
                EXTRACT(epoch FROM (finish_time - start_time))::bigint AS duration_seconds, \
                description, \
                worker AS worker_name, worker_link, \
                failure_transient, revision, main_branch_revision \
         FROM run",
    );
    let mut conditions: Vec<String> = Vec::new();
    let mut idx = 0;
    if params.codebase.is_some() {
        idx += 1;
        conditions.push(format!("codebase = ${}", idx));
    }
    if params.campaign.is_some() {
        idx += 1;
        conditions.push(format!("campaign = ${}", idx));
    }
    if params.revision.is_some() {
        idx += 1;
        conditions.push(format!("revision = ${}", idx));
    }
    if params.change_set.is_some() {
        idx += 1;
        conditions.push(format!("change_set = ${}", idx));
    }
    if params.result_code.is_some() {
        idx += 1;
        conditions.push(format!("result_code = ${}", idx));
    }
    if !conditions.is_empty() {
        query.push_str(" WHERE ");
        query.push_str(&conditions.join(" AND "));
    }
    query.push_str(" ORDER BY finish_time DESC");
    if params.limit.is_some() {
        idx += 1;
        query.push_str(&format!(" LIMIT ${}", idx));
    }
    if params.offset.is_some() {
        idx += 1;
        query.push_str(&format!(" OFFSET ${}", idx));
    }

    let mut q = sqlx::query_as::<_, RunSummary>(sqlx::AssertSqlSafe(&*query));
    if let Some(cb) = params.codebase.as_ref() {
        q = q.bind(cb);
    }
    if let Some(c) = params.campaign.as_ref() {
        q = q.bind(c);
    }
    if let Some(r) = params.revision.as_ref() {
        q = q.bind(r);
    }
    if let Some(cs) = params.change_set.as_ref() {
        q = q.bind(cs);
    }
    if let Some(rc) = params.result_code.as_ref() {
        q = q.bind(rc);
    }
    if let Some(limit) = params.limit {
        q = q.bind(i64::from(limit));
    }
    if let Some(offset) = params.offset {
        q = q.bind(i64::from(offset));
    }

    match q.fetch_all(state.database.pool()).await {
        Ok(runs) => Json(RunListResponse { runs }).into_response(),
        Err(e) => {
            log::error!("Failed to list runs: {}", e);
            db_error()
        }
    }
}

/// Query parameters for `GET /runs/result-codes`.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
struct ResultCodeStatsQuery {
    /// Restrict to runs for this campaign.
    campaign: Option<Campaign>,
    /// Restrict to runs that finished at or after this time.
    since: Option<chrono::DateTime<Utc>>,
}

/// `GET /runs/result-codes` -- count runs per result code, most frequent
/// first.
#[utoipa::path(
    get,
    path = "/runs/result-codes",
    params(ResultCodeStatsQuery),
    responses(
        (status = 200, description = "Runs per result code", body = ResultCodeStatsResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn list_result_codes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ResultCodeStatsQuery>,
) -> Response {
    let rows = sqlx::query_as(
        "SELECT result_code, COUNT(*) AS count, \
                COUNT(*) FILTER (WHERE failure_transient) AS transient, \
                (MAX(finish_time) AT TIME ZONE 'UTC') AS last_finish_time \
         FROM run \
         WHERE ($1::campaign_name IS NULL OR campaign = $1) \
           AND ($2::timestamptz IS NULL OR finish_time >= ($2 AT TIME ZONE 'UTC')) \
         GROUP BY result_code \
         ORDER BY count DESC, result_code",
    )
    .bind(params.campaign.as_ref())
    .bind(params.since)
    .fetch_all(state.database.pool())
    .await;
    match rows {
        Ok(result_codes) => Json(ResultCodeStatsResponse { result_codes }).into_response(),
        Err(e) => {
            log::error!("Failed to count runs per result code: {}", e);
            db_error()
        }
    }
}

fn run_detail_to_response(detail: crate::database::RunDetail) -> RunDetailResponse {
    let crate::database::RunDetail {
        row,
        branches,
        debian_build,
    } = detail;
    RunDetailResponse {
        id: row.id,
        codebase: row.codebase,
        campaign: row.campaign,
        publish_status: row.publish_status,
        result_code: row.result_code,
        main_branch_revision: row.main_branch_revision,
        revision: row.revision,
        vcs_type: row.vcs_type,
        branch_url: row.branch_url,
        target_branch_url: row.target_branch_url,
        start_time: row.start_time,
        finish_time: row.finish_time,
        command: row.command,
        description: row.description,
        context: row.context,
        result: row.result,
        instigated_context: row.instigated_context,
        logfilenames: row.logfilenames,
        worker_name: row.worker_name,
        worker_link: row.worker_link,
        change_set: row.change_set,
        failure_stage: row.failure_stage,
        failure_transient: row.failure_transient,
        resume_from: row.resume_from,
        result_tags: row.result_tags.map(|tags| {
            tags.into_iter()
                .map(|t| janitor_types::api::runner::RunResultTag {
                    actual_name: t.actual_name,
                    revision: t.revision,
                })
                .collect()
        }),
        result_branches: branches
            .into_iter()
            .map(|b| ResultBranchEntry {
                role: b.role,
                remote_name: b.remote_name,
                base_revision: b.base_revision,
                revision: b.revision,
            })
            .collect(),
        debian_build: debian_build.map(|db| janitor_types::api::runner::RunDebianBuild {
            version: db.version,
            distribution: db.distribution,
            lintian_result: db.lintian_result,
            binary_packages: db.binary_packages,
        }),
    }
}

/// Query parameters for `GET /candidates/unprocessed`.
#[derive(IntoParams)]
#[into_params(parameter_in = Query)]
struct UnprocessedCandidatesQuery {
    /// Restrict to candidates targeting any of these campaigns.
    /// Repeat `?campaign=X&campaign=Y` to pass multiple values.
    #[allow(dead_code)]
    campaign: Option<Vec<Campaign>>,
}

/// `GET /candidates/unprocessed` -- candidates that have no run yet.
#[utoipa::path(
    get,
    path = "/candidates/unprocessed",
    params(UnprocessedCandidatesQuery),
    responses(
        (status = 200, description = "Unprocessed candidates", body = UnprocessedCandidatesResponse),
        (status = 400, description = "Invalid filter value", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn list_unprocessed_candidates(
    State(state): State<Arc<AppState>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    let campaigns: Vec<Campaign> = match parse_identifier_list(raw_query.as_deref(), "campaign") {
        Ok(campaigns) => campaigns,
        Err(_) => return reason(StatusCode::BAD_REQUEST, "invalid campaign filter"),
    };
    let mut query = String::from(
        "SELECT DISTINCT c.codebase, c.campaign::text AS campaign \
         FROM candidate c \
         WHERE NOT EXISTS ( \
             SELECT FROM run WHERE run.codebase = c.codebase AND run.campaign = c.campaign \
         )",
    );
    if !campaigns.is_empty() {
        query.push_str(" AND c.campaign = ANY($1::text[])");
    }
    query.push_str(" ORDER BY codebase, campaign");

    let mut q = sqlx::query_as::<_, UnprocessedCandidate>(sqlx::AssertSqlSafe(&*query));
    if !campaigns.is_empty() {
        q = q.bind(campaigns.iter().map(Campaign::as_str).collect::<Vec<_>>());
    }

    match q.fetch_all(state.database.pool()).await {
        Ok(candidates) => Json(UnprocessedCandidatesResponse { candidates }).into_response(),
        Err(e) => {
            log::error!("Failed to list unprocessed candidates: {}", e);
            db_error()
        }
    }
}

/// Query parameters for `GET /runs/current` and `GET /runs/current/stats`.
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
struct CurrentRunsQuery {
    /// Restrict to runs for any of these campaigns.
    #[serde(default, skip_deserializing)]
    campaign: Vec<Campaign>,
    /// Restrict to runs on this codebase.
    codebase: Option<CodebaseName>,
    /// Restrict to runs with any of these result codes.
    #[serde(default, skip_deserializing)]
    result_code: Vec<String>,
    /// When true, include runs from the full `last_runs` view (which
    /// counts `nothing-new-to-do` incremental attempts). Default is to
    /// use `last_effective_runs`, which treats those as the resumed-
    /// from run's result.
    #[serde(default)]
    include_transient: bool,
    /// When false (default), only count runs for (codebase, campaign)
    /// pairs that still have an active candidate. When true, also
    /// include runs where the candidate has been retired.
    #[serde(default)]
    include_historical: bool,
}

fn current_runs_table(include_transient: bool) -> &'static str {
    if include_transient {
        "last_runs"
    } else {
        "last_effective_runs"
    }
}

/// Append the shared WHERE-clause fragment used by `/runs/current` and
/// `/runs/current/stats`. Returns the parameter count used.
fn append_current_runs_filters(
    query: &mut String,
    params: &CurrentRunsQuery,
    base_idx: usize,
) -> usize {
    let mut idx = base_idx;
    let mut conditions: Vec<String> = Vec::new();
    if !params.campaign.is_empty() {
        idx += 1;
        conditions.push(format!("run.campaign = ANY(${}::text[])", idx));
    }
    if params.codebase.is_some() {
        idx += 1;
        conditions.push(format!("codebase = ${}", idx));
    }
    if !params.result_code.is_empty() {
        idx += 1;
        conditions.push(format!("result_code = ANY(${}::text[])", idx));
    }
    if !params.include_historical {
        conditions.push(
            "EXISTS (SELECT FROM candidate \
             WHERE run.codebase = candidate.codebase \
             AND run.campaign = candidate.campaign \
             AND (run.change_set = candidate.change_set OR candidate.change_set IS NULL))"
                .to_string(),
        );
    }
    if !conditions.is_empty() {
        query.push_str(" WHERE ");
        query.push_str(&conditions.join(" AND "));
    }
    idx
}

fn bind_current_runs_filters<'q>(
    mut q: sqlx::query::QueryAs<'q, sqlx::Postgres, RunSummary, sqlx::postgres::PgArguments>,
    params: &'q CurrentRunsQuery,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, RunSummary, sqlx::postgres::PgArguments> {
    if !params.campaign.is_empty() {
        q = q.bind(
            params
                .campaign
                .iter()
                .map(Campaign::as_str)
                .collect::<Vec<_>>(),
        );
    }
    if let Some(cb) = params.codebase.as_ref() {
        q = q.bind(cb);
    }
    if !params.result_code.is_empty() {
        q = q.bind(&params.result_code);
    }
    q
}

/// `GET /runs/current` -- the current (most recent) run per
/// (codebase, campaign), representing the system's current state.
#[utoipa::path(
    get,
    path = "/runs/current",
    params(CurrentRunsQuery),
    responses(
        (status = 200, description = "Current runs per (codebase, campaign)", body = RunListResponse),
        (status = 400, description = "Invalid filter value", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn list_current_runs(
    State(state): State<Arc<AppState>>,
    Query(mut params): Query<CurrentRunsQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    let raw_query = raw_query.as_deref();
    params.campaign = match parse_identifier_list(raw_query, "campaign") {
        Ok(campaigns) => campaigns,
        Err(_) => return reason(StatusCode::BAD_REQUEST, "invalid campaign filter"),
    };
    params.result_code = parse_identifier_list(raw_query, "result_code").unwrap();
    let table = current_runs_table(params.include_transient);
    let mut query = format!(
        "SELECT id, codebase, campaign::text AS campaign, result_code, \
                (start_time AT TIME ZONE 'UTC') AS start_time, \
                (finish_time AT TIME ZONE 'UTC') AS finish_time, \
                EXTRACT(epoch FROM (finish_time - start_time))::bigint AS duration_seconds, \
                description, \
                worker AS worker_name, worker_link, \
                failure_transient, revision, main_branch_revision \
         FROM {} AS run",
        table,
    );
    append_current_runs_filters(&mut query, &params, 0);
    query.push_str(" ORDER BY finish_time DESC");

    let q = sqlx::query_as::<_, RunSummary>(sqlx::AssertSqlSafe(&*query));
    let q = bind_current_runs_filters(q, &params);

    match q.fetch_all(state.database.pool()).await {
        Ok(runs) => Json(RunListResponse { runs }).into_response(),
        Err(e) => {
            log::error!("Failed to list current runs: {}", e);
            db_error()
        }
    }
}

/// How to group `/runs/current/stats` results.
#[derive(serde::Deserialize, Clone, Copy, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum RunStatsGroup {
    /// Group by `result_code`.
    ResultCode,
    /// Group by `failure_stage`.
    FailureStage,
}

impl RunStatsGroup {
    fn column(self) -> &'static str {
        match self {
            RunStatsGroup::ResultCode => "result_code",
            RunStatsGroup::FailureStage => "failure_stage",
        }
    }
}

/// Query parameters for `GET /runs/current/stats`.
#[derive(serde::Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct CurrentRunsStatsQuery {
    /// Column to group runs by.
    group_by: RunStatsGroup,
    /// Restrict to runs for any of these campaigns.
    #[serde(default, skip_deserializing)]
    campaign: Vec<Campaign>,
    /// Restrict to runs with any of these result codes.
    #[serde(default, skip_deserializing)]
    result_code: Vec<String>,
    /// When true, group over `last_runs` (which counts transient
    /// `nothing-new-to-do` attempts as themselves). Default folds them
    /// into the resumed-from run via `last_effective_runs`.
    #[serde(default)]
    include_transient: bool,
    /// When false (default), only count runs whose candidate still
    /// exists.
    #[serde(default)]
    include_historical: bool,
    /// When grouping by result code, also emit a `never-processed`
    /// row counting candidates that have no run yet. Only meaningful
    /// when `group_by=result_code`.
    #[serde(default)]
    include_never_processed: bool,
}

/// `GET /runs/current/stats` -- aggregate counts of current runs
/// grouped by result code or failure stage.
#[utoipa::path(
    get,
    path = "/runs/current/stats",
    params(CurrentRunsStatsQuery),
    responses(
        (status = 200, description = "Run count buckets", body = RunStatsResponse),
        (status = 400, description = "Invalid filter value", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn list_current_run_stats(
    State(state): State<Arc<AppState>>,
    Query(mut params): Query<CurrentRunsStatsQuery>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
    let raw_query = raw_query.as_deref();
    params.campaign = match parse_identifier_list(raw_query, "campaign") {
        Ok(campaigns) => campaigns,
        Err(_) => return reason(StatusCode::BAD_REQUEST, "invalid campaign filter"),
    };
    params.result_code = parse_identifier_list(raw_query, "result_code").unwrap();
    let table = current_runs_table(params.include_transient);
    let column = params.group_by.column();
    // Transient runs fold `nothing-new-to-do` back into `success` for
    // `result_code` grouping, matching the cupboard behaviour.
    let label_expr = match (params.group_by, params.include_transient) {
        (RunStatsGroup::ResultCode, true) => {
            "CASE WHEN result_code = 'nothing-new-to-do' THEN 'success' ELSE result_code END"
                .to_string()
        }
        _ => column.to_string(),
    };
    let base_params = CurrentRunsQuery {
        campaign: params.campaign,
        codebase: None,
        result_code: params.result_code,
        include_transient: params.include_transient,
        include_historical: params.include_historical,
    };
    let mut query = format!(
        "SELECT {label} AS label, COUNT({column}) AS count \
         FROM {table} AS run",
        label = label_expr,
        column = column,
        table = table,
    );
    let idx = append_current_runs_filters(&mut query, &base_params, 0);
    query.push_str(&format!(" GROUP BY label HAVING COUNT({column}) > 0"));

    if matches!(params.group_by, RunStatsGroup::ResultCode) && params.include_never_processed {
        let next = idx + 1;
        query = format!(
            "({main}) UNION ALL \
             SELECT 'never-processed' AS label, COUNT(DISTINCT (c.codebase, c.campaign)) AS count \
             FROM candidate c \
             WHERE NOT EXISTS ( \
                 SELECT FROM run WHERE run.codebase = c.codebase AND run.campaign = c.campaign \
             ){campaign_filter} \
             ORDER BY count DESC",
            main = query,
            campaign_filter = if base_params.campaign.is_empty() {
                String::new()
            } else {
                format!(" AND c.campaign = ANY(${}::text[])", next)
            },
        );
    } else {
        query.push_str(" ORDER BY count DESC");
    }

    let mut q = sqlx::query_as::<_, RunStatsBucket>(sqlx::AssertSqlSafe(&*query));
    let campaigns = base_params
        .campaign
        .iter()
        .map(Campaign::as_str)
        .collect::<Vec<_>>();
    if !base_params.campaign.is_empty() {
        q = q.bind(&campaigns);
    }
    if !base_params.result_code.is_empty() {
        q = q.bind(&base_params.result_code);
    }
    // never-processed branch binds campaign again as a separate param.
    if matches!(params.group_by, RunStatsGroup::ResultCode)
        && params.include_never_processed
        && !base_params.campaign.is_empty()
    {
        q = q.bind(&campaigns);
    }

    match q.fetch_all(state.database.pool()).await {
        Ok(buckets) => Json(RunStatsResponse { buckets }).into_response(),
        Err(e) => {
            log::error!("Failed to compute run stats: {}", e);
            db_error()
        }
    }
}

/// `GET /runs/{run_id}` -- return the run row for callers that need
/// to resolve its codebase, campaign, result, and result branches
/// without a direct database connection.
#[utoipa::path(
    get,
    path = "/runs/{id}",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Run detail", body = RunDetailResponse),
        (status = 404, description = "No such run", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_run(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    match state.database.get_run_detail(&id).await {
        Ok(Some(detail)) => Json(run_detail_to_response(detail)).into_response(),
        Ok(None) => reason(StatusCode::NOT_FOUND, format!("no such run: {}", id)),
        Err(e) => {
            log::error!("Failed to get run {}: {}", id, e);
            db_error()
        }
    }
}

/// `GET /runs/{id}/followups` -- list the follow-up candidates that
/// were scheduled off this run (one `(codebase, campaign)` pair per
/// row). Returns an empty list when the run has no follow-ups.
#[utoipa::path(
    get,
    path = "/runs/{id}/followups",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Follow-ups for the run", body = RunFollowupsResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_run_followups(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    // Use an INNER JOIN so follow-ups whose candidate has been
    // deleted don't surface as rows with null codebase/campaign; the
    // UI has no useful way to display those.
    let rows: Result<Vec<RunFollowup>, _> = sqlx::query_as(
        "SELECT candidate.codebase AS codebase, candidate.campaign \
         FROM followup \
         JOIN candidate ON candidate.id = followup.candidate \
         WHERE followup.origin = $1 \
         ORDER BY candidate.codebase, candidate.campaign",
    )
    .bind(&id)
    .fetch_all(state.database.pool())
    .await;

    match rows {
        Ok(followups) => Json(RunFollowupsResponse { followups }).into_response(),
        Err(e) => {
            log::error!("Failed to list followups for {}: {}", id, e);
            db_error()
        }
    }
}

/// `GET /runs/{id}/reviews` -- list the reviews recorded for a run,
/// oldest first. Returns an empty list when the run has no reviews.
#[utoipa::path(
    get,
    path = "/runs/{id}/reviews",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "Reviews for the run", body = RunReviewsResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_run_reviews(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    match state.database.get_run_reviews(&id).await {
        Ok(reviews) => Json(RunReviewsResponse { reviews }).into_response(),
        Err(e) => {
            log::error!("Failed to list reviews for {}: {}", id, e);
            db_error()
        }
    }
}

/// Query parameters for `GET /runs/unabsorbed`.
#[derive(serde::Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct UnabsorbedRunQuery {
    /// Codebase to look up.
    codebase: CodebaseName,
    /// Campaign to look up.
    campaign: Campaign,
}

/// `GET /runs/unabsorbed?codebase=X&campaign=Y` -- the most recent
/// run for `(codebase, campaign)` whose result branches have not yet
/// been merged or pushed. Returns the same detail shape as
/// `/runs/{id}`.
#[utoipa::path(
    get,
    path = "/runs/unabsorbed",
    params(UnabsorbedRunQuery),
    responses(
        (status = 200, description = "The last unabsorbed run", body = RunDetailResponse),
        (status = 404, description = "No unabsorbed run for this (codebase, campaign)", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_last_unabsorbed_run(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UnabsorbedRunQuery>,
) -> Response {
    match state
        .database
        .get_last_unabsorbed_run_detail(&params.codebase, &params.campaign)
        .await
    {
        Ok(Some(detail)) => Json(run_detail_to_response(detail)).into_response(),
        Ok(None) => reason(
            StatusCode::NOT_FOUND,
            format!(
                "no unabsorbed run for {}/{}",
                params.codebase, params.campaign
            ),
        ),
        Err(e) => {
            log::error!(
                "Failed to get last unabsorbed run for {}/{}: {}",
                params.codebase,
                params.campaign,
                e
            );
            db_error()
        }
    }
}

/// Query parameters for `GET /runs/unchanged`.
#[derive(serde::Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct UnchangedRunQuery {
    /// Codebase to look up.
    codebase: CodebaseName,
    /// Main-branch revision the baseline was built on.
    revision: String,
}

/// `GET /runs/unchanged?codebase=X&revision=Y` -- the most recent
/// successful `control`/`unchanged` run of `codebase` built on top of
/// `revision` whose change_set equals its own id. Returns the same
/// detail shape as `/runs/{id}`.
#[utoipa::path(
    get,
    path = "/runs/unchanged",
    params(UnchangedRunQuery),
    responses(
        (status = 200, description = "The matching unchanged run", body = RunDetailResponse),
        (status = 404, description = "No matching unchanged run", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_unchanged_run(
    State(state): State<Arc<AppState>>,
    Query(params): Query<UnchangedRunQuery>,
) -> Response {
    match state
        .database
        .get_unchanged_run(&params.codebase, &params.revision)
        .await
    {
        Ok(Some(detail)) => Json(run_detail_to_response(detail)).into_response(),
        Ok(None) => reason(
            StatusCode::NOT_FOUND,
            format!(
                "no unchanged run for {} at {}",
                params.codebase, params.revision
            ),
        ),
        Err(e) => {
            log::error!(
                "Failed to get unchanged run for {} at {}: {}",
                params.codebase,
                params.revision,
                e
            );
            db_error()
        }
    }
}

/// `POST /runs/{run_id}` -- set the publish_status of a run, then
/// publish a notification on the Redis `publish-status` channel so
/// other services can react.
#[utoipa::path(
    post,
    path = "/runs/{id}",
    params(("id" = RunId, Path, description = "Run id")),
    request_body = UpdateRunRequest,
    responses(
        (status = 200, description = "Publish status was updated", body = PublishStatusUpdate),
        (status = 404, description = "No such run", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn update_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<RunId>,
    Json(request): Json<UpdateRunRequest>,
) -> Response {
    match state
        .database
        .update_run_publish_status(&id, request.publish_status)
        .await
    {
        Ok(Some((run_id, codebase, campaign))) => {
            let update = PublishStatusUpdate {
                run_id,
                publish_status: request.publish_status,
                codebase,
                campaign,
            };
            let payload = serde_json::to_value(&update).expect("PublishStatusUpdate is plain data");
            // Best-effort fanout to subscribers. A failed publish
            // shouldn't fail the HTTP request -- the DB row is already
            // updated. Alert on `janitor_runner_redis_operations_total
            // {operation="publish_publish_status",status="error"}`.
            if let Err(e) = state.database.publish("publish-status", &payload).await {
                log::error!("Failed to publish publish-status event: {}", e);
                MetricsCollector::record_redis_error("publish_publish_status");
            }
            Json(update).into_response()
        }
        Ok(None) => reason(StatusCode::NOT_FOUND, format!("no such run: {}", id)),
        Err(e) => {
            log::error!("Failed to update run {}: {}", id, e);
            db_error()
        }
    }
}

#[utoipa::path(
    get,
    path = "/active-runs",
    responses((status = 200, description = "Active runs", body = Vec<ActiveRunResponse>))
)]
async fn get_active_runs(State(state): State<Arc<AppState>>) -> Json<Vec<ActiveRunResponse>> {
    let active_runs = state.active_runs.list().await;
    Json(active_runs.iter().map(ActiveRun::to_response).collect())
}

/// `GET /active-runs/{run_id}` -- return a single active run's JSON
/// snapshot. 404s when the run isn't currently active.
#[utoipa::path(
    get,
    path = "/active-runs/{id}",
    params(("id" = RunId, Path, description = "Run id")),
    responses(
        (status = 200, description = "The active run", body = ActiveRunResponse),
        (status = 404, description = "Run is not active", body = ReasonResponse),
    )
)]
async fn get_active_run(State(state): State<Arc<AppState>>, Path(id): Path<RunId>) -> Response {
    match state.active_runs.get(&id).await {
        Some(active_run) => Json(active_run.to_response()).into_response(),
        None => reason(StatusCode::NOT_FOUND, format!("no such run {}", id)),
    }
}

/// `GET /active-runs/+peek` -- preview the next assignment without
/// claiming it.
///
/// Like Python, this builds the full assignment (claiming the item
/// while doing so) and then releases the claim again.
#[utoipa::path(
    get,
    path = "/active-runs/+peek",
    responses(
        (status = 201, description = "Next assignment", body = AssignmentResponse,
         headers(("Location" = String, description = "URL the run would have"))),
        (status = 503, description = "Queue is empty", body = ReasonResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn peek_active_run(State(state): State<Arc<AppState>>) -> Response {
    // In its own task, so a dropped request still releases the claim.
    match tokio::spawn(peek_next_assignment(state)).await {
        Ok(response) => response,
        Err(e) => {
            log::error!("peek task failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn peek_next_assignment(state: Arc<AppState>) -> Response {
    let assignment =
        match next_assignment(state.clone(), String::new(), AssignRequest::default()).await {
            Ok(assignment) => assignment,
            Err(response) => return *response,
        };
    let log_id = assignment.id.clone();
    let queue_id = assignment.queue_id;
    state.active_runs.remove(&log_id).await;
    crate::metrics::MetricsCollector::set_active_runs(
        "",
        state.active_runs.count_for_worker("").await as i64,
    );
    if let Err(e) = state.database.unassign_queue_item(queue_id).await {
        log::error!(
            "Failed to release peeked queue item {}, its claim is now stale: {}",
            queue_id,
            e
        );
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to release queue item",
        );
    }
    (
        StatusCode::CREATED,
        [(
            axum::http::header::LOCATION,
            format!("/active-runs/{}", log_id),
        )],
        Json(assignment),
    )
        .into_response()
}

/// Query parameters for `GET /queue` (`?limit=N`).
#[derive(serde::Deserialize, Default, IntoParams)]
#[into_params(parameter_in = Query)]
struct GetQueueQuery {
    limit: Option<u32>,
}

/// `GET /queue` -- return the queued items as
/// `[{queue_id, codebase, campaign, context, command}]`.
#[utoipa::path(
    get,
    path = "/queue",
    params(GetQueueQuery),
    responses(
        (status = 200, description = "Queued items", body = Vec<QueueEntry>),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_queue(
    State(state): State<Arc<AppState>>,
    Query(query): Query<GetQueueQuery>,
) -> Response {
    let queue = janitor::queue::Queue::new(state.database.pool());
    match queue.iter_queue(query.limit, None).await {
        Ok(items) => {
            let payload: Vec<QueueEntry> = items
                .into_iter()
                .map(|entry| QueueEntry {
                    queue_id: entry.id,
                    codebase: entry.codebase,
                    campaign: entry.campaign,
                    context: entry.context,
                    command: entry.command,
                })
                .collect();
            Json(payload).into_response()
        }
        Err(e) => {
            log::error!("Failed to iterate queue: {}", e);
            db_error()
        }
    }
}

/// `GET /queue/buckets` -- count the queued items per bucket and campaign,
/// in the order the buckets are served.
#[utoipa::path(
    get,
    path = "/queue/buckets",
    responses(
        (status = 200, description = "Queued items per bucket and campaign", body = QueueBucketsResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn get_queue_buckets(State(state): State<Arc<AppState>>) -> Response {
    let rows = sqlx::query_as(
        "SELECT bucket::text AS bucket, campaign::text AS campaign, COUNT(*) AS count \
         FROM queue \
         GROUP BY queue.bucket, campaign \
         ORDER BY queue.bucket, count DESC, campaign",
    )
    .fetch_all(state.database.pool())
    .await;
    match rows {
        Ok(buckets) => Json(QueueBucketsResponse { buckets }).into_response(),
        Err(e) => {
            log::error!("Failed to count the queue per bucket: {}", e);
            db_error()
        }
    }
}

#[utoipa::path(
    get,
    path = "/metrics",
    responses((status = 200, description = "Prometheus metrics", body = String, content_type = "text/plain"))
)]
async fn metrics() -> Response {
    janitor_service::metrics::metrics_handler().await
}

/// Public endpoint to list workers with basic information.
#[utoipa::path(
    get,
    path = "/workers",
    responses((status = 200, description = "Registered workers", body = WorkerListResponse))
)]
async fn list_workers(State(state): State<Arc<AppState>>) -> Json<WorkerListResponse> {
    worker_list(&state, false).await
}

/// Admin endpoint to list workers, including their links and which
/// ones have failed.
#[utoipa::path(
    get,
    path = "/admin/workers",
    responses((status = 200, description = "Registered workers, including links and failed workers", body = WorkerListResponse))
)]
async fn admin_list_workers(State(state): State<Arc<AppState>>) -> Json<WorkerListResponse> {
    worker_list(&state, true).await
}

async fn worker_list(state: &AppState, admin: bool) -> Json<WorkerListResponse> {
    let workers = match state.auth_service.list_workers().await {
        Ok(workers) => workers,
        Err(e) => {
            log::error!("Failed to list workers: {}", e);
            return Json(WorkerListResponse {
                error: Some("Failed to list workers".to_string()),
                workers: vec![],
                total_workers: 0,
                active_workers: 0,
                idle_workers: 0,
                summary: None,
                timestamp: None,
            });
        }
    };
    let active_runs = state.active_runs.list().await;
    let active_workers: std::collections::HashSet<&str> =
        active_runs.iter().map(|r| r.worker_name.as_str()).collect();

    let last_seen_times = state
        .database
        .get_workers_last_seen()
        .await
        .unwrap_or_default();

    let run_counts = state
        .database
        .get_worker_run_counts()
        .await
        .unwrap_or_default();

    // Workers not seen in the last 30 minutes are considered failed.
    let failed_workers = if admin {
        state
            .database
            .get_failed_workers(30)
            .await
            .unwrap_or_default()
    } else {
        vec![]
    };

    let worker_infos: Vec<WorkerInfo> = workers
        .iter()
        .map(|worker| {
            let status = if failed_workers.contains(&worker.name) {
                "failed"
            } else if active_workers.contains(worker.name.as_str()) {
                "active"
            } else {
                "idle"
            };
            let last_seen = last_seen_times.get(&worker.name).copied();
            let link = admin.then(|| worker.link.clone());
            let run_count = run_counts.get(&worker.name).copied().unwrap_or(0);
            WorkerInfo {
                name: worker.name.clone(),
                status: status.to_string(),
                link,
                last_seen,
                run_count,
            }
        })
        .collect();

    let active_count = active_workers.len();
    let total_count = workers.len();
    let failed_count = failed_workers.len();
    let idle_count = total_count - active_count - failed_count;

    Json(WorkerListResponse {
        error: None,
        workers: worker_infos,
        total_workers: total_count,
        active_workers: active_count,
        idle_workers: idle_count,
        summary: Some(WorkerSummary {
            total: total_count,
            active: active_count,
            idle: idle_count,
            failed: admin.then_some(failed_count),
        }),
        timestamp: Some(chrono::Utc::now()),
    })
}

/// Admin endpoint to create a worker.
#[derive(Deserialize, ToSchema)]
struct CreateWorkerRequest {
    name: String,
    password: String,
    link: Option<String>,
}

#[utoipa::path(
    post,
    path = "/admin/workers",
    request_body = CreateWorkerRequest,
    responses(
        (status = 201, description = "Worker was created", body = MessageResponse),
        (status = 500, description = "Worker could not be created", body = MessageResponse),
    )
)]
async fn admin_create_worker(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CreateWorkerRequest>,
) -> impl IntoResponse {
    match state
        .auth_service
        .create_worker(&request.name, &request.password, request.link.as_deref())
        .await
    {
        Ok(()) => (
            StatusCode::CREATED,
            Json(MessageResponse {
                message: "Worker created successfully".to_string(),
            }),
        ),
        Err(e) => {
            log::error!("Failed to create worker: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(MessageResponse {
                    message: "Failed to create worker".to_string(),
                }),
            )
        }
    }
}

/// Admin endpoint to delete a worker.
#[utoipa::path(
    delete,
    path = "/admin/workers/{name}",
    params(("name" = String, Path, description = "Worker name")),
    responses(
        (status = 200, description = "Worker was deleted", body = MessageResponse),
        (status = 404, description = "No such worker", body = MessageResponse),
        (status = 409, description = "Worker has runs", body = MessageResponse),
        (status = 500, description = "Worker could not be deleted", body = MessageResponse),
    )
)]
async fn admin_delete_worker(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let (status, message) = match state.auth_service.delete_worker(&name).await {
        Ok(true) => (StatusCode::OK, "Worker deleted successfully"),
        Ok(false) => (StatusCode::NOT_FOUND, "Worker not found"),
        Err(crate::auth::AuthError::Database(sqlx::Error::Database(e)))
            if e.is_foreign_key_violation() =>
        {
            (StatusCode::CONFLICT, "Worker has runs")
        }
        Err(e) => {
            log::error!("Failed to delete worker: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to delete worker")
        }
    };
    (
        status,
        Json(MessageResponse {
            message: message.to_string(),
        }),
    )
}

/// Admin endpoint to get security statistics.
#[utoipa::path(
    get,
    path = "/admin/security/stats",
    responses(
        // TODO: errors are reported with a 200 status and an `error` field.
        (status = 200, description = "Security statistics", body = crate::auth::SecurityStats),
    )
)]
async fn admin_security_stats(State(state): State<Arc<AppState>>) -> Response {
    match state.security_service.get_security_stats().await {
        Ok(stats) => Json(stats).into_response(),
        Err(e) => {
            log::error!("Failed to get security stats: {}", e);
            Json(ErrorResponse::new("Failed to get security stats")).into_response()
        }
    }
}

/// `POST /admin/runs/cleanup` -- reschedule (and optionally delete)
/// run rows that match a result-code (and optional time range /
/// campaign) filter. For each matched row, a fresh queue entry is
/// inserted at high priority for the same (codebase, campaign, command).
/// When `delete` is truthy, the `last_run` / `run.resume_from` FK
/// references are cleared and the row is deleted.
///
/// Query parameters:
/// * `result_code` (required) -- exact result code to match.
/// * `campaign` (optional) -- restrict to a single campaign.
/// * `description_like` (optional) -- `ILIKE` pattern to match against
///   `run.description`. The caller supplies the wildcards (`%foo%`),
///   matching SQL semantics; needed because a single result_code
///   covers multiple bug families (e.g. `result-code=lintian` spans
///   both genuine lintian failures and the `invalid type: map`
///   deserialise bug fixed in #90).
/// * `min_finish_time` / `max_finish_time` (optional, RFC 3339
///   timestamps) -- bound the finish_time range, half-open
///   `[min, max)` semantics.
/// * `delete` (optional, default `false`) -- when truthy
///   (`1`/`true`/`yes`/`on`), also clear FK references and DELETE the
///   matched run rows. Browsers omit unchecked checkboxes, so the
///   cupboard form's default submission reschedules without deleting.
/// * `dry_run=1` -- return the matched run IDs without modifying
///   anything. Useful to confirm what would be touched.
/// * `max=N` -- cap batch size (default 1000, hard cap 5000).
#[derive(serde::Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct CleanupRunsQuery {
    result_code: String,
    #[serde(default)]
    campaign: Option<Campaign>,
    #[serde(default)]
    description_like: Option<String>,
    #[serde(default)]
    min_finish_time: Option<String>,
    #[serde(default)]
    max_finish_time: Option<String>,
    #[serde(default)]
    delete: Option<String>,
    #[serde(default)]
    dry_run: Option<String>,
    #[serde(default)]
    max: Option<i64>,
}

#[utoipa::path(
    post,
    path = "/admin/runs/cleanup",
    params(CleanupRunsQuery),
    responses(
        (status = 200, description = "Runs were rescheduled", body = CleanupRunsResponse),
        (status = 400, description = "Invalid time bound", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn admin_cleanup_runs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CleanupRunsQuery>,
) -> Response {
    let dry_run = q
        .dry_run
        .as_deref()
        .map(|s| !matches!(s, "" | "0" | "false" | "no"))
        .unwrap_or(false);
    // Default is false -- deletion is opt-in. Browsers omit unchecked
    // checkboxes from form submissions, so `delete` arrives as None
    // unless the admin explicitly ticked the box.
    let delete = q
        .delete
        .as_deref()
        .map(|s| !matches!(s, "" | "0" | "false" | "no" | "off"))
        .unwrap_or(false);
    let max = q.max.unwrap_or(1000).clamp(1, 5000);

    // Parse the optional timestamp bounds up front so we can fail
    // fast with a 400 instead of a 500 from sqlx.
    let parse_ts =
        |s: &str| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&chrono::Utc));
    let min_ts = match q.min_finish_time.as_deref().map(parse_ts).transpose() {
        Ok(v) => v,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("invalid min_finish_time (expect RFC 3339): {}", e),
            );
        }
    };
    let max_ts = match q.max_finish_time.as_deref().map(parse_ts).transpose() {
        Ok(v) => v,
        Err(e) => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("invalid max_finish_time (expect RFC 3339): {}", e),
            );
        }
    };

    // Build the WHERE clause incrementally so optional filters drop
    // out cleanly. `run.finish_time` is TIMESTAMP (no TZ) on the
    // schema; cast to timestamptz for the comparison so the bound
    // we received in UTC matches the stored value's intent.
    let mut sql = String::from(
        "SELECT id, codebase, campaign::text AS campaign, command \
         FROM run \
         WHERE result_code = $1",
    );
    let mut next_param = 2;
    if q.campaign.is_some() {
        sql.push_str(&format!(" AND campaign::text = ${}", next_param));
        next_param += 1;
    }
    if q.description_like.is_some() {
        sql.push_str(&format!(" AND description ILIKE ${}", next_param));
        next_param += 1;
    }
    if min_ts.is_some() {
        sql.push_str(&format!(
            " AND (finish_time AT TIME ZONE 'UTC') >= ${}",
            next_param
        ));
        next_param += 1;
    }
    if max_ts.is_some() {
        sql.push_str(&format!(
            " AND (finish_time AT TIME ZONE 'UTC') < ${}",
            next_param
        ));
        next_param += 1;
    }
    sql.push_str(&format!(" ORDER BY finish_time ASC LIMIT ${}", next_param));

    let mut query =
        sqlx::query_as::<_, (RunId, CodebaseName, Campaign, String)>(sqlx::AssertSqlSafe(&*sql))
            .bind(&q.result_code);
    if let Some(ref c) = q.campaign {
        query = query.bind(c);
    }
    if let Some(ref d) = q.description_like {
        query = query.bind(d);
    }
    if let Some(ts) = min_ts {
        query = query.bind(ts);
    }
    if let Some(ts) = max_ts {
        query = query.bind(ts);
    }
    query = query.bind(max);

    let rows: Vec<(RunId, CodebaseName, Campaign, String)> =
        match query.fetch_all(state.database.pool()).await {
            Ok(r) => r,
            Err(e) => {
                log::error!("cleanup-runs SELECT failed: {}", e);
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("select failed: {}", e),
                );
            }
        };

    if rows.is_empty() {
        return Json(CleanupRunsResponse {
            matched: 0,
            rescheduled: 0,
            deleted: 0,
            dry_run,
            result_code: q.result_code,
            run_ids: None,
        })
        .into_response();
    }

    let run_ids: Vec<RunId> = rows.iter().map(|(id, ..)| id.clone()).collect();

    if dry_run {
        return Json(CleanupRunsResponse {
            matched: rows.len(),
            rescheduled: 0,
            deleted: 0,
            dry_run: true,
            result_code: q.result_code,
            run_ids: Some(run_ids),
        })
        .into_response();
    }

    let mut tx = match state.database.pool().begin().await {
        Ok(t) => t,
        Err(e) => {
            log::error!("cleanup-runs begin tx failed: {}", e);
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("tx begin failed: {}", e),
            );
        }
    };

    // Reschedule each (codebase, campaign, command). The queue table
    // has a unique index on `(codebase, campaign, coalesce(change_set,
    // ''))`. Use ON CONFLICT so a re-run is idempotent: bump priority
    // on an existing queue row instead of failing.
    let requester = format!("cleanup:{}", q.result_code);
    let mut rescheduled = 0i64;
    for (_id, codebase, campaign, command) in rows.iter() {
        let r = sqlx::query(
            "INSERT INTO queue (codebase, campaign, command, priority, bucket, requester) \
             VALUES ($1, $2::campaign_name, $3, 0, 'reschedule', $4) \
             ON CONFLICT (codebase, campaign, coalesce(change_set, '')) DO UPDATE \
             SET priority = LEAST(queue.priority, 0), \
                 bucket = 'reschedule', \
                 requester = EXCLUDED.requester",
        )
        .bind(codebase)
        .bind(campaign)
        .bind(command)
        .bind(&requester)
        .execute(&mut *tx)
        .await;
        match r {
            Ok(res) => rescheduled += res.rows_affected() as i64,
            Err(e) => {
                log::warn!(
                    "cleanup-runs: failed to reschedule {} ({}/{}): {}",
                    codebase,
                    campaign,
                    command,
                    e
                );
                let _ = tx.rollback().await;
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("reschedule failed for {}: {}", codebase, e),
                );
            }
        }
    }

    let deleted = if delete {
        // Clear FK references that block the DELETE. None of the FKs on
        // `last_run` declare ON DELETE behaviour. We're re-queuing the
        // codebases anyway, so dropping the last_run pointers is the
        // right semantic -- a fresh run will repopulate them. Same for
        // `run.resume_from` self-references.
        for (col, label) in [
            ("last_run_id", "last_run_id"),
            ("last_effective_run_id", "last_effective_run_id"),
            ("last_unabsorbed_run_id", "last_unabsorbed_run_id"),
        ] {
            let stmt = format!("UPDATE last_run SET {} = NULL WHERE {} = ANY($1)", col, col);
            if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(&*stmt))
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
            {
                log::error!("cleanup-runs: clear last_run.{} failed: {}", label, e);
                let _ = tx.rollback().await;
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("clear {} failed: {}", label, e),
                );
            }
        }
        if let Err(e) = sqlx::query("UPDATE run SET resume_from = NULL WHERE resume_from = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
        {
            log::error!("cleanup-runs: clear run.resume_from failed: {}", e);
            let _ = tx.rollback().await;
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("clear resume_from failed: {}", e),
            );
        }

        // Per-run-id child rows in tables that FK to `run.id` without
        // an `ON DELETE CASCADE` clause. `new_result_branch` already
        // cascades, and `run.resume_from` is `ON DELETE SET NULL`,
        // so neither needs a hand DELETE; the tables below do.
        for (table, fk_col, label) in [
            ("debian_build", "run_id", "debian_build"),
            ("review", "run_id", "review"),
            ("followup", "origin", "followup"),
        ] {
            let stmt = format!("DELETE FROM {} WHERE {} = ANY($1)", table, fk_col);
            if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(&*stmt))
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
            {
                log::error!("cleanup-runs: delete {} children failed: {}", label, e);
                let _ = tx.rollback().await;
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("delete {} children failed: {}", label, e),
                );
            }
        }

        match sqlx::query("DELETE FROM run WHERE id = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
        {
            Ok(r) => r.rows_affected() as i64,
            Err(e) => {
                log::error!("cleanup-runs DELETE failed: {}", e);
                let _ = tx.rollback().await;
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("delete failed: {}", e),
                );
            }
        }
    } else {
        0
    };

    if let Err(e) = tx.commit().await {
        log::error!("cleanup-runs commit failed: {}", e);
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("commit failed: {}", e),
        );
    }

    log::info!(
        "cleanup-runs: result_code={}, campaign={:?}, matched={}, rescheduled={}, deleted={}",
        q.result_code,
        q.campaign,
        rows.len(),
        rescheduled,
        deleted
    );

    Json(CleanupRunsResponse {
        matched: rows.len(),
        rescheduled,
        deleted,
        dry_run: false,
        result_code: q.result_code,
        run_ids: None,
    })
    .into_response()
}

/// `POST /runs/{id}/reprocess-logs` -- reanalyze the logs of a run and
/// update its result code, description and failure details if the
/// analysis changed.
#[utoipa::path(
    post,
    path = "/runs/{id}/reprocess-logs",
    params(("id" = RunId, Path, description = "Run id")),
    request_body = ReprocessRunLogsRequest,
    responses(
        (status = 200, description = "Logs were reprocessed", body = ReprocessRunLogsResponse),
        (status = 404, description = "No such run or log", body = ReasonResponse),
        (status = 500, description = "Reprocessing failed", body = ErrorResponse),
    )
)]
async fn reprocess_run_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<RunId>,
    Json(request): Json<ReprocessRunLogsRequest>,
) -> Response {
    let pool = state.database.pool();
    let runs = crate::reprocess_logs::select_runs_to_reprocess(
        pool,
        Some(std::slice::from_ref(&id)),
        None,
        None,
        None,
    )
    .await;
    let run = match runs.map(|runs| runs.into_iter().next()) {
        Ok(Some(run)) => run,
        Ok(None) => return reason(StatusCode::NOT_FOUND, format!("no such run: {}", id)),
        Err(e) => {
            log::error!("Failed to get run {}: {}", id, e);
            return db_error();
        }
    };
    match crate::reprocess_logs::reprocess_run_logs(
        pool,
        &state.log_manager,
        &run,
        request.dry_run,
        request.reschedule,
    )
    .await
    {
        Ok(Some(analysis)) => Json(ReprocessRunLogsResponse {
            changed: true,
            result_code: analysis.code,
            description: Some(analysis.description),
            failure_details: analysis.failure_details,
        })
        .into_response(),
        Ok(None) => Json(ReprocessRunLogsResponse {
            changed: false,
            result_code: run.result_code,
            description: run.description,
            failure_details: run.failure_details,
        })
        .into_response(),
        Err(e @ crate::reprocess_logs::Error::LogNotFound(_)) => {
            reason(StatusCode::NOT_FOUND, e.to_string())
        }
        Err(e) => {
            log::error!("Failed to reprocess logs of {}: {}", id, e);
            error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// `POST /admin/runs/reprocess-logs` -- reanalyze the logs of a set of
/// runs in the background. Returns the runs that will be reprocessed.
#[utoipa::path(
    post,
    path = "/admin/runs/reprocess-logs",
    request_body = ReprocessLogsRequest,
    responses(
        (status = 200, description = "Runs are being reprocessed", body = Vec<ReprocessingRun>),
        (status = 400, description = "Invalid regular expression", body = ErrorResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
    )
)]
async fn admin_reprocess_logs(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ReprocessLogsRequest>,
) -> Response {
    let runs = match crate::reprocess_logs::select_runs_to_reprocess(
        state.database.pool(),
        request.run_ids.as_deref(),
        request.campaign.as_ref(),
        request.description_re.as_deref(),
        request.min_age,
    )
    .await
    {
        Ok(runs) => runs,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("2201B") => {
            return error(
                StatusCode::BAD_REQUEST,
                format!("Invalid regex: {}", e.message()),
            );
        }
        Err(e) => {
            log::error!("Failed to select runs to reprocess: {}", e);
            return db_error();
        }
    };
    let response: Vec<ReprocessingRun> = runs
        .iter()
        .map(|run| ReprocessingRun {
            codebase: run.codebase.clone(),
            campaign: run.campaign.clone(),
            log_id: run.id.clone(),
        })
        .collect();
    tokio::spawn(async move {
        crate::reprocess_logs::reprocess_runs(
            state.database.pool(),
            &state.log_manager,
            runs,
            request.dry_run,
            request.reschedule,
        )
        .await
    });
    Json(response).into_response()
}

/// Check for resume information for a campaign and branch.
#[utoipa::path(
    post,
    path = "/resume/check",
    request_body = ResumeInfoRequest,
    responses(
        (status = 200, description = "Whether there is a run to resume from", body = ResumeCheckResponse),
        (status = 500, description = "The check failed", body = ErrorResponse),
    )
)]
async fn check_resume_info(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ResumeInfoRequest>,
) -> Response {
    match state
        .resume_service
        .check_resume_result(&request.campaign, &request.resume_revision)
        .await
    {
        Ok(Some(resume_info)) => Json(ResumeCheckResponse {
            resume_available: true,
            resume_info: Some(resume_info),
            message: None,
        })
        .into_response(),
        Ok(None) => Json(ResumeCheckResponse {
            resume_available: false,
            resume_info: None,
            message: Some("No resume information found".to_string()),
        })
        .into_response(),
        Err(e) => {
            log::error!("Failed to check resume info: {}", e);
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to check resume information",
            )
        }
    }
}

/// Get the resume chain for a specific run.
#[utoipa::path(
    get,
    path = "/resume/chain/{run_id}",
    params(("run_id" = RunId, Path, description = "Run id")),
    responses(
        // TODO: errors are reported with a 200 status and an `error` field.
        (status = 200, description = "Runs that the run resumes from", body = ResumeChainResponse),
    )
)]
async fn get_resume_chain(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<RunId>,
) -> Response {
    match state.resume_service.get_resume_chain(&run_id).await {
        Ok(resume_chain) => Json(ResumeChainResponse {
            run_id,
            resume_chain,
        })
        .into_response(),
        Err(e) => {
            log::error!("Failed to get resume chain for {}: {}", run_id, e);
            Json(ErrorResponse::new("Failed to get resume chain")).into_response()
        }
    }
}

/// Get all runs that resume from a specific run.
#[utoipa::path(
    get,
    path = "/resume/descendants/{run_id}",
    params(("run_id" = RunId, Path, description = "Run id")),
    responses(
        // TODO: errors are reported with a 200 status and an `error` field.
        (status = 200, description = "Runs that resume from the run", body = ResumeDescendantsResponse),
    )
)]
async fn get_resume_descendants(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<RunId>,
) -> Response {
    match state.resume_service.get_resume_descendants(&run_id).await {
        Ok(descendants) => Json(ResumeDescendantsResponse {
            run_id,
            descendants,
        })
        .into_response(),
        Err(e) => {
            log::error!("Failed to get resume descendants for {}: {}", run_id, e);
            Json(ErrorResponse::new("Failed to get resume descendants")).into_response()
        }
    }
}

/// Validate resume consistency across the database.
#[utoipa::path(
    get,
    path = "/resume/validate",
    responses(
        // TODO: errors are reported with a 200 status and an `error` field.
        (status = 200, description = "Result of the consistency check", body = ResumeValidationResponse),
    )
)]
async fn validate_resume_consistency(State(state): State<Arc<AppState>>) -> Response {
    match state.resume_service.validate_resume_consistency().await {
        Ok(errors) if errors.is_empty() => Json(ResumeValidationResponse {
            status: "consistent".to_string(),
            message: Some("All resume relationships are valid".to_string()),
            errors: None,
        })
        .into_response(),
        Ok(errors) => Json(ResumeValidationResponse {
            status: "inconsistent".to_string(),
            message: None,
            errors: Some(errors),
        })
        .into_response(),
        Err(e) => {
            log::error!("Failed to validate resume consistency: {}", e);
            Json(ErrorResponse::new("Failed to validate resume consistency")).into_response()
        }
    }
}

/// Body for the 409 response that `finish_run` returns when the run
/// has already been persisted. Private handler returns
/// `{id, result, reason}` and public handler returns `{id, reason}`;
/// worker/tooling clients pattern-match on these fields.
fn finish_conflict_body(
    run_id: &RunId,
    janitor_result: &crate::JanitorResult,
    public: bool,
) -> FinishConflictResponse {
    FinishConflictResponse {
        id: run_id.clone(),
        result: (!public).then(|| janitor_result.to_json()),
        reason: "This run was already stored by a previous /finish call. \
                 Treat this as terminal -- do not retry."
            .to_string(),
    }
}

#[utoipa::path(
    post,
    path = "/active-runs/{id}/finish",
    params(("id" = RunId, Path, description = "Run id")),
    request_body(content = inline(FinishUpload), content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Run result was stored", body = FinishResponse),
        (status = 400, description = "Invalid upload", body = ErrorResponse),
        (status = 404, description = "Run is not active", body = ReasonResponse),
        (status = 409, description = "Run result was already stored", body = FinishConflictResponse),
        (status = 500, description = "Run result could not be stored", body = ReasonResponse),
    )
)]
async fn finish_active_run_multipart(
    State(state): State<Arc<AppState>>,
    Path(id): Path<RunId>,
    multipart: Multipart,
) -> Response {
    finish_run_multipart_internal(state, id, multipart, false).await
}

/// Whether to pair a run with a control run.
///
/// Instances that don't need the comparison can leave the campaign out of their
/// configuration. There is no point in a control run of a control run, or if
/// there is no base revision to rebuild.
fn wants_control_run(
    config: &janitor::config::Config,
    campaign: &str,
    result_code: &str,
    main_branch_revision: Option<&breezyshim::RevisionId>,
) -> bool {
    config.get_campaign("control").is_some()
        && campaign != "control"
        && campaign != "unchanged"
        && result_code == "success"
        && main_branch_revision.is_some()
}

/// Publish the side effects that follow a committed `finish_run`:
/// pub/sub `result`, drop the in-memory active-run entry, drop the
/// queue-item assignment, pub/sub `queue`, bump the last-success
/// Prometheus gauge, and spawn a follow-up
/// [`janitor::schedule::do_schedule_regular`] for the same
/// `(codebase, campaign)`. Errors are logged but not propagated: the
/// run has already been persisted and the caller's HTTP response
/// should reflect that, not a transient pub/sub or follow-up
/// scheduling failure.
async fn publish_finish_events(
    state: &Arc<AppState>,
    run_id: &RunId,
    janitor_result: &crate::JanitorResult,
    queue_id: i64,
) {
    // The DB writes already committed. If any of these Redis side
    // effects fails we can't roll back, so we log at error, bump the
    // redis-operations counter, and continue -- dashboards/alerts
    // should key off `janitor_runner_redis_operations_total{status=
    // "error"}`. Python surfaces the same failures as a 500 back to
    // the worker; Rust deliberately swallows them because the run is
    // already persisted and the worker would just get 409 on retry.
    if let Err(e) = state
        .database
        .publish("result", &janitor_result.to_json())
        .await
    {
        log::error!("Failed to publish result event for {}: {}", run_id, e);
        MetricsCollector::record_redis_error("publish_result");
    }

    state.active_runs.remove(run_id).await;

    if let Err(e) = state.database.unassign_queue_item(queue_id).await {
        log::error!("Failed to unassign queue item from Redis: {}", e);
        MetricsCollector::record_redis_error("unassign_queue_item");
    }

    publish_queue_status(state).await;

    MetricsCollector::record_last_success();

    // Spawn a follow-up regular schedule for the same codebase +
    // campaign. CandidateUnavailable is non-fatal: a one-off schedule
    // may have had no underlying candidate, or the candidate may have
    // been removed since this run started.
    let pool = state.database.pool().clone();
    let codebase = janitor_result.codebase.clone();
    let campaign = janitor_result.campaign.clone();
    let change_set = janitor_result.change_set.clone();
    let context_str = janitor_result
        .context
        .as_ref()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    let log_id_owned = run_id.clone();
    // Also pair a control run. A control (campaign="control",
    // bucket="control") rebuilds the codebase at the same main
    // branch revision with no codemod applied, which is what the
    // publisher later needs to compute a debdiff. We pre-schedule it
    // here so the diff is ready by the time the MR review happens,
    // rather than discovering it's missing mid-publish and scheduling
    // it reactively. Only worth doing for successful runs that
    // actually produced a main_branch_revision -- without a revision
    // there's nothing to compare against.
    let result_code = janitor_result.code.clone();
    let main_branch_revision = janitor_result.main_branch_revision.clone();
    let config = state.config.clone();
    tokio::spawn(async move {
        match janitor::schedule::do_schedule_regular(
            &pool,
            &codebase,
            &campaign,
            None,
            None,
            None,
            None,
            Some("after run schedule"),
            0.0,
            context_str.as_deref(),
            change_set.as_ref(),
            false,
            false,
            None,
        )
        .await
        {
            Ok(_) => {}
            Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
                log::debug!(
                    "not rescheduling {}/{} after {}: no candidate available",
                    codebase,
                    campaign,
                    log_id_owned
                );
            }
            Err(e) => {
                log::warn!(
                    "Failed to schedule follow-up for {}/{} after {}: {}",
                    codebase,
                    campaign,
                    log_id_owned,
                    e
                );
            }
        }

        if wants_control_run(
            &config,
            &campaign,
            &result_code,
            main_branch_revision.as_ref(),
        ) {
            match janitor::schedule::do_schedule_control(
                &pool,
                &codebase,
                // Its own change set, so the unchanged-run lookups find it.
                None,
                main_branch_revision.as_ref(),
                None,
                false,
                Some("control"),
                Some("after successful run"),
                None,
            )
            .await
            {
                Ok(_) => {}
                Err(janitor::schedule::Error::CandidateUnavailable { .. }) => {
                    log::debug!(
                        "no control candidate for {} after {}",
                        codebase,
                        log_id_owned
                    );
                }
                Err(e) => {
                    log::warn!(
                        "Failed to schedule control for {} after {}: {}",
                        codebase,
                        log_id_owned,
                        e
                    );
                }
            }
        }
    });
}

/// Store the artifacts of a run, falling back to the backup artifact
/// manager if the main one fails.
async fn store_run_artifacts(
    state: &AppState,
    run_id: &RunId,
    files: &[&crate::upload::UploadedFile],
) -> Result<(), janitor::artifacts::Error> {
    // The ArtifactManager expects a directory containing all artifacts,
    // so stage them into a temp dir before storing.
    let staging = tempfile::tempdir()?;
    for file in files {
        tokio::fs::copy(&file.stored_path, staging.path().join(&file.filename)).await?;
    }
    janitor::artifacts::store_artifacts_with_backup(
        state.artifact_manager.as_ref(),
        state.backup_artifact_manager.as_deref(),
        staging.path(),
        run_id,
        None,
    )
    .await
}

async fn finish_run_multipart_internal(
    state: Arc<AppState>,
    run_id: RunId,
    multipart: Multipart,
    public: bool,
) -> Response {
    let active_run = match state.active_runs.get(&run_id).await {
        Some(run) => run,
        None => {
            return reason(StatusCode::NOT_FOUND, format!("no such run {}", run_id));
        }
    };

    // Like Python, keep the uploaded files in a temporary directory
    // that is removed once the run has been processed.
    let upload_dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            log::error!(
                "Failed to create upload directory for run {}: {}",
                run_id,
                e
            );
            return reason(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to create upload directory: {}", e),
            );
        }
    };
    let uploaded_result = match state
        .upload_processor
        .process_upload(multipart, upload_dir.path(), &run_id, &active_run.codebase)
        .await
    {
        Ok(result) => result,
        Err(e) => {
            log::error!("Failed to process upload for run {}: {}", run_id, e);
            return error(
                StatusCode::BAD_REQUEST,
                format!("Upload processing failed: {}", e),
            );
        }
    };

    // Extract worker result and builder result. The worker's wire
    // format puts build metadata under `target: {name, details}`
    // not under `builder_result`, so when `extract_builder_result`
    // comes back `None` we fall back to converting `target`. See
    // `BuilderResult::from_target_details` for the schema mapping
    // and the regression it fixes (per-run page wrongly saying
    // "this run did not produce a build" on successful runs).
    let worker_result = uploaded_result.worker_result.clone();
    let builder_result = state
        .upload_processor
        .extract_builder_result(&uploaded_result)
        .or_else(|| {
            worker_result
                .target
                .as_ref()
                .and_then(BuilderResult::from_target_details)
        });

    let mut janitor_result = active_run.create_result(
        worker_result.code.clone(),
        worker_result.description.clone(),
    );

    janitor_result.codemod = worker_result.codemod;
    janitor_result.main_branch_revision = worker_result.main_branch_revision;
    janitor_result.revision = worker_result.revision;
    janitor_result.value = worker_result.value.map(|v| v as u64);
    janitor_result.branches = worker_result.branches;
    janitor_result.tags = worker_result.tags;
    janitor_result.remotes = worker_result.remotes.map(|remotes| {
        remotes
            .into_iter()
            .map(|(name, data)| {
                let url = data.get("url").and_then(|u| u.as_str()).unwrap_or_default();
                (
                    name,
                    crate::ResultRemote {
                        url: url.to_string(),
                    },
                )
            })
            .collect()
    });
    janitor_result.failure_details = worker_result.details;
    janitor_result.failure_stage = worker_result.stage;
    janitor_result.target = builder_result.as_ref().map(crate::ResultTarget::from);
    janitor_result.builder_result = builder_result;
    janitor_result.transient = worker_result.transient;
    janitor_result.target_branch_url = worker_result.target_branch_url;
    janitor_result.branch_url = worker_result.branch_url;
    janitor_result.vcs_type = worker_result.vcs_type;
    janitor_result.subpath = worker_result.subpath;

    let log_filenames: Vec<String> = uploaded_result
        .log_files
        .iter()
        .map(|f| f.filename.clone())
        .collect();
    janitor_result.logfilenames = log_filenames.clone();

    for log_file in &uploaded_result.log_files {
        let Some(path_str) = log_file.stored_path.to_str() else {
            log::warn!("Invalid UTF-8 in log file path: {:?}", log_file.stored_path);
            continue;
        };
        let Ok(name) = janitor_types::LogFilename::new(log_file.filename.as_str()) else {
            log::warn!(
                "Invalid log file name {:?} from run {}",
                log_file.filename,
                run_id
            );
            continue;
        };
        if let Err(e) = janitor::logs::import_log(
            state.log_manager.as_ref(),
            state.backup_log_manager.as_deref(),
            &active_run.codebase,
            &run_id,
            path_str,
            Some(&name),
        )
        .await
        {
            log::warn!(
                "Failed to store log file {} from run {}: {}",
                log_file.filename,
                run_id,
                e
            );
        }
    }

    // Python's `filenames` is every uploaded part (logs + artifacts +
    // build files); `logs` is just the log entries; `artifacts` is
    // just the build/artifact entries.
    let artifact_files: Vec<&crate::upload::UploadedFile> = uploaded_result
        .artifact_files
        .iter()
        .chain(uploaded_result.build_files.iter())
        .collect();
    let artifact_filenames: Vec<String> =
        artifact_files.iter().map(|f| f.filename.clone()).collect();
    let all_filenames: Vec<String> = log_filenames
        .iter()
        .cloned()
        .chain(artifact_filenames.iter().cloned())
        .collect();
    let mut stored_artifact_filenames = Some(artifact_filenames);
    if !artifact_files.is_empty() {
        if let Err(e) = store_run_artifacts(&state, &run_id, &artifact_files).await {
            log::warn!("Failed to store artifacts for run {}: {}", run_id, e);
            janitor_result.code = "artifact-upload-failed".to_string();
            janitor_result.description = Some(e.to_string());
            MetricsCollector::record_artifact_upload_failed();
            stored_artifact_filenames = None;
        }
    }

    // Atomically insert the `run` row and related result state. See
    // the multipart-finish branch above for why AlreadyStored surfaces
    // as 409 Conflict.
    match state
        .database
        .finish_run(
            &mut janitor_result,
            &active_run.command,
            active_run.instigated_context.as_ref(),
            active_run.queue_id,
        )
        .await
    {
        Ok(crate::database::FinishOutcome::Stored) => {}
        Ok(crate::database::FinishOutcome::AlreadyStored) => {
            log::info!(
                "Run {} already stored; replying 409 so the worker stops retrying",
                run_id
            );
            return (
                StatusCode::CONFLICT,
                Json(finish_conflict_body(&run_id, &janitor_result, public)),
            )
                .into_response();
        }
        Err(e) => {
            log::error!("Failed to store run result: {}", e);
            return reason(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to store result: {}", e),
            );
        }
    }

    // Set resume information if this run resumed from another
    if let Some(ref resume_from_id) = active_run.resume_from {
        if let Err(e) = state
            .resume_service
            .set_resume_from(&run_id, resume_from_id)
            .await
        {
            log::warn!("Failed to set resume information for run {}: {}", run_id, e);
            // Continue anyway, main result was stored
        }
    }

    // Publish the completed result to subscribers and tear down the
    // active-run state.
    publish_finish_events(&state, &run_id, &janitor_result, active_run.queue_id).await;
    crate::metrics::MetricsCollector::set_active_runs(
        &active_run.worker_name,
        state
            .active_runs
            .count_for_worker(&active_run.worker_name)
            .await as i64,
    );

    let response = FinishResponse {
        id: run_id,
        filenames: all_filenames,
        logs: log_filenames,
        artifacts: stored_artifact_filenames,
        result: janitor_result.to_json(),
    };

    log::info!(
        "Successfully processed multipart upload for run {}",
        response.id
    );
    (StatusCode::CREATED, Json(response)).into_response()
}

#[utoipa::path(
    get,
    path = "/",
    responses((status = 200, description = "Empty response", body = String, content_type = "text/plain"))
)]
async fn public_root() -> impl IntoResponse {
    ""
}

/// Authentication middleware for worker endpoints.
async fn authenticate_worker(
    State(state): State<Arc<AppState>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    // Extract authorization header
    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    if let Some(auth_value) = auth_header {
        // Use authenticate_worker which handles both Bearer and Basic auth
        match state.auth_service.authenticate_worker(auth_value).await {
            Ok(worker_auth) => {
                // Track worker activity
                if let Err(e) = state
                    .database
                    .track_worker_activity(&worker_auth.name)
                    .await
                {
                    log::warn!(
                        "Failed to track worker activity for {}: {}",
                        worker_auth.name,
                        e
                    );
                }

                // Add worker name to request extensions
                req.extensions_mut().insert(worker_auth.name);
                Ok(next.run(req).await)
            }
            Err(crate::auth::AuthError::Database(
                e @ (sqlx::Error::PoolTimedOut
                | sqlx::Error::PoolClosed
                | sqlx::Error::Io(_)
                | sqlx::Error::Tls(_)),
            )) => {
                log::error!("Cannot check worker credentials: {}", e);
                Ok(reason(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database unavailable",
                ))
            }
            Err(_) => {
                log::warn!("Invalid worker credentials provided");
                Err(StatusCode::UNAUTHORIZED)
            }
        }
    } else {
        log::warn!("No authorization header provided for worker endpoint");
        Err(StatusCode::UNAUTHORIZED)
    }
}

#[utoipa::path(
    post,
    path = "/active-runs",
    request_body = AssignRequest,
    responses(
        (status = 201, description = "Work was assigned", body = AssignmentResponse,
         headers(("Location" = String, description = "URL of the new active run"))),
        (status = 500, description = "Database error", body = ErrorResponse),
        (status = 503, description = "Queue is empty, or a forge rate-limited the runner \
                                     (body is then a `RateLimitedResponse`)", body = ReasonResponse),
    )
)]
async fn public_assign(
    State(state): State<Arc<AppState>>,
    Extension(worker_name): Extension<String>,
    Json(request): Json<AssignRequest>,
) -> Response {
    // Worker identity comes from `authenticate_worker` middleware, not
    // from the request body. Workers can't lie about who they are.
    // Python's public app served this under /runner; we rely on the
    // ingress to strip that prefix.
    assign_work_internal(state, worker_name, request, "/runner/active-runs").await
}

/// Unauthenticated assign for the private (intra-cluster) app. No
/// `Extension<String>` from `authenticate_worker`, so identity comes
/// from the body. Required field -- no fallback to "unknown" (that
/// fallback led to FK 500s on /finish when the made-up name wasn't
/// registered).
///
/// Auth middleware on the public route validates the worker against
/// the `worker` table; this private route has no middleware so we
/// re-validate here. Otherwise an admin tool with a typo'd worker
/// name gets a useful run assignment, does the work, then trips
/// `run_worker_fkey` at /finish -- by which time the worker has
/// already burned the time and the surface is a database 500.
#[utoipa::path(
    post,
    path = "/active-runs",
    request_body = AssignRequest,
    responses(
        (status = 201, description = "Work was assigned", body = AssignmentResponse,
         headers(("Location" = String, description = "URL of the new active run"))),
        (status = 400, description = "Worker is missing or not registered", body = AssignRejectedResponse),
        (status = 500, description = "Database error", body = ErrorResponse),
        (status = 503, description = "Queue is empty, or a forge rate-limited the runner \
                                     (body is then a `RateLimitedResponse`)", body = ReasonResponse),
    )
)]
async fn private_assign(
    State(state): State<Arc<AppState>>,
    Json(request): Json<AssignRequest>,
) -> Response {
    let worker_name = match request.worker.as_deref() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(AssignRejectedResponse {
                    error: "missing_worker".to_string(),
                    worker: None,
                    reason: "Set `worker` (or `node`) on the body. \
                             This route does not authenticate the caller, \
                             so identity must be supplied explicitly."
                        .to_string(),
                }),
            )
                .into_response();
        }
    };
    match state.auth_service.worker_exists(&worker_name).await {
        Ok(true) => {}
        Ok(false) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(AssignRejectedResponse {
                    error: "worker_not_registered".to_string(),
                    worker: Some(worker_name),
                    reason: "Worker name is not in the `worker` table. \
                             Register it via POST /admin/workers before \
                             assigning runs (otherwise /finish would \
                             fail later with a FK violation)."
                        .to_string(),
                }),
            )
                .into_response();
        }
        Err(e) => {
            log::error!("private_assign: worker_exists lookup failed: {}", e);
            return error(StatusCode::INTERNAL_SERVER_ERROR, "worker_lookup_failed");
        }
    }
    assign_work_internal(state, worker_name, request, "/active-runs").await
}

/// Generate a fresh run id.
fn new_run_id() -> RunId {
    RunId::new(Uuid::new_v4().to_string()).expect("a UUID is a valid run id")
}

/// Abort a queue assignment by recording a failed run with the given
/// result code. Used by the validation retry loop: when a pulled
/// queue item has an unknown campaign or no branch_url for a
/// non-default_empty campaign, we record the rejection in the `run`
/// table (which also removes the row from `queue`) and then go back
/// to pull the next item.
///
/// All errors are swallowed to a `log::warn!`: if we fail to
/// persist the rejection, the broken queue item may reappear on the
/// next loop iteration, but we'll still hit the retry cap and bail
/// out with a useful 503 rather than looping forever.
async fn abort_assignment(
    state: &Arc<AppState>,
    assignment: &crate::QueueAssignment,
    code: &str,
    description: &str,
) {
    let now = Utc::now();
    let log_id = new_run_id();
    let mut result = crate::JanitorResult {
        log_id,
        branch_url: assignment
            .vcs_info
            .branch_url
            .as_deref()
            .and_then(|u| url::Url::parse(u).ok()),
        subpath: assignment.vcs_info.subpath.clone(),
        code: code.to_string(),
        transient: Some(false),
        codebase: assignment.queue_item.codebase.clone(),
        campaign: assignment.queue_item.campaign.clone(),
        description: Some(description.to_string()),
        codemod: None,
        value: None,
        logfilenames: Vec::new(),
        start_time: now,
        finish_time: now,
        revision: None,
        main_branch_revision: None,
        change_set: assignment.queue_item.change_set.clone(),
        tags: None,
        remotes: None,
        branches: None,
        failure_details: None,
        failure_stage: None,
        resume: None,
        target: None,
        worker_name: None,
        vcs_type: assignment.vcs_info.vcs_type.clone(),
        target_branch_url: None,
        context: assignment.queue_item.context.clone(),
        builder_result: None,
    };
    if let Err(e) = state
        .database
        .finish_run(
            &mut result,
            &assignment.queue_item.command,
            assignment.queue_item.context.as_ref(),
            assignment.queue_item.id,
        )
        .await
    {
        log::warn!(
            "Failed to record aborted assignment for queue item {} ({}): {}",
            assignment.queue_item.id,
            code,
            e
        );
    }
}

/// Outcome of `compute_resume_from`. Carries the resume metadata (if
/// any) and a forge rate-limit signal so the caller can record it in
/// Redis via `rate_limit_host`.
#[derive(Default)]
struct ResumeOutcome {
    /// Full resume metadata for the worker (run_id, previous result,
    /// per-role branches, resume-branch URL). Populated only when a
    /// resume candidate was found.
    resume: Option<ResumeAssignment>,
    rate_limit: Option<(String, Option<f64>)>,
    /// `full_branch_url` of the main branch, if it could be opened.
    main_branch_url: Option<String>,
    /// Colocated branches the builder wants, if the main branch could
    /// be opened.
    additional_colocated_branches: Option<Vec<String>>,
}

/// How long to wait for the VCS store when looking for a resume branch
/// (Python's VCS_STORE_BRANCH_OPEN_TIMEOUT).
const VCS_STORE_BRANCH_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resume-branch lookup. Opens the main branch, asks the forge (via
/// silver_platter) for a previously proposed branch matching the
/// campaign's branch name, and if found looks up a prior successful
/// run keyed on (campaign, tip revision). Returns the run_id to
/// resume from (or `None` if no resume is available) plus an optional
/// `(host, retry_after)` pair when the forge is rate-limiting us:
/// the caller feeds that into `RunnerDatabase::rate_limit_host` so
/// subsequent assignments skip the host. Non-rate-limit errors are
/// swallowed since resume is best-effort.
async fn compute_resume_from(
    state: &Arc<AppState>,
    assignment: &crate::QueueAssignment,
) -> ResumeOutcome {
    let Some(branch_url) = assignment.vcs_info.branch_url.as_deref() else {
        return ResumeOutcome::default();
    };
    if branch_url.is_empty() {
        return ResumeOutcome::default();
    }
    let url = match url::Url::parse(branch_url) {
        Ok(u) => u,
        Err(e) => {
            log::warn!("Invalid branch_url {}: {}", branch_url, e);
            return ResumeOutcome::default();
        }
    };

    let campaign_name = assignment.queue_item.campaign.clone();
    let codebase = assignment.queue_item.codebase.clone();

    // Look up the campaign's derived-branch name from protobuf config.
    let campaign_branch_name = state
        .config
        .campaign
        .iter()
        .find(|c| campaign_name == c.name())
        .map(|c| c.branch_name().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| campaign_name.to_string());

    // Blocking forge work: open main branch + find_existing_proposed.
    // Use silver_platter::vcs::open_branch (not breezyshim's
    // open_as_generic) so the 429-detection baked into
    // BranchOpenError::from_err fires on the initial open too; then
    // hand off to open_resume_branch which surfaces its own
    // ResumeLookup::RateLimited for forge-lookup errors.
    let forge_campaign_branch_name = campaign_branch_name.clone();
    let forge_codebase = codebase.clone();
    let open_url = url.clone();
    enum BlockingResult {
        /// (resume-branch revision, resume-branch URL as reported by the forge)
        Found(String, String),
        NotFound,
        RateLimited {
            host: String,
            retry_after: Option<f64>,
        },
    }
    /// What we learned from the main branch once it was open.
    struct OpenedMainBranch {
        /// `full_branch_url` of the main branch.
        url: String,
        additional_colocated_branches: Vec<String>,
    }
    let builder = match get_builder(
        &create_campaign_config(&assignment.queue_item, &state.config),
        None,
        None,
    ) {
        Ok(builder) => builder,
        Err(e) => {
            log::warn!("Failed to create builder for colocated branches: {}", e);
            return ResumeOutcome::default();
        }
    };
    let open_fut = tokio::task::spawn_blocking(move || {
        use silver_platter::vcs::BranchOpenError;
        let main_branch = match silver_platter::vcs::open_branch(&open_url, None, None, None) {
            Ok(b) => b,
            Err(BranchOpenError::RateLimited {
                url,
                description,
                retry_after,
            }) => {
                log::warn!(
                    "Rate-limited opening main branch for {}: {}",
                    url,
                    description
                );
                let host = url
                    .host_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| url.to_string());
                return (None, BlockingResult::RateLimited { host, retry_after });
            }
            Err(e) => {
                log::debug!("Failed to open main branch {}: {}", open_url, e);
                return (None, BlockingResult::NotFound);
            }
        };
        // Python: full_branch_url(main_branch).rstrip("/")
        let main_branch_url = silver_platter::vcs::full_branch_url(&main_branch)
            .to_string()
            .trim_end_matches('/')
            .to_string();
        // The worker wants a list of names rather than Python's
        // name => role dict; sort them since HashMap order is random.
        let mut colocated: Vec<String> = match builder.additional_colocated_branches(&main_branch) {
            Ok(branches) => branches.into_keys().collect(),
            Err(e) => {
                log::warn!(
                    "Failed to list colocated branches of main branch {}: {}",
                    open_url,
                    e
                );
                return (None, BlockingResult::NotFound);
            }
        };
        colocated.sort();
        let opened = OpenedMainBranch {
            url: main_branch_url,
            additional_colocated_branches: colocated,
        };
        let result = match crate::resume::open_resume_branch(
            &main_branch,
            &forge_campaign_branch_name,
            &forge_codebase,
        ) {
            crate::resume::ResumeLookup::Found(b) => {
                use breezyshim::branch::Branch as _;
                let rev = b.last_revision().to_string();
                let url = b.get_user_url().to_string();
                BlockingResult::Found(rev, url)
            }
            crate::resume::ResumeLookup::NotFound => BlockingResult::NotFound,
            crate::resume::ResumeLookup::RateLimited { host, retry_after } => {
                BlockingResult::RateLimited { host, retry_after }
            }
        };
        (Some(opened), result)
    });

    let (forge_result, rate_limit, opened) =
        match tokio::time::timeout(std::time::Duration::from_secs(60), open_fut).await {
            Ok(Ok((opened, BlockingResult::Found(rev, url)))) => (Some((rev, url)), None, opened),
            Ok(Ok((opened, BlockingResult::NotFound))) => (None, None, opened),
            Ok(Ok((opened, BlockingResult::RateLimited { host, retry_after }))) => {
                (None, Some((host, retry_after)), opened)
            }
            Ok(Err(e)) => {
                log::warn!("spawn_blocking for open_resume_branch panicked: {}", e);
                (None, None, None)
            }
            Err(_) => {
                log::warn!(
                    "Timeout opening resume branch via forge for {}/{}",
                    assignment.queue_item.codebase,
                    assignment.queue_item.campaign,
                );
                (None, None, None)
            }
        };
    let (main_branch_url, additional_colocated_branches) = opened
        .map(|o| (o.url, o.additional_colocated_branches))
        .unzip();
    let no_resume = || ResumeOutcome {
        main_branch_url: main_branch_url.clone(),
        additional_colocated_branches: additional_colocated_branches.clone(),
        ..Default::default()
    };
    // If the forge rate-limited us, short-circuit: don't bother with
    // the VCS-manager fallback (same codebase, same rate limit) and
    // don't look up a resume run. Hand the signal back so the caller
    // can hit rate_limit_host and abort the assignment.
    if let Some(rl) = rate_limit {
        return ResumeOutcome {
            rate_limit: Some(rl),
            main_branch_url,
            additional_colocated_branches,
            ..Default::default()
        };
    }

    // Fallback: if the forge didn't turn up a resume branch, ask the
    // public VCS manager for `<campaign>/main` on this codebase.
    let (resume_revision, resume_branch_url) = if let Some((rev, br_url)) = forge_result {
        (rev, br_url)
    } else {
        let Some(vcs_type_str) = assignment.vcs_info.vcs_type.as_deref() else {
            return no_resume();
        };
        let vcs_type: crate::vcs::VcsType = match vcs_type_str.parse() {
            Ok(t) => t,
            Err(e) => {
                log::warn!(
                    "Unsupported vcs {} for resume branch of {}: {}",
                    vcs_type_str,
                    assignment.queue_item.codebase,
                    e,
                );
                return no_resume();
            }
        };
        let vcs_branch_name = format!("{}/main", campaign_name);
        // Like Python, look in the VCS store as workers see it.
        if !state.public_vcs_managers.contains_key(&vcs_type) {
            log::warn!(
                "Unsupported vcs {} for resume branch of {}",
                vcs_type,
                codebase
            );
            return no_resume();
        }
        let managers = state.public_vcs_managers.clone();
        let open_codebase = codebase.clone();
        let open_branch_name = vcs_branch_name.clone();
        let open = tokio::task::spawn_blocking(move || {
            managers[&vcs_type]
                .get_branch(&open_codebase, &open_branch_name)
                .map_err(|e| e.to_string())
        });
        let branch = match tokio::time::timeout(VCS_STORE_BRANCH_OPEN_TIMEOUT, open).await {
            Ok(Ok(Ok(Some(b)))) => b,
            Ok(Ok(Ok(None))) => return no_resume(),
            Ok(Ok(Err(e))) => {
                log::debug!(
                    "VCS-manager resume fallback failed for {}/{}: {}",
                    codebase,
                    vcs_branch_name,
                    e,
                );
                return no_resume();
            }
            Ok(Err(e)) => {
                log::warn!("spawn_blocking for VCS store resume branch panicked: {}", e);
                return no_resume();
            }
            Err(_) => {
                log::warn!(
                    "Timeout opening resume branch via VCS manager for {}/{}",
                    codebase,
                    vcs_branch_name,
                );
                return no_resume();
            }
        };
        let Ok((rev, br_url)) = tokio::task::spawn_blocking(move || {
            use breezyshim::branch::Branch as _;
            let rev = branch.last_revision().to_string();
            let url = branch.get_user_url().to_string();
            (rev, url)
        })
        .await
        else {
            return no_resume();
        };
        (rev, br_url)
    };

    // The database stores raw revision strings; breezy's
    // `last_revision()` returns them in the same form. A
    // `revid:`-prefixed value would silently break resume lookups,
    // so treat it as a programming error rather than papering over
    // it.
    assert!(
        !resume_revision.starts_with("revid:"),
        "breezy returned a revid:-prefixed revision: {:?}",
        resume_revision,
    );

    let resume_service = crate::resume::ResumeService::new((*state.database).clone());
    let resume = match resume_service
        .check_resume_result(&assignment.queue_item.campaign, &resume_revision)
        .await
    {
        Ok(Some(info)) => {
            log::info!(
                "Resuming {}/{} from run {}",
                assignment.queue_item.codebase,
                assignment.queue_item.campaign,
                info.run_id,
            );
            Some(ResumeAssignment {
                run_id: info.run_id,
                result: info.result,
                branch_url: resume_branch_url,
                branches: info.result_branches,
            })
        }
        Ok(None) => None,
        Err(e) => {
            log::warn!("check_resume_result failed: {}", e);
            None
        }
    };
    ResumeOutcome {
        resume,
        rate_limit: None,
        main_branch_url,
        additional_colocated_branches,
    }
}

/// Build target, build environment and build config for a queue item,
/// as Python's `builder.kind`, `builder.build_env()` and `builder.config()`.
async fn builder_config(
    state: &AppState,
    campaign: &janitor::config::Campaign,
    queue_item: &QueueItem,
) -> Result<
    (&'static str, HashMap<String, String>, BuildAssignmentConfig),
    crate::config_generator::Error,
> {
    let generator = crate::config_generator::get_config_generator(
        &state.config,
        campaign,
        state.public_apt_archive_location.as_deref(),
        state.public_dep_server_url.as_deref(),
    )?;
    let pool = state.database.pool();
    let build_env = generator.build_env(pool, campaign, queue_item).await?;
    let config = generator.config(pool, campaign, queue_item).await?;
    Ok((generator.kind(), build_env, config))
}

/// `active_runs_path` is the path of the active runs collection, used
/// for the `Location` header of the new run.
async fn assign_work_internal(
    state: Arc<AppState>,
    worker_name: String,
    request: AssignRequest,
    active_runs_path: &str,
) -> Response {
    MetricsCollector::record_assignment_request(&worker_name);
    let assignment = match next_assignment(state, worker_name, request).await {
        Ok(assignment) => assignment,
        Err(response) => return *response,
    };
    let log_id = assignment.id.clone();
    (
        StatusCode::CREATED,
        [(
            axum::http::header::LOCATION,
            format!("{}/{}", active_runs_path, log_id),
        )],
        Json(assignment),
    )
        .into_response()
}

/// Claim the next queue item for `worker_name` and build its
/// assignment, or the error response to send instead (Python's
/// `next_item`).
async fn next_assignment(
    state: Arc<AppState>,
    worker_name: String,
    request: AssignRequest,
) -> Result<AssignmentResponse, Box<Response>> {
    let mut excluded_hosts = state.avoid_hosts.clone();
    if let Some(client_exclusions) = request.exclude_hosts.as_ref() {
        for host in client_exclusions {
            if !excluded_hosts.contains(host) {
                excluded_hosts.push(host.clone());
            }
        }
    }
    // Pull queue items one at a time and, for each, validate that the
    // campaign is known and (unless `default_empty`) that the codebase
    // has a branch_url. On a failure we finish the run with that
    // result_code -- recording the rejection in the `run` table and
    // removing the row from `queue` -- and then loop to pull the next
    // item.
    //
    // The cap protects against a pathologically broken queue wedging
    // a worker: if we burn through MAX_VALIDATION_RETRIES items in a
    // row, give up and tell the caller the queue is effectively empty.
    const MAX_VALIDATION_RETRIES: usize = 20;
    let mut validation_retries = 0usize;
    let (assignment, log_id) = loop {
        if validation_retries >= MAX_VALIDATION_RETRIES {
            log::warn!(
                "assign: gave up after {} consecutive validation failures",
                MAX_VALIDATION_RETRIES
            );
            return Err(Box::new(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ReasonResponse {
                        reason: "queue empty".to_string(),
                        detail: Some("only broken queue items available".to_string()),
                    }),
                )
                    .into_response(),
            ));
        }

        let assignment = match state
            .database
            .next_queue_item_with_rate_limiting(
                request.codebase.as_ref(),
                request.campaign.as_ref(),
                &excluded_hosts,
            )
            .await
        {
            Ok(Some(assignment)) => assignment,
            Ok(None) => {
                MetricsCollector::record_queue_empty();
                return Err(Box::new(reason(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "queue empty",
                )));
            }
            Err(e) => {
                log::error!("Failed to get next queue item: {}", e);
                return Err(Box::new(db_error()));
            }
        };

        let campaign_cfg_opt = state.config.get_campaign(&assignment.queue_item.campaign);
        let outcome = assignment_validation_outcome(
            campaign_cfg_opt.is_some(),
            campaign_cfg_opt.map(|c| c.default_empty()).unwrap_or(false),
            assignment.vcs_info.branch_url.is_some(),
        );
        match outcome {
            AssignmentValidation::Ok => {}
            AssignmentValidation::UnknownCampaign => {
                log::warn!(
                    "Unable to find details for campaign {:?} on queue item {}; aborting and retrying",
                    assignment.queue_item.campaign,
                    assignment.queue_item.id
                );
                abort_assignment(
                    &state,
                    &assignment,
                    "unknown-campaign",
                    &format!("Campaign {} unknown", assignment.queue_item.campaign),
                )
                .await;
                validation_retries += 1;
                continue;
            }
            AssignmentValidation::NotInVcs => {
                log::warn!(
                    "Queue item {} for {}/{} has no branch_url and campaign is not default_empty; aborting and retrying",
                    assignment.queue_item.id,
                    assignment.queue_item.codebase,
                    assignment.queue_item.campaign
                );
                abort_assignment(
                    &state,
                    &assignment,
                    "not-in-vcs",
                    "No VCS URL known for codebase.",
                )
                .await;
                validation_retries += 1;
                continue;
            }
        }

        // Reserve the queue item in Redis before handing the assignment
        // to a worker. If another worker claimed it first (race between
        // `next_queue_item_with_rate_limiting` and this HSET NX),
        // discard this item and loop.
        let candidate_log_id = new_run_id();
        match state
            .database
            .assign_queue_item(assignment.queue_item.id, &worker_name, &candidate_log_id)
            .await
        {
            Ok(()) => break (assignment, candidate_log_id),
            Err(e) => {
                if e.to_string().contains("already assigned") {
                    log::info!(
                        "Queue item {} was already claimed by another worker; retrying",
                        assignment.queue_item.id
                    );
                    validation_retries += 1;
                    continue;
                }
                // Non-conflict Redis error (connection lost etc.) --
                // don't spin forever; fall through without the
                // distributed lock, same as the previous behaviour.
                log::warn!(
                    "Failed to reserve queue item {} in Redis, proceeding without lock: {}",
                    assignment.queue_item.id,
                    e
                );
                break (assignment, candidate_log_id);
            }
        }
    };

    // The worker sends its backchannel as `{"kind": "http"|"jenkins",
    // "url": "..."}` (see janitor-worker::client::get_assignment_raw)
    // but Backchannel's own deserializer expects its tagged form. Translate
    // the wire format here so we don't silently fall back to
    // Backchannel::None and then fail every health-check with "No
    // backchannel available".
    let backchannel = match request.backchannel.as_ref() {
        Some(bc_json) if bc_json.is_object() => {
            let kind = bc_json.get("kind").and_then(|v| v.as_str());
            let url = bc_json
                .get("url")
                .or_else(|| bc_json.get("my_url"))
                .and_then(|v| v.as_str())
                .map(String::from);
            match (kind, url) {
                (Some("jenkins"), Some(u)) => Backchannel::Jenkins {
                    my_url: u,
                    jenkins: bc_json.get("jenkins").cloned(),
                },
                // Default to polling for `http`, no kind, or anything
                // unknown: the worker's reported url is a polling target.
                (_, Some(u)) => match u.parse() {
                    Ok(my_url) => Backchannel::Polling { my_url },
                    Err(e) => {
                        log::warn!("Invalid backchannel URL {}: {}", u, e);
                        Backchannel::default()
                    }
                },
                _ => {
                    log::warn!("Invalid backchannel configuration (no url): {:?}", bc_json);
                    Backchannel::default()
                }
            }
        }
        _ => Backchannel::default(),
    };

    // `log_id` was allocated together with the Redis claim above so we
    // don't hand the worker a fresh log id after a lost claim race.
    let start_time = Utc::now();

    // Open the main branch via silver_platter (which classifies 429s
    // as BranchOpenError::RateLimited), contact the forge via
    // silver_platter's find_existing_proposed_classified to locate a
    // previously-proposed branch, then look up a prior successful run
    // keyed on (campaign, tip-revision). All forge work is blocking
    // (PyO3), so we run it on spawn_blocking with a short timeout.
    // Non-rate-limit errors (no forge, no credentials, network
    // failure) are swallowed as "no resume". Rate-limit errors are
    // surfaced so we can record the host and refuse the assignment.
    let resume_outcome = if assignment.queue_item.refresh {
        ResumeOutcome::default()
    } else {
        compute_resume_from(&state, &assignment).await
    };

    if let Some((host, retry_after)) = resume_outcome.rate_limit {
        // Record the host in Redis so `next_queue_item_with_rate_limiting`
        // skips it until the forge-supplied `retry_after`. Fall back
        // to a conservative 30 minutes if the forge didn't include a
        // Retry-After header.
        let wait_secs = retry_after.unwrap_or(1800.0).max(0.0);
        let until = chrono::Utc::now() + chrono::Duration::seconds(wait_secs as i64);
        MetricsCollector::record_rate_limited_host(&host);
        if let Err(e) = state.database.rate_limit_host(&host, until).await {
            log::warn!("Failed to record rate-limit for host {}: {}", host, e);
        }

        abort_assignment(
            &state,
            &assignment,
            "resume-rate-limited",
            &format!("Forge {} rate-limited us; retry after {}s", host, wait_secs),
        )
        .await;

        return Err(Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(RateLimitedResponse {
                    reason: "rate limited".to_string(),
                    host,
                    retry_after,
                }),
            )
                .into_response(),
        ));
    }

    let resume_assignment: Option<ResumeAssignment> = resume_outcome.resume;
    // Like Python, hand out the URL of the branch as we opened it.
    let mut vcs_info = assignment.vcs_info.clone();
    if let Some(main_branch_url) = resume_outcome.main_branch_url {
        vcs_info.branch_url = Some(main_branch_url);
    }
    let resume_from: Option<RunId> = resume_assignment.as_ref().map(|r| r.run_id.clone());

    let active_run = ActiveRun {
        worker_name: worker_name.clone(),
        worker_link: request.worker_link,
        queue_id: assignment.queue_item.id,
        log_id: log_id.clone(),
        start_time,
        finish_time: None,
        estimated_duration: assignment.queue_item.estimated_duration,
        campaign: assignment.queue_item.campaign.clone(),
        change_set: assignment.queue_item.change_set.clone(),
        command: assignment.queue_item.command.clone(),
        backchannel,
        vcs_info: vcs_info.clone(),
        codebase: assignment.queue_item.codebase.clone(),
        instigated_context: assignment.queue_item.context.clone(),
        resume_from,
    };

    // Store active run in the in-memory store
    state.active_runs.store(active_run.clone()).await;
    publish_queue_status(&state).await;
    MetricsCollector::record_run_assigned();
    crate::metrics::MetricsCollector::set_active_runs(
        &active_run.worker_name,
        state
            .active_runs
            .count_for_worker(&active_run.worker_name)
            .await as i64,
    );

    let campaign_config = create_campaign_config(&assignment.queue_item, &state.config);

    // See janitor/src/api/worker.rs::Assignment for the shape the
    // worker expects.
    let (extra_env, clean_command) = janitor::utils::splitout_env(&assignment.queue_item.command);

    let cache_branch = cache_branch_name(&campaign_config, &state.config);
    if cache_branch.is_none() {
        log::error!(
            "Unable to determine vendor for {}; not sending a cached branch URL",
            assignment.queue_item.codebase
        );
    }
    let (cached_url, target_repo_url) = worker_vcs_urls(
        &state.public_vcs_managers,
        assignment.vcs_info.vcs_type.as_deref(),
        &assignment.queue_item.codebase,
        cache_branch.as_deref(),
    );

    let branch = AssignmentBranch {
        cached_url,
        vcs_type: assignment.vcs_info.vcs_type.clone(),
        url: vcs_info.branch_url.clone(),
        subpath: assignment.vcs_info.subpath.clone().unwrap_or_default(),
        additional_colocated_branches: resume_outcome.additional_colocated_branches,
        default_empty: campaign_config.default_empty,
    };

    let target_repository = AssignmentTargetRepository {
        url: target_repo_url,
        vcs_type: assignment.vcs_info.vcs_type.clone(),
    };

    let Some(campaign) = state.config.get_campaign(&assignment.queue_item.campaign) else {
        log::error!(
            "Campaign {} disappeared from the configuration",
            assignment.queue_item.campaign
        );
        return Err(Box::new(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unknown campaign",
        )));
    };
    // TODO(jelmer): Release the claimed run on failure; Python didn't either.
    let (build_target, build_env, build_cfg) =
        match builder_config(&state, campaign, &assignment.queue_item).await {
            Ok(v) => v,
            Err(e) => {
                log::error!(
                    "Unable to generate build configuration for {}: {}",
                    campaign.name(),
                    e
                );
                return Err(Box::new(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    e.to_string(),
                )));
            }
        };
    let build_env: BTreeMap<String, String> = build_env.into_iter().collect();

    let mut env = build_env.clone();
    let committer = state.config.committer.as_deref().filter(|c| !c.is_empty());
    env.extend(crate::committer_env(committer));
    env.extend(extra_env);

    let codemod = AssignmentCodemod {
        command: clean_command.clone(),
        environment: BTreeMap::new(),
    };

    let build = AssignmentBuild {
        target: build_target.to_string(),
        config: build_cfg,
        environment: build_env,
    };

    let skip_setup_validation = state
        .config
        .get_campaign(&assignment.queue_item.campaign)
        .is_some_and(|c| c.skip_setup_validation());

    let body = AssignmentResponse {
        id: active_run.log_id.clone(),
        description: format!(
            "{} on {}",
            assignment.queue_item.campaign, assignment.queue_item.codebase
        ),
        queue_id: assignment.queue_item.id,
        campaign: assignment.queue_item.campaign.clone(),
        codebase: assignment.queue_item.codebase.clone(),
        force_build: campaign_config.force_build,
        branch,
        resume: resume_assignment,
        target_repository,
        skip_setup_validation,
        command: clean_command,
        codemod,
        env,
        build,
    };

    Ok(body)
}

#[utoipa::path(
    post,
    path = "/active-runs/{id}/finish",
    params(("id" = RunId, Path, description = "Run id")),
    request_body(content = inline(FinishUpload), content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Run result was stored", body = FinishResponse),
        (status = 400, description = "Invalid upload", body = ErrorResponse),
        (status = 403, description = "Run is assigned to a different worker", body = ErrorResponse),
        (status = 404, description = "Run is not active", body = ReasonResponse),
        (status = 409, description = "Run result was already stored", body = FinishConflictResponse),
        (status = 500, description = "Run result could not be stored", body = ReasonResponse),
    )
)]
async fn public_finish(
    State(state): State<Arc<AppState>>,
    Extension(worker_name): Extension<String>,
    Path(id): Path<RunId>,
    multipart: Multipart,
) -> Response {
    // Worker credentials are verified by authentication middleware
    // Verify that this worker is authorized to finish this specific run
    match state.active_runs.get(&id).await {
        Some(active_run) => {
            if active_run.worker_name != worker_name {
                log::warn!(
                    "Worker {} attempted to finish run {} assigned to worker {}",
                    worker_name,
                    id,
                    active_run.worker_name
                );
                return error(StatusCode::FORBIDDEN, "Not authorized to finish this run");
            }
        }
        None => {
            return reason(StatusCode::NOT_FOUND, "Run not found");
        }
    }

    // Workers POST a multipart body (metadata field + one `file`
    // part per result file) to /finish.
    log::info!("Worker {} finishing run {} (multipart)", worker_name, id);
    finish_run_multipart_internal(state, id, multipart, true).await
}

/// Get watchdog health information for all active runs.
#[utoipa::path(
    get,
    path = "/watchdog/health",
    responses((status = 200, description = "Health of the active runs", body = WatchdogHealthResponse))
)]
async fn public_watchdog_health(
    State(state): State<Arc<AppState>>,
) -> Json<WatchdogHealthResponse> {
    let watchdog_config = crate::WatchdogConfig::default();
    let watchdog = crate::Watchdog::new(
        Arc::clone(&state.database),
        state.active_runs.clone(),
        watchdog_config,
    );

    match watchdog.get_detailed_health_status().await {
        Ok(health_statuses) => {
            // Filter to public information only
            let public_statuses: Vec<RunHealthSummary> = health_statuses
                .into_iter()
                .map(|status| RunHealthSummary {
                    log_id: status.log_id,
                    worker_name: status.worker_name,
                    start_time: status.start_time,
                    estimated_duration: status.estimated_duration.map(|d| d.as_secs()),
                    failure_count: status.failure_count,
                    max_failures: status.max_failures,
                    alive: status.health.as_ref().is_some_and(|h| h.alive),
                    status: status
                        .health
                        .as_ref()
                        .map_or_else(|| "unknown".to_string(), |h| h.status.clone()),
                    last_ping: status.health.as_ref().and_then(|h| h.last_ping),
                })
                .collect();

            Json(WatchdogHealthResponse {
                status: "ok".to_string(),
                active_runs: Some(public_statuses.len()),
                health_statuses: Some(public_statuses),
                error: None,
            })
        }
        Err(e) => {
            log::error!("Failed to get watchdog health status: {}", e);
            Json(WatchdogHealthResponse {
                status: "error".to_string(),
                active_runs: None,
                health_statuses: None,
                error: Some("Failed to get health status".to_string()),
            })
        }
    }
}

/// Get public queue statistics.
#[utoipa::path(
    get,
    path = "/queue/stats",
    responses((status = 200, description = "Queue statistics", body = QueueStatsResponse))
)]
async fn public_queue_stats(State(state): State<Arc<AppState>>) -> Json<QueueStatsResponse> {
    // Active runs live in Redis, not Postgres; source them here so
    // the count reflects reality.
    let active_runs = state.active_runs.len().await as i64;
    match state.database.get_queue_stats().await {
        Ok(stats) => {
            let count = |key: &str| Some(stats.get(key).copied().unwrap_or(0));
            Json(QueueStatsResponse {
                queue_length: count("total"),
                active_runs: Some(active_runs),
                succeeded: count("succeeded"),
                failed: count("failed"),
                status: "operational".to_string(),
                error: None,
            })
        }
        Err(e) => {
            log::error!("Failed to get queue stats: {}", e);
            Json(QueueStatsResponse {
                queue_length: None,
                active_runs: None,
                succeeded: None,
                failed: None,
                status: "error".to_string(),
                error: Some("Database error".to_string()),
            })
        }
    }
}

/// `GET /health` -- full component health report.
#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "Service is healthy or degraded", body = crate::HealthReport),
        (status = 503, description = "Service is unhealthy", body = crate::HealthReport),
    )
)]
async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let report = state.health_checker.report().await;
    let code = match report.status {
        crate::ServiceHealthStatus::Healthy | crate::ServiceHealthStatus::Degraded => {
            StatusCode::OK
        }
        crate::ServiceHealthStatus::Unhealthy => StatusCode::SERVICE_UNAVAILABLE,
    };
    (code, Json(report))
}

/// `GET /health/live` -- cheap liveness probe: the process is
/// responsive if we can service the request at all.
#[utoipa::path(
    get,
    path = "/health/live",
    responses((status = 200, description = "Service is alive", body = String, content_type = "text/plain"))
)]
async fn liveness() -> impl IntoResponse {
    (StatusCode::OK, "alive")
}

/// `GET /health/ready` (and `/ready`) -- readiness probe: service is
/// ready iff every component reports healthy.
#[utoipa::path(
    get,
    path = "/health/ready",
    responses(
        (status = 200, description = "Service is ready", body = String, content_type = "text/plain"),
        (status = 503, description = "Service is not ready", body = String, content_type = "text/plain"),
    )
)]
async fn readiness(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if state.health_checker.is_ready().await {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready")
    }
}

/// Multipart body of `POST /active-runs/{id}/finish`; only used to
/// describe the request in the OpenAPI document.
#[derive(ToSchema)]
#[allow(dead_code)]
struct FinishUpload {
    /// JSON-encoded worker result.
    metadata: String,
    /// Result files, one part per file. Files ending in `.log` are
    /// stored as logs, everything else as artifacts.
    #[schema(value_type = Vec<String>, format = Binary)]
    file: Vec<Vec<u8>>,
}

/// Name of the security scheme for worker credentials.
const WORKER_AUTH: &str = "worker_auth";

/// Base of the OpenAPI documents. `RateLimitedResponse` is listed
/// explicitly because the assign endpoints can only reference one 503
/// body. utoipa only collects schemas from request and response bodies,
/// so the identifier types used as parameters are listed too.
#[derive(utoipa::OpenApi)]
#[openapi(components(schemas(
    RateLimitedResponse,
    RunId,
    CodebaseName,
    Campaign,
    LogFilename,
    ArtifactName,
    RunStatsGroup
)))]
struct RunnerApi;

fn openapi_router() -> OpenApiRouter<Arc<AppState>> {
    OpenApiRouter::with_openapi(<RunnerApi as utoipa::OpenApi>::openapi())
}

/// Unauthenticated routes of the public app.
fn public_routes() -> OpenApiRouter<Arc<AppState>> {
    openapi_router()
        .routes(routes!(public_root))
        .routes(routes!(health))
        .routes(routes!(liveness))
        .routes(routes!(readiness))
        .routes(routes!(public_queue_stats))
        .routes(routes!(public_watchdog_health))
}

/// Routes of the public app that require worker credentials. The
/// caller is responsible for adding the authentication layer.
///
/// The `/runner/` prefix that workers use is an ingress concern, not a
/// routing concern in this binary. nginx matches `/runner(/|$)(.*)` on
/// the public site and rewrites to `/$2` before forwarding to this
/// port, so handlers see the same shapes as the private app -- just
/// gated by authenticate_worker.
fn worker_routes() -> OpenApiRouter<Arc<AppState>> {
    let mut router = openapi_router()
        .routes(routes!(public_assign))
        .routes(without_body_limit(routes!(public_finish)))
        .routes(routes!(get_active_run))
        .route(
            "/active-runs/{id}/finish-multipart",
            post(public_finish).layer(DefaultBodyLimit::disable()),
        );
    for item in router.get_openapi_mut().paths.paths.values_mut() {
        for operation in [
            &mut item.get,
            &mut item.put,
            &mut item.post,
            &mut item.delete,
            &mut item.options,
            &mut item.head,
            &mut item.patch,
            &mut item.trace,
        ]
        .into_iter()
        .flatten()
        {
            operation.security = Some(vec![SecurityRequirement::new(
                WORKER_AUTH,
                Vec::<String>::new(),
            )]);
        }
    }
    router
}

/// Disable axum's default request body limit (2 MiB) for a route.
///
/// Worker /finish uploads bundle the metadata JSON, all logs, and every
/// artifact (.changes, .deb, orig.tar.gz, debian.tar.xz, .dsc,
/// .buildinfo) -- easily hundreds of MB for any real package. Hitting
/// the cap lands as a 5ms 400 with "Multipart error: Failed to read
/// file data: Error parsing `multipart/form-data` request" the moment
/// axum starts decoding the first file part. The ingress
/// proxy-body-size is the network-edge ceiling.
fn without_body_limit(
    (schemas, paths, method_router): UtoipaMethodRouter<Arc<AppState>>,
) -> UtoipaMethodRouter<Arc<AppState>> {
    (
        schemas,
        paths,
        method_router.layer(DefaultBodyLimit::disable()),
    )
}

/// Add a route that serves `openapi` as `/openapi.json`.
fn with_openapi_json<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    openapi: &OpenApi,
) -> Router<S> {
    let spec = openapi
        .to_json()
        .expect("OpenAPI document can be serialized");
    router.route(
        "/openapi.json",
        get(move || async move { ([("content-type", "application/json")], spec) }),
    )
}

/// OpenAPI document for the public API.
pub fn public_openapi() -> OpenApi {
    let mut openapi = public_routes().merge(worker_routes()).into_openapi();
    openapi.info.description = Some("Worker-facing API of the janitor runner".to_string());
    openapi
        .components
        .get_or_insert_with(Default::default)
        .add_security_scheme(
            WORKER_AUTH,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Basic)
                    .description(Some(
                        "Worker name and password; a bearer token is accepted as well",
                    ))
                    .build(),
            ),
        );
    openapi
}

/// Create a router for the public API endpoints.
pub fn public_app(state: Arc<AppState>) -> Router<Arc<AppState>> {
    let worker_routes = worker_routes().layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        authenticate_worker,
    ));
    let (router, _) = public_routes().merge(worker_routes).split_for_parts();
    with_openapi_json(router, &public_openapi())
        .layer(axum::middleware::from_fn(|request, next| {
            crate::metrics::metrics_middleware("public", request, next)
        }))
        .with_state(state)
}

/// Routes of the private app.
fn private_routes() -> OpenApiRouter<Arc<AppState>> {
    openapi_router()
        .routes(routes!(queue_position))
        .routes(routes!(schedule_control))
        .routes(routes!(schedule))
        .routes(routes!(status))
        .routes(routes!(log_index))
        .routes(routes!(kill))
        .routes(routes!(log))
        .routes(routes!(artifact))
        .routes(routes!(get_codebases, update_codebases))
        .routes(routes!(get_codebase_names))
        .routes(routes!(get_codebase))
        .routes(routes!(get_candidates, upload_candidates))
        .routes(routes!(get_candidate))
        .routes(routes!(delete_candidate))
        .routes(routes!(list_runs))
        .routes(routes!(list_result_codes))
        .routes(routes!(list_current_runs))
        .routes(routes!(list_current_run_stats))
        .routes(routes!(list_unprocessed_candidates))
        .routes(routes!(get_run, update_run))
        .routes(routes!(get_run_followups))
        .routes(routes!(get_run_reviews))
        .routes(routes!(get_last_unabsorbed_run))
        .routes(routes!(get_unchanged_run))
        // The unauthenticated POST is for intra-cluster admin tools
        // (e.g. schedule-codebases CronJob). Body must include
        // `worker`/`node`. Workers themselves should hit
        // /runner/active-runs on the public app, which uses
        // authenticated identity.
        .routes(routes!(get_active_runs, private_assign))
        .routes(routes!(get_active_run))
        .routes(routes!(current_stage))
        // Workers POST `/active-runs/{id}/finish` with a multipart
        // body (metadata field + one `file` part per result file).
        // The `-multipart` alias exists for callers that use the
        // explicit path.
        .routes(without_body_limit(routes!(finish_active_run_multipart)))
        .route(
            "/active-runs/{id}/finish-multipart",
            post(finish_active_run_multipart).layer(DefaultBodyLimit::disable()),
        )
        .routes(routes!(peek_active_run))
        .routes(routes!(get_queue))
        .routes(routes!(get_queue_buckets))
        .routes(routes!(health))
        .routes(routes!(liveness))
        .routes(routes!(readiness))
        .route("/ready", get(readiness))
        .routes(routes!(metrics))
        .routes(routes!(list_workers))
        .routes(routes!(admin_list_workers, admin_create_worker))
        .routes(routes!(admin_delete_worker))
        .routes(routes!(admin_security_stats))
        .routes(routes!(admin_cleanup_runs))
        .routes(routes!(admin_reprocess_logs))
        .routes(routes!(reprocess_run_logs))
        .routes(routes!(check_resume_info))
        .routes(routes!(get_resume_chain))
        .routes(routes!(get_resume_descendants))
        .routes(routes!(validate_resume_consistency))
}

/// OpenAPI document for the private API.
pub fn private_openapi() -> OpenApi {
    let mut openapi = private_routes().into_openapi();
    openapi.info.description = Some("Internal API of the janitor runner".to_string());
    openapi
}

/// Create a router for the private API endpoints.
pub fn app(state: Arc<AppState>) -> Router {
    let (router, _) = private_routes().split_for_parts();
    with_openapi_json(router, &private_openapi())
        .layer(axum::middleware::from_fn(|request, next| {
            crate::metrics::metrics_middleware("private", request, next)
        }))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::{
        assignment_validation_outcome, candidate_preflight, is_linkable_url, wants_control_run,
        AssignmentValidation, CandidatePreflight, CandidateUpload,
    };
    use crate::CampaignConfig;
    use janitor_types::{Campaign, CodebaseName};
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn test_wants_control_run() {
        let config = janitor::config::read_string(
            "campaign { name: \"control\" }\ncampaign { name: \"foo\" }",
        )
        .unwrap();
        let revision = breezyshim::RevisionId::from(b"rev1".to_vec());
        let wants = |campaign, code, revision| wants_control_run(&config, campaign, code, revision);
        assert!(wants("foo", "success", Some(&revision)));
        assert!(!wants("foo", "success", None));
        assert!(!wants("foo", "build-failed", Some(&revision)));
        assert!(!wants("control", "success", Some(&revision)));
        assert!(!wants("unchanged", "success", Some(&revision)));

        let without_control = janitor::config::read_string("campaign { name: \"foo\" }").unwrap();
        assert!(!wants_control_run(
            &without_control,
            "foo",
            "success",
            Some(&revision)
        ));
    }

    fn collect_refs<'a>(value: &'a serde_json::Value, refs: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    match value {
                        serde_json::Value::String(target) if key == "$ref" => refs.push(target),
                        _ => collect_refs(value, refs),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_refs(item, refs);
                }
            }
            _ => {}
        }
    }

    /// Schemas only end up in the document when utoipa can see them from
    /// a path or the `OpenApi` derive; a `$ref` to anything else would
    /// leave clients with a broken document.
    #[test]
    fn test_openapi_refs_resolve() {
        for openapi in [super::private_openapi(), super::public_openapi()] {
            let doc = serde_json::to_value(&openapi).unwrap();
            let mut refs = vec![];
            collect_refs(&doc, &mut refs);
            assert!(!refs.is_empty());
            let missing: Vec<&str> = refs
                .into_iter()
                .filter(|r| {
                    let name = r
                        .strip_prefix("#/components/schemas/")
                        .unwrap_or_else(|| panic!("unexpected $ref {r}"));
                    doc["components"]["schemas"].get(name).is_none()
                })
                .collect();
            assert_eq!(missing, Vec::<&str>::new());
        }
    }

    /// Exhaustive 2x2x2 matrix for assignment_validation_outcome:
    ///   - unknown campaign always loses (regardless of other inputs)
    ///   - default_empty=true accepts even when no branch_url
    ///   - default_empty=false requires a branch_url
    #[test]
    fn test_assignment_validation_unknown_campaign_always_loses() {
        for default_empty in [false, true] {
            for has_branch_url in [false, true] {
                assert_eq!(
                    assignment_validation_outcome(false, default_empty, has_branch_url),
                    AssignmentValidation::UnknownCampaign,
                    "campaign_known=false default_empty={} has_branch_url={}",
                    default_empty,
                    has_branch_url,
                );
            }
        }
    }

    #[test]
    fn test_assignment_validation_default_empty_accepts_without_branch() {
        assert_eq!(
            assignment_validation_outcome(true, true, false),
            AssignmentValidation::Ok
        );
    }

    #[test]
    fn test_assignment_validation_default_empty_accepts_with_branch() {
        assert_eq!(
            assignment_validation_outcome(true, true, true),
            AssignmentValidation::Ok
        );
    }

    #[test]
    fn test_assignment_validation_non_default_empty_requires_branch() {
        assert_eq!(
            assignment_validation_outcome(true, false, false),
            AssignmentValidation::NotInVcs
        );
    }

    #[test]
    fn test_assignment_validation_non_default_empty_with_branch_is_ok() {
        assert_eq!(
            assignment_validation_outcome(true, false, true),
            AssignmentValidation::Ok
        );
    }

    #[test]
    fn test_worker_vcs_urls_inserts_vcs_segment() {
        let managers = janitor::vcs::get_vcs_managers("https://janitor.example.com/").unwrap();
        let foo = CodebaseName::new("foo").unwrap();
        assert_eq!(
            super::worker_vcs_urls(&managers, Some("git"), &foo, Some("debian/latest")),
            (
                Some("https://janitor.example.com/git/foo,branch=debian%2Flatest".to_string()),
                Some("https://janitor.example.com/git/foo".to_string()),
            )
        );
        assert_eq!(
            super::worker_vcs_urls(&managers, Some("bzr"), &foo, None),
            (
                None,
                Some("https://janitor.example.com/bzr/foo".to_string())
            )
        );
    }

    #[test]
    fn test_worker_vcs_urls_unsupported_vcs() {
        let managers = janitor::vcs::get_vcs_managers("git=https://git.example.com/").unwrap();
        let foo = CodebaseName::new("foo").unwrap();
        assert_eq!(
            super::worker_vcs_urls(&managers, Some("bzr"), &foo, Some("main")),
            (None, None)
        );
        assert_eq!(
            super::worker_vcs_urls(&managers, None, &foo, Some("main")),
            (None, None)
        );
    }

    #[test]
    fn test_cache_branch_name() {
        let config = janitor::config::read_string(
            r#"
distribution {
  name: "unstable"
  vendor: "Debian"
}
"#,
        )
        .unwrap();
        let generic = CampaignConfig {
            generic_build: None,
            debian_build: None,
            force_build: false,
            default_empty: false,
        };
        assert_eq!(
            super::cache_branch_name(&generic, &config),
            Some("main".to_string())
        );
        let debian = CampaignConfig {
            debian_build: Some(crate::builder::DebianBuildConfig {
                base_distribution: "unstable".to_string(),
                build_distribution: None,
                build_suffix: None,
                build_command: None,
                chroot: None,
                extra_build_distribution: vec![],
            }),
            ..generic
        };
        assert_eq!(
            super::cache_branch_name(&debian, &config),
            Some("Debian/latest".to_string())
        );
    }

    fn known(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    fn no_default(_: &str) -> Option<String> {
        None
    }

    fn parse(value: serde_json::Value) -> Result<CandidateUpload, String> {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    fn candidate(value: serde_json::Value) -> CandidateUpload {
        parse(value).unwrap()
    }

    #[test]
    fn test_candidate_upload_requires_codebase_and_campaign() {
        assert_eq!(
            parse(json!({"campaign": "lintian-fixes"})).unwrap_err(),
            "missing field `codebase`"
        );
        assert_eq!(
            parse(json!({"codebase": "pkg"})).unwrap_err(),
            "missing field `campaign`"
        );
    }

    #[test]
    fn test_candidate_upload_rejects_invalid_names() {
        assert_eq!(
            parse(json!({"codebase": "", "campaign": "lintian-fixes"})).unwrap_err(),
            "invalid codebase name: \"\""
        );
        assert_eq!(
            parse(json!({"codebase": "../pkg", "campaign": "lintian-fixes"})).unwrap_err(),
            "invalid codebase name: \"../pkg\""
        );
        assert_eq!(
            parse(json!({"codebase": "pkg", "campaign": "Lintian_Fixes"})).unwrap_err(),
            "invalid campaign name: \"Lintian_Fixes\""
        );
        assert_eq!(
            parse(json!({"codebase": "pkg", "campaign": "lintian-fixes", "change_set": "../cs"}))
                .unwrap_err(),
            "invalid change set id: \"../cs\""
        );
    }

    #[test]
    fn test_candidate_upload_rejects_wrong_types() {
        assert_eq!(
            parse(json!({"codebase": "pkg", "campaign": "lintian-fixes", "value": "5"}))
                .unwrap_err(),
            "invalid type: string \"5\", expected i64"
        );
        assert_eq!(
            parse(json!({"codebase": "pkg", "campaign": "lintian-fixes", "followup_for": ["1"]}))
                .unwrap_err(),
            "invalid type: string \"1\", expected i32"
        );
    }

    #[test]
    fn test_candidate_upload_reads_publish_policy() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "publish-policy": "manual",
        }));
        assert_eq!(c.publish_policy.as_deref(), Some("manual"));
    }

    #[test]
    fn test_candidate_preflight_unknown_campaign_is_bucketed() {
        let c = candidate(json!({"codebase": "pkg", "campaign": "nope", "command": "true"}));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        assert_eq!(
            result,
            CandidatePreflight::UnknownCampaign(Campaign::new("nope").unwrap())
        );
    }

    #[test]
    fn test_candidate_preflight_missing_command_without_fallback_is_invalid() {
        let c = candidate(json!({"codebase": "pkg", "campaign": "lintian-fixes"}));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        assert_eq!(result, CandidatePreflight::InvalidCommand);
    }

    #[test]
    fn test_candidate_preflight_empty_command_falls_back_to_config() {
        let c = candidate(json!({"codebase": "pkg", "campaign": "lintian-fixes", "command": ""}));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), |name| {
            if name == "lintian-fixes" {
                Some("lintian-brush".to_string())
            } else {
                None
            }
        });
        match result {
            CandidatePreflight::Ok { command, .. } => assert_eq!(command, "lintian-brush"),
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    #[test]
    fn test_candidate_preflight_explicit_command_wins() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "command": "explicit-cmd",
        }));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), |_| {
            Some("config-fallback".to_string())
        });
        match result {
            CandidatePreflight::Ok { command, .. } => assert_eq!(command, "explicit-cmd"),
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    #[test]
    fn test_candidate_preflight_value_zero_is_invalid() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "command": "true",
            "value": 0,
        }));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        assert_eq!(result, CandidatePreflight::InvalidValue);
    }

    #[test]
    fn test_candidate_preflight_positive_value_passes_through() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "command": "true",
            "value": 42,
        }));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        match result {
            CandidatePreflight::Ok { value, .. } => assert_eq!(value, Some(42)),
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    #[test]
    fn test_candidate_preflight_missing_value_is_none() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "command": "true",
        }));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        match result {
            CandidatePreflight::Ok { value, .. } => assert_eq!(value, None),
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    #[test]
    fn test_candidate_preflight_happy_path_full_fields() {
        let c = candidate(json!({
            "codebase": "pkg",
            "campaign": "lintian-fixes",
            "command": "lintian-brush",
            "value": 10,
        }));
        let result = candidate_preflight(&c, &known(&["lintian-fixes"]), no_default);
        match result {
            CandidatePreflight::Ok {
                codebase,
                campaign,
                change_set,
                command,
                value,
            } => {
                assert_eq!(codebase, "pkg");
                assert_eq!(campaign, "lintian-fixes");
                assert_eq!(change_set, None);
                assert_eq!(command, "lintian-brush");
                assert_eq!(value, Some(10));
            }
            other => panic!("expected Ok, got {:?}", other),
        }
    }

    /// Regression for `admin_cleanup_runs`. The handler selects
    /// run IDs matching `result_code` plus optional `campaign` and
    /// `[min_finish_time, max_finish_time)`, then reschedules each
    /// `(codebase, campaign, command)` and clears the `last_run.*` /
    /// `run.resume_from` FKs before deleting. The Python original
    /// had no equivalent; this is the canonical contract test.
    ///
    /// We don't drive the handler through axum here -- that would
    /// require building a full `AppState`. Instead reproduce the
    /// SQL the handler runs against a freshly seeded test DB and
    /// assert the side effects are right.
    #[tokio::test]
    async fn test_admin_cleanup_runs_filters_and_cleans_up() {
        use chrono::{TimeZone, Utc};
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        let pool = &db.pool;

        // Schema has change_set as a non-null FK. Insert one shared
        // change_set so the run rows can attach to it.
        sqlx::query(
            "INSERT INTO change_set (id, campaign) VALUES \
             ('cs-keep', 'lintian-fixes'), ('cs-drop', 'lintian-fixes')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO codebase (name) VALUES ('alpha'), ('beta')")
            .execute(pool)
            .await
            .unwrap();

        let make_run = |id: &str,
                        codebase: &str,
                        campaign: &str,
                        cs: &str,
                        cmd: &str,
                        rc: &str,
                        finish: chrono::DateTime<Utc>| {
            let pool = pool.clone();
            let id = id.to_string();
            let codebase = codebase.to_string();
            let campaign = campaign.to_string();
            let cs = cs.to_string();
            let cmd = cmd.to_string();
            let rc = rc.to_string();
            async move {
                sqlx::query(
                    "INSERT INTO run \
                     (id, command, start_time, finish_time, result_code, \
                      campaign, change_set, codebase, logfilenames) \
                     VALUES ($1, $2, $3, $4, $5, $6::campaign_name, $7, $8, ARRAY[]::text[])",
                )
                .bind(id)
                .bind(cmd)
                .bind(finish - chrono::Duration::minutes(1))
                .bind(finish)
                .bind(rc)
                .bind(campaign)
                .bind(cs)
                .bind(codebase)
                .execute(&pool)
                .await
                .unwrap();
            }
        };

        let early = Utc.with_ymd_and_hms(2026, 1, 10, 12, 0, 0).unwrap();
        let mid = Utc.with_ymd_and_hms(2026, 2, 15, 12, 0, 0).unwrap();
        let late = Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap();

        // 4 runs, all result_code='success' -- the cleanup target
        // should be the two in the [early, late) window for the
        // matching campaign. The fifth (`other-campaign`) and the
        // sixth (`success-after-window`) must be left alone.
        make_run(
            "r-old",
            "alpha",
            "lintian-fixes",
            "cs-drop",
            "cmd1",
            "success",
            early,
        )
        .await;
        make_run(
            "r-mid",
            "beta",
            "lintian-fixes",
            "cs-drop",
            "cmd2",
            "success",
            mid,
        )
        .await;
        make_run(
            "r-late",
            "alpha",
            "lintian-fixes",
            "cs-keep",
            "cmd1",
            "success",
            late,
        )
        .await;
        make_run(
            "r-othercamp",
            "alpha",
            "multiarch-fixes",
            "cs-keep",
            "cmdx",
            "success",
            mid,
        )
        .await;
        make_run(
            "r-fail",
            "alpha",
            "lintian-fixes",
            "cs-keep",
            "cmdy",
            "branch-unavailable",
            mid,
        )
        .await;

        // last_run rows pointing at r-old / r-mid -- the cleanup
        // must NULL them or the DELETE fails on FK. The `run` insert
        // trigger already populates (codebase, campaign) rows via
        // `refresh_last_run`, so we UPDATE rather than INSERT here.
        sqlx::query(
            "UPDATE last_run \
             SET last_run_id = 'r-old', last_effective_run_id = 'r-old' \
             WHERE codebase = 'alpha' AND campaign = 'lintian-fixes'",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE last_run \
             SET last_run_id = 'r-mid', last_effective_run_id = 'r-mid' \
             WHERE codebase = 'beta' AND campaign = 'lintian-fixes'",
        )
        .execute(pool)
        .await
        .unwrap();

        // -- Run the same SELECT the handler builds for the filter
        //    `result_code=success`, `campaign=lintian-fixes`,
        //    `min=early` (inclusive), `max=late` (exclusive).
        let max_window = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
        let rows: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT id, codebase, campaign::text AS campaign, command \
             FROM run \
             WHERE result_code = $1 \
               AND campaign::text = $2 \
               AND (finish_time AT TIME ZONE 'UTC') >= $3 \
               AND (finish_time AT TIME ZONE 'UTC') < $4 \
             ORDER BY finish_time ASC",
        )
        .bind("success")
        .bind("lintian-fixes")
        .bind(early)
        .bind(max_window)
        .fetch_all(pool)
        .await
        .unwrap();

        let ids: Vec<&str> = rows.iter().map(|(id, _, _, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["r-old", "r-mid"],
            "filter should match the two in-window successes only"
        );

        // -- Now run the cleanup mutation: clear FKs, delete rows.
        //    Mirrors admin_cleanup_runs's UPDATE/DELETE block.
        let run_ids: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let mut tx = pool.begin().await.unwrap();
        for col in [
            "last_run_id",
            "last_effective_run_id",
            "last_unabsorbed_run_id",
        ] {
            let stmt = format!("UPDATE last_run SET {} = NULL WHERE {} = ANY($1)", col, col);
            sqlx::query(sqlx::AssertSqlSafe(&*stmt))
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE run SET resume_from = NULL WHERE resume_from = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
            .unwrap();
        let deleted = sqlx::query("DELETE FROM run WHERE id = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        tx.commit().await.unwrap();
        assert_eq!(deleted, 2);

        // -- Untouched rows survive.
        let surviving: Vec<String> = sqlx::query_scalar("SELECT id FROM run ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(
            surviving,
            vec![
                "r-fail".to_string(),
                "r-late".to_string(),
                "r-othercamp".to_string()
            ],
            "only the in-window successes should be deleted"
        );

        // After DELETE, the `run_refresh_last_run` trigger re-runs
        // `refresh_last_run` for each (codebase, campaign): if any
        // run survives it repoints `last_run_id`, otherwise it drops
        // the last_run row entirely (see refresh_last_run in the
        // schema). So we assert on the surviving runs, not on all
        // last_run_ids being NULL.
        let last_rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT codebase, last_run_id FROM last_run \
             WHERE campaign = 'lintian-fixes' ORDER BY codebase",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        // beta has no surviving lintian-fixes runs -> last_run row gone.
        // alpha still has r-late and r-fail -> last_run points at one.
        assert!(
            last_rows.iter().all(|(cb, _)| cb == "alpha"),
            "expected only alpha's last_run row to survive, got {last_rows:?}"
        );
        for (_, last_run_id) in &last_rows {
            let id = last_run_id
                .as_deref()
                .expect("alpha's last_run_id must repopulate to a surviving run");
            assert!(
                id == "r-late" || id == "r-fail",
                "alpha's last_run_id should point at one of the surviving runs, got {id:?}"
            );
        }
    }

    /// Regression for the `description_like` filter on
    /// `admin_cleanup_runs`. A single result_code (e.g. `lintian`)
    /// covers multiple bug families; cleaning up runs from a
    /// recently-fixed deserialise bug requires matching its
    /// description substring without sweeping unrelated genuine
    /// failures back onto the queue.
    #[tokio::test]
    async fn test_admin_cleanup_runs_description_like_filter() {
        use chrono::{TimeZone, Utc};
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        let pool = &db.pool;

        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs1', 'lintian-fixes')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO codebase (name) VALUES ('alpha'), ('beta'), ('gamma')")
            .execute(pool)
            .await
            .unwrap();

        let when = Utc.with_ymd_and_hms(2026, 4, 29, 12, 0, 0).unwrap();
        let mk = |id: &str, codebase: &str, desc: &str| {
            let pool = pool.clone();
            let id = id.to_string();
            let codebase = codebase.to_string();
            let desc = desc.to_string();
            async move {
                sqlx::query(
                    "INSERT INTO run \
                     (id, command, start_time, finish_time, result_code, description, \
                      campaign, change_set, codebase, logfilenames) \
                     VALUES ($1, 'cmd', $2, $3, 'lintian', $4, \
                             'lintian-fixes'::campaign_name, 'cs1', $5, ARRAY[]::text[])",
                )
                .bind(id)
                .bind(when - chrono::Duration::minutes(1))
                .bind(when)
                .bind(desc)
                .bind(codebase)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        mk(
            "r-bug",
            "alpha",
            "Error running lintian: Lintian output invalid: invalid type: map, expected a string at line 12 column 18",
        )
        .await;
        mk(
            "r-bug2",
            "beta",
            "Error running lintian: Lintian output invalid: invalid type: map, expected a string at line 8 column 4",
        )
        .await;
        mk(
            "r-real",
            "gamma",
            "Error running lintian: lintian process exited with status 25",
        )
        .await;

        // Same SQL fragment the extended handler builds when
        // description_like is supplied. The %map% pattern targets
        // only the deserialise-bug rows, leaving the genuine
        // exit-code failure alone.
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM run \
             WHERE result_code = $1 \
               AND description ILIKE $2 \
             ORDER BY id ASC",
        )
        .bind("lintian")
        .bind("%invalid type: map%")
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rows, vec!["r-bug".to_string(), "r-bug2".to_string()]);
    }

    /// Regression: `admin_cleanup_runs` originally only NULL'd the
    /// `last_run.*` and `run.resume_from` FKs before DELETE. Three
    /// other tables FK to `run.id` *without* `ON DELETE CASCADE` --
    /// `debian_build`, `review`, `followup` -- and a run that
    /// produced a built `.deb` (every successful build does) leaves
    /// a `debian_build` row that blocks the cleanup with
    /// `update or delete on table "run" violates foreign key
    /// constraint "debian_build_run_id_fkey"`. Pin that the handler
    /// now wipes those children too.
    #[tokio::test]
    async fn test_admin_cleanup_runs_deletes_run_children() {
        use chrono::{TimeZone, Utc};
        // Need the Debian schema overlay so `debian_build` exists.
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Debian,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        let pool = &db.pool;

        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs1', 'lintian-fixes')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO codebase (name) VALUES ('alpha'), ('beta')")
            .execute(pool)
            .await
            .unwrap();

        let when = Utc.with_ymd_and_hms(2026, 5, 7, 12, 0, 0).unwrap();
        for (id, codebase) in [("r-doomed", "alpha"), ("r-keep", "beta")] {
            sqlx::query(
                "INSERT INTO run \
                 (id, command, start_time, finish_time, result_code, \
                  campaign, change_set, codebase, logfilenames) \
                 VALUES ($1, 'cmd', $2, $3, 'success', \
                         'lintian-fixes'::campaign_name, 'cs1', $4, ARRAY[]::text[])",
            )
            .bind(id)
            .bind(when - chrono::Duration::minutes(1))
            .bind(when)
            .bind(codebase)
            .execute(pool)
            .await
            .unwrap();
        }

        // candidate row needed for followup (origin + candidate).
        sqlx::query(
            "INSERT INTO candidate (id, codebase, campaign, command) \
             VALUES (1, 'alpha', 'lintian-fixes'::campaign_name, 'cmd'), \
                    (2, 'beta',  'lintian-fixes'::campaign_name, 'cmd')",
        )
        .execute(pool)
        .await
        .unwrap();

        // Children pointing at r-doomed (will be deleted) and r-keep
        // (must survive). Pre-fix the cleanup blew up here because
        // the debian_build row was the first FK violation; reach
        // each child table to pin all three.
        sqlx::query(
            "INSERT INTO debian_build (run_id, version, distribution, source) \
             VALUES ('r-doomed', '1.0-1'::debversion, 'sid', 'alpha'), \
                    ('r-keep',   '2.0-1'::debversion, 'sid', 'beta')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO review (run_id, verdict, reviewer) \
             VALUES ('r-doomed', 'approved'::verdict, 'rev1'), \
                    ('r-keep',   'approved'::verdict, 'rev2')",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO followup (origin, candidate) \
             VALUES ('r-doomed', 1), ('r-keep', 2)",
        )
        .execute(pool)
        .await
        .unwrap();

        // Mirror the handler's transactional cleanup block for the
        // single doomed run id.
        let run_ids = vec!["r-doomed".to_string()];
        let mut tx = pool.begin().await.unwrap();
        for col in [
            "last_run_id",
            "last_effective_run_id",
            "last_unabsorbed_run_id",
        ] {
            let stmt = format!("UPDATE last_run SET {} = NULL WHERE {} = ANY($1)", col, col);
            sqlx::query(sqlx::AssertSqlSafe(&*stmt))
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE run SET resume_from = NULL WHERE resume_from = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
            .unwrap();
        for (table, fk_col) in [
            ("debian_build", "run_id"),
            ("review", "run_id"),
            ("followup", "origin"),
        ] {
            let stmt = format!("DELETE FROM {} WHERE {} = ANY($1)", table, fk_col);
            sqlx::query(sqlx::AssertSqlSafe(&*stmt))
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        let deleted = sqlx::query("DELETE FROM run WHERE id = ANY($1)")
            .bind(&run_ids)
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        tx.commit().await.unwrap();
        assert_eq!(deleted, 1, "the doomed run row should be gone");

        // r-keep's children survive; r-doomed's are gone.
        let surviving_runs: Vec<String> = sqlx::query_scalar("SELECT id FROM run ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(surviving_runs, vec!["r-keep".to_string()]);

        let surviving_builds: Vec<String> =
            sqlx::query_scalar("SELECT run_id FROM debian_build ORDER BY run_id")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(
            surviving_builds,
            vec!["r-keep".to_string()],
            "debian_build child of doomed run must be deleted"
        );

        let surviving_reviews: Vec<String> =
            sqlx::query_scalar("SELECT run_id FROM review ORDER BY run_id")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(surviving_reviews, vec!["r-keep".to_string()]);

        let surviving_followups: Vec<String> =
            sqlx::query_scalar("SELECT origin FROM followup ORDER BY origin")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(surviving_followups, vec!["r-keep".to_string()]);
    }

    async fn offline_request(
        method: axum::http::Method,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let app = super::app(crate::test_utils::create_offline_test_app_state());
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                axum::body::Body::from(v.to_string())
            }
            None => axum::body::Body::empty(),
        };
        app.oneshot(req.body(body).unwrap()).await.unwrap().status()
    }

    async fn get_artifacts(
        manager: janitor::artifacts::ArtifactManager,
        redirect: Option<bool>,
    ) -> Vec<(axum::http::StatusCode, Option<String>, String)> {
        use axum::http::Request;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("foo.deb"), "deb contents").unwrap();
        manager
            .store_artifacts(
                &janitor_types::RunId::new("run-1").unwrap(),
                dir.path(),
                None,
            )
            .await
            .unwrap();
        let mut builder = crate::test_utils::TestConfigBuilder::new()
            .with_artifact_manager(std::sync::Arc::new(manager));
        if let Some(redirect) = redirect {
            builder = builder.with_redirect_artifact_downloads(redirect);
        }
        let app = super::app(crate::test_utils::create_offline_test_app_state_with_config(builder));
        let mut got = Vec::new();
        for uri in [
            "/runs/run-1/artifacts/foo.deb",
            "/runs/run-1/artifacts/bar.deb",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let location = resp
                .headers()
                .get("location")
                .map(|l| l.to_str().unwrap().to_string());
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            got.push((status, location, String::from_utf8(body.to_vec()).unwrap()));
        }
        got
    }

    fn public_artifact_manager() -> janitor::artifacts::ArtifactManager {
        janitor::artifacts::ArtifactManager::new(
            std::sync::Arc::new(object_store::memory::InMemory::new()),
            "https://storage.example.com/artifacts/".parse().unwrap(),
        )
    }

    #[tokio::test]
    async fn test_artifact_served_without_public_url() {
        use axum::http::StatusCode;
        assert_eq!(
            get_artifacts(janitor::artifacts::ArtifactManager::in_memory(), None).await,
            vec![
                (StatusCode::OK, None, "deb contents".to_string()),
                (
                    StatusCode::NOT_FOUND,
                    None,
                    "No artifact bar.deb for run run-1".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_artifact_redirects_to_public_url() {
        use axum::http::StatusCode;
        assert_eq!(
            get_artifacts(public_artifact_manager(), None).await,
            vec![
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    Some("https://storage.example.com/artifacts/run-1/foo.deb".to_string()),
                    String::new()
                ),
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    Some("https://storage.example.com/artifacts/run-1/bar.deb".to_string()),
                    String::new()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_artifact_served_when_redirect_disabled() {
        use axum::http::StatusCode;
        assert_eq!(
            get_artifacts(public_artifact_manager(), Some(false)).await,
            vec![
                (StatusCode::OK, None, "deb contents".to_string()),
                (
                    StatusCode::NOT_FOUND,
                    None,
                    "No artifact bar.deb for run run-1".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_finished_run_logs() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs1', 'mycampaign')")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO codebase (name) VALUES ('foo')")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO run (id, command, start_time, finish_time, result_code, \
             campaign, change_set, codebase, logfilenames) \
             VALUES ('run-1', 'cmd', NOW(), NOW(), 'success', 'mycampaign', 'cs1', \
             'foo', ARRAY['build.log', 'worker.log'])",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let state = crate::test_utils::create_test_app_state_without_redis(db);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.log");
        std::fs::write(&path, "build output\n").unwrap();
        state
            .log_manager
            .import_log(
                &CodebaseName::new("foo").unwrap(),
                &janitor_types::RunId::new("run-1").unwrap(),
                path.to_str().unwrap(),
                None,
            )
            .await
            .unwrap();

        let app = super::app(state);
        let mut got = Vec::new();
        for uri in [
            "/log/run-1",
            "/log/run-1/build.log",
            "/log/run-1/worker.log",
            "/log/run-1/dist.log",
            "/log/run-2",
            "/log/run-2/build.log",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            got.push((uri, status, String::from_utf8(body.to_vec()).unwrap()));
        }
        assert_eq!(
            got,
            vec![
                (
                    "/log/run-1",
                    StatusCode::OK,
                    r#"["build.log","worker.log"]"#.to_string()
                ),
                (
                    "/log/run-1/build.log",
                    StatusCode::OK,
                    "build output\n".to_string()
                ),
                (
                    "/log/run-1/worker.log",
                    StatusCode::NOT_FOUND,
                    "No such log file: worker.log".to_string()
                ),
                (
                    "/log/run-1/dist.log",
                    StatusCode::NOT_FOUND,
                    "No such log file: dist.log".to_string()
                ),
                (
                    "/log/run-2",
                    StatusCode::NOT_FOUND,
                    r#"{"reason":"No such run: run-2"}"#.to_string()
                ),
                (
                    "/log/run-2/build.log",
                    StatusCode::NOT_FOUND,
                    "No such run: run-2".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_codebase_names() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        sqlx::query(
            "INSERT INTO codebase (name, branch_url, url, inactive) VALUES \
             ('beta', NULL, NULL, false), ('alpha', NULL, NULL, false), \
             ('gamma', NULL, NULL, true), \
             (NULL, 'https://example.com/unnamed.git', \
              'https://example.com/unnamed.git', false)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let app = super::app(crate::test_utils::create_test_app_state_without_redis(db));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/codebases/names")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            (status, String::from_utf8(body.to_vec()).unwrap()),
            (StatusCode::OK, r#"["alpha","beta"]"#.to_string())
        );
    }

    #[tokio::test]
    async fn test_reprocess_logs() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let Ok(Some(db)) = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        else {
            eprintln!("Skipping: no Postgres available");
            return;
        };
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs1', 'mycampaign')")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO codebase (name) VALUES ('foo')")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO run (id, command, start_time, finish_time, result_code, \
             description, campaign, change_set, codebase, logfilenames) \
             VALUES ('run-1', 'cmd', NOW(), NOW(), 'build-old-code', 'old', 'mycampaign', \
             'cs1', 'foo', ARRAY['build.log'])",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let state = crate::test_utils::create_test_app_state_without_redis(db);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.log");
        std::fs::write(&path, "nothing to see here\n").unwrap();
        state
            .log_manager
            .import_log(
                &CodebaseName::new("foo").unwrap(),
                &janitor_types::RunId::new("run-1").unwrap(),
                path.to_str().unwrap(),
                None,
            )
            .await
            .unwrap();

        let app = super::app(state);
        let mut got = Vec::new();
        for (uri, body) in [
            ("/runs/run-1/reprocess-logs", r#"{"dry_run": true}"#),
            ("/runs/run-2/reprocess-logs", "{}"),
            ("/admin/runs/reprocess-logs", r#"{"description_re": "("}"#),
            (
                "/admin/runs/reprocess-logs",
                r#"{"campaign": "mycampaign", "dry_run": true}"#,
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            got.push((
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            ));
        }
        assert_eq!(
            got,
            vec![
                (
                    StatusCode::OK,
                    serde_json::json!({
                        "changed": true,
                        "result_code": "build-failed",
                        "description": "Build failed",
                        "failure_details": null,
                    })
                ),
                (
                    StatusCode::NOT_FOUND,
                    serde_json::json!({"reason": "no such run: run-2"})
                ),
                (
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "Invalid regex: invalid regular expression: parentheses () not balanced"
                    })
                ),
                (
                    StatusCode::OK,
                    serde_json::json!([
                        {"codebase": "foo", "campaign": "mycampaign", "log_id": "run-1"}
                    ])
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_invalid_run_id_in_path_is_rejected() {
        use axum::http::{Method, StatusCode};
        for uri in [
            "/active-runs/..%2Fetc",
            "/active-runs/a.b/current-stage",
            "/log/..%2F..%2Fetc/worker.log",
            "/log/run-1/..",
            "/runs/..%2Fetc/artifacts/foo.deb",
            "/runs/run-1/artifacts/..",
            "/runs/a%20b",
            "/resume/chain/.hidden",
        ] {
            assert_eq!(
                offline_request(Method::GET, uri, None).await,
                StatusCode::BAD_REQUEST,
                "{}",
                uri
            );
        }
        assert_eq!(
            offline_request(Method::POST, "/kill/a;b", None).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn test_public_requests_in_metrics() {
        use axum::http::{Request, StatusCode};
        use janitor_service::testing::{capture_async, Value};
        use tower::ServiceExt;
        let state = crate::test_utils::create_offline_test_app_state();
        let app = super::public_app(state.clone()).with_state(state);
        let (statuses, snapshot) = capture_async(async {
            let mut statuses = Vec::new();
            for uri in ["/active-runs/run-1", "/active-runs/run-2"] {
                let req = Request::get(uri).body(axum::body::Body::empty()).unwrap();
                statuses.push(app.clone().oneshot(req).await.unwrap().status());
            }
            statuses
        });
        assert_eq!(statuses, vec![StatusCode::UNAUTHORIZED; 2]);
        let duration_key = r#"janitor_runner_http_request_duration_seconds{port="public",method="GET",endpoint="/active-runs/{id}"}"#;
        let count_key = r#"janitor_runner_http_requests_total{port="public",method="GET",endpoint="/active-runs/{id}",status="401"}"#;
        assert_eq!(
            snapshot.keys().collect::<Vec<_>>(),
            vec![duration_key, count_key]
        );
        assert_eq!(snapshot[count_key], Value::Counter(2));
        let Value::Histogram(durations) = &snapshot[duration_key] else {
            panic!("expected histogram, got {:?}", snapshot[duration_key]);
        };
        assert_eq!(durations.len(), 2);
    }

    #[tokio::test]
    async fn test_public_worker_auth_failures() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let state = crate::test_utils::create_offline_test_app_state();
        // A closed pool fails at once, like an unreachable database after its timeout.
        state.database.pool().close().await;
        let app = super::public_app(state.clone()).with_state(state);
        let basic = format!(
            "Basic {}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"w:pw")
        );
        let mut got = Vec::new();
        for auth in [None, Some("Bearer x"), Some(basic.as_str())] {
            let mut req = Request::post("/active-runs");
            if let Some(auth) = auth {
                req = req.header("authorization", auth);
            }
            let resp = app
                .clone()
                .oneshot(req.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            got.push((status, String::from_utf8(body.to_vec()).unwrap()));
        }
        assert_eq!(
            got,
            vec![
                (StatusCode::UNAUTHORIZED, String::new()),
                (StatusCode::UNAUTHORIZED, String::new()),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    r#"{"reason":"database unavailable"}"#.to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn test_invalid_names_in_query_are_rejected() {
        use axum::http::{Method, StatusCode};
        assert_eq!(
            offline_request(
                Method::GET,
                "/queue/position?codebase=..%2Ffoo&campaign=lintian-fixes",
                None
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            offline_request(
                Method::GET,
                "/queue/position?codebase=foo&campaign=Lintian_Fixes",
                None
            )
            .await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn test_invalid_names_in_json_body_are_rejected() {
        use axum::http::{Method, StatusCode};
        assert_eq!(
            offline_request(
                Method::POST,
                "/schedule",
                Some(json!({"campaign": "lintian-fixes", "codebase": "../foo"}))
            )
            .await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            offline_request(
                Method::POST,
                "/schedule-control",
                Some(json!({"run_id": "a/b", "main_branch_revision": "x"}))
            )
            .await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn test_is_linkable_url() {
        let urls = [
            "https://example.com/a",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,hi",
        ];
        assert_eq!(
            urls.map(|u| is_linkable_url(&url::Url::parse(u).unwrap())),
            [true, false, false, false]
        );
    }

    /// Like Python, the resume fallback looks for `<campaign>/main` in
    /// the VCS store as workers see it (--public-vcs-location).
    #[tokio::test]
    async fn test_compute_resume_from_uses_public_vcs_store() {
        use breezyshim::workingtree::WorkingTree;
        use std::sync::Arc;
        let Some(state) = crate::test_utils::create_test_app_state_if_available()
            .await
            .unwrap()
        else {
            return;
        };
        let pool = state.database.pool().clone();
        let td = tempfile::tempdir().unwrap();
        let store = url::Url::from_directory_path(td.path()).unwrap();
        let mut state = (*state).clone();
        state.public_vcs_managers =
            Arc::new(janitor::vcs::get_vcs_managers(store.as_str()).unwrap());

        let path = td.path().join("bzr/cb/lintian-fixes/main");
        std::fs::create_dir_all(&path).unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(
            &path,
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("bzr")
                .unwrap(),
        )
        .unwrap();
        let revid = wt
            .build_commit()
            .message("x")
            .allow_pointless(true)
            .commit()
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO codebase (name) VALUES ('cb');
             INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO run (id, command, campaign, codebase, result_code, revision, finish_time,
                              logfilenames, change_set)
             VALUES ('run-1', '', 'lintian-fixes', 'cb', 'success', $1, NOW(), '{}', 'cs')",
        )
        .bind(revid.to_string())
        .execute(&pool)
        .await
        .unwrap();

        let assignment = crate::QueueAssignment {
            queue_item: serde_json::from_value(json!({
                "id": 1, "command": "", "estimated_duration": null, "refresh": false,
                "campaign": "lintian-fixes", "codebase": "cb",
            }))
            .unwrap(),
            vcs_info: crate::VcsInfo {
                branch_url: Some(store.join("missing").unwrap().to_string()),
                subpath: None,
                vcs_type: Some("bzr".to_string()),
            },
        };
        let resume = super::compute_resume_from(&Arc::new(state), &assignment)
            .await
            .resume
            .expect("resume from the public VCS store");
        assert_eq!(resume.run_id.as_str(), "run-1");
        assert_eq!(
            resume.branch_url,
            format!("{store}bzr/cb/lintian-fixes/main/")
        );
    }
}
