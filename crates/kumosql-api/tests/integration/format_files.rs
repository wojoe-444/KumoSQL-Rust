//! `format` and `fix` on SQLX files and folders (invented models; nothing here runs SQL).
//!
//! The acceptance check "format --write, then the project's SQLFluff lint finds no new
//! violations" cannot run SQLFluff (Python) offline. `formatted_files_meet_every_honored_rule`
//! checks the written files against each rule `.sqlfluff` selects that KumoSQL honors instead.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{
    fix_files, format_files, run, ErrorKind, FileOptions, Request, EXIT_CHANGES, EXIT_OK,
};
use kumosql_sql::formatting::is_builtin_function;
use kumosql_sql::token::Punct;
use kumosql_sql::{
    mask_sqlx, parse_statements, split_sqlx_sections, to_sql_compact, tokenize, TokenKind,
};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlfluff_project")
}

/// A copy of the fixture project (line endings made LF) in the temp folder, removed on drop. A
/// `.git` folder stops the search for `.sqlfluff` files at the copy.
struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("kumosql_format_{}_{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        copy(&fixture(), &root.join("project"));
        Project(root.join("project"))
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).unwrap()
    }

    fn put(&self, relative: &str, bytes: &[u8]) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn options(&self) -> FileOptions {
        FileOptions {
            paths: vec![self.0.clone()],
            ..FileOptions::default()
        }
    }

    /// Every file of the project and its bytes.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        collect(&self.0, &mut out);
        out.sort();
        out
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if let Some(root) = self.0.parent() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn collect(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, out);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            out.push((path, bytes));
        }
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &target);
        } else {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            std::fs::write(target, text.replace("\r\n", "\n")).unwrap();
        }
    }
}

fn write_options(project: &Project) -> FileOptions {
    FileOptions {
        write: true,
        ..project.options()
    }
}

fn files_of(output: &kumosql_api::FilesOutput) -> Vec<(&str, &str)> {
    output
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status))
        .collect()
}

// ------------------------------------------------------------------ diff, write and check

#[test]
fn the_default_prints_a_diff_and_writes_nothing() {
    let project = Project::new();
    let before = project.snapshot();
    let doc = format_files(&project.options()).unwrap().report;
    assert!(doc.changed);
    assert_eq!(doc.mode, "diff");
    assert_eq!(doc.written, 0);
    assert_eq!(project.snapshot(), before, "no file may change");
    assert_eq!(
        files_of(&doc),
        vec![
            ("project/definitions/nested_templates.sqlx", "changed"),
            ("project/definitions/orders_summary.sqlx", "changed"),
            ("project/definitions/staging/customers.sqlx", "changed"),
        ]
    );
    assert!(doc
        .diff
        .contains("--- a/project/definitions/orders_summary.sqlx"));
    assert!(doc.diff.contains("+SELECT\n"));
    assert!(doc.diff.contains("-select   o.order_id"));
    assert!(
        !doc.diff.contains(project.0.to_str().unwrap()),
        "no absolute path"
    );
}

#[test]
fn write_replaces_the_files_and_a_second_run_changes_nothing() {
    let project = Project::new();
    let before = project.snapshot();
    let doc = format_files(&write_options(&project)).unwrap().report;
    assert_eq!(doc.mode, "write");
    assert_eq!(doc.written, 3);
    assert!(doc
        .files
        .iter()
        .all(|f| f.written == (f.status == "changed")));
    let after = project.snapshot();
    assert_ne!(after, before);
    // Files the command is not about stay byte for byte.
    for name in ["includes/helpers.js", ".sqlfluff"] {
        let was = before.iter().find(|(p, _)| p.ends_with(name)).unwrap();
        let now = after.iter().find(|(p, _)| p.ends_with(name)).unwrap();
        assert_eq!(was, now);
    }
    let again = format_files(&write_options(&project)).unwrap().report;
    assert!(
        !again.changed,
        "formatting is a fixed point: {:?}",
        again.files
    );
    assert_eq!(again.written, 0);
    assert_eq!(project.snapshot(), after);
}

#[test]
fn check_exits_non_zero_when_a_file_would_change_and_writes_nothing() {
    let project = Project::new();
    let before = project.snapshot();
    let request = Request::FormatFiles {
        files: FileOptions {
            check: true,
            ..project.options()
        },
    };
    let out = run(&request, false);
    assert_eq!(out.exit_code, EXIT_CHANGES);
    assert_eq!(
        out.stderr.as_deref(),
        Some("kumosql: 3 file(s) would change")
    );
    let doc: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/format/v1");
    assert_eq!(doc["mode"], "check");
    assert_eq!(doc["changed"], true);
    assert_eq!(project.snapshot(), before);

    format_files(&write_options(&project)).unwrap();
    let clean = run(&request, false);
    assert_eq!(clean.exit_code, EXIT_OK);
    assert_eq!(clean.stderr, None);
}

#[test]
fn write_and_check_are_exclusive_and_a_path_is_required() {
    let project = Project::new();
    let both = FileOptions {
        write: true,
        check: true,
        ..project.options()
    };
    assert_eq!(
        format_files(&both).unwrap_err().kind,
        ErrorKind::BadArguments
    );
    assert_eq!(
        format_files(&FileOptions::default()).unwrap_err().kind,
        ErrorKind::BadArguments
    );
    let missing = FileOptions {
        paths: vec![project.path("nope")],
        ..FileOptions::default()
    };
    let error = format_files(&missing).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert!(!error.message.contains(project.0.to_str().unwrap()));
}

// ------------------------------------------------------------------ templates and meaning

/// Every config, `js` and operations block and every `${...}` expression, in order.
fn template_spans(text: &str) -> Vec<String> {
    let mut spans = Vec::new();
    for section in split_sqlx_sections(text).unwrap() {
        if section.is_block() {
            spans.push(format!("block {:?}: {}", section.kind, section.text));
        } else {
            for r in mask_sqlx(&section.text).unwrap().restorations {
                spans.push(format!("expr: {}", r.original));
            }
        }
    }
    spans
}

const MODELS: [&str; 3] = [
    "definitions/orders_summary.sqlx",
    "definitions/nested_templates.sqlx",
    "definitions/staging/customers.sqlx",
];

#[test]
fn template_spans_are_byte_for_byte_and_in_order() {
    let project = Project::new();
    let before: Vec<String> = MODELS.iter().map(|m| project.read(m)).collect();
    format_files(&write_options(&project)).unwrap();
    for (model, was) in MODELS.iter().zip(&before) {
        let now = project.read(model);
        assert_ne!(&now, was, "{model} is meant to change");
        let (a, b) = (template_spans(was), template_spans(&now));
        assert!(!a.is_empty());
        assert_eq!(a, b, "{model}: template spans differ");
        // Each span is found verbatim in the output, left to right.
        let mut from = 0;
        for span in &b {
            let text = span.split_once(": ").unwrap().1;
            let at = now[from..]
                .find(text)
                .unwrap_or_else(|| panic!("{model}: `{text}` is gone or moved"));
            from += at + text.len();
        }
    }
    // The nested, quoted and backtick forms the formatter must not touch.
    let nested = project.read("definitions/nested_templates.sqlx");
    for exact in [
        "description: `Totals for ${\"acme\"} reporting {braces} stay`",
        "const parts = { first: \"order_id\", note: `a ${ \"}\" } b` };",
        "'n=${ {k: \"}\"}.k } and ${ `x${ 1 }` } done'",
        "tbl_${ parts.first.length }_end",
        "-- keep ${ \"this\" } comment",
        "${ when(true, `and o.flag = '${ \"y\" }'`) }",
    ] {
        assert!(nested.contains(exact), "`{exact}` changed");
    }
}

fn masked_statements(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for section in split_sqlx_sections(text).unwrap() {
        if !section.is_block() && !section.text.trim().is_empty() {
            let masked = mask_sqlx(&section.text).unwrap().masked;
            for statement in parse_statements(&masked).unwrap() {
                out.push(to_sql_compact(&statement));
            }
        }
    }
    out
}

fn literals(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for section in split_sqlx_sections(text).unwrap() {
        if !section.is_block() {
            let masked = mask_sqlx(&section.text).unwrap().masked;
            out.extend(
                tokenize(&masked)
                    .unwrap()
                    .into_iter()
                    .filter(|t| !t.is_word())
                    .map(|t| t.text),
            );
        }
    }
    out
}

#[test]
fn the_parsed_tree_of_every_formatted_model_is_the_original() {
    let project = Project::new();
    let before: Vec<String> = MODELS.iter().map(|m| project.read(m)).collect();
    format_files(&write_options(&project)).unwrap();
    for (model, was) in MODELS.iter().zip(&before) {
        let now = project.read(model);
        let (a, b) = (masked_statements(was), masked_statements(&now));
        assert!(!a.is_empty());
        assert_eq!(a.len(), b.len());
        // Keywords and function names change case only: the printed trees agree without case.
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.to_uppercase(), y.to_uppercase(), "{model}");
        }
        // Everything that is not a word (literals, operators, punctuation) is identical.
        assert_eq!(literals(was), literals(&now), "{model}");
    }
}

// ------------------------------------------------------------------ the project's SQLFluff config

#[test]
fn the_configured_rules_that_cannot_be_honored_are_listed_by_name() {
    let project = Project::new();
    let doc = format_files(&project.options()).unwrap().report;
    assert!(doc.sqlfluff.found);
    assert_eq!(doc.sqlfluff.sources, vec![".sqlfluff"]);
    let not_honored: Vec<(&str, Option<&str>)> = doc
        .sqlfluff
        .not_honored
        .iter()
        .map(|n| (n.rule.as_str(), n.setting.as_deref()))
        .collect();
    assert_eq!(
        not_honored,
        vec![
            ("aliasing.table", None),
            ("capitalisation.identifiers", None),
            ("layout.indent", Some("indented_joins")),
        ]
    );
    // LT14 is excluded by the project; LT05 and the capitalisation rules are applied.
    let applied = &doc.sqlfluff.applied_rules;
    assert!(applied.contains(&"layout.long_lines".to_string()));
    assert!(applied.contains(&"capitalisation.keywords".to_string()));
    assert!(!applied.contains(&"layout.keyword_newline".to_string()));
    assert!(!applied.contains(&"capitalisation.identifiers".to_string()));
}

const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "GROUP", "ORDER", "BY", "AS", "LEFT", "INNER", "JOIN", "ON", "AND",
    "OR", "IN", "INTERVAL", "DAY", "LIMIT", "WITH", "DESC", "ASC", "DISTINCT", "NOT", "IS", "TRUE",
    "FALSE", "NULL", "DATE", "STRING",
];

/// The honored rules of the fixture's `.sqlfluff`: upper keywords, literals and types, lower
/// function names, four-space indents, 90 columns, trailing commas, no trailing whitespace and
/// one final newline.
fn violations(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for section in split_sqlx_sections(text).unwrap() {
        if section.is_block() {
            continue;
        }
        let masked = mask_sqlx(&section.text).unwrap().masked;
        let tokens = tokenize(&masked).unwrap();
        for (i, t) in tokens.iter().enumerate() {
            if !t.is_word() || t.text.starts_with("__sqlx") {
                continue;
            }
            let upper = t.text.to_ascii_uppercase();
            let is_call = tokens
                .get(i + 1)
                .is_some_and(|n| matches!(&n.kind, TokenKind::Punct(Punct::LParen)));
            let dotted = i > 0 && matches!(&tokens[i - 1].kind, TokenKind::Punct(Punct::Dot));
            if is_call && is_builtin_function(&t.text) && !KEYWORDS.contains(&upper.as_str()) {
                if t.text != t.text.to_ascii_lowercase() {
                    found.push(format!("CP03 function not lower: {}", t.text));
                }
            } else if KEYWORDS.contains(&upper.as_str()) && !dotted && t.text != upper {
                found.push(format!("CP01/CP04/CP05 not upper: {}", t.text));
            }
        }
        for line in section.text.lines() {
            let indent = line.len() - line.trim_start().len();
            if line.trim().is_empty() {
                continue;
            }
            if line.starts_with('\t') || line[..indent].contains('\t') || indent % 4 != 0 {
                found.push(format!("LT02 indent {indent}: {line}"));
            }
            if line.ends_with(' ') || line.ends_with('\t') {
                found.push(format!("LT01 trailing whitespace: {line:?}"));
            }
            if line.chars().count() > 90 && !line.contains("${") {
                found.push(format!("LT05 too long: {line}"));
            }
            if line.trim_start().starts_with(',') {
                found.push(format!("LT04 leading comma: {line}"));
            }
            if line.contains("  ") && !line.trim_start().starts_with("--") {
                let inner = line.trim_start();
                if inner.contains("  ") && !inner.contains('\'') && !inner.contains("--") {
                    found.push(format!("LT01 repeated spaces: {line}"));
                }
            }
        }
    }
    if !text.ends_with('\n') || text.ends_with("\n\n") {
        found.push("LT12 file must end with one newline".to_string());
    }
    found
}

#[test]
fn formatted_files_meet_every_honored_rule() {
    let project = Project::new();
    // The fixture breaks them before.
    assert!(MODELS
        .iter()
        .all(|m| !violations(&project.read(m)).is_empty()));
    format_files(&write_options(&project)).unwrap();
    for model in MODELS {
        let found = violations(&project.read(model));
        assert!(found.is_empty(), "{model}: {found:#?}");
    }
}

#[test]
fn an_explicit_sqlfluff_replaces_the_discovered_ones() {
    let project = Project::new();
    project.put(
        "upper.sqlfluff",
        b"[sqlfluff]\nrules = capitalisation.keywords\n[sqlfluff:rules:capitalisation.keywords]\ncapitalisation_policy = upper\n",
    );
    let options = FileOptions {
        sqlfluff: Some(project.path("upper.sqlfluff")),
        paths: vec![project.path("definitions/staging/customers.sqlx")],
        ..FileOptions::default()
    };
    let doc = format_files(&options).unwrap().report;
    assert_eq!(doc.sqlfluff.sources, vec!["upper.sqlfluff"]);
    assert_eq!(doc.sqlfluff.applied_rules, vec!["capitalisation.keywords"]);
    // Only keyword case is selected: words change case and no line moves.
    assert!(
        doc.diff
            .contains("+WITH  active AS (SELECT customer_id,upper(name) AS name_upper"),
        "{}",
        doc.diff
    );
    assert!(!doc.diff.contains("\n+    "), "{}", doc.diff);
}

#[test]
fn a_nearer_sqlfluff_wins_key_by_key() {
    let project = Project::new();
    project.put(
        "definitions/staging/.sqlfluff",
        b"[sqlfluff:indentation]\ntab_space_size = 2\n",
    );
    let doc = format_files(&project.options()).unwrap().report;
    assert_eq!(
        doc.sqlfluff.sources,
        vec![".sqlfluff", "definitions/staging/.sqlfluff"]
    );
    // Two-space indents under staging (the nearer file), four elsewhere; the rest comes from the root.
    assert!(
        doc.diff.contains("\n+  SELECT\n+    customer_id,"),
        "{}",
        doc.diff
    );
    assert!(doc.diff.contains("\n+    sum(o.amount) AS total_amount,"));
}

#[test]
fn without_a_sqlfluff_the_kumosql_defaults_apply() {
    let project = Project::new();
    std::fs::remove_file(project.path(".sqlfluff")).unwrap();
    let doc = format_files(&project.options()).unwrap().report;
    assert!(!doc.sqlfluff.found);
    assert!(doc.sqlfluff.sources.is_empty());
    assert!(doc.sqlfluff.not_honored.is_empty());
    // Two-space indents and upper-case function names.
    assert!(
        doc.diff.contains("\n+  SUM(o.amount) AS total_amount,"),
        "{}",
        doc.diff
    );
}

// ------------------------------------------------------------------ files that are left alone

#[test]
fn unusable_files_are_skipped_untouched_and_the_rest_is_formatted() {
    let project = Project::new();
    project.put(
        "definitions/broken.sqlx",
        b"config { type: \"view\" }\nselect (1 from ${ref(\"x\")}\n",
    );
    project.put(
        "definitions/mixed.sqlx",
        b"select 1\r\nfrom t\nwhere a = 1\r\n",
    );
    project.put("definitions/latin1.sqlx", b"select '\xe9' as c from t\n");
    project.put("node_modules/pkg/ignored.sqlx", b"select 1 from t\n");
    project.put(".hidden/ignored.sqlx", b"select 1 from t\n");
    project.put("definitions/notes.txt", b"select 1 from t\n");
    let before = project.snapshot();
    let doc = format_files(&write_options(&project)).unwrap().report;
    let status = |name: &str| {
        doc.files
            .iter()
            .find(|f| f.path == format!("project/{name}"))
            .map(|f| (f.status, f.reason.clone()))
    };
    assert_eq!(status("definitions/broken.sqlx").unwrap().0, "skipped");
    assert_eq!(
        status("definitions/mixed.sqlx"),
        Some(("skipped", Some("mixed_line_endings".into())))
    );
    assert_eq!(
        status("definitions/latin1.sqlx"),
        Some(("skipped", Some("not_utf8".into())))
    );
    assert_eq!(status("node_modules/pkg/ignored.sqlx"), None);
    assert_eq!(status(".hidden/ignored.sqlx"), None);
    assert_eq!(status("definitions/notes.txt"), None);
    let after = project.snapshot();
    for name in [
        "broken.sqlx",
        "mixed.sqlx",
        "latin1.sqlx",
        "ignored.sqlx",
        "notes.txt",
    ] {
        let was: Vec<_> = before.iter().filter(|(p, _)| p.ends_with(name)).collect();
        let now: Vec<_> = after.iter().filter(|(p, _)| p.ends_with(name)).collect();
        assert_eq!(was, now, "{name} must not change");
    }
    assert_eq!(doc.written, 3);
}

#[test]
fn a_byte_order_mark_and_crlf_line_endings_are_kept() {
    let project = Project::new();
    let source = "\u{feff}config { type: \"view\" }\r\nselect  1   as   one,\r\n   2 as two\r\nfrom ${ref(\"orders\")}\r\n";
    project.put("definitions/crlf.sqlx", source.as_bytes());
    let options = FileOptions {
        paths: vec![project.path("definitions/crlf.sqlx")],
        write: true,
        ..FileOptions::default()
    };
    let doc = format_files(&options).unwrap().report;
    assert_eq!(files_of(&doc), vec![("crlf.sqlx", "changed")]);
    let bytes = std::fs::read(project.path("definitions/crlf.sqlx")).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with("\u{feff}config { type: \"view\" }\r\n"));
    assert!(text.ends_with("FROM ${ref(\"orders\")}\r\n"));
    assert_eq!(text.matches("\r\n").count(), text.matches('\n').count());
    assert!(
        text.contains("SELECT\r\n    1 AS one,\r\n    2 AS two\r\n"),
        "{text:?}"
    );
}

#[test]
fn a_named_file_of_any_extension_is_read_and_a_folder_only_gives_sqlx() {
    let project = Project::new();
    project.put("scratch/query.sql", b"select  a,b from t\n");
    let options = FileOptions {
        paths: vec![project.path("scratch/query.sql")],
        ..FileOptions::default()
    };
    let doc = format_files(&options).unwrap().report;
    assert_eq!(files_of(&doc), vec![("query.sql", "changed")]);
    let folder = FileOptions {
        paths: vec![project.path("scratch")],
        ..FileOptions::default()
    };
    assert!(format_files(&folder).unwrap().report.files.is_empty());
}

// ------------------------------------------------------------------ fix

const JOIN_MODEL: &str = "config { type: \"view\" }\nSELECT o.id\nFROM ${ref(\"orders\")} o JOIN ${ref(\"customers\")} c ON o.customer_id = c.id\n";

#[test]
fn fix_edits_sqlx_files_in_place_and_keeps_every_template() {
    let project = Project::new();
    project.put("fixes/join.sqlx", JOIN_MODEL.as_bytes());
    let options = FileOptions {
        paths: vec![project.path("fixes")],
        ..FileOptions::default()
    };
    let none = kumosql_rewrite::UniqueKeys::new();
    let rules = vec!["AM05".to_string()];
    let diff = fix_files(&options, &rules, None, &none).unwrap();
    assert_eq!(diff.schema, "kumosql/fix/v1");
    let doc = diff.report;
    assert_eq!(doc.mode, "diff");
    assert_eq!(doc.files[0].applied, vec!["AM05"]);
    assert!(
        doc.diff.contains("+FROM ${ref(\"orders\")} o INNER JOIN"),
        "{}",
        doc.diff
    );
    assert_eq!(project.read("fixes/join.sqlx"), JOIN_MODEL);

    let written = fix_files(
        &FileOptions {
            write: true,
            ..options.clone()
        },
        &rules,
        None,
        &none,
    )
    .unwrap()
    .report;
    assert_eq!(written.written, 1);
    let now = project.read("fixes/join.sqlx");
    assert_eq!(template_spans(&now), template_spans(JOIN_MODEL));
    assert!(now.contains("INNER JOIN"));
    let again = fix_files(&options, &rules, None, &none).unwrap().report;
    assert!(!again.changed);
}

#[test]
fn fix_follows_the_selected_and_excluded_rules_of_the_sqlfluff() {
    let project = Project::new();
    project.put("fixes/join.sqlx", JOIN_MODEL.as_bytes());
    let options = FileOptions {
        paths: vec![project.path("fixes/join.sqlx")],
        sqlfluff: Some(project.path("pick.sqlfluff")),
        ..FileOptions::default()
    };
    let none = kumosql_rewrite::UniqueKeys::new();

    project.put("pick.sqlfluff", b"[sqlfluff]\nrules = AM05, LT01, AL01\n");
    let doc = fix_files(&options, &[], None, &none).unwrap().report;
    assert!(doc.changed);
    assert_eq!(doc.sqlfluff.applied_rules, vec!["AM05"]);
    let not_honored: Vec<&str> = doc
        .sqlfluff
        .not_honored
        .iter()
        .map(|n| n.rule.as_str())
        .collect();
    assert_eq!(not_honored, vec!["AL01", "LT01"]);

    project.put("pick.sqlfluff", b"[sqlfluff]\nexclude_rules = AM05\n");
    let doc = fix_files(&options, &[], None, &none).unwrap().report;
    assert!(!doc.changed);
    assert!(!doc.sqlfluff.applied_rules.contains(&"AM05".to_string()));

    // An explicit --rule beats the file.
    let doc = fix_files(&options, &["AM05".to_string()], None, &none)
        .unwrap()
        .report;
    assert!(doc.changed);
    assert_eq!(
        fix_files(&options, &["XX99".to_string()], None, &none)
            .unwrap_err()
            .kind,
        ErrorKind::BadArguments
    );
}

#[test]
fn fix_allows_st05_to_reorder_pure_relation_refs_while_preserving_am05() {
    let model = "config { type: \"view\" }\n\
        SELECT o.id, i.sku\n\
        FROM ${ref(\"orders\")} o\n\
        JOIN (SELECT order_id, sku FROM ${ref(\"items\")}) i ON o.id = i.order_id\n";
    let project = Project::new();
    project.put("fixes/st05.sqlx", model.as_bytes());
    let options = FileOptions {
        paths: vec![project.path("fixes/st05.sqlx")],
        write: true,
        ..FileOptions::default()
    };
    let none = kumosql_rewrite::UniqueKeys::new();
    let rules = vec!["ST05".to_string(), "AM05".to_string()];
    let doc = fix_files(&options, &rules, None, &none).unwrap().report;
    assert_eq!(doc.files[0].status, "changed", "{:?}", doc.files);
    assert_eq!(doc.files[0].applied, vec!["ST05", "AM05"]);
    assert_eq!(doc.written, 1);
    let after = project.read("fixes/st05.sqlx");
    assert!(after.contains("WITH "), "{after}");
    assert!(after.contains("INNER JOIN"), "{after}");
    // Exact same relation references exist (items lifted before orders).
    assert_eq!(after.matches("${ref(\"orders\")}").count(), 1);
    assert_eq!(after.matches("${ref(\"items\")}").count(), 1);
    assert!(after.find("${ref(\"items\")}").unwrap() < after.find("${ref(\"orders\")}").unwrap());
    // Config block preserved verbatim.
    assert!(after.starts_with("config { type: \"view\" }\n"));
}

#[test]
fn fix_check_exits_non_zero() {
    let project = Project::new();
    project.put("fixes/join.sqlx", JOIN_MODEL.as_bytes());
    let request = Request::FixFiles {
        files: FileOptions {
            paths: vec![project.path("fixes")],
            check: true,
            ..FileOptions::default()
        },
        rules: vec!["AM05".to_string()],
        schema: None,
        unique_keys: Default::default(),
    };
    let out = run(&request, false);
    assert_eq!(out.exit_code, EXIT_CHANGES);
    let doc: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["schema"], "kumosql/fix/v1");
}
