//! `workbook view|find|tables|patch` and `notebook timeline` through the real binary, over copies
//! of the synthetic workbook and notebook of `kumosql-assets`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use kumosql_cli::Command;
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_kumosql");
const BOOK: &str = "sales_overview.twb";
const NOTEBOOK: &str = "region_analysis.ipynb";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Folder {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("kumosql-workbooks")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../kumosql-assets/tests/fixtures");
        for file in [BOOK, NOTEBOOK] {
            fs::copy(fixtures.join(file), dir.join(file)).unwrap();
        }
        Folder(dir)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    fn spawn(&self, args: &[&str]) -> Output {
        Process::new(BIN)
            .current_dir(&self.0)
            .args(args)
            .args(["--offline", "--no-config"])
            .output()
            .unwrap()
    }

    fn document(&self, command: Command, args: &[&str], code: i32) -> Value {
        let out = self.spawn(args);
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(code), "{document:#}");
        let schema: Value = serde_json::from_str(command.json_schema()).unwrap();
        jsonschema::meta::validate(&schema).unwrap();
        let errors: Vec<String> = jsonschema::validator_for(&schema)
            .unwrap()
            .iter_errors(&document)
            .map(|e| format!("{}: {e}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{errors:#?}\n{document:#}");
        document
    }

    fn ok(&self, command: Command, args: &[&str]) -> Value {
        self.document(command, args, 0)
    }

    fn text(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.spawn(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let document: Value = serde_json::from_slice(&out.stdout).unwrap();
        document["error"]["message"].as_str().unwrap().to_string()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn names(value: &Value, key: &str) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item[key].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn view_shows_the_workbook_or_one_part_of_it() {
    let folder = Folder::new("view");
    let whole = folder.ok(Command::WorkbookView, &["workbook", "view", BOOK]);
    assert_eq!(
        names(&whole["datasources"], "caption"),
        ["Orders (sales)", "Targets", "Returns"]
    );
    assert_eq!(whole["file"], BOOK);

    let sheet = folder.ok(
        Command::WorkbookView,
        &["workbook", "view", BOOK, "--sheet", "margin trend"],
    );
    assert_eq!(names(&sheet["worksheets"], "name"), ["Margin Trend"]);
    assert_eq!(names(&sheet["datasources"], "caption"), ["Orders (sales)"]);
    assert_eq!(names(&sheet["dashboards"], "name"), ["Overview"]);

    let source = folder.ok(
        Command::WorkbookView,
        &["workbook", "view", BOOK, "--datasource", "Returns"],
    );
    assert_eq!(names(&source["datasources"], "caption"), ["Returns"]);
    assert_eq!(names(&source["worksheets"], "name"), ["Returns by Reason"]);

    let text = folder.text(&["workbook", "view", BOOK, "--format", "text"]);
    assert!(text.contains("Profit Ratio"), "{text}");
    let capped = folder.text(&[
        "workbook",
        "view",
        BOOK,
        "--format",
        "text",
        "--max-chars",
        "500",
    ]);
    assert!(capped.len() < text.len(), "{capped}");
    assert!(capped.contains("--format json"), "{capped}");

    for format in ["json", "text"] {
        let message = folder.refused(&[
            "workbook", "view", BOOK, "--sheet", "Nowhere", "--format", format,
        ]);
        assert!(message.contains("no worksheet"), "{message}");
    }
}

#[test]
fn find_and_tables_say_what_uses_a_field_and_a_table() {
    let folder = Folder::new("find");
    let found = folder.ok(
        Command::WorkbookFind,
        &["workbook", "find", BOOK, "profit ratio"],
    );
    let field = &found["matches"][0];
    assert_eq!(field["formula"], "SUM([Profit]) / SUM([Sales])");
    assert_eq!(field["sheets"], json!(["Margin Trend"]));
    assert_eq!(
        field["sheets_through_calculations"],
        json!([{"sheet": "Margin Table", "via": ["High Margin"]}])
    );
    let near = folder.ok(Command::WorkbookFind, &["workbook", "find", BOOK, "ratio"]);
    assert_eq!(near["matches"], json!([]));
    assert!(near["suggestions"]
        .as_array()
        .unwrap()
        .contains(&json!("Profit Ratio")));

    let tables = folder.ok(Command::WorkbookTables, &["workbook", "tables", BOOK]);
    assert_eq!(tables["datasources"].as_array().unwrap().len(), 3);
    assert!(tables.get("search").is_none());
    let readers = folder.ok(
        Command::WorkbookTables,
        &["workbook", "tables", BOOK, "--table", "crm.segments"],
    );
    assert_eq!(readers["search"]["reads"][0]["via"], "custom_sql");
    assert!(readers["search"]["sheets"]
        .as_array()
        .unwrap()
        .contains(&json!("Margin Trend")));
    let text = folder.text(&[
        "workbook",
        "tables",
        BOOK,
        "--table",
        "crm.segments",
        "--format",
        "text",
    ]);
    assert!(text.contains("Margin Trend"), "{text}");
}

#[test]
fn a_patch_is_a_preview_until_asked_to_write() {
    let folder = Folder::new("patch");
    let before = folder.read(BOOK);
    let rename = [
        "workbook",
        "patch",
        BOOK,
        "rename-field",
        "Profit Ratio",
        "Margin %",
    ];
    let preview = folder.ok(Command::WorkbookPatch, &rename);
    assert_eq!(preview["status"], "preview");
    assert!(preview.get("written").is_none());
    assert!(preview["change"]["values_changed"].as_u64().unwrap() > 0);
    assert_ne!(
        preview["change"]["sha256_before"],
        preview["change"]["sha256_after"]
    );
    assert_eq!(folder.read(BOOK), before);

    let copied = folder.ok(
        Command::WorkbookPatch,
        &[&rename[..], &["--output", "copy.twb"]].concat(),
    );
    assert_eq!(copied["status"], "written");
    assert_eq!(copied["written"], "copy.twb");
    assert_eq!(folder.read(BOOK), before);
    assert!(folder.read("copy.twb").contains("Margin %"));
    // an existing file is never replaced, and the suffix is kept
    let message = folder.refused(&[&rename[..], &["--output", "copy.twb"]].concat());
    assert!(message.contains("exists"), "{message}");
    let message = folder.refused(&[&rename[..], &["--output", "copy.twbx"]].concat());
    assert!(message.contains("must end in .twb"), "{message}");

    let text = folder.text(&[&rename[..], &["--format", "text", "--max-diff-lines", "2"]].concat());
    assert!(text.contains("not written"), "{text}");
    assert!(text.contains("--max-diff-lines"), "{text}");
    assert_eq!(folder.read(BOOK), before);

    let applied = folder.ok(
        Command::WorkbookPatch,
        &[&rename[..], &["--apply", "--max-diff-lines", "0"]].concat(),
    );
    assert_eq!(applied["written"], BOOK);
    assert_eq!(applied["change"]["xml_diff"], json!([]));
    assert_eq!(folder.read(BOOK), folder.read("copy.twb"));
}

#[test]
fn every_kind_of_patch_is_reachable_and_a_refused_one_exits_3() {
    let folder = Folder::new("kinds");
    let before = folder.read(BOOK);
    let swapped = folder.ok(
        Command::WorkbookPatch,
        &[
            "workbook",
            "patch",
            BOOK,
            "swap-datasource",
            "Targets",
            "--table",
            "planning.sales_targets=planning.sales_targets_v2",
        ],
    );
    assert_eq!(swapped["patch"], "swap-datasource");
    assert!(swapped["change"]["changes"]
        .to_string()
        .contains("sales_targets_v2"));
    for (kind, args) in [
        ("set-color", &["#ff0000", "--sheet", "Margin Trend"][..]),
        ("set-format", &["p0.00%", "Profit Ratio"][..]),
    ] {
        let done = folder.ok(
            Command::WorkbookPatch,
            &[&["workbook", "patch", BOOK, kind][..], args].concat(),
        );
        assert_eq!(done["patch"], kind);
        assert_eq!(done["status"], "preview");
    }

    let args = [
        "workbook",
        "patch",
        BOOK,
        "rename-field",
        "Profit Ratio",
        "Sales",
        "--apply",
    ];
    let refused = folder.document(Command::WorkbookPatch, &args, 3);
    assert_eq!(refused["status"], "refused");
    assert!(refused["refused"]
        .as_str()
        .unwrap()
        .contains("already has a field"));
    assert_eq!(refused["gates"][0]["gate"], "patch");
    assert!(refused.get("change").is_none());
    let out = folder.spawn(&[&args[..], &["--format", "text"]].concat());
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .starts_with("refused: "));
    assert_eq!(folder.read(BOOK), before);
}

#[test]
fn a_timeline_shows_every_error_and_only_the_cells_asked_for() {
    let folder = Folder::new("timeline");
    let whole = folder.ok(
        Command::NotebookTimeline,
        &["notebook", "timeline", NOTEBOOK],
    );
    assert_eq!(whole["cells"], 7);
    assert_eq!(whole["run_in_order"], false);
    assert_eq!(whole["errors"][0]["ename"], "KeyError");
    assert_eq!(whole["entries"].as_array().unwrap().len(), 7);

    let some = folder.ok(
        Command::NotebookTimeline,
        &["notebook", "timeline", NOTEBOOK, "--cells", "2-3,7"],
    );
    assert_eq!(some["selected"], json!([2, 3, 7]));
    let errors = folder.ok(
        Command::NotebookTimeline,
        &["notebook", "timeline", NOTEBOOK, "--errors-only"],
    );
    assert_eq!(errors["selected"], json!([6]));

    let text = folder.text(&["notebook", "timeline", NOTEBOOK, "--format", "text"]);
    assert!(text.contains("cell 6: KeyError"), "{text}");
    let message = folder.refused(&["notebook", "timeline", NOTEBOOK, "--cells", "two"]);
    assert!(message.contains("--cells takes numbers"), "{message}");
}

#[test]
fn a_file_that_is_not_one_is_named_and_not_quoted() {
    let folder = Folder::new("bad");
    fs::write(folder.0.join("broken.twb"), "<workbook><secret></workbook>").unwrap();
    fs::write(folder.0.join("broken.ipynb"), "{\"secret\": ").unwrap();
    for (args, wanted) in [
        (["workbook", "view", "broken.twb"], "not well-formed XML"),
        (["workbook", "view", "missing.twb"], "does not exist"),
        (["workbook", "view", NOTEBOOK], "only Tableau workbooks"),
        (["notebook", "timeline", "broken.ipynb"], "is not JSON"),
        (["notebook", "timeline", "missing.ipynb"], "does not exist"),
    ] {
        let message = folder.refused(&args);
        assert!(message.contains(wanted), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }
}
