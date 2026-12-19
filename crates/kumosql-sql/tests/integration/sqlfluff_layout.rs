//! SQLFluff's own fail/fix cases for the layout rules LT03, LT06, LT07, LT10, LT11, LT13 and LT15 (MIT, vendored in
//! `tests/fixtures/sqlfluff`). The formatter lays SQL out from scratch rather than patching one rule at a time, so
//! its text need not equal SQLFluff's fix byte for byte; what each rule checks must hold on every output, the
//! output must keep the statement's meaning and be a fixed point, and named cases must equal SQLFluff's fix up to
//! keyword case and indentation width.

use kumosql_sql::formatting::{format_rules, format_sql, FormatPreferences};
use kumosql_sql::parser::parse_statements;
use kumosql_sql::printer::to_sql_compact;
use serde_json::Value;

fn cases() -> Vec<Value> {
    let text = include_str!("../fixtures/sqlfluff/layout-rule-cases.json");
    let data: Value = serde_json::from_str(text).unwrap();
    data["cases"].as_array().unwrap().clone()
}

fn same_meaning(a: &str, b: &str) {
    let left = parse_statements(a).unwrap();
    let right =
        parse_statements(b).unwrap_or_else(|e| panic!("formatted SQL does not parse: {e}\n{b}"));
    assert_eq!(left.len(), right.len(), "\n{a}\n---\n{b}");
    for (x, y) in left.iter().zip(&right) {
        assert_eq!(
            to_sql_compact(x).to_uppercase(),
            to_sql_compact(y).to_uppercase(),
            "\n{a}\n---\n{b}"
        );
    }
}

/// The text of a line without a trailing `--` comment.
fn code_of(line: &str) -> &str {
    match line.find("--") {
        Some(i) => line[..i].trim_end(),
        None => line.trim_end(),
    }
}

/// What the rule checks, on formatted text (SQLFluff's default configuration).
fn rule_holds(rule: &str, out: &str) -> Result<(), String> {
    let lines: Vec<&str> = out.lines().collect();
    match rule {
        "LT03" => {
            // binary operators lead their line: no line of code ends with one
            for line in &lines {
                let code = code_of(line);
                let upper = code.to_uppercase();
                let trailing = [
                    " AND", " OR", " +", " -", " *", " /", " ||", " =", " <", " >", "|>",
                ]
                .iter()
                .any(|op| upper.ends_with(op));
                if trailing && !code.trim().is_empty() {
                    return Err(format!("operator ends a line: {line:?}"));
                }
            }
            Ok(())
        }
        "LT06" => {
            if out.contains("SUM (") || out.contains("sum (") {
                Err("a function name is followed by a space".into())
            } else {
                Ok(())
            }
        }
        "LT07" => {
            // the bracket closing the last CTE (the line before the main SELECT) is alone on its line
            for (i, line) in lines.iter().enumerate() {
                let next_is_select = lines
                    .get(i + 1)
                    .is_some_and(|n| n.trim_start().to_uppercase().starts_with("SELECT"));
                let code = code_of(line).trim();
                if next_is_select && code.ends_with(')') && code != ")" {
                    return Err(format!("CTE bracket closes mid-line: {line:?}"));
                }
            }
            Ok(())
        }
        "LT10" => {
            // DISTINCT / ALL right after SELECT stay on its line
            for line in &lines {
                let t = line.trim_start().to_uppercase();
                if t.starts_with("DISTINCT") || (t.starts_with("ALL ") && !t.starts_with("ALL)")) {
                    return Err(format!("select modifier on its own line: {line:?}"));
                }
            }
            Ok(())
        }
        "LT11" => {
            // set operators are alone on their line
            for line in &lines {
                let words: Vec<String> = code_of(line)
                    .split_whitespace()
                    .map(str::to_uppercase)
                    .collect();
                let has_set_op = words
                    .iter()
                    .any(|w| ["UNION", "INTERSECT", "EXCEPT"].contains(&w.as_str()));
                let only_op = words.iter().all(|w| {
                    ["UNION", "INTERSECT", "EXCEPT", "ALL", "DISTINCT"].contains(&w.as_str())
                });
                if has_set_op && !only_op {
                    return Err(format!("set operator shares its line: {line:?}"));
                }
            }
            Ok(())
        }
        "LT13" => {
            if out.starts_with(char::is_whitespace) {
                Err("the text begins with whitespace".into())
            } else {
                Ok(())
            }
        }
        "LT15" => {
            // at most one blank line inside a statement and two between statements (SQLFluff's defaults)
            if out.contains("\n\n\n\n") {
                return Err("more than two consecutive blank lines".into());
            }
            for statement in out.split(';') {
                let body = statement.trim();
                if body.contains("\n\n\n") {
                    return Err(format!(
                        "more than one blank line inside a statement: {body:?}"
                    ));
                }
            }
            Ok(())
        }
        other => panic!("no check for {other}"),
    }
}

/// Text compared without keyword case, indentation width or trailing whitespace. A clause keyword alone on its line
/// joins a single item on the next one (SQLFluff's fix for one rule leaves `SELECT`/`FROM` where they were; the
/// formatter also applies LT09 and keeps a single target on the keyword's line).
fn shape(text: &str) -> Vec<String> {
    let lines: Vec<String> = text
        .trim_end()
        .lines()
        .map(|l| l.trim().to_uppercase())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        let next = lines.get(i + 1);
        let alone = ["SELECT", "FROM", "WHERE"].contains(&line.as_str());
        let single = next.is_some_and(|n| !n.ends_with(',') && !n.starts_with("--"));
        let after_list = !lines.get(i + 2).is_some_and(|n| n.starts_with(','));
        if alone && single && after_list {
            out.push(format!("{line} {}", next.unwrap()));
            i += 2;
        } else {
            out.push(line.clone());
            i += 1;
        }
    }
    out
}

#[test]
fn the_new_layout_rules_are_listed() {
    let codes: Vec<&str> = format_rules().iter().map(|r| r.code).collect();
    for code in ["LT03", "LT06", "LT07", "LT10", "LT11", "LT13", "LT15"] {
        assert!(codes.contains(&code), "{code} missing from {codes:?}");
    }
    let lt03 = format_rules()
        .into_iter()
        .find(|r| r.code == "LT03")
        .unwrap();
    assert_eq!(lt03.name, "layout.operators");
    assert!(lt03.groups.contains(&"layout"));
}

#[test]
fn every_sqlfluff_case_ends_up_following_its_rule() {
    let prefs = FormatPreferences::default();
    let all = cases();
    assert!(all.len() >= 35, "{}", all.len());
    let mut by_rule = std::collections::BTreeMap::new();
    for case in &all {
        let id = case["id"].as_str().unwrap();
        let rule = case["rule"].as_str().unwrap();
        let fail = case["fail"].as_str().unwrap();
        let out = format_sql(fail, &prefs).unwrap_or_else(|e| panic!("{id}: {e}"));
        rule_holds(rule, &out).unwrap_or_else(|e| panic!("{id}: {e}\n{out}"));
        same_meaning(fail, &out);
        assert_eq!(
            format_sql(&out, &prefs).unwrap(),
            out,
            "{id}: not a fixed point"
        );
        // the input SQLFluff calls fixed also follows the rule once formatted
        let fixed = case["fix"].as_str().unwrap();
        let fixed_out = format_sql(fixed, &prefs).unwrap();
        rule_holds(rule, &fixed_out).unwrap_or_else(|e| panic!("{id} (fix): {e}\n{fixed_out}"));
        *by_rule.entry(rule.to_string()).or_insert(0) += 1;
    }
    for rule in ["LT03", "LT06", "LT07", "LT10", "LT11", "LT13", "LT15"] {
        assert!(
            by_rule.contains_key(rule),
            "no case for {rule}: {by_rule:?}"
        );
    }
}

#[test]
fn named_cases_equal_sqlfluffs_fix_up_to_case_and_indentation() {
    let prefs = FormatPreferences::default();
    for id in [
        "LT03/fails_on_after_with_comment_order_preserved",
        "LT03/test_fail_bigquery_pipe_operator_trailing",
        "LT03/test_fail_bigquery_pipe_operator_inline",
        "LT03/test_fail_bigquery_pipe_operator_standalone",
        "LT06/simple_fail",
        "LT10/test_fail_distinct_on_next_line_2",
        "LT10/test_fail_distinct_on_next_line_3",
        "LT11/test_fail_simple_fix_union_all_before_and_after",
        "LT11/test_fail_simple_fix_bigquery_intersect_distinct_before_and_after",
        "LT13/test_fail_leading_whitespace_comment",
    ] {
        let case = cases()
            .into_iter()
            .find(|c| c["id"] == id)
            .unwrap_or_else(|| panic!("no case {id}"));
        let out = format_sql(case["fail"].as_str().unwrap(), &prefs).unwrap();
        // SQLFluff keeps `select ... from` on the lines it found them; the formatter puts FROM on its own line
        let want: Vec<String> = shape(case["fix"].as_str().unwrap())
            .into_iter()
            .flat_map(|l| match l.find(" FROM ") {
                Some(i) if l.starts_with("SELECT ") => {
                    vec![l[..i].to_string(), l[i + 1..].to_string()]
                }
                _ => vec![l],
            })
            .collect();
        assert_eq!(shape(&out), want, "{id}\n{out}");
    }
}

#[test]
fn excluding_the_operator_rule_keeps_the_comment_where_it_was() {
    let sql = "select a AND -- note\n b from foo";
    let on = format_sql(sql, &FormatPreferences::default()).unwrap();
    assert_eq!(on, "SELECT a -- note\n  AND b\nFROM foo");
    let mut prefs = FormatPreferences::default();
    prefs.exclude_rules.push("LT03".into());
    let off = format_sql(sql, &prefs).unwrap();
    assert_eq!(off, "SELECT a AND -- note\n  b\nFROM foo");
    // a pipe operator and a comparison lead their line too
    let piped = format_sql(
        "FROM t |> -- keep the recent rows\nWHERE x >= -- floor\n 5",
        &FormatPreferences::default(),
    )
    .unwrap();
    assert_eq!(
        piped,
        "FROM t -- keep the recent rows\n|> WHERE x -- floor\n  >= 5"
    );
    // `*` as a wildcard is not an operator: the comment stays after it
    let star = format_sql(
        "SELECT * -- every column\nFROM t",
        &FormatPreferences::default(),
    )
    .unwrap();
    assert_eq!(star, "SELECT * -- every column\nFROM t");
}
