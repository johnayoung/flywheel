use serde::{Deserialize, Serialize};

pub const MAX_CHANGES: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseFrom {
    Given,
    Reflog,
    Upstream,
    RepoBranch,
}

impl BaseFrom {
    pub fn words(self) -> &'static str {
        match self {
            Self::Given => "as given",
            Self::Reflog => "from the branch's reflog (what it was created from)",
            Self::Upstream => "from the branch's upstream",
            Self::RepoBranch => "the repo's checked-out branch (nothing better was known)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: String,
    pub worktree: crate::git::WorktreeRef,
    pub base_from: BaseFrom,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub by: String,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeView {
    #[serde(flatten)]
    pub change: Change,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::git::RemovalCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
}
