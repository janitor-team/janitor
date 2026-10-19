//! Build configuration for campaigns.

use breezyshim::branch::GenericBranch;

/// Campaign settings needed to assemble a worker assignment.
#[derive(Debug, Clone)]
pub struct CampaignConfig {
    /// Debian build configuration.
    pub debian_build: Option<DebianBuildConfig>,
    /// Force-build flag from the campaign (proto `force_build`).
    /// Sent to the worker as `force-build` so a no-op codemod still
    /// produces a build artifact (used by the `control` campaign).
    pub force_build: bool,
    /// Whether the campaign is allowed to start from an empty tree
    /// when the codebase has no branch URL (proto `default_empty`).
    /// Emitted to the worker as `branch.default-empty` and used by
    /// assignment validation to decide whether a missing branch_url
    /// is fatal.
    pub default_empty: bool,
}

/// Debian build configuration.
///
/// Mirrors the protobuf `DebianBuild` message at the level of detail
/// the runner needs when assembling worker assignments. The earlier
/// version only carried `base_distribution` + `extra_build_distribution`;
/// without `build_command` (and the related fields) the worker's
/// `DebianBuildConfig.build_command` deserialised as `None` and the
/// build step short-circuited to a no-op -- meaning no `debian_build`
/// row, no .deb produced, and no debdiff for any per-run page.
#[derive(Debug, Clone)]
pub struct DebianBuildConfig {
    /// Base distribution for builds.
    pub base_distribution: String,
    /// Distribution to label the build with (Python convention:
    /// fall back to the campaign name when empty).
    pub build_distribution: Option<String>,
    /// Suffix to append to the version on build.
    pub build_suffix: Option<String>,
    /// sbuild-style invocation; `None` means defer to the
    /// distribution's `build_command`.
    pub build_command: Option<String>,
    /// Chroot to use; `None` means defer to the distribution's
    /// `chroot`.
    pub chroot: Option<String>,
    /// Extra build distributions.
    pub extra_build_distribution: Vec<String>,
}

impl CampaignConfig {
    /// The kind of build the worker runs for this campaign.
    pub fn builder_kind(&self) -> &'static str {
        if self.debian_build.is_some() {
            "debian"
        } else {
            "generic"
        }
    }

    /// Colocated branches the worker should fetch alongside `main_branch`,
    /// sorted so the assignment JSON is stable.
    pub fn additional_colocated_branches(
        &self,
        main_branch: &GenericBranch,
    ) -> Result<Vec<String>, breezyshim::error::Error> {
        if self.debian_build.is_none() {
            return Ok(vec![]);
        }
        let mut branches: Vec<String> =
            silver_platter::debian::pick_additional_colocated_branches(main_branch)?
                .into_keys()
                .collect();
        branches.sort();
        Ok(branches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn debian_config() -> CampaignConfig {
        CampaignConfig {
            debian_build: Some(DebianBuildConfig {
                base_distribution: "bullseye".to_string(),
                build_distribution: None,
                build_suffix: None,
                build_command: None,
                chroot: None,
                extra_build_distribution: vec![],
            }),
            force_build: false,
            default_empty: false,
        }
    }

    #[test]
    fn test_builder_kind() {
        let mut config = debian_config();
        assert_eq!(config.builder_kind(), "debian");
        config.debian_build = None;
        assert_eq!(config.builder_kind(), "generic");
    }

    #[test]
    fn test_additional_colocated_branches() {
        use breezyshim::branch::Branch;
        use breezyshim::workingtree::WorkingTree;

        let td = tempfile::tempdir().unwrap();
        let wt = breezyshim::controldir::create_standalone_workingtree(td.path(), "git").unwrap();
        let revid = wt
            .build_commit()
            .message("initial")
            .committer("Test <test@example.com>")
            .allow_pointless(true)
            .commit()
            .unwrap();
        let controldir = wt.branch().controldir();
        for name in ["upstream", "pristine-tar", "unrelated"] {
            controldir
                .create_branch(Some(name))
                .unwrap()
                .generate_revision_history(&revid)
                .unwrap();
        }
        let main_branch =
            silver_platter::vcs::open_branch(&wt.branch().get_user_url(), None, None, None)
                .unwrap();

        let config = debian_config();
        assert_eq!(
            config.additional_colocated_branches(&main_branch).unwrap(),
            vec!["pristine-tar", "upstream"]
        );
        let generic = CampaignConfig {
            debian_build: None,
            ..config
        };
        assert_eq!(
            generic.additional_colocated_branches(&main_branch).unwrap(),
            Vec::<String>::new()
        );
    }
}
