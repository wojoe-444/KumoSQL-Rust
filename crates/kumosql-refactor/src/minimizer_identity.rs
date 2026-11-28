//! Names and statements for the table minimizer: what a table is called, and whether its text is one
//! query.
//!
//! * **A script is not a query.** Text with more than one statement is never read as its first
//!   SELECT ([`single_query`]); the minimizer keeps it as written and keeps every table it mentions.
//! * **Identity keeps its case.** BigQuery table and dataset names are case-sensitive by default, so
//!   `p.D.stage` and `p.d.stage` are two tables. Names that differ only by case are *ambiguous*
//!   ([`ambiguous`]); the minimizer keeps such tables, and the tables that read them, as written.
//! * **Internal names cannot collide with real ones.** Bare and two-part names live under a catalog
//!   that appears nowhere in the input ([`fresh_catalogs`]).

use std::collections::{BTreeMap, BTreeSet};

/// Dataset of the internal names that bare names get.
pub const BARE_DATASET: &str = "tables";

pub use crate::sqltools::single_query;

/// Two catalog names that occur in none of `texts`: one for bare names, one for two-part names.
pub fn fresh_catalogs<'a>(texts: impl IntoIterator<Item = &'a str>) -> (String, String) {
    let haystack = texts
        .into_iter()
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    let mut found = Vec::new();
    let mut index = 0;
    while found.len() < 2 {
        let name = if index == 0 {
            "kumo_min".to_string()
        } else {
            format!("kumo_min{index}")
        };
        if !haystack.contains(&name) {
            found.push(name);
        }
        index += 1;
    }
    (found[0].clone(), found[1].clone())
}

/// The three-part name the minimizer uses for a table the input spelled with `parts`.
pub fn internal_name(parts: &[String], catalogs: &(String, String)) -> Vec<String> {
    match parts.len() {
        1 => vec![
            catalogs.0.clone(),
            BARE_DATASET.to_string(),
            parts[0].clone(),
        ],
        2 => vec![catalogs.1.clone(), parts[0].clone(), parts[1].clone()],
        _ => parts.to_vec(),
    }
}

/// The names (parts) among `names` that equal another one when case is ignored.
pub fn ambiguous<'a>(names: impl IntoIterator<Item = &'a Vec<String>>) -> BTreeSet<Vec<String>> {
    let mut groups: BTreeMap<Vec<String>, BTreeSet<Vec<String>>> = BTreeMap::new();
    for parts in names {
        groups
            .entry(parts.iter().map(|p| p.to_lowercase()).collect())
            .or_default()
            .insert(parts.clone());
    }
    groups
        .into_values()
        .filter(|g| g.len() > 1)
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_apart() {
        let (bare, two) = fresh_catalogs(["SELECT * FROM kumo_min.t"]);
        assert_eq!(bare, "kumo_min1");
        assert_eq!(two, "kumo_min2");
        let catalogs = (bare, two);
        assert_eq!(
            internal_name(&["t".into()], &catalogs),
            vec!["kumo_min1", "tables", "t"]
        );
        assert_eq!(
            internal_name(&["d".into(), "t".into()], &catalogs),
            vec!["kumo_min2", "d", "t"]
        );
        let names = [
            vec!["p".to_string(), "D".into(), "s".into()],
            vec!["p".into(), "d".into(), "s".into()],
            vec!["x".into()],
        ];
        assert_eq!(ambiguous(names.iter()).len(), 2);
        assert!(single_query("SELECT 1; SELECT 2").is_none());
        assert!(single_query("SELECT 1 AS x").is_some());
    }
}
