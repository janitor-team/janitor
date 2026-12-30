use std::fs::File;

use log::debug;
use std::process;

use clap::Parser;
use log::{error, info};
use reqwest::blocking::Client;

#[derive(Parser)]
struct Args {
    /// URL to post the merge proposal URL to.
    #[clap(
        short,
        long,
        default_value = "https://janitor.debian.net/cupboard/api/refresh-proposal-status"
    )]
    refresh_url: String,
    /// File to read the e-mail from.
    #[clap(short, long, default_value = "/dev/stdin")]
    input: String,
}

fn refresh_merge_proposal(api_url: &str, merge_proposal_url: &str) -> Result<(), String> {
    let client = Client::new();
    let res = client
        .post(api_url)
        .form(&[("url", merge_proposal_url)])
        .send()
        .map_err(|e| e.to_string())?;

    match res.status().as_u16() {
        200 | 202 => Ok(()),
        status => Err(format!(
            "error {} triggering refresh for {}",
            status, api_url
        )),
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = Args::parse();

    let f = File::open(args.input).unwrap();

    match janitor_mail_filter::parse_email(f) {
        Some(merge_proposal_url) => {
            info!("Found merge proposal URL: {}", merge_proposal_url);
            match refresh_merge_proposal(&args.refresh_url, &merge_proposal_url) {
                Ok(()) => process::exit(0),
                Err(e) => {
                    error!("Error: {}", e);
                    process::exit(1);
                }
            }
        }
        None => {
            debug!("No merge proposal URL found.");
            process::exit(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::{routing::post, Form, Router};
    use std::collections::HashMap;

    #[test]
    fn test_refresh_posts_form() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let api_url = format!("http://{}/refresh", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/refresh",
            post(|Form(form): Form<HashMap<String, String>>| async move {
                match form.get("url").map(String::as_str) {
                    Some("https://example.com/pull/1") => StatusCode::ACCEPTED,
                    _ => StatusCode::BAD_REQUEST,
                }
            }),
        );
        rt.spawn(async move { axum::serve(listener, app).await.unwrap() });

        assert_eq!(
            refresh_merge_proposal(&api_url, "https://example.com/pull/1"),
            Ok(())
        );
    }
}
