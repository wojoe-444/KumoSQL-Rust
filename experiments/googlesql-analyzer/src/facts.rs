//! The normalized facts both analyzers are reduced to.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectStage {
    Syntax,
    Analysis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    #[default]
    Accepted,
    Rejected {
        stage: RejectStage,
        message: String,
        /// 1-based line and column inside the case's SQL.
        location: Option<(u32, u32)>,
    },
}

impl Verdict {
    pub fn accepted(&self) -> bool {
        matches!(self, Verdict::Accepted)
    }

    pub fn stage(&self) -> Option<RejectStage> {
        match self {
            Verdict::Accepted => None,
            Verdict::Rejected { stage, .. } => Some(*stage),
        }
    }
}

/// A resolved function call: GoogleSQL's chosen signature, argument types after coercion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub name: String,
    pub args: Vec<String>,
    pub ret: String,
}

/// Everything compared for one case. `None` means the analyzer did not say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Facts {
    pub verdict: Verdict,
    /// Output columns: name (`None` when anonymous) and normalized type (`None` when unknown).
    pub columns: Option<Vec<(Option<String>, Option<String>)>>,
    /// Tables read, lower case.
    pub tables: Option<BTreeSet<String>>,
    /// Root columns read anywhere, `table.column`, lower case.
    pub columns_read: Option<BTreeSet<String>>,
    /// Per output column, the base columns its value is computed from.
    pub provenance: Option<Vec<BTreeSet<String>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<Call>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub casts: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub value_table: bool,
    /// KumoSQL only: named unknowns and BigQuery static-check findings, for triage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}
