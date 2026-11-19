use crate::queue::Queue;
use breezyshim::RevisionId;
use buildlog_consultant::problems::debian::UnsatisfiedAptDependencies;
use chrono::Duration;
use debian_control::lossy::{Relation, Relations};
use debian_control::relations::VersionConstraint;
use janitor_types::publish::Mode;
use janitor_types::{Campaign, ChangeSetId, CodebaseName};
use serde::Deserialize;
use sqlx::postgres::types::PgInterval;
use sqlx::PgPool;
use std::collections::HashMap;

pub const FIRST_RUN_BONUS: f64 = 100.0;

// Default estimation if there is no median for the campaign or the codebase.
pub const DEFAULT_ESTIMATED_DURATION: i64 = 15;
pub const DEFAULT_SCHEDULE_OFFSET: f64 = -1.0;

fn publish_mode_value(mode: &Mode) -> usize {
    match mode {
        Mode::Skip => 0,
        Mode::BuildOnly => 0,
        Mode::Push => 500,
        Mode::Propose => 400,
        Mode::AttemptPush => 450,
        Mode::Bts => 100,
        Mode::PushDerived => 200,
    }
}

#[derive(sqlx::FromRow, Debug, PartialEq)]
pub struct ScheduleRequest {
    codebase: CodebaseName,
    #[allow(dead_code)]
    branch_url: Option<String>,
    campaign: Campaign,
    context: Option<String>,
    value: Option<i64>,
    success_chance: Option<f64>,
    command: String,
    change_set: Option<ChangeSetId>,
}

impl ScheduleRequest {
    /// Codebase this request would schedule.
    pub fn codebase(&self) -> &CodebaseName {
        &self.codebase
    }

    /// Campaign this request would schedule.
    pub fn campaign(&self) -> &Campaign {
        &self.campaign
    }

    /// Command the run would execute.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Candidate value used to order the queue.
    pub fn value(&self) -> Option<i64> {
        self.value
    }
}

#[derive(sqlx::FromRow)]
struct ScheduleRequestRow {
    #[sqlx(flatten)]
    request: ScheduleRequest,
    publish_modes: Option<Vec<Mode>>,
}

pub async fn iter_schedule_requests_from_candidates(
    conn: &PgPool,
    codebases: Option<&[CodebaseName]>,
    campaign: Option<&Campaign>,
) -> Result<impl Iterator<Item = ScheduleRequest>, sqlx::Error> {
    // named_publish_policy.per_branch_policy is an array of
    // branch_publish_policy composite rows; unnest it in a correlated
    // subquery to pull out the mode column for each per-branch entry.
    let mut query = sqlx::QueryBuilder::new(
        r###"
SELECT
  codebase.name AS codebase,
  codebase.branch_url AS branch_url,
  candidate.campaign,
  candidate.context AS context,
  candidate.value::bigint AS value,
  candidate.success_chance AS success_chance,
  (
    SELECT array_agg(p.mode)
    FROM unnest(named_publish_policy.per_branch_policy) p
  ) AS publish_modes,
  candidate.command AS command,
  candidate.change_set AS change_set
FROM candidate
INNER JOIN codebase on codebase.name = candidate.codebase
INNER JOIN named_publish_policy ON
    named_publish_policy.name = candidate.publish_policy
WHERE TRUE
"###,
    );
    if let Some(codebases) = codebases {
        query.push(" AND codebase.name = ANY(");
        query.push_bind(codebases);
        query.push("::text[])");
    }
    if let Some(campaign) = campaign {
        query.push(" AND candidate.campaign = ");
        query.push_bind(campaign);
    }

    let rows: Vec<ScheduleRequestRow> = query.build_query_as().fetch_all(conn).await?;

    Ok(rows.into_iter().map(|row| {
        let mut req = row.request;

        let publish_value = row
            .publish_modes
            .unwrap_or_default()
            .iter()
            .map(publish_mode_value)
            .sum::<usize>() as i64;
        req.value = req.value.map(|v| v + publish_value);

        req
    }))
}

async fn estimate_duration_campaign_codebase(
    conn: &PgPool,
    codebase: Option<&CodebaseName>,
    campaign: Option<&Campaign>,
) -> Result<Option<Duration>, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::new(
        r###"
SELECT AVG(finish_time - start_time) FROM run
WHERE failure_transient is not True
"###,
    );
    if let Some(codebase) = codebase {
        query.push(" AND codebase = ");
        query.push_bind(codebase);
    }
    if let Some(campaign) = campaign {
        query.push(" AND campaign = ");
        query.push_bind(campaign);
    }
    // AVG(...) with no matching rows returns a single-row NULL, not
    // zero rows -- so we must decode the scalar as Option<PgInterval>
    // and flatten, otherwise fetch_optional returns Some(NULL) and
    // decoding blows up.
    let query = query.build_query_scalar::<Option<PgInterval>>();
    let duration: Option<PgInterval> = query.fetch_optional(conn).await?.flatten();
    Ok(duration.as_ref().map(interval_to_duration))
}

/// Convert an interval the way asyncpg does, counting a month as 30 days and
/// a year as 365 days.
fn interval_to_duration(interval: &PgInterval) -> Duration {
    let years = i64::from(interval.months / 12);
    let months = i64::from(interval.months % 12);
    Duration::days(i64::from(interval.days) + months * 30 + years * 365)
        + Duration::microseconds(interval.microseconds)
}

fn total_microseconds(duration: Duration) -> i128 {
    i128::from(duration.num_seconds()) * 1_000_000 + i128::from(duration.subsec_nanos() / 1000)
}

/// Equivalent of Python's `timedelta.total_seconds()`.
fn total_seconds(duration: Duration) -> f64 {
    total_microseconds(duration) as f64 / 1e6
}

/// Equivalent of Python's `timedelta(seconds=seconds)`, which rounds the
/// fractional part to the nearest microsecond.
fn duration_from_seconds(seconds: f64) -> Duration {
    let whole = seconds.trunc();
    Duration::seconds(whole as i64)
        + Duration::microseconds(((seconds - whole) * 1e6).round_ties_even() as i64)
}

/// Estimate the duration of a codebase build for a certain campaign.
async fn estimate_duration(
    conn: &PgPool,
    codebase: &CodebaseName,
    campaign: &Campaign,
) -> Result<Duration, sqlx::Error> {
    if let Some(estimated_duration) =
        estimate_duration_campaign_codebase(conn, Some(codebase), Some(campaign)).await?
    {
        Ok(estimated_duration)
    } else {
        estimate_duration_from_other_runs(conn, codebase, campaign).await
    }
}

/// Estimate the duration from other campaigns for `codebase`, then from
/// other codebases for `campaign`, falling back to a fixed default.
async fn estimate_duration_from_other_runs(
    conn: &PgPool,
    codebase: &CodebaseName,
    campaign: &Campaign,
) -> Result<Duration, sqlx::Error> {
    if let Some(estimated_duration) =
        estimate_duration_campaign_codebase(conn, Some(codebase), None).await?
    {
        Ok(estimated_duration)
    } else if let Some(estimated_duration) =
        estimate_duration_campaign_codebase(conn, None, Some(campaign)).await?
    {
        Ok(estimated_duration)
    } else {
        Ok(Duration::seconds(DEFAULT_ESTIMATED_DURATION))
    }
}

async fn estimate_success_probability_and_duration(
    conn: &PgPool,
    codebase: &CodebaseName,
    campaign: &Campaign,
    context: Option<&str>,
) -> Result<(f64, chrono::Duration, usize), sqlx::Error> {
    // TODO(jelmer): Bias this towards recent runs?
    let mut total = 0;
    let mut success = 0;
    let mut same_context_multiplier = if context.is_none() { 0.5 } else { 1.0 };
    let mut durations = vec![];
    #[derive(sqlx::FromRow)]
    struct Run {
        id: String,
        result_code: String,
        instigated_context: Option<String>,
        context: Option<String>,
        failure_details: Option<serde_json::Value>,
        duration: PgInterval,
        start_time: chrono::NaiveDateTime,
    }

    // In some cases, we want to ignore certain results when guessing whether a future run is going to
    // be successful.  For example, some results are transient, or sometimes new runs will give a
    // clearer error message.
    fn ignore_result_code(run: &Run) -> bool {
        match run.result_code.as_str() {
            "worker-failure" => (chrono::Utc::now().naive_utc() - run.start_time).num_days() > 0,
            _ => false,
        }
    }

    let query = sqlx::query_as::<_, Run>(
        r#"
SELECT
  id, result_code, instigated_context, context, failure_details,
  finish_time - start_time AS duration,
  start_time
FROM run
WHERE codebase = $1 AND campaign = $2 AND failure_transient IS NOT True
ORDER BY start_time DESC
"#,
    );
    for run in query
        .bind(codebase)
        .bind(campaign)
        .fetch_all(conn)
        .await?
        .iter()
    {
        if ignore_result_code(run) {
            continue;
        }

        durations.push(total_seconds(interval_to_duration(&run.duration)));
        total += 1;
        if run.result_code == "success" {
            success += 1;
        }
        let mut same_context = context != Some("")
            && context.is_some()
            && [run.instigated_context.as_deref(), run.context.as_deref()].contains(&context);
        if let Some(details) = run
            .failure_details
            .as_ref()
            .filter(|_| run.result_code == "install-deps-unsatisfied-dependencies")
        {
            match relation_groups(details) {
                Ok(relations) => {
                    if deps_satisfied(conn, campaign, &relations).await? {
                        success += 1;
                        same_context = false;
                    }
                }
                Err(e) => {
                    log::error!(
                        "Bad relations in run {} ({} for {}): {}",
                        run.id,
                        campaign,
                        codebase,
                        e
                    );
                }
            }
        }
        if same_context {
            same_context_multiplier = 0.1;
        }
    }

    let estimated_duration = if total == 0 {
        // If there were no previous runs, then it doesn't really matter that we don't know the context.
        same_context_multiplier = 1.0;

        // It's going to be hard to estimate the duration, but other campaigns
        // for the same codebase might be a good candidate.
        estimate_duration_from_other_runs(conn, codebase, campaign).await?
    } else {
        duration_from_seconds(durations.iter().sum::<f64>() / durations.len() as f64)
    };

    Ok((
        ((success * 10 + 1) as f64 / (total * 10 + 1) as f64 * same_context_multiplier),
        estimated_duration,
        total,
    ))
}

// Overhead of doing a run; estimated to be roughly 20s
pub const MINIMUM_COST: f64 = 20000.0;
pub const MINIMUM_NORMALIZED_CODEBASE_VALUE: f64 = 0.1;
pub const DEFAULT_NORMALIZED_CODEBASE_VALUE: f64 = 0.5;

fn calculate_offset(
    estimated_duration: chrono::Duration,
    normalized_codebase_value: Option<f64>,
    estimated_probability_of_success: f64,
    candidate_value: Option<f64>,
    total_previous_runs: usize,
    mut success_chance: Option<f64>,
) -> f64 {
    let normalized_codebase_value =
        normalized_codebase_value.unwrap_or(DEFAULT_NORMALIZED_CODEBASE_VALUE);

    let normalized_codebase_value =
        f64::max(MINIMUM_NORMALIZED_CODEBASE_VALUE, normalized_codebase_value);
    assert!(
        normalized_codebase_value > 0.0,
        "normalized codebase value is {}",
        normalized_codebase_value
    );

    let candidate_value = candidate_value.map_or(1.0, |v| {
        if total_previous_runs == 0 {
            v + FIRST_RUN_BONUS
        } else {
            v
        }
    });

    assert!(
        candidate_value > 0.0,
        "candidate value is {}",
        candidate_value
    );

    assert!(
        (0.0..=1.0).contains(&estimated_probability_of_success),
        "Probability of success: {}",
        estimated_probability_of_success
    );

    if let Some(success_chance) = success_chance.as_mut() {
        *success_chance *= estimated_probability_of_success;
    }

    // Estimated cost of doing the run, in milliseconds. Like the Python
    // implementation, this adds the microseconds component on top of the
    // total duration.
    let estimated_cost = MINIMUM_COST
        + (1000.0 * total_seconds(estimated_duration)
            + (total_microseconds(estimated_duration).rem_euclid(1_000_000) as f64 / 1000.0));
    assert!(estimated_cost > 0.0, "Estimated cost: {}", estimated_cost);

    let estimated_value =
        normalized_codebase_value * estimated_probability_of_success * candidate_value;
    assert!(estimated_value > 0.0, "Estimated value: normalized_codebase_value({}) * estimated_probability_of_success({}) * candidate_value({})", normalized_codebase_value, estimated_probability_of_success, candidate_value);

    log::debug!(
        "normalized_codebase_value({}) * probability_of_success({}) * candidate_value({}) = estimated_value({}), estimated cost ({})", normalized_codebase_value,
        estimated_probability_of_success,
        candidate_value,
        estimated_value,
        estimated_cost,
    );

    estimated_cost / estimated_value
}

/// Schedule a regular (non-control) queue item for the given campaign
/// and codebase, computing an offset from the estimated success
/// probability, duration and candidate value.
pub async fn do_schedule_regular(
    conn: &PgPool,
    codebase: &CodebaseName,
    campaign: &Campaign,
    command: Option<&str>,
    candidate_value: Option<f64>,
    success_chance: Option<f64>,
    mut normalized_codebase_value: Option<f64>,
    requester: Option<&str>,
    default_offset: f64,
    context: Option<&str>,
    change_set: Option<&ChangeSetId>,
    dry_run: bool,
    refresh: bool,
    bucket: Option<&str>,
) -> Result<(f64, chrono::Duration, i32, String), Error> {
    let (candidate_value, success_chance, command, context) = if candidate_value.is_none()
        || success_chance.is_none()
        || command.is_none()
    {
        // `candidate.value` is `integer` and `candidate.success_chance`
        // is `float`, both nullable. Decoding either as non-Option
        // fails at runtime when the row leaves them unset. Preserve
        // Option semantics so downstream defaulting (matches Python's
        // `row["value"] -> None`) can propagate.
        let candidate = sqlx::query_as::<_, (Option<i32>, Option<f64>, String, Option<String>)>(
            "SELECT value, success_chance, command, context FROM candidate WHERE codebase = $1 and campaign = $2 and coalesce(change_set, '') = $3").bind(codebase).bind(campaign).bind(change_set.map_or("", |c| c.as_str())).fetch_optional(conn).await?;
        let candidate = if let Some(candidate) = candidate {
            candidate
        } else {
            return Err(Error::CandidateUnavailable {
                campaign: campaign.clone(),
                codebase: codebase.clone(),
            });
        };
        (
            candidate_value.or_else(|| candidate.0.map(|v| v as f64)),
            success_chance.or(candidate.1),
            command.unwrap_or(&candidate.2).to_owned(),
            if let Some(context) = context {
                Some(context.to_string())
            } else {
                candidate.3.map(|s| s.to_owned())
            },
        )
    } else {
        (
            candidate_value,
            success_chance,
            command.unwrap().to_string(),
            context.map(|s| s.to_owned()),
        )
    };

    let (estimated_probability_of_success, estimated_duration, total_previous_runs) =
        estimate_success_probability_and_duration(conn, codebase, campaign, context.as_deref())
            .await?;

    assert!(
        estimated_duration >= chrono::Duration::seconds(0),
        "{}: estimated duration < 0.0: {}",
        codebase,
        estimated_duration
    );

    if normalized_codebase_value.is_none() {
        // `1.0 * value` produces NUMERIC in Postgres; cast the outer
        // result to double precision so sqlx can decode into f64.
        normalized_codebase_value = sqlx::query_scalar::<_, f64>(
            "select coalesce(least(1.0 * value / (select max(value) from codebase), 1.0), 1.0)::float8 from codebase WHERE name = $1").bind(codebase).fetch_optional(conn).await?
    }

    let offset = calculate_offset(
        estimated_duration,
        normalized_codebase_value,
        estimated_probability_of_success,
        candidate_value,
        total_previous_runs,
        success_chance,
    );
    assert!(offset > 0.0);
    let offset = default_offset + offset;
    let bucket = bucket.unwrap_or("default");

    let requester = requester.unwrap_or("scheduler");

    assert!(!command.is_empty());
    let (queue_id, bucket): (i32, String) = if !dry_run {
        let queue = Queue::new(conn);
        let (queue_id, actual_bucket) = queue
            .add(
                codebase,
                &command,
                campaign,
                change_set,
                offset,
                bucket,
                context.as_deref(),
                Some(estimated_duration),
                refresh,
                Some(requester),
            )
            .await?;
        (queue_id, actual_bucket)
    } else {
        (-1, bucket.to_owned())
    };
    log::debug!(
        "Scheduled {} ({}) with offset {}",
        codebase,
        campaign,
        offset
    );
    Ok((offset, estimated_duration, queue_id, bucket))
}

pub async fn bulk_add_to_queue(
    conn: &PgPool,
    todo: &[ScheduleRequest],
    dry_run: bool,
    default_offset: f64,
    bucket: Option<&str>,
    requester: Option<&str>,
    refresh: bool,
) -> Result<(), Error> {
    let bucket = bucket.unwrap_or("default");
    let codebase_values = sqlx::query_as::<_, (String, f64)>(
        "SELECT name, coalesce(value, 0)::float8 FROM codebase WHERE name IS NOT NULL",
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect::<HashMap<_, _>>();
    let max_codebase_value = if !codebase_values.is_empty() {
        codebase_values
            .values()
            .copied()
            .max_by(|a, b| a.partial_cmp(b).unwrap())
    } else {
        None
    };
    let max_codebase_value = max_codebase_value.filter(|&v| v > 0.0);
    if let Some(max_codebase_value) = max_codebase_value {
        log::info!("Maximum value: {}", max_codebase_value);
    }
    for req in todo {
        let normalized_codebase_value = if let Some(max_codebase_value) = max_codebase_value {
            std::cmp::min_by(
                codebase_values
                    .get(req.codebase.as_str())
                    .copied()
                    .unwrap_or(0.0)
                    / max_codebase_value,
                1.0,
                |a, b| a.partial_cmp(b).unwrap(),
            )
        } else {
            1.0
        };
        do_schedule_regular(
            conn,
            &req.codebase,
            &req.campaign,
            Some(&req.command),
            req.value.map(|v| v as f64),
            req.success_chance,
            Some(normalized_codebase_value),
            requester,
            default_offset,
            req.context.as_deref(),
            req.change_set.as_ref(),
            dry_run,
            refresh,
            Some(bucket),
        )
        .await?;
    }

    Ok(())
}

/// Parse the relations in the failure details of a run.
fn relation_groups(details: &serde_json::Value) -> Result<Relations, String> {
    let details = UnsatisfiedAptDependencies::deserialize(details)
        .map_err(|e| format!("invalid failure details: {}", e))?;
    let relations: Relations = details
        .relations
        .parse()
        .map_err(|e| format!("cannot parse {:?}: {}", details.relations, e))?;
    if relations.is_empty() {
        return Err(format!("no relations in {:?}", details.relations));
    }
    Ok(relations)
}

async fn dep_available(conn: &PgPool, rel: &Relation) -> Result<bool, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::new(
        r###"
SELECT
  1
FROM
  all_debian_versions
WHERE
  source = "###,
    );
    query.push_bind(rel.name.clone());

    if let Some((constraint, version)) = rel.version.as_ref() {
        query.push(" AND version ");
        query.push(match constraint {
            VersionConstraint::Equal => "=",
            VersionConstraint::GreaterThan => ">",
            VersionConstraint::GreaterThanEqual => ">=",
            VersionConstraint::LessThan => "<",
            VersionConstraint::LessThanEqual => "<=",
        });
        query.push_bind(version.clone());
    }

    let query = query.build_query_scalar::<bool>();

    Ok(query.fetch_optional(conn).await?.is_some())
}

async fn deps_satisfied(
    conn: &PgPool,
    _campaign: &Campaign,
    dependencies: &Relations,
) -> Result<bool, sqlx::Error> {
    for group in dependencies.iter() {
        let mut found = false;
        for subdep in group {
            if dep_available(conn, subdep).await? {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

pub async fn do_schedule_control(
    conn: &PgPool,
    codebase: &CodebaseName,
    change_set: Option<&ChangeSetId>,
    main_branch_revision: Option<&RevisionId>,
    offset: Option<f64>,
    refresh: bool,
    bucket: Option<&str>,
    requester: Option<&str>,
    estimated_duration: Option<chrono::Duration>,
) -> Result<(f64, chrono::Duration, i32, String), Error> {
    let mut command = vec!["brz".to_owned(), "up".to_owned()];
    if let Some(main_branch_revision) = main_branch_revision {
        command.push(format!("--revision={}", main_branch_revision));
    }
    let bucket = bucket.unwrap_or("control");
    do_schedule(
        conn,
        &Campaign::new("control").unwrap(),
        codebase,
        bucket,
        change_set,
        offset,
        refresh,
        requester,
        estimated_duration,
        Some(&shlex::try_join(command.iter().map(|x| x.as_str()).collect::<Vec<_>>()).unwrap()),
    )
    .await
}

#[derive(Debug)]
pub enum Error {
    CandidateUnavailable {
        campaign: Campaign,
        codebase: CodebaseName,
    },
    SqlError(sqlx::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::CandidateUnavailable { campaign, codebase } => {
                write!(f, "No candidate available for {} in {}", campaign, codebase)
            }
            Error::SqlError(e) => write!(f, "SQL error: {}", e),
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Error::SqlError(e)
    }
}

pub async fn do_schedule(
    conn: &PgPool,
    campaign: &Campaign,
    codebase: &CodebaseName,
    bucket: &str,
    change_set: Option<&ChangeSetId>,
    offset: Option<f64>,
    refresh: bool,
    requester: Option<&str>,
    estimated_duration: Option<chrono::Duration>,
    command: Option<&str>,
) -> Result<(f64, chrono::Duration, i32, String), Error> {
    let offset = offset.unwrap_or(DEFAULT_SCHEDULE_OFFSET);
    let command = if let Some(command) = command {
        command.to_string()
    } else {
        let candidate: Option<(String,)> =
            sqlx::query_as("SELECT command FROM candidate WHERE codebase = $1 AND campaign = $2")
                .bind(codebase)
                .bind(campaign)
                .fetch_optional(conn)
                .await?;
        if candidate.is_none() {
            return Err(Error::CandidateUnavailable {
                campaign: campaign.to_owned(),
                codebase: codebase.to_owned(),
            });
        }
        candidate.unwrap().0
    };
    let estimated_duration = if let Some(estimated_duration) = estimated_duration {
        estimated_duration
    } else {
        estimate_duration(conn, codebase, campaign).await?
    };
    let queue = Queue::new(conn);
    let (queue_id, bucket) = queue
        .add(
            codebase,
            &command,
            campaign,
            change_set,
            offset,
            bucket,
            None,
            Some(estimated_duration),
            refresh,
            requester,
        )
        .await?;
    Ok((offset, estimated_duration, queue_id, bucket))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_offset_longer_duration_higher_offset() {
        let offset_short =
            calculate_offset(Duration::seconds(10), Some(0.5), 0.5, Some(100.0), 5, None);
        let offset_long =
            calculate_offset(Duration::seconds(600), Some(0.5), 0.5, Some(100.0), 5, None);
        assert!(offset_long > offset_short);
    }

    #[test]
    fn test_calculate_offset_higher_codebase_value_lower_offset() {
        let offset_high = calculate_offset(
            Duration::seconds(60),
            Some(1.0), // high codebase value
            0.5,
            Some(100.0),
            5,
            None,
        );
        let offset_low = calculate_offset(
            Duration::seconds(60),
            Some(0.2), // low codebase value
            0.5,
            Some(100.0),
            5,
            None,
        );
        assert!(offset_high < offset_low);
    }

    #[test]
    fn test_calculate_offset_higher_probability_lower_offset() {
        let offset_high = calculate_offset(
            Duration::seconds(60),
            Some(0.5),
            0.9, // high probability
            Some(100.0),
            5,
            None,
        );
        let offset_low = calculate_offset(
            Duration::seconds(60),
            Some(0.5),
            0.1, // low probability
            Some(100.0),
            5,
            None,
        );
        assert!(offset_high < offset_low);
    }

    #[test]
    fn test_calculate_offset_higher_candidate_value_lower_offset() {
        let offset_high = calculate_offset(
            Duration::seconds(60),
            Some(0.5),
            0.5,
            Some(1000.0), // high candidate value
            5,
            None,
        );
        let offset_low = calculate_offset(
            Duration::seconds(60),
            Some(0.5),
            0.5,
            Some(10.0), // low candidate value
            5,
            None,
        );
        assert!(offset_high < offset_low);
    }

    #[test]
    fn test_calculate_offset_formula_correctness() {
        // Verify the formula: estimated_cost / estimated_value
        // Cost = MINIMUM_COST + (1000 * seconds) + (microseconds / 1000)
        // Value = codebase_value * probability * candidate_value
        let duration = Duration::seconds(60);
        let codebase_value = 0.5;
        let probability = 0.8;
        let candidate_value = 100.0;

        let offset = calculate_offset(
            duration,
            Some(codebase_value),
            probability,
            Some(candidate_value),
            5, // not first run, so no bonus
            None,
        );

        let expected_cost = MINIMUM_COST + 1000.0 * duration.num_seconds() as f64;
        let expected_value = codebase_value * probability * candidate_value;
        let expected_offset = expected_cost / expected_value;

        assert_eq!(offset, expected_offset);
    }

    #[test]
    fn test_calculate_offset_first_run_bonus_amount() {
        // Verify the first-run bonus adds FIRST_RUN_BONUS to candidate value
        let duration = Duration::seconds(60);
        let codebase_value = 0.5;
        let probability = 0.8;
        let candidate_value = 100.0;

        let offset = calculate_offset(
            duration,
            Some(codebase_value),
            probability,
            Some(candidate_value),
            0, // first run
            None,
        );

        let expected_cost = MINIMUM_COST + 1000.0 * duration.num_seconds() as f64;
        let expected_value = codebase_value * probability * (candidate_value + FIRST_RUN_BONUS);
        let expected_offset = expected_cost / expected_value;

        assert_eq!(offset, expected_offset);
    }

    #[test]
    fn test_calculate_offset_candidate_value_none_first_run() {
        // None candidate value defaults to 1.0 without FIRST_RUN_BONUS
        // (bonus only applies when candidate_value is Some)
        let duration = Duration::seconds(60);
        let offset = calculate_offset(
            duration,
            Some(0.5),
            0.5,
            None,
            0, // first run
            None,
        );

        let expected_cost = MINIMUM_COST + 1000.0 * duration.num_seconds() as f64;
        let expected_value = 0.5 * 0.5 * 1.0;
        let expected_offset = expected_cost / expected_value;

        assert_eq!(offset, expected_offset);
    }

    #[test]
    fn test_calculate_offset_cost_units() {
        // Matches Python's 1000 * total_seconds() + microseconds / 1000.
        let offset = calculate_offset(Duration::milliseconds(1500), Some(1.0), 1.0, None, 5, None);
        assert_eq!(offset, 22000.0);
        let offset = calculate_offset(Duration::seconds(60), Some(1.0), 1.0, None, 5, None);
        assert_eq!(offset, 80000.0);
    }

    /// Load the production schema into a fresh test database and add
    /// the `codebase` and `change_set` rows that runs reference.
    #[cfg(feature = "testing")]
    async fn setup_run_database(
        codebase: &CodebaseName,
    ) -> Option<crate::test_utils::TestDatabase> {
        let db = crate::test_utils::TestDatabase::new_optional_with_schema(
            crate::test_utils::TestSchema::Core,
        )
        .await
        .unwrap()?;
        sqlx::query(
            "INSERT INTO codebase (name, branch_url, url, vcs_type) VALUES ($1, $2, $2, 'git')",
        )
        .bind(codebase)
        .bind(format!("https://example.invalid/{}", codebase))
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes')")
            .execute(db.pool())
            .await
            .unwrap();
        Some(db)
    }

    /// The schedule requests for `codebases` and `campaign`, sorted by
    /// codebase, campaign and change set.
    #[cfg(feature = "testing")]
    async fn sorted_schedule_requests(
        pool: &PgPool,
        codebases: Option<&[&str]>,
        campaign: Option<&str>,
    ) -> Vec<ScheduleRequest> {
        let codebases: Option<Vec<CodebaseName>> =
            codebases.map(|c| c.iter().map(|c| CodebaseName::new(*c).unwrap()).collect());
        let campaign = campaign.map(|c| Campaign::new(c).unwrap());
        let mut requests: Vec<ScheduleRequest> =
            iter_schedule_requests_from_candidates(pool, codebases.as_deref(), campaign.as_ref())
                .await
                .unwrap()
                .collect();
        requests.sort_by(|a, b| {
            (&a.codebase, &a.campaign, &a.change_set).cmp(&(
                &b.codebase,
                &b.campaign,
                &b.change_set,
            ))
        });
        requests
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn test_iter_schedule_requests_from_candidates() {
        let Some(db) = setup_run_database(&CodebaseName::new("cb").unwrap()).await else {
            return;
        };
        let pool = db.pool();
        // "bare" has no branch URL. "no-branches" has no per-branch policy.
        sqlx::raw_sql(
            "INSERT INTO codebase (name) VALUES ('bare');
             INSERT INTO named_publish_policy (name, per_branch_policy) VALUES
             ('propose', ARRAY[ROW('main', 'propose', NULL)::branch_publish_policy]),
             ('attempt-push-and-bts', ARRAY[ROW('main', 'attempt-push', NULL)::branch_publish_policy,
                                            ROW('upstream', 'bts', NULL)::branch_publish_policy]),
             ('no-branches', NULL);
             INSERT INTO candidate (campaign, command, codebase, value, context, success_chance,
                                    publish_policy, change_set) VALUES
             ('lintian-fixes', 'lintian-brush', 'cb', 5, 'ctx', 0.5, 'propose', NULL),
             ('lintian-fixes', 'lintian-brush', 'cb', 3, NULL, NULL, 'attempt-push-and-bts', 'cs'),
             ('debianize', 'debianize', 'cb', 7, NULL, 0.25, 'no-branches', NULL),
             ('lintian-fixes', 'lintian-brush', 'bare', NULL, NULL, NULL, 'propose', NULL)",
        )
        .execute(pool)
        .await
        .unwrap();

        // Each value is the candidate value plus the value of every
        // publish mode in its policy: 400 for propose, 450 for attempt-push
        // and 100 for bts. A candidate without a value keeps none.
        let bare_lintian_fixes = ScheduleRequest {
            codebase: CodebaseName::new("bare").unwrap(),
            branch_url: None,
            campaign: Campaign::new("lintian-fixes").unwrap(),
            context: None,
            value: None,
            success_chance: None,
            command: "lintian-brush".to_string(),
            change_set: None,
        };
        let cb_debianize = ScheduleRequest {
            codebase: CodebaseName::new("cb").unwrap(),
            branch_url: Some("https://example.invalid/cb".to_string()),
            campaign: Campaign::new("debianize").unwrap(),
            context: None,
            value: Some(7),
            success_chance: Some(0.25),
            command: "debianize".to_string(),
            change_set: None,
        };
        let cb_lintian_fixes = ScheduleRequest {
            codebase: CodebaseName::new("cb").unwrap(),
            branch_url: Some("https://example.invalid/cb".to_string()),
            campaign: Campaign::new("lintian-fixes").unwrap(),
            context: Some("ctx".to_string()),
            value: Some(405),
            success_chance: Some(0.5),
            command: "lintian-brush".to_string(),
            change_set: None,
        };
        let cb_lintian_fixes_cs = ScheduleRequest {
            codebase: CodebaseName::new("cb").unwrap(),
            branch_url: Some("https://example.invalid/cb".to_string()),
            campaign: Campaign::new("lintian-fixes").unwrap(),
            context: None,
            value: Some(553),
            success_chance: None,
            command: "lintian-brush".to_string(),
            change_set: Some(ChangeSetId::new("cs").unwrap()),
        };

        assert_eq!(
            sorted_schedule_requests(pool, None, None)
                .await
                .iter()
                .collect::<Vec<_>>(),
            [
                &bare_lintian_fixes,
                &cb_debianize,
                &cb_lintian_fixes,
                &cb_lintian_fixes_cs
            ]
        );
        assert_eq!(
            sorted_schedule_requests(pool, Some(&["bare"]), None)
                .await
                .iter()
                .collect::<Vec<_>>(),
            [&bare_lintian_fixes]
        );
        assert_eq!(
            sorted_schedule_requests(pool, None, Some("lintian-fixes"))
                .await
                .iter()
                .collect::<Vec<_>>(),
            [&bare_lintian_fixes, &cb_lintian_fixes, &cb_lintian_fixes_cs]
        );
        assert_eq!(
            sorted_schedule_requests(pool, Some(&["cb", "bare"]), Some("debianize"))
                .await
                .iter()
                .collect::<Vec<_>>(),
            [&cb_debianize]
        );
        assert!(sorted_schedule_requests(pool, Some(&["missing"]), None)
            .await
            .is_empty());
        assert!(sorted_schedule_requests(pool, Some(&[]), None)
            .await
            .is_empty());
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn test_bulk_add_to_queue() {
        let Some(db) = setup_run_database(&CodebaseName::new("cb").unwrap()).await else {
            return;
        };
        let pool = db.pool();
        sqlx::raw_sql(
            "INSERT INTO codebase (name, branch_url, url, vcs_type)
             VALUES ('other', 'https://example.invalid/other', 'https://example.invalid/other', 'git');
             INSERT INTO named_publish_policy (name, per_branch_policy) VALUES
             ('default', ARRAY[ROW('main', 'propose', NULL)::branch_publish_policy]);
             INSERT INTO candidate (campaign, command, codebase, value, context, success_chance,
                                    publish_policy)
             VALUES ('lintian-fixes', 'lintian-brush', 'cb', 5, 'ctx', 0.5, 'default'),
                    ('fresh-releases', 'lintian-brush', 'cb', 5, 'ctx', 0.5, 'default'),
                    ('lintian-fixes', 'lintian-brush', 'other', 5, 'ctx', 0.5, 'default')",
        )
        .execute(pool)
        .await
        .unwrap();
        let mut todo: Vec<ScheduleRequest> =
            iter_schedule_requests_from_candidates(pool, None, None)
                .await
                .unwrap()
                .collect();
        todo.sort_by(|a, b| (&a.codebase, &a.campaign).cmp(&(&b.codebase, &b.campaign)));

        let mut queues = vec![];
        // No codebase has a value yet, then cb has half the maximum.
        for values in [
            "DELETE FROM queue; UPDATE codebase SET value = NULL",
            "DELETE FROM queue; UPDATE codebase SET value = CASE name WHEN 'cb' THEN 5 ELSE 10 END",
        ] {
            sqlx::raw_sql(values).execute(pool).await.unwrap();
            bulk_add_to_queue(pool, &todo, false, 0.0, None, None, false)
                .await
                .unwrap();
            let queue: Vec<(String, String, i64)> = sqlx::query_as(
                "SELECT codebase, campaign, priority FROM queue ORDER BY codebase, campaign",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            queues.push(queue);
        }
        let rows = |first, second, third| {
            vec![
                ("cb".to_string(), "fresh-releases".to_string(), first),
                ("cb".to_string(), "lintian-fixes".to_string(), second),
                ("other".to_string(), "lintian-fixes".to_string(), third),
            ]
        };
        assert_eq!(queues, vec![rows(69, 138, 138), rows(138, 276, 207)]);
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn test_estimate_success_probability_and_duration() {
        let Some(db) = setup_run_database(&CodebaseName::new("cb").unwrap()).await else {
            return;
        };
        let pool = db.pool();
        sqlx::query(
            "INSERT INTO run (id, command, codebase, campaign, change_set, logfilenames, result_code,
                              start_time, finish_time) VALUES
             ('r1', '', 'cb', 'lintian-fixes', 'cs', '{}', 'success',
              '2024-01-01 00:00:00', '2024-01-02 00:00:01.5'),
             ('r2', '', 'cb', 'lintian-fixes', 'cs', '{}', 'some-failure',
              '2024-01-03 00:00:00', '2024-01-03 00:00:02'),
             ('r3', '', 'cb', 'lintian-fixes', 'cs', '{}', 'some-failure',
              '2024-01-04 00:00:00', '2024-01-04 00:00:03.250001')",
        )
        .execute(pool)
        .await
        .unwrap();

        let (probability, duration, total) = estimate_success_probability_and_duration(
            pool,
            &CodebaseName::new("cb").unwrap(),
            &Campaign::new("lintian-fixes").unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(probability, 11.0 / 31.0 * 0.5);
        assert_eq!(
            duration,
            Duration::seconds(28802) + Duration::microseconds(250000)
        );
        assert_eq!(total, 3);
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn test_estimate_success_probability_with_previous_runs() {
        let Some(db) = setup_run_database(&CodebaseName::new("foo").unwrap()).await else {
            return;
        };
        let pool = db.pool();
        sqlx::query(
            "INSERT INTO run (id, command, codebase, campaign, change_set, logfilenames, result_code,
                              start_time, finish_time) VALUES
             ('r1', '', 'foo', 'lintian-fixes', 'cs', '{}', 'success',
              '2024-01-01 10:00:00', '2024-01-01 10:01:00'),
             ('r2', '', 'foo', 'lintian-fixes', 'cs', '{}', 'worker-failure',
              '2024-01-02 10:00:00', '2024-01-02 10:00:30')",
        )
        .execute(pool)
        .await
        .unwrap();

        let (probability, duration, total) = estimate_success_probability_and_duration(
            pool,
            &CodebaseName::new("foo").unwrap(),
            &Campaign::new("lintian-fixes").unwrap(),
            None,
        )
        .await
        .unwrap();
        // The old worker-failure run is ignored.
        assert_eq!(total, 1);
        assert_eq!(duration, Duration::seconds(60));
        assert_eq!(probability, 0.5);
    }

    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn test_estimate_success_probability_with_bad_relations() {
        let Some(db) = setup_run_database(&CodebaseName::new("foo").unwrap()).await else {
            return;
        };
        sqlx::query(
            r#"INSERT INTO run (id, command, codebase, campaign, change_set, logfilenames, result_code,
                                start_time, finish_time, failure_details) VALUES
             ('r1', '', 'foo', 'lintian-fixes', 'cs', '{}', 'install-deps-unsatisfied-dependencies',
              '2024-01-01 10:00:00', '2024-01-01 10:01:00',
              '{"relations": "libbaz-dev (>= 1.0!x)"}'),
             ('r2', '', 'foo', 'lintian-fixes', 'cs', '{}', 'install-deps-unsatisfied-dependencies',
              '2024-01-02 10:00:00', '2024-01-02 10:01:00', '{"relations": ""}')"#,
        )
        .execute(db.pool())
        .await
        .unwrap();
        let (probability, duration, total) = estimate_success_probability_and_duration(
            db.pool(),
            &CodebaseName::new("foo").unwrap(),
            &Campaign::new("lintian-fixes").unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(probability, 1.0 / 21.0 * 0.5);
        assert_eq!(duration, Duration::seconds(60));
        assert_eq!(total, 2);
    }

    #[test]
    fn test_relation_groups() {
        assert_eq!(
            relation_groups(&serde_json::json!({"relations": "foo (>= 1.0), bar | baz"})).unwrap(),
            Relations(vec![
                vec![Relation::build("foo")
                    .version(VersionConstraint::GreaterThanEqual, "1.0")
                    .build()],
                vec![
                    Relation::build("bar").build(),
                    Relation::build("baz").build()
                ],
            ])
        );
        let e = relation_groups(&serde_json::json!({"relations": ["foo"]})).unwrap_err();
        assert!(e.starts_with("invalid failure details: "), "{}", e);
        for relations in [
            "foo (>= 1.0",
            "foo (== 1.0)",
            "foo (1.0)",
            "foo (>= 99999999999999999999:1.0)",
        ] {
            let e = relation_groups(&serde_json::json!({ "relations": relations })).unwrap_err();
            assert!(
                e.starts_with(&format!("cannot parse {:?}: ", relations)),
                "{}",
                e
            );
        }
        for relations in ["", ","] {
            assert_eq!(
                relation_groups(&serde_json::json!({ "relations": relations })).unwrap_err(),
                format!("no relations in {:?}", relations)
            );
        }
    }
}
