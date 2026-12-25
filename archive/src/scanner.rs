//! Downloads build artifacts, runs `dpkg-scanpackages`/`dpkg-scansources`
//! over them, and rewrites `Filename`/`Directory` entries to the archive's
//! pool layout.

use deb822_fast::convert::FromDeb822Paragraph;
use deb822_fast::Deb822;
use debian_control::lossy::apt::{Package, Source};
use futures::stream::Stream;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::process::Command;
use tracing::{debug, error, info, warn};

use crate::error::{ArchiveError, ArchiveResult};
use janitor::artifacts::{get_artifact_manager, ArtifactManager};
use janitor_types::{CodebaseName, RunId};

/// Build information retrieved from database.
///
/// Field notes:
///   * `id` -- synthetic "<run_id>/<source>" identifier
///   * `run_id` -- actual `debian_build.run_id`, used for artifact
///     retrieval and pool-path construction
///   * `codebase` -- codebase name from `run.codebase`
///   * `source_package` -- `debian_build.source`. The pool layout
///     is `<campaign>/pkg/<source_package>/<run_id>/`, keyed on the
///     *source* package name, not the codebase. Keeping both fields
///     lets consumers pick the right identifier for the operation
///     at hand.
///   * `suite` -- `debian_build.distribution` (the build target
///     distribution, i.e. `campaign_config.debian_build.build_distribution`),
///     which selects the apt_repository the build lands in.
///   * `campaign` -- `run.campaign`, the campaign that produced the
///     build, used verbatim as the leading path segment of the pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct BuildInfo {
    pub id: String,
    pub run_id: RunId,
    pub codebase: CodebaseName,
    pub source_package: String,
    pub suite: String,
    pub campaign: String,
    pub architecture: String,
    pub component: String,
    pub binary_files: Vec<String>,
    pub source_files: Vec<String>,
}

/// Retrieves build artifacts into a fresh tempdir, runs
/// `dpkg-scanpackages`/`dpkg-scansources` over them, and rewrites
/// `Filename`/`Directory` entries into the archive's pool layout
/// (`<campaign>/pkg/<package>/<run_id>/`).
///
/// Each retrieval uses a fresh tempdir so re-running a scan
/// re-downloads its artifacts. Sharing one tempdir would leak
/// stale artifacts across runs.
pub struct PackageScanner {
    artifact_manager: Arc<ArtifactManager>,
    // Root directory that owns per-build subdirs. Kept for the
    // scanner's lifetime so the whole tree gets cleaned up when
    // the process exits, even if individual subdirs escape via
    // symlinks. Individual retrievals still get their own subdir
    // that's overwritten on subsequent calls.
    _root_temp: TempDir,
    root_path: PathBuf,
    // On-disk cache for pre-parse scan output, keyed by
    // (arch, run_id). Layout: `<cache>/binary-<arch>/<run_id>`
    // and `<cache>/source/<run_id>`.
    cache_directory: Option<PathBuf>,
}

impl PackageScanner {
    /// Create a new package scanner from an artifact-manager URL.
    ///
    /// The location is passed straight to `get_artifact_manager`.
    pub async fn new(artifact_location: &str) -> ArchiveResult<Self> {
        Self::with_cache(artifact_location, None).await
    }

    /// Like [`Self::new`], but additionally caches per-run scan
    /// output under `cache_directory`. Callers should pass the
    /// value of the `--cache-directory` CLI flag.
    pub async fn with_cache(
        artifact_location: &str,
        cache_directory: Option<PathBuf>,
    ) -> ArchiveResult<Self> {
        let artifact_manager = get_artifact_manager(artifact_location)
            .map_err(|e| ArchiveError::ArtifactRetrieval(e.to_string()))?;
        let temp_dir = tempfile::Builder::new()
            .prefix(crate::TMP_PREFIX)
            .tempdir()
            .map_err(ArchiveError::Io)?;
        let root_path = temp_dir.path().to_path_buf();
        if let Some(ref cache) = cache_directory {
            tokio::fs::create_dir_all(cache)
                .await
                .map_err(ArchiveError::Io)?;
        }

        Ok(Self {
            artifact_manager: Arc::from(artifact_manager),
            _root_temp: temp_dir,
            root_path,
            cache_directory,
        })
    }

    /// Scan packages for a specific build, downloading artifacts as needed.
    ///
    /// The returned stream yields `Package` values with their
    /// `Filename` field rewritten to the pool location
    /// `<campaign>/pkg/<package>/<run_id>/<basename>`.
    pub async fn scan_packages_for_build<'a>(
        &'a self,
        build_info: &BuildInfo,
        arch: Option<&'a str>,
    ) -> impl Stream<Item = ArchiveResult<Package>> + 'a {
        let run_id = build_info.run_id.clone();
        let campaign = build_info.campaign.clone();
        let source_package = build_info.source_package.clone();

        async_stream::try_stream! {
            let raw = self.load_or_scan_packages(&run_id, arch).await?;
            let packages = parse_packages_bytes(&raw)?;
            for mut package in packages.into_iter() {
                let basename = package
                    .filename
                    .as_deref()
                    .and_then(|f| std::path::Path::new(f).file_name().map(|n| n.to_string_lossy().into_owned()))
                    // Fall back to the .deb naming convention if
                    // dpkg-scanpackages didn't emit a filename
                    // (shouldn't happen in practice).
                    .unwrap_or_else(|| format!("{}_{}_{}.deb", package.name, package.version, package.architecture));
                package.filename = Some(pool_filename(&campaign, &source_package, &run_id, &basename));
                yield package;
            }
        }
    }

    /// Extract per-`.deb` file listings for a build, keyed by
    /// `<section>/<package>`, for the Contents-<arch> generator (see
    /// [`crate::contents`]). Covers every `.deb` whose architecture
    /// is `arch` or `all`.
    ///
    /// With a cache directory, listings are cached per (arch, run);
    /// they are also filled in by [`Self::scan_packages_for_build`]
    /// from the same download, so each run's artifacts are fetched
    /// once rather than on every publish.
    pub async fn scan_deb_contents_for_build(
        &self,
        build_info: &BuildInfo,
        arch: &str,
    ) -> ArchiveResult<Vec<(String, Vec<String>)>> {
        let run_id = &build_info.run_id;
        if let Some(cache_path) = self.contents_cache_path(run_id, arch) {
            if let Some(bytes) = read_cache(&cache_path).await? {
                debug!(
                    "loaded contents cache for run={} arch={} from {:?}",
                    run_id, arch, cache_path
                );
                return serde_json::from_slice(&bytes).map_err(|e| {
                    ArchiveError::PackageScanning(format!(
                        "invalid contents cache {:?}: {}",
                        cache_path, e
                    ))
                });
            }
        }
        let artifact_dir = self.download_build_artifacts(run_id).await?;
        let contents = list_contents(artifact_dir.path(), arch).await?;
        self.write_contents_cache(run_id, arch, &contents).await?;
        Ok(contents)
    }

    fn contents_cache_path(&self, run_id: &RunId, arch: &str) -> Option<PathBuf> {
        let cache = self.cache_directory.as_ref()?;
        Some(cache.join(format!("contents-{}", arch)).join(run_id))
    }

    async fn write_contents_cache(
        &self,
        run_id: &RunId,
        arch: &str,
        contents: &[(String, Vec<String>)],
    ) -> ArchiveResult<()> {
        let Some(cache_path) = self.contents_cache_path(run_id, arch) else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(contents).expect("contents listing is plain data");
        write_cache(&cache_path, &bytes).await
    }

    /// Retrieve raw `dpkg-scanpackages` bytes for a run, using the
    /// on-disk cache if configured. Cache entries are keyed by
    /// (arch, run_id) and hold the pre-rewrite scan output.
    async fn load_or_scan_packages(
        &self,
        run_id: &RunId,
        arch: Option<&str>,
    ) -> ArchiveResult<Vec<u8>> {
        let cache_path = self.packages_cache_path(run_id, arch);
        if let Some(cache_path) = &cache_path {
            if let Some(bytes) = read_cache(cache_path).await? {
                debug!(
                    "loaded scan cache for run={} arch={:?} from {:?}",
                    run_id, arch, cache_path
                );
                return Ok(bytes);
            }
        }
        let artifact_dir = self.download_build_artifacts(run_id).await?;
        let raw = run_dpkg_scanpackages(artifact_dir.path(), arch).await?;
        // Record the Contents listing from the same download, so the
        // Contents generator doesn't have to fetch the artifacts again.
        if let Some(arch) = arch {
            if self.contents_cache_path(run_id, arch).is_some() {
                let contents = list_contents(artifact_dir.path(), arch).await?;
                self.write_contents_cache(run_id, arch, &contents).await?;
            }
        }
        if let Some(cache_path) = &cache_path {
            write_cache(cache_path, &raw).await?;
        }
        Ok(raw)
    }

    fn packages_cache_path(&self, run_id: &RunId, arch: Option<&str>) -> Option<PathBuf> {
        let cache = self.cache_directory.as_ref()?;
        let arch = arch?;
        Some(cache.join(format!("binary-{}", arch)).join(run_id))
    }

    /// Scan sources for a specific build, downloading artifacts as needed.
    ///
    /// The returned stream yields `Source` values with their
    /// `Directory` field rewritten to
    /// `<campaign>/pkg/<package>/<run_id>/`.
    pub async fn scan_sources_for_build<'a>(
        &'a self,
        build_info: &BuildInfo,
    ) -> impl Stream<Item = ArchiveResult<Source>> + 'a {
        let run_id = build_info.run_id.clone();
        let campaign = build_info.campaign.clone();
        let source_package = build_info.source_package.clone();

        async_stream::try_stream! {
            let raw = self.load_or_scan_sources(&run_id).await?;
            let sources = parse_sources_bytes(&raw)?;
            for mut source in sources.into_iter() {
                source.directory = pool_directory(&campaign, &source_package, &run_id);
                yield source;
            }
        }
    }

    async fn load_or_scan_sources(&self, run_id: &RunId) -> ArchiveResult<Vec<u8>> {
        let cache_path = self.sources_cache_path(run_id);
        if let Some(cache_path) = &cache_path {
            if let Some(bytes) = read_cache(cache_path).await? {
                debug!(
                    "loaded scan cache for run={} sources from {:?}",
                    run_id, cache_path
                );
                return Ok(bytes);
            }
        }
        let artifact_dir = self.download_build_artifacts(run_id).await?;
        let raw = run_dpkg_scansources(artifact_dir.path()).await?;
        if let Some(cache_path) = &cache_path {
            write_cache(cache_path, &raw).await?;
        }
        Ok(raw)
    }

    fn sources_cache_path(&self, run_id: &RunId) -> Option<PathBuf> {
        let cache = self.cache_directory.as_ref()?;
        Some(cache.join("source").join(run_id))
    }

    /// Download build artifacts into a fresh temporary directory.
    ///
    /// Returns a `TempDir` handle so the caller controls the
    /// lifetime. Dropping the returned handle cleans the tree;
    /// keeping it alive across `dpkg-scanpackages` invocations is
    /// required.
    async fn download_build_artifacts(&self, build_id: &RunId) -> ArchiveResult<TempDir> {
        let artifact_dir = tempfile::Builder::new()
            .prefix(crate::TMP_PREFIX)
            .tempdir_in(&self.root_path)
            .map_err(ArchiveError::Io)?;

        debug!(
            "Downloading artifacts for build {} to {:?}",
            build_id,
            artifact_dir.path()
        );

        // Download *all* artifacts -- no client-side filter.
        // dpkg-scan{packages,sources} then does its own filtering
        // on file extension. Filtering here would silently drop
        // sidecar files like `.buildinfo`/`.changes`/`.udeb` that
        // the debian ecosystem does need. `None` == retrieve
        // everything.
        self.artifact_manager
            .retrieve_artifacts(build_id, artifact_dir.path(), None)
            .await
            .map_err(|e| match e {
                janitor::artifacts::Error::ArtifactsMissing => ArchiveError::ArtifactsMissing {
                    build_id: build_id.clone(),
                    message: "No artifacts found for build".to_string(),
                },
                janitor::artifacts::Error::ServiceUnavailable => ArchiveError::ArtifactRetrieval(
                    "Artifact service is currently unavailable".to_string(),
                ),
                janitor::artifacts::Error::IoError(io_err) => ArchiveError::Io(io_err),
                janitor::artifacts::Error::InvalidPath => {
                    ArchiveError::ArtifactRetrieval("Invalid artifact path".to_string())
                }
                e @ janitor::artifacts::Error::Timeout(_) => {
                    ArchiveError::ArtifactRetrieval(e.to_string())
                }
                janitor::artifacts::Error::Other(msg) => ArchiveError::ArtifactRetrieval(msg),
            })?;

        info!(
            "Downloaded artifacts for build {} to {:?}",
            build_id,
            artifact_dir.path()
        );
        Ok(artifact_dir)
    }
}

/// Build the archive-pool filename for a binary package:
/// `<campaign>/pkg/<package>/<run_id>/<basename>`.
pub(crate) fn pool_filename(
    campaign: &str,
    package: &str,
    run_id: &RunId,
    basename: &str,
) -> String {
    format!("{}/pkg/{}/{}/{}", campaign, package, run_id, basename)
}

/// Build the archive-pool directory path for a source package.
pub(crate) fn pool_directory(campaign: &str, package: &str, run_id: &RunId) -> String {
    format!("{}/pkg/{}/{}", campaign, package, run_id)
}

/// File listings of the `.deb`s in `dir` whose architecture is `arch`
/// or `all`, as `(location, files)`, where location is
/// `<section>/<package>` as Contents files give it. `all` packages
/// install on every architecture, so they belong in every
/// Contents-<arch>.
async fn list_contents(dir: &Path, arch: &str) -> ArchiveResult<Vec<(String, Vec<String>)>> {
    let mut out = Vec::new();
    let mut read = tokio::fs::read_dir(dir).await.map_err(ArchiveError::Io)?;
    while let Some(entry) = read.next_entry().await.map_err(ArchiveError::Io)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".deb") {
            continue;
        }
        let (Some(pkg_name), Some(pkg_arch)) = (deb_package_name(&name), deb_architecture(&name))
        else {
            return Err(ArchiveError::PackageScanning(format!(
                "unrecognized .deb filename: {}",
                name
            )));
        };
        if pkg_arch != arch && pkg_arch != "all" {
            continue;
        }
        let location = match crate::deb::deb_section(&entry.path())? {
            Some(section) => format!("{}/{}", section, pkg_name),
            None => pkg_name,
        };
        out.push((location, crate::deb::list_deb_files(&entry.path())?));
    }
    Ok(out)
}

/// Parse the package name out of a `.deb` filename.
///
/// Debian .deb filenames follow `<name>_<version>_<arch>.deb`. The
/// name portion is everything before the first underscore. Returns
/// None if the filename doesn't match that pattern (e.g. old-style
/// or unusual names) -- callers should skip such files rather than
/// misclassify them.
pub(crate) fn deb_package_name(filename: &str) -> Option<String> {
    let stem = filename.strip_suffix(".deb")?;
    // Must have at least two underscores (name_version_arch).
    let mut parts = stem.splitn(2, '_');
    let name = parts.next()?;
    // Require the remainder to contain another underscore, i.e.
    // version_arch -- otherwise this isn't a well-formed .deb name.
    parts.next()?.split_once('_')?;
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

/// Parse the architecture out of a `.deb` filename
/// (`<name>_<version>_<arch>.deb`). Same failure mode as
/// [`deb_package_name`].
pub(crate) fn deb_architecture(filename: &str) -> Option<String> {
    let stem = filename.strip_suffix(".deb")?;
    let (_, arch) = stem.rsplit_once('_')?;
    if arch.is_empty() {
        return None;
    }
    Some(arch.to_string())
}

/// Run `program` with `args` followed by `td`, logging its stderr,
/// and return its stdout. A non-zero exit is an error.
async fn run_dpkg_scan(program: &str, args: &[&str], td: &Path) -> Result<Vec<u8>, String> {
    let output = Command::new(program)
        .args(args)
        .arg(td)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("Failed to run {}: {}", program, e))?;
    let prefix = format!("{}: ", program);
    for line in output
        .stderr
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
    {
        handle_log_line(line.strip_prefix(prefix.as_bytes()).unwrap_or(line));
    }
    if !output.status.success() {
        return Err(format!(
            "{} exited with {}: {}",
            program,
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// Read a scan cache entry, returning `None` if there is none yet.
async fn read_cache(path: &Path) -> ArchiveResult<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ArchiveError::Io(e)),
    }
}

async fn write_cache(path: &Path, raw: &[u8]) -> ArchiveResult<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(ArchiveError::Io)?;
    }
    tokio::fs::write(path, raw).await.map_err(ArchiveError::Io)
}

/// Invoke `dpkg-scanpackages` against a directory and return its
/// raw stdout bytes. Kept separate from parsing so the disk cache
/// can persist the exact bytes for reuse.
async fn run_dpkg_scanpackages(td: &Path, arch: Option<&str>) -> ArchiveResult<Vec<u8>> {
    // Options must precede the directory; anything after it is taken
    // as the override file.
    let args = match arch {
        Some(arch) => vec!["-a", arch],
        None => vec![],
    };
    run_dpkg_scan("dpkg-scanpackages", &args, td)
        .await
        .map_err(ArchiveError::PackageScanning)
}

/// Parse the raw output of `dpkg-scanpackages` into `Package`
/// paragraphs. Kept as a pure helper so it can be unit-tested and
/// reused from the disk-cache read path.
fn parse_packages_bytes(bytes: &[u8]) -> ArchiveResult<Vec<Package>> {
    let paragraphs = Deb822::from_reader(bytes)
        .map_err(|e| ArchiveError::PackageScanning(format!("Failed to parse deb822: {}", e)))?;
    paragraphs
        .into_iter()
        .map(|p| Package::from_paragraph(&p))
        .collect::<Result<Vec<Package>, _>>()
        .map_err(|e| ArchiveError::PackageScanning(format!("Failed to parse package: {}", e)))
}

/// Scan binary packages in a directory. Convenience wrapper for
/// callers (e.g. tests) that want a parsed result rather than
/// raw bytes.
#[cfg(test)]
async fn scan_packages_in_directory(td: &Path, arch: Option<&str>) -> ArchiveResult<Vec<Package>> {
    let bytes = run_dpkg_scanpackages(td, arch).await?;
    parse_packages_bytes(&bytes)
}

/// Invoke `dpkg-scansources` against a directory and return its
/// raw stdout bytes. Separated from parsing for the same
/// disk-caching reason as `run_dpkg_scanpackages`.
async fn run_dpkg_scansources(td: &Path) -> ArchiveResult<Vec<u8>> {
    run_dpkg_scan("dpkg-scansources", &[], td)
        .await
        .map_err(ArchiveError::SourceScanning)
}

fn parse_sources_bytes(bytes: &[u8]) -> ArchiveResult<Vec<Source>> {
    let paragraphs = Deb822::from_reader(bytes)
        .map_err(|e| ArchiveError::SourceScanning(format!("Failed to parse deb822: {}", e)))?;
    paragraphs
        .into_iter()
        .map(|p| Source::from_paragraph(&p))
        .collect::<Result<Vec<Source>, _>>()
        .map_err(|e| ArchiveError::SourceScanning(format!("Failed to parse source: {}", e)))
}

#[cfg(test)]
async fn scan_sources_in_directory(td: &Path) -> ArchiveResult<Vec<Source>> {
    let bytes = run_dpkg_scansources(td).await?;
    parse_sources_bytes(&bytes)
}

/// Handle a log line from the scanner process.
///
/// # Arguments
/// * `line` - The log line as bytes
fn handle_log_line(line: &[u8]) {
    if line.starts_with(b"info: ") {
        debug!("{}", String::from_utf8_lossy(&line[b"info: ".len()..]));
    } else if line.starts_with(b"warning: ") {
        warn!("{}", String::from_utf8_lossy(&line[b"warning: ".len()..]));
    } else if line.starts_with(b"error: ") {
        error!("{}", String::from_utf8_lossy(&line[b"error: ".len()..]));
    } else {
        info!("dpkg error: {}", String::from_utf8_lossy(line));
    }
}

#[cfg(test)]
mod tests {
    use janitor_types::{CodebaseName, RunId};

    #[tokio::test]
    async fn test_scan_packages() {
        let test_dir = std::path::Path::new("tests/data");
        let packages = super::scan_packages_in_directory(test_dir, None)
            .await
            .unwrap();

        assert_eq!(packages.len(), 1);

        let package = &packages[0];

        assert_eq!(package.name, "hello");
        assert_eq!(package.version, "2.10-3".parse().unwrap());
    }

    #[tokio::test]
    async fn test_scan_sources() {
        let test_dir = std::path::Path::new("tests/data");
        let sources = super::scan_sources_in_directory(test_dir).await.unwrap();

        assert_eq!(sources.len(), 1);

        let source = &sources[0];

        assert_eq!(source.package, "hello");
        assert_eq!(source.version, "2.10-3".parse().unwrap());
    }

    /// Apt clients follow the `Filename:` field verbatim, so the
    /// pool-filename layout must be exactly
    /// `<campaign>/pkg/<package>/<run_id>/<basename>`. Any drift
    /// breaks package downloads.
    #[test]
    fn pool_filename_layout_is_stable() {
        let got = super::pool_filename(
            "unstable",
            "hello",
            &RunId::new("abc-123").unwrap(),
            "hello_2.10-3_amd64.deb",
        );
        assert_eq!(got, "unstable/pkg/hello/abc-123/hello_2.10-3_amd64.deb");
    }

    /// Pool directory layout for sources:
    /// `<campaign>/pkg/<package>/<run_id>`.
    #[test]
    fn pool_directory_layout_is_stable() {
        let got = super::pool_directory("unstable", "hello", &RunId::new("abc-123").unwrap());
        assert_eq!(got, "unstable/pkg/hello/abc-123");
    }

    /// Build `<dir>/<package>_1.0_<arch>.deb` with dpkg-deb.
    fn build_deb(dir: &std::path::Path, package: &str, arch: &str) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("DEBIAN")).unwrap();
        std::fs::write(
            root.path().join("DEBIAN/control"),
            format!(
                "Package: {}\nVersion: 1.0\nArchitecture: {}\nMaintainer: Test <test@example.com>\nDescription: test\n",
                package, arch
            ),
        )
        .unwrap();
        let status = std::process::Command::new("dpkg-deb")
            .args(["--build", "--root-owner-group"])
            .arg(root.path())
            .arg(dir.join(format!("{}_1.0_{}.deb", package, arch)))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn scan_packages_filters_by_arch() {
        let dir = tempfile::tempdir().unwrap();
        build_deb(dir.path(), "hello", "amd64");
        build_deb(dir.path(), "hello-arm", "arm64");
        let packages = super::scan_packages_in_directory(dir.path(), Some("amd64"))
            .await
            .unwrap();
        let names: Vec<_> = packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["hello"]);
    }

    #[tokio::test]
    async fn scan_packages_fails_when_dpkg_scanpackages_fails() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(matches!(
            super::scan_packages_in_directory(&missing, None).await,
            Err(super::ArchiveError::PackageScanning(_))
        ));
    }

    /// Disk cache layout: `<cache>/binary-<arch>/<run_id>` for
    /// packages and `<cache>/source/<run_id>` for sources.
    /// Deployments that share a cache across scanner instances
    /// rely on this layout.
    #[tokio::test]
    async fn scanner_disk_cache_paths_are_stable() {
        let store = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let scanner = super::PackageScanner::with_cache(
            &store.path().display().to_string(),
            Some(cache.path().to_path_buf()),
        )
        .await
        .unwrap();

        let expected_pkg = cache.path().join("binary-amd64").join("run-1");
        assert_eq!(
            scanner
                .packages_cache_path(&RunId::new("run-1").unwrap(), Some("amd64"))
                .unwrap(),
            expected_pkg
        );

        let expected_src = cache.path().join("source").join("run-1");
        assert_eq!(
            scanner
                .sources_cache_path(&RunId::new("run-1").unwrap())
                .unwrap(),
            expected_src
        );
    }

    /// Without a cache directory the cache-path helpers return
    /// None -- the load_or_scan path treats that as "always
    /// re-scan".
    #[tokio::test]
    async fn scanner_no_cache_returns_none_paths() {
        let store = tempfile::tempdir().unwrap();
        let scanner = super::PackageScanner::new(&store.path().display().to_string())
            .await
            .unwrap();
        assert!(scanner
            .packages_cache_path(&RunId::new("run-1").unwrap(), Some("amd64"))
            .is_none());
        assert!(scanner
            .sources_cache_path(&RunId::new("run-1").unwrap())
            .is_none());
    }

    /// When no arch is supplied, packages_cache_path must return
    /// None too -- entries are keyed by (binary-<arch>, run_id)
    /// and there's no useful key without an arch, so scans must
    /// be regenerated rather than cached.
    #[tokio::test]
    async fn scanner_cache_needs_arch_for_packages() {
        let store = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let scanner = super::PackageScanner::with_cache(
            &store.path().display().to_string(),
            Some(cache.path().to_path_buf()),
        )
        .await
        .unwrap();
        assert!(scanner
            .packages_cache_path(&RunId::new("run-1").unwrap(), None)
            .is_none());
    }

    /// Scanner over an artifact store holding a run `run-1` without
    /// packages, caching under the returned tempdir's `cache` directory.
    async fn scanner_with_cache() -> (super::PackageScanner, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("artifacts/run-1")).unwrap();
        std::fs::write(tmp.path().join("artifacts/run-1/build.txt"), b"").unwrap();
        let scanner = super::PackageScanner::with_cache(
            tmp.path().join("artifacts").to_str().unwrap(),
            Some(tmp.path().join("cache")),
        )
        .await
        .unwrap();
        (scanner, tmp)
    }

    #[tokio::test]
    async fn scanner_cache_write_errors_are_raised() {
        use std::os::unix::fs::PermissionsExt;
        let (scanner, tmp) = scanner_with_cache().await;
        for dir in ["binary-amd64", "source"] {
            let path = tmp.path().join("cache").join(dir);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
        }

        let packages = scanner
            .load_or_scan_packages(&RunId::new("run-1").unwrap(), Some("amd64"))
            .await;
        let sources = scanner
            .load_or_scan_sources(&RunId::new("run-1").unwrap())
            .await;

        for dir in ["binary-amd64", "source"] {
            let path = tmp.path().join("cache").join(dir);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(
            matches!(packages, Err(super::ArchiveError::Io(_))),
            "{:?}",
            packages
        );
        assert!(
            matches!(sources, Err(super::ArchiveError::Io(_))),
            "{:?}",
            sources
        );
    }

    /// Only a missing cache entry falls back to scanning the artifacts.
    #[tokio::test]
    async fn scanner_cache_read_errors_are_raised() {
        let (scanner, tmp) = scanner_with_cache().await;
        std::fs::create_dir_all(tmp.path().join("cache/binary-amd64/run-1")).unwrap();
        std::fs::create_dir_all(tmp.path().join("cache/source/run-1")).unwrap();

        let packages = scanner
            .load_or_scan_packages(&RunId::new("run-1").unwrap(), Some("amd64"))
            .await;
        assert!(
            matches!(packages, Err(super::ArchiveError::Io(_))),
            "{:?}",
            packages
        );
        let sources = scanner
            .load_or_scan_sources(&RunId::new("run-1").unwrap())
            .await;
        assert!(
            matches!(sources, Err(super::ArchiveError::Io(_))),
            "{:?}",
            sources
        );
    }

    #[tokio::test]
    async fn scanner_cache_is_written_and_read() {
        let (scanner, tmp) = scanner_with_cache().await;
        assert_eq!(
            scanner
                .load_or_scan_packages(&RunId::new("run-1").unwrap(), Some("amd64"))
                .await
                .unwrap(),
            b""
        );
        assert_eq!(
            scanner
                .load_or_scan_sources(&RunId::new("run-1").unwrap())
                .await
                .unwrap(),
            b""
        );

        std::fs::write(tmp.path().join("cache/binary-amd64/run-1"), b"Package: x\n").unwrap();
        std::fs::write(tmp.path().join("cache/source/run-1"), b"Package: y\n").unwrap();
        std::fs::remove_dir_all(tmp.path().join("artifacts/run-1")).unwrap();
        assert_eq!(
            scanner
                .load_or_scan_packages(&RunId::new("run-1").unwrap(), Some("amd64"))
                .await
                .unwrap(),
            b"Package: x\n"
        );
        assert_eq!(
            scanner
                .load_or_scan_sources(&RunId::new("run-1").unwrap())
                .await
                .unwrap(),
            b"Package: y\n"
        );
    }

    /// Campaign/source names may contain dashes; the layout must
    /// pass them through unchanged (no encoding). Regression
    /// guard against a future "sanitize" helper.
    #[test]
    fn pool_filename_preserves_dashes_and_dots() {
        let got = super::pool_filename(
            "lintian-fixes",
            "libpackage-name",
            &RunId::new("run-2026-01-01").unwrap(),
            "libpackage-name_1.0.0-1_amd64.deb",
        );
        assert_eq!(
            got,
            "lintian-fixes/pkg/libpackage-name/run-2026-01-01/libpackage-name_1.0.0-1_amd64.deb"
        );
    }

    /// `.deb` filename parsing: standard three-part
    /// `<name>_<version>_<arch>.deb` yields the package name.
    /// Contents generation depends on this to associate each .deb
    /// with its source package.
    #[test]
    fn deb_package_name_parses_standard_filename() {
        assert_eq!(
            super::deb_package_name("hello_2.10-3_amd64.deb").as_deref(),
            Some("hello")
        );
        assert_eq!(
            super::deb_package_name("libc6-dev_2.36-9_arm64.deb").as_deref(),
            Some("libc6-dev")
        );
    }

    /// Malformed filenames (no arch or no version separator) must
    /// return None so the caller can skip them rather than
    /// synthesizing wrong package names.
    #[test]
    fn deb_package_name_rejects_malformed_names() {
        assert_eq!(super::deb_package_name("not-a-deb.txt"), None);
        assert_eq!(super::deb_package_name("hello.deb"), None); // no _
        assert_eq!(super::deb_package_name("hello_2.10.deb"), None); // no arch
        assert_eq!(super::deb_package_name("").as_deref(), None);
    }

    /// Architecture must be the trailing token before `.deb`.
    #[test]
    fn deb_architecture_parses_standard_filename() {
        assert_eq!(
            super::deb_architecture("hello_2.10-3_amd64.deb").as_deref(),
            Some("amd64")
        );
        assert_eq!(
            super::deb_architecture("hello_1.0_all.deb").as_deref(),
            Some("all")
        );
        assert_eq!(
            super::deb_architecture("libpkg_1.0_arm64.deb").as_deref(),
            Some("arm64")
        );
    }

    /// Malformed arch: no underscore, empty arch, missing .deb
    /// suffix.
    #[test]
    fn deb_architecture_rejects_malformed_names() {
        assert_eq!(super::deb_architecture("hello.deb"), None);
        assert_eq!(super::deb_architecture("hello_.deb"), None);
        assert_eq!(super::deb_architecture("not.a.deb.file"), None);
    }

    /// Build a tiny `.deb` at `path` with a single arch-native file
    /// entry. Shares the same in-memory ar+tar recipe as the deb
    /// module tests but exposed here so scanner-level tests can
    /// exercise the full artifact-download -> contents-extraction
    /// path.
    fn gzipped_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut tar_bytes: Vec<u8> = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_path(name).unwrap();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, *data).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    /// A `.deb` with a real control file, so dpkg-scanpackages accepts it.
    fn write_deb(
        path: &std::path::Path,
        package: &str,
        arch: &str,
        section: Option<&str>,
        files: &[&str],
    ) {
        let mut control = format!(
            "Package: {}\nVersion: 1.0\nArchitecture: {}\nMaintainer: Test <test@example.com>\nDescription: test\n",
            package, arch
        );
        if let Some(section) = section {
            control.push_str(&format!("Section: {}\n", section));
        }
        let control_tar = gzipped_tar(&[("./control", control.as_bytes())]);
        let data_entries: Vec<(&str, &[u8])> = files.iter().map(|f| (*f, &b""[..])).collect();
        let data_tar = gzipped_tar(&data_entries);
        let mut ar_builder = ar::Builder::new(std::fs::File::create(path).unwrap());
        for (name, data) in [
            ("debian-binary", &b"2.0\n"[..]),
            ("control.tar.gz", control_tar.as_slice()),
            ("data.tar.gz", data_tar.as_slice()),
        ] {
            ar_builder
                .append(
                    &ar::Header::new(name.as_bytes().to_vec(), data.len() as u64),
                    data,
                )
                .unwrap();
        }
    }

    /// Scanning Packages with a cache directory records the Contents
    /// listing from the same download, so Contents generation never
    /// fetches the artifacts again.
    #[tokio::test]
    async fn packages_scan_fills_contents_cache() {
        use super::BuildInfo;
        use futures::StreamExt;
        let store = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let run_dir = store.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        write_deb(
            &run_dir.join("hello_1.0_amd64.deb"),
            "hello",
            "amd64",
            Some("utils"),
            &["./usr/bin/hello"],
        );

        let scanner = super::PackageScanner::with_cache(
            &store.path().display().to_string(),
            Some(cache.path().to_path_buf()),
        )
        .await
        .unwrap();
        let build = BuildInfo {
            id: "run-1/hello".to_string(),
            run_id: RunId::new("run-1").unwrap(),
            codebase: CodebaseName::new("hello").unwrap(),
            source_package: "hello".to_string(),
            suite: "unstable".to_string(),
            campaign: "lintian-fixes".to_string(),
            architecture: "amd64".to_string(),
            component: "main".to_string(),
            binary_files: vec![],
            source_files: vec![],
        };
        let packages: Vec<_> = scanner
            .scan_packages_for_build(&build, Some("amd64"))
            .await
            .collect()
            .await;
        assert_eq!(
            packages
                .into_iter()
                .map(|p| p.unwrap().filename)
                .collect::<Vec<_>>(),
            vec![Some(
                "lintian-fixes/pkg/hello/run-1/hello_1.0_amd64.deb".to_string()
            )]
        );

        // Without the cache this would fail with ArtifactsMissing.
        std::fs::remove_dir_all(&run_dir).unwrap();
        assert_eq!(
            scanner
                .scan_deb_contents_for_build(&build, "amd64")
                .await
                .unwrap(),
            vec![("utils/hello".to_string(), vec!["usr/bin/hello".to_string()])]
        );
    }

    /// End-to-end: seed a local artifact store with a fake
    /// `.deb`, run `scan_deb_contents_for_build`, and verify we get
    /// `(location, file_list)` back. Contents-<arch>
    /// generation calls into this same path.
    #[tokio::test]
    async fn scan_deb_contents_returns_files_by_package() {
        use super::BuildInfo;
        let store = tempfile::tempdir().unwrap();
        let store_url = store.path().display().to_string();
        // Local artifact stores keep runs at <root>/<run_id>/*.
        let run_dir = store.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        write_deb(
            &run_dir.join("hello_1.0_amd64.deb"),
            "hello",
            "amd64",
            Some("utils"),
            &["./usr/bin/hello"],
        );
        // Add an arch-mismatched .deb that should be filtered out.
        write_deb(
            &run_dir.join("hello_1.0_arm64.deb"),
            "hello",
            "arm64",
            Some("utils"),
            &["./usr/bin/hello-arm"],
        );
        // Add an `_all` .deb without a section, which should be
        // included for every arch.
        write_deb(
            &run_dir.join("hello-data_1.0_all.deb"),
            "hello-data",
            "all",
            None,
            &["./usr/share/hello-data/readme"],
        );

        let scanner = super::PackageScanner::new(&store_url).await.unwrap();
        let build = BuildInfo {
            id: "run-1/hello".to_string(),
            run_id: RunId::new("run-1").unwrap(),
            codebase: CodebaseName::new("hello").unwrap(),
            source_package: "hello".to_string(),
            suite: "unstable".to_string(),
            campaign: "lintian-fixes".to_string(),
            architecture: "amd64".to_string(),
            component: "main".to_string(),
            binary_files: vec![],
            source_files: vec![],
        };
        let mut got = scanner
            .scan_deb_contents_for_build(&build, "amd64")
            .await
            .unwrap();
        got.sort();
        assert_eq!(
            got,
            vec![
                (
                    "hello-data".to_string(),
                    vec!["usr/share/hello-data/readme".to_string()]
                ),
                ("utils/hello".to_string(), vec!["usr/bin/hello".to_string()]),
            ]
        );
    }

    /// A build whose artifact store is missing must surface a typed
    /// ArtifactsMissing error. Contents generation catches this and
    /// skips the build; the test guards the error type so that
    /// catch doesn't accidentally swallow other error kinds.
    #[tokio::test]
    async fn scan_deb_contents_missing_run_errors() {
        use super::BuildInfo;
        let store = tempfile::tempdir().unwrap();
        let store_url = store.path().display().to_string();
        let scanner = super::PackageScanner::new(&store_url).await.unwrap();
        let build = BuildInfo {
            id: "run-missing/hello".to_string(),
            run_id: RunId::new("run-missing").unwrap(),
            codebase: CodebaseName::new("hello").unwrap(),
            source_package: "hello".to_string(),
            suite: "unstable".to_string(),
            campaign: "lintian-fixes".to_string(),
            architecture: "amd64".to_string(),
            component: "main".to_string(),
            binary_files: vec![],
            source_files: vec![],
        };
        let err = scanner
            .scan_deb_contents_for_build(&build, "amd64")
            .await
            .unwrap_err();
        // Match the ArchiveError::ArtifactsMissing variant so a
        // future refactor that renames or reclassifies it forces
        // us to update the caller too.
        assert!(
            matches!(err, crate::error::ArchiveError::ArtifactsMissing { .. }),
            "unexpected error kind: {:?}",
            err
        );
    }
}
