//! Run diffoscope and manipulate its JSON output.
//!
//! This is the Rust counterpart to `py/janitor/diffoscope.py`.

use askama::Template;
use patchkit::unified::{iter_hunks, splitlines, HunkLine};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use tracing::{debug, warn};

/// A node in the diffoscope JSON tree.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
pub struct DiffoscopeOutput {
    #[serde(
        rename = "diffoscope-json-version",
        skip_serializing_if = "Option::is_none",
        default
    )]
    diffoscope_json_version: Option<u8>,
    #[schema(value_type = String)]
    pub source1: PathBuf,
    #[schema(value_type = String)]
    pub source2: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comments: Vec<String>,
    #[serde(default)]
    pub unified_diff: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(no_recursion)]
    pub details: Vec<DiffoscopeOutput>,
}

/// Errors from `run_diffoscope` and `format_diffoscope`.
#[derive(Debug, thiserror::Error)]
pub enum DiffoscopeError {
    #[error("diffoscope timed out")]
    Timeout,
    #[error("diffoscope used too much memory")]
    OutOfMemory,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
    #[error(transparent)]
    Template(#[from] askama::Error),
    #[error("{0}")]
    Other(String),
}

// Mirrors the Python `_set_limits`: cap virtual memory only. Extra
// limits (RLIMIT_CPU, RLIMIT_NOFILE, ...) would be new behaviour and
// belong in a separate change.
fn set_memory_limit(limit_mb: u64) {
    let bytes = limit_mb * 1024 * 1024;
    let soft = (bytes as f64 * 0.8) as u64;
    if let Err(e) =
        nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_AS, soft, bytes)
    {
        warn!("Failed to set RLIMIT_AS: {}", e);
    }
}

async fn run_diffoscope_one(
    old_binary: &str,
    new_binary: &str,
    diffoscope_command: Option<&str>,
    timeout: Option<f64>,
    memory_limit: Option<u64>,
) -> Result<Option<DiffoscopeOutput>, DiffoscopeError> {
    let command = diffoscope_command.unwrap_or("diffoscope");
    let mut args = shlex::split(command)
        .ok_or_else(|| DiffoscopeError::Other(format!("Failed to parse command: {command}")))?;
    if args.is_empty() {
        return Err(DiffoscopeError::Other(format!(
            "Failed to parse command: {command}"
        )));
    }
    args.extend([
        "--json=-".to_string(),
        "--exclude-directory-metadata=yes".to_string(),
        old_binary.to_string(),
        new_binary.to_string(),
    ]);

    let mut cmd = tokio::process::Command::new(&args[0]);
    cmd.args(&args[1..]);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.process_group(0);

    if let Some(mb) = memory_limit {
        unsafe {
            cmd.pre_exec(move || {
                set_memory_limit(mb);
                Ok(())
            });
        }
    }

    let child = cmd.spawn()?;
    let pid = child.id();
    debug!("Spawned diffoscope: pid={:?} args={:?}", pid, args);

    let output = match timeout {
        Some(secs) => {
            let dur = std::time::Duration::from_secs_f64(secs);
            match tokio::time::timeout(dur, child.wait_with_output()).await {
                Ok(res) => res?,
                Err(_) => {
                    if let Some(pid) = pid {
                        use nix::sys::signal::{killpg, Signal};
                        use nix::unistd::Pid;
                        let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
                    }
                    return Err(DiffoscopeError::Timeout);
                }
            }
        }
        None => child.wait_with_output().await?,
    };

    match output.status.code() {
        Some(0) => Ok(None),
        Some(1) => {
            let out = serde_json::from_slice(&output.stdout)?;
            Ok(Some(out))
        }
        Some(code) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // The second message is from diff, which diffoscope runs for each file.
            if stderr.contains("Out of memory. Diffoscope exiting.")
                || stderr.contains("diff: memory exhausted")
            {
                return Err(DiffoscopeError::OutOfMemory);
            }
            Err(DiffoscopeError::Other(format!(
                "diffoscope exited with code {code}: {stderr}"
            )))
        }
        None => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(DiffoscopeError::Other(format!(
                "diffoscope killed by signal: {stderr}"
            )))
        }
    }
}

/// Diff each `(old_name, old_path)` against its positional counterpart
/// in `new_binaries`, returning a single wrapper `DiffoscopeOutput`.
pub async fn run_diffoscope(
    old_binaries: &[(&str, &str)],
    new_binaries: &[(&str, &str)],
    timeout: Option<f64>,
    memory_limit: Option<u64>,
    diffoscope_command: Option<&str>,
) -> Result<DiffoscopeOutput, DiffoscopeError> {
    let mut ret = DiffoscopeOutput {
        diffoscope_json_version: Some(1),
        source1: "old version".into(),
        source2: "new version".into(),
        comments: vec![],
        unified_diff: None,
        details: vec![],
    };

    for ((old_name, old_path), (new_name, new_path)) in old_binaries.iter().zip(new_binaries.iter())
    {
        if let Some(mut sub) = run_diffoscope_one(
            old_path,
            new_path,
            diffoscope_command,
            timeout,
            memory_limit,
        )
        .await?
        {
            sub.source1 = (*old_name).into();
            sub.source2 = (*new_name).into();
            sub.diffoscope_json_version = None;
            ret.details.push(sub);
        }
    }
    Ok(ret)
}

/// Reduce source paths to their basename, matching Python's `filter_irrelevant`.
pub fn filter_irrelevant(diff: &mut DiffoscopeOutput) {
    if let Some(name) = diff.source1.file_name() {
        diff.source1 = name.into();
    }
    if let Some(name) = diff.source2.file_name() {
        diff.source2 = name.into();
    }
}

/// Rewrite version strings inside `-`/`+` lines of a unified diff to `display_version`.
pub fn filter_boring_udiff(
    udiff: &str,
    old_version: &str,
    new_version: &str,
    display_version: &str,
) -> std::result::Result<String, patchkit::unified::Error> {
    // patchkit's hunk parser needs lines with their terminators to
    // round-trip: HunkLine::as_bytes() emits `\ No newline at end of
    // file` for any line that doesn't end in `\n`. std's str::lines()
    // strips terminators, so we use patchkit's splitlines instead.
    let mut lines = splitlines(udiff.as_bytes());
    let mut out = String::new();
    for hunk in iter_hunks(&mut lines) {
        let mut hunk = hunk?;
        for line in &mut hunk.lines {
            match line {
                HunkLine::RemoveLine(bytes) => {
                    if let Ok(s) = std::str::from_utf8(bytes) {
                        *bytes = s.replace(old_version, display_version).into_bytes();
                    }
                }
                HunkLine::InsertLine(bytes) => {
                    if let Ok(s) = std::str::from_utf8(bytes) {
                        *bytes = s.replace(new_version, display_version).into_bytes();
                    }
                }
                HunkLine::ContextLine(_) => {}
            }
        }
        out.push_str(&String::from_utf8_lossy(&hunk.as_bytes()));
    }
    Ok(out)
}

fn filter_boring_detail(
    detail: &mut DiffoscopeOutput,
    old_version: &str,
    new_version: &str,
    display_version: &str,
) -> bool {
    if let Some(udiff) = &detail.unified_diff {
        match filter_boring_udiff(udiff, old_version, new_version, display_version) {
            Ok(filtered) => detail.unified_diff = Some(filtered),
            Err(e) => {
                warn!("Error parsing hunk: {}", e);
                detail.unified_diff = None;
            }
        }
    }
    if let Some(s) = detail.source1.to_str() {
        detail.source1 = s.replace(old_version, display_version).into();
    }
    if let Some(s) = detail.source2.to_str() {
        detail.source2 = s.replace(new_version, display_version).into();
    }
    if !detail.details.is_empty() {
        detail.details = std::mem::take(&mut detail.details)
            .into_iter()
            .filter_map(|mut sub| {
                filter_boring_detail(&mut sub, old_version, new_version, display_version)
                    .then_some(sub)
            })
            .collect();
    }
    detail
        .unified_diff
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || !detail.details.is_empty()
}

/// Drop `Date`/`Distribution`/`Version` changes-file diffs and
/// `.buildinfo` diffs; rewrite version strings in the rest.
///
/// Argument order matches Python: `(old_version, new_version, old_campaign, new_campaign)`.
/// `old_campaign` and `new_campaign` are accepted for API parity but unused.
pub fn filter_boring(
    diff: &mut DiffoscopeOutput,
    old_version: &str,
    new_version: &str,
    _old_campaign: &str,
    _new_campaign: &str,
) {
    const BORING_FIELDS: &[&str] = &["Date", "Distribution", "Version"];
    let display_version = new_version.rsplit_once('~').map_or(new_version, |(v, _)| v);
    diff.details = std::mem::take(&mut diff.details)
        .into_iter()
        .filter_map(|mut detail| {
            let s1 = detail.source1.to_str().unwrap_or("");
            let s2 = detail.source2.to_str().unwrap_or("");
            if BORING_FIELDS.contains(&s1) && BORING_FIELDS.contains(&s2) {
                return None;
            }
            if s1.ends_with(".buildinfo") && s2.ends_with(".buildinfo") {
                return None;
            }
            filter_boring_detail(&mut detail, old_version, new_version, display_version)
                .then_some(detail)
        })
        .collect();
}

const MAX_HTML_REPORT_SIZE: usize = 40 * 1024 * 1024;
const MAX_HTML_DIFF_BLOCK_LINES: usize = 1024;

#[derive(Template)]
#[template(path = "diffoscope.html")]
struct DiffoscopeHtmlTemplate<'a> {
    title: &'a str,
    root: HtmlNode,
}

#[derive(Template)]
#[template(path = "diffoscope_node.html")]
struct HtmlNode {
    anchor: String,
    source1: String,
    source2: String,
    same_source: bool,
    comments: Vec<String>,
    diff: Option<HtmlDiffTable>,
    children: Vec<HtmlNode>,
    truncated_children: bool,
}

impl askama::filters::HtmlSafe for HtmlNode {}

struct HtmlDiffTable {
    rows: Vec<HtmlDiffRow>,
    truncated: bool,
}

enum HtmlDiffRow {
    Hunk {
        off1: usize,
        len1: usize,
        off2: usize,
        len2: usize,
    },
    Unmodified {
        line1: usize,
        line2: usize,
        text: String,
    },
    Deleted {
        line1: usize,
        text: String,
    },
    Added {
        line2: usize,
        text: String,
    },
    Changed {
        line1: usize,
        left: InlineDiff,
        line2: usize,
        right: InlineDiff,
    },
    Comment(String),
}

#[derive(Debug, PartialEq, Eq)]
struct InlineDiff {
    prefix: String,
    changed: String,
    suffix: String,
}

fn format_markdown_node(diff: &DiffoscopeOutput, depth: usize, out: &mut String) {
    let hashes = "#".repeat((depth + 1).min(6));
    let s1 = diff.source1.to_string_lossy();
    let s2 = diff.source2.to_string_lossy();
    if diff.source1 == diff.source2 {
        let _ = writeln!(out, "{hashes} {s1}\n");
    } else {
        let _ = writeln!(out, "{hashes} Comparing `{s1}` & `{s2}`\n");
    }

    for comment in &diff.comments {
        let _ = writeln!(out, " * *{comment}*\n");
    }

    if let Some(udiff) = diff.unified_diff.as_deref().filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "```diff\n{}\n```\n", udiff.trim_end());
    }

    for child in &diff.details {
        format_markdown_node(child, depth + 1, out);
    }
}

fn write_text_indented(out: &mut String, val: &str, depth: usize, raw: bool) {
    let level = if raw { depth } else { depth.saturating_sub(1) };
    let prefix = "\u{2502} ".repeat(level);
    let trimmed = val.trim_end();
    for (i, line) in trimmed.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&prefix);
        out.push_str(line);
    }
    out.push('\n');
}

fn format_text_node(diff: &DiffoscopeOutput, depth: usize, out: &mut String) {
    let s1 = diff.source1.to_string_lossy();
    let s2 = diff.source2.to_string_lossy();
    if depth == 0 {
        write_text_indented(out, &format!("--- {s1}"), depth, false);
        write_text_indented(out, &format!("+++ {s2}"), depth, false);
    } else if diff.source1 == diff.source2 {
        write_text_indented(out, &format!("\u{251c}\u{2500}\u{2500} {s1}"), depth, false);
    } else {
        write_text_indented(out, &format!("\u{2502}   --- {s1}"), depth, false);
        write_text_indented(
            out,
            &format!("\u{251c}\u{2500}\u{2500} +++ {s2}"),
            depth,
            false,
        );
    }

    for comment in &diff.comments {
        write_text_indented(out, &format!("\u{2502}\u{2504} {comment}"), depth, false);
    }

    if let Some(udiff) = diff.unified_diff.as_deref().filter(|s| !s.is_empty()) {
        write_text_indented(out, udiff, depth, true);
    }

    for child in &diff.details {
        format_text_node(child, depth + 1, out);
    }
}

fn make_anchor(path: &[&str], used: &mut HashSet<String>) -> String {
    let raw = if path.len() <= 1 {
        "top".to_string()
    } else {
        let joined = path[1..].join(" / ");
        let mut sanitized = String::with_capacity(joined.len());
        for (i, c) in joined.chars().enumerate() {
            if i == 0 {
                sanitized.push(if c.is_ascii_alphabetic() { c } else { 'D' });
            } else if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.') {
                sanitized.push(c);
            } else {
                sanitized.push('-');
            }
        }
        if sanitized.is_empty() {
            "top".to_string()
        } else {
            sanitized
        }
    };

    if used.insert(raw.clone()) {
        return raw;
    }
    for n in 1usize.. {
        let candidate = format!("{raw}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

fn inline_diff(s1: &str, s2: &str) -> (InlineDiff, InlineDiff) {
    let prefix_bytes: usize = s1
        .chars()
        .zip(s2.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let rem1 = &s1[prefix_bytes..];
    let rem2 = &s2[prefix_bytes..];
    let suffix_bytes: usize = rem1
        .chars()
        .rev()
        .zip(rem2.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();

    let prefix = &s1[..prefix_bytes];
    let mid1 = &rem1[..rem1.len() - suffix_bytes];
    let mid2 = &rem2[..rem2.len() - suffix_bytes];
    let suffix = &rem1[rem1.len() - suffix_bytes..];

    (
        InlineDiff {
            prefix: prefix.to_string(),
            changed: mid1.to_string(),
            suffix: suffix.to_string(),
        },
        InlineDiff {
            prefix: prefix.to_string(),
            changed: mid2.to_string(),
            suffix: suffix.to_string(),
        },
    )
}

fn parse_hunk_range(s: &str) -> Option<(usize, usize)> {
    if let Some((start, len)) = s.split_once(',') {
        Some((start.parse().ok()?, len.parse().ok()?))
    } else {
        Some((s.parse().ok()?, 1))
    }
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (left, rest) = rest.split_once(" +")?;
    let (right, _) = rest.split_once(" @@")?;
    let (off1, len1) = parse_hunk_range(left)?;
    let (off2, len2) = parse_hunk_range(right)?;
    Some((off1, len1, off2, len2))
}

fn parse_lines_removed_marker(line: &str) -> Option<usize> {
    let inner = line.strip_prefix("[ ")?.strip_suffix(" lines removed ]")?;
    inner.parse().ok()
}

fn flush_diff_changes(
    removed: &mut Vec<&str>,
    added: &mut Vec<&str>,
    line1: &mut usize,
    line2: &mut usize,
    rows: &mut Vec<HtmlDiffRow>,
) -> bool {
    let count = removed.len().max(added.len());
    for i in 0..count {
        if rows.len() >= MAX_HTML_DIFF_BLOCK_LINES {
            removed.clear();
            added.clear();
            return false;
        }
        match (removed.get(i).copied(), added.get(i).copied()) {
            (Some(l), Some(r)) => {
                let (left, right) = inline_diff(l, r);
                rows.push(HtmlDiffRow::Changed {
                    line1: *line1,
                    left,
                    line2: *line2,
                    right,
                });
                *line1 += parse_lines_removed_marker(l).unwrap_or(1);
                *line2 += parse_lines_removed_marker(r).unwrap_or(1);
            }
            (Some(l), None) => {
                rows.push(HtmlDiffRow::Deleted {
                    line1: *line1,
                    text: l.to_string(),
                });
                *line1 += parse_lines_removed_marker(l).unwrap_or(1);
            }
            (None, Some(r)) => {
                rows.push(HtmlDiffRow::Added {
                    line2: *line2,
                    text: r.to_string(),
                });
                *line2 += parse_lines_removed_marker(r).unwrap_or(1);
            }
            (None, None) => unreachable!(),
        }
    }
    removed.clear();
    added.clear();
    true
}

fn build_diff_table(udiff: &str) -> HtmlDiffTable {
    let mut in_header = true;
    let mut line1 = 0usize;
    let mut line2 = 0usize;
    let mut truncated = false;
    let mut removed: Vec<&str> = Vec::new();
    let mut added: Vec<&str> = Vec::new();
    let mut rows = Vec::new();

    for line in udiff.lines() {
        if in_header && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            continue;
        }
        if let Some((off1, len1, off2, len2)) = parse_hunk_header(line) {
            in_header = false;
            if !flush_diff_changes(&mut removed, &mut added, &mut line1, &mut line2, &mut rows) {
                truncated = true;
                break;
            }
            if rows.len() >= MAX_HTML_DIFF_BLOCK_LINES {
                truncated = true;
                break;
            }
            line1 = off1;
            line2 = off2;
            rows.push(HtmlDiffRow::Hunk {
                off1,
                len1,
                off2,
                len2,
            });
            continue;
        }

        if let Some(rest) = line.strip_prefix('-') {
            removed.push(rest);
        } else if let Some(rest) = line.strip_prefix('+') {
            added.push(rest);
        } else if let Some(rest) = line.strip_prefix(' ') {
            if !flush_diff_changes(&mut removed, &mut added, &mut line1, &mut line2, &mut rows) {
                truncated = true;
                break;
            }
            if rows.len() >= MAX_HTML_DIFF_BLOCK_LINES {
                truncated = true;
                break;
            }
            rows.push(HtmlDiffRow::Unmodified {
                line1,
                line2,
                text: rest.to_string(),
            });
            line1 += 1;
            line2 += 1;
        } else if line.starts_with('\\') {
            continue;
        } else {
            if !flush_diff_changes(&mut removed, &mut added, &mut line1, &mut line2, &mut rows) {
                truncated = true;
                break;
            }
            if rows.len() >= MAX_HTML_DIFF_BLOCK_LINES {
                truncated = true;
                break;
            }
            rows.push(HtmlDiffRow::Comment(line.to_string()));
        }
    }

    if !truncated
        && !flush_diff_changes(&mut removed, &mut added, &mut line1, &mut line2, &mut rows)
    {
        truncated = true;
    }

    HtmlDiffTable { rows, truncated }
}

fn estimate_node_size(diff: &DiffoscopeOutput) -> usize {
    let comments_len: usize = diff.comments.iter().map(String::len).sum();
    let udiff_len = diff
        .unified_diff
        .as_deref()
        .map_or(0, |s| s.len().min(MAX_HTML_DIFF_BLOCK_LINES * 256));
    256 + diff.source1.as_os_str().len() + diff.source2.as_os_str().len() + comments_len + udiff_len
}

fn build_html_node(
    diff: &DiffoscopeOutput,
    path: &mut Vec<String>,
    used_anchors: &mut HashSet<String>,
    remaining_budget: &mut usize,
) -> HtmlNode {
    *remaining_budget = remaining_budget.saturating_sub(estimate_node_size(diff));

    let source1 = diff.source1.to_string_lossy().into_owned();
    let source2 = diff.source2.to_string_lossy().into_owned();
    let same_source = diff.source1 == diff.source2;
    path.push(source1.clone());

    let path_refs: Vec<&str> = path.iter().map(String::as_str).collect();
    let anchor = make_anchor(&path_refs, used_anchors);

    let table = diff
        .unified_diff
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(build_diff_table);

    let mut children = Vec::new();
    let mut truncated_children = false;
    for child in &diff.details {
        if *remaining_budget == 0 {
            truncated_children = true;
            break;
        }
        children.push(build_html_node(child, path, used_anchors, remaining_budget));
    }

    path.pop();

    HtmlNode {
        anchor,
        source1,
        source2,
        same_source,
        comments: diff.comments.clone(),
        diff: table,
        children,
        truncated_children,
    }
}

fn format_html(diff: &DiffoscopeOutput, title: &str) -> Result<String, askama::Error> {
    let mut path = Vec::new();
    let mut used_anchors = HashSet::new();
    let mut remaining_budget = MAX_HTML_REPORT_SIZE;
    let root = build_html_node(diff, &mut path, &mut used_anchors, &mut remaining_budget);
    DiffoscopeHtmlTemplate { title, root }.render()
}

/// Render a diffoscope tree in the requested format.
pub fn format_diffoscope(
    diff: &DiffoscopeOutput,
    content_type: &str,
    title: &str,
) -> Result<String, DiffoscopeError> {
    match content_type {
        "application/json" => Ok(serde_json::to_string(diff)?),
        "text/markdown" => {
            let mut out = String::new();
            format_markdown_node(diff, 0, &mut out);
            Ok(out)
        }
        "text/plain" => {
            let mut out = String::new();
            format_text_node(diff, 0, &mut out);
            Ok(out)
        }
        "text/html" => Ok(format_html(diff, title)?),
        _ => Err(DiffoscopeError::Other(format!(
            "unknown content type {content_type:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(source: &str) -> DiffoscopeOutput {
        DiffoscopeOutput {
            diffoscope_json_version: None,
            source1: source.into(),
            source2: source.into(),
            comments: vec![],
            unified_diff: None,
            details: vec![DiffoscopeOutput {
                diffoscope_json_version: None,
                source1: "leaf".into(),
                source2: "leaf".into(),
                comments: vec![],
                unified_diff: Some("@@ -1,1 +1,1 @@\n-a\n+b\n".to_string()),
                details: vec![],
            }],
        }
    }

    #[tokio::test]
    async fn run_diffoscope_out_of_memory() {
        for message in [
            "Out of memory. Diffoscope exiting.",
            "ValueError: Unable to parse diff headers: diff: memory exhausted",
        ] {
            let result = run_diffoscope(
                &[("old", "old.deb")],
                &[("new", "new.deb")],
                None,
                None,
                Some(&format!("sh -c 'echo {message} >&2; exit 2'")),
            )
            .await;
            assert!(
                matches!(result, Err(DiffoscopeError::OutOfMemory)),
                "{message}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn run_diffoscope_produces_expected_tree() {
        // The expected output below includes the "Similarity:" and
        // "Differences:" comments that diffoscope's JSON comparator
        // only emits when its optional `jsondiff` module is installed.
        assert!(
            std::process::Command::new("python3")
                .args(["-c", "import jsondiff"])
                .status()
                .expect("failed to run python3")
                .success(),
            "jsondiff is required for this test"
        );

        let td = tempfile::tempdir().unwrap();
        let old = td.path().join("old.json");
        let new = td.path().join("new.json");
        std::fs::write(&old, r#"{"foo": "bar"}"#).unwrap();
        std::fs::write(&new, r#"{"foo": "baz"}"#).unwrap();

        let diff = run_diffoscope(
            &[("old", old.to_str().unwrap())],
            &[("new", new.to_str().unwrap())],
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            diff,
            DiffoscopeOutput {
                diffoscope_json_version: Some(1),
                source1: "old version".into(),
                source2: "new version".into(),
                comments: vec![],
                unified_diff: None,
                details: vec![DiffoscopeOutput {
                    diffoscope_json_version: None,
                    source1: "old".into(),
                    source2: "new".into(),
                    comments: vec![],
                    unified_diff: None,
                    details: vec![DiffoscopeOutput {
                        diffoscope_json_version: None,
                        source1: "Pretty-printed".into(),
                        source2: "Pretty-printed".into(),
                        comments: vec![
                            "Similarity: 0.5%".to_string(),
                            "Differences: {\"'foo'\": \"'baz'\"}".to_string(),
                        ],
                        unified_diff: Some(
                            "@@ -1,3 +1,3 @@\n {\n-    \"foo\": \"bar\"\n+    \"foo\": \"baz\"\n }\n"
                                .to_string()
                        ),
                        details: vec![],
                    }]
                }]
            }
        );
    }

    fn sample_diff() -> DiffoscopeOutput {
        DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "old version".into(),
            source2: "new version".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![DiffoscopeOutput {
                diffoscope_json_version: None,
                source1: "old".into(),
                source2: "new".into(),
                comments: vec![],
                unified_diff: Some(
                    "@@ -1,3 +1,3 @@\n {\n-    \"foo\": \"bar\"\n+    \"foo\": \"baz\"\n }\n"
                        .to_string(),
                ),
                details: vec![DiffoscopeOutput {
                    diffoscope_json_version: None,
                    source1: "Pretty-printed".into(),
                    source2: "Pretty-printed".into(),
                    comments: vec![
                        "Similarity: 0.5%".to_string(),
                        "Differences: {\"'foo'\": \"'baz'\"}".to_string(),
                    ],
                    unified_diff: Some(
                        "@@ -1,3 +1,3 @@\n {\n-    \"foo\": \"bar\"\n+    \"foo\": \"baz\"\n }\n"
                            .to_string(),
                    ),
                    details: vec![],
                }],
            }],
        }
    }

    #[test]
    fn format_markdown_matches_snapshot() {
        let md = format_diffoscope(&sample_diff(), "text/markdown", "title").unwrap();
        assert_eq!(
            md,
            "# Comparing `old version` & `new version`\n\n## Comparing `old` & `new`\n\n```diff\n@@ -1,3 +1,3 @@\n {\n-    \"foo\": \"bar\"\n+    \"foo\": \"baz\"\n }\n```\n\n### Pretty-printed\n\n * *Similarity: 0.5%*\n\n * *Differences: {\"'foo'\": \"'baz'\"}*\n\n```diff\n@@ -1,3 +1,3 @@\n {\n-    \"foo\": \"bar\"\n+    \"foo\": \"baz\"\n }\n```\n\n"
        );
    }

    #[test]
    fn format_html_renders_diff_and_escaped_title() {
        let html = format_diffoscope(&sample_diff(), "text/html", "diff <old> & 'new'").unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"));
        let title_line = html.lines().find(|l| l.contains("<title>")).unwrap().trim();
        assert_eq!(
            title_line,
            "<title>diff &#60;old&#62; &#38; &#39;new&#39;</title>"
        );
        let changed_line = html
            .lines()
            .find(|l| l.contains("class=\"diffchanged\""))
            .unwrap()
            .trim();
        assert_eq!(
            changed_line,
            "<tr class=\"diffchanged\"><td class=\"diffline\">2</td><td class=\"diffpresent\">    &#34;foo&#34;: &#34;ba<del>r</del>&#34;</td><td class=\"diffline\">2</td><td class=\"diffpresent\">    &#34;foo&#34;: &#34;ba<ins>z</ins>&#34;</td></tr>"
        );
    }

    #[test]
    fn format_html_escapes_untrusted_fields() {
        let diff = DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "<script>s1</script>".into(),
            source2: "\"><img src=x onerror=alert(1)>".into(),
            comments: vec!["<script>comment</script>".to_string()],
            unified_diff: Some(
                "@@ -1,1 +1,1 @@\n-<script>old</script>\n+<script>new</script>\n".to_string(),
            ),
            details: vec![],
        };
        let html = format_diffoscope(&diff, "text/html", "<script>title</script>").unwrap();
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img "));
    }

    #[test]
    fn format_html_in_parallel() {
        let format = |title: &str| {
            let diff = DiffoscopeOutput {
                source1: format!("old {title}").into(),
                ..sample_diff()
            };
            format_diffoscope(&diff, "text/html", title).unwrap()
        };
        let titles = (0..8).map(|i| format!("title-{i}")).collect::<Vec<_>>();
        let expected = titles.iter().map(|t| format(t)).collect::<Vec<_>>();
        let pages = std::thread::scope(|s| {
            let threads = titles
                .iter()
                .map(|t| s.spawn(|| format(t)))
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        for (page, expected) in pages.iter().zip(&expected) {
            assert_eq!(page, expected);
        }
    }

    #[test]
    fn format_json_is_json() {
        let json = format_diffoscope(&sample_diff(), "application/json", "title").unwrap();
        assert_eq!(
            json,
            "{\"diffoscope-json-version\":1,\"source1\":\"old version\",\"source2\":\"new version\",\"unified_diff\":null,\"details\":[{\"source1\":\"old\",\"source2\":\"new\",\"unified_diff\":\"@@ -1,3 +1,3 @@\\n {\\n-    \\\"foo\\\": \\\"bar\\\"\\n+    \\\"foo\\\": \\\"baz\\\"\\n }\\n\",\"details\":[{\"source1\":\"Pretty-printed\",\"source2\":\"Pretty-printed\",\"comments\":[\"Similarity: 0.5%\",\"Differences: {\\\"'foo'\\\": \\\"'baz'\\\"}\"],\"unified_diff\":\"@@ -1,3 +1,3 @@\\n {\\n-    \\\"foo\\\": \\\"bar\\\"\\n+    \\\"foo\\\": \\\"baz\\\"\\n }\\n\"}]}]}"
        );
    }

    #[test]
    fn format_text_matches_snapshot() {
        let text = format_diffoscope(&sample_diff(), "text/plain", "title").unwrap();
        assert_eq!(
            text,
            "--- old version\n+++ new version\n│   --- old\n├── +++ new\n│ @@ -1,3 +1,3 @@\n│  {\n│ -    \"foo\": \"bar\"\n│ +    \"foo\": \"baz\"\n│  }\n│ ├── Pretty-printed\n│ │┄ Similarity: 0.5%\n│ │┄ Differences: {\"'foo'\": \"'baz'\"}\n│ │ @@ -1,3 +1,3 @@\n│ │  {\n│ │ -    \"foo\": \"bar\"\n│ │ +    \"foo\": \"baz\"\n│ │  }\n"
        );
    }

    #[test]
    fn format_unknown_content_type_returns_error() {
        let err = format_diffoscope(&sample_diff(), "image/png", "title").unwrap_err();
        assert_eq!(err.to_string(), "unknown content type \"image/png\"");
    }

    #[test]
    fn inline_diff_handles_utf8_and_overlapping_affixes() {
        assert_eq!(
            inline_diff("aaa", "aa"),
            (
                InlineDiff {
                    prefix: "aa".to_string(),
                    changed: "a".to_string(),
                    suffix: String::new(),
                },
                InlineDiff {
                    prefix: "aa".to_string(),
                    changed: String::new(),
                    suffix: String::new(),
                }
            )
        );
        assert_eq!(
            inline_diff("caf\u{e9}", "caf\u{e8}"),
            (
                InlineDiff {
                    prefix: "caf".to_string(),
                    changed: "\u{e9}".to_string(),
                    suffix: String::new(),
                },
                InlineDiff {
                    prefix: "caf".to_string(),
                    changed: "\u{e8}".to_string(),
                    suffix: String::new(),
                }
            )
        );
    }

    #[test]
    fn filter_irrelevant_strips_directory() {
        let mut diff = DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "/tmp/old/build_1.0.deb".into(),
            source2: "/tmp/new/build_1.1.deb".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![],
        };
        filter_irrelevant(&mut diff);
        assert_eq!(diff.source1, PathBuf::from("build_1.0.deb"));
        assert_eq!(diff.source2, PathBuf::from("build_1.1.deb"));
    }

    #[test]
    fn filter_boring_udiff_rewrites_versions() {
        let udiff = "@@ -1,2 +1,2 @@\n context\n-pkg_1.0.0.deb\n+pkg_1.1.0.deb\n";
        let out = filter_boring_udiff(udiff, "1.0.0", "1.1.0", "X.Y.Z").unwrap();
        assert_eq!(
            out,
            "@@ -1,2 +1,2 @@\n context\n-pkg_X.Y.Z.deb\n+pkg_X.Y.Z.deb\n"
        );
    }

    #[test]
    fn filter_boring_udiff_leaves_unrelated_lines() {
        let udiff = "@@ -1,3 +1,3 @@\n line a\n-foo\n+bar\n line b\n";
        let out = filter_boring_udiff(udiff, "1.0.0", "1.1.0", "X.Y.Z").unwrap();
        assert_eq!(out, udiff);
    }

    #[test]
    fn filter_boring_drops_date_version_distribution() {
        let mut diff = DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "a.changes".into(),
            source2: "b.changes".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![
                leaf("Date"),
                leaf("Version"),
                leaf("Distribution"),
                leaf("Description"),
            ],
        };
        filter_boring(&mut diff, "1.0", "1.1", "old", "new");
        assert_eq!(diff.details.len(), 1);
        assert_eq!(diff.details[0].source1, PathBuf::from("Description"));
    }

    #[test]
    fn filter_boring_drops_buildinfo() {
        let buildinfo = DiffoscopeOutput {
            diffoscope_json_version: None,
            source1: "pkg_1.0_amd64.buildinfo".into(),
            source2: "pkg_1.1_amd64.buildinfo".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![DiffoscopeOutput {
                diffoscope_json_version: None,
                source1: "stub".into(),
                source2: "stub".into(),
                comments: vec![],
                unified_diff: Some("@@ -1,1 +1,1 @@\n-a\n+b\n".to_string()),
                details: vec![],
            }],
        };
        let deb = DiffoscopeOutput {
            source1: "pkg_1.0_amd64.deb".into(),
            source2: "pkg_1.1_amd64.deb".into(),
            ..buildinfo.clone()
        };
        let mut diff = DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "a.changes".into(),
            source2: "b.changes".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![buildinfo, deb],
        };
        filter_boring(&mut diff, "1.0", "1.1", "_", "_");
        assert_eq!(diff.details.len(), 1);
        assert_eq!(diff.details[0].source1, PathBuf::from("pkg_1.1_amd64.deb"));
        assert_eq!(diff.details[0].source2, PathBuf::from("pkg_1.1_amd64.deb"));
    }

    #[test]
    fn filter_boring_strips_tilde_suffix_for_display_version() {
        let mut diff = DiffoscopeOutput {
            diffoscope_json_version: Some(1),
            source1: "a.changes".into(),
            source2: "b.changes".into(),
            comments: vec![],
            unified_diff: None,
            details: vec![DiffoscopeOutput {
                diffoscope_json_version: None,
                source1: "pkg_1.0.0_all.deb".into(),
                source2: "pkg_1.1.0~bpo12+1_all.deb".into(),
                comments: vec![],
                unified_diff: Some("@@ -1,1 +1,1 @@\n-1.0.0\n+1.1.0~bpo12+1\n".to_string()),
                details: vec![],
            }],
        };
        filter_boring(&mut diff, "1.0.0", "1.1.0~bpo12+1", "_", "_");
        assert_eq!(diff.details.len(), 1);
        assert_eq!(diff.details[0].source1, PathBuf::from("pkg_1.1.0_all.deb"));
        assert_eq!(diff.details[0].source2, PathBuf::from("pkg_1.1.0_all.deb"));
    }
}
