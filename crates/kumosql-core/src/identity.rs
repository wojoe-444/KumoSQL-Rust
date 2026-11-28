use serde::{Deserialize, Serialize};

/// Canonical identity of a BigQuery table, view, routine, or Dataform model.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub project: Option<String>,
    pub dataset: Option<String>,
    pub name: String,
}

/// Resolution status of a table reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityResolution {
    pub raw: String,
    pub canonical_key: String,
    pub identity: NodeIdentity,
    pub ambiguous: bool,
    pub candidates: Vec<String>,
}

impl NodeIdentity {
    pub fn new(
        project: Option<impl Into<String>>,
        dataset: Option<impl Into<String>>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            project: project.map(Into::into).filter(|s| !s.is_empty()),
            dataset: dataset.map(Into::into).filter(|s| !s.is_empty()),
            name: name.into(),
        }
    }

    /// Canonical lowercase dot-separated key (`project.dataset.name`, `dataset.name`, or `name`).
    pub fn canonical_key(&self) -> String {
        let mut parts = Vec::with_capacity(3);
        if let Some(p) = &self.project {
            parts.push(p.to_ascii_lowercase());
        }
        if let Some(d) = &self.dataset {
            parts.push(d.to_ascii_lowercase());
        }
        parts.push(self.name.to_ascii_lowercase());
        parts.join(".")
    }

    /// Dataset-qualified key (`dataset.name` or `name`).
    pub fn short_key(&self) -> String {
        match &self.dataset {
            Some(d) => format!(
                "{}.{}",
                d.to_ascii_lowercase(),
                self.name.to_ascii_lowercase()
            ),
            None => self.name.to_ascii_lowercase(),
        }
    }
}

/// Normalize a BigQuery table reference (handles backticks, whitespace, project:dataset.table,
/// and optional default project/dataset).
pub fn normalize_table_reference(
    raw: &str,
    default_project: Option<&str>,
    default_dataset: Option<&str>,
) -> NodeIdentity {
    let trimmed = raw.trim().trim_matches('`').trim();
    // Handle legacy BigQuery `project:dataset.table` syntax.
    let normalized = trimmed.replace(':', ".");
    let parts: Vec<String> = normalized
        .split('.')
        .map(|p| p.trim().trim_matches('`').trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();

    match parts.as_slice() {
        [p, d, t] => NodeIdentity::new(Some(p.as_str()), Some(d.as_str()), t.as_str()),
        [d, t] => NodeIdentity::new(default_project, Some(d.as_str()), t.as_str()),
        [t] => NodeIdentity::new(default_project, default_dataset, t.as_str()),
        [] => NodeIdentity::new(default_project, default_dataset, ""),
        many => {
            let n = many.len();
            NodeIdentity::new(
                Some(many[..n - 2].join(".")),
                Some(many[n - 2].as_str()),
                many[n - 1].as_str(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_backticked_three_part_name() {
        let id = normalize_table_reference("`MyProj.MyDataset.MyTable`", None, None);
        assert_eq!(id.canonical_key(), "myproj.mydataset.mytable");
    }

    #[test]
    fn normalizes_legacy_colon_syntax() {
        let id = normalize_table_reference("proj:ds.tbl", None, None);
        assert_eq!(id.canonical_key(), "proj.ds.tbl");
    }

    #[test]
    fn applies_defaults_for_unqualified_table() {
        let id = normalize_table_reference("orders", Some("p"), Some("d"));
        assert_eq!(id.canonical_key(), "p.d.orders");
    }
}
