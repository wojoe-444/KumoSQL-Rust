//! `--format markdown|sarif` of `change-report`, `untangle` and `project-checks`: the summary
//! table, the size cap, the link to the JSON, SARIF locations at the `.sqlx` line, and
//! byte-identical output for identical input.
//!
//! Projects are invented and written to throwaway folders.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, OutputFormat, ParityCoreRequest, RenderedRequest, Request};
use kumosql_core::ci_output::check_sarif_shape;
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-ci-formats-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A project with `fct_sales` (the body is given) and a report that reads it.
fn project(s: &Scratch, name: &str, sales: &str) -> PathBuf {
    s.write(
        &format!("{name}/workflow_settings.yaml"),
        "defaultDataset: shop\n",
    );
    s.write(
        &format!("{name}/definitions/fct_sales.sqlx"),
        &format!("config {{ type: \"table\" }}\n\n{sales}\n"),
    );
    s.write(
        &format!("{name}/definitions/rpt_daily.sqlx"),
        "config { type: \"table\" }\nselect id, amount from ${ref(\"fct_sales\")}\n",
    );
    s.0.join(name)
}

fn change_report(base: &Path, head: &Path) -> Request {
    Request::ChangeReport {
        costs: None,
        base: base.to_path_buf(),
        head: head.to_path_buf(),
        repo: None,
        base_compiled: None,
        head_compiled: None,
        schema: None,
        usage: Vec::new(),
        cost: Default::default(),
        gates: Default::default(),
        overlaps: false,
    }
}

fn untangle(project: &Path, compare: Option<&Path>) -> Request {
    Request::Untangle {
        project_dir: project.to_path_buf(),
        compiled: None,
        compare_dir: compare.map(Path::to_path_buf),
        compare_compiled: None,
        repo: None,
        usage: Vec::new(),
        generated_tags: Vec::new(),
        generated_paths: Vec::new(),
        options: Default::default(),
        schema: None,
    }
}

fn rendered(
    request: Request,
    format: OutputFormat,
    json_link: Option<&str>,
    max_chars: Option<usize>,
) -> Request {
    Request::Rendered(Box::new(RenderedRequest {
        request,
        format,
        json_link: json_link.map(str::to_string),
        max_chars,
    }))
}

fn text(request: &Request) -> String {
    let output = run(request, false);
    assert_eq!(output.exit_code, 0, "{}", output.stdout);
    output.stdout
}

fn sarif(request: &Request) -> Value {
    let doc: Value = serde_json::from_str(&text(request)).expect("SARIF is JSON");
    check_sarif_shape(&doc).expect("the SARIF has the structure code scanning needs");
    doc
}

fn results(doc: &Value) -> &Vec<Value> {
    doc["runs"][0]["results"].as_array().unwrap()
}

#[test]
fn change_report_markdown_has_a_summary_table_details_and_a_link() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id, 10 as amount");
    let head = project(&s, "head", "select 1 as id, 20 as amount");
    let md = text(&rendered(
        change_report(&base, &head),
        OutputFormat::Markdown,
        Some("https://ci.example.test/artifacts/change-report.json"),
        None,
    ));
    assert!(md.starts_with("## KumoSQL change report\n"), "{md}");
    assert!(
        md.contains(
            "| Model | Class | Verification | Consumers | External | Changed lineage columns |"
        ),
        "{md}"
    );
    let row = md
        .lines()
        .find(|l| l.contains("`shop.fct_sales`"))
        .unwrap_or_else(|| panic!("a row for the changed model: {md}"));
    assert!(row.contains("behavior change"), "{row}");
    assert!(row.contains("| 1 |"), "one downstream model: {row}");
    assert!(
        md.contains("<details>") && md.contains("</details>"),
        "{md}"
    );
    assert!(md.contains("`definitions/fct_sales.sqlx:"), "{md}");
    assert!(
        md.contains(
            "[kumosql/change-report/v1 JSON](https://ci.example.test/artifacts/change-report.json)"
        ),
        "{md}"
    );
    // without a link the text names the JSON artifact
    let named = text(&rendered(
        change_report(&base, &head),
        OutputFormat::Markdown,
        None,
        None,
    ));
    assert!(
        named.contains("`kumosql/change-report/v1` JSON document"),
        "{named}"
    );
}

#[test]
fn change_report_sarif_points_at_the_sqlx_line_that_changed() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id,\n  10 as amount\nfrom shop.src");
    let head = project(&s, "head", "select 1 as id,\n  20 as amount\nfrom shop.src");
    let doc = sarif(&rendered(
        change_report(&base, &head),
        OutputFormat::Sarif,
        None,
        None,
    ));
    let found = results(&doc);
    assert_eq!(found.len(), 1, "{doc}");
    let place = &found[0]["locations"][0]["physicalLocation"];
    assert_eq!(
        place["artifactLocation"]["uri"],
        "definitions/fct_sales.sqlx"
    );
    // line 1 is the config block, 2 the blank line, 3 the first SELECT line, 4 the changed one
    assert_eq!(place["region"]["startLine"], 4, "{doc}");
    assert_eq!(found[0]["ruleId"], "change-report/behavior-change");
    let message = found[0]["message"]["text"].as_str().unwrap();
    assert!(
        !message.to_lowercase().contains("select"),
        "no SQL: {message}"
    );
}

#[test]
fn a_small_limit_cuts_whole_sections_and_says_so() {
    let s = Scratch::new();
    for side in ["base", "head"] {
        s.write(
            &format!("{side}/workflow_settings.yaml"),
            "defaultDataset: shop\n",
        );
        for i in 0..30 {
            let amount = if side == "head" { 2 } else { 1 };
            s.write(
                &format!("{side}/definitions/m{i:02}.sqlx"),
                &format!("config {{ type: \"table\" }}\nselect {amount} as v{i}\n"),
            );
        }
    }
    let (base, head) = (s.0.join("base"), s.0.join("head"));
    let full = text(&rendered(
        change_report(&base, &head),
        OutputFormat::Markdown,
        None,
        None,
    ));
    let limit = 2500;
    assert!(full.chars().count() > limit, "the fixture must be large");
    let small = text(&rendered(
        change_report(&base, &head),
        OutputFormat::Markdown,
        Some("https://ci.example.test/a.json"),
        Some(limit),
    ));
    assert!(small.chars().count() <= limit, "{}", small.chars().count());
    assert!(small.contains("Output truncated"), "{small}");
    assert!(small.contains("https://ci.example.test/a.json"), "{small}");
    // never half a block: every opened <details> is closed and every table line is whole
    assert_eq!(
        small.matches("<details>").count(),
        small.matches("</details>").count()
    );
    for line in small.lines().filter(|l| l.starts_with('|')) {
        assert!(line.ends_with('|'), "a cut table row: {line}");
    }
    // the summary still says how many models changed
    assert!(small.contains("30 models changed"), "{small}");
}

#[test]
fn the_limit_and_the_link_are_checked() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id, 10 as amount");
    for (link, max) in [
        (Some("ftp://x"), None),
        (None, Some(10)),
        (None, Some(5_000_000)),
    ] {
        let output = run(
            &rendered(
                change_report(&base, &base),
                OutputFormat::Markdown,
                link,
                max,
            ),
            false,
        );
        assert_eq!(output.exit_code, 2, "{}", output.stdout);
        assert!(output.stdout.contains("bad_arguments"), "{}", output.stdout);
    }
}

#[test]
fn output_is_byte_identical_across_runs() {
    let s = Scratch::new();
    let base = project(&s, "base", "select 1 as id, 10 as amount");
    let head = project(&s, "head", "select 1 as id, 20 as amount");
    for format in [OutputFormat::Markdown, OutputFormat::Sarif] {
        let make = || rendered(change_report(&base, &head), format, None, None);
        assert_eq!(text(&make()), text(&make()));
        let make = || rendered(untangle(&base, Some(&head)), format, None, None);
        assert_eq!(text(&make()), text(&make()));
    }
}

#[test]
fn untangle_markdown_shows_the_score_delta_per_axis() {
    let s = Scratch::new();
    // the head adds a second copy of the same report: more duplication
    let base = project(&s, "base", "select 1 as id, 10 as amount");
    let head = project(&s, "head", "select 1 as id, 10 as amount");
    s.write(
        "head/definitions/rpt_daily_copy.sqlx",
        "config { type: \"table\" }\nselect id, amount from ${ref(\"fct_sales\")}\n",
    );
    let md = text(&rendered(
        untangle(&base, Some(&head)),
        OutputFormat::Markdown,
        None,
        None,
    ));
    assert!(md.starts_with("## KumoSQL untangle\n"), "{md}");
    assert!(
        md.contains("| Axis | Weight | Before | After | Delta |"),
        "{md}"
    );
    for axis in ["complexity", "duplication", "wrappers"] {
        assert!(md.contains(&format!("| {axis} |")), "{axis}: {md}");
    }
    assert!(md.contains("Compared: "), "{md}");
    assert!(md.contains("<details>"), "{md}");
    // without --compare there is one score column
    let alone = text(&rendered(
        untangle(&base, None),
        OutputFormat::Markdown,
        None,
        None,
    ));
    assert!(alone.contains("| Axis | Weight | Score |"), "{alone}");
}

#[test]
fn untangle_sarif_locates_findings_at_the_model_files() {
    let s = Scratch::new();
    let dir = project(&s, "p", "select 1 as id, 10 as amount");
    let doc = sarif(&rendered(
        untangle(&dir, None),
        OutputFormat::Sarif,
        None,
        None,
    ));
    let found = results(&doc);
    assert!(!found.is_empty(), "{doc}");
    for result in found {
        let uri = result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
            .as_str()
            .unwrap();
        assert!(
            uri.starts_with("definitions/") && uri.ends_with(".sqlx"),
            "{uri}"
        );
        assert!(result["ruleId"].as_str().unwrap().starts_with("untangle/"));
        assert!(result["partialFingerprints"]["kumosqlFinding/v1"].is_string());
    }
}

const SCHEMA_CSV: &str =
    "table_catalog,table_schema,table_name,column_name,ordinal_position,data_type\n\
p,shop,orders,order_id,1,INT64\n\
p,shop,orders,location_key,2,STRING\n\
p,shop,locations,location_key,1,INT64\n\
p,shop,locations,region,2,STRING\n";

fn checks_project(s: &Scratch) -> (PathBuf, PathBuf) {
    s.write(
        "pc/workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: d\n",
    );
    for name in ["orders", "locations"] {
        s.write(
            &format!("pc/definitions/decl_{name}.sqlx"),
            &format!("config {{ type: \"declaration\", schema: \"shop\", name: \"{name}\" }}"),
        );
    }
    s.write(
        "pc/definitions/rpt_join.sqlx",
        "config { type: \"table\" }\nSELECT o.order_id\nFROM ${ref(\"shop\", \"orders\")} o\nJOIN ${ref(\"shop\", \"locations\")} l\n  ON o.location_key = l.location_key\n",
    );
    s.write(
        "pc/definitions/dim_off.sqlx",
        "config { type: \"table\", disabled: true }\nselect 1 as id\n",
    );
    s.write(
        "pc/definitions/rpt_on.sqlx",
        "config { type: \"table\" }\nselect id from ${ref(\"dim_off\")}\n",
    );
    (s.0.join("pc"), s.write("schema.csv", SCHEMA_CSV))
}

fn project_checks(dir: &Path, schema: &Path) -> Request {
    Request::ParityCore(ParityCoreRequest::ProjectChecks {
        project_dir: dir.to_path_buf(),
        check: None,
        schema: Some(schema.to_path_buf()),
        options: Default::default(),
    })
}

#[test]
fn project_checks_sarif_points_at_the_join_condition_line_and_the_model_file() {
    let s = Scratch::new();
    let (dir, schema) = checks_project(&s);
    let doc = sarif(&rendered(
        project_checks(&dir, &schema),
        OutputFormat::Sarif,
        None,
        None,
    ));
    let found = results(&doc);
    let join = found
        .iter()
        .find(|r| r["ruleId"] == "join_key_type_mismatch")
        .unwrap_or_else(|| panic!("a join key finding: {doc}"));
    let place = &join["locations"][0]["physicalLocation"];
    assert_eq!(
        place["artifactLocation"]["uri"],
        "definitions/rpt_join.sqlx"
    );
    // config, SELECT, FROM, JOIN, then the ON line
    assert_eq!(place["region"]["startLine"], 5, "{join}");
    // a finding with no reliable line names the file only
    let disabled = found
        .iter()
        .find(|r| r["ruleId"] == "disabled_read_by_enabled")
        .unwrap_or_else(|| panic!("a disabled model finding: {doc}"));
    let place = &disabled["locations"][0]["physicalLocation"];
    assert_eq!(place["artifactLocation"]["uri"], "definitions/dim_off.sqlx");
    assert!(place.get("region").is_none(), "{disabled}");
    // every result has a rule
    let rules: Vec<&str> = doc["runs"][0]["tool"]["driver"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert!(
        rules.contains(&"join_key_type_mismatch") && rules.contains(&"disabled_read_by_enabled")
    );
}

#[test]
fn project_checks_markdown_lists_findings_with_file_and_line() {
    let s = Scratch::new();
    let (dir, schema) = checks_project(&s);
    let md = text(&rendered(
        project_checks(&dir, &schema),
        OutputFormat::Markdown,
        None,
        None,
    ));
    assert!(md.contains("| Check | Findings | Meaning |"), "{md}");
    assert!(md.contains("`definitions/rpt_join.sqlx:5`"), "{md}");
    assert!(md.contains("`definitions/dim_off.sqlx`"), "{md}");
    // the documents are the same for the same input
    assert_eq!(
        md,
        text(&rendered(
            project_checks(&dir, &schema),
            OutputFormat::Markdown,
            None,
            None
        ))
    );
}

#[test]
fn json_stays_the_default_and_carries_the_file() {
    let s = Scratch::new();
    let (dir, schema) = checks_project(&s);
    let doc: Value = serde_json::from_str(&text(&project_checks(&dir, &schema))).unwrap();
    let findings = doc["findings"].as_array().unwrap();
    assert!(findings.iter().all(|f| f["file"].is_string()), "{doc}");
    // a request rendered as JSON is the plain request
    assert_eq!(
        text(&rendered(
            project_checks(&dir, &schema),
            OutputFormat::Json,
            None,
            None
        )),
        text(&project_checks(&dir, &schema))
    );
}
