//! `reduce` keep roots through the library entry point: a usage export or a protected pattern is
//! enough without a `keep` list, no root at all is a `bad_arguments` error, and a keep file of the
//! wrong shape names the accepted fields. Projects are invented and written to throwaway folders.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{reduce_within, ErrorKind, ReduceKeepArgs, ReduceLimits};
use serde_json::json;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Dir(PathBuf);

impl Dir {
    /// A project with a reporting table nothing reads and a sales table nothing reads.
    fn new() -> Dir {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-reduce-roots-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let d = Dir(dir);
        d.write(
            "project/workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        );
        d.write(
            "project/definitions/orders.sqlx",
            "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
        );
        d.write(
            "project/definitions/fct_sales.sqlx",
            "config { type: \"table\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE amount > 10\n",
        );
        d.write(
            "project/definitions/dash_feed.sqlx",
            "config { type: \"table\", schema: \"reporting\" }\nSELECT id FROM ${ref(\"orders\")}\n",
        );
        d.write(
            "views.csv",
            "table_name,query_count\nreporting.dash_feed,4\n",
        );
        d
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(dir: &Dir, keep_args: ReduceKeepArgs) -> Result<serde_json::Value, kumosql_api::CliError> {
    let limits = ReduceLimits {
        keep_args,
        ..ReduceLimits::default()
    };
    reduce_within(
        &dir.0.join("project"),
        &[],
        false,
        false,
        true,
        false,
        "view",
        None,
        None,
        &limits,
        None,
    )
    .map(|doc| serde_json::to_value(doc).unwrap())
}

#[test]
fn a_usage_export_without_keep_keeps_what_it_names() {
    let dir = Dir::new();
    let doc = run(
        &dir,
        ReduceKeepArgs {
            usage: vec![dir.0.join("views.csv")],
            ..ReduceKeepArgs::default()
        },
    )
    .unwrap();
    assert_eq!(doc["keep_set"]["explicit"], json!([]));
    assert_eq!(
        doc["keep_set"]["auto_roots"]["usage_exports"],
        json!(["p.reporting.dash_feed"])
    );
    let removed: Vec<&str> = doc["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["model"].as_str().unwrap())
        .collect();
    assert!(removed.iter().any(|m| m.ends_with("fct_sales")), "{doc}");
    assert!(!removed.iter().any(|m| m.ends_with("dash_feed")), "{doc}");
}

#[test]
fn protected_patterns_without_keep_are_roots() {
    let dir = Dir::new();
    for args in [
        ReduceKeepArgs {
            protect_schemas: vec!["reporting".into()],
            ..ReduceKeepArgs::default()
        },
        ReduceKeepArgs {
            protect_names: vec!["dash_*".into()],
            ..ReduceKeepArgs::default()
        },
    ] {
        let doc = run(&dir, args).unwrap();
        assert_eq!(
            doc["keep_set"]["auto_roots"]["protected"],
            json!(["p.reporting.dash_feed"])
        );
    }
}

#[test]
fn no_keep_root_at_all_is_a_bad_arguments_error() {
    let dir = Dir::new();
    let error = run(&dir, ReduceKeepArgs::default()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::BadArguments);
    for named in [
        "--keep",
        "--keep-file",
        "--usage",
        "--protect-schema",
        "--protect-name",
    ] {
        assert!(error.message.contains(named), "{named}: {}", error.message);
    }
    // roots that match no action leave the keep-set empty, which is said as such
    dir.write("elsewhere.csv", "table_name,query_count\nother.thing,1\n");
    let error = run(
        &dir,
        ReduceKeepArgs {
            usage: vec![dir.0.join("elsewhere.csv")],
            ..ReduceKeepArgs::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::BadArguments);
    assert!(
        error.message.contains("keep-set is empty"),
        "{}",
        error.message
    );
}

#[test]
fn a_keep_file_of_the_wrong_shape_names_the_accepted_fields() {
    let dir = Dir::new();
    for (name, text) in [
        ("listed.json", r#"["fct_sales"]"#),
        ("renamed.json", r#"{"keep": ["fct_sales"]}"#),
        ("roots.json", r#"{"auto_roots": {"usage": ["dash_feed"]}}"#),
    ] {
        dir.write(name, text);
        let error = run(
            &dir,
            ReduceKeepArgs {
                keep_file: Some(dir.0.join(name)),
                ..ReduceKeepArgs::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::BadInput, "{name}");
        assert!(error.message.contains(name), "{}", error.message);
        assert!(
            error.message.contains("`explicit`")
                && error
                    .message
                    .contains("`auto_roots.{no_readers,usage_exports,protected}`"),
            "{}",
            error.message
        );
    }
}
