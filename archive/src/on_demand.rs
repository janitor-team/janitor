//! On-demand apt repository generation for `/dists/{kind}/{id}/...`.
//!
//! Callers can request a dists tree for:
//!
//! - `kind="run"`: a single run's build outputs, keyed by run_id
//! - `kind="cs"`: all builds for a changeset, keyed by change_set id
//! - `kind=<campaign>`: the latest changeset's builds for the given
//!   campaign + codebase
//!
//! Each request runs `refresh_on_demand_dists`, which generates the
//! repository files under `dists_dir/{kind}/{id}/` if they are
//! missing or stale (compared to `max(finish_time)` of the
//! contributing runs), then falls through to serving the requested
//! static file.
//!
//! The generator reuses the existing `apt_repository` pipeline but
//! with a precomputed-builds-backed provider instead of the default
//! one that looks up builds by suite.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use apt_repository::{
    AptRepositoryError, AsyncPackageProvider, AsyncRepository, AsyncSourceProvider, Compression,
    HashAlgorithm, PackageFile, Repository, RepositoryBuilder, Result as AptResult, SourceFile,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::StreamExt;
use janitor_types::{Campaign, ChangeSetId, CodebaseName, InvalidIdentifier, RunId};
use tracing::{debug, info, warn};

use crate::database::{BuildManager, BuildRecord};
use crate::error::{ArchiveError, ArchiveResult};
use crate::scanner::{BuildInfo, PackageScanner};

/// Kind of on-demand dists request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDemandKind {
    /// A single run's outputs.
    Run,
    /// A changeset's outputs.
    ChangeSet,
    /// A campaign's latest changeset for a specific codebase.
    /// The outer `kind` string carries the campaign name.
    Campaign,
}

/// Parse a kind path segment. `"run"` / `"cs"` are recognized as-is;
/// anything else is treated as a campaign name and the caller must
/// validate it against the runner config.
pub fn parse_kind(s: &str) -> OnDemandKind {
    match s {
        "run" => OnDemandKind::Run,
        "cs" => OnDemandKind::ChangeSet,
        _ => OnDemandKind::Campaign,
    }
}

/// A parsed on-demand `(kind, id)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnDemandTarget {
    /// A single run's outputs.
    Run(RunId),
    /// A changeset's outputs.
    ChangeSet(ChangeSetId),
    /// A campaign's latest changeset for a codebase (or source package).
    Campaign(Campaign, CodebaseName),
}

impl OnDemandTarget {
    /// Parse the `kind` and `id` path segments.
    pub fn parse(kind: &str, id: &str) -> Result<Self, InvalidIdentifier> {
        Ok(match parse_kind(kind) {
            OnDemandKind::Run => Self::Run(id.parse()?),
            OnDemandKind::ChangeSet => Self::ChangeSet(id.parse()?),
            OnDemandKind::Campaign => Self::Campaign(kind.parse()?, id.parse()?),
        })
    }

    /// The `kind` path segment.
    pub fn kind(&self) -> &str {
        match self {
            Self::Run(_) => "run",
            Self::ChangeSet(_) => "cs",
            Self::Campaign(campaign, _) => campaign.as_str(),
        }
    }

    /// The `id` path segment.
    pub fn id(&self) -> &str {
        match self {
            Self::Run(run_id) => run_id.as_str(),
            Self::ChangeSet(cs) => cs.as_str(),
            Self::Campaign(_, codebase) => codebase.as_str(),
        }
    }
}

/// Resolve the components a campaign publishes into, via
/// `campaign_config.debian_build.base_distribution ->
///  distribution.component`.
///
/// Returns `None` when any link in the chain is missing so callers
/// can fall back to their configured default. Kept as a
/// `pub(crate)` helper so both this module and the web layer can
/// share the lookup.
pub(crate) fn components_for_campaign(
    cfg: &janitor::config::Config,
    campaign_name: &Campaign,
) -> Option<Vec<String>> {
    let campaign = cfg.get_campaign(campaign_name)?;
    if !campaign.has_debian_build() {
        return None;
    }
    let base = campaign.debian_build().base_distribution.as_deref()?;
    let dist = cfg.get_distribution(base)?;
    if dist.component.is_empty() {
        None
    } else {
        Some(dist.component.to_vec())
    }
}

/// Materialize a list of builds for an on-demand target.
///
/// Returns the build records, the most-recent `finish_time` across
/// all contributing runs (used to decide whether a previously
/// generated Release file is still up-to-date), and, when
/// available, the campaign name that owns the runs. Callers use the
/// campaign name to look up its base_distribution and substitute
/// the campaign's components for the fallback `["main"]`.
pub async fn lookup_builds(
    db: &BuildManager,
    target: &OnDemandTarget,
) -> ArchiveResult<(Vec<BuildRecord>, Option<DateTime<Utc>>, Option<Campaign>)> {
    match target {
        OnDemandTarget::Run(id) => {
            // Look up (campaign, finish_time) for the run. The campaign
            // field is used to look up `campaign_config` for
            // components; without it the caller falls back to
            // defaults. Cast finish_time to TIMESTAMPTZ so sqlx can
            // decode into DateTime<Utc> (run.finish_time is stored
            // as TIMESTAMP without zone, same pattern as the
            // ChangeSet branch below).
            let row: Option<(Campaign, Option<DateTime<Utc>>)> = sqlx::query_as(
                "SELECT campaign::text AS campaign, \
                        (finish_time AT TIME ZONE 'UTC') AS finish_time \
                 FROM run WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(db.pool())
            .await
            .map_err(ArchiveError::Database)?;
            let Some((campaign, max_finish_time)) = row else {
                return Err(ArchiveError::NotFound(format!("no such run: {}", id)));
            };
            let builds = db.get_builds_for_run(id).await?;
            Ok((builds, max_finish_time, Some(campaign)))
        }
        OnDemandTarget::ChangeSet(id) => {
            // Look up (campaign, max(finish_time)) by change_set,
            // then load builds for that changeset.
            let campaign: Option<Campaign> =
                sqlx::query_scalar("SELECT campaign FROM change_set WHERE id = $1")
                    .bind(id)
                    .fetch_optional(db.pool())
                    .await
                    .map_err(ArchiveError::Database)?;
            if campaign.is_none() {
                return Err(ArchiveError::NotFound(format!("no such changeset: {}", id)));
            }
            // run.finish_time is TIMESTAMP (no TZ); sqlx requires
            // TIMESTAMPTZ to decode as DateTime<Utc>. Cast at the SQL
            // boundary -- matches the same pattern in publish state's
            // Run decode and elsewhere in this codebase.
            let max_finish_time: Option<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT (max(finish_time) AT TIME ZONE 'UTC') FROM run WHERE change_set = $1",
            )
            .bind(id)
            .fetch_optional(db.pool())
            .await
            .map_err(ArchiveError::Database)?
            .flatten();
            let builds = db.get_builds_for_changeset(id).await?;
            Ok((builds, max_finish_time, campaign))
        }
        OnDemandTarget::Campaign(campaign, id) => {
            // Look up the most-recent
            // working/ready/publishing/done change_set for that
            // pair, then load builds for that changeset.
            let cs_id: Option<ChangeSetId> = sqlx::query_scalar(
                "SELECT run.change_set \
                 FROM run \
                 INNER JOIN change_set ON change_set.id = run.change_set \
                 WHERE run.campaign = $1 AND run.codebase = $2 \
                   AND change_set.state IN ('working', 'ready', 'publishing', 'done') \
                   AND run.result_code = 'success' \
                 ORDER BY run.finish_time DESC \
                 LIMIT 1",
            )
            .bind(campaign)
            .bind(id)
            .fetch_optional(db.pool())
            .await
            .map_err(ArchiveError::Database)?;
            let cs_id = match cs_id {
                Some(cs) => cs,
                None => {
                    // Fall back to checking debian_build for the
                    // source package before returning 404.
                    let has_build: Option<i32> =
                        sqlx::query_scalar("SELECT 1 FROM debian_build WHERE source = $1 LIMIT 1")
                            .bind(id)
                            .fetch_optional(db.pool())
                            .await
                            .map_err(ArchiveError::Database)?;
                    if has_build.is_none() {
                        return Err(ArchiveError::NotFound(format!(
                            "No such source package: {}",
                            id
                        )));
                    }
                    return Ok((Vec::new(), None, Some(campaign.clone())));
                }
            };
            let max_finish_time: Option<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT (max(finish_time) AT TIME ZONE 'UTC') FROM run WHERE change_set = $1",
            )
            .bind(&cs_id)
            .fetch_optional(db.pool())
            .await
            .map_err(ArchiveError::Database)?
            .flatten();
            let builds = db.get_builds_for_changeset(&cs_id).await?;
            Ok((builds, max_finish_time, Some(campaign.clone())))
        }
    }
}

/// Decide whether an already-generated Release file is up-to-date
/// relative to `max_finish_time`. Returns `true` if we can skip
/// regeneration -- Release exists and its `Date` field is newer than
/// the newest build's finish time.
///
/// Any failure to read, parse or interpret the Release file is
/// treated as "not fresh" so a corrupt or truncated file self-heals
/// on the next request instead of propagating up as a 500.
pub async fn is_fresh(
    release_path: &Path,
    max_finish_time: Option<DateTime<Utc>>,
) -> ArchiveResult<bool> {
    let Some(max_finish_time) = max_finish_time else {
        return Ok(false);
    };
    let content = match tokio::fs::read_to_string(release_path).await {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(ArchiveError::Io(e)),
    };
    let release = match content.parse::<deb822_fast::Deb822>() {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "{}: unparsable Release, regenerating: {}",
                release_path.display(),
                e
            );
            return Ok(false);
        }
    };
    let Some(date) = release.iter().next().and_then(|p| p.get("Date")) else {
        warn!("{}: no Date field, regenerating", release_path.display());
        return Ok(false);
    };
    // apt-repository writes "UTC", which chrono's rfc2822 parser does
    // not accept -- swap it for "GMT" before parsing.
    let normalized = match date.strip_suffix(" UTC") {
        Some(prefix) => format!("{} GMT", prefix),
        None => date.to_string(),
    };
    let stamp = match DateTime::parse_from_rfc2822(&normalized) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "{}: invalid Date {:?}, regenerating: {}",
                release_path.display(),
                date,
                e
            );
            return Ok(false);
        }
    };
    Ok(max_finish_time < stamp)
}

/// Package provider backed by a precomputed list of `BuildInfo`,
/// plus the scanner that downloads & parses the artifacts. Unlike
/// [`crate::repository::ArchivePackageProvider`], this does not
/// re-query the database by suite at each call -- the suite argument
/// is ignored in favor of the fixed builds list.
pub struct PrecomputedPackageProvider {
    scanner: Arc<PackageScanner>,
    builds: Vec<BuildInfo>,
}

impl PrecomputedPackageProvider {
    #[allow(missing_docs)]
    pub fn new(scanner: Arc<PackageScanner>, builds: Vec<BuildInfo>) -> Self {
        Self { scanner, builds }
    }
}

#[async_trait]
impl AsyncPackageProvider for PrecomputedPackageProvider {
    async fn get_packages(
        &self,
        _suite: &str,
        _component: &str,
        architecture: &str,
    ) -> AptResult<PackageFile> {
        let mut file = PackageFile::new();
        for build in &self.builds {
            let stream = self
                .scanner
                .scan_packages_for_build(build, Some(architecture))
                .await;
            let mut stream = Box::pin(stream);
            while let Some(result) = stream.next().await {
                match result {
                    Ok(pkg) => file.add_package(pkg),
                    Err(e) => {
                        warn!("Failed to scan package from build {}: {}", build.id, e);
                    }
                }
            }
        }
        Ok(file)
    }
}

/// Source provider backed by a precomputed list of `BuildInfo`.
pub struct PrecomputedSourceProvider {
    scanner: Arc<PackageScanner>,
    builds: Vec<BuildInfo>,
}

impl PrecomputedSourceProvider {
    #[allow(missing_docs)]
    pub fn new(scanner: Arc<PackageScanner>, builds: Vec<BuildInfo>) -> Self {
        Self { scanner, builds }
    }
}

#[async_trait]
impl AsyncSourceProvider for PrecomputedSourceProvider {
    async fn get_sources(&self, _suite: &str, _component: &str) -> AptResult<SourceFile> {
        let mut file = SourceFile::new();
        for build in &self.builds {
            let stream = self.scanner.scan_sources_for_build(build).await;
            let mut stream = Box::pin(stream);
            while let Some(result) = stream.next().await {
                match result {
                    Ok(src) => file.add_source(src),
                    Err(e) => {
                        warn!("Failed to scan source from build {}: {}", build.id, e);
                    }
                }
            }
        }
        Ok(file)
    }
}

/// Repository settings for an on-demand dists tree.
/// `description` ends up in the Release `Label` field; `Description`
/// is fixed, as for the configured suites.
fn on_demand_repository(
    origin: &str,
    description: &str,
    suite_name: &str,
    arches: &[String],
    components: Vec<String>,
) -> ArchiveResult<Repository> {
    RepositoryBuilder::new()
        .origin(origin)
        .label(description)
        .suite(suite_name)
        .codename(suite_name)
        .architectures(arches.to_vec())
        .components(components)
        .acquire_by_hash(true)
        .compressions(vec![
            Compression::None,
            Compression::Gzip,
            Compression::Bzip2,
        ])
        // Compute all four hashes (MD5, SHA1, SHA256, SHA512). The
        // periodic / /publish path uses the same set -- keep them
        // aligned so an on-demand tree looks identical to a suite
        // tree.
        .hash_algorithms(vec![
            HashAlgorithm::Md5,
            HashAlgorithm::Sha1,
            HashAlgorithm::Sha256,
            HashAlgorithm::Sha512,
        ])
        // Keep 4 generations of each compressed index, like Python.
        .by_hash_keep(12)
        .description("Generated by the Janitor")
        .build()
        .map_err(|e: AptRepositoryError| ArchiveError::RepositoryGeneration(e.to_string()))
}

/// Refresh (or lazily generate) the dists tree for `target` under
/// `dists_dir/{kind}/{id}`. Returns `Ok(())` even if nothing
/// needed to be regenerated -- the caller is expected to then serve
/// the requested static file from the populated directory.
///
/// `components`/`arches` are the *fallback* used when the campaign
/// lookup fails (e.g. an env-only deployment with no runtime
/// config). When `runtime_config` is provided and the campaign is
/// known, the components list is derived from
/// `campaign.debian_build.base_distribution -> distribution.component`.
pub async fn refresh_on_demand_dists(
    dists_dir: &Path,
    db: &BuildManager,
    scanner: Arc<PackageScanner>,
    origin: &str,
    components: &[String],
    arches: &[String],
    target: &OnDemandTarget,
    gpg: Option<&crate::config::GpgConfig>,
    runtime_config: Option<&janitor::config::Config>,
) -> ArchiveResult<()> {
    let (kind, id) = (target.kind(), target.id());
    let base_path = dists_dir.join(kind).join(id);
    let release_path = base_path.join("Release");

    let (builds, max_finish_time, campaign_name) = lookup_builds(db, target).await?;

    if is_fresh(&release_path, max_finish_time).await? {
        debug!("On-demand dists for {}/{} still fresh, skipping", kind, id);
        return Ok(());
    }

    tokio::fs::create_dir_all(&base_path)
        .await
        .map_err(ArchiveError::Io)?;

    info!("Generating on-demand dists for {}/{}", kind, id);

    let suite_name = format!("{}/{}", kind, id);
    let description = match target {
        // The Python archive never assigned a description for runs
        // (and failed with UnboundLocalError), so this has no
        // counterpart there.
        OnDemandTarget::Run(_) => format!("Run {}", id),
        OnDemandTarget::ChangeSet(_) => format!("Change set {}", id),
        OnDemandTarget::Campaign(..) => format!("Campaign {} for {}", kind, id),
    };

    // Prefer the campaign's target distribution components when we
    // can resolve them. Falls back to the caller-supplied
    // components list otherwise.
    let resolved_components: Vec<String> = campaign_name
        .as_ref()
        .and_then(|name| runtime_config.and_then(|rt| components_for_campaign(rt, name)))
        .unwrap_or_else(|| components.to_vec());

    let build_infos: Vec<BuildInfo> = builds.into_iter().map(Into::into).collect();
    let pkg_provider = PrecomputedPackageProvider::new(scanner.clone(), build_infos.clone());
    let src_provider = PrecomputedSourceProvider::new(scanner.clone(), build_infos.clone());

    let repository = on_demand_repository(
        origin,
        &description,
        &suite_name,
        arches,
        resolved_components,
    )?;
    let async_repo = AsyncRepository::new(repository);

    async_repo
        .generate_repository(&base_path, &pkg_provider, &src_provider)
        .await
        .map_err(|e| ArchiveError::RepositoryGeneration(e.to_string()))?;
    crate::repository::generate_contents(&async_repo, &scanner, &base_path, &build_infos).await?;

    if let Some(gpg_cfg) = gpg {
        let release_bytes = tokio::fs::read(&release_path)
            .await
            .map_err(ArchiveError::Io)?;
        crate::sign::sign_release(&base_path, &release_bytes, gpg_cfg).await?;
    }

    Ok(())
}

/// Resolve a file path under the on-demand dists tree and read it.
/// Returns `Ok(None)` if the file doesn't exist so callers can turn
/// that into a 404.
pub async fn read_on_demand_file(base: &Path, relative: &[&str]) -> ArchiveResult<Option<Vec<u8>>> {
    let mut path: PathBuf = base.to_path_buf();
    for component in relative {
        path.push(component);
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ArchiveError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn test_parse_kind_run() {
        assert_eq!(parse_kind("run"), OnDemandKind::Run);
    }

    #[test]
    fn test_parse_kind_cs() {
        assert_eq!(parse_kind("cs"), OnDemandKind::ChangeSet);
    }

    #[test]
    fn test_parse_kind_campaign_fallback() {
        // Anything that isn't run|cs is treated as a campaign name.
        assert_eq!(parse_kind("lintian-fixes"), OnDemandKind::Campaign);
        assert_eq!(parse_kind("fresh-releases"), OnDemandKind::Campaign);
        assert_eq!(parse_kind(""), OnDemandKind::Campaign);
    }

    #[test]
    fn test_on_demand_target_parse() {
        assert_eq!(
            OnDemandTarget::parse("run", "run-1").unwrap(),
            OnDemandTarget::Run(RunId::new("run-1").unwrap())
        );
        assert_eq!(
            OnDemandTarget::parse("cs", "cs-1").unwrap(),
            OnDemandTarget::ChangeSet(ChangeSetId::new("cs-1").unwrap())
        );
        let target = OnDemandTarget::parse("lintian-fixes", "hello").unwrap();
        assert_eq!(
            target,
            OnDemandTarget::Campaign(
                Campaign::new("lintian-fixes").unwrap(),
                CodebaseName::new("hello").unwrap()
            )
        );
        assert_eq!((target.kind(), target.id()), ("lintian-fixes", "hello"));
    }

    #[test]
    fn test_on_demand_target_parse_rejects_invalid_ids() {
        assert!(OnDemandTarget::parse("run", "..").is_err());
        assert!(OnDemandTarget::parse("run", "").is_err());
        assert!(OnDemandTarget::parse("cs", "..").is_err());
        assert!(OnDemandTarget::parse("cs", "a.b").is_err());
        assert!(OnDemandTarget::parse("lintian-fixes", "..").is_err());
        assert!(OnDemandTarget::parse("Lintian", "hello").is_err());
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    async fn write_release(dir: &Path, date: &str) -> PathBuf {
        let path = dir.join("Release");
        tokio::fs::write(
            &path,
            format!("Origin: janitor\nSuite: cs/x\nDate: {}\n", date),
        )
        .await
        .unwrap();
        path
    }

    #[tokio::test]
    async fn test_is_fresh_no_max_finish_time() {
        // When max_finish_time is None the freshness check cannot
        // succeed, so we always regenerate.
        let tmp = tempfile::tempdir().unwrap();
        let path = write_release(tmp.path(), "Tue, 05 Mar 2024 07:08:09 GMT").await;
        assert!(!is_fresh(&path, None).await.unwrap());
    }

    #[tokio::test]
    async fn test_is_fresh_missing_release_file() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("Release");
        // No file on disk, and a recent max_finish_time. Must not be
        // fresh -- otherwise the caller would skip regeneration and
        // then try to serve a nonexistent file.
        let now: DateTime<Utc> = SystemTime::now().into();
        assert!(!is_fresh(&missing, Some(now)).await.unwrap());
    }

    #[tokio::test]
    async fn test_is_fresh_date_newer_than_builds() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_release(tmp.path(), "Tue, 05 Mar 2024 07:08:09 GMT").await;
        assert!(is_fresh(&path, Some(utc("2024-03-05T07:08:08Z")))
            .await
            .unwrap());
        // Files written before Date switched to GMT say UTC.
        let path = write_release(tmp.path(), "Tue, 05 Mar 2024 07:08:09 UTC").await;
        assert!(is_fresh(&path, Some(utc("2024-03-05T07:08:08Z")))
            .await
            .unwrap());
    }

    /// The Release Date decides, not the file's mtime.
    #[tokio::test]
    async fn test_is_fresh_builds_newer_than_date() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_release(tmp.path(), "Tue, 05 Mar 2024 07:08:09 GMT").await;
        assert!(!is_fresh(&path, Some(utc("2024-03-05T07:08:09Z")))
            .await
            .unwrap());
        assert!(!is_fresh(&path, Some(utc("2025-01-01T00:00:00Z")))
            .await
            .unwrap());
    }

    /// A Release without a Date field should trigger regeneration
    /// rather than bubbling an error up as a 500.
    #[tokio::test]
    async fn test_is_fresh_release_without_date() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Release");
        tokio::fs::write(&path, b"Origin: janitor\n").await.unwrap();
        let now: DateTime<Utc> = SystemTime::now().into();
        assert!(!is_fresh(&path, Some(now)).await.unwrap());
    }

    /// Same for a Release whose Date field is unparsable.
    #[tokio::test]
    async fn test_is_fresh_release_with_bad_date() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write_release(tmp.path(), "not a date").await;
        let now: DateTime<Utc> = SystemTime::now().into();
        assert!(!is_fresh(&path, Some(now)).await.unwrap());
    }

    /// Unparsable deb822 should also self-heal rather than 500.
    #[tokio::test]
    async fn test_is_fresh_release_unparsable() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Release");
        tokio::fs::write(&path, b"not: a : valid\ndeb822: file:\n")
            .await
            .unwrap();
        let now: DateTime<Utc> = SystemTime::now().into();
        assert!(!is_fresh(&path, Some(now)).await.unwrap());
    }

    /// Like Python's write_suite_files, keep only the newest 12 files
    /// in each by-hash directory.
    #[tokio::test]
    async fn test_on_demand_generation_prunes_by_hash_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = on_demand_repository(
            "janitor",
            "Run 1",
            "run/1",
            &["amd64".to_string()],
            vec!["main".to_string()],
        )
        .unwrap();
        let by_hash_dir = tmp.path().join("main/binary-amd64/by-hash/SHA256");
        std::fs::create_dir_all(&by_hash_dir).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        for i in 0..20 {
            let f = std::fs::File::create(by_hash_dir.join(format!("old{}", i))).unwrap();
            f.set_modified(old).unwrap();
        }

        AsyncRepository::new(repository)
            .generate_repository(
                tmp.path(),
                &apt_repository::async_repository::AsyncMemoryPackageProvider::new(),
                &apt_repository::async_repository::AsyncMemorySourceProvider::new(),
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read_dir(&by_hash_dir).unwrap().count(), 12);
    }

    #[test]
    fn test_on_demand_repository_label_and_description() {
        let repo = on_demand_repository(
            "janitor",
            "Change set abc",
            "cs/abc",
            &["amd64".to_string()],
            vec!["main".to_string()],
        )
        .unwrap();
        assert_eq!(repo.label.as_deref(), Some("Change set abc"));
        assert_eq!(
            repo.description.as_deref(),
            Some("Generated by the Janitor")
        );
        assert_eq!(repo.suite, "cs/abc");
        assert_eq!(repo.codename.as_deref(), Some("cs/abc"));
    }

    #[tokio::test]
    async fn test_read_on_demand_file_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let result = read_on_demand_file(tmp.path(), &["nope"]).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn test_read_on_demand_file_present() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("main");
        tokio::fs::create_dir_all(&sub).await.unwrap();
        tokio::fs::write(sub.join("Packages"), b"hello")
            .await
            .unwrap();
        let bytes = read_on_demand_file(tmp.path(), &["main", "Packages"])
            .await
            .unwrap();
        assert_eq!(bytes, Some(b"hello".to_vec()));
    }

    /// `components_for_campaign` must walk campaign ->
    /// debian_build.base_distribution -> distribution.component.
    #[test]
    fn components_for_campaign_walks_debian_build_base_distribution() {
        let cfg = janitor::config::read_string(
            r#"
                distribution {
                    name: "unstable"
                    component: "main"
                    component: "contrib"
                    component: "non-free"
                }
                campaign {
                    name: "lintian-fixes"
                    debian_build { base_distribution: "unstable" }
                }
            "#,
        )
        .unwrap();
        let components =
            super::components_for_campaign(&cfg, &Campaign::new("lintian-fixes").unwrap()).unwrap();
        assert_eq!(components, vec!["main", "contrib", "non-free"]);
    }

    /// Campaign not present -> None. Guard against a future refactor
    /// that returns an empty Vec (which apt would happily accept as
    /// "no components", silently ignoring publishes).
    #[test]
    fn components_for_campaign_missing_campaign_returns_none() {
        let cfg = janitor::config::read_string(r#""#).unwrap();
        assert!(super::components_for_campaign(&cfg, &Campaign::new("nope").unwrap()).is_none());
    }

    /// Campaign present but no `debian_build` block -> None so the
    /// caller can fall back.
    #[test]
    fn components_for_campaign_no_debian_build_returns_none() {
        let cfg = janitor::config::read_string(r#"campaign { name: "generic" }"#).unwrap();
        assert!(super::components_for_campaign(&cfg, &Campaign::new("generic").unwrap()).is_none());
    }

    /// Campaign has debian_build but the base_distribution isn't
    /// declared in the config -> None. Caller falls back.
    #[test]
    fn components_for_campaign_unknown_distribution_returns_none() {
        let cfg = janitor::config::read_string(
            r#"
                campaign {
                    name: "lintian-fixes"
                    debian_build { base_distribution: "not-in-config" }
                }
            "#,
        )
        .unwrap();
        assert!(
            super::components_for_campaign(&cfg, &Campaign::new("lintian-fixes").unwrap())
                .is_none()
        );
    }

    /// Distribution has an empty component list -> None (rather
    /// than returning an empty Vec, which would silently blank
    /// out the Release file's Components line).
    #[test]
    fn components_for_campaign_empty_components_returns_none() {
        let cfg = janitor::config::read_string(
            r#"
                distribution { name: "unstable" }
                campaign {
                    name: "lintian-fixes"
                    debian_build { base_distribution: "unstable" }
                }
            "#,
        )
        .unwrap();
        assert!(
            super::components_for_campaign(&cfg, &Campaign::new("lintian-fixes").unwrap())
                .is_none()
        );
    }

    mod http {
        use crate::config::ArchiveConfig;
        use crate::database::ArchiveDatabase;
        use crate::error::ArchiveError;
        use crate::on_demand::{lookup_builds, OnDemandTarget};
        use crate::scanner::PackageScanner;
        use crate::web::ArchiveWebService;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use janitor::test_with_database;
        use tempfile::TempDir;
        use tower::ServiceExt;

        async fn build_app(pool: sqlx::PgPool) -> (axum::Router, TempDir) {
            let tmp = tempfile::tempdir().unwrap();
            let mut config = ArchiveConfig::default();
            config.archive_path = tmp.path().to_path_buf();
            let location = tmp.path().display().to_string();

            let scanner_for_svc = PackageScanner::new(&location).await.unwrap();
            let database_for_svc = ArchiveDatabase::new(pool);
            let service = ArchiveWebService::new(config, scanner_for_svc, database_for_svc);
            (service.router(), tmp)
        }

        test_with_database! {
            schema = Core;
            async fn lookup_builds_404s_an_unknown_run(test_db: TestDatabase) {
                let db = ArchiveDatabase::new(test_db.pool().clone());

                let target = OnDemandTarget::parse("run", "no-such-run-id").unwrap();
                let err = lookup_builds(&db, &target)
                    .await
                    .expect_err("lookup_builds must error on unknown run id");
                assert!(matches!(err, ArchiveError::NotFound(_)), "got: {:?}", err);
            }
        }

        test_with_database! {
            schema = Core;
            async fn get_dists_run_unknown_id_responds_404(test_db: TestDatabase) {
                let (app, _tmp) = build_app(test_db.pool().clone()).await;

                let req = Request::builder()
                    .method("GET")
                    .uri("/dists/run/no-such-run/Release")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            }
        }

        test_with_database! {
            schema = Core;
            async fn get_dists_run_invalid_id_responds_400(test_db: TestDatabase) {
                let (app, _tmp) = build_app(test_db.pool().clone()).await;

                let req = Request::builder()
                    .method("GET")
                    .uri("/dists/run/bad.id/Release")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            }
        }

        test_with_database! {
            schema = Debian;
            async fn get_dists_cs_writes_under_dists_directory(test_db: TestDatabase) {
                sqlx::query("INSERT INTO change_set (id, campaign) VALUES ('cs1', 'lintian-fixes')")
                    .execute(test_db.pool())
                    .await
                    .unwrap();
                let (app, tmp) = build_app(test_db.pool().clone()).await;

                let req = Request::builder()
                    .method("GET")
                    .uri("/dists/cs/cs1/Release")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                assert!(tmp.path().join("cs/cs1/Release").exists());
                assert!(!tmp.path().join("dists").exists());

                let req = Request::builder()
                    .method("GET")
                    .uri("/dists/cs/cs1/main/binary-amd64/Packages")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);

                let req = Request::builder()
                    .method("GET")
                    .uri("/dists/cs/cs1/main/source/Sources")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
            }
        }
    }
}
