//! The BigQuery SQL family: plain `.sql` files from public projects (not Dataform), each parsed,
//! formatted and reparsed, typed and rewritten, and read as a one-file pipeline whose view, source and
//! output columns are compared with expectations transcribed from the file.

use std::path::Path;

use kumosql_pipeline::Pipeline;
use serde_json::Value as Json;

use crate::checks::{
    first_line, format_check, guard, parse_check, rewrite_structural_check, types_check,
    Provenance, Verdict,
};
use crate::manifest::{fixtures_dir, list_files};
use crate::report::{Evidence, Family, Outcome};
use crate::run::Sink;

/// Run every `.sql` file of `dir`.
pub fn run(source: &str, dir: &Path, sink: &mut Sink) -> Result<(), String> {
    let path = fixtures_dir().join("expectations/bigquery-sql.json");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let expectations: Json =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    for file in list_files(dir).into_iter().filter(|f| f.ends_with(".sql")) {
        let id = format!("bigquery_sql:{source}/{file}");
        let split = crate::split::assign(&id);
        if !sink.wants(Family::BigquerySql, &id, split) {
            continue;
        }
        let sql = std::fs::read_to_string(dir.join(&file)).map_err(|e| format!("{file}: {e}"))?;
        let mut verdicts = vec![
            parse_check(&sql, Provenance::GoogleSql),
            format_check(&sql, Provenance::GoogleSql),
            types_check(&sql, Provenance::GoogleSql),
            rewrite_structural_check(&sql),
        ];
        if let Some(e) = expectations["files"].get(&file) {
            verdicts.extend(pipeline_checks(&sql, e));
        }
        sink.emit(Family::BigquerySql, &id, split, verdicts);
    }
    Ok(())
}

fn pipeline_checks(sql: &str, e: &Json) -> Vec<Verdict> {
    let v = |check: &str, outcome, detail: String| {
        Verdict::new(check, Evidence::Structural, outcome, detail)
    };
    let pipeline = match guard(|| Pipeline::from_sql(sql)) {
        Ok(p) => p,
        Err(panic) => {
            return vec![v(
                "load",
                Outcome::Crash,
                format!("loader panic: {}", first_line(&panic)),
            )]
        }
    };
    let view = e["view"].as_str().unwrap_or_default();
    let Some((key, _)) = pipeline
        .models
        .iter()
        .find(|(_, m)| m.target.name.eq_ignore_ascii_case(view))
    else {
        return vec![v(
            "statement",
            Outcome::Wrong,
            format!(
                "the CREATE VIEW was not read ({} models)",
                pipeline.models.len()
            ),
        )];
    };
    let mut out = vec![v("statement", Outcome::Pass, "view read".into())];
    let reads = e["reads"].as_str().unwrap_or_default().to_ascii_lowercase();
    let upstream = pipeline.table_reads().get(key).cloned().unwrap_or_default();
    out.push(
        if upstream.iter().any(|k| k.to_ascii_lowercase() == reads) {
            v("refs", Outcome::Pass, "source read".into())
        } else {
            v(
                "refs",
                Outcome::Wrong,
                format!("{} upstream tables, not the expected one", upstream.len()),
            )
        },
    );
    let wanted: Vec<String> = e["columns"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(|c| c.as_str().map(str::to_ascii_lowercase))
                .collect()
        })
        .unwrap_or_default();
    let got: Vec<String> = pipeline
        .output_columns(key)
        .iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    out.push(if got == wanted {
        v("columns", Outcome::Pass, format!("{} columns", got.len()))
    } else {
        v(
            "columns",
            Outcome::Wrong,
            format!("{} columns, expected {}", got.len(), wanted.len()),
        )
    });
    out
}
