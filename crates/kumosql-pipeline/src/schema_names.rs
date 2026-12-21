//! How a table reference names a table of [`Pipeline::source_schema`] that is neither a model nor
//! a declared source. A schema snapshot and the SQL may differ by the project: one writes
//! `raw.orders`, the other `proj.raw.orders`.

use std::collections::HashMap;

use crate::pipeline::{split_reference, Pipeline};

/// The schema's table names by lower-case spelling. `None` marks a spelling two tables share.
#[derive(Debug, Default)]
pub(crate) struct SchemaNames {
    exact: HashMap<String, Option<String>>,
    /// `dataset.table` of the three-part names.
    short: HashMap<String, Option<String>>,
}

fn note(map: &mut HashMap<String, Option<String>>, spelling: String, key: &str) {
    map.entry(spelling)
        .and_modify(|found| {
            if found.as_deref() != Some(key) {
                *found = None;
            }
        })
        .or_insert_with(|| Some(key.to_string()));
}

impl SchemaNames {
    pub(crate) fn new<'a>(keys: impl Iterator<Item = &'a String>) -> Self {
        let mut names = SchemaNames::default();
        for key in keys {
            let parts = split_reference(key);
            note(&mut names.exact, parts.join(".").to_lowercase(), key);
            if parts.len() == 3 {
                note(&mut names.short, parts[1..].join(".").to_lowercase(), key);
            }
        }
        names
    }
}

/// A table of the schema a reference names.
pub(crate) struct SchemaTable<'a> {
    /// The fuller of the reference (with the project defaults) and the schema's spelling.
    pub(crate) name: String,
    /// The key in [`Pipeline::source_schema`].
    pub(crate) key: &'a str,
}

/// Whether two names are one table: equal once the default project and dataset are filled in,
/// or differing only in that one of them leaves out the project.
pub(crate) fn same_table(pipeline: &Pipeline, a: &str, b: &str) -> bool {
    let qualified = |name: &str| {
        let mut parts = split_reference(&name.to_lowercase());
        if parts.len() == 1 && !pipeline.default_dataset.is_empty() {
            parts.insert(0, pipeline.default_dataset.to_lowercase());
        }
        if parts.len() == 2 && !pipeline.default_project.is_empty() {
            parts.insert(0, pipeline.default_project.to_lowercase());
        }
        parts
    };
    let (mut a, mut b) = (qualified(a), qualified(b));
    if a.len() < b.len() {
        std::mem::swap(&mut a, &mut b);
    }
    a == b || (a.len() == 3 && b.len() == 2 && a[1..] == b[..])
}

impl Pipeline {
    /// The schema table `reference` names, allowing for a missing project (the default project,
    /// when one is set). `None` when it names none or several.
    pub(crate) fn schema_table(&self, reference: &str) -> Option<SchemaTable<'_>> {
        if self.source_schema.is_empty() {
            return None;
        }
        let names = self
            .schema_names
            .get_or_init(|| SchemaNames::new(self.source_schema.keys()).into());
        let written = split_reference(reference);
        let mut parts = written.clone();
        if parts.len() == 1 && !self.default_dataset.is_empty() {
            parts.insert(0, self.default_dataset.clone());
        }
        if parts.len() == 2 && !self.default_project.is_empty() {
            parts.insert(0, self.default_project.clone());
        }
        let full = parts.join(".");
        let table = |name: String, key: &String| {
            let (key, _) = self.source_schema.get_key_value(key)?;
            Some(SchemaTable { name, key })
        };
        if let Some(found) = names.exact.get(&full.to_lowercase()) {
            return table(full, found.as_ref()?);
        }
        let own_project = parts.len() == 3
            && (self.default_project.is_empty()
                || parts[0].eq_ignore_ascii_case(&self.default_project));
        if own_project {
            let found = names.exact.get(&parts[1..].join(".").to_lowercase())?;
            return table(full, found.as_ref()?);
        }
        if parts.len() == 2 {
            let found = names.short.get(&full.to_lowercase())?.as_ref()?;
            return table(found.clone(), found);
        }
        None
    }

    /// The schema's columns for a table, however its name spells the project.
    pub(crate) fn schema_columns(
        &self,
        table: &str,
    ) -> Option<&indexmap::IndexMap<String, String>> {
        self.source_schema.get(table).or_else(|| {
            let found = self.schema_table(table)?;
            self.source_schema.get(found.key)
        })
    }
}
