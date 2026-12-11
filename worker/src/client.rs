use crate::get_build_arch;
use backoff::ExponentialBackoff;
use janitor_types::api::runner::FinishResponse;
use janitor_types::api::worker::{Assignment, Metadata};
use janitor_types::{Campaign, CodebaseName, RunId};
use reqwest::multipart::{Form, Part};
use reqwest::{Response, StatusCode, Url};
use reqwest_middleware::{ClientWithMiddleware, Error as ReqwestError};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::path::Path;

const ASSIGNMENT_FAILED_COUNT: &str = "assignment_failed_count_total";
const UPLOAD_RESULT_RETRIES: &str = "upload_result_retries_total";

/// Describe the client's counters and start them at zero.
pub fn register_metrics() {
    metrics::describe_counter!(ASSIGNMENT_FAILED_COUNT, "Failed to obtain assignment");
    metrics::describe_counter!(UPLOAD_RESULT_RETRIES, "Number of result upload retries.");
    metrics::counter!(ASSIGNMENT_FAILED_COUNT).increment(0);
    metrics::counter!(UPLOAD_RESULT_RETRIES).increment(0);
}

#[derive(Debug)]
pub enum AssignmentError {
    Failure(String),
    EmptyQueue,
}

impl std::fmt::Display for AssignmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            AssignmentError::Failure(msg) => write!(f, "AssignmentError: {}", msg),
            AssignmentError::EmptyQueue => write!(f, "AssignmentError: EmptyQueue"),
        }
    }
}

impl std::error::Error for AssignmentError {}

/// How the runner can reach the worker while the run is in progress.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Backchannel<'a> {
    Http { url: &'a Url },
    Jenkins { url: &'a Url },
}

/// Body of a request to the runner for a new assignment.
#[derive(Debug, Serialize)]
struct AssignmentRequest<'a> {
    node: &'a str,
    archs: Vec<String>,
    worker_link: Option<&'a Url>,
    backchannel: Option<Backchannel<'a>>,
    codebase: Option<&'a CodebaseName>,
    campaign: Option<&'a Campaign>,
}

use janitor_types::api::runner::ReasonResponse;

/// Get an assignment from the queue.
pub async fn get_assignment_raw(
    session: &ClientWithMiddleware,
    credentials: &Credentials,
    my_url: Option<&Url>,
    base_url: &Url,
    node_name: &str,
    jenkins_build_url: Option<&Url>,
    codebase: Option<&CodebaseName>,
    campaign: Option<&Campaign>,
) -> Result<serde_json::Value, AssignmentError> {
    let assign_url = base_url
        .join("active-runs")
        .map_err(|e| AssignmentError::Failure(format!("Failed to build assignment URL: {}", e)))?;
    let build_arch = match get_build_arch() {
        Ok(arch) => arch,
        Err(e) => {
            return Err(AssignmentError::Failure(format!(
                "Failed to get build arch: {}",
                e
            )))
        }
    };
    let backchannel = my_url
        .map(|url| Backchannel::Http { url })
        .or_else(|| jenkins_build_url.map(|url| Backchannel::Jenkins { url }));
    let request = AssignmentRequest {
        node: node_name,
        archs: vec![build_arch],
        worker_link: jenkins_build_url.or(my_url),
        backchannel,
        codebase,
        campaign,
    };
    async fn send_assignment_request(
        session: ClientWithMiddleware,
        assign_url: Url,
        credentials: &Credentials,
        request: &AssignmentRequest<'_>,
    ) -> Result<Response, ReqwestError> {
        let mut builder = session.post(assign_url);
        builder = credentials.set_credentials(builder);
        builder = builder.header("Content-Type", "application/json");
        log::debug!("Sending assignment request: {:?}", request);
        builder = builder.json(request);
        builder.send().await
    }
    let op = || async {
        let session = session.clone();
        let assign_url = assign_url.clone();
        match send_assignment_request(session, assign_url, credentials, &request).await {
            Ok(resp) => {
                if resp.status().as_u16() == StatusCode::CREATED {
                    let data = resp.json::<serde_json::Value>().await.map_err(|e| {
                        backoff::Error::Permanent(AssignmentError::Failure(format!(
                            "Failed to parse assignment response: {}",
                            e
                        )))
                    })?;
                    Ok(data)
                } else if resp.status().as_u16() == 503 {
                    let body = resp.json::<ReasonResponse>().await.map_err(|e| {
                        backoff::Error::Permanent(AssignmentError::Failure(format!(
                            "Failed to parse assignment response: {}",
                            e
                        )))
                    })?;
                    if body.reason == "queue empty" {
                        Err(backoff::Error::Permanent(AssignmentError::EmptyQueue))
                    } else {
                        Err(backoff::Error::transient(AssignmentError::Failure(
                            format!("Failed to get assignment: {:?}", body),
                        )))
                    }
                } else if resp.status().is_server_error() {
                    Err(backoff::Error::transient(AssignmentError::Failure(
                        format!("Failed to get assignment: {:?}", resp),
                    )))
                } else {
                    let status = resp.status();
                    let data = resp.text().await.map_err(|e| {
                        backoff::Error::permanent(AssignmentError::Failure(format!(
                            "Failed to read assignment response: {}",
                            e
                        )))
                    })?;
                    Err(backoff::Error::permanent(AssignmentError::Failure(
                        format!("{}: {}", status, data),
                    )))
                }
            }
            Err(e) => Err(backoff::Error::transient(AssignmentError::Failure(
                e.to_string(),
            ))),
        }
    };
    let assignment = backoff::future::retry_notify(ExponentialBackoff::default(), op, |_, _| {
        metrics::counter!(ASSIGNMENT_FAILED_COUNT).increment(1)
    })
    .await?;
    log::debug!("Got assignment: {:?}", assignment);
    Ok(assignment)
}

/// Get an assignment from the queue.
///
/// # Arguments
/// * `session` - A reqwest session.
/// * `credentials` - Credentials for the server.
/// * `my_url` - The URL of the worker.
/// * `base_url` - The base URL of the server.
/// * `node_name` - The name of the node.
/// * `jenkins_build_url` - The URL of the Jenkins build.
/// * `codebase` - Request an assignment for a specific codebase.
/// * `campaign` - Request an assignment for a specific campaign.
///
/// # Returns
///
/// An assignment.
pub async fn get_assignment(
    session: &ClientWithMiddleware,
    credentials: &Credentials,
    my_url: Option<&Url>,
    base_url: &Url,
    node_name: &str,
    jenkins_build_url: Option<&Url>,
    codebase: Option<&CodebaseName>,
    campaign: Option<&Campaign>,
) -> Result<Assignment, AssignmentError> {
    let assignment = get_assignment_raw(
        session,
        credentials,
        my_url,
        base_url,
        node_name,
        jenkins_build_url,
        codebase,
        campaign,
    )
    .await?;
    serde_json::from_value(assignment)
        .map_err(|e| AssignmentError::Failure(format!("Failed to parse assignment: {}", e)))
}

pub struct Client {
    client: ClientWithMiddleware,
    base_url: Url,
    credentials: Credentials,
}

pub enum Credentials {
    None,
    Bearer {
        token: String,
    },
    Basic {
        username: String,
        password: Option<String>,
    },
}

impl Credentials {
    fn set_credentials(
        &self,
        builder: reqwest_middleware::RequestBuilder,
    ) -> reqwest_middleware::RequestBuilder {
        match self {
            Credentials::None => builder,
            Credentials::Basic { username, password } => {
                builder.basic_auth(username, password.as_ref())
            }
            Credentials::Bearer { token } => builder.bearer_auth(token),
        }
    }

    pub fn from_url(url: &Url) -> Self {
        let mut credentials = Credentials::None;
        if !url.username().is_empty() {
            let password = url.password().map(|p| p.to_string());
            credentials = Credentials::Basic {
                username: url.username().to_string(),
                password,
            };
        }
        credentials
    }

    /// Let Breezy use these credentials for `host`, so that pushes to the
    /// VCS stores behind the runner authenticate. Only Basic credentials
    /// are handed to Breezy.
    pub fn register_with_breezy(
        &self,
        host: url::Host<&str>,
    ) -> Result<(), Box<breezyshim::error::Error>> {
        let Credentials::Basic { username, password } = self else {
            return Ok(());
        };
        breezyshim::config::credential_store_registry().register_fallback(
            "janitor-worker",
            Box::new(WorkerCredentialStore {
                host: host.to_owned(),
                username: username.clone(),
                password: password.clone(),
            }),
        )?;
        Ok(())
    }
}

struct WorkerCredentialStore {
    host: url::Host<String>,
    username: String,
    password: Option<String>,
}

impl breezyshim::config::CredentialStore for WorkerCredentialStore {
    fn get_credentials(
        &self,
        scheme: &str,
        host: &str,
        port: Option<i64>,
        _user: Option<&str>,
        path: Option<&str>,
        realm: Option<&str>,
    ) -> breezyshim::Result<Option<breezyshim::config::Credentials>> {
        let matches = match &self.host {
            url::Host::Ipv6(ip) => host.parse::<std::net::Ipv6Addr>() == Ok(*ip),
            other => host == other.to_string(),
        };
        if !matches {
            return Ok(None);
        }
        Ok(Some(breezyshim::config::Credentials {
            scheme: Some(scheme.to_string()),
            username: Some(self.username.clone()),
            password: self.password.clone(),
            host: Some(host.to_string()),
            port,
            path: path.map(|p| p.to_string()),
            realm: realm.map(|r| r.to_string()),
            verify_certificates: Some(true),
        }))
    }
}

impl Client {
    pub fn new(
        base_url: Url,
        credentials: Credentials,
        user_agent: &str,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let inner = reqwest::Client::builder()
            .user_agent(user_agent)
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {}", e))?;
        Ok(Self {
            client: janitor::http::client_from(inner),
            base_url,
            credentials,
        })
    }

    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    pub async fn get_assignment(
        &self,
        my_url: Option<&Url>,
        node_name: &str,
        jenkins_build_url: Option<&Url>,
        codebase: Option<&CodebaseName>,
        campaign: Option<&Campaign>,
    ) -> Result<Assignment, AssignmentError> {
        get_assignment(
            &self.client,
            &self.credentials,
            my_url,
            &self.base_url,
            node_name,
            jenkins_build_url,
            codebase,
            campaign,
        )
        .await
    }

    pub async fn get_assignment_raw(
        &self,
        my_url: Option<&Url>,
        node_name: &str,
        jenkins_build_url: Option<&Url>,
        codebase: Option<&CodebaseName>,
        campaign: Option<&Campaign>,
    ) -> Result<serde_json::Value, AssignmentError> {
        get_assignment_raw(
            &self.client,
            &self.credentials,
            my_url,
            &self.base_url,
            node_name,
            jenkins_build_url,
            codebase,
            campaign,
        )
        .await
    }

    pub async fn upload_results(
        &self,
        run_id: &RunId,
        metadata: &Metadata,
        output_directory: Option<&Path>,
    ) -> Result<FinishResponse, UploadFailure> {
        upload_results(
            &self.client,
            &self.credentials,
            &self.base_url,
            run_id,
            metadata,
            output_directory,
        )
        .await
    }
}

/// A multipart form ready to be uploaded, plus the set of filenames it contains.
#[derive(Debug)]
pub struct BundleInfo {
    pub form: Form,
    pub filenames: std::collections::HashSet<String>,
}

/// Build a multipart form containing `metadata` and every file directly under `directory`.
///
/// Files are attached as streaming parts so the whole bundle never has to be held in memory.
pub async fn bundle_results<'a>(
    metadata: &'a Metadata,
    directory: Option<&'a Path>,
) -> Result<BundleInfo, Box<dyn Error + Send + Sync>> {
    let mut form = Form::new();
    let mut filenames = std::collections::HashSet::new();

    let json_part = Part::text(serde_json::to_string(metadata)?)
        .file_name("result.json")
        .mime_str("application/json")?;
    form = form.part("metadata", json_part);

    if let Some(directory) = directory {
        let mut dir = tokio::fs::read_dir(directory).await?;
        while let Some(entry) = dir.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                continue;
            }
            // read_dir yields bare basenames, which is what the runner requires.
            let file_name = entry
                .file_name()
                .into_string()
                .map_err(|name| format!("Output file name {:?} is not valid UTF-8", name))?;
            filenames.insert(file_name.clone());

            let file = tokio::fs::File::open(entry.path()).await?;
            let file_size = file.metadata().await?.len();
            let buffer_size = if file_size > 1024 * 1024 {
                64 * 1024
            } else {
                8 * 1024
            };

            let stream = tokio_util::io::ReaderStream::with_capacity(file, buffer_size);
            let body = reqwest::Body::wrap_stream(stream);
            let part = Part::stream_with_length(body, file_size)
                .file_name(file_name)
                .mime_str("application/octet-stream")?;
            form = form.part("file", part);
        }
    }

    Ok(BundleInfo { form, filenames })
}

#[derive(Debug)]
pub struct UploadFailure(String);

impl std::fmt::Display for UploadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for UploadFailure {}

fn send_error_to_backoff(e: ReqwestError) -> backoff::Error<UploadFailure> {
    let failure = UploadFailure(format!("Error creating multipart: {}", e));
    // Request errors (connect, timeout, dropped connection) can pass on a
    // retry; middleware errors indicate a bug and are not retriable.
    match e {
        ReqwestError::Reqwest(e) if e.is_request() => backoff::Error::transient(failure),
        _ => backoff::Error::permanent(failure),
    }
}

pub async fn upload_results(
    client: &ClientWithMiddleware,
    credentials: &Credentials,
    base_url: &Url,
    run_id: &RunId,
    metadata: &Metadata,
    output_directory: Option<&Path>,
) -> Result<FinishResponse, UploadFailure> {
    upload_results_via(
        client,
        |request| client.execute(request),
        credentials,
        base_url,
        run_id,
        metadata,
        output_directory,
    )
    .await
}

/// Like [`upload_results`], but hands each built request to `send`.
async fn upload_results_via<F, Fut>(
    client: &ClientWithMiddleware,
    send: F,
    credentials: &Credentials,
    base_url: &Url,
    run_id: &RunId,
    metadata: &Metadata,
    output_directory: Option<&Path>,
) -> Result<FinishResponse, UploadFailure>
where
    F: Fn(reqwest::Request) -> Fut,
    Fut: std::future::Future<Output = Result<Response, ReqwestError>>,
{
    backoff::future::retry_notify(ExponentialBackoff::default(), || async {
        let finish_url = base_url
            .join(&format!("active-runs/{}/finish", run_id))
            .map_err(|e| UploadFailure(format!("Error building finish URL: {}", e)))?;
        log::info!("Uploading results to {}", &finish_url);
        let builder = client.post(finish_url).timeout(std::time::Duration::from_secs(60));
        let builder = credentials.set_credentials(builder);
        log::debug!("Uploading results: {}", serde_json::to_string(metadata).unwrap());
        let bundle_info = bundle_results(metadata, output_directory)
            .await
            .map_err(|e| {
                backoff::Error::permanent(UploadFailure(format!("Error creating multipart: {}", e)))
            })?;
        let response = async { send(builder.multipart(bundle_info.form).build()?).await }
            .await
            .map_err(send_error_to_backoff)?;

        match response.status() {
            StatusCode::NOT_FOUND => {
                let body = response.json::<ReasonResponse>().await.map_err(|e| {
                    backoff::Error::permanent(UploadFailure(format!(
                        "Error parsing 404 response: {}",
                        e
                    )))
                })?;
                Err(backoff::Error::permanent(UploadFailure(body.reason)))
            }
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE => {
                let status = response.status();
                let text = response.text().await.map_err(|e| {
                    backoff::Error::transient(UploadFailure(format!(
                        "Error reading response text for {}: {}",
                        status,
                        e
                    )))
                })?;
                Err(backoff::Error::transient(UploadFailure(format!(
                    "RetriableResultUploadFailure: Unable to submit result: {}: {}",
                    text, status
                ))))
            }
            StatusCode::OK | StatusCode::CREATED => {
                let finish = response.json::<FinishResponse>().await.map_err(|e| {
                    backoff::Error::permanent(UploadFailure(format!(
                        "Error parsing response: {}",
                        e
                    )))
                })?;
                if output_directory.is_some() {
                    // Use the filenames we already collected during bundle creation
                    let local_filenames = &bundle_info.filenames;

                    let runner_filenames: std::collections::HashSet<_> =
                        finish.filenames.iter().cloned().collect();

                    if local_filenames != &runner_filenames {
                        log::warn!(
                        "Difference between local filenames and runner reported filenames: {:?} != {:?}",
                        local_filenames,
                        runner_filenames
                    );
                    }
                }

                Ok(finish)
            }
            _ => {
                let status = response.status();
                let text = response.text().await.map_err(|e| {
                    backoff::Error::permanent(UploadFailure(format!(
                        "Error reading response text for {}: {}",
                        status,
                        e
                    )))
                })?;
                log::warn!("Error uploading results: {}: {}", status, text);
                // 4xx means the runner rejected the request (e.g. 409
                // Conflict when the run was already stored); no point
                // retrying. 5xx and connection errors stay transient.
                if status.is_client_error() {
                    Err(backoff::Error::permanent(UploadFailure(format!(
                        "ResultUploadFailure: terminal {}: {}",
                        status, text
                    ))))
                } else {
                    Err(backoff::Error::transient(UploadFailure(format!(
                        "ResultUploadFailure: Unable to submit result: {}: {}",
                        text, status
                    ))))
                }
            }
        }
    }, |_, _| metrics::counter!(UPLOAD_RESULT_RETRIES).increment(1)).await
}

pub async fn abort_run(client: &Client, run_id: &RunId, metadata: &Metadata, description: &str) {
    let mut metadata: Metadata = metadata.clone();
    metadata.code = Some("aborted".to_string());
    metadata.description = Some(description.to_string());
    metadata.finish_time = Some(chrono::Utc::now());

    match client.upload_results(run_id, &metadata, None).await {
        Ok(_) => {}
        Err(e) => {
            log::warn!("Result upload for abort of {} failed: {}", run_id, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path as AxumPath, State},
        http::StatusCode as AxumStatus,
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use janitor_service::testing::{capture, capture_local, Snapshot, Value};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tower::ServiceExt;

    #[test]
    fn worker_credential_store_only_answers_for_its_host() {
        use breezyshim::config::CredentialStore;
        let store = WorkerCredentialStore {
            host: url::Host::Domain("runner.example.com".to_string()),
            username: "worker1".to_string(),
            password: Some("secret".to_string()),
        };
        let creds = store
            .get_credentials("https", "runner.example.com", None, None, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(creds.username.as_deref(), Some("worker1"));
        assert_eq!(creds.password.as_deref(), Some("secret"));
        assert!(store
            .get_credentials("https", "github.com", None, None, None, None)
            .unwrap()
            .is_none());
        for (host, asked) in [
            ("[2001:db8::1]", "2001:db8::1"),
            ("[::ffff:192.0.2.1]", "::ffff:c000:201"),
        ] {
            let store = WorkerCredentialStore {
                host: url::Host::parse(host).unwrap(),
                username: "worker1".to_string(),
                password: None,
            };
            let creds = store
                .get_credentials("https", asked, None, None, None, None)
                .unwrap()
                .unwrap();
            assert_eq!(creds.username.as_deref(), Some("worker1"));
        }
    }

    #[test]
    fn assignment_request_wire_format() {
        let url: Url = "http://worker.example.com:8080/".parse().unwrap();
        let codebase = CodebaseName::new("foo").unwrap();
        let request = AssignmentRequest {
            node: "node1",
            archs: vec!["amd64".to_string()],
            worker_link: Some(&url),
            backchannel: Some(Backchannel::Http { url: &url }),
            codebase: Some(&codebase),
            campaign: None,
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "node": "node1",
                "archs": ["amd64"],
                "worker_link": "http://worker.example.com:8080/",
                "backchannel": {"kind": "http", "url": "http://worker.example.com:8080/"},
                "codebase": "foo",
                "campaign": null,
            })
        );
    }

    #[test]
    fn assignment_request_without_backchannel() {
        let request = AssignmentRequest {
            node: "node1",
            archs: vec!["amd64".to_string()],
            worker_link: None,
            backchannel: None,
            codebase: None,
            campaign: None,
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "node": "node1",
                "archs": ["amd64"],
                "worker_link": null,
                "backchannel": null,
                "codebase": null,
                "campaign": null,
            })
        );
    }

    #[test]
    fn jenkins_backchannel_wire_format() {
        let url: Url = "https://jenkins.example.com/job/1/".parse().unwrap();
        assert_eq!(
            serde_json::to_value(Backchannel::Jenkins { url: &url }).unwrap(),
            serde_json::json!({"kind": "jenkins", "url": "https://jenkins.example.com/job/1/"})
        );
    }

    #[tokio::test]
    async fn bundle_results_without_directory_has_only_metadata() {
        let metadata = Metadata::default();
        let bundle = bundle_results(&metadata, None).await.unwrap();
        assert!(bundle.filenames.is_empty());
    }

    #[tokio::test]
    async fn bundle_results_with_empty_directory_has_only_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let metadata = Metadata::default();
        let bundle = bundle_results(&metadata, Some(tmp.path())).await.unwrap();
        assert!(bundle.filenames.is_empty());
    }

    #[tokio::test]
    async fn bundle_results_rejects_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        let metadata = Metadata::default();
        let err = bundle_results(&metadata, Some(&missing)).await.unwrap_err();
        let err = err.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn bundle_results_collects_regular_files_and_skips_directories() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp.path().join("a.log"), b"aaa")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("b.txt"), b"bbbb")
            .await
            .unwrap();
        tokio::fs::create_dir(tmp.path().join("subdir"))
            .await
            .unwrap();

        let metadata = Metadata::default();
        let bundle = bundle_results(&metadata, Some(tmp.path())).await.unwrap();

        let expected: std::collections::HashSet<String> =
            ["a.log", "b.txt"].iter().map(|s| s.to_string()).collect();
        assert_eq!(bundle.filenames, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bundle_results_rejects_non_utf8_filenames() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let name = std::ffi::OsStr::from_bytes(b"bad\xff.log");
        tokio::fs::write(tmp.path().join(name), b"x").await.unwrap();

        let metadata = Metadata::default();
        let err = bundle_results(&metadata, Some(tmp.path()))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Output file name \"bad\\xFF.log\" is not valid UTF-8"
        );
    }

    #[derive(Clone)]
    struct MockState {
        status: AxumStatus,
        body: serde_json::Value,
        hits: Arc<AtomicUsize>,
        /// Answer this many requests with a 502 before answering with
        /// `status` and `body`.
        fail_first: usize,
    }

    async fn mock_finish(
        AxumPath(_run_id): AxumPath<RunId>,
        State(state): State<MockState>,
        _body: axum::body::Bytes,
    ) -> impl IntoResponse {
        if state.hits.fetch_add(1, Ordering::SeqCst) < state.fail_first {
            return (
                AxumStatus::BAD_GATEWAY,
                Json(ReasonResponse::new("unavailable")),
            )
                .into_response();
        }
        (state.status, Json(state.body.clone())).into_response()
    }

    /// Run `upload_results` against a mock runner, driven with `oneshot`.
    async fn upload_to_mock(
        state: MockState,
        run_id: &str,
    ) -> Result<FinishResponse, UploadFailure> {
        let app = Router::new()
            .route("/active-runs/{run_id}/finish", post(mock_finish))
            .with_state(state);
        let send = |request: reqwest::Request| {
            let app = app.clone();
            async move {
                let request: axum::http::Request<reqwest::Body> = request.try_into()?;
                let response = app
                    .oneshot(request.map(axum::body::Body::new))
                    .await
                    .unwrap();
                let (parts, body) = response.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                Ok(Response::from(axum::http::Response::from_parts(
                    parts, body,
                )))
            }
        };
        upload_results_via(
            &janitor::http::client(),
            send,
            &Credentials::None,
            &"http://runner.invalid/".parse().unwrap(),
            &RunId::new(run_id).unwrap(),
            &Metadata::default(),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn upload_results_success_returns_parsed_json() {
        let hits = Arc::new(AtomicUsize::new(0));
        let state = MockState {
            status: AxumStatus::OK,
            body: serde_json::json!({
                "id": "run-1",
                "filenames": [],
                "logs": [],
                "artifacts": [],
                "result": {"code": "success"},
            }),
            hits: hits.clone(),
            fail_first: 0,
        };
        let (result, snapshot) = capture_local(upload_to_mock(state, "run-1")).await;

        assert_eq!(
            result.expect("expected success"),
            FinishResponse {
                id: RunId::new("run-1").unwrap(),
                filenames: vec![],
                logs: vec![],
                artifacts: Some(vec![]),
                result: serde_json::json!({"code": "success"}),
            }
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(snapshot, Snapshot::new());
    }

    #[tokio::test]
    async fn upload_results_5xx_is_retried() {
        let finish = FinishResponse {
            id: RunId::new("run-1").unwrap(),
            filenames: vec![],
            logs: vec![],
            artifacts: Some(vec![]),
            result: serde_json::Value::Null,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let state = MockState {
            status: AxumStatus::OK,
            body: serde_json::to_value(&finish).unwrap(),
            hits: hits.clone(),
            fail_first: 2,
        };
        let (result, snapshot) = capture_local(upload_to_mock(state, "run-1")).await;

        assert_eq!(result.unwrap(), finish);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(
            snapshot,
            Snapshot::from([(UPLOAD_RESULT_RETRIES.to_string(), Value::Counter(2))])
        );
    }

    #[tokio::test]
    async fn upload_results_4xx_is_permanent_and_not_retried() {
        let hits = Arc::new(AtomicUsize::new(0));
        let state = MockState {
            status: AxumStatus::CONFLICT,
            body: serde_json::json!({"reason": "already-processed"}),
            hits: hits.clone(),
            fail_first: 0,
        };
        let (result, snapshot) = capture_local(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            upload_to_mock(state, "run-2"),
        ))
        .await;
        let err = result
            .expect("should not exceed timeout, i.e. should not retry")
            .expect_err("4xx should surface as an error");

        assert!(
            err.to_string().contains("terminal"),
            "expected terminal error message, got: {}",
            err
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "4xx must not trigger a retry"
        );
        assert_eq!(snapshot, Snapshot::new());
    }

    #[tokio::test]
    async fn upload_results_404_is_permanent_with_reason() {
        let hits = Arc::new(AtomicUsize::new(0));
        let state = MockState {
            status: AxumStatus::NOT_FOUND,
            body: serde_json::json!({"reason": "unknown-run"}),
            hits: hits.clone(),
            fail_first: 0,
        };
        let (result, snapshot) = capture_local(tokio::time::timeout(
            std::time::Duration::from_secs(5),
            upload_to_mock(state, "run-3"),
        ))
        .await;
        let err = result
            .expect("should not exceed timeout")
            .expect_err("404 should surface as an error");

        assert_eq!(err.to_string(), "unknown-run");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(snapshot, Snapshot::new());
    }

    #[test]
    fn register_metrics_starts_the_counters_at_zero() {
        let snapshot = capture(register_metrics);
        assert_eq!(
            snapshot,
            Snapshot::from([
                (ASSIGNMENT_FAILED_COUNT.to_string(), Value::Counter(0)),
                (UPLOAD_RESULT_RETRIES.to_string(), Value::Counter(0)),
            ])
        );
    }

    /// The part of an assignment these tests look at.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct AssignmentId {
        id: RunId,
    }

    /// Ask a runner that gives `failures` in turn, then the assignment
    /// `run-1`, for an assignment.
    async fn get_assignment_from(
        failures: Vec<(AxumStatus, ReasonResponse)>,
    ) -> (Result<serde_json::Value, AssignmentError>, usize, Snapshot) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        let app = Router::new().route(
            "/active-runs",
            post(move || {
                let response = match failures.get(counted.fetch_add(1, Ordering::SeqCst)) {
                    Some((status, reason)) => (*status, Json(reason.clone())).into_response(),
                    None => (
                        AxumStatus::CREATED,
                        Json(AssignmentId {
                            id: RunId::new("run-1").unwrap(),
                        }),
                    )
                        .into_response(),
                };
                async move { response }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url: Url = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (result, snapshot) = capture_local(get_assignment_raw(
            &janitor::http::client(),
            &Credentials::None,
            None,
            &base_url,
            "node-a",
            None,
            None,
            None,
        ))
        .await;
        (result, hits.load(Ordering::SeqCst), snapshot)
    }

    #[tokio::test]
    async fn get_assignment_retries_server_errors() {
        let (result, hits, snapshot) = get_assignment_from(vec![
            (AxumStatus::SERVICE_UNAVAILABLE, ReasonResponse::new("busy")),
            (
                AxumStatus::INTERNAL_SERVER_ERROR,
                ReasonResponse::new("database error"),
            ),
        ])
        .await;
        assert_eq!(
            serde_json::from_value::<AssignmentId>(result.unwrap()).unwrap(),
            AssignmentId {
                id: RunId::new("run-1").unwrap()
            }
        );
        assert_eq!(hits, 3);
        assert_eq!(
            snapshot,
            Snapshot::from([(ASSIGNMENT_FAILED_COUNT.to_string(), Value::Counter(2))])
        );
    }

    #[tokio::test]
    async fn get_assignment_empty_queue_is_not_retried() {
        let (result, hits, snapshot) = get_assignment_from(vec![(
            AxumStatus::SERVICE_UNAVAILABLE,
            ReasonResponse::new("queue empty"),
        )])
        .await;
        assert!(matches!(result, Err(AssignmentError::EmptyQueue)));
        assert_eq!(hits, 1);
        assert_eq!(snapshot, Snapshot::new());
    }

    #[tokio::test]
    async fn get_assignment_refused_is_not_retried() {
        let (result, hits, snapshot) = get_assignment_from(vec![(
            AxumStatus::UNAUTHORIZED,
            ReasonResponse::new("bad credentials"),
        )])
        .await;
        assert!(matches!(result, Err(AssignmentError::Failure(_))));
        assert_eq!(hits, 1);
        assert_eq!(snapshot, Snapshot::new());
    }

    #[tokio::test]
    async fn send_error_to_backoff_retries_request_errors_only() {
        use tokio::io::AsyncReadExt;

        let refusing = reqwest::Client::builder()
            .connector_layer(tower::layer::layer_fn(|_inner| {
                tower::service_fn(|_dst| async { Err("refused".into()) })
            }))
            .build()
            .unwrap();
        let refused = refusing
            .post("http://runner.invalid/")
            .send()
            .await
            .unwrap_err();

        // A runner that accepts the connection but never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_conn, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        });
        let timed_out = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(500))
            .build()
            .unwrap()
            .post(format!("http://{}/", addr))
            .body("x")
            .send()
            .await
            .unwrap_err();

        // A runner that drops the connection part way through the upload.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = conn.read(&mut buf).await;
        });
        let dropped = reqwest::Client::new()
            .post(format!("http://{}/", addr))
            .body(vec![b'x'; 1024 * 1024])
            .send()
            .await
            .unwrap_err();

        assert!(timed_out.is_timeout());
        for e in [refused, timed_out, dropped] {
            assert!(e.is_request());
            assert!(matches!(
                send_error_to_backoff(e.into()),
                backoff::Error::Transient {
                    retry_after: None,
                    ..
                }
            ));
        }

        let bad_url = refusing.post("not a url").build().unwrap_err();
        assert!(bad_url.is_builder());
        assert!(matches!(
            send_error_to_backoff(bad_url.into()),
            backoff::Error::Permanent(_)
        ));

        // Middleware errors are permanent, not transient.
        let middleware_err = reqwest_middleware::Error::middleware(std::io::Error::other("boom"));
        assert!(matches!(
            send_error_to_backoff(middleware_err),
            backoff::Error::Permanent(_)
        ));
    }
}
