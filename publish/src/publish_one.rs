//! Publisher for a single branch.
//!
//! This is the worker module for the publish service. For each branch that needs
//! to be published, this module gets invoked. It accepts some JSON on stdin with a
//! request, and writes results to standard out as JSON.

use crate::Mode;
use crate::PublishError;
use breezyshim::branch::{Branch, GenericBranch};
use breezyshim::error::Error as BrzError;
use breezyshim::forge::{determine_title, Forge, MergeProposal};
use breezyshim::repository::Repository;
use breezyshim::transport::Transport;
use breezyshim::RevisionId;
use janitor_types::{Campaign, RunId};
use minijinja::{Environment, Value};
use silver_platter::publish::{publish_changes, DescriptionFormat, Error as SvpPublishError};
use silver_platter::utils::merge_conflicts;
use silver_platter::vcs::{full_branch_url, open_branch, BranchOpenError};
use std::collections::HashMap;
use std::path::Path;

fn drop_env(args: &mut Vec<String>) {
    while !args.is_empty() && args[0].contains('=') {
        args.remove(0);
    }
}

fn is_remote_git_branch(branch: &dyn Branch) -> bool {
    let url = branch.get_user_url();
    let vcs_type = branch.repository().vcs_type();
    vcs_type == breezyshim::foreign::VcsType::Git && url.scheme() != "file"
}

/// Open the source and target branches for `request` and call the
/// underlying publish function.
pub fn publish_one(
    template_env: Environment,
    request: &crate::PublishOneRequest,
    possible_transports: &mut Option<Vec<Transport>>,
) -> Result<(PublishOneResult, String), PublishError> {
    let mut args = match shlex::split(&request.command) {
        Some(args) => args,
        None => {
            return Err(PublishError::Failure {
                description: format!("Invalid command syntax: {}", request.command),
                code: "invalid-command-syntax".to_string(),
            });
        }
    };
    drop_env(&mut args);

    let mut source_branch = match open_branch(
        &request.source_branch_url,
        possible_transports.as_mut(),
        None,
        None,
    ) {
        Ok(branch) => branch,
        Err(BranchOpenError::RateLimited { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Local branch rate limited: {}", description),
                code: "local-branch-rate-limited".to_string(),
            });
        }
        Err(BranchOpenError::TemporarilyUnavailable { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Local branch temporarily unavailable: {}", description),
                code: "local-branch-temporarily-unavailable".to_string(),
            });
        }
        Err(BranchOpenError::Unavailable { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Local branch unavailable: {}", description),
                code: "local-branch-unavailable".to_string(),
            });
        }
        Err(BranchOpenError::Missing { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Local branch missing: {}", description),
                code: "local-branch-missing".to_string(),
            });
        }
        Err(e) => {
            return Err(PublishError::Failure {
                description: format!("Local branch error: {}", e),
                code: "local-branch-error".to_string(),
            });
        }
    };

    let temp_sprout = if is_remote_git_branch(&source_branch) {
        match silver_platter::utils::TempSprout::new(&source_branch, None) {
            Ok(sprout) => {
                source_branch = sprout.tree().branch();
                Some(sprout)
            }
            Err(e) => {
                return Err(PublishError::Failure {
                    description: format!("Failed to create temporary branch sprout: {}", e),
                    code: "temp-sprout-failed".to_string(),
                });
            }
        }
    } else {
        None
    };

    let target_branch = match open_branch(
        &request.target_branch_url,
        possible_transports.as_mut(),
        None,
        None,
    ) {
        Ok(branch) => branch,
        Err(BranchOpenError::RateLimited { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Target branch rate limited: {}", description),
                code: "branch-rate-limited".to_string(),
            });
        }
        Err(BranchOpenError::TemporarilyUnavailable { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Target branch temporarily unavailable: {}", description),
                code: "branch-temporarily-unavailable".to_string(),
            });
        }
        Err(BranchOpenError::Unavailable { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Target branch unavailable: {}", description),
                code: "branch-unavailable".to_string(),
            });
        }
        Err(BranchOpenError::Missing { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Target branch missing: {}", description),
                code: "branch-missing".to_string(),
            });
        }
        Err(BranchOpenError::Unsupported { description, .. }) => {
            return Err(PublishError::Failure {
                description: format!("Target branch unsupported: {}", description),
                code: "branch-unsupported".to_string(),
            });
        }
        Err(e) => {
            return Err(PublishError::Failure {
                description: format!("Target branch error: {}", e),
                code: "branch-error".to_string(),
            });
        }
    };

    assert_ne!(request.mode, Mode::Bts);

    let forge: Option<Forge> = match breezyshim::forge::get_forge(&target_branch) {
        Err(e @ BrzError::UnsupportedForge(..)) => {
            if ![Mode::Push, Mode::BuildOnly].contains(&request.mode) {
                let url = target_branch.get_user_url();
                let netloc = url.host_str().unwrap_or("unknown");
                return Err(PublishError::Failure {
                    description: format!("Forge unsupported: {}.", netloc),
                    code: "hoster-unsupported".to_string(),
                });
            }
            // We can't figure out what branch to resume from when there's no forge that can tell us.
            if request.mode == Mode::Push {
                log::warn!(
                    "Unsupported forge ({}), will attempt to push to {}",
                    e,
                    full_branch_url(&target_branch),
                )
            }
            None
        }
        Err(e @ BrzError::ForgeLoginRequired) => {
            if ![Mode::Push, Mode::BuildOnly].contains(&request.mode) {
                let url = target_branch.get_user_url();
                let netloc = url.host_str().unwrap_or("unknown");
                return Err(PublishError::Failure {
                    description: format!("Forge {} supported but no login known.", netloc),
                    code: "hoster-no-login".to_string(),
                });
            }
            // We can't figure out what branch to resume from when there's no forge that can tell us.
            if request.mode == Mode::Push {
                log::warn!(
                    "No login for forge ({}), will attempt to push to {}",
                    e,
                    full_branch_url(&target_branch),
                );
            }
            None
        }
        Err(BrzError::UnexpectedHttpStatus { code, extra, .. }) => match code {
            502 => {
                return Err(PublishError::Failure {
                    description: if let Some(extra) = extra {
                        format!("Bad gateway: {}", extra)
                    } else {
                        "Bad gateway.".to_string()
                    },
                    code: "bad-gateway".to_string(),
                });
            }
            429 => {
                return Err(PublishError::Failure {
                    description: if let Some(extra) = extra {
                        format!("Too many requests: {}", extra)
                    } else {
                        "Too many requests.".to_string()
                    },
                    code: "too-many-requests".to_string(),
                });
            }
            _ => {
                return Err(PublishError::Failure {
                    description: format!("HTTP error: {}", code),
                    code: format!("http-{}", code),
                });
            }
        },
        Err(e) => {
            return Err(PublishError::Failure {
                description: format!("Forge lookup failed: {}", e),
                code: "unexpected-error".to_string(),
            });
        }
        Ok(forge) => Some(forge),
    };

    let (resume_branch, _overwrite, existing_proposal) = if let Some(forge) = forge.as_ref() {
        if let Some(existing_mp_url) = request.existing_mp_url.as_ref() {
            let existing_proposal = match forge.get_proposal_by_url(existing_mp_url) {
                Ok(proposal) => proposal,
                Err(BrzError::UnsupportedForge(..)) => {
                    return Err(PublishError::Failure {
                        description: format!("Forge unsupported: {}.", forge.base_url()),
                        code: "forge-mp-url-mismatch".to_string(),
                    });
                }
                Err(e) => {
                    return Err(PublishError::Failure {
                        description: format!("Unable to retrieve merge proposal: {}", e),
                        code: "merge-proposal-retrieval-failed".to_string(),
                    });
                }
            };
            let source_branch_url = match existing_proposal.get_source_branch_url() {
                Ok(Some(url)) => url,
                Ok(None) => {
                    return Err(PublishError::Failure {
                        description: "Merge proposal has no source branch URL".to_string(),
                        code: "merge-proposal-no-source-url".to_string(),
                    });
                }
                Err(e) => {
                    return Err(PublishError::Failure {
                        description: format!("Unable to get source branch URL: {}", e),
                        code: "merge-proposal-source-url-failed".to_string(),
                    });
                }
            };
            let resume_branch =
                match open_branch(&source_branch_url, possible_transports.as_mut(), None, None) {
                    Ok(branch) => branch,
                    Err(BranchOpenError::RateLimited { description, .. }) => {
                        return Err(PublishError::Failure {
                            description: format!("Resume branch rate limited: {}", description),
                            code: "resume-branch-rate-limited".to_string(),
                        });
                    }
                    Err(BranchOpenError::TemporarilyUnavailable { description, .. }) => {
                        return Err(PublishError::Failure {
                            description: format!(
                                "Resume branch temporarily unavailable: {}",
                                description
                            ),
                            code: "resume-branch-temporarily-unavailable".to_string(),
                        });
                    }
                    Err(BranchOpenError::Unavailable { description, .. }) => {
                        return Err(PublishError::Failure {
                            description: format!("Resume branch unavailable: {}", description),
                            code: "resume-branch-unavailable".to_string(),
                        });
                    }
                    Err(BranchOpenError::Missing { description, .. }) => {
                        return Err(PublishError::Failure {
                            description: format!("Resume branch missing: {}", description),
                            code: "resume-branch-missing".to_string(),
                        });
                    }
                    Err(e) => {
                        return Err(PublishError::Failure {
                            description: e.to_string(),
                            code: "unexpected-error".to_string(),
                        });
                    }
                };
            (Some(resume_branch), Some(true), Some(existing_proposal))
        } else {
            match silver_platter::publish::find_existing_proposed(
                &target_branch,
                forge,
                &request.derived_branch_name,
                false,
                None,
                None,
            ) {
                Ok((branch, overwrite, existing_proposals)) => {
                    if let Some(mut existing_proposals) = existing_proposals {
                        if existing_proposals.is_empty() {
                            (branch, overwrite, None)
                        } else {
                            if existing_proposals.len() > 1 {
                                log::warn!(
                                    "Multiple existing proposals: {:?}. Using {:?}",
                                    existing_proposals,
                                    existing_proposals[0],
                                );
                            }
                            (branch, overwrite, Some(existing_proposals.remove(0)))
                        }
                    } else {
                        (branch, overwrite, None)
                    }
                }
                Err(BrzError::NoSuchProject(project)) => {
                    if ![Mode::Push, Mode::BuildOnly].contains(&request.mode) {
                        return Err(PublishError::Failure {
                            description: format!("Project {} not found.", project),
                            code: "project-not-found".to_string(),
                        });
                    }
                    (None, Some(false), None)
                }
                Err(BrzError::ForgeLoginRequired) => {
                    return Err(PublishError::Failure {
                        description: format!("Forge {} supported but no login known.", forge),
                        code: "hoster-no-login".to_string(),
                    });
                }
                Err(BrzError::PermissionDenied(_, e)) => {
                    return Err(PublishError::Failure {
                        description: if let Some(e) = e {
                            format!("Permission denied: {}", e)
                        } else {
                            "Permission denied.".to_string()
                        },
                        code: "permission-denied".to_string(),
                    });
                }
                Err(e) => {
                    return Err(PublishError::Failure {
                        description: e.to_string(),
                        code: "unexpected-error".to_string(),
                    });
                }
            }
        }
    } else {
        (None, None, None)
    };

    let debdiff = match crate::get_debdiff(
        &request.differ_url,
        request.unchanged_id.as_ref(),
        &request.log_id,
    ) {
        Ok(debdiff) => Some(debdiff),
        Err(crate::DebdiffError::Unavailable(e)) => {
            return Err(PublishError::Failure {
                description: format!("Unable to contact differ for build diff: {}", e),
                code: "differ-unreachable".to_string(),
            });
        }
        Err(crate::DebdiffError::MissingRun(missing_run_id)) => {
            if [Mode::Propose, Mode::AttemptPush].contains(&request.mode)
                && request.require_binary_diff
            {
                if missing_run_id == request.log_id {
                    return Err(PublishError::Failure {
                        description: format!(
                            "Build diff is not available. Run ({}) not yet published?",
                            request.log_id
                        ),
                        code: "missing-build-diff-self".to_string(),
                    });
                } else {
                    return Err(PublishError::Failure {
                        description: format!(
                            "Binary debdiff is not available. Control run ({}) not published?",
                            missing_run_id
                        ),
                        code: "missing-build-diff-control".to_string(),
                    });
                }
            }
            None
        }
        Err(crate::DebdiffError::NoUnchangedRun) => {
            // Expected for a codebase's first run: there's no earlier
            // build to diff against yet, not a run that failed to
            // publish. Only actually blocks publishing when a binary
            // diff is required.
            if [Mode::Propose, Mode::AttemptPush].contains(&request.mode)
                && request.require_binary_diff
            {
                return Err(PublishError::Failure {
                    description: "Binary debdiff is not available: no earlier run exists yet \
                             to compare against."
                        .to_string(),
                    code: "missing-build-diff-control".to_string(),
                });
            }
            None
        }
        Err(crate::DebdiffError::Http(e)) => {
            return Err(PublishError::Failure {
                description: format!("Error from differ for build diff: HTTP {}", e),
                code: "differ-http-error".to_string(),
            });
        }
    };

    let result = publish(
        template_env,
        &request.campaign,
        request.commit_message_template.as_deref(),
        request.title_template.as_deref(),
        &request.codemod_result,
        request.mode,
        &request.role,
        forge,
        target_branch,
        source_branch,
        &request.derived_branch_name,
        resume_branch,
        &request.log_id,
        existing_proposal,
        request.allow_create_proposal,
        debdiff,
        request.reviewers.clone(),
        request.tags.clone(),
        Some(&request.revision_id),
        request.extra_context.clone(),
        request.derived_owner.clone(),
        request.auto_merge,
    )?;

    if let Some(temp_sprout) = temp_sprout {
        std::mem::drop(temp_sprout);
    }

    Ok(result)
}

/// The template variables: the extra context, then the codemod result.
fn template_context(
    codemod_result: &serde_json::Value,
    extra_context: Option<&serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut context = serde_json::Map::new();
    if let Some(extra_context) = extra_context {
        let extra_obj = extra_context
            .as_object()
            .expect("extra context is an object");
        context.extend(extra_obj.clone());
    }
    match codemod_result {
        serde_json::Value::Object(codemod_obj) => context.extend(codemod_obj.clone()),
        serde_json::Value::Null => {}
        _ => log::warn!("Failed to merge codemod_result: not an object"),
    }
    context
}

fn debdiff_is_empty(debdiff: &str) -> Result<bool, minijinja::Error> {
    Ok(janitor::debdiff::debdiff_is_empty(debdiff))
}

fn markdownify_debdiff(debdiff: &str) -> Result<String, minijinja::Error> {
    Ok(janitor::debdiff::markdownify_debdiff(debdiff))
}

fn parseaddr(addr: &str) -> Result<Value, minijinja::Error> {
    let (name, email) = debian_changelog::parseaddr(addr);

    Ok(if let Some(name) = name {
        minijinja::Value::from_iter(vec![Value::from(name), Value::from(email)])
    } else {
        minijinja::Value::from_iter(vec![Value::from(()), Value::from(email)])
    })
}

/// Create the template environment used to render merge proposal texts.
pub fn load_template_env(path: &Path) -> Environment<'_> {
    let mut environment = Environment::new();
    environment.set_loader(minijinja::path_loader(path));
    environment.set_trim_blocks(true);
    environment.set_lstrip_blocks(true);

    environment.add_function("debdiff_is_empty", debdiff_is_empty);
    environment.add_function("markdownify_debdiff", markdownify_debdiff);
    environment.add_function("parseaddr", parseaddr);
    environment
}

/// Error rendering a merge proposal description.
#[derive(Debug)]
pub enum RenderDescriptionError {
    /// The campaign template could not be loaded.
    Template {
        /// Name of the template.
        name: String,
        /// Underlying template error.
        error: minijinja::Error,
    },
    /// The campaign template failed to render.
    Render(minijinja::Error),
}

impl std::fmt::Display for RenderDescriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderDescriptionError::Template { name, error } => {
                write!(f, "Template {} not found: {}", name, error)
            }
            RenderDescriptionError::Render(error) => {
                write!(f, "Template rendering failed: {}", error)
            }
        }
    }
}

impl std::error::Error for RenderDescriptionError {}

/// Render the merge proposal description for a run from the campaign template.
#[allow(clippy::too_many_arguments)]
pub fn render_proposal_description(
    template_env: &Environment,
    campaign: &Campaign,
    log_id: &RunId,
    role: &str,
    codemod_result: &serde_json::Value,
    extra_context: Option<&serde_json::Value>,
    debdiff: Option<&[u8]>,
    description_format: DescriptionFormat,
) -> Result<String, RenderDescriptionError> {
    let mut vs = serde_json::json!({
        "log_id":  log_id,
        "campaign": campaign,
        "role": role,
    });
    for (key, value) in template_context(codemod_result, extra_context) {
        vs[key] = value;
    }
    vs["codemod"] = codemod_result.clone();
    if let Some(debdiff) = debdiff {
        match std::str::from_utf8(debdiff) {
            Ok(debdiff_str) => {
                vs["debdiff"] = debdiff_str.into();
            }
            Err(e) => {
                log::warn!("Debdiff contains invalid UTF-8: {}", e);
                vs["debdiff"] = format!("(Binary diff - {} bytes)", debdiff.len()).into();
            }
        }
    }
    let template_name = if description_format == DescriptionFormat::Markdown {
        format!("{}.md", campaign)
    } else {
        format!("{}.txt", campaign)
    };
    let template = template_env.get_template(&template_name).map_err(|error| {
        RenderDescriptionError::Template {
            name: template_name.clone(),
            error,
        }
    })?;
    template.render(vs).map_err(RenderDescriptionError::Render)
}

// Render the description, falling back to a simple default on failure.
#[allow(clippy::too_many_arguments)]
fn proposal_description_or_default(
    template_env: &Environment,
    campaign: &Campaign,
    log_id: &RunId,
    role: &str,
    codemod_result: &serde_json::Value,
    extra_context: Option<&serde_json::Value>,
    debdiff: Option<&[u8]>,
    description_format: DescriptionFormat,
) -> String {
    match render_proposal_description(
        template_env,
        campaign,
        log_id,
        role,
        codemod_result,
        extra_context,
        debdiff,
        description_format,
    ) {
        Ok(rendered) => rendered,
        Err(e) => {
            log::warn!("{}, using default", e);
            format!("Changes for {} ({})", campaign, log_id)
        }
    }
}

/// Publish changes from a source branch to a target branch for the
/// given mode (propose, push, etc.), generating descriptions and commit
/// messages from the campaign templates.
pub fn publish(
    template_env: Environment,
    campaign: &Campaign,
    commit_message_template: Option<&str>,
    title_template: Option<&str>,
    codemod_result: &serde_json::Value,
    mode: Mode,
    role: &str,
    forge: Option<Forge>,
    target_branch: GenericBranch,
    source_branch: GenericBranch,
    derived_branch_name: &str,
    resume_branch: Option<GenericBranch>,
    log_id: &RunId,
    existing_proposal: Option<MergeProposal>,
    allow_create_proposal: bool,
    debdiff: Option<Vec<u8>>,
    reviewers: Option<Vec<String>>,
    result_tags: Option<HashMap<String, RevisionId>>,
    stop_revision: Option<&RevisionId>,
    extra_context: Option<serde_json::Value>,
    derived_owner: Option<String>,
    auto_merge: Option<bool>,
) -> Result<(PublishOneResult, String), PublishError> {
    let get_proposal_description = |description_format: DescriptionFormat,
                                    _existing_proposal: Option<&MergeProposal>|
     -> String {
        proposal_description_or_default(
            &template_env,
            campaign,
            log_id,
            role,
            codemod_result,
            extra_context.as_ref(),
            debdiff.as_deref(),
            description_format,
        )
    };

    let get_proposal_commit_message =
        |_existing_proposal: Option<&MergeProposal>| -> Option<String> {
            commit_message_template.and_then(|commit_message_template| {
                match template_env.render_named_str(
                    "commit_message",
                    commit_message_template,
                    template_context(codemod_result, extra_context.as_ref()),
                ) {
                    Ok(rendered) => Some(rendered),
                    Err(e) => {
                        log::warn!("Commit message template rendering failed: {}", e);
                        None
                    }
                }
            })
        };

    let get_proposal_title = |existing_proposal: Option<&MergeProposal>| -> Option<String> {
        if let Some(title_template) = title_template.as_ref() {
            match template_env.render_named_str(
                "title",
                title_template,
                template_context(codemod_result, extra_context.as_ref()),
            ) {
                Ok(rendered) => Some(rendered),
                Err(e) => {
                    log::warn!("Title template rendering failed: {}", e);
                    // Fall back to determining title from description
                    match determine_title(&get_proposal_description(
                        DescriptionFormat::Plain,
                        existing_proposal,
                    )) {
                        Ok(title) => Some(title),
                        Err(e) => {
                            log::warn!("Failed to determine fallback title: {}", e);
                            Some(format!("Changes for {}", campaign))
                        }
                    }
                }
            }
        } else {
            match determine_title(&get_proposal_description(
                DescriptionFormat::Plain,
                existing_proposal,
            )) {
                Ok(title) => Some(title),
                Err(e) => {
                    log::warn!("Failed to determine title: {}", e);
                    None
                }
            }
        }
    };

    let target_lock = target_branch.lock_read();
    let source_lock = source_branch.lock_read();

    match merge_conflicts(&target_branch, &source_branch, stop_revision) {
        Ok(true) => {
            return Err(PublishError::Failure {
                code: "merge-conflict".to_string(),
                description: "merge would conflict (upstream changes?)".to_string(),
            });
        }
        Ok(false) => {}
        Err(BrzError::NoSuchRevision(revision)) => {
            return Err(PublishError::Failure {
                description: format!("Revision missing: {}", revision),
                code: "revision-missing".to_string(),
            });
        }
        Err(e) => {
            return Err(PublishError::Failure {
                description: format!("Merge conflict check failed: {}", e),
                code: "merge-conflict-check-failed".to_string(),
            });
        }
    }

    let labels = if forge
        .as_ref()
        .map(|x| x.supports_merge_proposal_labels())
        .unwrap_or(false)
    {
        Some(vec![campaign.to_string()])
    } else {
        None
    };

    match publish_changes(
        &source_branch,
        &target_branch,
        resume_branch.as_ref(),
        mode.try_into().map_err(|_| PublishError::Failure {
            description: "Invalid publish mode".to_string(),
            code: "invalid-mode".to_string(),
        })?,
        derived_branch_name,
        get_proposal_description,
        Some(get_proposal_commit_message),
        Some(get_proposal_title),
        forge.as_ref(),
        Some(allow_create_proposal),
        labels,
        Some(true),
        existing_proposal,
        reviewers,
        result_tags,
        derived_owner.as_deref(),
        Some(true),
        stop_revision,
        auto_merge,
        None, // work_in_progress
    ) {
        Err(SvpPublishError::Other(BrzError::DivergedBranches)) => Err(PublishError::Failure {
            description: "Upstream branch has diverged from local changes.".to_string(),
            code: "diverged-branches".to_string(),
        }),
        Err(SvpPublishError::UnsupportedForge(_)) => Err(PublishError::Failure {
            description: format!(
                "Forge unsupported: {}",
                target_branch.repository().get_user_url()
            ),
            code: "hoster-unsupported".to_string(),
        }),
        Err(SvpPublishError::Other(BrzError::NoSuchProject(_))) => Err(PublishError::Failure {
            description: format!(
                "Project not found: {}",
                target_branch.repository().get_user_url()
            ),
            code: "project-not-found".to_string(),
        }),
        Err(SvpPublishError::Other(BrzError::ForkingDisabled(_))) => Err(PublishError::Failure {
            description: format!(
                "Forking disabled: {}",
                target_branch.repository().get_user_url()
            ),
            code: "forking-disabled".to_string(),
        }),
        Err(SvpPublishError::PermissionDenied) => Err(PublishError::Failure {
            description: "Permission denied.".to_string(),
            code: "permission-denied".to_string(),
        }),
        Err(SvpPublishError::Other(BrzError::MergeProposalExists(e, _))) => {
            Err(PublishError::Failure {
                description: e.to_string(),
                code: "merge-proposal-exists".to_string(),
            })
        }
        Err(SvpPublishError::Other(BrzError::GitLabConflict(..))) => Err(PublishError::Failure {
            description: "Conflict during GitLab operation. Reached repository limit?".to_string(),
            code: "gitlab-conflict".to_string(),
        }),
        Err(SvpPublishError::Other(BrzError::SourceNotDerivedFromTarget)) => {
            Err(PublishError::Failure {
                description: "The source repository is not a fork of the target repository."
                    .to_string(),
                code: "source-not-derived-from-target".to_string(),
            })
        }
        Err(SvpPublishError::Other(BrzError::ProjectCreationTimeout(project, timeout))) => {
            Err(PublishError::Failure {
                description: format!(
                    "Forking the project (to {}) timed out ({}s)",
                    project, timeout
                ),
                code: "project-creation-timeout".to_string(),
            })
        }
        Err(SvpPublishError::Other(BrzError::RemoteGitError(e))) => Err(PublishError::Failure {
            description: format!("Remote git error: {}", e),
            code: "remote-git-error".to_string(),
        }),
        Err(SvpPublishError::InsufficientChangesForNewProposal) => Err(PublishError::NothingToDo(
            "not enough changes for a new merge proposal".to_string(),
        )),
        Err(SvpPublishError::BranchOpenError(BranchOpenError::TemporarilyUnavailable {
            description,
            ..
        })) => Err(PublishError::Failure {
            description: format!("Branch temporarily unavailable: {}", description),
            code: "branch-temporarily-unavailable".to_string(),
        }),
        Err(SvpPublishError::BranchOpenError(BranchOpenError::Unavailable {
            description, ..
        })) => Err(PublishError::Failure {
            description: format!("Branch unavailable: {}", description),
            code: "branch-unavailable".to_string(),
        }),
        Err(SvpPublishError::EmptyMergeProposal) => Err(PublishError::Failure {
            code: "empty-merge-proposal".to_string(),
            description: "No changes to propose; changes made independently upstream?".to_string(),
        }),
        Ok(publish_result) => {
            std::mem::drop(target_lock);
            std::mem::drop(source_lock);
            Ok((
                PublishOneResult {
                    mode,
                    proposal: publish_result.proposal,
                    is_new: publish_result.is_new,
                    target_branch,
                    forge: publish_result.forge,
                },
                derived_branch_name.to_string(),
            ))
        }
        Err(e) => Err(PublishError::Failure {
            description: format!("Publish error: {}", e),
            code: "publish-error".to_string(),
        }),
    }
}

/// Result of a publish operation.
pub struct PublishOneResult {
    mode: Mode,
    proposal: Option<MergeProposal>,
    is_new: Option<bool>,
    target_branch: GenericBranch,
    forge: Option<Forge>,
}

impl From<(PublishOneResult, String)> for crate::PublishOneResult {
    fn from(publish_result: (PublishOneResult, String)) -> crate::PublishOneResult {
        let branch_name = publish_result.1;
        let publish_result = publish_result.0;
        crate::PublishOneResult {
            proposal_url: publish_result
                .proposal
                .as_ref()
                .and_then(|proposal| proposal.url().ok()),
            proposal_web_url: publish_result
                .proposal
                .as_ref()
                .and_then(|proposal| proposal.get_web_url().ok()),
            is_new: publish_result.proposal.and(publish_result.is_new),
            target_branch_url: publish_result.target_branch.get_user_url(),
            target_branch_web_url: publish_result
                .forge
                .and_then(|forge| forge.get_web_url(&publish_result.target_branch).ok()),
            branch_name,
            mode: publish_result.mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_drop_env() {
        let mut args = vec![
            "FOO=bar".to_string(),
            "BAZ=qux".to_string(),
            "actual".to_string(),
            "command".to_string(),
        ];
        drop_env(&mut args);
        assert_eq!(args, vec!["actual", "command"]);
    }

    #[test]
    fn test_drop_env_no_env_vars() {
        let mut args = vec!["actual".to_string(), "command".to_string()];
        let original = args.clone();
        drop_env(&mut args);
        assert_eq!(args, original);
    }

    #[test]
    fn test_drop_env_empty() {
        let mut args = vec![];
        drop_env(&mut args);
        assert!(args.is_empty());
    }

    #[test]
    fn test_drop_env_only_env_vars() {
        let mut args = vec!["FOO=bar".to_string(), "BAZ=qux".to_string()];
        drop_env(&mut args);
        assert!(args.is_empty());
    }

    #[test]
    fn test_drop_env_with_equals_in_arg() {
        let mut args = vec![
            "FOO=bar".to_string(),
            "command".to_string(),
            "--option=value".to_string(),
        ];
        drop_env(&mut args);
        assert_eq!(args, vec!["command", "--option=value"]);
    }

    #[test]
    fn test_template_context() {
        let context = template_context(
            &serde_json::json!({"fixed": 2, "value": "codemod"}),
            Some(&serde_json::json!({"codebase": "hello", "value": "extra"})),
        );
        assert_eq!(
            serde_json::Value::Object(context),
            serde_json::json!({"codebase": "hello", "fixed": 2, "value": "codemod"})
        );
        let context = template_context(
            &serde_json::Value::Null,
            Some(&serde_json::json!({"codebase": "hello"})),
        );
        assert_eq!(
            serde_json::Value::Object(context),
            serde_json::json!({"codebase": "hello"})
        );
        assert!(template_context(&serde_json::Value::Null, None).is_empty());
    }

    fn template_dir(templates: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in templates {
            std::fs::write(dir.path().join(name), contents).unwrap();
        }
        dir
    }

    fn render(
        env: &Environment,
        codemod_result: &serde_json::Value,
        extra_context: Option<&serde_json::Value>,
        debdiff: Option<&[u8]>,
        format: DescriptionFormat,
    ) -> Result<String, RenderDescriptionError> {
        render_proposal_description(
            env,
            &Campaign::new("lintian-fixes").unwrap(),
            &RunId::new("run-1").unwrap(),
            "main",
            codemod_result,
            extra_context,
            debdiff,
            format,
        )
    }

    #[test]
    fn test_render_proposal_description_markdown() {
        let dir = template_dir(&[(
            "lintian-fixes.md",
            "{{ campaign }}/{{ log_id }}/{{ role }}: {{ applied }} {{ codemod.applied }} {{ extra }}\n",
        )]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({"applied": 3}),
            Some(&serde_json::json!({"extra": "ctx"})),
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "lintian-fixes/run-1/main: 3 3 ctx");
    }

    #[test]
    fn test_render_proposal_description_plain() {
        let dir = template_dir(&[
            ("lintian-fixes.md", "markdown"),
            ("lintian-fixes.txt", "plain {{ log_id }}: {{ debdiff }}"),
        ]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            Some(b"some diff"),
            DescriptionFormat::Plain,
        )
        .unwrap();
        assert_eq!(rendered, "plain run-1: some diff");
    }

    #[test]
    fn test_render_proposal_description_codemod_overrides_extra_context() {
        let dir = template_dir(&[("lintian-fixes.md", "{{ value }}")]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({"value": "codemod"}),
            Some(&serde_json::json!({"value": "extra"})),
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "codemod");
    }

    #[test]
    fn test_render_proposal_description_template_functions() {
        let dir = template_dir(&[(
            "lintian-fixes.md",
            "{{ parseaddr('Joe Example <joe@example.com>')[1] }}{% if debdiff_is_empty('') %} empty{% endif %}",
        )]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "joe@example.com empty");
    }

    #[test]
    fn test_render_proposal_description_missing_template() {
        let dir = template_dir(&[("lintian-fixes.md", "markdown")]);
        let env = load_template_env(dir.path());
        let err = render(
            &env,
            &serde_json::json!({}),
            None,
            None,
            DescriptionFormat::Plain,
        )
        .unwrap_err();
        assert!(
            matches!(&err, RenderDescriptionError::Template { name, .. } if name == "lintian-fixes.txt")
        );
        assert_eq!(err.to_string(), "Template lintian-fixes.txt not found: template not found: template \"lintian-fixes.txt\" does not exist");
    }

    #[test]
    fn test_render_proposal_description_render_error() {
        let dir = template_dir(&[("lintian-fixes.md", "{{ missing.attribute.nested }}")]);
        let env = load_template_env(dir.path());
        let err = render(
            &env,
            &serde_json::json!({}),
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap_err();
        assert!(matches!(err, RenderDescriptionError::Render(_)));
        assert_eq!(
            err.to_string(),
            "Template rendering failed: undefined value (in lintian-fixes.md:1)"
        );
    }

    #[test]
    fn test_proposal_description_or_default() {
        let dir = template_dir(&[
            ("lintian-fixes.md", "rendered {{ log_id }}"),
            ("lintian-fixes.txt", "{{ missing.attribute.nested }}"),
        ]);
        let env = load_template_env(dir.path());
        let describe = |campaign: &str, format: DescriptionFormat| {
            proposal_description_or_default(
                &env,
                &Campaign::new(campaign).unwrap(),
                &RunId::new("run-1").unwrap(),
                "main",
                &serde_json::json!({}),
                None,
                None,
                format,
            )
        };
        assert_eq!(
            describe("lintian-fixes", DescriptionFormat::Markdown),
            "rendered run-1"
        );
        // Render failure falls back to the default.
        assert_eq!(
            describe("lintian-fixes", DescriptionFormat::Plain),
            "Changes for lintian-fixes (run-1)"
        );
        // Missing template falls back to the default.
        assert_eq!(
            describe("unknown", DescriptionFormat::Markdown),
            "Changes for unknown (run-1)"
        );
    }

    #[test]
    fn test_render_proposal_description_null_codemod_result() {
        let dir = template_dir(&[(
            "lintian-fixes.md",
            "{{ log_id }}{% if codemod is none %} none{% endif %}",
        )]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::Value::Null,
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "run-1 none");
    }

    #[test]
    fn test_render_proposal_description_binary_debdiff() {
        let dir = template_dir(&[("lintian-fixes.md", "{{ debdiff }}")]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            Some(&[0xff, 0xfe]),
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "(Binary diff - 2 bytes)");
    }

    #[test]
    fn test_template_env_trims_blocks() {
        // Block tags on their own lines show trim_blocks and lstrip_blocks.
        let dir = template_dir(&[(
            "lintian-fixes.md",
            "a\n    {% if true %}\nb\n    {% endif %}\nc\n",
        )]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "a\nb\nc");
    }

    #[test]
    fn test_template_env_does_not_escape_markdown() {
        let dir = template_dir(&[("lintian-fixes.md", "{{ value }}")]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({"value": "<a href='x'>&"}),
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "<a href='x'>&");
    }

    #[test]
    fn test_template_env_escapes_other_suffixes() {
        // render_proposal_description asks only for .md or .txt, so render directly.
        let dir = template_dir(&[("page.html", "{{ value }}")]);
        let env = load_template_env(dir.path());
        let rendered = env
            .get_template("page.html")
            .unwrap()
            .render(minijinja::context! { value => "<b>" })
            .unwrap();
        assert_eq!(rendered, "&lt;b&gt;");
    }

    #[test]
    fn test_templates_are_not_html_escaped() {
        let mut env = load_template_env(std::path::Path::new("."));
        let context = serde_json::json!({"value": "debian/upstream & <b>"});
        for name in ["title", "commit_message"] {
            let rendered = env.render_named_str(name, "{{ value }}", &context).unwrap();
            assert_eq!(rendered, "debian/upstream & <b>", "{}", name);
        }
        for name in ["lintian-fixes.md", "lintian-fixes.txt"] {
            env.add_template(name, "{{ value }}").unwrap();
            let rendered = env.get_template(name).unwrap().render(&context).unwrap();
            assert_eq!(rendered, "debian/upstream & <b>", "{}", name);
        }
    }

    #[test]
    fn test_template_env_registers_markdownify_debdiff() {
        let debdiff = "Files in second .changes but not in first\n-----------------------------------------\n-rw-r--r--  root/root   /usr/lib/somefile\n";
        let dir = template_dir(&[("lintian-fixes.md", "{{ markdownify_debdiff(debdiff) }}")]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            Some(debdiff.as_bytes()),
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "### Files in second .changes but not in first\n    -rw-r--r--  root/root   /usr/lib/somefile");
    }

    #[test]
    fn test_parseaddr_without_a_display_name() {
        // Without a display name the first element is none.
        let dir = template_dir(&[(
            "lintian-fixes.md",
            "{% if parseaddr('joe@example.com')[0] is none %}none{% endif %}{{ parseaddr('joe@example.com')[1] }}",
        )]);
        let env = load_template_env(dir.path());
        let rendered = render(
            &env,
            &serde_json::json!({}),
            None,
            None,
            DescriptionFormat::Markdown,
        )
        .unwrap();
        assert_eq!(rendered, "nonejoe@example.com");
    }
}
