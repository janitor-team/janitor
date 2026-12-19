//! Database operations for the runner.

use crate::{BuilderResult, JanitorResult};
use breezyshim::RevisionId;
use chrono::{DateTime, Duration, Utc};
use janitor::state::ResultTag;
use janitor_types::VcsType;
use janitor_types::{Campaign, ChangeSetId, CodebaseName, LogFilename, Role, RunId};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use sqlx::postgres::types::PgInterval;
use sqlx::PgPool;
use std::collections::HashMap;

/// Wire-shape of a queue row joined against `codebase`, used by both
/// scoring lookups and single-item fetches. Kept next to those
/// callers so column drift is a single compile-time fix.
///
/// `command`, `refresh`, `estimated_duration`, `success_chance` and
/// `computed_score` are decoded through Option because the queue and
/// candidate tables leave them nullable (see schema/state.sql).
#[derive(sqlx::FromRow)]
struct QueueRowJoined {
    id: i64,
    command: Option<String>,
    context: Option<String>,
    estimated_duration: Option<PgInterval>,
    campaign: Campaign,
    refresh: Option<bool>,
    requester: Option<String>,
    change_set: Option<ChangeSetId>,
    codebase: CodebaseName,
    vcs_type: Option<String>,
    branch_url: Option<String>,
    subpath: Option<String>,
}

/// Wire-shape of a `run` row for the detail endpoint. Decoded from
/// the `SELECT ... FROM run` query in `get_run_detail`. The matching
/// `new_result_branch` and `debian_build` rows are fetched separately
/// and combined into a [`RunDetail`].
#[derive(sqlx::FromRow)]
pub struct RunDetailRow {
    /// Run identifier.
    pub id: RunId,
    /// Codebase of the run.
    pub codebase: CodebaseName,
    /// Campaign the run belongs to.
    pub campaign: Campaign,
    /// Publish status of the run.
    pub publish_status: String,
    /// Result code of the run.
    pub result_code: String,
    /// Main-branch revision the run was based on.
    pub main_branch_revision: Option<RevisionId>,
    /// Revision the result branch points to.
    pub revision: Option<RevisionId>,
    /// VCS type of the codebase, if known.
    pub vcs_type: Option<VcsType>,
    /// Branch URL of the codebase at the time of the run.
    pub branch_url: Option<String>,
    /// Target branch URL the run was proposing against, if any.
    pub target_branch_url: Option<String>,
    /// When the run started.
    pub start_time: chrono::DateTime<chrono::Utc>,
    /// When the run finished.
    pub finish_time: chrono::DateTime<chrono::Utc>,
    /// Command that was executed.
    pub command: Option<String>,
    /// Human-readable description of the result.
    pub description: Option<String>,
    /// Context the run started with, if any.
    pub context: Option<String>,
    /// Structured result returned by the codemod.
    pub result: Option<serde_json::Value>,
    /// Context the run was scheduled with (i.e. before any resume).
    pub instigated_context: Option<String>,
    /// Log files produced by the run.
    pub logfilenames: Vec<LogFilename>,
    /// Name of the worker that executed the run.
    pub worker_name: Option<String>,
    /// Link to the worker, if recorded on the row.
    pub worker_link: Option<String>,
    /// Tags produced by the run, if any.
    pub result_tags: Option<Vec<ResultTag>>,
    /// Change set the run belongs to.
    pub change_set: ChangeSetId,
    /// Stage at which the run failed, if any.
    pub failure_stage: Option<String>,
    /// Whether the failure is believed to be transient.
    pub failure_transient: Option<bool>,
    /// Run this one resumed from, if any.
    pub resume_from: Option<String>,
}

/// One `new_result_branch` row.
#[derive(sqlx::FromRow)]
pub struct ResultBranchRow {
    /// Role of the branch (e.g. `main`).
    pub role: Role,
    /// Remote branch name, if any.
    pub remote_name: Option<String>,
    /// Revision the branch started from.
    pub base_revision: Option<RevisionId>,
    /// Revision the branch ended at.
    pub revision: Option<RevisionId>,
}

/// A `run` row joined with its `new_result_branch` entries and
/// (optionally) its `debian_build` row.
pub struct RunDetail {
    /// The run row itself.
    pub row: RunDetailRow,
    /// Result branches produced by the run.
    pub branches: Vec<ResultBranchRow>,
    /// Debian-specific build info, if the run produced a Debian build.
    pub debian_build: Option<DebianBuildRow>,
}

/// Convert a Postgres interval to a whole-second duration, clamping
/// negative intervals to zero.
fn interval_to_duration(iv: &PgInterval) -> std::time::Duration {
    std::time::Duration::from_secs(iv.microseconds.max(0) as u64 / 1_000_000)
}

impl QueueRowJoined {
    /// Consume the row into the two halves of a `QueueAssignment`
    /// without cloning the VCS strings.
    fn into_assignment(self) -> QueueAssignment {
        let estimated_duration = self.estimated_duration.as_ref().map(interval_to_duration);
        // `queue.context` is TEXT (Python stored plain strings there);
        // QueueItem.context is Option<Value>. Parse as JSON when it
        // looks like it, otherwise wrap so Value is always valid.
        let context = self
            .context
            .map(|s| serde_json::from_str(&s).unwrap_or_else(|_| serde_json::Value::String(s)));
        QueueAssignment {
            queue_item: QueueItem {
                id: self.id,
                context,
                command: self.command.unwrap_or_default(),
                estimated_duration,
                campaign: self.campaign,
                refresh: self.refresh.unwrap_or(false),
                requester: self.requester,
                change_set: self.change_set,
                codebase: self.codebase,
            },
            vcs_info: janitor_types::api::VcsInfo {
                vcs_type: self.vcs_type,
                branch_url: self.branch_url,
                subpath: self.subpath,
            },
        }
    }
}

/// Value stored per queue id in the `assigned-queue-items` Redis hash.
#[derive(Serialize, Deserialize)]
struct AssignmentInfo {
    worker_name: String,
    log_id: RunId,
    assigned_at: String,
}

// Re-export from main crate
use crate::{QueueAssignment, QueueItem};
pub use janitor::state::{create_pool, Run};

/// Outcome of a `/finish` request from a worker.
///
/// Distinguishes a fresh store from a duplicate retry so the web
/// handler can return 409 Conflict instead of 500 (or a misleading
/// 201). See `RunnerDatabase::finish_run` for the rationale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishOutcome {
    /// First time we've seen this `run_id`; row was inserted.
    Stored,
    /// A row with this `run_id` already exists. The worker is retrying
    /// a finish whose previous response was dropped; it should stop.
    AlreadyStored,
}

/// Which runs `/admin/runs/cleanup` operates on.
pub struct CleanupRunsFilter<'a> {
    /// Result code the runs must have.
    pub result_code: &'a str,
    /// Only runs of this campaign.
    pub campaign: Option<&'a Campaign>,
    /// `ILIKE` pattern the run description must match.
    pub description_like: Option<&'a str>,
    /// Inclusive lower bound on the finish time.
    pub min_finish_time: Option<DateTime<Utc>>,
    /// Exclusive upper bound on the finish time.
    pub max_finish_time: Option<DateTime<Utc>>,
    /// Maximum number of runs to return.
    pub limit: i64,
}

/// A run selected for cleanup, with what is needed to reschedule it.
#[derive(Debug, sqlx::FromRow)]
pub struct CleanupCandidate {
    /// Run ID.
    pub id: RunId,
    /// Codebase the run was for.
    pub codebase: CodebaseName,
    /// Campaign the run was for.
    pub campaign: Campaign,
    /// Command the run used.
    pub command: String,
}

/// A failed step of [`RunnerDatabase::cleanup_runs`].
#[derive(Debug, thiserror::Error)]
#[error("{what}: {source}")]
pub struct CleanupError {
    what: String,
    source: sqlx::Error,
}

/// Database manager for runner operations using shared infrastructure.
#[derive(Clone)]
pub struct RunnerDatabase {
    shared_db: janitor::database::Database,
}

impl RunnerDatabase {
    /// Create a new database manager from shared database.
    pub fn new(pool: PgPool) -> Self {
        Self {
            shared_db: janitor::database::Database::from_pool(pool),
        }
    }

    /// Create from a janitor Database instance.
    pub fn from_database(database: janitor::database::Database) -> Self {
        Self {
            shared_db: database,
        }
    }

    /// Create a new database manager with Redis support.
    pub fn new_with_redis(pool: PgPool, redis: redis::Client) -> Self {
        Self {
            shared_db: janitor::database::Database::from_pool_with_redis(pool, redis),
        }
    }

    /// Create a new database instance with optional Redis connection from URL.
    pub async fn new_with_redis_url(
        pool: PgPool,
        redis_url: Option<String>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let shared_db = if let Some(url) = redis_url {
            // Use shared RedisManager instead of direct Redis client
            let redis_config = janitor::redis::RedisConfig::new(url);
            let redis_manager = janitor::redis::RedisManager::new(redis_config)?;
            let redis_client = redis_manager.client().as_ref().clone();
            janitor::database::Database::from_pool_with_redis(pool, redis_client)
        } else {
            janitor::database::Database::from_pool(pool)
        };

        Ok(Self { shared_db })
    }

    /// Perform a health check on the database connection.
    pub async fn health_check(&self) -> Result<(), sqlx::Error> {
        self.shared_db.test_connection().await.map_err(|e| match e {
            janitor::database::DatabaseError::Connection(e) => e,
            _ => sqlx::Error::Configuration("Database configuration error".into()),
        })
    }

    /// Get a reference to the database pool.
    pub fn pool(&self) -> &PgPool {
        self.shared_db.pool()
    }

    /// Get a reference to the Redis client if available.
    pub fn redis(&self) -> Option<&redis::Client> {
        self.shared_db.redis()
    }

    /// Convert a Run to JanitorResult with async database calls for related data.
    pub async fn run_to_janitor_result_async(
        &self,
        run: Run,
    ) -> Result<JanitorResult, sqlx::Error> {
        let resume = self
            .get_resume_info(&run.id, &run.codebase, &run.campaign)
            .await?;
        let debian_build = self.get_run_debian_build(&run.id).await?;

        let builder_result = debian_build.map(BuilderResult::from);
        let target = builder_result.as_ref().map(crate::ResultTarget::from);

        Ok(JanitorResult {
            log_id: run.id,
            branch_url: run
                .branch_url
                .map(|url| url::Url::parse(&url))
                .transpose()
                .map_err(|e| sqlx::Error::ColumnDecode {
                    index: "branch_url".to_string(),
                    source: Box::new(e),
                })?,
            subpath: None, // Not stored in run table currently
            code: run.result_code,
            transient: run.failure_transient,
            codebase: run.codebase,
            campaign: run.campaign,
            description: run.description,
            codemod: run.result,
            value: run.value.map(|v| v as u64),
            logfilenames: run.logfilenames.unwrap_or_default(),
            start_time: run.start_time,
            finish_time: run.finish_time,
            revision: run.revision,
            main_branch_revision: run.main_branch_revision,
            change_set: Some(run.change_set),
            tags: run.result_tags.map(|tags| {
                tags.into_iter()
                    .map(|tag| (tag.actual_name, Some(tag.revision)))
                    .collect()
            }),
            // TODO: remote URLs reported by the worker are not stored.
            remotes: None,
            branches: run.result_branches.map(|branches| {
                branches
                    .into_iter()
                    .map(|(fn_name, name, br, r)| (Some(fn_name), Some(name), br, r))
                    .collect()
            }),
            failure_details: run.failure_details,
            failure_stage: run.failure_stage,
            resume,
            target,
            worker_name: run.worker_name,
            vcs_type: run.vcs_type.map(|v| v.to_string()),
            target_branch_url: run.target_branch_url,
            context: run.context.and_then(|s| serde_json::from_str(&s).ok()),
            builder_result,
        })
    }

    /// Fetch the fields needed for the `GET /runs/{id}` detail
    /// response: the run row itself, its `new_result_branch` entries,
    /// and (if present) its `debian_build` row. Returns `None` when
    /// there is no such run.
    ///
    /// Debian-specific columns are queried separately rather than via
    /// a `LEFT JOIN debian_build`, because the `debian_build` table is
    /// optional and only present when the Debian schema is loaded.
    pub async fn get_run_detail(&self, run_id: &RunId) -> Result<Option<RunDetail>, sqlx::Error> {
        let row: Option<RunDetailRow> = sqlx::query_as(
            r#"
            SELECT id,
                   codebase,
                   campaign::text AS campaign,
                   publish_status::text AS publish_status,
                   result_code,
                   main_branch_revision,
                   revision,
                   vcs_type,
                   branch_url,
                   target_branch_url,
                   (start_time AT TIME ZONE 'UTC') AS start_time,
                   (finish_time AT TIME ZONE 'UTC') AS finish_time,
                   command,
                   description,
                   context,
                   result,
                   instigated_context,
                   logfilenames,
                   worker AS worker_name,
                   worker_link,
                   result_tags,
                   change_set,
                   failure_stage,
                   failure_transient,
                   resume_from
              FROM run WHERE id = $1
            "#,
        )
        .bind(run_id)
        .fetch_optional(self.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let branches: Vec<ResultBranchRow> = sqlx::query_as(
            "SELECT role, remote_name, base_revision, revision \
             FROM new_result_branch WHERE run_id = $1 \
             ORDER BY role",
        )
        .bind(run_id)
        .fetch_all(self.pool())
        .await?;

        let debian_build = self.get_run_debian_build(run_id).await?;

        Ok(Some(RunDetail {
            row,
            branches,
            debian_build,
        }))
    }

    /// Fetch the reviews recorded for a run, oldest first.
    pub async fn get_run_reviews(
        &self,
        run_id: &RunId,
    ) -> Result<Vec<janitor_types::api::runner::ReviewEntry>, sqlx::Error> {
        sqlx::query_as(
            "SELECT run_id, \
                    verdict, \
                    comment, \
                    reviewer, \
                    (reviewed_at AT TIME ZONE 'UTC') AS reviewed_at \
               FROM review \
              WHERE run_id = $1 \
              ORDER BY reviewed_at ASC",
        )
        .bind(run_id)
        .fetch_all(self.pool())
        .await
    }

    /// Fetch the detail for the most recent unabsorbed run for
    /// `(codebase, campaign)`, if any. An "unabsorbed" run is one
    /// whose result branches have not yet been merged or pushed,
    /// surfaced by the `last_unabsorbed_runs` view.
    pub async fn get_last_unabsorbed_run_detail(
        &self,
        codebase: &CodebaseName,
        campaign: &Campaign,
    ) -> Result<Option<RunDetail>, sqlx::Error> {
        let row: Option<RunDetailRow> = sqlx::query_as(
            r#"
            SELECT id,
                   codebase,
                   campaign::text AS campaign,
                   publish_status::text AS publish_status,
                   result_code,
                   main_branch_revision,
                   revision,
                   vcs_type,
                   branch_url,
                   target_branch_url,
                   (start_time AT TIME ZONE 'UTC') AS start_time,
                   (finish_time AT TIME ZONE 'UTC') AS finish_time,
                   command,
                   description,
                   context,
                   result,
                   instigated_context,
                   logfilenames,
                   worker AS worker_name,
                   worker_link,
                   result_tags,
                   change_set,
                   failure_stage,
                   failure_transient,
                   resume_from
              FROM last_unabsorbed_runs
             WHERE codebase = $1 AND campaign = $2
            "#,
        )
        .bind(codebase)
        .bind(campaign)
        .fetch_optional(self.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let branches: Vec<ResultBranchRow> = sqlx::query_as(
            "SELECT role, remote_name, base_revision, revision \
             FROM new_result_branch WHERE run_id = $1 \
             ORDER BY role",
        )
        .bind(&row.id)
        .fetch_all(self.pool())
        .await?;

        let debian_build = self.get_run_debian_build(&row.id).await?;

        Ok(Some(RunDetail {
            row,
            branches,
            debian_build,
        }))
    }

    /// Fetch the detail for the most recent successful `control`/`unchanged`
    /// run of `codebase` that was built on top of `revision` and whose
    /// change_set matches its own id (i.e. a baseline rebuild). Used by the
    /// site to show a baseline debdiff next to a changed run.
    pub async fn get_unchanged_run(
        &self,
        codebase: &CodebaseName,
        revision: &str,
    ) -> Result<Option<RunDetail>, sqlx::Error> {
        let row: Option<RunDetailRow> = sqlx::query_as(
            r#"
            SELECT id,
                   codebase,
                   campaign::text AS campaign,
                   publish_status::text AS publish_status,
                   result_code,
                   main_branch_revision,
                   revision,
                   vcs_type,
                   branch_url,
                   target_branch_url,
                   (start_time AT TIME ZONE 'UTC') AS start_time,
                   (finish_time AT TIME ZONE 'UTC') AS finish_time,
                   command,
                   description,
                   context,
                   result,
                   instigated_context,
                   logfilenames,
                   worker AS worker_name,
                   worker_link,
                   result_tags,
                   change_set,
                   failure_stage,
                   failure_transient,
                   resume_from
              FROM last_runs
             WHERE campaign IN ('control', 'unchanged')
               AND revision = $1
               AND codebase = $2
               AND result_code = 'success'
               AND change_set = id
             ORDER BY finish_time DESC
             LIMIT 1
            "#,
        )
        .bind(revision)
        .bind(codebase)
        .fetch_optional(self.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let branches: Vec<ResultBranchRow> = sqlx::query_as(
            "SELECT role, remote_name, base_revision, revision \
             FROM new_result_branch WHERE run_id = $1 \
             ORDER BY role",
        )
        .bind(&row.id)
        .fetch_all(self.pool())
        .await?;

        let debian_build = self.get_run_debian_build(&row.id).await?;

        Ok(Some(RunDetail {
            row,
            branches,
            debian_build,
        }))
    }

    /// Get a run by ID.
    pub async fn get_run(&self, run_id: &RunId) -> Result<Option<JanitorResult>, sqlx::Error> {
        // run.campaign is a postgres enum; cast it to text so sqlx decodes
        // it as a String for the Run struct. The
        // timestamps are stored without a time zone, and result_branches
        // is built from new_result_branch as the RECORD[] Run expects.
        let run: Option<Run> = sqlx::query_as(
            r#"
            SELECT id, command, description, result_code, main_branch_revision, revision,
                   context, result, campaign::text AS campaign, instigated_context, vcs_type, branch_url,
                   logfilenames, worker,
                   array(SELECT row(role, remote_name, base_revision, revision)
                         FROM new_result_branch WHERE run_id = run.id) AS result_branches,
                   result_tags, target_branch_url,
                   change_set, failure_details, failure_transient, failure_stage, codebase,
                   (start_time AT TIME ZONE 'UTC') AS start_time,
                   (finish_time AT TIME ZONE 'UTC') AS finish_time, value
            FROM run WHERE id = $1
            "#,
        )
        .bind(run_id)
        .fetch_optional(self.pool())
        .await?;

        match run {
            Some(r) => {
                let result = self.run_to_janitor_result_async(r).await?;
                Ok(Some(result))
            }
            None => Ok(None),
        }
    }

    // NOTE: store_active_run / get_active_run / get_active_runs /
    // remove_active_run / cleanup_stale_runs used to live here and
    // queried a Postgres `active_runs` table that is never created in
    // any schema, any migration, or any DDL in the repo. They have
    // been replaced by the in-memory [`crate::active_runs::ActiveRunStore`]
    // on `AppState`, matching Python's
    // `QueueProcessor.active_runs` dict.

    /// Get basic queue statistics.
    pub async fn get_queue_stats(&self) -> Result<HashMap<String, i64>, sqlx::Error> {
        // "active" counts live in Redis via `ActiveRunStore`, not
        // Postgres -- so the SQL side only reports queue depth and
        // historical run outcomes. Callers that need active-run
        // counts should read them from `AppState.active_runs`.
        #[derive(sqlx::FromRow)]
        struct StatRow {
            key: String,
            value: i64,
        }
        let rows: Vec<StatRow> = sqlx::query_as(
            r#"
            SELECT 'total' as key, COUNT(*)::bigint as value FROM queue
            UNION ALL
            SELECT 'succeeded' as key, COUNT(*)::bigint as value FROM run WHERE result_code = 'success'
            UNION ALL
            SELECT 'failed' as key, COUNT(*)::bigint as value FROM run WHERE result_code != 'success'
            "#,
        )
        .fetch_all(self.pool())
        .await?;

        Ok(rows.into_iter().map(|r| (r.key, r.value)).collect())
    }

    /// Insert a change_set row, ignoring conflicts.
    pub async fn store_change_set(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        name: &ChangeSetId,
        campaign: &Campaign,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO change_set (id, campaign) VALUES ($1, $2) ON CONFLICT DO NOTHING")
            .bind(name)
            .bind(campaign)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// Insert a completed run into the `run` table along with its
    /// per-role `new_result_branch` rows. The caller is responsible for
    /// providing a transaction; `finish_run` wraps this,
    /// `store_change_set`, and the `queue` deletion in a single
    /// transaction so that either all of them happen or none do.
    pub async fn store_run(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        result: &JanitorResult,
        command: &str,
        instigated_context: Option<&serde_json::Value>,
    ) -> Result<(), sqlx::Error> {
        // result_tags is a result_tag[] (composite of (actual_name, revision)).
        // Reconstruct it server-side from two parallel text[] binds via
        // unnest, which avoids having to encode composite arrays from Rust.
        let (tag_names, tag_revisions): (Vec<String>, Vec<String>) =
            if let Some(tags) = &result.tags {
                tags.iter()
                    .map(|(n, r)| {
                        (
                            n.clone(),
                            r.as_ref().map(|r| r.to_string()).unwrap_or_default(),
                        )
                    })
                    .unzip()
            } else {
                (Vec::new(), Vec::new())
            };

        let logfilenames: Vec<String> = result.logfilenames.clone();
        let result_tags_present = !tag_names.is_empty();

        sqlx::query(
            r#"
-- run.vcs_type is a postgres enum; cast from bound text so postgres
-- doesn't refuse with "column vcs_type is of type vcs_type but
-- expression is of type text".
INSERT INTO run (
    id, command, description, result_code,
    start_time, finish_time, instigated_context, context,
    main_branch_revision, revision, result, campaign,
    vcs_type, branch_url, subpath, logfilenames,
    value, worker,
    result_tags,
    resume_from, failure_details, failure_stage,
    target_branch_url, change_set, failure_transient, codebase
) VALUES (
    $1, $2, $3, $4,
    $5, $6, $7, $8,
    $9, $10, $11, $12,
    $13::text::vcs_type, $14, $15, $16,
    $17, $18,
    CASE WHEN $21::boolean THEN (
        SELECT array_agg(ROW(n, r)::result_tag)
        FROM unnest($19::text[], $20::text[]) AS t(n, r)
    ) ELSE NULL END,
    $22, $23, $24,
    $25, $26, $27, $28
)
"#,
        )
        .bind(&result.log_id)
        .bind(command)
        .bind(result.description.as_deref())
        .bind(&result.code)
        .bind(result.start_time)
        .bind(result.finish_time)
        .bind(instigated_context)
        .bind(result.context.as_ref())
        .bind(result.main_branch_revision.as_ref().map(|r| r.to_string()))
        .bind(result.revision.as_ref().map(|r| r.to_string()))
        .bind(result.codemod.as_ref())
        .bind(&result.campaign)
        .bind(result.vcs_type.as_deref())
        .bind(result.branch_url.as_ref().map(url::Url::as_str))
        .bind(result.subpath.as_deref())
        .bind(&logfilenames)
        .bind(result.value.map(|v| v as i32))
        .bind(result.worker_name.as_deref())
        .bind(&tag_names)
        .bind(&tag_revisions)
        .bind(result_tags_present)
        .bind(result.resume.as_ref().map(|r| r.run_id.as_str()))
        .bind(result.failure_details.as_ref())
        .bind(result.failure_stage.as_deref())
        .bind(result.target_branch_url.as_deref())
        .bind(result.change_set.as_deref())
        .bind(result.transient)
        .bind(&result.codebase)
        .execute(&mut **tx)
        .await?;

        if let Some(branches) = &result.branches {
            // Sanity check: roles must be unique within a single run.
            let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for (role, _, _, _) in branches {
                if let Some(r) = role.as_deref() {
                    if !seen.insert(r) {
                        log::error!(
                            "Duplicate result branch role {} for run {}",
                            r,
                            result.log_id
                        );
                    }
                }
            }
            for (role, remote_name, base_revision, revision) in branches {
                sqlx::query(
                    r#"INSERT INTO new_result_branch
                        (run_id, role, remote_name, base_revision, revision)
                       VALUES ($1, $2, $3, $4, $5)"#,
                )
                .bind(&result.log_id)
                .bind(role.as_deref())
                .bind(remote_name.as_deref())
                .bind(base_revision.as_ref().map(|r| r.to_string()))
                .bind(revision.as_ref().map(|r| r.to_string()))
                .execute(&mut **tx)
                .await?;
            }
        }

        Ok(())
    }

    /// Persist a completed run atomically: create a change_set row if
    /// the run doesn't already belong to one, insert the `run` row and
    /// any per-role `new_result_branch` rows, insert the `debian_build`
    /// row when present, and delete the corresponding queue entry --
    /// all in a single transaction.
    ///
    /// Returns `FinishOutcome::AlreadyStored` if the run row already
    /// exists, also when an overlapping call stores it between the
    /// check and the `INSERT INTO run`. The web handler turns that into
    /// a 409 Conflict so the worker can abort its retry loop, where a
    /// 500 would look like a transient server error to it.
    pub async fn finish_run(
        &self,
        result: &mut JanitorResult,
        command: &str,
        instigated_context: Option<&serde_json::Value>,
        queue_id: i64,
    ) -> Result<FinishOutcome, sqlx::Error> {
        // Idempotency guard. Cheap (PK lookup); we surface
        // AlreadyStored to the caller rather than silently no-op'ing
        // so the client sees the truth (409, not 201) and the
        // operator can spot retry storms in metrics.
        let already: Option<String> = sqlx::query_scalar("SELECT id FROM run WHERE id = $1")
            .bind(&result.log_id)
            .fetch_optional(self.pool())
            .await?;
        if already.is_some() {
            // Best-effort queue cleanup so the queued item doesn't sit
            // around when the worker re-finishes after a transient
            // network hiccup. Harmless if the previous attempt already
            // deleted it.
            let _ = sqlx::query("DELETE FROM queue WHERE id = $1")
                .bind(queue_id)
                .execute(self.pool())
                .await;
            log::info!(
                "finish_run: run {} already stored; signalling AlreadyStored",
                result.log_id
            );
            return Ok(FinishOutcome::AlreadyStored);
        }

        let mut tx = self.pool().begin().await?;

        if matches!(result.change_set.as_deref(), None | Some("")) {
            let change_set = ChangeSetId::new(result.log_id.as_str())
                .expect("a run id is a valid change set id");
            self.store_change_set(&mut tx, &change_set, &result.campaign)
                .await?;
            result.change_set = Some(change_set);
        }

        match self
            .store_run(&mut tx, result, command, instigated_context)
            .await
        {
            // An overlapping /finish for this run stored it after our check above.
            Err(sqlx::Error::Database(e)) if e.constraint() == Some("run_pkey") => {
                return Ok(FinishOutcome::AlreadyStored);
            }
            r => r?,
        }

        if let Some(revision) = &result.main_branch_revision {
            sqlx::query(
                "UPDATE codebase SET vcs_last_revision = $1, last_scanned = $3
                 WHERE name = $2 AND (last_scanned IS NULL OR last_scanned < $3)",
            )
            .bind(revision.to_string())
            .bind(&result.codebase)
            .bind(result.start_time.naive_utc())
            .execute(&mut *tx)
            .await?;
        }

        if let Some(builder_result) = &result.builder_result {
            self.store_builder_result_tx(&mut tx, &result.log_id, builder_result)
                .await?;
        }

        sqlx::query("DELETE FROM queue WHERE id = $1")
            .bind(queue_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        crate::metrics::MetricsCollector::record_run_completion(
            &result.campaign,
            &result.code,
            (result.finish_time - result.start_time).num_milliseconds() as f64 / 1000.0,
        );
        Ok(FinishOutcome::Stored)
    }

    /// Transaction-aware counterpart of [`store_builder_result`], so
    /// callers that already hold a transaction (e.g. the finish-run
    /// path) can include the debian_build insert in the same atomic
    /// unit as the `run` insert.
    pub async fn store_builder_result_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        run_id: &RunId,
        builder_result: &BuilderResult,
    ) -> Result<(), sqlx::Error> {
        match builder_result {
            BuilderResult::Generic => {
                // No additional data to store for generic builds
            }
            BuilderResult::Debian {
                source,
                build_version,
                build_distribution,
                changes_filenames: _,
                lintian_result,
                binary_packages,
            } => {
                // Skip the insert when no .changes was produced. The
                // schema marks version/source/distribution NOT NULL,
                // so a partial result (e.g. codemod-only run with just
                // a lintian blob) would otherwise trip the constraint
                // and roll the entire /finish transaction back.
                let (Some(source), Some(build_version), Some(build_distribution)) =
                    (source, build_version, build_distribution)
                else {
                    return Ok(());
                };
                // No ON CONFLICT: schema/debian/debian.sql has only a
                // (non-unique) index on run_id, so ON CONFLICT (run_id)
                // raises "no unique or exclusion constraint matching".
                // The /finish handler runs this in the same transaction
                // as the run insert, so a failed retry rolls everything
                // back and a fresh attempt does a clean insert.
                sqlx::query(
                    r#"
                    INSERT INTO debian_build (
                        run_id, source, version, distribution, lintian_result, binary_packages
                    ) VALUES ($1, $2, $3, $4, $5, $6)
                    "#,
                )
                .bind(run_id)
                .bind(source)
                .bind(build_version)
                .bind(build_distribution)
                .bind(lintian_result)
                .bind(binary_packages)
                .execute(&mut **tx)
                .await?;
            }
        }
        Ok(())
    }

    /// Get queue position for a specific codebase and campaign.
    pub async fn get_queue_position(
        &self,
        codebase: &CodebaseName,
        campaign: &Campaign,
    ) -> Result<Option<(i32, Option<std::time::Duration>)>, sqlx::Error> {
        // `queue_positions.wait_time` is a Postgres INTERVAL (not
        // INT8) and `position` is BIGINT from `row_number()`. Decode
        // both via a typed row.
        #[derive(sqlx::FromRow)]
        struct PositionRow {
            position: i64,
            wait_time: Option<PgInterval>,
        }
        let row: Option<PositionRow> = sqlx::query_as(
            "SELECT position, wait_time FROM queue_positions WHERE codebase = $1 AND campaign = $2",
        )
        .bind(codebase)
        .bind(campaign)
        .fetch_optional(self.pool())
        .await?;

        Ok(row.map(|r| {
            (
                r.position as i32,
                r.wait_time.as_ref().map(interval_to_duration),
            )
        }))
    }

    /// Update run publish status.
    pub async fn update_run_publish_status(
        &self,
        run_id: &RunId,
        publish_status: &str,
    ) -> Result<Option<(RunId, CodebaseName, Campaign)>, sqlx::Error> {
        // `publish_status` is a Postgres ENUM and `campaign` is a custom
        // domain -- cast both explicitly so sqlx's text-based encode
        // and decode paths succeed.
        #[derive(sqlx::FromRow)]
        struct UpdatedRow {
            id: RunId,
            codebase: CodebaseName,
            campaign: Campaign,
        }
        let row: Option<UpdatedRow> = sqlx::query_as(
            "UPDATE run SET publish_status = $2::publish_status \
             WHERE id = $1 \
             RETURNING id, codebase, campaign::text AS campaign",
        )
        .bind(run_id)
        .bind(publish_status)
        .fetch_optional(self.pool())
        .await?;

        Ok(row.map(|r| (r.id, r.codebase, r.campaign)))
    }

    /// Add a host to the rate limit list.
    pub async fn rate_limit_host(
        &self,
        host: &str,
        retry_after: DateTime<Utc>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;
            let _: () = conn
                .hset("rate-limit-hosts", host, retry_after.to_rfc3339())
                .await?;
        }
        Ok(())
    }

    /// Get all rate limited hosts that are still active.
    pub async fn get_rate_limited_hosts(
        &self,
    ) -> Result<HashMap<String, DateTime<Utc>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut result = HashMap::new();

        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;
            let hosts: HashMap<String, String> = conn.hgetall("rate-limit-hosts").await?;

            let now = Utc::now();
            for (host, time_str) in hosts {
                if let Ok(retry_time) = DateTime::parse_from_rfc3339(&time_str) {
                    let retry_time = retry_time.with_timezone(&Utc);
                    if retry_time > now {
                        result.insert(host, retry_time);
                    }
                }
            }
        }

        Ok(result)
    }

    /// Get assigned queue items from Redis.
    pub async fn get_assigned_queue_items(
        &self,
    ) -> Result<Vec<i64>, Box<dyn std::error::Error + Send + Sync>> {
        let mut result = Vec::new();

        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;
            let items: Vec<String> = conn.hkeys("assigned-queue-items").await?;

            for item in items {
                if let Ok(id) = item.parse::<i64>() {
                    result.push(id);
                }
            }
        }

        Ok(result)
    }

    /// Assign a queue item to a worker in Redis.
    pub async fn assign_queue_item(
        &self,
        queue_id: i64,
        worker_name: &str,
        log_id: &RunId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;

            // Store assignment with worker info and timestamp
            let assignment_info = AssignmentInfo {
                worker_name: worker_name.to_string(),
                log_id: log_id.clone(),
                assigned_at: Utc::now().to_rfc3339(),
            };

            // Atomically claim the queue item. HSETNX only writes the field
            // when it does not already exist, so two concurrent assigns for
            // the same queue_id can never both win. The previous
            // hget-then-hset check was racy: both callers could observe the
            // slot unclaimed and both proceed to hset.
            let claimed: bool = conn
                .hset_nx(
                    "assigned-queue-items",
                    queue_id.to_string(),
                    serde_json::to_string(&assignment_info)?,
                )
                .await?;
            if !claimed {
                return Err(format!("Queue item {} already assigned", queue_id).into());
            }
            let _: () = conn
                .sadd(format!("worker-queue-items:{}", worker_name), queue_id)
                .await?;

            // Do not EXPIRE the `assigned-queue-items` hash. The
            // previous 3600s TTL nuked the whole hash every hour --
            // which silently freed long-running runs' claims and
            // undermined the double-assignment guard around them.
            // Python never sets a TTL; stale entries are removed
            // explicitly via `finish_run` / `unassign_queue_item`.
        }

        Ok(())
    }

    /// Publish a JSON payload to a Redis pub/sub channel. A runner
    /// without Redis configured is a no-op rather than an error,
    /// matching the existing pattern in [`Self::unassign_queue_item`].
    pub async fn publish(
        &self,
        channel: &str,
        payload: &serde_json::Value,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;
            let body = serde_json::to_string(payload)?;
            let _: () = conn.publish(channel, body).await?;
        }
        Ok(())
    }

    /// Remove queue item assignment from Redis.
    pub async fn unassign_queue_item(
        &self,
        queue_id: i64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(redis_client) = self.redis() {
            let mut conn = redis_client.get_multiplexed_async_connection().await?;

            if let Ok(assignment_info_str) = conn
                .hget::<&str, String, String>("assigned-queue-items", queue_id.to_string())
                .await
            {
                if let Ok(info) = serde_json::from_str::<AssignmentInfo>(&assignment_info_str) {
                    // Remove from worker's set
                    let _: () = conn
                        .srem(format!("worker-queue-items:{}", info.worker_name), queue_id)
                        .await?;
                }
            }

            // Remove from assignments hash
            let _: () = conn
                .hdel("assigned-queue-items", queue_id.to_string())
                .await?;
        }

        Ok(())
    }

    /// Assign the next queue item, filtering out rate-limited hosts
    /// and queue items already claimed by another worker.
    pub async fn next_queue_item_with_rate_limiting(
        &self,
        codebase: Option<&CodebaseName>,
        campaign: Option<&Campaign>,
        avoid_hosts: &[String],
    ) -> Result<Option<QueueAssignment>, sqlx::Error> {
        let rate_limited_hosts = self.get_rate_limited_hosts().await.unwrap_or_default();
        let mut exclude_hosts = avoid_hosts.to_vec();
        exclude_hosts.extend(rate_limited_hosts.keys().cloned());

        let assigned_items = self.get_assigned_queue_items().await.unwrap_or_default();

        self.next_queue_item_with_scoring(codebase, campaign, &exclude_hosts, &assigned_items)
            .await
    }

    /// Assign the next queue item using a computed score (candidate
    /// value + historical success rate) as the primary sort key.
    pub async fn next_queue_item_with_scoring(
        &self,
        codebase: Option<&CodebaseName>,
        campaign: Option<&Campaign>,
        exclude_hosts: &[String],
        assigned_queue_items: &[i64],
    ) -> Result<Option<QueueAssignment>, sqlx::Error> {
        // The `queue` table has no `schedule_time` or `success_chance`
        // columns (see schema/state.sql). The score is derived from
        // the candidate's `success_chance` via a join.
        let mut query = r#"
            SELECT
                queue.command,
                queue.context,
                queue.id::bigint AS id,
                queue.estimated_duration,
                queue.campaign::text AS campaign,
                queue.refresh,
                queue.requester,
                queue.change_set,
                codebase.vcs_type::text AS vcs_type,
                codebase.branch_url,
                codebase.subpath,
                queue.codebase,
                candidate.success_chance,
                queue.priority,
                queue.bucket::text AS bucket,
                CASE
                    WHEN candidate.success_chance IS NOT NULL THEN
                        (candidate.success_chance * 100) + (100 - queue.priority)
                    ELSE
                        (100 - queue.priority)
                END as computed_score
            FROM
                queue
            LEFT JOIN codebase ON codebase.name = queue.codebase
            LEFT JOIN candidate
                   ON candidate.codebase = queue.codebase
                  AND candidate.campaign = queue.campaign
                  AND coalesce(candidate.change_set, '') = coalesce(queue.change_set, '')
        "#
        .to_string();

        let mut conditions = Vec::new();
        let mut bind_count = 0;

        // Exclude already assigned queue items
        if !assigned_queue_items.is_empty() {
            bind_count += 1;
            conditions.push(format!("NOT (queue.id = ANY(${}::int[]))", bind_count));
        }

        // Filter by codebase if specified
        if codebase.is_some() {
            bind_count += 1;
            conditions.push(format!("queue.codebase = ${}", bind_count));
        }

        // Filter by campaign if specified
        if campaign.is_some() {
            bind_count += 1;
            conditions.push(format!("queue.campaign = ${}", bind_count));
        }

        // Exclude hosts
        if !exclude_hosts.is_empty() {
            bind_count += 1;
            conditions.push(format!(
                "NOT (codebase.branch_url IS NOT NULL AND codebase.hostname = ANY(${}::text[]))",
                bind_count
            ));
        }

        if !conditions.is_empty() {
            query.push_str(" WHERE ");
            query.push_str(&conditions.join(" AND "));
        }

        // Order by computed score (higher is better), then bucket, then priority.
        query.push_str(
            r#"
            ORDER BY
                queue.bucket ASC,
                computed_score DESC,
                queue.priority ASC,
                queue.id ASC
            LIMIT 1
        "#,
        );

        let mut sqlx_query = sqlx::query_as::<_, QueueRowJoined>(sqlx::AssertSqlSafe(&*query));

        if !assigned_queue_items.is_empty() {
            sqlx_query = sqlx_query.bind(assigned_queue_items);
        }
        if let Some(cb) = codebase {
            sqlx_query = sqlx_query.bind(cb);
        }
        if let Some(camp) = campaign {
            sqlx_query = sqlx_query.bind(camp);
        }
        if !exclude_hosts.is_empty() {
            sqlx_query = sqlx_query.bind(exclude_hosts);
        }

        Ok(sqlx_query
            .fetch_optional(self.pool())
            .await?
            .map(QueueRowJoined::into_assignment))
    }

    /// Clean up orphaned data and maintain database consistency.
    pub async fn maintenance_cleanup(&self) -> Result<(), sqlx::Error> {
        // The old "DELETE FROM active_run" query lived here but that
        // table never existed in the real schema -- active-run state is
        // in-process in `crate::active_runs::ActiveRunStore` and the
        // watchdog drives eviction via `drain_older_than`. The DELETE
        // made this function fail every maintenance tick with
        // "relation 'active_run' does not exist"; removed.

        // Clean up old rate limit entries from Redis
        if let Some(redis_client) = self.redis() {
            if let Ok(mut conn) = redis_client.get_multiplexed_async_connection().await {
                let hosts: HashMap<String, String> =
                    conn.hgetall("rate-limit-hosts").await.unwrap_or_default();
                let now = Utc::now();

                for (host, time_str) in hosts.into_iter() {
                    if let Ok(retry_time) = DateTime::parse_from_rfc3339(&time_str) {
                        let retry_time = retry_time.with_timezone(&Utc);
                        if retry_time <= now {
                            let _: () = conn.hdel("rate-limit-hosts", &host).await.unwrap_or(());
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Get all codebases from the database.
    pub async fn get_codebases(&self) -> Result<Vec<CodebaseRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT name, branch_url, url, branch, subpath, vcs_type::text AS vcs_type, web_url, vcs_last_revision, value FROM codebase"
        )
        .fetch_all(self.pool())
        .await
    }

    /// Get a single codebase row, optionally joined with the
    /// per-branch publish policy for a specific campaign. When
    /// `campaign` is supplied, the policy is read via the codebase's
    /// candidate on that campaign; a missing candidate or missing
    /// named policy both yield `publish_policy = None`.
    pub async fn get_codebase_detail(
        &self,
        name: &CodebaseName,
        campaign: Option<&Campaign>,
    ) -> Result<Option<CodebaseDetail>, sqlx::Error> {
        let row: Option<CodebaseRow> = sqlx::query_as(
            "SELECT name, branch_url, url, branch, subpath, vcs_type::text AS vcs_type, \
                    web_url, vcs_last_revision, value \
             FROM codebase WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(self.pool())
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let publish_policy = if let Some(campaign) = campaign {
            // The composite-array column is not directly decodable
            // from sqlx, so we explode it into (role, mode,
            // frequency_days) rows at the SQL level and collect into
            // a Vec in the order the DB gives us. Same trick the
            // publisher uses for `named_publish_policy`.
            let rows: Vec<(String, String, Option<i32>)> = sqlx::query_as(
                r#"
                SELECT pp.role, pp.mode::text, pp.frequency_days
                FROM candidate
                JOIN named_publish_policy
                  ON named_publish_policy.name = candidate.publish_policy
                CROSS JOIN UNNEST(named_publish_policy.per_branch_policy) AS pp
                WHERE candidate.codebase = $1 AND candidate.campaign = $2
                ORDER BY pp.role
                "#,
            )
            .bind(name)
            .bind(campaign)
            .fetch_all(self.pool())
            .await?;
            if rows.is_empty() {
                None
            } else {
                Some(
                    rows.into_iter()
                        .map(|(role, mode, frequency_days)| BranchPublishPolicyEntry {
                            role,
                            mode,
                            frequency_days,
                        })
                        .collect(),
                )
            }
        } else {
            None
        };

        Ok(Some(CodebaseDetail {
            row,
            publish_policy,
        }))
    }

    /// Get codebases whose `branch_url` matches any of the given URLs.
    pub async fn get_codebases_by_branch_urls(
        &self,
        branch_urls: &[String],
    ) -> Result<Vec<CodebaseRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT name, branch_url, url, branch, subpath, vcs_type::text AS vcs_type, \
                    web_url, vcs_last_revision, value \
             FROM codebase WHERE branch_url = ANY($1::text[])",
        )
        .bind(branch_urls)
        .fetch_all(self.pool())
        .await
    }

    /// Get the names of all active codebases, sorted.
    pub async fn get_active_codebase_names(&self) -> Result<Vec<CodebaseName>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT name FROM codebase WHERE name IS NOT NULL AND NOT inactive ORDER BY name",
        )
        .fetch_all(self.pool())
        .await
    }

    /// Upload/update codebases, then queue the candidates of existing ones whose
    /// branch URL or subpath changed.
    pub async fn upload_codebases(&self, codebases: &[CodebaseUpload]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool().begin().await?;
        let mut changed = Vec::new();

        for codebase in codebases {
            // TODO: split segment parameters out of branch_url (and join
            // them into it when only url and branch are given).
            let url = codebase.branch_url.as_ref().or(codebase.url.as_ref());
            // A branch without a URL is meaningless; drop it.
            let branch = url.and(codebase.branch.as_ref());

            let row: (Option<CodebaseName>, Option<bool>) = sqlx::query_as(
                r#"
                WITH old AS (SELECT branch_url, subpath FROM codebase WHERE name = $1)
                INSERT INTO codebase
                (name, branch_url, url, branch, subpath, vcs_type, vcs_last_revision, value, web_url)
                VALUES ($1, $2, $3, $4, $5, $6::text::vcs_type, $7, $8, $9)
                ON CONFLICT (name) DO UPDATE SET
                    branch_url = EXCLUDED.branch_url,
                    subpath = EXCLUDED.subpath,
                    vcs_type = EXCLUDED.vcs_type,
                    vcs_last_revision = COALESCE(EXCLUDED.vcs_last_revision, codebase.vcs_last_revision),
                    value = EXCLUDED.value,
                    url = EXCLUDED.url,
                    branch = EXCLUDED.branch,
                    web_url = EXCLUDED.web_url
                RETURNING name, (SELECT old.branch_url IS DISTINCT FROM codebase.branch_url
                    OR old.subpath IS DISTINCT FROM codebase.subpath FROM old)
                "#
            )
            .bind(&codebase.name)
            .bind(url)
            .bind(url)
            .bind(branch)
            // Store an empty subpath as "" rather than NULL when unset, so
            // downstream consumers get a string.
            .bind(codebase.subpath.as_deref().unwrap_or(""))
            .bind(&codebase.vcs_type)
            .bind(&codebase.vcs_last_revision)
            .bind(codebase.value)
            .bind(&codebase.web_url)
            .fetch_one(&mut *tx)
            .await?;
            if let (Some(name), Some(true)) = row {
                if !changed.contains(&name) {
                    changed.push(name);
                }
            }
        }

        tx.commit().await?;
        for codebase in &changed {
            if let Err(e) = schedule_codebase_candidates(self.pool(), codebase).await {
                log::warn!("Failed to schedule candidates of {}: {}", codebase, e);
            }
        }
        Ok(())
    }

    /// Get candidates from the database, optionally filtered by
    /// codebases and/or campaigns. Empty filter slices match all.
    pub async fn get_candidates(
        &self,
        codebases: &[CodebaseName],
        campaigns: &[Campaign],
    ) -> Result<Vec<CandidateRow>, sqlx::Error> {
        // Number the queue from its (bucket, priority, id) index alone, without reading its rows.
        let mut query = String::from(
            "SELECT c.id, c.codebase, c.campaign, c.command, c.publish_policy, c.change_set, \
                    c.context, c.value, c.success_chance, min(n.position) AS queue_position \
             FROM candidate c \
             LEFT JOIN queue q ON q.codebase = c.codebase AND q.campaign = c.campaign \
             LEFT JOIN (SELECT id, row_number() OVER (ORDER BY bucket, priority, id) AS position \
                        FROM queue) n ON n.id = q.id",
        );
        let mut conditions = Vec::new();
        let mut idx = 0;
        if !codebases.is_empty() {
            idx += 1;
            conditions.push(format!("c.codebase = ANY(${}::text[])", idx));
        }
        if !campaigns.is_empty() {
            idx += 1;
            conditions.push(format!("c.campaign = ANY(${}::text[])", idx));
        }
        if !conditions.is_empty() {
            query.push_str(" WHERE ");
            query.push_str(&conditions.join(" AND "));
        }
        query.push_str(" GROUP BY c.id");
        let mut q = sqlx::query_as::<_, CandidateRow>(sqlx::AssertSqlSafe(&*query));
        if !codebases.is_empty() {
            q = q.bind(codebases);
        }
        if !campaigns.is_empty() {
            q = q.bind(campaigns);
        }
        q.fetch_all(self.pool()).await
    }

    /// Get the candidate for a specific (codebase, campaign), if any.
    pub async fn get_candidate(
        &self,
        codebase: &CodebaseName,
        campaign: &Campaign,
    ) -> Result<Option<CandidateRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT c.id, c.codebase, c.campaign, c.command, c.publish_policy, c.change_set, \
                    c.context, c.value, c.success_chance, min(n.position) AS queue_position \
             FROM candidate c \
             LEFT JOIN queue q ON q.codebase = c.codebase AND q.campaign = c.campaign \
             LEFT JOIN (SELECT id, row_number() OVER (ORDER BY bucket, priority, id) AS position \
                        FROM queue) n ON n.id = q.id \
             WHERE c.codebase = $1 AND c.campaign = $2 GROUP BY c.id",
        )
        .bind(codebase)
        .bind(campaign)
        .fetch_optional(self.pool())
        .await
    }

    /// Delete a candidate by ID.
    pub async fn delete_candidate(&self, candidate_id: i64) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool().begin().await?;

        sqlx::query("DELETE FROM followup WHERE candidate = $1")
            .bind(candidate_id)
            .execute(&mut *tx)
            .await?;

        let candidate_info: Option<(Campaign, CodebaseName)> =
            sqlx::query_as("DELETE FROM candidate WHERE id = $1 RETURNING campaign, codebase")
                .bind(candidate_id)
                .fetch_optional(&mut *tx)
                .await?;

        if let Some((campaign, codebase)) = candidate_info {
            sqlx::query("DELETE FROM queue WHERE campaign = $1 AND codebase = $2")
                .bind(&campaign)
                .bind(&codebase)
                .execute(&mut *tx)
                .await?;

            tx.commit().await?;
            Ok(true)
        } else {
            tx.rollback().await?;
            Ok(false)
        }
    }

    /// Get resume information for a run, looking for related runs that can be resumed.
    pub async fn get_resume_info(
        &self,
        run_id: &RunId,
        codebase: &CodebaseName,
        campaign: &Campaign,
    ) -> Result<Option<crate::ResultResume>, sqlx::Error> {
        // Look for a previous run on the same codebase and campaign that might be resumable
        let resume_run_id: Option<RunId> = sqlx::query_scalar(
            r#"
            SELECT id FROM run 
            WHERE codebase = $1 AND campaign = $2 AND id != $3
            AND result_code IN ('interrupted', 'worker-failure', 'timeout')
            AND finish_time > NOW() - INTERVAL '7 days'
            ORDER BY finish_time DESC 
            LIMIT 1
            "#,
        )
        .bind(codebase)
        .bind(campaign)
        .bind(run_id)
        .fetch_optional(self.pool())
        .await?;

        Ok(resume_run_id.map(|run_id| crate::ResultResume { run_id }))
    }

    /// Find the runs matching `filter`, oldest first.
    pub async fn find_runs_for_cleanup(
        &self,
        filter: &CleanupRunsFilter<'_>,
    ) -> Result<Vec<CleanupCandidate>, sqlx::Error> {
        // `run.finish_time` is TIMESTAMP (no TZ); compare it as UTC so
        // the bounds we received in UTC match the stored value's intent.
        sqlx::query_as(
            "SELECT id, codebase, campaign::text AS campaign, command \
             FROM run \
             WHERE result_code = $1 \
               AND ($2::text IS NULL OR campaign::text = $2) \
               AND ($3::text IS NULL OR description ILIKE $3) \
               AND ($4::timestamptz IS NULL OR (finish_time AT TIME ZONE 'UTC') >= $4) \
               AND ($5::timestamptz IS NULL OR (finish_time AT TIME ZONE 'UTC') < $5) \
             ORDER BY finish_time ASC LIMIT $6",
        )
        .bind(filter.result_code)
        .bind(filter.campaign)
        .bind(filter.description_like)
        .bind(filter.min_finish_time)
        .bind(filter.max_finish_time)
        .bind(filter.limit)
        .fetch_all(self.pool())
        .await
    }

    /// Reschedule `runs` and, when `delete` is set, delete them along
    /// with the rows that reference them, in a single transaction.
    ///
    /// Returns the number of queue rows written and of runs deleted.
    pub async fn cleanup_runs(
        &self,
        runs: &[CleanupCandidate],
        requester: &str,
        delete: bool,
    ) -> Result<(i64, i64), CleanupError> {
        let fail = |what: String| move |source| CleanupError { what, source };
        let mut tx = self
            .pool()
            .begin()
            .await
            .inspect_err(|e| log::error!("cleanup-runs begin tx failed: {}", e))
            .map_err(fail("tx begin failed".to_string()))?;

        // The queue table has a unique index on `(codebase, campaign,
        // coalesce(change_set, ''))`. Use ON CONFLICT so a re-run is
        // idempotent: bump priority on an existing queue row instead
        // of failing.
        let mut rescheduled = 0i64;
        for run in runs {
            let res = sqlx::query(
                "INSERT INTO queue (codebase, campaign, command, priority, bucket, requester) \
                 VALUES ($1, $2::campaign_name, $3, 0, 'reschedule', $4) \
                 ON CONFLICT (codebase, campaign, coalesce(change_set, '')) DO UPDATE \
                 SET priority = LEAST(queue.priority, 0), \
                     bucket = 'reschedule', \
                     requester = EXCLUDED.requester",
            )
            .bind(&run.codebase)
            .bind(&run.campaign)
            .bind(&run.command)
            .bind(requester)
            .execute(&mut *tx)
            .await
            .inspect_err(|e| {
                log::warn!(
                    "cleanup-runs: failed to reschedule {} ({}/{}): {}",
                    run.codebase,
                    run.campaign,
                    run.command,
                    e
                )
            })
            .map_err(fail(format!("reschedule failed for {}", run.codebase)))?;
            rescheduled += res.rows_affected() as i64;
        }

        let mut deleted = 0;
        if delete {
            let run_ids: Vec<RunId> = runs.iter().map(|r| r.id.clone()).collect();
            // None of the FKs on `last_run` declare ON DELETE behaviour.
            // We're re-queuing the codebases anyway, so dropping the
            // last_run pointers is the right semantic -- a fresh run
            // will repopulate them. `debian_build`, `review` and
            // `followup` reference `run.id` without `ON DELETE CASCADE`,
            // so delete their rows by hand.
            let statements = [
                (
                    "clear last_run_id failed",
                    "cleanup-runs: clear last_run.last_run_id failed",
                    "UPDATE last_run SET last_run_id = NULL WHERE last_run_id = ANY($1)",
                ),
                (
                    "clear last_effective_run_id failed",
                    "cleanup-runs: clear last_run.last_effective_run_id failed",
                    "UPDATE last_run SET last_effective_run_id = NULL \
                     WHERE last_effective_run_id = ANY($1)",
                ),
                (
                    "clear last_unabsorbed_run_id failed",
                    "cleanup-runs: clear last_run.last_unabsorbed_run_id failed",
                    "UPDATE last_run SET last_unabsorbed_run_id = NULL \
                     WHERE last_unabsorbed_run_id = ANY($1)",
                ),
                (
                    "clear resume_from failed",
                    "cleanup-runs: clear run.resume_from failed",
                    "UPDATE run SET resume_from = NULL WHERE resume_from = ANY($1)",
                ),
                (
                    "delete debian_build children failed",
                    "cleanup-runs: delete debian_build children failed",
                    "DELETE FROM debian_build WHERE run_id = ANY($1)",
                ),
                (
                    "delete review children failed",
                    "cleanup-runs: delete review children failed",
                    "DELETE FROM review WHERE run_id = ANY($1)",
                ),
                (
                    "delete followup children failed",
                    "cleanup-runs: delete followup children failed",
                    "DELETE FROM followup WHERE origin = ANY($1)",
                ),
            ];
            for (what, log_message, statement) in statements {
                sqlx::query(statement)
                    .bind(&run_ids)
                    .execute(&mut *tx)
                    .await
                    .inspect_err(|e| log::error!("{}: {}", log_message, e))
                    .map_err(fail(what.to_string()))?;
            }
            deleted = sqlx::query("DELETE FROM run WHERE id = ANY($1)")
                .bind(&run_ids)
                .execute(&mut *tx)
                .await
                .inspect_err(|e| log::error!("cleanup-runs DELETE failed: {}", e))
                .map_err(fail("delete failed".to_string()))?
                .rows_affected() as i64;
        }

        tx.commit()
            .await
            .inspect_err(|e| log::error!("cleanup-runs commit failed: {}", e))
            .map_err(fail("commit failed".to_string()))?;
        Ok((rescheduled, deleted))
    }

    /// Get the debian_build row for a run, if any. Returns `Ok(None)`
    /// when the `debian_build` table is absent (i.e. the Debian schema
    /// extension isn't loaded) as well as when it exists but no row
    /// matches, so callers can treat Debian-specific data as always
    /// optional.
    pub async fn get_run_debian_build(
        &self,
        run_id: &RunId,
    ) -> Result<Option<DebianBuildRow>, sqlx::Error> {
        match sqlx::query_as(
            r#"
            SELECT source, version::text AS version, distribution, binary_packages, lintian_result
            FROM debian_build
            WHERE run_id = $1
            "#,
        )
        .bind(run_id)
        .fetch_optional(self.pool())
        .await
        {
            Ok(row) => Ok(row),
            Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("42P01") => {
                // 42P01 = undefined_table; Debian schema isn't loaded.
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

/// Row of the codebase table as served by `GET /codebases`.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct CodebaseRow {
    /// Name of the codebase.
    pub name: Option<CodebaseName>,
    /// URL of the branch, including any branch parameters.
    pub branch_url: Option<String>,
    /// URL of the repository.
    pub url: Option<String>,
    /// Name of the branch.
    pub branch: Option<String>,
    /// Subpath within the repository.
    pub subpath: Option<String>,
    /// Type of version control system.
    pub vcs_type: Option<String>,
    /// URL for browsing the codebase.
    pub web_url: Option<String>,
    /// Last known revision of the branch.
    pub vcs_last_revision: Option<String>,
    /// Value of the codebase.
    pub value: Option<i32>,
}

/// Queue all candidates of a codebase, with a warning for any that cannot be queued.
async fn schedule_codebase_candidates(
    pool: &PgPool,
    codebase: &CodebaseName,
) -> Result<(), sqlx::Error> {
    let candidates = sqlx::query_as::<_, (Campaign, Option<ChangeSetId>)>(
        "SELECT campaign::text, change_set FROM candidate WHERE codebase = $1",
    )
    .bind(codebase)
    .fetch_all(pool)
    .await?;
    for (campaign, change_set) in candidates {
        if let Err(e) = janitor::schedule::do_schedule_regular(
            pool,
            codebase,
            &campaign,
            None,
            None,
            None,
            None,
            Some("codebase update"),
            0.0,
            None,
            change_set.as_ref(),
            false,
            false,
            None,
        )
        .await
        {
            log::warn!("Failed to schedule {} for {}: {}", campaign, codebase, e);
        }
    }
    Ok(())
}

/// Per-branch publish policy entry, mirroring the
/// `branch_publish_policy` composite type rows in the
/// `named_publish_policy.per_branch_policy` array.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BranchPublishPolicyEntry {
    /// Role of the branch (e.g. `main`, `pristine-tar`).
    pub role: String,
    /// Publish mode for this branch role.
    pub mode: String,
    /// Optional max frequency between publish attempts, in days.
    pub frequency_days: Option<i32>,
}

/// Response for `GET /codebases/{name}`.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct CodebaseDetail {
    /// Fields from the `codebase` table.
    #[serde(flatten)]
    pub row: CodebaseRow,
    /// Per-branch publish policy, resolved through the candidate for
    /// the supplied campaign. `None` when no `campaign` was supplied
    /// or when there is no candidate for this codebase on that
    /// campaign, or when the candidate has no named publish policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_policy: Option<Vec<BranchPublishPolicyEntry>>,
}

/// Entry in a `POST /codebases` request body.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CodebaseUpload {
    /// Name of the codebase.
    pub name: Option<CodebaseName>,
    /// URL of the branch, including any branch parameters.
    pub branch_url: Option<String>,
    /// URL of the repository; used when `branch_url` is absent.
    pub url: Option<String>,
    /// Name of the branch.
    pub branch: Option<String>,
    /// Subpath within the repository.
    pub subpath: Option<String>,
    /// Type of version control system.
    pub vcs_type: Option<String>,
    /// URL for browsing the codebase.
    pub web_url: Option<String>,
    /// Last known revision of the branch.
    pub vcs_last_revision: Option<String>,
    /// Value of the codebase.
    pub value: Option<i64>,
}

/// Row of the candidate table as served by `GET /candidates`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, utoipa::ToSchema)]
pub struct CandidateRow {
    /// Candidate id.
    pub id: i32,
    /// Name of the codebase.
    pub codebase: CodebaseName,
    /// Campaign.
    pub campaign: Campaign,
    /// Command to run.
    pub command: String,
    /// Name of the publish policy.
    #[serde(rename = "publish-policy")]
    pub publish_policy: Option<String>,
    /// Change set the candidate belongs to.
    pub change_set: Option<ChangeSetId>,
    /// Free-form context.
    pub context: Option<String>,
    /// Value of the candidate.
    pub value: Option<i32>,
    /// Estimated chance of success.
    pub success_chance: Option<f64>,
    /// Position in the queue, if the candidate is queued.
    pub queue_position: Option<i64>,
}

/// Row of the debian_build table.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct DebianBuildRow {
    /// Source package name.
    pub source: String,
    /// Built version.
    pub version: String,
    /// Distribution built for.
    pub distribution: String,
    /// Binary packages produced.
    pub binary_packages: Option<Vec<String>>,
    /// Lintian result.
    pub lintian_result: Option<serde_json::Value>,
}

impl From<DebianBuildRow> for BuilderResult {
    fn from(row: DebianBuildRow) -> Self {
        BuilderResult::Debian {
            source: Some(row.source),
            build_version: Some(row.version),
            build_distribution: Some(row.distribution),
            // TODO: changes_filenames are not stored in debian_build.
            changes_filenames: None,
            lintian_result: row.lintian_result,
            binary_packages: row.binary_packages,
        }
    }
}

impl RunnerDatabase {
    /// Track worker activity by updating last seen time in Redis
    pub async fn track_worker_activity(
        &self,
        worker_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(redis) = self.redis() {
            let mut conn = redis.get_multiplexed_async_connection().await?;
            let key = format!("worker:last_seen:{}", worker_name);
            let timestamp = chrono::Utc::now().timestamp();
            let _: () = redis::cmd("SET")
                .arg(&key)
                .arg(timestamp)
                .arg("EX")
                .arg(86400) // Expire after 24 hours
                .query_async(&mut conn)
                .await?;
        }
        Ok(())
    }

    /// Count completed runs per worker, grouped by `run.worker`.
    /// Workers with no runs are not in the result; callers should
    /// default those to zero.
    pub async fn get_worker_run_counts(&self) -> Result<HashMap<String, i64>, sqlx::Error> {
        #[derive(sqlx::FromRow)]
        struct Row {
            worker: String,
            run_count: i64,
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT worker, COUNT(id) AS run_count FROM run \
             WHERE worker IS NOT NULL GROUP BY worker",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows.into_iter().map(|r| (r.worker, r.run_count)).collect())
    }

    /// Get last seen times for all workers
    pub async fn get_workers_last_seen(
        &self,
    ) -> Result<HashMap<String, DateTime<Utc>>, Box<dyn std::error::Error + Send + Sync>> {
        let mut last_seen_map = HashMap::new();

        if let Some(redis) = self.redis() {
            let mut conn = redis.get_multiplexed_async_connection().await?;

            let keys: Vec<String> = redis::cmd("KEYS")
                .arg("worker:last_seen:*")
                .query_async(&mut conn)
                .await?;

            for key in keys {
                if let Some(worker_name) = key.strip_prefix("worker:last_seen:") {
                    let timestamp: Option<i64> =
                        redis::cmd("GET").arg(&key).query_async(&mut conn).await?;

                    if let Some(ts) = timestamp {
                        if let Some(datetime) = DateTime::from_timestamp(ts, 0) {
                            last_seen_map.insert(worker_name.to_string(), datetime);
                        }
                    }
                }
            }
        }

        Ok(last_seen_map)
    }

    /// Check if a worker is considered failed (not seen for too long)
    pub async fn get_failed_workers(
        &self,
        timeout_minutes: i64,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        let mut failed_workers = Vec::new();
        let last_seen = self.get_workers_last_seen().await?;
        let timeout = Duration::minutes(timeout_minutes);
        let now = Utc::now();

        let all_workers: Vec<String> = sqlx::query_scalar("SELECT name FROM worker")
            .fetch_all(self.pool())
            .await?;

        for worker_name in all_workers {
            match last_seen.get(&worker_name) {
                Some(last_seen_time) => {
                    if now.signed_duration_since(*last_seen_time) > timeout {
                        failed_workers.push(worker_name);
                    }
                }
                None => {
                    // Worker has never been seen - consider it failed
                    failed_workers.push(worker_name);
                }
            }
        }

        Ok(failed_workers)
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `RunnerDatabase` queries against a real Postgres schema.

    use crate::database::{DebianBuildRow, FinishOutcome, RunnerDatabase};
    use crate::{ActiveRun, Backchannel, VcsInfo};
    use janitor::test_utils::{TestDatabase, TestSchema};
    use serde_json::json;

    async fn setup() -> Option<TestDatabase> {
        let Ok(Some(db)) = TestDatabase::new_optional_with_schema(TestSchema::Debian).await else {
            eprintln!("Skipping: no Postgres available");
            return None;
        };
        sqlx::query(
            "INSERT INTO codebase (name, branch_url, url, subpath, vcs_type, value) \
         VALUES ('foo', 'https://example.com/foo', 'https://example.com/foo', '', 'git', 10)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        Some(db)
    }

    #[tokio::test]
    async fn test_get_codebases() {
        let Some(db) = setup().await else { return };
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let codebases = serde_json::to_value(runner_db.get_codebases().await.unwrap()).unwrap();
        assert_eq!(
            codebases,
            json!([{
                "name": "foo",
                "branch_url": "https://example.com/foo",
                "url": "https://example.com/foo",
                "branch": null,
                "subpath": "",
                "vcs_type": "git",
                "web_url": null,
                "vcs_last_revision": null,
                "value": 10,
            }])
        );
    }

    #[tokio::test]
    async fn test_get_codebases_by_branch_urls() {
        let Some(db) = setup().await else { return };
        sqlx::query(
            "INSERT INTO codebase (name, branch_url, url, subpath, vcs_type, value) \
         VALUES ('bar', 'https://example.com/bar', 'https://example.com/bar', '', 'git', 20)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let empty = runner_db.get_codebases_by_branch_urls(&[]).await.unwrap();
        assert_eq!(empty, vec![]);

        let hits = runner_db
            .get_codebases_by_branch_urls(&[
                "https://example.com/foo".to_string(),
                "https://example.com/missing".to_string(),
            ])
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name.as_ref().map(|n| n.as_str()), Some("foo"));
    }

    #[tokio::test]
    async fn test_get_candidates() {
        let Some(db) = setup().await else { return };
        sqlx::query(
            "INSERT INTO candidate (id, campaign, command, codebase, value, context, success_chance) \
         VALUES (1, 'lintian-fixes', 'lintian-brush', 'foo', 5, 'some context', 0.5)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let candidates =
            serde_json::to_value(runner_db.get_candidates(&[], &[]).await.unwrap()).unwrap();
        assert_eq!(
            candidates,
            json!([{
                "id": 1,
                "codebase": "foo",
                "campaign": "lintian-fixes",
                "command": "lintian-brush",
                "publish-policy": null,
                "change_set": null,
                "context": "some context",
                "value": 5,
                "success_chance": 0.5,
                "queue_position": null,
            }])
        );

        sqlx::query(
            "INSERT INTO queue (codebase, campaign, command) \
         VALUES ('foo', 'fresh-releases', 'deb-new-upstream'), \
                ('foo', 'lintian-fixes', 'lintian-brush')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let positions: Vec<Option<i64>> = runner_db
            .get_candidates(&[], &[])
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.queue_position)
            .collect();
        assert_eq!(positions, vec![Some(2)]);
    }

    #[tokio::test]
    async fn test_get_run_debian_build() {
        let Some(db) = setup().await else { return };
        sqlx::raw_sql(
            "INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes');
         INSERT INTO run (id, command, result_code, campaign, logfilenames, change_set, codebase, \
                          vcs_type, branch_url, start_time, finish_time) \
         VALUES ('run-1', 'lintian-brush', 'success', 'lintian-fixes', '{}', 'cs', 'foo', \
                 'git', 'https://example.com/foo', '2024-01-01 00:00:00', '2024-01-01 00:10:00');
         INSERT INTO debian_build (run_id, version, distribution, source, binary_packages) \
         VALUES ('run-1', '1.0-1', 'unstable', 'foo', '{foo}')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        assert_eq!(
            runner_db
                .get_run_debian_build(&janitor_types::RunId::new("run-1").unwrap())
                .await
                .unwrap(),
            Some(DebianBuildRow {
                source: "foo".to_string(),
                version: "1.0-1".to_string(),
                distribution: "unstable".to_string(),
                binary_packages: Some(vec!["foo".to_string()]),
                lintian_result: None,
            })
        );
        assert_eq!(
            runner_db
                .get_run_debian_build(&janitor_types::RunId::new("run-2").unwrap())
                .await
                .unwrap(),
            None
        );

        let run = runner_db
            .get_run(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap()
            .expect("run was just inserted");
        assert!(run.remotes.is_none());
        let builder_result = run.builder_result.expect("debian_build row exists");
        assert_eq!(
            serde_json::to_value(&builder_result).unwrap(),
            json!({
                "kind": "debian",
                "source": "foo",
                "build_version": "1.0-1",
                "build_distribution": "unstable",
                "changes_filenames": null,
                "lintian_result": null,
                "binary_packages": ["foo"],
            })
        );
        let target = run.target.expect("debian_build row exists");
        assert_eq!(target.name, "debian");
        assert_eq!(
            target.details,
            json!({
                "source": "foo",
                "build_version": "1.0-1",
                "build_distribution": "unstable",
                "changes_filenames": null,
                "lintian": null,
                "binary_packages": ["foo"],
            })
        );
    }

    /// `get_run_detail` surfaces the run's codebase/campaign metadata,
    /// its `new_result_branch` entries, and the `debian_build` row.
    #[tokio::test]
    async fn test_get_run_detail_combines_run_branches_and_debian_build() {
        let Some(db) = setup().await else { return };
        sqlx::raw_sql(
            "INSERT INTO worker (name, password) VALUES ('worker-a', 'x');
         INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes');
         INSERT INTO run (id, command, result_code, campaign, logfilenames, change_set, codebase, \
                          vcs_type, branch_url, main_branch_revision, revision, \
                          worker, worker_link, description, \
                          start_time, finish_time) \
         VALUES ('run-1', 'lintian-brush', 'success', 'lintian-fixes', '{}', 'cs', 'foo', \
                 'git', 'https://example.com/foo', 'base-rev', 'tip-rev', \
                 'worker-a', 'https://worker.invalid/a', 'ok', \
                 '2024-01-01 00:00:00', '2024-01-01 00:10:00');
         INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision) \
         VALUES ('run-1', 'main', 'origin/main', 'base-rev', 'tip-rev');
         INSERT INTO debian_build (run_id, version, distribution, source, binary_packages) \
         VALUES ('run-1', '1.0-1', 'unstable', 'foo', '{foo}')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let detail = runner_db
            .get_run_detail(&janitor_types::RunId::new("run-1").unwrap())
            .await
            .unwrap()
            .expect("run was just inserted");
        let base_rev = breezyshim::RevisionId::from(b"base-rev".to_vec());
        let tip_rev = breezyshim::RevisionId::from(b"tip-rev".to_vec());

        assert_eq!(detail.row.codebase.as_str(), "foo");
        assert_eq!(detail.row.campaign.as_str(), "lintian-fixes");
        assert_eq!(detail.row.result_code, "success");
        assert_eq!(detail.row.main_branch_revision.as_ref(), Some(&base_rev));
        assert_eq!(detail.row.revision.as_ref(), Some(&tip_rev));
        assert_eq!(detail.row.vcs_type, Some(janitor_types::VcsType::Git));
        assert_eq!(detail.row.worker_name.as_deref(), Some("worker-a"));
        assert_eq!(
            detail.row.worker_link.as_deref(),
            Some("https://worker.invalid/a")
        );
        assert_eq!(detail.row.description.as_deref(), Some("ok"));
        assert_eq!(detail.row.change_set.as_str(), "cs");

        assert_eq!(detail.branches.len(), 1);
        assert_eq!(detail.branches[0].role.as_str(), "main");
        assert_eq!(
            detail.branches[0].remote_name.as_deref(),
            Some("origin/main")
        );
        assert_eq!(detail.branches[0].base_revision.as_ref(), Some(&base_rev));
        assert_eq!(detail.branches[0].revision.as_ref(), Some(&tip_rev));

        let debian_build = detail.debian_build.expect("debian_build row exists");
        assert_eq!(debian_build.version, "1.0-1");
        assert_eq!(debian_build.distribution, "unstable");
        assert_eq!(debian_build.binary_packages, Some(vec!["foo".to_string()]));
    }

    /// `get_last_unabsorbed_run_detail` returns the latest run for
    /// (codebase, campaign) whose result branches are not yet absorbed.
    #[tokio::test]
    async fn test_get_last_unabsorbed_run_detail() {
        let Some(db) = setup().await else { return };
        sqlx::raw_sql(
            "INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes');
         INSERT INTO run (id, command, result_code, campaign, logfilenames, change_set, \
                          codebase, vcs_type, branch_url, start_time, finish_time) \
         VALUES ('run-older', 'true', 'success', 'lintian-fixes', '{}', 'cs', \
                 'foo', 'git', 'https://example.com/foo', \
                 '2024-01-01 00:00:00', '2024-01-01 00:10:00'),
                ('run-newer', 'true', 'success', 'lintian-fixes', '{}', 'cs', \
                 'foo', 'git', 'https://example.com/foo', \
                 '2024-02-01 00:00:00', '2024-02-01 00:10:00');
         INSERT INTO new_result_branch (run_id, role, remote_name, base_revision, revision, absorbed) \
         VALUES ('run-older', 'main', 'origin/main', 'base-rev', 'tip-rev-older', false),
                ('run-newer', 'main', 'origin/main', 'base-rev', 'tip-rev-newer', false);
         SELECT refresh_last_run('foo', 'lintian-fixes');",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let detail = runner_db
            .get_last_unabsorbed_run_detail(
                &"foo".parse().unwrap(),
                &"lintian-fixes".parse().unwrap(),
            )
            .await
            .unwrap()
            .expect("unabsorbed run present");
        assert_eq!(detail.row.id.as_str(), "run-newer");
        assert_eq!(detail.row.codebase.as_str(), "foo");
        assert_eq!(detail.row.campaign.as_str(), "lintian-fixes");
        assert_eq!(detail.branches.len(), 1);
        assert_eq!(
            detail.branches[0].revision.as_ref().map(|r| r.as_str()),
            Some("tip-rev-newer")
        );

        // Marking the newest run's branches as absorbed clears the
        // unabsorbed slot for this (codebase, campaign). The view is
        // scoped to `last_run`, so older runs are not revisited.
        sqlx::query("UPDATE new_result_branch SET absorbed = true WHERE run_id = 'run-newer'")
            .execute(&db.pool)
            .await
            .unwrap();
        let detail = runner_db
            .get_last_unabsorbed_run_detail(
                &"foo".parse().unwrap(),
                &"lintian-fixes".parse().unwrap(),
            )
            .await
            .unwrap();
        assert!(detail.is_none());

        // Unknown (codebase, campaign) returns None.
        let missing = runner_db
            .get_last_unabsorbed_run_detail(
                &"nope".parse().unwrap(),
                &"lintian-fixes".parse().unwrap(),
            )
            .await
            .unwrap();
        assert!(missing.is_none());
    }

    /// `get_unchanged_run` returns the latest successful `control`/`unchanged`
    /// run for a codebase+revision whose change_set equals its own id, and
    /// None when no such run exists.
    #[tokio::test]
    async fn test_get_unchanged_run() {
        let Some(db) = setup().await else { return };
        sqlx::raw_sql(
            "INSERT INTO change_set (id, campaign) VALUES \
             ('run-older', 'unchanged'), \
             ('run-newer', 'unchanged'), \
             ('run-wrong-rev', 'unchanged'), \
             ('run-failed', 'unchanged'), \
             ('cs-other', 'unchanged');
         INSERT INTO run (id, command, result_code, campaign, logfilenames, change_set, codebase, \
                          vcs_type, branch_url, revision, main_branch_revision, \
                          start_time, finish_time) \
         VALUES ('run-older', 'true', 'success', 'unchanged', '{}', 'run-older', 'foo', \
                 'git', 'https://example.com/foo', 'base-rev', 'base-rev', \
                 '2024-01-01 00:00:00', '2024-01-01 00:10:00'),
                ('run-newer', 'true', 'success', 'control', '{}', 'run-newer', 'foo', \
                 'git', 'https://example.com/foo', 'base-rev', 'base-rev', \
                 '2024-02-01 00:00:00', '2024-02-01 00:10:00'),
                ('run-wrong-rev', 'true', 'success', 'unchanged', '{}', 'run-wrong-rev', 'foo', \
                 'git', 'https://example.com/foo', 'other-rev', 'other-rev', \
                 '2024-03-01 00:00:00', '2024-03-01 00:10:00'),
                ('run-failed', 'true', 'build-failed', 'unchanged', '{}', 'run-failed', 'foo', \
                 'git', 'https://example.com/foo', 'base-rev', 'base-rev', \
                 '2024-04-01 00:00:00', '2024-04-01 00:10:00'),
                ('run-grouped', 'true', 'success', 'unchanged', '{}', 'cs-other', 'foo', \
                 'git', 'https://example.com/foo', 'base-rev', 'base-rev', \
                 '2024-05-01 00:00:00', '2024-05-01 00:10:00');
         SELECT refresh_last_run('foo', 'unchanged');
         SELECT refresh_last_run('foo', 'control');",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let detail = runner_db
            .get_unchanged_run(&"foo".parse().unwrap(), "base-rev")
            .await
            .unwrap()
            .expect("unchanged run present");
        assert_eq!(detail.row.id.as_str(), "run-newer");
        assert_eq!(detail.row.codebase.as_str(), "foo");
        assert_eq!(detail.row.campaign.as_str(), "control");
        assert_eq!(detail.row.result_code, "success");

        // Revision with no matching run returns None.
        let missing = runner_db
            .get_unchanged_run(&"foo".parse().unwrap(), "no-such-rev")
            .await
            .unwrap();
        assert!(missing.is_none());

        // Unknown codebase returns None.
        let missing = runner_db
            .get_unchanged_run(&"nope".parse().unwrap(), "base-rev")
            .await
            .unwrap();
        assert!(missing.is_none());
    }

    /// `get_run` reads the branch URL of a run, `None` for a run without one,
    /// and fails on a stored URL that does not parse.
    #[tokio::test]
    async fn test_get_run_reads_branch_url() {
        let Some(db) = setup().await else { return };
        sqlx::raw_sql(
            "INSERT INTO change_set (id, campaign) VALUES ('cs', 'lintian-fixes');
             INSERT INTO run (id, command, result_code, campaign, logfilenames, change_set, codebase, \
                              branch_url, start_time, finish_time) \
             VALUES ('run-with-url', 'true', 'success', 'lintian-fixes', '{}', 'cs', 'foo', \
                     'https://example.com/foo', '2024-01-01 00:00:00', '2024-01-01 00:10:00'),
                    ('run-without-url', 'true', 'not-in-vcs', 'lintian-fixes', '{}', 'cs', 'foo', \
                     NULL, '2024-01-01 00:00:00', '2024-01-01 00:10:00'),
                    ('run-with-bad-url', 'true', 'not-in-vcs', 'lintian-fixes', '{}', 'cs', 'foo', \
                     '', '2024-01-01 00:00:00', '2024-01-01 00:10:00')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        let with_url = runner_db
            .get_run(&janitor_types::RunId::new("run-with-url").unwrap())
            .await
            .unwrap()
            .expect("run was just inserted");
        assert_eq!(
            with_url.branch_url,
            Some(url::Url::parse("https://example.com/foo").unwrap())
        );

        let without_url = runner_db
            .get_run(&janitor_types::RunId::new("run-without-url").unwrap())
            .await
            .unwrap()
            .expect("run was just inserted");
        assert_eq!(without_url.branch_url, None);

        assert!(runner_db
            .get_run(&janitor_types::RunId::new("run-with-bad-url").unwrap())
            .await
            .is_err());
    }

    /// An active run of `foo` on `branch_url`, taken from queue item `queue_id`.
    fn active_run(log_id: &str, queue_id: i64, branch_url: Option<&str>) -> ActiveRun {
        ActiveRun {
            worker_name: "worker-a".to_string(),
            worker_link: None,
            queue_id,
            log_id: janitor_types::RunId::new(log_id).unwrap(),
            start_time: chrono::Utc::now(),
            finish_time: None,
            estimated_duration: None,
            campaign: janitor_types::Campaign::new("lintian-fixes").unwrap(),
            change_set: None,
            command: "true".to_string(),
            backchannel: Backchannel::None {},
            vcs_info: VcsInfo {
                vcs_type: None,
                branch_url: branch_url.map(str::to_string),
                subpath: None,
            },
            codebase: janitor_types::CodebaseName::new("foo").unwrap(),
            instigated_context: None,
            resume_from: None,
        }
    }

    /// `finish_run` stores the branch URL of a run, and NULL for a run without one.
    #[tokio::test]
    async fn test_finish_run_stores_branch_url() {
        let Some(db) = setup().await else { return };
        sqlx::query("INSERT INTO worker (name, password) VALUES ('worker-a', 'x')")
            .execute(&db.pool)
            .await
            .unwrap();
        let runner_db = RunnerDatabase::new(db.pool.clone());

        for (log_id, branch_url) in [("run-1", Some("https://example.com/foo")), ("run-2", None)] {
            let queue_id: i64 = sqlx::query_scalar(
                "INSERT INTO queue (codebase, campaign, command) \
                 VALUES ('foo', 'lintian-fixes', 'true') RETURNING id::bigint",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
            let run = active_run(log_id, queue_id, branch_url);
            let mut result = run.create_result("not-in-vcs".to_string(), None);
            assert_eq!(
                runner_db
                    .finish_run(&mut result, &run.command, None, queue_id)
                    .await
                    .unwrap(),
                FinishOutcome::Stored
            );
        }

        let branch_urls: Vec<Option<String>> =
            sqlx::query_scalar("SELECT branch_url FROM run ORDER BY id")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            branch_urls,
            vec![Some("https://example.com/foo".to_string()), None]
        );
    }
}
