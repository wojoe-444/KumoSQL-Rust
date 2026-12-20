//! Opt-in observation producer for experiments/check_lean.py. Only sizes,
//! flags and synthetic integer results enter the Lean source.
use kumosql_eval::{evaluate, Database, EvalOptions, Table, Value};
use kumosql_sql::{
    decode_sqlx_bytes, format_sql, parse_script, parse_statement, parser::parse_statements_strict,
    restore_sqlx, split_sqlx_sections, sqlx::mask_sqlx_with_spans, to_sql, tokenize_with_trivia,
    validate_readonly_query_with_max, FormatPreferences, Statement,
};
use std::path::Path;
use std::process::Command;

#[path = "../lean_behavior/decimals.rs"]
mod decimals;

#[path = "../lean_behavior/windows.rs"]
mod windows;

fn observe(file: usize, sql: &str, load_operation: bool) -> [usize; 5] {
    let sections = split_sqlx_sections(sql);
    let script = parse_script(sql);
    let formatted = format_sql(sql, &FormatPreferences::default());
    let report =
        kumosql_sql::formatting::format_with_diagnostics(sql, &FormatPreferences::default());
    // Preserve text equality without putting any fixture text into the proof.
    let texts = [sql, "", formatted.as_deref().unwrap_or(sql), &report.sql];
    let id = |text: &str| texts.iter().position(|s| *s == text).unwrap();
    let result = formatted
        .as_ref()
        .map_or_else(|_| "none".to_owned(), |s| format!("(some {})", id(s)));
    println!(
        "LEAN example : Front.report {} {} {} {result} = ({}, {}) := by decide",
        id(sql),
        id(""),
        sql.trim().is_empty(),
        id(&report.sql),
        report.changed
    );
    if load_operation {
        assert!(matches!(report.diagnostics.as_slice(), [d] if d.code == "format_changed_meaning"));
        assert!(report.sql == sql && !report.changed && report.kept_statements == 0);
        assert!(
            matches!(&formatted, Err(kumosql_sql::SqlError::Format(reason))
                if reason.starts_with("formatting would change how the SQL parses")),
            "expected LOAD DATA layout refusal for fixture {file}"
        );
    }
    let strict = parse_statements_strict(sql);
    let classified = match &strict {
        Err(_) => "none".to_owned(),
        Ok(statements) => {
            let flags: Vec<_> = statements
                .iter()
                .map(|s| matches!(s, Statement::Query(_)) && !s.contains_dml_or_ddl())
                .collect();
            format!("(some {flags:?})")
        }
    };
    let chars = sql.chars().count();
    for limit in [chars.saturating_sub(1), chars, 20_000] {
        let accepted = validate_readonly_query_with_max(sql, limit).is_ok();
        println!(
            "LEAN example : Front.allow {chars} {limit} {} (Front.single {classified}) = {accepted} := by decide",
            !sql.trim().is_empty()
        );
    }
    if let Ok(tokens) = tokenize_with_trivia(sql) {
        let mut cursor = 0;
        for t in tokens {
            assert!(
                cursor == t.span.start && sql.get(cursor..t.span.end) == Some(&t.text),
                "lexer partition {file}"
            );
            cursor = t.span.end;
        }
        assert_eq!(cursor, sql.len());
    }
    if let Ok(parsed) = &script {
        assert_eq!(parsed.tokens.len(), parsed.roles.len());
        assert_eq!(parsed.statements.len(), parsed.spans.len());
        for t in &parsed.tokens {
            assert!(
                !t.span.is_empty() && sql.get(t.span.start..t.span.end) == Some(&t.text),
                "token source {file}"
            );
        }
        for stmt in &parsed.statements {
            assert!(
                parse_statement(&to_sql(stmt)).as_ref() == Ok(stmt),
                "printer {file}"
            );
        }
    }
    if let Ok(text) = &formatted {
        assert!(
            format_sql(text, &FormatPreferences::default()).as_ref() == Ok(text),
            "format fixed point {file}"
        );
    }
    let mut masks = 0;
    if let Ok(parts) = &sections {
        let mut spans = Vec::new();
        for part in parts {
            let span = part.span;
            assert!(
                sql.get(span.start..span.end) == Some(&part.text),
                "slice {file}"
            );
            spans.push(format!(
                "⟨{}, {}, {}, {}⟩",
                span.start,
                span.end,
                part.text.len(),
                part.is_block()
            ));
            if part.is_block() {
                continue;
            }
            let (masked, map) =
                mask_sqlx_with_spans(&part.text).unwrap_or_else(|_| panic!("mask {file}"));
            assert!(
                restore_sqlx(&masked, &masked.masked).as_ref() == Ok(&part.text),
                "restore {file}"
            );
            let mut source = 0;
            let mut pos = 0;
            for item in &masked.restorations {
                masks += 1;
                let gap = item.span.start - source;
                let start = pos + gap;
                assert!(part.text.get(source..item.span.start) == masked.masked.get(pos..start));
                for i in 0..gap {
                    assert_eq!(map.original_offset(pos + i), source + i);
                }
                assert!(!part.text.contains(&item.token));
                assert_eq!(masked.masked.matches(&item.token).count(), 1);
                assert!(part.text.get(item.span.start..item.span.end) == Some(&item.original));
                // The SQLX diagnostic map has exactly one plateau per substitution.
                pos = start;
                while pos < masked.masked.len() && map.original_offset(pos) == item.span.start {
                    pos += 1;
                }
                assert!(masked
                    .masked
                    .get(start..pos)
                    .is_some_and(|s| s.contains(&item.token)));
                source = item.span.end;
                assert_eq!(map.original_offset(pos), source);
            }
            assert!(part.text.get(source..) == masked.masked.get(pos..));
            for i in 0..=part.text.len() - source {
                assert_eq!(map.original_offset(pos + i), source + i);
            }
        }
        println!(
            "LEAN example : Front.partition {} [{}] = true := by decide",
            sql.len(),
            spans.join(", ")
        );
        if let Ok(text) = &formatted {
            let after =
                split_sqlx_sections(text).unwrap_or_else(|_| panic!("formatted sections {file}"));
            let blocks = |p: &kumosql_sql::SqlxSection| {
                p.is_block().then(|| (p.kind.clone(), p.text.clone()))
            };
            assert!(
                parts
                    .iter()
                    .filter_map(blocks)
                    .eq(after.iter().filter_map(blocks)),
                "blocks {file}"
            );
        }
    }
    [
        sections.is_ok() as usize,
        script.is_ok() as usize,
        formatted.is_ok() as usize,
        validate_readonly_query_with_max(sql, 20_000).is_ok() as usize,
        masks,
    ]
}

#[test]
#[ignore = "run with experiments/check_lean.py from a Git checkout"]
fn repository_sql() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = Command::new("git")
        .current_dir(&root)
        .args(["ls-files", "-z", "--", "*.sql", "*.sqlx"])
        .output()
        .unwrap();
    assert!(files.status.success());
    let mut totals = [0; 5];
    let mut count = 0;
    for name in files.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let path = root.join(std::str::from_utf8(name).unwrap());
        assert!(path.is_file() && !path.is_symlink());
        let sql = decode_sqlx_bytes(&std::fs::read(path).unwrap());
        // These six pinned MovieLens operations split and parse, but formatting
        // fails the layout equivalence guard. Keep all their Lean observations.
        let load_operation = matches!(
            name.strip_prefix(b"crates/kumosql-regression-bench/fixtures/dataform/wintermi-movielens/definitions/LOAD/"),
            Some(b"stg_genome_scores.sqlx" | b"stg_genome_tags.sqlx" | b"stg_links.sqlx"
                | b"stg_movies.sqlx" | b"stg_user_ratings.sqlx" | b"stg_user_tags.sqlx")
        );
        let observations = observe(count, &sql, load_operation);
        let broken = name == b"crates/kumosql-cli/tests/fixtures/dataform/definitions/broken.sqlx";
        assert_eq!(
            observations[..3],
            [
                usize::from(!broken),
                usize::from(!broken),
                usize::from(!broken && !load_operation)
            ],
            "fixture {count}"
        );
        for (total, value) in totals.iter_mut().zip(observations) {
            *total += value;
        }
        count += 1;
    }
    assert!(count >= 180 && totals[3] >= 4 && totals[4] >= 240);
    let [split, parsed, formatted, readonly, masks] = totals;
    assert_eq!(split + 1, count, "missing malformed SQLX control");
    assert_eq!(
        formatted + 6,
        parsed,
        "missing MovieLens LOAD DATA controls"
    );
    println!("COVERAGE {count} files, {split} split, {parsed} parsed, {formatted} formatted, {readonly} read-only, {masks} interpolations");
}

fn table(xs: &[i64]) -> Table {
    Table::with_types(
        &[("x", "INT64")],
        xs.iter()
            .map(|&x| vec![if x == 0 { Value::Null } else { Value::Int64(x) }])
            .collect(),
    )
    .unwrap()
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn relational_results() {
    let bags: &[&[i64]] = &[&[], &[0], &[1, 0, 1, 2], &[0, 0, 2, 2, 2]];
    for a in bags {
        for b in bags {
            let db = Database::with_tables([("a", table(a)), ("b", table(b))]);
            for (op, sqlop) in [
                ("append", "UNION ALL"),
                ("union", "UNION DISTINCT"),
                ("inter", "INTERSECT DISTINCT"),
                ("diff", "EXCEPT DISTINCT"),
            ] {
                let query = format!("SELECT x FROM a {sqlop} SELECT x FROM b");
                let rows = evaluate(&query, &db, &EvalOptions::default())
                    .expect("synthetic set operation")
                    .rows;
                let keys = rows
                    .iter()
                    .map(|r| match r.as_slice() {
                        [Value::Null] => 0,
                        [Value::Int64(i)] if *i > 0 => *i,
                        _ => panic!("unexpected set result"),
                    })
                    .collect::<Vec<_>>();
                println!("LEAN example : Bags.combine (K := Nat) .{op} {a:?} {b:?} = {keys:?} := by decide");
            }
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn nullable_aggregates() {
    for xs in [
        &[][..],
        &[0],
        &[1, 0, -1],
        &[i64::MAX, 1],
        &[i64::MIN, -1],
        &[i64::MAX, 1, -1],
        &[i64::MAX, -1, 1],
        &[i64::MIN, -1, 1],
    ] {
        let db = Database::with_tables([("a", table(xs))]);
        let input = xs
            .iter()
            .map(|&n| {
                if n == 0 {
                    "none".to_owned()
                } else {
                    format!("some ({n})")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        // The same table is reachable through all three literal SQLX paths.
        for source in ["a", r#"${ref("a")}"#, r#"${resolve("a")}"#, "${self()}"] {
            let query =
                format!("config {{ type: \"view\", name: \"a\" }}\nSELECT SUM(x) FROM {source}");
            let value = match evaluate(&query, &db, &EvalOptions::default()) {
                Ok(result) if result.rows == [vec![Value::Null]] => ".null".to_owned(),
                Ok(result) => match result.rows[0].as_slice() {
                    [Value::Int64(n)] if result.rows.len() == 1 => format!(".value ({n})"),
                    _ => panic!("unexpected synthetic aggregate result"),
                },
                Err(error) if error.is_runtime_error() => ".runtime".to_owned(),
                Err(error) if error.is_unsupported() => ".unsupported".to_owned(),
                Err(_) => panic!("unexpected synthetic aggregate error"),
            };
            println!("LEAN example : Aggregates.sum64 [{input}] = {value} := by decide");
        }
    }
}
