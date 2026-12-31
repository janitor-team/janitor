//! Publisher for a single branch.
//!
//! Runs blocking VCS, forge, and diff operations for the publish service.

use crate::Mode;
use crate::PublishError;
use breezyshim::branch::{Branch, GenericBranch};
use breezyshim::error::Error as BrzError;
use breezyshim::forge::{determine_title, get_forge_by_hostname, Forge, MergeProposal};
use breezyshim::repository::Repository;
use breezyshim::transport::Transport;
use breezyshim::RevisionId;
use janitor_types::{Campaign, RunId};
use minijinja::{Environment, Value};
use serde::Serialize;
use silver_platter::publish::{publish_changes, DescriptionFormat, Error as SvpPublishError};
use silver_platter::utils::merge_conflicts;
use silver_platter::vcs::{full_branch_url, open_branch, BranchOpenError};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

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

fn load_template_env(path: &Path) -> Environment<'static> {
    let mut environment = Environment::new();
    environment.set_loader(minijinja::path_loader(path));
    environment.set_trim_blocks(true);
    environment.set_lstrip_blocks(true);

    environment.add_function("debdiff_is_empty", debdiff_is_empty);
    environment.add_function("markdownify_debdiff", markdownify_debdiff);
    environment.add_function("parseaddr", parseaddr);
    environment
}

/// Load the proposal templates, by default those installed next to the binary.
pub(crate) fn proposal_template_env(
    template_env_path: Option<&Path>,
    external_url: Option<&url::Url>,
) -> Result<Environment<'static>, PublishError> {
    let templates_dir = match template_env_path {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe()
            .map_err(|e| PublishError::Failure {
                code: "publisher-invalid-response".to_string(),
                description: format!("Failed to locate proposal templates: {e}"),
            })?
            .with_file_name("proposal-templates"),
    };
    let mut template_env = load_template_env(&templates_dir);
    template_env.add_global(
        "external_url",
        external_url.map(|url| url.as_str().trim_end_matches('/').to_string()),
    );
    Ok(template_env)
}

/// Run the blocking publish operation off the async executor.
pub(crate) async fn run_publish_task(
    template_env_path: Option<PathBuf>,
    request: crate::PublishOneRequest,
) -> Result<crate::PublishOneResult, PublishError> {
    tokio::task::spawn_blocking(move || {
        let template_env =
            proposal_template_env(template_env_path.as_deref(), request.external_url.as_ref())?;

        publish_one(template_env, &request, &mut Some(Vec::new()))
            .map(Into::into)
            .map_err(|error| match error {
                // Callers record "nothing-to-do" as a publish outcome.
                PublishError::NothingToDo(description) => PublishError::Failure {
                    code: "nothing-to-do".to_string(),
                    description,
                },
                error => error,
            })
    })
    .await
    .map_err(|e| PublishError::Failure {
        code: "publisher-invalid-response".to_string(),
        description: e.to_string(),
    })?
}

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
                Err(BrzError::MergeRequestsDisabled(project)) => {
                    return Err(PublishError::Failure {
                        description: format!("Merge requests are disabled for {}.", project),
                        code: "merge-requests-disabled".to_string(),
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

    let require_binary_diff =
        [Mode::Propose, Mode::AttemptPush].contains(&request.mode) && request.require_binary_diff;
    let debdiff = match crate::get_debdiff(
        &request.differ_url,
        request.unchanged_id.as_ref(),
        &request.log_id,
    ) {
        Ok(debdiff) => Some(debdiff),
        Err(crate::DebdiffError::MissingRun(_) | crate::DebdiffError::NoUnchangedRun)
            if !require_binary_diff =>
        {
            None
        }
        Err(e) => return Err(e.into_publish_error(&request.log_id)),
    };

    let result = publish(
        template_env,
        &request.campaign,
        request.commit_message_template.as_deref(),
        request.title_template.as_deref(),
        &request.labels,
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

/// The labels of a merge proposal: the campaign name, then the configured ones.
fn proposal_labels(campaign: &Campaign, configured: &[String]) -> Vec<String> {
    let mut labels = vec![campaign.to_string()];
    for label in configured {
        if !labels.contains(label) {
            labels.push(label.clone());
        }
    }
    labels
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

/// Renders the texts of a merge proposal from the campaign templates.
pub(crate) struct ProposalRenderer<'a> {
    pub(crate) template_env: Environment<'a>,
    pub(crate) campaign: &'a Campaign,
    pub(crate) role: &'a str,
    pub(crate) log_id: &'a RunId,
    pub(crate) codemod_result: &'a serde_json::Value,
    pub(crate) extra_context: Option<&'a serde_json::Value>,
    pub(crate) commit_message_template: Option<&'a str>,
    pub(crate) title_template: Option<&'a str>,
    pub(crate) debdiff: Option<Vec<u8>>,
}

#[derive(Serialize)]
struct DescriptionContext<'a> {
    log_id: &'a RunId,
    campaign: &'a Campaign,
    role: &'a str,
    #[serde(flatten)]
    context: serde_json::Map<String, serde_json::Value>,
    codemod: &'a serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    debdiff: Option<Cow<'a, str>>,
}

impl ProposalRenderer<'_> {
    pub(crate) fn description(&self, description_format: DescriptionFormat) -> String {
        let debdiff = self
            .debdiff
            .as_deref()
            .map(|debdiff| match std::str::from_utf8(debdiff) {
                Ok(debdiff_str) => Cow::Borrowed(debdiff_str),
                Err(e) => {
                    log::warn!("Debdiff contains invalid UTF-8: {}", e);
                    Cow::Owned(format!("(Binary diff - {} bytes)", debdiff.len()))
                }
            });
        let vs = DescriptionContext {
            log_id: self.log_id,
            campaign: self.campaign,
            role: self.role,
            context: template_context(self.codemod_result, self.extra_context),
            codemod: self.codemod_result,
            debdiff,
        };
        let template_name = if description_format == DescriptionFormat::Markdown {
            format!("{}.md", self.campaign)
        } else {
            format!("{}.txt", self.campaign)
        };
        let template = match self.template_env.get_template(&template_name) {
            Ok(template) => template,
            Err(e) => {
                log::warn!("Template {} not found: {}, using default", template_name, e);
                // Return a simple default description
                return format!("Changes for {} ({})", self.campaign, self.log_id);
            }
        };
        match template.render(vs) {
            Ok(rendered) => rendered,
            Err(e) => {
                log::warn!("Template rendering failed: {}, using default", e);
                format!("Changes for {} ({})", self.campaign, self.log_id)
            }
        }
    }

    fn commit_message(&self) -> Option<String> {
        self.commit_message_template
            .and_then(|commit_message_template| {
                match self.template_env.render_named_str(
                    "commit_message",
                    commit_message_template,
                    template_context(self.codemod_result, self.extra_context),
                ) {
                    Ok(rendered) => Some(rendered),
                    Err(e) => {
                        log::warn!("Commit message template rendering failed: {}", e);
                        None
                    }
                }
            })
    }

    /// Render the configured title template, if any.
    pub(crate) fn render_title_template(&self) -> Option<String> {
        self.title_template.and_then(|title_template| {
            match self.template_env.render_named_str(
                "title",
                title_template,
                template_context(self.codemod_result, self.extra_context),
            ) {
                Ok(rendered) => Some(rendered),
                Err(e) => {
                    log::warn!("Title template rendering failed: {}", e);
                    None
                }
            }
        })
    }

    /// Determine the title from the plain text description, falling back to a
    /// generic title if a title template was configured but failed to render.
    pub(crate) fn title_from_description(&self) -> Option<String> {
        match determine_title(&self.description(DescriptionFormat::Plain)) {
            Ok(title) => Some(title),
            Err(e) => {
                if self.title_template.is_some() {
                    log::warn!("Failed to determine fallback title: {}", e);
                    Some(format!("Changes for {}", self.campaign))
                } else {
                    log::warn!("Failed to determine title: {}", e);
                    None
                }
            }
        }
    }

    /// The proposal title, or None if it can't be determined from the plain
    /// text description.
    pub(crate) fn title(&self) -> Option<String> {
        self.render_title_template()
            .or_else(|| self.title_from_description())
    }
}

/// The description format of the forge hosting `target_branch_url`.
pub(crate) fn forge_description_format(
    target_branch_url: &url::Url,
) -> Result<DescriptionFormat, PublishError> {
    let unsupported = |hostname: &str| PublishError::Failure {
        code: "hoster-unsupported".to_string(),
        description: format!("Forge unsupported: {}.", hostname),
    };
    let hostname = target_branch_url
        .host_str()
        .ok_or_else(|| unsupported("unknown"))?;
    let forge = get_forge_by_hostname(hostname).map_err(|e| match e {
        BrzError::UnsupportedForge(..) => unsupported(hostname),
        BrzError::ForgeLoginRequired => PublishError::Failure {
            code: "hoster-no-login".to_string(),
            description: format!("Forge {} supported but no login known.", hostname),
        },
        e => PublishError::Failure {
            code: "unexpected-error".to_string(),
            description: format!("Forge lookup failed: {}", e),
        },
    })?;
    forge
        .merge_proposal_description_format()
        .parse()
        .map_err(|description| PublishError::Failure {
            code: "unsupported-description-format".to_string(),
            description,
        })
}

/// Publish changes from a source branch to a target branch for the
/// given mode (propose, push, etc.), generating descriptions and commit
/// messages from the campaign templates.
pub fn publish(
    template_env: Environment,
    campaign: &Campaign,
    commit_message_template: Option<&str>,
    title_template: Option<&str>,
    labels: &[String],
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
    let renderer = ProposalRenderer {
        template_env,
        campaign,
        role,
        log_id,
        codemod_result,
        extra_context: extra_context.as_ref(),
        commit_message_template,
        title_template,
        debdiff,
    };

    let target_lock = target_branch.lock_read();
    let source_lock = source_branch.lock_write();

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
    std::mem::drop(target_lock);

    let labels = if forge
        .as_ref()
        .map(|x| x.supports_merge_proposal_labels())
        .unwrap_or(false)
    {
        Some(proposal_labels(campaign, labels))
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
        |description_format, _: Option<&MergeProposal>| renderer.description(description_format),
        Some(|_: Option<&MergeProposal>| renderer.commit_message()),
        Some(|_: Option<&MergeProposal>| renderer.title()),
        forge.as_ref(),
        Some(allow_create_proposal),
        labels,
        Some(true),
        existing_proposal,
        reviewers,
        result_tags.map(|tags| {
            tags.into_iter()
                .map(|(name, rev)| (name, Some(rev)))
                .collect()
        }),
        derived_owner.as_deref(),
        Some(true),
        stop_revision,
        auto_merge,
        None, // work_in_progress
    ) {
        Err(SvpPublishError::DivergedBranches()) => Err(PublishError::Failure {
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
        Err(SvpPublishError::Other(BrzError::MergeRequestsDisabled(project))) => {
            Err(PublishError::Failure {
                description: format!("Merge requests are disabled for {}.", project),
                code: "merge-requests-disabled".to_string(),
            })
        }
        Err(SvpPublishError::PermissionDenied(reason)) => Err(PublishError::Failure {
            description: reason.unwrap_or_else(|| "Permission denied.".to_string()),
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
    fn test_templates_are_not_html_escaped() {
        let mut env = load_template_env(Path::new("."));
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

    #[test]
    fn test_proposal_labels() {
        let campaign = Campaign::new("lintian-fixes").unwrap();
        let configured = ["automated", "lintian-fixes"].map(String::from);
        assert_eq!(proposal_labels(&campaign, &[]), vec!["lintian-fixes"]);
        assert_eq!(
            proposal_labels(&campaign, &configured),
            vec!["lintian-fixes", "automated"]
        );
    }

    #[test]
    fn test_proposal_renderer_description() {
        let campaign = Campaign::new("lintian-fixes").unwrap();
        let log_id = RunId::new("run-1").unwrap();
        let codemod_result = serde_json::json!({"tag": "some-tag", "codemod": "ignored"});
        let extra_context = serde_json::json!({"codebase": "hello", "tag": "extra"});

        let render = |debdiff: Option<Vec<u8>>| {
            let mut template_env = load_template_env(Path::new("."));
            template_env
                .add_template(
                    "lintian-fixes.md",
                    "{{ campaign }}/{{ log_id }}/{{ role }}/{{ codebase }}/{{ tag }}/{{ codemod.tag }}/{% if debdiff is defined %}{{ debdiff }}{% else %}none{% endif %}",
                )
                .unwrap();
            let renderer = ProposalRenderer {
                template_env,
                campaign: &campaign,
                role: "main",
                log_id: &log_id,
                codemod_result: &codemod_result,
                extra_context: Some(&extra_context),
                commit_message_template: None,
                title_template: None,
                debdiff,
            };
            renderer.description(DescriptionFormat::Markdown)
        };

        assert_eq!(
            render(None),
            "lintian-fixes/run-1/main/hello/some-tag/some-tag/none"
        );
        assert_eq!(
            render(Some(b"diff output".to_vec())),
            "lintian-fixes/run-1/main/hello/some-tag/some-tag/diff output"
        );
        assert_eq!(
            render(Some(vec![0xff, 0xfe])),
            "lintian-fixes/run-1/main/hello/some-tag/some-tag/(Binary diff - 2 bytes)"
        );
    }
}
