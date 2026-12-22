//! No command prints the loader's internal placeholder for a `${...}` it could not evaluate:
//! the expression is shown in its place. Each command is run as the binary, on projects written
//! to throwaway folders with invented models.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    /// Two staging models that differ only in the source an expression names, and a mart.
    /// `amount` is the metric of the staging models, `status` the value they filter on.
    fn new(amount: &str, status: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-cli-masked-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("definitions")).unwrap();
        std::fs::write(
            dir.join("workflow_settings.yaml"),
            "defaultProject: p\ndefaultDataset: d\n",
        )
        .unwrap();
        let staging = |source: &str| {
            format!(
                "config {{ type: \"table\" }}\n\
                 SELECT order_id, customer_id, region, SUM({amount}) AS total_amount, \
                 COUNT(*) AS order_count,\n\
                 CASE WHEN region = 'n' THEN 'north' ELSE 'other' END AS area\n\
                 FROM ${{helpers.source(\"{source}\")}}\n\
                 WHERE status = ${{helpers.status(\"{status}\")}} AND amount > 0\n\
                 GROUP BY order_id, customer_id, region\n"
            )
        };
        let mart = "config { type: \"table\" }\n\
                    SELECT customer_id, SUM(total_amount) AS total_amount\n\
                    FROM ${ref(\"stg_orders\")} GROUP BY customer_id\n";
        for (name, text) in [
            ("stg_orders", staging("orders")),
            ("stg_copy", staging("orders")),
            ("stg_users", staging("users")),
            ("daily", mart.to_string()),
        ] {
            std::fs::write(dir.join(format!("definitions/{name}.sqlx")), text).unwrap();
        }
        Dir(dir)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The standard output of a run that must succeed and name no placeholder.
fn clean(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kumosql"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("the kumosql binary runs");
    let stdout = String::from_utf8(out.stdout).expect("UTF-8 stdout");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {stdout}{stderr}");
    assert!(
        !stdout.to_ascii_lowercase().contains("__sqlx_"),
        "{args:?} prints a placeholder: {stdout}"
    );
    stdout
}

#[test]
fn analysis_commands_print_expressions_instead_of_placeholders() {
    let dir = Dir::new("amount", "paid");
    let project = dir.path();
    for command in ["table-profile", "untangle", "duplicates", "repeated-work"] {
        let out = clean(&[command, project]);
        assert!(out.contains("${helpers."), "{command}: {out}");
    }
    for command in ["overlap", "rollups"] {
        clean(&[command, project, "--model", "stg_orders"]);
    }
    for command in [
        "metric-definition",
        "transforms",
        "metric-candidates",
        "suggest-tests",
    ] {
        clean(&[command, project]);
    }
    clean(&["metrics", "consistency", project]);
    for command in ["metric-diff", "metric-proof"] {
        clean(&[
            command,
            project,
            "--left",
            "stg_orders.total_amount",
            "--right",
            "stg_users.total_amount",
        ]);
    }
}

#[test]
fn comparing_two_snapshots_prints_expressions_instead_of_placeholders() {
    let base = Dir::new("amount", "paid");
    let head = Dir::new("amount * 2", "open");
    let out = clean(&["change-report", base.path(), head.path()]);
    assert!(out.contains("${helpers.status("), "{out}");
    clean(&["ci-check", base.path(), head.path()]);
}

/// A placeholder of a `.js` action names its file and action, so it is the same in two snapshots
/// whose file is: an edit elsewhere in the project does not make the action look changed.
#[test]
fn an_unchanged_javascript_action_stays_unchanged_between_snapshots() {
    let snapshot = |column: &str| {
        let dir = Dir::new("amount", "paid");
        std::fs::write(
            dir.0.join("definitions/built.js"),
            "const table = helpers.pick(\"a\");\n\
             publish(\"built\").query(ctx => `SELECT id FROM ${table}`);\n",
        )
        .unwrap();
        std::fs::write(
            dir.0.join("definitions/edited.sqlx"),
            format!("config {{ type: \"table\" }}\nSELECT {column} AS id\n"),
        )
        .unwrap();
        dir
    };
    let changed = |base: &Dir, head: &Dir| -> Vec<String> {
        let out = clean(&["change-report", base.path(), head.path()]);
        let report: Value = serde_json::from_str(&out).expect("a JSON report");
        report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["model"].as_str().unwrap().to_string())
            .collect()
    };
    let (base, same, edited) = (snapshot("1"), snapshot("1"), snapshot("2"));
    assert_eq!(changed(&base, &same), Vec::<String>::new());
    assert_eq!(changed(&base, &edited), ["d.edited"]);
    let out = clean(&[
        "verify",
        "--base",
        base.path(),
        "--head",
        same.path(),
        "--keep",
        "built",
    ]);
    let verdict: Value = serde_json::from_str(&out).expect("a JSON verdict");
    assert_eq!(verdict["outputs"][0]["label"], "unchanged", "{out}");
}

#[test]
fn project_reports_print_expressions_instead_of_placeholders() {
    let dir = Dir::new("amount", "paid");
    let out = clean(&["shared-logic", dir.path()]);
    assert!(out.contains("${helpers.source("), "{out}");
    assert!(out.contains("\"unresolved_expressions\""), "{out}");
    let models = dir.0.join("malloy");
    std::fs::create_dir(&models).unwrap();
    std::fs::write(
        models.join("orders.malloy"),
        "source: orders is bigquery.table(\"p.d.stg_orders\") extend {\n  \
         measure: total is total_amount.sum()\n}\n",
    )
    .unwrap();
    let out = clean(&[
        "report-map",
        dir.path(),
        "--report",
        "stg_orders",
        "--models",
        models.to_str().unwrap(),
    ]);
    assert!(out.contains("${helpers.source("), "{out}");
    clean(&["filter-pushdown", dir.path()]);
}

#[test]
fn mcp_tools_print_expressions_instead_of_placeholders() {
    let dir = Dir::new("amount", "paid");
    let arguments = dir.0.join("arguments.json");
    for tool in ["describe_table", "trace_column", "metric_consistency"] {
        let body = if tool != "describe_table" {
            r#"{"table": "stg_orders", "column": "total_amount"}"#
        } else {
            r#"{"table": "stg_orders"}"#
        };
        std::fs::write(&arguments, body).unwrap();
        let out = clean(&[
            "mcp",
            "call",
            dir.path(),
            tool,
            "--arguments",
            Path::new(&arguments).to_str().unwrap(),
        ]);
        let answer: Value = serde_json::from_str(&out).expect("a JSON answer");
        assert!(answer.to_string().contains("${helpers."), "{tool}: {out}");
    }
}
