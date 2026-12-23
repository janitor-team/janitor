use breezyshim::error::Error as BrzError;
use buildlog_consultant::problems::common::MissingCommand;
use buildlog_consultant::Problem;
use clap::Parser;
use ognibuild::analyze::AnalyzedError;
use ognibuild::buildsystem::Error;
use ognibuild::dist::dist;
use ognibuild::logs::{DirectoryLogManager, LogManager, LogMode, NoLogManager};
use ognibuild::session::Session;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    #[clap(short, long)]
    /// Write logs to files in specified directory rather than standard out
    log_directory: Option<PathBuf>,

    #[cfg(target_os = "linux")]
    #[clap(short, long, env = "SCHROOT")]
    /// Schroot to use
    schroot: Option<String>,

    #[cfg(target_os = "linux")]
    #[clap(long, env = "UNSHARE_TARBALL", conflicts_with = "schroot")]
    /// Root filesystem tarball to run in, unpacked into a user namespace
    unshare_tarball: Option<PathBuf>,

    #[clap(short, long, default_value = "..")]
    /// Directory to write to
    target_dir: PathBuf,

    #[clap(short, long)]
    /// Path to packaging tree
    packaging: Option<PathBuf>,

    #[clap(short, long, default_value = ".", value_parser = |p: &str| std::path::absolute(p))]
    /// Path to tree to create dist tarball for
    directory: PathBuf,

    #[clap(long)]
    /// Fail if declared dependencies can not be installed
    require_declared: bool,

    #[clap(long, value_name = "SOURCE")]
    /// Additional apt repository to install dependencies from, as in sources.list(5)
    extra_repository: Vec<String>,

    #[clap(long)]
    apt_update: bool,

    #[clap(long)]
    apt_dist_upgrade: bool,

    #[command(flatten)]
    logging: janitor::logging::LoggingArgs,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
struct DistFailure {
    result_code: String,
    description: String,
    /// What the problem is about, such as the name of a missing dependency.
    details: Option<serde_json::Value>,
}

#[derive(Debug, PartialEq, Eq)]
enum DistError {
    /// The tree can not be turned into a dist tarball here; the caller
    /// should fall back to a plain export.
    Unsupported,
    Failure(DistFailure),
}

fn failure(kind: &str, description: &str) -> DistError {
    DistError::Failure(DistFailure {
        result_code: kind.to_string(),
        description: description.to_string(),
        details: None,
    })
}

fn problem_failure(problem: &dyn Problem) -> DistError {
    DistError::Failure(DistFailure {
        result_code: problem.kind().to_string(),
        description: problem.to_string(),
        details: Some(problem.json()),
    })
}

fn session_failure(e: ognibuild::session::Error) -> DistError {
    let failure = janitor_worker::session_failure(e, &[]);
    DistError::Failure(DistFailure {
        result_code: failure.code,
        description: failure.description,
        details: failure.details,
    })
}

#[cfg(feature = "debian")]
fn apt_failure(e: ognibuild::debian::apt::Error) -> DistError {
    use ognibuild::debian::apt::Error;
    match e {
        Error::Session(e) => session_failure(e),
        Error::Detailed {
            error: Some(error), ..
        } => problem_failure(&*error),
        Error::FileSearch(e) => failure("file-search-error", &format!("{:?}", e)),
        Error::Unidentified {
            lines, secondary, ..
        } => match secondary {
            Some(secondary) => failure("command-failed", secondary.line()),
            None => failure("command-failed", &lines.join("\n")),
        },
        e => failure("command-failed", &format!("{:?}", e)),
    }
}

fn report_failure(failure: &DistFailure) {
    log::error!("{}: {}", failure.result_code, failure.description);
    if let Ok(path) = std::env::var("DIST_RESULT") {
        std::fs::write(path, serde_json::to_string(failure).unwrap()).unwrap();
    }
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();

    args.logging.init();

    // The session is gone by the time run() returns. Exiting from within it
    // would skip that, leaving the schroot session or unpacked root behind.
    let result = run(args);
    if let Err(DistError::Failure(failure)) = &result {
        report_failure(failure);
    }
    std::process::ExitCode::from(exit_status(&result))
}

/// The exit status for a result. Callers take 2 to mean that they should
/// fall back to a plain export.
fn exit_status(result: &Result<(), DistError>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(DistError::Unsupported) => 2,
        Err(DistError::Failure(_)) => 1,
    }
}

fn run(args: Args) -> Result<(), DistError> {
    let package = std::env::var("PACKAGE").ok();
    let version = std::env::var("VERSION").ok();

    let subdir = package.unwrap_or_else(|| "package".to_owned());

    #[cfg(target_os = "linux")]
    let mut session: Box<dyn Session> = if let Some(schroot) = args.schroot {
        match ognibuild::session::schroot::SchrootSession::new(&schroot, None) {
            Ok(session) => Box::new(session),
            Err(e) => return Err(session_failure(e)),
        }
    } else if let Some(tarball) = args.unshare_tarball {
        match ognibuild::session::unshare::UnshareSession::from_tarball(&tarball) {
            Ok(session) => {
                // apt and the upstream build need to download things.
                session.set_isolate_network(false);
                Box::new(session)
            }
            Err(e) => return Err(session_failure(e)),
        }
    } else {
        Box::new(ognibuild::session::plain::PlainSession::new())
    };

    #[cfg(not(target_os = "linux"))]
    let mut session: Box<dyn Session> = Box::new(ognibuild::session::plain::PlainSession::new());

    #[cfg(feature = "debian")]
    for repository in &args.extra_repository {
        ognibuild::debian::apt::AptManager::new(session.as_ref(), None)
            .add_repository(repository)
            .map_err(apt_failure)?;
    }
    #[cfg(feature = "debian")]
    if args.apt_update {
        if let Err(e) = ognibuild::debian::apt::run_apt(session.as_ref(), vec!["update"], vec![]) {
            return Err(apt_failure(e));
        }
    }
    #[cfg(feature = "debian")]
    if args.apt_dist_upgrade {
        if let Err(e) =
            ognibuild::debian::apt::run_apt(session.as_ref(), vec!["dist-upgrade"], vec![])
        {
            return Err(apt_failure(e));
        }
    }

    let project = match breezyshim::workingtree::open(&args.directory) {
        Ok(tree) => session
            .project_from_vcs(&tree, Some(true), Some(&subdir))
            .map_err(session_failure)?,
        Err(BrzError::NotBranchError(..)) => session
            .project_from_directory(&args.directory, Some(&subdir))
            .map_err(session_failure)?,
        Err(e) => {
            return Err(failure(
                "vcs-error",
                &format!("Error opening working tree: {}", e),
            ));
        }
    };

    #[cfg(feature = "debian")]
    let (packaging_tree, packaging_debian_path) = if let Some(packaging) = args.packaging {
        let (packaging_tree, packaging_debian_path) =
            breezyshim::workingtree::open_containing(&packaging).unwrap();

        match ognibuild::debian::satisfy_build_deps(
            session.as_ref(),
            &packaging_tree,
            &packaging_debian_path,
        ) {
            Ok(_) => (Some(packaging_tree), Some(packaging_debian_path)),
            Err(ognibuild::debian::apt::Error::Detailed { error, .. }) => {
                let error = error.unwrap();
                log::warn!(
                    "Ignoring error installing declared build dependencies ({}): {:?}",
                    error.kind(),
                    error
                );
                if args.require_declared {
                    return Err(problem_failure(&*error));
                }
                (None, None)
            }
            Err(ognibuild::debian::apt::Error::Unidentified {
                lines,
                secondary,
                args: argv,
                ..
            }) => {
                if let Some(secondary) = secondary {
                    log::warn!(
                        "Ignoring error installing declared build dependencies ({:?}): {}",
                        argv,
                        secondary.line()
                    );
                    if args.require_declared {
                        return Err(failure("command-failed", &secondary.line()));
                    }
                } else if lines.len() == 1 {
                    log::warn!(
                        "Ignoring error installing declared build dependencies ({:?}): {}",
                        argv,
                        lines[0]
                    );
                } else {
                    log::warn!(
                        "Ignoring error installing declared build dependencies ({:?}): {:?}",
                        argv,
                        lines
                    );
                }
                if args.require_declared {
                    return Err(failure("command-failed", &lines.join("\n")));
                }
                (None, None)
            }
            Err(ognibuild::debian::apt::Error::Session(e)) => return Err(session_failure(e)),
            Err(ognibuild::debian::apt::Error::FileSearch(e)) => {
                return Err(failure("file-search-error", &format!("{:?}", e)));
            }
        }
    } else {
        (None, None)
    };

    let target_dir = args.directory.join(&args.target_dir);

    let mut log_manager: Box<dyn LogManager> = if let Some(log_directory) = args.log_directory {
        Box::new(DirectoryLogManager::new(
            log_directory.join("dist.log"),
            LogMode::Redirect,
        ))
    } else {
        Box::new(NoLogManager)
    };

    match dist(
        session.as_mut(),
        project.external_path(),
        project.internal_path(),
        &target_dir,
        log_manager.as_mut(),
        version.as_deref(),
        !args.logging.debug,
        None,
    ) {
        Ok(t) => {
            log::info!("Dist tarball {} created successfully", t.to_str().unwrap());
        }
        Err(Error::Unimplemented) => {
            return Err(DistError::Unsupported);
        }
        Err(Error::NoBuildSystemDetected) => {
            log::warn!("No build system detected, falling back to simple export.");
            return Err(DistError::Unsupported);
        }
        Err(Error::Error(AnalyzedError::Unidentified {
            retcode,
            lines,
            secondary,
        })) => {
            if let Some(secondary) = secondary {
                return Err(failure("command-failed", &secondary.line()));
            } else if lines.len() == 1 {
                return Err(failure("command-failed", &lines[0]));
            } else {
                return Err(failure("command-failed", &lines.join("\n")));
            }
        }
        Err(Error::Error(AnalyzedError::Detailed { error, .. })) => {
            return Err(problem_failure(&*error));
        }
        Err(Error::Error(AnalyzedError::IoError(e))) => {
            return Err(failure("io-error", &e.to_string()));
        }
        Err(Error::Error(AnalyzedError::MissingCommandError { command })) => {
            return Err(problem_failure(&MissingCommand { command }));
        }
        Err(Error::Other(e)) => {
            return Err(failure("other", &format!("Unknown error: {}", e)));
        }
        Err(Error::DependencyInstallError(e)) => {
            return Err(failure(
                "dependency-install-error",
                "Failed to install dependencies",
            ));
        }
        Err(Error::IoError(e)) => {
            return Err(failure("io-error", &e.to_string()));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use buildlog_consultant::problems::common::MissingRPackage;

    #[test]
    fn test_problem_failure() {
        assert_eq!(
            DistError::Failure(DistFailure {
                result_code: "missing-r-package".to_string(),
                description: "Missing R package: treeio".to_string(),
                details: Some(serde_json::json!({
                    "package": "treeio",
                    "minimum_version": null,
                })),
            }),
            problem_failure(&MissingRPackage::simple("treeio"))
        );
    }

    #[test]
    fn test_report_missing_command() {
        let DistError::Failure(failure) = problem_failure(&MissingCommand {
            command: "quarto".to_string(),
        }) else {
            panic!("not a failure");
        };
        assert_eq!(
            serde_json::json!({
                "result_code": "command-missing",
                "description": "Missing command: quarto",
                "details": {"command": "quarto"},
            }),
            serde_json::to_value(&failure).unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unshare_tarball() {
        let args =
            Args::try_parse_from(["janitor-dist", "--unshare-tarball=/srv/sid.tar.zst"]).unwrap();
        assert_eq!(
            Some(PathBuf::from("/srv/sid.tar.zst")),
            args.unshare_tarball
        );
        assert_eq!(None, args.schroot);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unshare_tarball_conflicts_with_schroot() {
        let err = Args::try_parse_from([
            "janitor-dist",
            "--unshare-tarball=/srv/sid.tar.zst",
            "--schroot=sid",
        ])
        .err()
        .unwrap();
        assert_eq!(clap::error::ErrorKind::ArgumentConflict, err.kind());
    }

    #[test]
    fn test_exit_status() {
        assert_eq!(0, exit_status(&Ok(())));
        assert_eq!(2, exit_status(&Err(DistError::Unsupported)));
        assert_eq!(1, exit_status(&Err(failure("io-error", "broken"))));
    }

    #[test]
    fn test_run_returns_failure() {
        let td = tempfile::tempdir().unwrap();
        let missing = td.path().join("missing");
        let args = Args::try_parse_from([
            "janitor-dist",
            &format!("--directory={}", missing.display()),
        ])
        .unwrap();
        assert_eq!(
            Err(failure(
                "io-error",
                "No such file or directory (os error 2)"
            )),
            run(args)
        );
    }
}
