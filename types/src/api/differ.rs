//! API types for the differ service.

use crate::{CodebaseName, RunId};
use serde::{Deserialize, Serialize};

#[cfg(feature = "breezyshim")]
type RevisionId = breezyshim::RevisionId;
#[cfg(not(feature = "breezyshim"))]
type RevisionId = Vec<u8>;

/// A message published on the runner's `result` channel, consumed by
/// the differ's precache subscriber.
#[derive(Debug, Deserialize, Serialize)]
pub struct ResultMessage {
    /// Runner result code (e.g. `"success"`).
    pub code: String,
    /// ID of the run that produced the result.
    pub log_id: RunId,
    /// Revision ID of the resulting branch.
    pub revision: Option<RevisionId>,
    /// Revision ID of the base branch.
    pub main_branch_revision: Option<RevisionId>,
    /// Codebase name.
    pub codebase: CodebaseName,
}

impl super::PubSubMessage for ResultMessage {
    fn channel() -> &'static str {
        "result"
    }
}
