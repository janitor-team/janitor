use breezyshim::branch::Branch;
use breezyshim::repository::Repository;
use breezyshim::tree::{Tree, WorkingTree};
use breezyshim::workingtree::PyWorkingTree;
use janitor_types::api::worker::{DebianBuildConfig, WorkerFailure};
use ognibuild::debian::build::{BuildOnceError, BuildOnceResult};
use ognibuild::debian::context::Phase;
use ognibuild::debian::fix_build::IterateBuildError;
use ognibuild::session::Session;

fn phase_stage(phase: Phase) -> Vec<String> {
    match phase {
        Phase::Build => vec!["build".to_string()],
        Phase::BuildEnv => vec!["build-env".to_string()],
        Phase::AutoPkgTest(name) => vec!["autopkgtest".to_string(), name],
        Phase::CreateSession => vec!["create-session".to_string()],
        Phase::Unpack => vec!["unpack".to_string()],
        Phase::AptGetUpdate => vec!["apt-get-update".to_string()],
    }
}

/// Stages are relative to the "build" stage that `build_from_config` adds.
fn build_failure(e: IterateBuildError) -> WorkerFailure {
    match e {
        IterateBuildError::ResetTree(e) => WorkerFailure::new(
            "reset-tree",
            format!("Error resetting tree: {}", e),
            Vec::<String>::new(),
        ),
        IterateBuildError::Persistent(phase, e) => {
            WorkerFailure::new(e.kind().to_string(), e.to_string(), phase_stage(phase))
                .with_details(e.json())
        }
        IterateBuildError::MissingPhase(_) => {
            WorkerFailure::new("missing-phase", "Missing phase", Vec::<String>::new())
        }
        IterateBuildError::FixerLimitReached(n) => WorkerFailure::new(
            "fixer-limit-reached",
            format!("Fixer limit reached: {}", n),
            Vec::<String>::new(),
        ),
        IterateBuildError::Other(o) => {
            WorkerFailure::new("other", format!("Other error: {}", o), Vec::<String>::new())
        }
        IterateBuildError::Changelog(e) => changelog_failure(e),
        IterateBuildError::Unidentified {
            retcode: _,
            lines,
            secondary: _,
            phase,
        } => WorkerFailure::new(
            "unidentified",
            format!("Unidentified error: {}", lines.join("\n")),
            phase.map(phase_stage).unwrap_or_default(),
        ),
    }
}

fn changelog_failure(description: String) -> WorkerFailure {
    WorkerFailure::new("changelog-parse-error", description, Vec::<String>::new())
}

/// Failures of `build_once`, which runs no fixers.
fn build_once_failure(e: BuildOnceError) -> WorkerFailure {
    match e {
        BuildOnceError::Detailed { phase, error, .. } => {
            build_failure(IterateBuildError::Persistent(phase.unwrap(), error))
        }
        BuildOnceError::Unidentified {
            phase, description, ..
        } => WorkerFailure::new(
            "unidentified",
            description,
            phase.map(phase_stage).unwrap_or_default(),
        ),
        BuildOnceError::Changelog(e) => changelog_failure(e),
        BuildOnceError::Other(e) => {
            WorkerFailure::new("io-error", e.to_string(), Vec::<String>::new())
        }
    }
}

/// Whether to add undocumented commits to the changelog with `gbp dch`.
fn should_run_gbp_dch(
    local_tree: &dyn Tree,
    subpath: &std::path::Path,
    update_changelog: crate::debian::DebUpdateChangelog,
) -> Result<bool, WorkerFailure> {
    if update_changelog != crate::debian::DebUpdateChangelog::Leave {
        return Ok(false);
    }
    let text = local_tree
        .get_file_text(&subpath.join("debian/changelog"))
        .map_err(|e| changelog_failure(e.to_string()))?;
    let changelog = debian_changelog::ChangeLog::read_relaxed(text.as_slice())
        .map_err(|e| changelog_failure(e.to_string()))?;
    // An initial release doesn't list the commits that led to it
    Ok(!debian_changelog::is_unreleased_inaugural(&changelog))
}

pub(crate) fn build(
    local_tree: &breezyshim::workingtree::GenericWorkingTree,
    subpath: &std::path::Path,
    output_directory: &std::path::Path,
    committer: Option<&str>,
    update_changelog: crate::debian::DebUpdateChangelog,
    config: &DebianBuildConfig,
) -> Result<DebianBuildResult, WorkerFailure> {
    if !local_tree.has_filename(&subpath.join("debian/changelog")) {
        return Err(WorkerFailure::new(
            "missing-changelog",
            "Missing changelog",
            ["pre-check"],
        ));
    }

    #[cfg(target_os = "linux")]
    let session: Box<dyn Session> = if let Some(chroot) = config.chroot.as_ref() {
        Box::new(
            ognibuild::session::schroot::SchrootSession::new(chroot, Some("janitor-worker"))
                .map_err(|e| crate::session_failure(e, &[]))?,
        ) as Box<dyn Session>
    } else {
        Box::new(ognibuild::session::plain::PlainSession::new()) as Box<dyn Session>
    };

    #[cfg(not(target_os = "linux"))]
    let session: Box<dyn Session> = if config.chroot.is_some() {
        return Err(WorkerFailure::new(
            "unsupported-schroot",
            "Schroot is not supported on this platform",
            ["pre-check"],
        ));
    } else {
        Box::new(ognibuild::session::plain::PlainSession::new()) as Box<dyn Session>
    };

    let run_gbp_dch = should_run_gbp_dch(local_tree, subpath, update_changelog)?;

    let source_date_epoch = local_tree
        .branch()
        .repository()
        .get_revision(&local_tree.branch().last_revision())
        .unwrap()
        .datetime();

    let source_date_epoch = source_date_epoch.to_utc();

    let apt = ognibuild::debian::apt::AptManager::new(session.as_ref(), None);
    if let Some(command) = config.build_command.as_ref() {
        if let Some(last_build_version) = config.last_build_version.as_ref() {
            // Update the changelog entry with the previous build version;
            // This allows us to upload incremented versions for subsequent
            // runs.
            crate::debian::tree_set_changelog_version(local_tree, last_build_version, subpath)
                .map_err(|description| {
                    WorkerFailure::new(
                        "set-changelog-version-failed",
                        description,
                        Vec::<String>::new(),
                    )
                })?;
        }

        let result: Result<BuildOnceResult, WorkerFailure> = if let Some(suffix) =
            config.build_suffix.as_ref()
        {
            let packaging_context = ognibuild::debian::context::DebianPackagingContext::new(
                Clone::clone(local_tree),
                subpath,
                committer.map(breezyshim::config::parse_username),
                update_changelog == crate::debian::DebUpdateChangelog::Update,
                Some(Box::new(breezyshim::commit::NullCommitReporter::new())),
            );
            let fixers = ognibuild::debian::fixers::default_fixers(&packaging_context, &apt)
                .map_err(|e| {
                    WorkerFailure::new("fixers-unavailable", e.to_string(), Vec::<String>::new())
                })?;

            ognibuild::debian::fix_build::build_incrementally(
                local_tree,
                Some(&format!("~{}", suffix)),
                config.build_distribution.as_deref(),
                output_directory,
                command,
                fixers
                    .iter()
                    .map(|f| f.as_ref())
                    .collect::<Vec<_>>()
                    .as_slice(),
                Some(&build_changelog_message(
                    config.build_distribution.as_deref(),
                )),
                Some(crate::debian::MAX_BUILD_ITERATIONS),
                subpath,
                Some(source_date_epoch),
                config.apt_repository.as_deref(),
                config.apt_repository_key.as_deref(),
                config
                    .extra_repositories
                    .as_ref()
                    .map(|m| m.iter().map(|r| r.as_str()).collect::<Vec<_>>()),
                Some(run_gbp_dch),
            )
            .map_err(build_failure)
        } else {
            ognibuild::debian::build::build_once(
                local_tree,
                config.build_distribution.as_deref(),
                output_directory,
                command,
                subpath,
                Some(source_date_epoch),
                config.apt_repository.as_deref(),
                config.apt_repository_key.as_deref(),
                config
                    .extra_repositories
                    .as_ref()
                    .map(|m| m.iter().map(|r| r.as_str()).collect::<Vec<_>>())
                    .as_ref(),
            )
            .map_err(build_once_failure)
        };

        let build_result = result?;
        log::info!("Built {:?}.", build_result.changes_names);

        let lintian_result = crate::debian::lintian::run_lintian(
            output_directory,
            build_result
                .changes_names
                .iter()
                .map(|s| s.as_path())
                .collect(),
            config.lintian.profile.as_deref(),
            config
                .lintian
                .suppress_tags
                .as_ref()
                .map(|tags| tags.iter().map(|tag| tag.as_str()).collect()),
        )
        .map_err(|e| {
            WorkerFailure::new(
                "lintian",
                format!("Error running lintian: {}", e),
                ["lintian"],
            )
        })?;
        Ok(DebianBuildResult {
            lintian: lintian_result,
        })
    } else {
        Ok(DebianBuildResult {
            lintian: crate::debian::lintian::LintianResult::default(),
        })
    }
}

#[derive(Debug, serde::Serialize)]
pub struct DebianBuildResult {
    lintian: crate::debian::lintian::LintianResult,
}

/// Text of the changelog entry for a build with a version suffix.
fn build_changelog_message(distribution: Option<&str>) -> String {
    match distribution {
        Some(distribution) => format!("Build for {distribution} apt repository."),
        None => "Build for apt repository.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debian::DebUpdateChangelog;
    use breezyshim::controldir::{create_standalone_workingtree, ControlDirFormat};
    use breezyshim::tree::MutableTree;
    use buildlog_consultant::problems::debian::UnsatisfiedAptDependencies;
    use buildlog_consultant::Problem;
    use std::path::Path;

    #[test]
    fn test_should_run_gbp_dch() {
        let td = tempfile::tempdir().unwrap();
        let tree = create_standalone_workingtree(td.path(), &ControlDirFormat::default()).unwrap();
        tree.mkdir(Path::new("debian")).unwrap();
        let check = |distribution: &str, change: &str, update_changelog| {
            tree.put_file_bytes_non_atomic(
                Path::new("debian/changelog"),
                format!("foo (0.1) {distribution}; urgency=low\n\n  * {change}\n\n -- Joe Example <joe@example.com>  Mon, 01 Jan 2001 00:00:00 +0000\n").as_bytes(),
            )
            .unwrap();
            should_run_gbp_dch(&tree, Path::new(""), update_changelog).unwrap()
        };
        use DebUpdateChangelog::*;
        assert!(check("unstable", "Fix it.", Leave));
        assert!(check("unstable", "Initial release.", Leave));
        assert!(!check("UNRELEASED", "Initial release.", Leave));
        assert!(!check("unstable", "Fix it.", Update));
        assert!(!check("unstable", "Fix it.", Auto));
    }

    fn failure(e: IterateBuildError) -> (String, String, Vec<String>) {
        let f = build_failure(e);
        (f.code, f.description, f.stage)
    }

    #[test]
    fn test_build_changelog_message() {
        assert_eq!(
            build_changelog_message(Some("lintian-fixes")),
            "Build for lintian-fixes apt repository."
        );
        assert_eq!(build_changelog_message(None), "Build for apt repository.");
    }

    #[test]
    fn test_build_once_failure() {
        let missing = || {
            Box::new(UnsatisfiedAptDependencies {
                relations: "no-such-package".to_string(),
            })
        };
        assert_eq!(
            build_once_failure(BuildOnceError::Detailed {
                stage: Some("build".to_string()),
                phase: Some(Phase::Build),
                retcode: 1,
                command: vec!["sbuild".to_string()],
                error: missing(),
                description: "unsatisfied apt dependencies: no-such-package".to_string(),
            }),
            WorkerFailure::new(
                "unsatisfied-apt-dependencies",
                "unsatisfied apt dependencies: no-such-package",
                ["build"],
            )
            .with_details(missing().json())
        );
        for (phase, stage) in [(Some(Phase::Build), vec!["build"]), (None, vec![])] {
            assert_eq!(
                build_once_failure(BuildOnceError::Unidentified {
                    stage: None,
                    phase,
                    retcode: 2,
                    command: vec!["sbuild".to_string()],
                    description: "Build failed with exit code 2".to_string(),
                    secondary: None,
                }),
                WorkerFailure::new("unidentified", "Build failed with exit code 2", stage)
            );
        }
    }

    #[test]
    fn test_build_once_failure_changelog() {
        assert_eq!(
            build_once_failure(BuildOnceError::Changelog(
                "debian/changelog has no entries".to_string()
            )),
            WorkerFailure::new(
                "changelog-parse-error",
                "debian/changelog has no entries",
                Vec::<String>::new(),
            )
        );
    }

    #[test]
    fn test_build_once_failure_io() {
        assert_eq!(
            build_once_failure(BuildOnceError::Other(std::io::Error::other("disk on fire"))),
            WorkerFailure::new("io-error", "disk on fire", Vec::<String>::new())
        );
    }

    #[test]
    fn test_build_failure_changelog() {
        assert_eq!(
            failure(IterateBuildError::Changelog(
                "debian/changelog has no entries".to_string()
            )),
            (
                "changelog-parse-error".to_string(),
                "debian/changelog has no entries".to_string(),
                vec![],
            )
        );
    }

    #[test]
    fn test_build_failure() {
        let missing = || {
            Box::new(UnsatisfiedAptDependencies {
                relations: "no-such-package".to_string(),
            })
        };
        assert_eq!(
            vec![
                failure(IterateBuildError::Persistent(Phase::Build, missing())),
                failure(IterateBuildError::Persistent(
                    Phase::AutoPkgTest("smoke".to_string()),
                    missing()
                )),
                failure(IterateBuildError::MissingPhase(missing())),
                failure(IterateBuildError::FixerLimitReached(10)),
                failure(IterateBuildError::Unidentified {
                    retcode: 2,
                    lines: vec!["make: *** [all] Error 1".to_string(), "end".to_string()],
                    secondary: None,
                    phase: Some(Phase::Build),
                }),
                failure(IterateBuildError::Unidentified {
                    retcode: 1,
                    lines: vec![],
                    secondary: None,
                    phase: None,
                }),
            ],
            vec![
                (
                    "unsatisfied-apt-dependencies".to_string(),
                    "unsatisfied apt dependencies: no-such-package".to_string(),
                    vec!["build".to_string()]
                ),
                (
                    "unsatisfied-apt-dependencies".to_string(),
                    "unsatisfied apt dependencies: no-such-package".to_string(),
                    vec!["autopkgtest".to_string(), "smoke".to_string()]
                ),
                (
                    "missing-phase".to_string(),
                    "Missing phase".to_string(),
                    vec![]
                ),
                (
                    "fixer-limit-reached".to_string(),
                    "Fixer limit reached: 10".to_string(),
                    vec![]
                ),
                (
                    "unidentified".to_string(),
                    "Unidentified error: make: *** [all] Error 1\nend".to_string(),
                    vec!["build".to_string()]
                ),
                (
                    "unidentified".to_string(),
                    "Unidentified error: ".to_string(),
                    vec![]
                ),
            ]
        );
    }
}
