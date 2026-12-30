//! Database access for backfill.
//!
//! One `SELECT DISTINCT ON` over `debian_build`, optionally filtered by
//! distribution.

use janitor_types::RunId;
use sqlx::PgPool;
use tracing::{debug, info};

use crate::error::Result;

/// Handle onto the shared janitor database pool.
pub struct DatabaseClient {
    shared_db: janitor::database::Database,
}

/// One row of the backfill query result.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DebianBuild {
    /// Debian suite the build targeted.
    pub distribution: String,
    /// Source package name.
    pub source: String,
    /// Run ID; used to look up the artifacts.
    pub run_id: RunId,
}

impl DatabaseClient {
    /// Connect with a small pool (backfill is single-threaded).
    pub async fn new(database_url: &str) -> Result<Self> {
        info!(
            "connecting to database: {}",
            janitor::utils::url_without_password(database_url)
        );

        let config = janitor::database::DatabaseConfig::new(database_url).with_max_connections(5);
        let shared_db = janitor::database::Database::connect_with_config(config).await?;

        Ok(Self { shared_db })
    }

    fn pool(&self) -> &PgPool {
        self.shared_db.pool()
    }

    /// Latest run of the newest version for each `(distribution, source)`, filtered if the caller supplied a list.
    pub async fn get_backfill_builds(
        &self,
        distributions: Option<&[String]>,
    ) -> Result<Vec<DebianBuild>> {
        info!("querying backfill builds");
        if let Some(distributions) = distributions {
            debug!("filtering by distributions: {:?}", distributions);
        }

        let builds: Vec<DebianBuild> = sqlx::query_as(
            "SELECT DISTINCT ON (b.distribution, b.source) b.distribution, b.source, b.run_id
             FROM debian_build b
             JOIN run ON run.id = b.run_id
             WHERE $1::text[] IS NULL OR b.distribution = ANY($1::text[])
             ORDER BY b.distribution, b.source, b.version DESC, run.finish_time DESC",
        )
        .bind(distributions)
        .fetch_all(self.pool())
        .await?;

        info!("found {} builds for backfill", builds.len());
        Ok(builds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use janitor::test_with_database;

    test_with_database! {
        schema = Debian;
        async fn backfill_uses_newest_run_of_a_version(test_db: TestDatabase) {
            sqlx::raw_sql(
                "INSERT INTO codebase (name) VALUES ('hello');
                 INSERT INTO change_set (id, campaign) VALUES ('cs', 'unchanged');
                 INSERT INTO run (id, command, campaign, codebase, result_code,
                                  start_time, finish_time, logfilenames, change_set)
                 SELECT id, '', 'unchanged', 'hello', 'success', finish_time, finish_time, '{}', 'cs'
                 FROM (VALUES ('older', '2026-01-01'::timestamptz),
                              ('newest', '2026-01-03'),
                              ('middle', '2026-01-02')) AS r (id, finish_time);
                 INSERT INTO debian_build (run_id, version, distribution, source)
                 VALUES ('older', '1.0-1', 'unstable', 'hello'),
                        ('newest', '1.0-1', 'unstable', 'hello'),
                        ('middle', '1.0-1', 'unstable', 'hello');",
            )
            .execute(test_db.pool())
            .await
            .unwrap();

            let client = DatabaseClient {
                shared_db: janitor::database::Database::from_pool(test_db.pool().clone()),
            };
            let builds = client.get_backfill_builds(None).await.unwrap();
            assert_eq!(
                builds.into_iter().map(|b| b.run_id).collect::<Vec<_>>(),
                vec![RunId::new("newest").unwrap()]
            );
        }
    }
}
