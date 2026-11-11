use breezyshim::branch::Branch;
use breezyshim::error::Error as BrzError;
use breezyshim::repository::Repository;
use breezyshim::transport::Transport;
use breezyshim::RevisionId;
use janitor::vcs::sanitise_for_log;
use janitor_types::VcsType;
use janitor_types::{Campaign, RunId};
use std::collections::HashMap;
use url::Url;

/// Push a branch to a new location.
pub fn push_branch(
    source_branch: &dyn breezyshim::branch::PyBranch,
    url: &Url,
    vcs_type: Option<VcsType>,
    overwrite: bool,
    stop_revision: Option<RevisionId>,
    tag_selector: Option<Box<dyn Fn(String) -> bool>>,
    possible_transports: &mut Option<Vec<Transport>>,
) -> Result<(), BrzError> {
    let (url, params) = breezyshim::urlutils::split_segment_parameters(url);
    let branch_name = params.get("branch").map(|s| {
        percent_encoding::percent_decode(s.as_bytes())
            .decode_utf8()
            .unwrap()
            .to_string()
    });
    let vcs_type = vcs_type.map_or_else(
        || source_branch.controldir().cloning_metadir(),
        |t| {
            breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir(t.to_string().as_str())
                .unwrap()
        },
    );
    let transport = breezyshim::transport::get_transport(&url, possible_transports.as_mut())?;
    let tag_selector = tag_selector.map(std::rc::Rc::from);
    retry_vcs(|| {
        let target = match breezyshim::controldir::open_from_transport(&transport, None) {
            Ok(cd) => cd,
            Err(BrzError::NotBranchError(..)) => {
                match breezyshim::controldir::create_on_transport(&transport, &vcs_type) {
                    Err(BrzError::NoSuchFile(..)) => {
                        transport.create_prefix()?;
                        breezyshim::controldir::create_on_transport(&transport, &vcs_type)?
                    }
                    r => r?,
                }
            }
            Err(e) => {
                return Err(e);
            }
        };

        let tag_selector = tag_selector
            .clone()
            .map(|f: std::rc::Rc<dyn Fn(String) -> bool>| {
                Box::new(move |tag| f(tag)) as Box<dyn Fn(String) -> bool>
            });
        target.push_branch(
            source_branch,
            branch_name.as_deref(),
            stop_revision.as_ref(),
            Some(overwrite),
            tag_selector,
        )?;

        Ok(())
    })
}

/// Errors after which a push or import is tried again.
fn retryable(e: &BrzError) -> bool {
    matches!(
        e,
        BrzError::InvalidHttpResponse(..)
            | BrzError::IncompleteRead(..)
            | BrzError::ConnectionError(..)
            | BrzError::UnexpectedHttpStatus {
                code: 408 | 429 | 500..=599,
                ..
            }
    )
}

/// Name of the metric that counts push and import retries.
pub const METRIC_PUSH_BRANCH_RETRIES: &str = "push_branch_retries";

/// Describe the push and import counters and start them at zero.
pub fn register_metrics() {
    metrics::describe_counter!(METRIC_PUSH_BRANCH_RETRIES, "Number of branch push retries.");
    metrics::counter!(METRIC_PUSH_BRANCH_RETRIES).increment(0);
}

/// Run a push or import again while it fails with a `retryable` error.
fn retry_vcs<T>(op: impl FnMut() -> Result<T, BrzError>) -> Result<T, BrzError> {
    retry_vcs_with(op, backoff::ExponentialBackoff::default())
}

fn retry_vcs_with<T>(
    mut op: impl FnMut() -> Result<T, BrzError>,
    waits: impl backoff::backoff::Backoff,
) -> Result<T, BrzError> {
    backoff::retry_notify(
        waits,
        || {
            op().map_err(|e| {
                if retryable(&e) {
                    backoff::Error::transient(e)
                } else {
                    backoff::Error::permanent(e)
                }
            })
        },
        |e: BrzError, wait: std::time::Duration| {
            metrics::counter!(METRIC_PUSH_BRANCH_RETRIES).increment(1);
            log::warn!("Push failed: {}; trying again in {:?}", e, wait);
        },
    )
    .map_err(|e| match e {
        backoff::Error::Permanent(e) | backoff::Error::Transient { err: e, .. } => e,
    })
}

/// Import branches into a new location.
///
/// This function will create a new branch for each branch in the branches
/// vector, and push the revisions from the local branch to the new branch.
/// The tags vector is used to set tags on the new branches.
///
/// The directory structure of the new branches will be:
///
/// <url>/campaign>
///
/// The tags will be set on the new branches as follows:
/// - The tag `log_id` will be set to the revision in the branches vector.
/// - The tag `log_id/<tag_name>` will be set to the revision in the tags vector
///   for each tag in the tags vector.
/// - The tag `<tag_name>` will be set to the revision in the tags vector for
///   each tag in the tags vector if `update_current` is true.
///
/// # Arguments
/// * `repo_url` - The URL of the repository to import the branches into.
/// * `local_branch` - The local branch to import the branches from.
/// * `campaign` - The campaign
/// * `log_id` - The log_id
/// * `branches` - A vector of tuples containing the branch name, the directory
///    name, the revision to push, and the revision to push to.
///
/// # Returns
/// * `Ok(())` if the branches were successfully imported.
#[allow(clippy::too_many_arguments)]
fn import_branches_bzr(
    repo_url: &Url,
    local_branch: &dyn breezyshim::branch::PyBranch,
    campaign: &Campaign,
    log_id: &RunId,
    branches: &Vec<(String, String, Option<RevisionId>, Option<RevisionId>)>,
    tags: Vec<(String, Option<RevisionId>)>,
    update_current: bool,
    possible_transports: &mut Option<Vec<Transport>>,
) -> Result<(), BrzError> {
    let format = breezyshim::controldir::FORMAT_REGISTRY
        .make_controldir("bzr")
        .ok_or(BrzError::UnknownFormat("bzr".to_string()))?;
    for (f, _n, _br, r) in branches.iter() {
        let rootcd = match breezyshim::controldir::open(repo_url, possible_transports.as_mut()) {
            Ok(cd) => cd,
            Err(BrzError::NotBranchError(..)) => {
                breezyshim::controldir::create(repo_url, &format, possible_transports.as_mut())?
            }
            Err(e) => {
                return Err(e);
            }
        };
        match rootcd.find_repository() {
            Err(BrzError::NoRepositoryPresent) => {
                rootcd.create_repository(Some(true))?;
            }
            Ok(_) => {}
            Err(e) => {
                return Err(e);
            }
        }
        let transport = rootcd.user_transport().clone(campaign)?;
        let name = if f != "main" {
            f.to_string()
        } else {
            "".to_string()
        };
        if !transport.has(".")? {
            match transport.ensure_base() {
                Ok(_) => {}
                Err(BrzError::NoSuchFile(..)) => {
                    transport.create_prefix()?;
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }
        let branchcd = match format.initialize_on_transport(&transport) {
            Ok(cd) => cd,
            Err(BrzError::AlreadyControlDir(..)) => {
                breezyshim::controldir::open_from_transport(&transport, None)?
            }
            Err(e) => {
                return Err(e);
            }
        };

        assert!(branchcd.find_repository().is_ok());

        let target_branch = match branchcd.open_branch(Some(&name)) {
            Ok(b) => b,
            Err(BrzError::NotBranchError(..)) => branchcd.create_branch(Some(&name))?,
            Err(e) => {
                return Err(e);
            }
        };
        if update_current {
            local_branch.push(&*target_branch, true, r.as_ref(), None)?;
        } else {
            target_branch
                .repository()
                .fetch(&local_branch.repository(), r.as_ref())?;
        }

        target_branch.tags()?.set_tag(log_id, &r.clone().unwrap())?;

        let graph = target_branch.repository().get_graph();
        for (name, revision) in tags.iter() {
            if let Some(revision) = revision {
                // Only set tags on those branches where the revisions exist
                if graph
                    .is_ancestor(revision, &target_branch.last_revision())
                    .unwrap_or(false)
                {
                    target_branch
                        .tags()?
                        .set_tag(&format!("{}/{}", log_id, name), revision)?;
                    if update_current {
                        target_branch.tags()?.set_tag(name, revision)?;
                    }
                }
            } else if update_current {
                match target_branch.tags()?.delete_tag(name) {
                    Ok(_) => (),
                    Err(BrzError::NoSuchTag(..)) => (),
                    Err(e) => {
                        return Err(e);
                    }
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn import_branches_git(
    repo_url: &Url,
    local_branch: &dyn breezyshim::branch::PyBranch,
    campaign: &Campaign,
    log_id: &RunId,
    branches: &Vec<(String, String, Option<RevisionId>, Option<RevisionId>)>,
    tags: Vec<(String, Option<RevisionId>)>,
    update_current: bool,
    possible_transports: &mut Option<Vec<Transport>>,
) -> Result<(), BrzError> {
    let transport = breezyshim::transport::get_transport(repo_url, possible_transports.as_mut())
        .map_err(|e| {
            log::error!(
                "Failed to get transport for repo URL '{}': {}",
                sanitise_for_log(repo_url),
                e
            );
            e
        })?;
    let vcs_result_controldir = match breezyshim::controldir::open_from_transport(&transport, None)
    {
        Err(BrzError::NotBranchError(..)) => {
            if !transport.has(".")? {
                match transport.ensure_base() {
                    Err(BrzError::NoSuchFile(..)) => {
                        transport.create_prefix()?;
                    }
                    Ok(_) => (),
                    Err(e) => {
                        return Err(e);
                    }
                }
            }
            // The server is expected to have repositories ready for us, unless we're working
            // locally.
            let format = breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("git-bare")
                .expect("git-bare format is always registered");
            format.initialize_on_transport(&transport)?
        }
        Ok(cd) => cd,
        Err(e) => {
            return Err(e);
        }
    };

    let repo = vcs_result_controldir.open_repository().unwrap();
    let source_repo = local_branch.repository();

    // Clone for the sake of the closure
    let log_id_ = log_id.clone();
    let campaign_ = campaign.clone();
    let source_repo_for_closure = source_repo.clone();
    let branches = branches.clone();

    let get_changed_refs = move |refs: &HashMap<Vec<u8>, (Vec<u8>, Option<RevisionId>)>| -> HashMap<Vec<u8>, (Vec<u8>, Option<RevisionId>)> {
        let mut changed_refs = HashMap::new();
        for (f, _n, _br, r) in branches.iter() {
            let tagname = format!("refs/tags/run/{}/{}", log_id_, f);
            changed_refs.insert(
                tagname.as_bytes().to_vec(),
                if let Some(r) = r {
                    (source_repo_for_closure.lookup_bzr_revision_id(r).unwrap().0, Some(r.clone()))
                } else {
                    (breezyshim::git::ZERO_SHA.to_vec(), r.clone())
                },
            );
            if update_current {
                let branchname = format!("refs/heads/{}/{}", campaign_, f);
                // TODO(jelmer): Ideally this would be a symref:
                changed_refs.insert(branchname.as_bytes().to_vec(), changed_refs.get(tagname.as_bytes()).unwrap().clone());
            }
        }
        for (n, r) in tags.iter() {
            let current = format!("refs/tags/{}", n).into_bytes();
            let Some(r) = r else {
                if update_current && refs.contains_key(&current) {
                    changed_refs.insert(current, (breezyshim::git::ZERO_SHA.to_vec(), None));
                }
                continue;
            };
            let target = (source_repo_for_closure.lookup_bzr_revision_id(r).unwrap().0, Some(r.clone()));
            let tagname = format!("refs/tags/{}/{}", log_id_, n);
            changed_refs.insert(tagname.into_bytes(), target.clone());
            if update_current {
                changed_refs.insert(current, target);
            }
        }
        changed_refs
    };

    let inter = breezyshim::interrepository::get(&source_repo, &repo).unwrap();
    inter.fetch_refs(
        std::sync::Mutex::new(Box::new(get_changed_refs)),
        false,
        true,
    )?;
    Ok(())
}

/// The packaging branch cache that `import_branches` pushes after the results.
pub struct CacheBranch {
    pub url: Url,
    pub revision: RevisionId,
    pub tag_selector: Box<dyn Fn(String) -> bool>,
}

/// Import the result branches and tags of a run into the repository at
/// `repo_url`, then push the packaging branch cache if there is one.
#[allow(clippy::too_many_arguments)]
pub fn import_branches(
    vcs_type: janitor_types::VcsType,
    repo_url: &Url,
    local_branch: &dyn breezyshim::branch::PyBranch,
    campaign: &Campaign,
    log_id: &RunId,
    branches: &Vec<(String, String, Option<RevisionId>, Option<RevisionId>)>,
    tags: Vec<(String, Option<RevisionId>)>,
    update_current: bool,
    cache: Option<CacheBranch>,
    possible_transports: &mut Option<Vec<Transport>>,
) -> Result<(), BrzError> {
    let import = match vcs_type {
        janitor_types::VcsType::Git => import_branches_git,
        janitor_types::VcsType::Bzr => import_branches_bzr,
        other => {
            return Err(BrzError::UnsupportedVcs(other.to_string()));
        }
    };
    retry_vcs(|| {
        import(
            repo_url,
            local_branch,
            campaign,
            log_id,
            branches,
            tags.clone(),
            update_current,
            possible_transports,
        )
    })?;
    let Some(cache) = cache else {
        return Ok(());
    };
    log::info!("Pushing packaging branch cache to {}", cache.url);
    match crate::sort_cache_push_error(push_branch(
        local_branch,
        &cache.url,
        Some(vcs_type),
        true,
        Some(cache.revision),
        Some(cache.tag_selector),
        possible_transports,
    )) {
        None => {
            log::info!("Pushed packaging branch cache to {}", cache.url);
        }
        Some(backoff::Error::Transient { err, .. }) => {
            log::warn!("unable to push to cache URL {}: {}", cache.url, err);
        }
        Some(backoff::Error::Permanent(err)) => {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use breezyshim::tree::WorkingTree;

    #[test]
    #[serial_test::serial]
    fn test_push_branch() {
        let env = breezyshim::testing::TestEnv::new();
        let source_tree = breezyshim::controldir::create_standalone_workingtree(
            &env.working_dir.join("source"),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        let target_url = Url::from_directory_path(env.working_dir.join("target")).unwrap();
        let revid1 = source_tree
            .build_commit()
            .message("Initial commit")
            .commit()
            .unwrap();
        let target = breezyshim::controldir::create(
            &target_url,
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("bzr")
                .unwrap(),
            None,
        )
        .unwrap();
        target.create_repository(Some(true)).unwrap();
        super::push_branch(
            &source_tree.branch(),
            &url::Url::parse(&format!("{},branch=foo", target_url)).unwrap(),
            None,
            false,
            None,
            None,
            &mut None,
        )
        .unwrap();
        assert_eq!(
            target.open_branch(Some("foo")).unwrap().last_revision(),
            revid1
        );
        let nested_url = target_url.join("debian/latest").unwrap();
        super::push_branch(
            &source_tree.branch(),
            &nested_url,
            None,
            false,
            None,
            None,
            &mut None,
        )
        .unwrap();
        assert_eq!(
            breezyshim::branch::open_as_generic(&nested_url)
                .unwrap()
                .last_revision(),
            revid1
        );
        std::mem::drop(env);
    }

    #[test]
    #[serial_test::serial]
    fn test_import_branches_bzr() {
        let env = breezyshim::testing::TestEnv::new();
        let source_tree = breezyshim::controldir::create_standalone_workingtree(
            &env.working_dir.join("source"),
            &breezyshim::controldir::ControlDirFormat::default(),
        )
        .unwrap();
        let target_path = env.working_dir.join("target");
        let target_url = Url::from_directory_path(&target_path).unwrap();
        let revid1 = source_tree
            .build_commit()
            .message("Initial commit")
            .commit()
            .unwrap();
        let target = breezyshim::controldir::create(
            &target_url,
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("bzr")
                .unwrap(),
            None,
        )
        .unwrap();
        target.create_repository(Some(true)).unwrap();
        let source_tags = source_tree.branch().tags().unwrap();
        source_tags.set_tag("upstream/1.0", &revid1).unwrap();
        source_tags.set_tag("other", &revid1).unwrap();
        import_branches(
            janitor_types::VcsType::Bzr,
            &target_url,
            &source_tree.branch(),
            &Campaign::new("campaign").unwrap(),
            &RunId::new("log_id").unwrap(),
            &vec![(
                "main".to_string(),
                "foo".to_string(),
                None,
                Some(revid1.clone()),
            )],
            vec![("tag".to_string(), Some(revid1.clone()))],
            false,
            Some(CacheBranch {
                url: target_url.join("debian/latest").unwrap(),
                revision: revid1.clone(),
                tag_selector: Box::new(|tag_name| tag_name.starts_with("upstream/")),
            }),
            &mut None,
        )
        .unwrap();
        let cache_branch = breezyshim::branch::open_as_generic(
            &Url::from_directory_path(target_path.join("debian/latest")).unwrap(),
        )
        .unwrap();
        assert_eq!(&cache_branch.last_revision(), &revid1);
        assert_eq!(
            &cache_branch.tags().unwrap().get_tag_dict().unwrap(),
            &maplit::hashmap! {
                "upstream/1.0".to_string() => revid1.clone(),
            }
        );
        let target_branch_foo = breezyshim::branch::open_as_generic(
            &Url::from_directory_path(target_path.join("campaign")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            &target_branch_foo.last_revision(),
            &breezyshim::RevisionId::null()
        );
        assert_eq!(
            &target_branch_foo.tags().unwrap().get_tag_dict().unwrap(),
            &maplit::hashmap! {
                "log_id".to_string() => revid1.clone(),
            }
        );
        std::mem::drop(env);
    }

    #[test]
    #[serial_test::serial]
    fn test_import_branches_git() {
        let env = breezyshim::testing::TestEnv::new();
        let source_tree = breezyshim::controldir::create_standalone_workingtree(
            &env.working_dir.join("source"),
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("git")
                .unwrap(),
        )
        .unwrap();
        let target_path = env.working_dir.join("target");
        let target_url = Url::from_directory_path(&target_path).unwrap();
        let revid1 = source_tree
            .build_commit()
            .message("Initial commit")
            .commit()
            .unwrap();
        let target = breezyshim::controldir::create(
            &target_url,
            &breezyshim::controldir::FORMAT_REGISTRY
                .make_controldir("git-bare")
                .unwrap(),
            None,
        )
        .unwrap();
        import_branches(
            janitor_types::VcsType::Git,
            &target_url,
            &source_tree.branch(),
            &Campaign::new("campaign").unwrap(),
            &RunId::new("log_id").unwrap(),
            &vec![(
                "main".to_string(),
                "foo".to_string(),
                None,
                Some(revid1.clone()),
            )],
            vec![("tag".to_string(), Some(revid1.clone()))],
            true,
            None,
            &mut None,
        )
        .unwrap();
        let target_branch_foo = target.open_branch(Some("campaign/main")).unwrap();
        assert_eq!(&target_branch_foo.last_revision(), &revid1);
        assert_eq!(
            &target_branch_foo.tags().unwrap().get_tag_dict().unwrap(),
            &maplit::hashmap! {
                "run/log_id/main".to_string() => revid1.clone(),
                "log_id/tag".to_string() => revid1.clone(),
                "tag".to_string() => revid1.clone(),
            }
        );

        // A tag that is gone, and that the target never had.
        import_branches(
            janitor_types::VcsType::Git,
            &target_url,
            &source_tree.branch(),
            &Campaign::new("campaign").unwrap(),
            &RunId::new("other_id").unwrap(),
            &vec![(
                "main".to_string(),
                "foo".to_string(),
                None,
                Some(revid1.clone()),
            )],
            vec![("unknown".to_string(), None)],
            true,
            None,
            &mut None,
        )
        .unwrap();
        assert_eq!(
            &target
                .open_branch(Some("campaign/main"))
                .unwrap()
                .tags()
                .unwrap()
                .get_tag_dict()
                .unwrap(),
            &maplit::hashmap! {
                "run/log_id/main".to_string() => revid1.clone(),
                "log_id/tag".to_string() => revid1.clone(),
                "tag".to_string() => revid1.clone(),
                "run/other_id/main".to_string() => revid1.clone(),
            }
        );

        // Breezy only deletes refs from remote repositories; a hostless git://
        // URL goes through RemoteGitRepository via git-receive-pack.
        let remote_target_url = Url::parse(&format!("git://{}", target_url.path())).unwrap();
        import_branches(
            janitor_types::VcsType::Git,
            &remote_target_url,
            &source_tree.branch(),
            &Campaign::new("campaign").unwrap(),
            &RunId::new("third_id").unwrap(),
            &vec![(
                "main".to_string(),
                "foo".to_string(),
                None,
                Some(revid1.clone()),
            )],
            vec![("tag".to_string(), None), ("unknown".to_string(), None)],
            false,
            None,
            &mut None,
        )
        .unwrap();
        assert_eq!(
            &target
                .open_branch(Some("campaign/main"))
                .unwrap()
                .tags()
                .unwrap()
                .get_tag_dict()
                .unwrap(),
            &maplit::hashmap! {
                "run/log_id/main".to_string() => revid1.clone(),
                "log_id/tag".to_string() => revid1.clone(),
                "tag".to_string() => revid1.clone(),
                "run/other_id/main".to_string() => revid1.clone(),
                "run/third_id/main".to_string() => revid1.clone(),
            }
        );

        import_branches(
            janitor_types::VcsType::Git,
            &remote_target_url,
            &source_tree.branch(),
            &Campaign::new("campaign").unwrap(),
            &RunId::new("third_id").unwrap(),
            &vec![(
                "main".to_string(),
                "foo".to_string(),
                None,
                Some(revid1.clone()),
            )],
            vec![("tag".to_string(), None), ("unknown".to_string(), None)],
            true,
            None,
            &mut None,
        )
        .unwrap();
        assert_eq!(
            &target
                .open_branch(Some("campaign/main"))
                .unwrap()
                .tags()
                .unwrap()
                .get_tag_dict()
                .unwrap(),
            &maplit::hashmap! {
                "run/log_id/main".to_string() => revid1.clone(),
                "log_id/tag".to_string() => revid1.clone(),
                "run/other_id/main".to_string() => revid1.clone(),
                "run/third_id/main".to_string() => revid1.clone(),
            }
        );
        std::mem::drop(env);
    }

    /// Gives `tries` retries without waiting, then gives up.
    struct Tries(usize);

    impl backoff::backoff::Backoff for Tries {
        fn next_backoff(&mut self) -> Option<std::time::Duration> {
            self.0 = self.0.checked_sub(1)?;
            Some(std::time::Duration::ZERO)
        }
    }

    fn retry(errors: Vec<BrzError>, tries: usize) -> (Result<(), BrzError>, u64) {
        let mut errors = errors.into_iter();
        let mut ret = None;
        let snapshot = janitor_service::testing::capture(|| {
            ret = Some(retry_vcs_with(
                || errors.next().map_or(Ok(()), Err),
                Tries(tries),
            ));
        });
        let retries = match snapshot.get(METRIC_PUSH_BRANCH_RETRIES) {
            None => 0,
            Some(janitor_service::testing::Value::Counter(n)) => *n,
            Some(v) => panic!("expected a counter, got {:?}", v),
        };
        (ret.unwrap(), retries)
    }

    fn connection_error() -> BrzError {
        BrzError::ConnectionError("while sending POST /codebase/git-receive-pack:".to_string())
    }

    fn http_status(code: u16) -> BrzError {
        BrzError::UnexpectedHttpStatus {
            url: Url::parse("http://example.com/codebase").unwrap(),
            code,
            extra: None,
            headers: HashMap::new(),
        }
    }

    #[test]
    fn test_retry_vcs() {
        let (ret, retries) = retry((0..3).map(|_| connection_error()).collect(), 5);
        assert!(ret.is_ok());
        assert_eq!(retries, 3);

        let (ret, retries) = retry((0..20).map(|_| connection_error()).collect(), 5);
        assert!(matches!(ret, Err(BrzError::ConnectionError(_))));
        assert_eq!(retries, 5);

        let (ret, retries) = retry(vec![http_status(503), http_status(403)], 5);
        assert!(matches!(
            ret,
            Err(BrzError::UnexpectedHttpStatus { code: 403, .. })
        ));
        assert_eq!(retries, 1);
    }

    #[test]
    fn test_register_metrics_starts_the_counter_at_zero() {
        let snapshot = janitor_service::testing::capture(register_metrics);
        assert_eq!(
            snapshot,
            janitor_service::testing::Snapshot::from([(
                METRIC_PUSH_BRANCH_RETRIES.to_string(),
                janitor_service::testing::Value::Counter(0)
            )])
        );
    }

    #[test]
    fn test_retryable_errors() {
        let errors = [
            connection_error(),
            BrzError::IncompleteRead(vec![], Some(10)),
            BrzError::InvalidHttpResponse(
                "http://example.com/codebase".to_string(),
                "Bad status line received".to_string(),
                None,
                HashMap::new(),
            ),
            http_status(408),
            http_status(429),
            http_status(500),
            http_status(504),
            http_status(403),
            http_status(404),
            BrzError::TransportError("No space left on device".to_string()),
            BrzError::DivergedBranches,
        ];
        let kinds: Vec<bool> = errors.iter().map(retryable).collect();
        assert_eq!(
            kinds,
            vec![true, true, true, true, true, true, true, false, false, false, false]
        );
    }
}
