use async_trait::async_trait;
use chrono::{DateTime, Utc};
use janitor_types::RunId;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug)]
/// Error types for backchannel operations.
pub enum Error {
    /// Timeout while pinging job.
    PingTimeout,

    /// The requested resource was not found.
    NotFound,

    /// Failure in the communication with the intermediary.
    IntermediaryFailure(reqwest::Error),

    /// Failure to ping the job that's not retriable.
    FatalFailure(String),

    /// Worker is unreachable.
    WorkerUnreachable(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::PingTimeout => write!(f, "Timeout while pinging job"),
            Error::NotFound => write!(f, "Job not found"),
            Error::IntermediaryFailure(e) => write!(f, "Intermediary failure: {}", e),
            Error::FatalFailure(msg) => write!(f, "Fatal failure: {}", msg),
            Error::WorkerUnreachable(msg) => write!(f, "Worker unreachable: {}", msg),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::IntermediaryFailure(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::IntermediaryFailure(e)
    }
}

/// Health status information from a worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    /// Whether the worker is alive and responding.
    pub alive: bool,
    /// Current run ID being processed.
    pub current_run_id: Option<String>,
    /// Worker status string (e.g., "healthy", "unhealthy", "failed").
    pub status: String,
    /// Last successful ping timestamp.
    pub last_ping: Option<DateTime<Utc>>,
    /// Worker's reported uptime.
    pub uptime: Option<Duration>,
}

#[async_trait]
/// Interface for communication with the worker processes.
pub trait Backchannel {
    /// Kill the worker process.
    async fn kill(&self) -> Result<(), Error>;

    /// Signal the worker to terminate gracefully.
    async fn terminate(&self, _log_id: &RunId) -> Result<(), Error> {
        // Default implementation falls back to kill
        self.kill().await
    }
    /// List available log files from the worker.
    async fn list_log_files(&self) -> Result<Vec<String>, Error>;
    /// Get the contents of a specific log file from the worker.
    async fn get_log_file(&self, name: &str) -> Result<Vec<u8>, Error>;
    /// Check if the worker is still alive and processing the expected log.
    async fn ping(&self, log_id: &RunId) -> Result<(), Error>;

    /// Get detailed health status from the worker.
    async fn get_health_status(&self, expected_log_id: &RunId) -> Result<HealthStatus, Error> {
        // Default implementation using ping
        match self.ping(expected_log_id).await {
            Ok(()) => Ok(HealthStatus {
                alive: true,
                current_run_id: Some(expected_log_id.to_string()),
                status: "healthy".to_string(),
                last_ping: Some(Utc::now()),
                uptime: None,
            }),
            Err(e) => match e {
                Error::FatalFailure(_) => Ok(HealthStatus {
                    alive: false,
                    current_run_id: None,
                    status: "failed".to_string(),
                    last_ping: Some(Utc::now()),
                    uptime: None,
                }),
                _ => Err(e),
            },
        }
    }
}

/// Backchannel implementation for Jenkins workers.
pub struct JenkinsBackchannel {
    /// URL of the Jenkins instance.
    my_url: url::Url,
}

impl JenkinsBackchannel {
    /// Create a new Jenkins backchannel with the specified URL.
    pub fn new(my_url: url::Url) -> Self {
        Self { my_url }
    }

    async fn get_job(&self, session: reqwest::Client) -> Result<serde_json::Value, reqwest::Error> {
        let url = self
            .my_url
            .join("api/json")
            .expect("static relative \"api/json\" always joins onto a valid base URL");
        log::info!("Fetching Jenkins URL {}", url);
        let resp = session.get(url).send().await?;
        resp.json().await
    }
}

#[async_trait]
impl Backchannel for JenkinsBackchannel {
    async fn kill(&self) -> Result<(), Error> {
        let session = reqwest::Client::new();
        let url = self
            .my_url
            .join("stop")
            .map_err(|_| Error::FatalFailure("Invalid Jenkins URL".to_string()))?;

        log::info!("Stopping Jenkins job at URL {}", url);

        let response = session
            .post(url)
            .send()
            .await
            .map_err(Error::IntermediaryFailure)?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(Error::WorkerUnreachable(format!(
                "Jenkins stop request failed with status: {}",
                response.status()
            )))
        }
    }

    async fn terminate(&self, _log_id: &RunId) -> Result<(), Error> {
        // For Jenkins, terminate is the same as kill (stop)
        self.kill().await
    }

    async fn list_log_files(&self) -> Result<Vec<String>, Error> {
        Ok(vec!["worker.log".to_string()])
    }

    async fn get_log_file(&self, name: &str) -> Result<Vec<u8>, Error> {
        if name != "worker.log" {
            return Err(Error::NotFound);
        }

        let url = self
            .my_url
            .join("logText/progressiveText")
            .map_err(|e| Error::FatalFailure(format!("Invalid Jenkins URL join: {}", e)))?;
        let resp = reqwest::get(url)
            .await
            .map_err(Error::IntermediaryFailure)?;
        Ok(resp
            .bytes()
            .await
            .map_err(Error::IntermediaryFailure)?
            .to_vec())
    }

    async fn ping(&self, expected_log_id: &RunId) -> Result<(), Error> {
        let session = reqwest::Client::new();
        let job = match self.get_job(session).await {
            Ok(job) => job,
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                return Err(Error::NotFound)
            }
            Err(_) => return Err(Error::PingTimeout),
        };
        // If Jenkins has listed the job as having failed, then we can't expect anything to be
        // uploaded
        if job["result"] == "FAILURE" {
            return Err(Error::FatalFailure(format!(
                "Jenkins lists job {} for run {} as failed",
                job["id"], expected_log_id
            )));
        }
        Ok(())
    }

    async fn get_health_status(&self, _expected_log_id: &RunId) -> Result<HealthStatus, Error> {
        let session = reqwest::Client::new();
        let job = match self.get_job(session).await {
            Ok(job) => job,
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                return Ok(HealthStatus {
                    alive: false,
                    current_run_id: None,
                    status: "not-found".to_string(),
                    last_ping: Some(Utc::now()),
                    uptime: None,
                })
            }
            Err(_) => return Err(Error::PingTimeout),
        };

        let building = job
            .get("lastBuild")
            .and_then(|b| b.get("building"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false);

        let current_run_id = if building {
            job.get("lastBuild")
                .and_then(|b| b.get("number"))
                .and_then(|n| n.as_u64())
                .map(|n| n.to_string())
        } else {
            None
        };

        let status = if let Some(result) = job.get("result").and_then(|r| r.as_str()) {
            match result {
                "SUCCESS" => "completed".to_string(),
                "FAILURE" => "failed".to_string(),
                "ABORTED" => "aborted".to_string(),
                _ => "unknown".to_string(),
            }
        } else if building {
            "building".to_string()
        } else {
            "idle".to_string()
        };

        Ok(HealthStatus {
            alive: true,
            current_run_id,
            status,
            last_ping: Some(Utc::now()),
            uptime: None, // Jenkins doesn't easily provide uptime
        })
    }
}

/// Backchannel implementation that polls a worker via HTTP.
pub struct PollingBackchannel {
    my_url: url::Url,
}

impl PollingBackchannel {
    /// Create a new polling backchannel with the specified URL.
    pub fn new(my_url: url::Url) -> Self {
        Self { my_url }
    }

    async fn get_log_id(&self, session: reqwest::Client) -> Result<String, reqwest::Error> {
        let url = self
            .my_url
            .join("log-id")
            .expect("static relative \"log-id\" always joins onto a valid base URL");
        log::info!("Fetching log ID from URL {}", url);
        let resp = session.get(url).send().await?.error_for_status()?;
        resp.text().await
    }

    async fn get_status_info(
        &self,
        session: reqwest::Client,
    ) -> Result<serde_json::Value, reqwest::Error> {
        let url = self
            .my_url
            .join("status")
            .expect("static relative \"status\" always joins onto a valid base URL");
        log::info!("Fetching status from URL {}", url);
        let resp = session.get(url).send().await?;
        resp.json().await
    }
}

#[async_trait]
impl Backchannel for PollingBackchannel {
    async fn kill(&self) -> Result<(), Error> {
        let session = reqwest::Client::new();
        let url = self
            .my_url
            .join("kill")
            .map_err(|e| Error::FatalFailure(format!("Invalid URL join: {}", e)))?;

        log::info!("Killing worker at URL {}", url);

        let response = session
            .post(url)
            .send()
            .await
            .map_err(Error::IntermediaryFailure)?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else if status == reqwest::StatusCode::NOT_IMPLEMENTED {
            Err(Error::FatalFailure(format!(
                "kill not supported by worker at {}",
                self.my_url
            )))
        } else if status == reqwest::StatusCode::GONE {
            // The worker has no run in progress.
            Err(Error::NotFound)
        } else {
            Err(Error::WorkerUnreachable(format!(
                "kill request failed with status: {}",
                status
            )))
        }
    }

    async fn terminate(&self, log_id: &RunId) -> Result<(), Error> {
        let session = reqwest::Client::new();
        let url = self
            .my_url
            .join("terminate")
            .map_err(|e| Error::FatalFailure(format!("Invalid URL join: {}", e)))?;

        log::info!("Terminating worker at URL {} for log {}", url, log_id);

        let response = session
            .post(url)
            .json(&janitor_types::api::worker::TerminateRequest {
                log_id: log_id.clone(),
            })
            .send()
            .await
            .map_err(Error::IntermediaryFailure)?;

        if response.status().is_success() {
            Ok(())
        } else {
            // Fall back to kill if terminate is not supported
            self.kill().await
        }
    }

    async fn list_log_files(&self) -> Result<Vec<String>, Error> {
        let session = reqwest::Client::new();
        let url = self
            .my_url
            .join("logs")
            .map_err(|e| Error::FatalFailure(format!("Invalid URL join: {}", e)))?;

        log::info!("Listing log files at URL {}", url);

        // Worker's /logs handler does content negotiation: HTML by
        // default, JSON when `Accept: application/json` is set
        // (`worker/src/web.rs::get_logs`). Without this header the
        // body comes back as HTML and `resp.json()` fails to parse,
        // surfacing here as the empty-log-files state on the
        // active-run page.
        let resp = session
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(Error::IntermediaryFailure)?;
        Ok(resp.json().await.map_err(Error::IntermediaryFailure)?)
    }

    async fn get_log_file(&self, name: &str) -> Result<Vec<u8>, Error> {
        let session = reqwest::Client::new();
        // `Url::join` replaces the last path segment when the base
        // has no trailing slash, so chained joins like
        // `my_url.join("logs")?.join("worker.log")` resolve to
        // `<my_url>/worker.log` (the `logs` segment is overwritten).
        // Use the trailing-slash form so the second join appends.
        let logs_url = self
            .my_url
            .join("logs/")
            .map_err(|e| Error::FatalFailure(format!("Invalid URL join: {}", e)))?;
        let url = logs_url
            .join(name)
            .map_err(|e| Error::FatalFailure(format!("Invalid log file URL join: {}", e)))?;

        log::info!("Fetching log file at URL {}", url);

        let resp = session
            .get(url)
            .send()
            .await
            .map_err(Error::IntermediaryFailure)?;
        Ok(resp
            .bytes()
            .await
            .map_err(Error::IntermediaryFailure)?
            .to_vec())
    }

    async fn ping(&self, expected_log_id: &RunId) -> Result<(), Error> {
        let session = reqwest::Client::new();

        let log_id = match self.get_log_id(session).await {
            Ok(log_id) => log_id,
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {
                return Err(Error::NotFound)
            }
            Err(e) if e.is_status() => return Err(Error::WorkerUnreachable(e.to_string())),
            Err(e) => {
                // Connection errors should be IntermediaryFailure, other errors are timeouts
                if e.is_connect() || e.is_timeout() || e.is_request() {
                    return Err(Error::IntermediaryFailure(e));
                } else {
                    return Err(Error::PingTimeout);
                }
            }
        };

        if log_id != expected_log_id.as_str() {
            return Err(Error::FatalFailure(format!(
                "Worker started processing new run {} rather than {}",
                log_id, expected_log_id
            )));
        }

        Ok(())
    }

    async fn get_health_status(&self, expected_log_id: &RunId) -> Result<HealthStatus, Error> {
        let session = reqwest::Client::new();

        // Try to get detailed status first
        if let Ok(status_info) = self.get_status_info(session.clone()).await {
            let current_log_id = status_info
                .get("current_run_id")
                .and_then(|id| id.as_str())
                .map(|s| s.to_string());

            let alive = status_info
                .get("alive")
                .and_then(|a| a.as_bool())
                .unwrap_or(false);

            let status = status_info
                .get("status")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());

            let uptime = status_info
                .get("uptime_seconds")
                .and_then(|u| u.as_u64())
                .map(Duration::from_secs);

            let final_status = match status.as_deref() {
                Some("processing") | Some("building") | Some("running") => {
                    if current_log_id.as_deref() == Some(expected_log_id.as_str()) {
                        "running".to_string()
                    } else {
                        "different-run".to_string()
                    }
                }
                Some(s) => s.to_string(),
                None => {
                    if alive && current_log_id.as_deref() == Some(expected_log_id.as_str()) {
                        "running".to_string()
                    } else if alive {
                        "different-run".to_string()
                    } else {
                        "unknown".to_string()
                    }
                }
            };

            return Ok(HealthStatus {
                alive,
                current_run_id: current_log_id,
                status: final_status,
                last_ping: Some(Utc::now()),
                uptime,
            });
        }

        // Fall back to basic ping-based health check
        match self.get_log_id(session).await {
            Ok(log_id) => {
                let alive = log_id == expected_log_id.as_str();
                Ok(HealthStatus {
                    alive,
                    current_run_id: Some(log_id),
                    status: if alive { "running" } else { "different-run" }.to_string(),
                    last_ping: Some(Utc::now()),
                    uptime: None,
                })
            }
            // A 404 means the worker is up but has no run in progress.
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => Ok(HealthStatus {
                alive: false,
                current_run_id: None,
                status: "not-found".to_string(),
                last_ping: Some(Utc::now()),
                uptime: None,
            }),
            Err(_) => Ok(HealthStatus {
                alive: false,
                current_run_id: None,
                status: "unreachable".to_string(),
                last_ping: Some(Utc::now()),
                uptime: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for the backchannel implementations that verify actual
    //! behavior (not just "unreachable server returns Err").

    use crate::backchannel::{Backchannel, HealthStatus, JenkinsBackchannel, PollingBackchannel};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use chrono::Utc;
    use url::Url;

    /// Serve `app` on a free local port. Return a polling backchannel to it and its base URL.
    async fn polling_backchannel_for(app: axum::Router) -> (PollingBackchannel, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (PollingBackchannel::new(Url::parse(&base).unwrap()), base)
    }

    /// Jenkins only exposes a single log file (`worker.log`) via the
    /// progressiveText endpoint. `list_log_files` should reflect that
    /// without hitting the network.
    #[tokio::test]
    async fn jenkins_list_log_files_returns_only_worker_log() {
        let base_url = Url::parse("http://jenkins.invalid").unwrap();
        let backchannel = JenkinsBackchannel::new(base_url);

        let files = backchannel.list_log_files().await.unwrap();
        assert_eq!(files, vec!["worker.log".to_string()]);
    }

    /// `HealthStatus` is exchanged with the watchdog through Redis; the
    /// serde round-trip must be stable for all fields.
    #[test]
    fn health_status_round_trip() {
        let original = HealthStatus {
            alive: true,
            current_run_id: Some("run-1".to_string()),
            status: "healthy".to_string(),
            last_ping: Some(Utc::now()),
            uptime: Some(std::time::Duration::from_secs(3600)),
        };

        let json = serde_json::to_string(&original).unwrap();
        let parsed: HealthStatus = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.alive, original.alive);
        assert_eq!(parsed.current_run_id, original.current_run_id);
        assert_eq!(parsed.status, original.status);
        assert_eq!(parsed.last_ping, original.last_ping);
        assert_eq!(parsed.uptime, original.uptime);
    }

    /// A polling backchannel pointed at a non-routable IP should time out
    /// well within a minute rather than hanging. Uses the reserved TEST-NET
    /// address 192.0.2.1; the ping call bounds work with an internal timeout.
    #[tokio::test]
    async fn polling_backchannel_ping_times_out_promptly() {
        let base_url = Url::parse("http://192.0.2.1:8080").unwrap();
        let backchannel = PollingBackchannel::new(base_url);

        let start = std::time::Instant::now();
        let result = backchannel
            .ping(&janitor_types::RunId::new("run-1").unwrap())
            .await;
        let elapsed = start.elapsed();

        assert!(result.is_err(), "ping to non-routable host should error");
        assert!(
            elapsed.as_secs() < 90,
            "ping took {}s, expected timeout under 90s",
            elapsed.as_secs()
        );
    }

    /// An idle worker's 404 body from `/log-id` is not a run id.
    #[tokio::test]
    async fn polling_health_status_idle_worker_is_not_found() {
        let app = axum::Router::new().route(
            "/log-id",
            get(|| async { (StatusCode::NOT_FOUND, "no run in progress") }),
        );
        let (backchannel, _) = polling_backchannel_for(app).await;

        let health = backchannel
            .get_health_status(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap();
        assert_eq!(
            (health.alive, health.current_run_id, health.status),
            (false, None, "not-found".to_string())
        );

        let result = backchannel
            .ping(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .map_err(|e| e.to_string());
        assert_eq!(result, Err("Job not found".to_string()));
    }

    /// Any other error status from `/log-id` is not a run id either.
    #[tokio::test]
    async fn polling_health_status_server_error_is_unreachable() {
        let app = axum::Router::new().route(
            "/log-id",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "oops") }),
        );
        let (backchannel, base) = polling_backchannel_for(app).await;

        let health = backchannel
            .get_health_status(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap();
        assert_eq!(
            (health.alive, health.current_run_id, health.status),
            (false, None, "unreachable".to_string())
        );

        let result = backchannel
            .ping(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .map_err(|e| e.to_string());
        assert_eq!(
            result,
            Err(format!(
                "Worker unreachable: HTTP status server error (500 Internal Server Error) for url ({base}log-id)"
            ))
        );
    }

    /// A 200 from `/log-id` is still read as the worker's current run id.
    #[tokio::test]
    async fn polling_health_status_reads_log_id_on_success() {
        let app = axum::Router::new().route("/log-id", get(|| async { "run-1" }));
        let (backchannel, _) = polling_backchannel_for(app).await;

        let health = backchannel
            .get_health_status(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap();
        assert_eq!(
            (health.alive, health.current_run_id, health.status),
            (true, Some("run-1".to_string()), "running".to_string())
        );
        backchannel
            .ping(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap();

        let health = backchannel
            .get_health_status(&janitor_types::RunId::new("run-2").unwrap())
            .await
            .unwrap();
        assert_eq!(
            (health.alive, health.current_run_id, health.status),
            (
                false,
                Some("run-1".to_string()),
                "different-run".to_string()
            )
        );
        let result = backchannel
            .ping(&janitor_types::RunId::new("run-2").unwrap())
            .await
            .map_err(|e| e.to_string());
        assert_eq!(
            result,
            Err(
                "Fatal failure: Worker started processing new run run-1 rather than run-2"
                    .to_string()
            )
        );
    }

    /// A 501 answer to `/kill` makes `kill` and `terminate` fail.
    #[tokio::test]
    async fn polling_kill_not_supported_is_error() {
        let app = axum::Router::new().route(
            "/kill",
            post(|| async { (StatusCode::NOT_IMPLEMENTED, "kill is not yet supported") }),
        );
        let (backchannel, base) = polling_backchannel_for(app).await;
        let expected = Err(format!(
            "Fatal failure: kill not supported by worker at {base}"
        ));

        assert_eq!(
            backchannel.kill().await.map_err(|e| e.to_string()),
            expected
        );
        assert_eq!(
            backchannel
                .terminate(&janitor_types::RunId::new("run-1").unwrap())
                .await
                .map_err(|e| e.to_string()),
            expected
        );
    }

    /// A worker without a run answers `/kill` with 410.
    #[tokio::test]
    async fn polling_kill_without_run_is_not_found() {
        let app = axum::Router::new().route(
            "/kill",
            post(|| async { (StatusCode::GONE, "no run in progress") }),
        );
        let (backchannel, _) = polling_backchannel_for(app).await;

        let result = backchannel.kill().await.map_err(|e| e.to_string());
        assert_eq!(result, Err("Job not found".to_string()));
    }

    /// Any other error status from `/kill` is an error too.
    #[tokio::test]
    async fn polling_kill_server_error_is_unreachable() {
        let app = axum::Router::new().route(
            "/kill",
            post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "oops") }),
        );
        let (backchannel, _) = polling_backchannel_for(app).await;

        let result = backchannel.kill().await.map_err(|e| e.to_string());
        assert_eq!(
            result,
            Err(
                "Worker unreachable: kill request failed with status: 500 Internal Server Error"
                    .to_string()
            )
        );
    }

    /// A 2xx answer from `/kill` is still a success.
    #[tokio::test]
    async fn polling_kill_success_is_ok() {
        let app = axum::Router::new().route("/kill", post(|| async { "killed" }));
        let (backchannel, _) = polling_backchannel_for(app).await;

        backchannel.kill().await.unwrap();
        backchannel
            .terminate(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap();
    }
}
