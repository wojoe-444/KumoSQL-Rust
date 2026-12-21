//! Reading typed stand-in contracts (`kumosql/stand-in/v1`) for `reduce`, `verify`, `apply-plan`
//! and `plan-refactor` (`--stand-ins`, `stand_ins` and `semantic.contracts` in `kumosql.yaml`, and
//! the `stand_ins` of a plan's `replace_stand_in` step). The public entry is
//! [`crate::load_stand_in_contracts`].
//!
//! A path is a contract file (JSON or YAML) or a folder of them. A header-less equivalence file
//! (`version: 1` and a `contracts` list, see [`kumosql_contracts::contract_files`]) is read too,
//! each entry as one contract. A file that declares another `schema` (an FD contract, a
//! manifest, ...) or holds a header-less FD spec is skipped, so a shared contracts folder can be
//! named as it is; in a folder, a file that is not a kumosql document is skipped too. A named file
//! that is not a kumosql document, and a stand-in contract that does not validate, are input
//! errors that name the file and the field, never the file's text. Only the named files and the
//! direct entries of the named folders are read; nothing is written.
//!
//! A contract's `stand_in` or `canonical` written as a logical table name (a semantic layer's
//! source name) is replaced by the table it names: the logical names come from the run's
//! `semantic.logical_tables` of `kumosql.yaml`, or from the files a caller passes instead
//! ([`load_stand_ins_with_logical_tables`]). The table is then resolved in the project as any
//! contract table is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_contracts::contract_files::{document_shape, read_stand_in_document, DocumentShape};
use kumosql_contracts::stand_in::{StandInContract, STAND_IN_SCHEMA};
use serde_json::Value;

use crate::{display_name, CliError, ErrorKind};

/// The most contract files one folder may hold.
const MAX_FOLDER_FILES: usize = 1000;

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn is_contract_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("json" | "yaml" | "yml")
    )
}

/// The `schema` a document declares, when it is a JSON or YAML mapping that declares one.
fn declared_schema(name: &str, text: &str) -> Option<String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    let json = name.to_ascii_lowercase().ends_with(".json") || trimmed.starts_with('{');
    let value: Value = if json {
        serde_json::from_str(trimmed).ok()?
    } else {
        let yaml: serde_yaml::Value = serde_yaml::from_str(trimmed).ok()?;
        serde_json::to_value(yaml).ok()?
    };
    value
        .get("schema")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// One file: its contracts; none for a document of another schema (or, in a folder, a file
/// that is not a kumosql document).
fn read_file(path: &Path, in_folder: bool) -> Result<Vec<StandInContract>, CliError> {
    let name = display_name(path);
    let text = crate::reduce_keep::read_text(path, "stand-in contract")?;
    match document_shape(&name, &text) {
        DocumentShape::StandInEquivalences => {
            return read_stand_in_document(&name, &text)
                .map(|loaded| loaded.into_iter().map(|l| l.contract).collect())
                .map_err(|e| {
                    bad_input(format!(
                        "the stand-in contracts of {name} are not valid: {}",
                        e.to_string().chars().take(300).collect::<String>()
                    ))
                });
        }
        DocumentShape::FdSpec => return Ok(Vec::new()),
        _ => {}
    }
    Ok(read_v1_file(&name, &text, in_folder)?.into_iter().collect())
}

fn read_v1_file(
    name: &str,
    text: &str,
    in_folder: bool,
) -> Result<Option<StandInContract>, CliError> {
    match declared_schema(name, text) {
        Some(schema) if schema == STAND_IN_SCHEMA => StandInContract::from_str_auto(name, text)
            .map(Some)
            .map_err(|e| {
                bad_input(format!(
                    "the stand-in contract {name} is not valid: {}",
                    e.to_string().chars().take(300).collect::<String>()
                ))
            }),
        Some(_) => Ok(None),
        None if in_folder => Ok(None),
        None => Err(bad_input(format!(
            "{name} is not a {STAND_IN_SCHEMA} contract (a JSON or YAML document with a schema member) or an equivalence file (version and contracts)"
        ))),
    }
}

/// Read the stand-in contracts of `paths` (files or folders), in order, with the logical table
/// names of the run (`semantic.logical_tables`). The same id twice is read once when both are
/// identical and refused when they differ.
pub(crate) fn load_stand_ins(paths: &[PathBuf]) -> Result<Vec<StandInContract>, CliError> {
    load_stand_ins_with_logical_tables(paths, &[])
}

/// [`load_stand_ins`] with the logical table names of `logical_tables` (files or folders); when
/// it is empty, those of the run's `semantic.logical_tables`.
pub(crate) fn load_stand_ins_with_logical_tables(
    paths: &[PathBuf],
    logical_tables: &[PathBuf],
) -> Result<Vec<StandInContract>, CliError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let configured;
    let logical_tables = if logical_tables.is_empty() {
        configured = crate::project_scan::configured_semantic().logical_tables;
        &configured
    } else {
        logical_tables
    };
    let names = read_logical_tables(logical_tables)?;
    let mut out = Vec::new();
    for path in paths {
        let meta = crate::fs_paths::metadata(path).map_err(|_| {
            CliError::new(
                ErrorKind::NotFound,
                format!("the stand-in contracts {} do not exist", display_name(path)),
            )
        })?;
        if meta.is_dir() {
            let mut entries: Vec<PathBuf> = crate::fs_paths::read_dir(path)
                .map_err(|_| {
                    CliError::new(
                        ErrorKind::NotReadable,
                        format!("the folder {} could not be read", display_name(path)),
                    )
                })?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| crate::fs_paths::is_file(p) && is_contract_file(p))
                .collect();
            entries.sort();
            if entries.len() > MAX_FOLDER_FILES {
                return Err(bad_input(format!(
                    "the folder {} holds more than {MAX_FOLDER_FILES} contract files",
                    display_name(path)
                )));
            }
            for entry in entries {
                out.extend(read_file(&entry, true)?);
            }
        } else {
            out.extend(read_file(path, false)?);
        }
    }
    apply_logical_names(&mut out, &names);
    kumosql_refactor::project_reduction::merge_stand_in_contracts(out).map_err(|e| bad_input(e.0))
}

/// The logical table names of `paths` (files or folders of semantic source documents with
/// `source` and `table`, or mappings of name to table; `---` separates YAML documents), read
/// with [`kumosql_analysis::contract_tables::logical_names_from_documents`]. Documents of other
/// shapes are skipped.
pub(crate) fn read_logical_tables(paths: &[PathBuf]) -> Result<Vec<(String, String)>, CliError> {
    let mut documents = Vec::new();
    for file in crate::semantic_files(paths, "logical table")? {
        let text = crate::reduce_keep::read_text(&file, "logical table")?;
        let mut current: Vec<&str> = Vec::new();
        for line in text.lines() {
            if line.trim() == "---" {
                documents.push(current.join("\n"));
                current.clear();
            } else {
                current.push(line);
            }
        }
        documents.push(current.join("\n"));
    }
    documents.retain(|d| !d.trim().is_empty());
    Ok(kumosql_analysis::contract_tables::logical_names_from_documents(&documents))
}

fn clean_name(name: &str) -> String {
    name.replace('`', "").trim().to_owned()
}

/// Replace each contract table written as a logical name with the table it names (a stand-in
/// function keeps its name).
fn apply_logical_names(contracts: &mut [StandInContract], names: &[(String, String)]) {
    if names.is_empty() {
        return;
    }
    let map: BTreeMap<String, String> = names
        .iter()
        .map(|(name, table)| (clean_name(name).to_ascii_lowercase(), clean_name(table)))
        .collect();
    let table_of = |name: &str| map.get(&clean_name(name).to_ascii_lowercase()).cloned();
    for contract in contracts {
        if contract.stand_in_function.is_none() {
            if let Some(table) = table_of(&contract.stand_in) {
                contract.stand_in = table;
            }
        }
        if let Some(table) = table_of(&contract.canonical) {
            contract.canonical = table;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTRACT: &str = r#"{"schema": "kumosql/stand-in/v1", "id": "a", "stand_in": "s", "canonical": "c",
        "mode": "equivalent", "key_coverage": "exact", "keys": ["k"],
        "column_map": [{"stand_in": "x", "canonical": "y"}]}"#;

    #[test]
    fn folders_skip_other_documents_and_files_must_be_contracts() {
        let root = std::env::temp_dir().join(format!(
            "kumosql-stand-ins-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let dir = &root;
        std::fs::write(dir.join("a.json"), CONTRACT).unwrap();
        std::fs::write(
            dir.join("fd.yaml"),
            "schema: kumosql/fd-contract/v1\nid: other\n",
        )
        .unwrap();
        std::fs::write(dir.join("notes.yaml"), "just: text\n").unwrap();
        std::fs::write(dir.join("readme.md"), "# not read").unwrap();
        let loaded = load_stand_ins(std::slice::from_ref(dir)).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "a");
        // the same contract twice is read once
        let twice = load_stand_ins(&[dir.clone(), dir.join("a.json")]).unwrap();
        assert_eq!(twice.len(), 1);
        // a named file that is no kumosql document is an error; another schema is skipped
        let err = load_stand_ins(&[dir.join("notes.yaml")]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::BadInput);
        assert!(load_stand_ins(&[dir.join("fd.yaml")]).unwrap().is_empty());
        // an invalid stand-in contract names the field, not the text
        std::fs::write(
            dir.join("bad.json"),
            CONTRACT.replace("\"exact\"", "\"subset\""),
        )
        .unwrap();
        let err = load_stand_ins(&[dir.join("bad.json")]).unwrap_err();
        assert!(err.message.contains("key_coverage"), "{}", err.message);
        let missing = load_stand_ins(&[dir.join("nope.json")]).unwrap_err();
        assert_eq!(missing.kind, ErrorKind::NotFound);
    }

    #[test]
    fn equivalence_files_are_read_and_fd_specs_skipped() {
        let root = std::env::temp_dir().join(format!(
            "kumosql-equivalences-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        std::fs::write(
            root.join("equivalences.yaml"),
            "version: 1\ncontracts:\n  - id: summary\n    stand_in: rpt.summary\n    canonical: core.items\n    mode: equivalent\n    keys: [item_id]\n    column_map: {item_id: item_id, label: name}\n    rationale: same rows\n",
        )
        .unwrap();
        std::fs::write(
            root.join("fd.yaml"),
            "version: 1\nid: f\nkind: entity\nsource: core.items\ndeterminant: [item_id]\ndependent: [name]\n",
        )
        .unwrap();
        let loaded = load_stand_ins(std::slice::from_ref(&root)).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "summary");
        assert_eq!(loaded[0].column_map[0].canonical, "name");
        // named directly, the equivalence file reads the same; the FD spec holds no stand-in
        assert_eq!(
            load_stand_ins(&[root.join("equivalences.yaml")]).unwrap(),
            loaded
        );
        assert!(load_stand_ins(&[root.join("fd.yaml")]).unwrap().is_empty());
        // an invalid entry names its index and field
        std::fs::write(
            root.join("equivalences.yaml"),
            "version: 1\ncontracts:\n  - id: summary\n    stand_in: rpt.summary\n    canonical: core.items\n    mode: same\n    keys: [item_id]\n    column_map: {label: name}\n    rationale: r\n",
        )
        .unwrap();
        let err = load_stand_ins(&[root.join("equivalences.yaml")]).unwrap_err();
        assert!(err.message.contains("contracts[0].mode"), "{}", err.message);
    }
}
