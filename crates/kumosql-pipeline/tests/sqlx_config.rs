//! The SQLX config code mod, checked on exact bytes (port of KumoSQL's test_sqlx_config.py): an
//! edit changes only the text it means to, inside the config block, and keeps the file's line
//! ends, BOM, indentation, quotes and trailing-comma habit.

use kumosql_pipeline::sqlx_config::*;

fn edit(text: &[u8], command: &str) -> FileResult {
    edit_file(
        text,
        "definitions/m.sqlx",
        &parse_command(command, false).unwrap(),
        3,
    )
}

fn after(text: &str, command: &str) -> String {
    let result = edit(text.as_bytes(), command);
    assert_eq!(result.status, "changed", "{}: {}", command, result.reason);
    String::from_utf8(result.after).unwrap()
}

#[test]
fn one_line_block_gets_an_inline_label() {
    let text = "config { type: \"table\", schema: \"mart\" }\nSELECT 1 AS x\n";
    assert_eq!(
        after(text, "labels.team = \"finance\""),
        "config { type: \"table\", schema: \"mart\", bigquery: { labels: { team: \"finance\" } } }\nSELECT 1 AS x\n"
    );
}

#[test]
fn multi_line_block_without_trailing_commas_adds_a_comma_to_the_last_member() {
    let text = "config {\n  type: \"view\",\n  schema: \"mart\" // reporting\n}\nSELECT 1\n";
    assert_eq!(
        after(text, "labels.team = \"finance\""),
        "config {\n  type: \"view\",\n  schema: \"mart\", // reporting\n  bigquery: {\n    labels: {\n      team: \"finance\"\n    }\n  }\n}\nSELECT 1\n"
    );
}

#[test]
fn trailing_commas_four_spaces_and_single_quotes_are_matched() {
    let text = "config {\n    type: 'table',\n    tags: ['daily'],\n}\nSELECT 1\n";
    assert_eq!(
        after(text, "labels.team = \"finance\""),
        "config {\n    type: 'table',\n    tags: ['daily'],\n    bigquery: {\n        labels: {\n            team: 'finance',\n        },\n    },\n}\nSELECT 1\n"
    );
}

#[test]
fn tabs_and_quoted_keys_are_matched() {
    let text = "config {\n\t\"type\": \"table\",\n\t\"bigquery\": {\n\t\t\"partitionBy\": \"DATE(ts)\"\n\t}\n}\nSELECT 1\n";
    assert_eq!(
        after(text, "labels.team = \"finance\""),
        "config {\n\t\"type\": \"table\",\n\t\"bigquery\": {\n\t\t\"partitionBy\": \"DATE(ts)\",\n\t\t\"labels\": {\n\t\t\t\"team\": \"finance\"\n\t\t}\n\t}\n}\nSELECT 1\n"
    );
}

#[test]
fn existing_labels_get_a_new_key_and_a_changed_value_keeps_its_quote() {
    let text = "config {\n  type: \"table\",\n  bigquery: {\n    labels: { env: 'dev', team: 'ops' },\n    clusterBy: [\"id\"],\n  },\n}\nSELECT 1\n";
    assert_eq!(
        after(text, "labels.team = \"finance\""),
        text.replace("team: 'ops'", "team: 'finance'")
    );
    assert_eq!(
        after(text, "labels.\"cost-center\" = \"c1\""),
        text.replace("team: 'ops' }", "team: 'ops', 'cost-center': 'c1' }")
    );
}

#[test]
fn crlf_files_keep_crlf_and_a_bom_is_kept() {
    let text = "config {\r\n  type: \"table\",\r\n  tags: [\"a\"]\r\n}\r\nSELECT 1\r\nFROM x\r\n";
    let out = after(text, "labels.team = \"finance\"; tags += \"b\"");
    assert!(!out.replace("\r\n", "").contains('\n'));
    assert_eq!(
        out,
        "config {\r\n  type: \"table\",\r\n  tags: [\"a\", \"b\"],\r\n  bigquery: {\r\n    labels: {\r\n      team: \"finance\"\r\n    }\r\n  }\r\n}\r\nSELECT 1\r\nFROM x\r\n"
    );
    assert_eq!(
        edit(text.as_bytes(), "labels.team = \"finance\"").line_ends,
        "crlf"
    );
    let data = b"\xef\xbb\xbfconfig { type: \"table\" }\nSELECT 1\n";
    let result = edit(data, "tags += \"x\"");
    assert!(result.bom);
    assert_eq!(
        result.after,
        b"\xef\xbb\xbfconfig { type: \"table\", tags: [\"x\"] }\nSELECT 1\n"
    );
}

#[test]
fn an_empty_block_and_an_empty_multi_line_object() {
    assert_eq!(
        after("config {}\nSELECT 1", "tags += \"x\""),
        "config { tags: [\"x\"] }\nSELECT 1"
    );
    let text = "config {\n  type: 'table',\n  bigquery: {\n  },\n}\nSELECT 1";
    assert_eq!(
        after(text, "labels.team = 'f'"),
        "config {\n  type: 'table',\n  bigquery: {\n    labels: {\n      team: 'f',\n    },\n  },\n}\nSELECT 1"
    );
}

#[test]
fn comment_lines_and_block_comments_stay_where_they_are() {
    let text = "config {\n  type: \"table\", /* a block\n  comment */\n  // tags: [\"old\"],\n  schema: \"s\"\n  // the end\n}\nSELECT 1\n";
    assert_eq!(
        after(text, "tags += \"x\""),
        "config {\n  type: \"table\", /* a block\n  comment */\n  // tags: [\"old\"],\n  schema: \"s\",\n  tags: [\"x\"]\n  // the end\n}\nSELECT 1\n"
    );
}

#[test]
fn values_of_every_kind_and_multi_line_replacements() {
    let text = "config {\n  type: \"table\",\n  disabled: false,\n  columns: {\n    id: \"the id\",\n  },\n}\nSELECT 1";
    assert_eq!(
        after(text, "disabled = true"),
        text.replace("false", "true")
    );
    assert_eq!(
        after(text, "bigquery.partitionExpirationDays = 30"),
        text.replace(
            "  },\n}",
            "  },\n  bigquery: {\n    partitionExpirationDays: 30,\n  },\n}"
        )
    );
    assert_eq!(
        after(text, "columns = {id: \"key\", ts: \"time\"}"),
        text.replace(
            "{\n    id: \"the id\",\n  }",
            "{\n    id: \"key\",\n    ts: \"time\",\n  }"
        )
    );
    assert_eq!(
        after(text, "description = \"It's \\\"quoted\\\"\""),
        text.replace(
            "  },\n}",
            "  },\n  description: \"It's \\\"quoted\\\"\",\n}"
        )
    );
}

#[test]
fn an_edit_that_touches_a_computed_part_is_refused() {
    for (config, command, reason) in [
        (
            "{ type: \"table\", bigquery: sharedOptions }",
            "labels.team = \"x\"",
            "bigquery is computed (a variable: sharedOptions)",
        ),
        (
            "{ type: \"table\", bigquery: { ...base, labels: {} } }",
            "labels.team = \"x\"",
            "bigquery holds a spread",
        ),
        (
            "{ type: \"table\", bigquery: { labels: constants.LABELS } }",
            "labels.team = \"x\"",
            "bigquery.labels is computed",
        ),
        (
            "{ type: \"table\", description: `as of ${vars.day}` }",
            "description = \"x\"",
            "a template literal with ${...}",
        ),
        (
            "{ type: \"table\", tags: [\"a\", constants.T] }",
            "tags += \"b\"",
            "tags holds a computed entry",
        ),
        (
            "{ type: \"table\", tags: base.concat([\"a\"]) }",
            "tags -= \"a\"",
            "tags is computed (a function call",
        ),
        (
            "{ type: \"table\", tags: [\"a\"], tags: [\"b\"] }",
            "tags += \"c\"",
            "tags is written twice",
        ),
        (
            "{ type: dataform.projectConfig.vars.kind }",
            "tags += \"c\"",
            "type is computed (a variable",
        ),
    ] {
        let result = edit(format!("config {config}\nSELECT 1").as_bytes(), command);
        assert_eq!(result.status, "refused", "{config}");
        assert!(
            result.reason.contains(reason),
            "{config}: {}",
            result.reason
        );
        assert!(result.after.is_empty());
    }
    let text = "config {\n  type: \"table\",\n  schema: dataform.projectConfig.vars.mart,\n  tags: [\"a\"],\n}\nSELECT ${ref(\"x\")}";
    assert_eq!(
        after(text, "tags += \"b\""),
        text.replace("[\"a\"]", "[\"a\", \"b\"]")
    );
}

#[test]
fn unreadable_blocks_and_files_are_refused_with_the_reason() {
    let reason = |text: &[u8]| edit(text, "tags += \"x\"").reason;
    assert!(reason(b"config { type: 'table' tags: [] }\nSELECT 1")
        .contains("could not be read: expected ',' between two values"));
    assert!(reason(b"config { schema: vars.s tags: [] }\nSELECT 1")
        .contains("expected ',' before the next key"));
    assert!(
        reason(b"config { tags: ['a' 'b'] }\nSELECT 1").contains("expected ',' between two values")
    );
    assert!(reason(b"config { type: 'table'; }\nSELECT 1").contains("expected ',' or '}'"));
    assert_eq!(
        edit(
            b"config { type: 'table', name: x ? 'a' : 'b' }\nSELECT 1",
            "tags += \"x\""
        )
        .status,
        "changed"
    );
    assert!(
        reason(b"config { description: 'a\nb' }\nSELECT 1").contains("line break inside a string")
    );
    assert!(reason(b"config { type: 'table' }\n-- caf\xe9\n").starts_with("not UTF-8"));
    assert!(reason(b"SELECT 1").starts_with("no config block"));
}

const ASSERTION: &str = "config {\n  type: \"assertion\",\n  tags: [\"dq\"],\n}\nSELECT * FROM ${ref(\"t\")} WHERE id IS NULL\n";
const TABLE_WITH_ASSERTIONS: &str = "config {\n  type: \"table\",\n  assertions: {\n    uniqueKey: [\"id\"],\n    nonNull: [\"id\"]\n  },\n  tags: [\"daily\"]\n}\nSELECT 1 AS id\n";

#[test]
fn assertion_files_and_inline_assertions() {
    let result = edit(ASSERTION.as_bytes(), "tags += \"finance\"");
    assert_eq!(
        (result.status.as_str(), result.category.as_str()),
        ("skipped", "assertion")
    );
    assert_eq!(
        edit(
            ASSERTION.as_bytes(),
            "tags += \"finance\" where name ~ \".\""
        )
        .status,
        "skipped"
    );
    assert_eq!(
        edit(
            ASSERTION.as_bytes(),
            "tags += \"finance\" where not type in (table)"
        )
        .status,
        "skipped"
    );
    let named = edit(
        ASSERTION.as_bytes(),
        "tags += \"finance\" where type in (table, assertion)",
    );
    assert_eq!(named.status, "changed");
    assert!(String::from_utf8(named.after)
        .unwrap()
        .contains("[\"dq\", \"finance\"]"));
    let out = after(TABLE_WITH_ASSERTIONS, "labels.team = \"f\"; tags += \"x\"");
    assert!(
        out.contains("  assertions: {\n    uniqueKey: [\"id\"],\n    nonNull: [\"id\"]\n  },\n")
    );
    assert_eq!(
        after(TABLE_WITH_ASSERTIONS, "assertions.nonNull += \"ts\"").replacen(
            "[\"id\", \"ts\"]",
            "[\"id\"]",
            1
        ),
        TABLE_WITH_ASSERTIONS
    );
}

#[test]
fn labels_and_the_top_level_labels_member() {
    let operations = "config { type: \"operations\", hasOutput: true }\nCREATE TABLE x AS SELECT 1";
    let result = edit(operations.as_bytes(), "labels.team = \"f\"");
    assert_eq!(
        (result.status.as_str(), result.category.as_str()),
        ("skipped", "labels-type")
    );
    assert_eq!(
        edit(operations.as_bytes(), "bigquery.labels.team = \"f\"").status,
        "changed"
    );
    assert_eq!(
        edit(
            b"config { type: \"incremental\" }\nSELECT 1",
            "labels.team = \"f\""
        )
        .status,
        "changed"
    );
    let text = "config { type: \"table\", labels: { team: \"a\" } }\nSELECT 1";
    let ambiguous = edit(text.as_bytes(), "labels.team = \"b\"");
    assert!(ambiguous.status == "refused" && ambiguous.reason.contains("ambiguous"));
    assert_eq!(
        after(text, "config.labels.team = \"b\""),
        text.replace("\"a\"", "\"b\"")
    );
    assert!(after(text, "bigquery.labels.team = \"b\"")
        .ends_with("labels: { team: \"a\" }, bigquery: { labels: { team: \"b\" } } }\nSELECT 1"));
}

#[test]
fn tags_add_and_remove_are_idempotent() {
    let text = "config {\n  type: \"table\",\n  tags: [\n    \"a\",\n    \"old\",\n    \"b\"\n  ]\n}\nSELECT 1";
    let once = after(text, "tags += \"x\"");
    assert_eq!(once, text.replace("\"b\"\n", "\"b\",\n    \"x\"\n"));
    assert_eq!(edit(once.as_bytes(), "tags += \"x\"").status, "unchanged");
    let removed = after(text, "tags -= \"old\"");
    assert_eq!(removed, text.replace("    \"old\",\n", ""));
    assert_eq!(
        edit(removed.as_bytes(), "tags -= \"old\"").status,
        "unchanged"
    );
    assert_eq!(
        after(text, "tags -= \"b\""),
        text.replace("\"old\",\n    \"b\"\n", "\"old\"\n")
    );
    assert_eq!(
        after("config { tags: [\"a\", \"b\", \"a\"] }", "tags -= \"a\""),
        "config { tags: [\"b\"] }"
    );
    assert_eq!(
        after("config { tags: [\"a\",] }", "tags += \"b\""),
        "config { tags: [\"a\", \"b\",] }"
    );
    assert_eq!(
        after("config { tags: [\"a\", \"b\",] }", "tags -= \"b\""),
        "config { tags: [\"a\",] }"
    );
    assert_eq!(
        after("config { tags: \"a\" }", "tags += \"b\""),
        "config { tags: [\"a\", \"b\"] }"
    );
    assert_eq!(
        after("config { tags: \"a\" }", "tags -= \"a\""),
        "config { tags: [] }"
    );
    assert_eq!(
        after("config { tags: [\n  'a'\n] }", "tags -= \"a\""),
        "config { tags: [] }"
    );
    assert_eq!(
        edit(b"config { tags: \"a\" }", "tags += \"a\"").status,
        "unchanged"
    );
}

#[test]
fn delete_removes_a_member_and_keeps_the_comma_habit() {
    let text = "config {\n  type: \"table\",\n  bigquery: {\n    labels: {\n      tmp: \"1\", // temporary\n      team: \"f\"\n    }\n  }\n}\nSELECT 1";
    assert_eq!(
        after(text, "delete labels.tmp"),
        text.replace("      tmp: \"1\", // temporary\n", "")
    );
    assert_eq!(
        after(text, "delete labels.team"),
        text.replace(
            "\"1\", // temporary\n      team: \"f\"\n",
            "\"1\" // temporary\n"
        )
    );
    assert_eq!(
        after("config { a: 1, b: 2, c: 3 }", "delete config.b"),
        "config { a: 1, c: 3 }"
    );
    assert_eq!(
        after("config { a: 1, b: 2 }", "delete config.b"),
        "config { a: 1 }"
    );
    assert_eq!(
        after(
            "config { type: \"table\", bigquery: { labels: { tmp: \"x\" } } }",
            "delete labels.tmp"
        ),
        "config { type: \"table\", bigquery: { labels: {} } }"
    );
    assert_eq!(
        edit(text.as_bytes(), "delete labels.missing").status,
        "unchanged"
    );
    assert_eq!(
        edit(b"config { tags: vars.t }", "delete tags").status,
        "refused"
    );
}

#[test]
fn a_no_op_leaves_the_bytes_alone() {
    let text = "config {\r\n  type: 'table',\r\n  bigquery: { labels: { team: 'finance' } },\r\n}\r\nSELECT 1";
    let result = edit(
        text.as_bytes(),
        "labels.team = \"finance\"; tags -= \"missing\"",
    );
    assert_eq!(result.status, "unchanged");
    assert!(result.after.is_empty());
}

#[test]
fn bad_commands_say_what_is_wrong() {
    for (command, message) in [
        ("tags", "expected =, += or -= after tags"),
        ("tags += [\"a\"]", "+= and -= take one string or number"),
        (
            "tags = x where type in (tabel)",
            "is not a Dataform action type",
        ),
        ("tags = x where name ~ \"(\"", "not a regular expression"),
        ("config = 1", "a path names a key inside the config block"),
        ("tags = vars.x", "a value must be written out"),
    ] {
        let error = parse_command(command, false).unwrap_err().to_string();
        assert!(error.contains(message), "{command}: {error}");
    }
}

// ------------------------------------------------------------------ KumoSQL #971

#[test]
fn negated_type_filters_do_not_unlock_assertion_files() {
    for where_ in [
        "type != assertion",
        "type not in (assertion)",
        "not (type = assertion)",
        "type != assertion or tags has \"dq\"",
        "type not in (assertion) or tags has \"dq\"",
        "not (type = assertion) or tags has \"dq\"",
    ] {
        let command = format!("tags += \"finance\" where {where_}");
        assert!(
            !parse_command(&command, false).unwrap().names_assertions(),
            "{where_}"
        );
        let result = edit(ASSERTION.as_bytes(), &command);
        assert_eq!(
            (result.status.as_str(), result.category.as_str()),
            ("skipped", "assertion"),
            "{where_}: {}",
            result.reason
        );
    }
    for where_ in [
        "type = assertion",
        "type in (table, assertion)",
        "not (type != assertion)",
    ] {
        let command = format!("tags += \"finance\" where {where_}");
        assert!(
            parse_command(&command, false).unwrap().names_assertions(),
            "{where_}"
        );
        let result = edit(ASSERTION.as_bytes(), &command);
        assert_eq!(result.status, "changed", "{where_}: {}", result.reason);
    }
}

#[test]
fn apply_saved_plan_rejects_backslashes_drives_and_escaping_paths() {
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join("definitions")).unwrap();
    let inside = "config { type: \"table\" }\nSELECT 1\n";
    std::fs::write(root.join("definitions/a.sqlx"), inside).unwrap();
    let outside = dir.path().join("outside.sqlx");
    std::fs::write(&outside, "config { type: \"table\" }\nSELECT 2\n").unwrap();
    let outside_bytes = std::fs::read(&outside).unwrap();
    let sha = |data: &[u8]| hex::encode(Sha256::digest(data));
    let command = parse_command("tags += \"x\"", false).unwrap();
    let outside_after = edit_file(&outside_bytes, "outside.sqlx", &command, 3).sha256_after;
    let saved = |path: &str, before: &str, after: &str| {
        serde_json::json!({"kind": PLAN_KIND, "version": PLAN_VERSION, "command": "tags += \"x\"",
                           "files": [{"path": path, "sha256": before, "sha256_after": after}]})
    };
    let drive = dir
        .path()
        .components()
        .next()
        .and_then(|c| match c {
            std::path::Component::Prefix(p) => Some(p.as_os_str().to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap_or_else(|| "C:".into());
    for bad in [
        "..\\outside.sqlx".to_string(),
        "definitions\\a.sqlx".to_string(),
        "definitions\\..\\..\\outside.sqlx".to_string(),
        "C:definitions/a.sqlx".to_string(),
        format!("{drive}\\outside.sqlx"),
        "D:/outside.sqlx".to_string(),
        "/outside.sqlx".to_string(),
        "definitions/../../outside.sqlx".to_string(),
        "./definitions/a.sqlx".to_string(),
        "definitions//a.sqlx".to_string(),
        "definitions/a.sqlx\0".to_string(),
        String::new(),
    ] {
        let (written, _) =
            apply_saved_plan(&root, &saved(&bad, &sha(&outside_bytes), &outside_after)).unwrap();
        assert_eq!(written.len(), 1, "{bad:?}");
        assert!(
            !written[0].ok && written[0].reason.contains("not a path inside the project"),
            "{bad:?}: {:?}",
            written[0]
        );
        assert_eq!(std::fs::read(&outside).unwrap(), outside_bytes, "{bad:?}");
    }

    // a plain path inside the project is still applied
    let inside_after = edit_file(inside.as_bytes(), "definitions/a.sqlx", &command, 3).sha256_after;
    let (written, _) = apply_saved_plan(
        &root,
        &saved("definitions/a.sqlx", &sha(inside.as_bytes()), &inside_after),
    )
    .unwrap();
    assert!(written[0].ok, "{:?}", written[0]);

    // a link inside the project to a file outside it is refused too
    let link = root.join("definitions/escape.sqlx");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let linked = false;
    if !linked {
        return; // no right to make links here (Windows without developer mode)
    }
    let (written, _) = apply_saved_plan(
        &root,
        &saved(
            "definitions/escape.sqlx",
            &sha(&outside_bytes),
            &outside_after,
        ),
    )
    .unwrap();
    assert!(
        !written[0].ok && written[0].reason.contains("not a path inside the project"),
        "{:?}",
        written[0]
    );
    assert_eq!(std::fs::read(&outside).unwrap(), outside_bytes);
}
