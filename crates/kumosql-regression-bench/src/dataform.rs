//! The Dataform family: public projects loaded from their folder, each file parsed, formatted and
//! reparsed, typed and rewritten, and the loader's actions compared with hand-written expectations
//! (kind, literal refs, config dependencies, output columns). Nothing is compiled or run.

use std::collections::BTreeSet;
use std::path::Path;

use kumosql_pipeline::loader::load_sqlx_project_with;
use kumosql_pipeline::{LineageLimits, LoadOptions, Pipeline};
use serde_json::Value as Json;

use crate::checks::{
    first_line, format_check, guard, parse_check, rewrite_structural_check, types_check,
    Provenance, Verdict,
};
use crate::manifest::{fixtures_dir, list_files};
use crate::report::{Evidence, Family, Outcome};
use crate::run::Sink;

fn expectations(project: &str) -> Result<Json, String> {
    let path = fixtures_dir().join("expectations/dataform.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let json: Json = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(json["projects"][project].clone())
}

/// Run one project folder. Without hand-written expectations (an extended run of a local project)
/// only the per-file checks run.
pub fn run(project: &str, dir: &Path, sink: &mut Sink) -> Result<(), String> {
    let expected = expectations(project)?;
    let group = format!("dataform:{project}");
    let split = crate::split::assign(&group);
    let files: Vec<String> = list_files(dir)
        .into_iter()
        .filter(|f| f.ends_with(".sqlx") && f.starts_with("definitions/"))
        .collect();
    let ids: Vec<String> = files
        .iter()
        .map(|f| format!("dataform:{project}/{f}"))
        .collect();
    let wanted: Vec<bool> = ids
        .iter()
        .map(|id| sink.wants(Family::Dataform, id, split))
        .collect();
    if !wanted.iter().any(|w| *w) {
        return Ok(());
    }
    // No time limits, so the counts do not depend on the machine or on KUMOSQL_LINEAGE_* settings.
    let options = LoadOptions {
        limits: Some(LineageLimits::unlimited()),
        ..LoadOptions::default()
    };
    let loaded = guard(|| load_sqlx_project_with(dir, &options));
    for ((file, id), wanted) in files.iter().zip(&ids).zip(wanted) {
        if !wanted {
            continue;
        }
        let text = std::fs::read_to_string(dir.join(file)).map_err(|e| format!("{file}: {e}"))?;
        let mut verdicts = Vec::new();
        let declaration = expected[file]["kind"].as_str() == Some("declaration")
            || text.contains("type: \"declaration\"")
            || text.contains("type: 'declaration'");
        if !declaration {
            verdicts.push(parse_check(&text, Provenance::GoogleSql));
            verdicts.push(format_check(&text, Provenance::GoogleSql));
            verdicts.push(types_check(&text, Provenance::GoogleSql));
            verdicts.push(rewrite_structural_check(&text));
        }
        match &loaded {
            Err(p) => verdicts.push(Verdict::new(
                "load",
                Evidence::Structural,
                Outcome::Crash,
                format!("loader panic: {}", first_line(p)),
            )),
            Ok(Err(e)) => verdicts.push(Verdict::new(
                "load",
                Evidence::Structural,
                Outcome::Unsupported,
                first_line(&e.to_string()),
            )),
            Ok(Ok(pipeline)) => {
                if let Some(e) = expected.get(file) {
                    verdicts.extend(graph_checks(pipeline, file, e));
                }
            }
        }
        sink.emit(Family::Dataform, id, split, verdicts);
    }
    Ok(())
}

fn last_segment(key: &str) -> String {
    key.rsplit('.').next().unwrap_or(key).to_ascii_lowercase()
}

/// Compare the loaded project with the hand-written expectation of one file.
fn graph_checks(p: &Pipeline, file: &str, e: &Json) -> Vec<Verdict> {
    let v = |check: &str, outcome, detail: String| {
        Verdict::new(check, Evidence::Structural, outcome, detail)
    };
    let mut out = Vec::new();
    if let Some(name) = e["declaration"].as_str() {
        let declared = p
            .sources
            .values()
            .any(|t| t.name.eq_ignore_ascii_case(name));
        out.push(if declared {
            v("kind", Outcome::Pass, "declaration".into())
        } else {
            v("kind", Outcome::Wrong, "declaration not loaded".into())
        });
        return out;
    }
    let Some((key, model)) = p
        .models
        .iter()
        .find(|(_, m)| m.path.as_deref() == Some(file))
    else {
        out.push(v("kind", Outcome::Wrong, "no action for the file".into()));
        return out;
    };
    let kind = serde_json::to_value(model.kind)
        .ok()
        .and_then(|k| k.as_str().map(str::to_string))
        .unwrap_or_default();
    if let Some(wanted) = e["kind"].as_str() {
        out.push(if kind == wanted {
            v("kind", Outcome::Pass, kind.clone())
        } else {
            v("kind", Outcome::Wrong, format!("{kind}, expected {wanted}"))
        });
    }
    if let Some(refs) = e["refs"].as_array() {
        let upstream: BTreeSet<String> = p
            .table_reads()
            .get(key)
            .map(|s| s.iter().map(|k| last_segment(k)).collect())
            .unwrap_or_default();
        let missing: Vec<&str> = refs
            .iter()
            .filter_map(Json::as_str)
            .filter(|r| !upstream.contains(&r.to_ascii_lowercase()))
            .collect();
        out.push(if missing.is_empty() {
            v("refs", Outcome::Pass, format!("{} refs", refs.len()))
        } else {
            v(
                "refs",
                Outcome::Wrong,
                format!(
                    "{} of {} literal refs not read: {}",
                    missing.len(),
                    refs.len(),
                    missing.join(", ")
                ),
            )
        });
    }
    if let Some(deps) = e["config_dependencies"].as_array() {
        let declared: BTreeSet<String> = model
            .dependencies
            .iter()
            .map(|t| t.name.to_ascii_lowercase())
            .collect();
        let missing = deps
            .iter()
            .filter_map(Json::as_str)
            .filter(|d| !declared.contains(&d.to_ascii_lowercase()))
            .count();
        out.push(if missing == 0 {
            v(
                "config_deps",
                Outcome::Pass,
                format!("{} dependencies", deps.len()),
            )
        } else {
            v(
                "config_deps",
                Outcome::Wrong,
                format!("{missing} of {} config dependencies missing", deps.len()),
            )
        });
    }
    if let Some(columns) = e["columns"].as_array() {
        let wanted: Vec<String> = columns
            .iter()
            .filter_map(|c| c.as_str().map(str::to_ascii_lowercase))
            .collect();
        let got: Vec<String> = p
            .output_columns(key)
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        out.push(if got == wanted {
            v("columns", Outcome::Pass, format!("{} columns", got.len()))
        } else if got.is_empty() || got.iter().any(|c| c == "*") {
            v(
                "columns",
                Outcome::Unsupported,
                format!(
                    "{} of {} columns known",
                    got.iter().filter(|c| *c != "*").count(),
                    wanted.len()
                ),
            )
        } else {
            let same_set = got.iter().collect::<BTreeSet<_>>() == wanted.iter().collect();
            v(
                "columns",
                Outcome::Wrong,
                if same_set {
                    "same columns in another order".into()
                } else {
                    format!("{} columns, expected {}", got.len(), wanted.len())
                },
            )
        });
    }
    out
}
