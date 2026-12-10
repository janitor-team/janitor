//! CLI for janitor instance administration.
//!
//! Talks to a running janitor site instance over its public HTTP API.

use clap::{Args, Parser, Subcommand};
use janitor::proposal_templates::{load_template_env, render_description};
use janitor_types::{Campaign, Role, RunId};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use silver_platter::publish::DescriptionFormat;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    version,
    about = "Administer a janitor instance over its HTTP API",
    after_help = "Set JANITOR_TOKEN to an API token created at the site's /api-tokens."
)]
struct Cli {
    /// Base URL of the janitor site (e.g. https://janitor.debian.net).
    #[arg(long, env = "JANITOR_URL")]
    url: Url,

    #[command(subcommand)]
    command: Command,

    #[command(flatten)]
    logging: janitor::logging::LoggingArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Manage workers.
    Worker {
        #[command(subcommand)]
        cmd: WorkerCmd,
    },
    /// Reschedule runs.
    Reschedule(RescheduleArgs),
    /// Inspect the queue.
    Queue {
        #[command(subcommand)]
        cmd: QueueCmd,
    },
    /// Operate on active runs.
    Run {
        #[command(subcommand)]
        cmd: RunCmd,
    },
    /// Print a log file of a run.
    Logs {
        /// Run ID.
        run_id: RunId,
        /// Log file to print (e.g. worker.log).
        name: String,
    },
    /// Print the merge proposal description of a run.
    RenderPublishTemplate {
        /// Run ID.
        run_id: RunId,
        /// Directory with the merge proposal templates.
        #[arg(long)]
        template_env_path: PathBuf,
        /// Role of the branch.
        #[arg(long)]
        role: Option<Role>,
        /// Description format.
        #[arg(long, default_value = "markdown")]
        format: DescriptionFormat,
    },
}

#[derive(Subcommand)]
enum WorkerCmd {
    /// List registered workers.
    List,
    /// Register a new worker. Prints the generated password.
    Add {
        /// Name of the worker.
        name: String,
        /// Optional link to a status page for the worker.
        #[arg(long)]
        link: Option<String>,
    },
    /// Delete a worker.
    Delete {
        /// Name of the worker.
        name: String,
    },
}

#[derive(Args)]
struct RescheduleArgs {
    /// A single run ID to reschedule. If not set, --result-code triggers a mass reschedule.
    #[arg(long, conflicts_with = "result_code")]
    run_id: Option<RunId>,

    /// Mass-reschedule: rerun everything with this result code.
    #[arg(long)]
    result_code: Option<String>,

    /// Optional description regex filter (mass reschedule only).
    #[arg(long)]
    description_re: Option<String>,

    /// Restrict to this campaign.
    #[arg(long)]
    campaign: Option<Campaign>,

    /// Only reschedule rejected runs (mass reschedule only).
    #[arg(long)]
    rejected: bool,

    /// Only reschedule runs older than N days (mass reschedule only).
    #[arg(long)]
    min_age: Option<u32>,

    /// Schedule offset.
    #[arg(long)]
    offset: Option<f64>,

    /// Force a fresh run.
    #[arg(long)]
    refresh: bool,

    /// Include transient failures (mass reschedule only).
    #[arg(long)]
    include_transient: bool,
}

#[derive(Subcommand)]
enum QueueCmd {
    /// Show items in the queue.
    List {
        /// Maximum items to list.
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
}

#[derive(Subcommand)]
enum RunCmd {
    /// Kill an active run.
    Kill {
        /// Run ID.
        run_id: RunId,
    },
    /// List active runs.
    List,
}

#[derive(Debug, Deserialize, Serialize)]
struct WorkerInfo {
    name: String,
    link: Option<String>,
    run_count: i64,
}

/// The template variables of a run, as the publisher returns them.
#[derive(Debug, Deserialize, Serialize)]
struct Variables {
    campaign: Campaign,
    #[serde(flatten)]
    rest: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct AddWorkerResponse {
    name: String,
    link: Option<String>,
    password: String,
}

struct ApiClient {
    http: Client,
    base: Url,
    token: Option<String>,
}

impl ApiClient {
    fn new(base: Url, token: Option<String>) -> reqwest::Result<Self> {
        Ok(Self {
            http: Client::builder().build()?,
            base,
            token,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> Result<RequestBuilder, String> {
        let url = api_url(&self.base, path).map_err(|e| e.to_string())?;
        let mut req = self.http.request(method, url);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token);
        }
        Ok(req)
    }
}

fn api_url(base: &Url, path: &str) -> Result<Url, url::ParseError> {
    janitor::vcs::ensure_trailing_slash(base.clone()).join(path.trim_start_matches('/'))
}

async fn expect_success(resp: reqwest::Response) -> Result<reqwest::Response, String> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    Err(format!("HTTP {}: {}", status, body.trim()))
}

async fn cmd_worker_list(client: &ApiClient) -> Result<(), String> {
    let resp = client
        .request(reqwest::Method::GET, "cupboard/api/workers")?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp = expect_success(resp).await?;
    let workers: Vec<WorkerInfo> = resp.json().await.map_err(|e| e.to_string())?;
    if workers.is_empty() {
        println!("No workers registered.");
        return Ok(());
    }
    println!("{:<30} {:>10}  LINK", "NAME", "RUNS");
    for w in workers {
        println!(
            "{:<30} {:>10}  {}",
            w.name,
            w.run_count,
            w.link.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

async fn cmd_worker_add(client: &ApiClient, name: &str, link: Option<&str>) -> Result<(), String> {
    let mut form: HashMap<&str, &str> = HashMap::new();
    form.insert("name", name);
    if let Some(link) = link {
        form.insert("link", link);
    }
    let resp = client
        .request(reqwest::Method::POST, "cupboard/api/workers")?
        .form(&form)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp = expect_success(resp).await?;
    let created: AddWorkerResponse = resp.json().await.map_err(|e| e.to_string())?;
    println!("Created worker {}", created.name);
    if let Some(link) = created.link {
        println!("Link: {}", link);
    }
    println!("Password: {}", created.password);
    println!("(Store this password now; it is not recoverable.)");
    Ok(())
}

async fn cmd_worker_delete(client: &ApiClient, name: &str) -> Result<(), String> {
    let path = format!("cupboard/api/workers/{}", name);
    let resp = client
        .request(reqwest::Method::DELETE, &path)?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == StatusCode::NOT_FOUND {
        return Err(format!("no such worker: {}", name));
    }
    expect_success(resp).await?;
    println!("Deleted worker {}", name);
    Ok(())
}

async fn cmd_reschedule(client: &ApiClient, args: &RescheduleArgs) -> Result<(), String> {
    if let Some(run_id) = &args.run_id {
        let path = format!("api/run/{}/reschedule", run_id);
        let mut form: Vec<(&str, String)> = Vec::new();
        form.push(("refresh", if args.refresh { "1" } else { "0" }.to_string()));
        if let Some(offset) = args.offset {
            form.push(("offset", offset.to_string()));
        }
        let resp = client
            .request(reqwest::Method::POST, &path)?
            .form(&form)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let resp = expect_success(resp).await?;
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        println!("{}", serde_json::to_string_pretty(&body).unwrap());
        return Ok(());
    }

    let result_code = args
        .result_code
        .as_ref()
        .ok_or_else(|| "either --run-id or --result-code is required".to_string())?;
    let mut form: Vec<(&str, String)> = Vec::new();
    form.push(("result_code", result_code.clone()));
    if let Some(desc) = &args.description_re {
        form.push(("description_re", desc.clone()));
    }
    if let Some(campaign) = &args.campaign {
        form.push(("campaign", campaign.to_string()));
    }
    if args.rejected {
        form.push(("rejected", "1".to_string()));
    }
    if let Some(min_age) = args.min_age {
        form.push(("min_age", min_age.to_string()));
    }
    if let Some(offset) = args.offset {
        form.push(("offset", offset.to_string()));
    }
    if args.refresh {
        form.push(("refresh", "1".to_string()));
    }
    if args.include_transient {
        form.push(("include_transient", "on".to_string()));
    }
    let resp = client
        .request(reqwest::Method::POST, "cupboard/api/mass-reschedule")?
        .form(&form)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp = expect_success(resp).await?;
    let scheduled: Vec<Value> = resp.json().await.map_err(|e| e.to_string())?;
    println!("Queued {} run(s) for reschedule.", scheduled.len());
    for entry in scheduled {
        let codebase = entry.get("codebase").and_then(Value::as_str).unwrap_or("?");
        let campaign = entry.get("campaign").and_then(Value::as_str).unwrap_or("?");
        println!("  {} / {}", codebase, campaign);
    }
    Ok(())
}

async fn cmd_queue_list(client: &ApiClient, limit: u32) -> Result<(), String> {
    let resp = client
        .request(reqwest::Method::GET, "api/queue")?
        .query(&[("limit", limit.to_string())])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp = expect_success(resp).await?;
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    println!("{}", serde_json::to_string_pretty(&body).unwrap());
    Ok(())
}

async fn cmd_run_kill(client: &ApiClient, run_id: &RunId) -> Result<(), String> {
    let path = format!("api/active-runs/{}/kill", run_id);
    let resp = client
        .request(reqwest::Method::POST, &path)?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {}: {}", status, body.trim()));
    }
    println!("{}", body);
    Ok(())
}

async fn cmd_run_list(client: &ApiClient) -> Result<(), String> {
    let resp = client
        .request(reqwest::Method::GET, "api/active-runs")?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp = expect_success(resp).await?;
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    println!("{}", serde_json::to_string_pretty(&body).unwrap());
    Ok(())
}

async fn cmd_logs(client: &ApiClient, run_id: &RunId, name: &str) -> Result<(), String> {
    let path = format!("api/run/{}/logs/{}", run_id, name);
    let resp = client
        .request(reqwest::Method::GET, &path)?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let body = expect_success(resp)
        .await?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;
    std::io::stdout()
        .write_all(&body)
        .map_err(|e| e.to_string())
}

fn render(
    template_env_path: &Path,
    external_url: &Url,
    format: DescriptionFormat,
    variables: &Variables,
) -> Result<String, String> {
    let env = load_template_env(template_env_path, Some(external_url));
    render_description(&env, &variables.campaign, format, variables).map_err(|e| e.to_string())
}

async fn cmd_render_publish_template(
    client: &ApiClient,
    run_id: &RunId,
    template_env_path: &Path,
    role: Option<&Role>,
    format: DescriptionFormat,
) -> Result<(), String> {
    let path = format!("cupboard/api/run/{}/variables", run_id);
    let resp = client
        .request(reqwest::Method::GET, &path)?
        .query(&[("role", role.map(Role::as_str))])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let variables: Variables = expect_success(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        render(template_env_path, &client.base, format, &variables)?
    );
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    cli.logging.init();

    let client = match ApiClient::new(cli.url, std::env::var("JANITOR_TOKEN").ok()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failed to build HTTP client: {}", e);
            return ExitCode::from(2);
        }
    };

    let result = match cli.command {
        Command::Worker { cmd } => match cmd {
            WorkerCmd::List => cmd_worker_list(&client).await,
            WorkerCmd::Add { name, link } => cmd_worker_add(&client, &name, link.as_deref()).await,
            WorkerCmd::Delete { name } => cmd_worker_delete(&client, &name).await,
        },
        Command::Reschedule(args) => cmd_reschedule(&client, &args).await,
        Command::Queue { cmd } => match cmd {
            QueueCmd::List { limit } => cmd_queue_list(&client, limit).await,
        },
        Command::Run { cmd } => match cmd {
            RunCmd::Kill { run_id } => cmd_run_kill(&client, &run_id).await,
            RunCmd::List => cmd_run_list(&client).await,
        },
        Command::Logs { run_id, name } => cmd_logs(&client, &run_id, &name).await,
        Command::RenderPublishTemplate {
            run_id,
            template_env_path,
            role,
            format,
        } => {
            cmd_render_publish_template(&client, &run_id, &template_env_path, role.as_ref(), format)
                .await
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_url_appends_when_base_has_no_trailing_slash() {
        let base = Url::parse("https://janitor.example/").unwrap();
        assert_eq!(
            api_url(&base, "cupboard/api/workers").unwrap().as_str(),
            "https://janitor.example/cupboard/api/workers"
        );
        let base = Url::parse("https://janitor.example").unwrap();
        assert_eq!(
            api_url(&base, "cupboard/api/workers").unwrap().as_str(),
            "https://janitor.example/cupboard/api/workers"
        );
    }

    #[test]
    fn api_url_preserves_subpath() {
        let base = Url::parse("https://example.com/janitor").unwrap();
        assert_eq!(
            api_url(&base, "api/queue").unwrap().as_str(),
            "https://example.com/janitor/api/queue"
        );
    }

    #[test]
    fn cli_parses_worker_add_with_link() {
        let cli = Cli::try_parse_from([
            "janitor-admin",
            "--url",
            "https://example.com",
            "worker",
            "add",
            "worker-1",
            "--link",
            "https://worker-1.example",
        ])
        .unwrap();
        match cli.command {
            Command::Worker {
                cmd: WorkerCmd::Add { name, link },
            } => {
                assert_eq!(name, "worker-1");
                assert_eq!(link.as_deref(), Some("https://worker-1.example"));
            }
            _ => panic!("wrong subcommand"),
        }
    }

    #[test]
    fn render_uses_the_campaign_template_for_the_format() {
        let templates = tempfile::tempdir().unwrap();
        std::fs::write(
            templates.path().join("lintian-fixes.md"),
            "{% for entry in applied %}* {{ entry.summary }}\n{% endfor %}\
             Build and test logs: {{ external_url }}/run/{{ log_id }}",
        )
        .unwrap();
        std::fs::write(
            templates.path().join("lintian-fixes.txt"),
            "{% for entry in codemod.applied %}{{ entry.summary }} ({{ role }})\n{% endfor %}",
        )
        .unwrap();
        let variables: Variables = serde_json::from_str(
            r#"{"log_id": "run-1", "campaign": "lintian-fixes", "role": "main", "codebase": "foo",
                "applied": [{"summary": "Use secure URI."}],
                "codemod": {"applied": [{"summary": "Use secure URI."}]}}"#,
        )
        .unwrap();
        let external_url = Url::parse("https://janitor.example/").unwrap();
        assert_eq!(
            render(
                templates.path(),
                &external_url,
                DescriptionFormat::Markdown,
                &variables
            ),
            Ok(
                "* Use secure URI.\nBuild and test logs: https://janitor.example/run/run-1"
                    .to_string()
            )
        );
        assert_eq!(
            render(
                templates.path(),
                &external_url,
                DescriptionFormat::Plain,
                &variables
            ),
            Ok("Use secure URI. (main)\n".to_string())
        );
    }

    #[test]
    fn cli_url_has_no_default() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let url = cmd.get_arguments().find(|a| a.get_id() == "url").unwrap();
        assert!(url.is_required_set());
        assert!(url.get_default_values().is_empty());
    }

    #[test]
    fn cli_reschedule_requires_run_or_result_code() {
        // Neither run_id nor result_code is required at parse time; the check happens
        // at runtime. Parsing with no filter should still succeed.
        let cli = Cli::try_parse_from([
            "janitor-admin",
            "--url",
            "https://example.com",
            "reschedule",
        ])
        .unwrap();
        match cli.command {
            Command::Reschedule(args) => {
                assert!(args.run_id.is_none());
                assert!(args.result_code.is_none());
            }
            _ => panic!("wrong subcommand"),
        }
    }
}
