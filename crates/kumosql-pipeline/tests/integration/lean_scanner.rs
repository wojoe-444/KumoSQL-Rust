//! Check the lexical boundary between SQLX masking and pipeline rendering.
//! Only synthetic byte arrays and token shapes enter the Lean replay.
use kumosql_pipeline::{
    templates::{defuse_comment_templates, group_end, interpolation_end, render, RefResolver},
    Target,
};
use kumosql_sql::{mask_sqlx, sqlx::sql_comment_spans};

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn javascript_groups() {
    let pairs = [
        ('(', ')', "paren"),
        ('[', ']', "bracket"),
        ('{', '}', "brace"),
    ];
    let prefix = "é水";
    let start = prefix.len();
    for (open, close, kind) in pairs {
        for (inner, _, nested) in pairs {
            for (_, finish, actual) in pairs {
                for atom in ["x", "'é}'", "/[)}]/g", "`a${/[}]/.test(x)}`"] {
                    let trivia = " /* ) */ // ] }\n";
                    let src = format!("{prefix}{open}{inner}{atom}{trivia}{finish}{close}x");
                    let end = group_end(&src, start);
                    let expected = (nested == actual).then_some(src.len() - 1);
                    assert_eq!(end, expected);
                    let result = end.map_or_else(|| "none".to_owned(), |i| format!("some {i}"));
                    println!(
                        "GROUP example : endPos {start} [(.beginGroup .{kind},1), \
                        (.beginGroup .{nested},1), (.atom,{}), (.finish .{actual},{}), \
                        (.finish .{kind},1), (.atom,1)] = {result} := by decide +kernel",
                        atom.len(),
                        trivia.len() + 1
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn argument_boundaries() {
    let pairs = [
        ('(', ')', "paren"),
        ('[', ']', "bracket"),
        ('{', '}', "brace"),
    ];
    for (open, close, kind) in pairs {
        for (inner, end, nested) in pairs {
            for extra in ["", ","] {
                let value = format!("{open}{inner}'x,y', /[,)]/{end}, `a,${{x}}`{close}");
                let text = format!("/* , */ a, {value}, // ,\n b{extra}");
                let parts = kumosql_sql::js::split_arguments(&text);
                assert_eq!(parts, ["a", &value, "b"]);
                assert_eq!(kumosql_pipeline::templates::split_args(&text), parts);
                // All commas outside quotes, templates and regexes are
                // separate tokens. Report the included delimiter shapes.
                let describe = |arg: &str| {
                    if arg == value {
                        format!(
                            "[.opening .{kind},.opening .{nested},.plain,.comma,.plain,\
                                 .closing .{nested},.comma,.plain,.closing .{kind}]"
                        )
                    } else {
                        "[.plain]".to_owned()
                    }
                };
                let actual = parts
                    .iter()
                    .map(|s| describe(s))
                    .collect::<Vec<_>>()
                    .join(",");
                let ending = if extra.is_empty() { "" } else { ",.comma" };
                println!(
                    "ARGUMENT example : JsArguments.split 0 [] [.plain,.comma,.opening .{kind},\
                    .opening .{nested},.plain,.comma,.plain,.closing .{nested},.comma,.plain,\
                    .closing .{kind},.comma,.plain{ending}] = [{actual}] := by decide +kernel"
                );
            }
        }
    }
}

fn compare(sql: &str, groups: &[&str], malformed: bool) {
    let comments = sql_comment_spans(sql);
    let protected = defuse_comment_templates(sql);
    assert_eq!(defuse_comment_templates(&protected), protected);
    let mut spans = Vec::new();
    let mut expected = String::new();
    let mut cursor = 0;
    let own = Target::new("p", "ds", "daily");
    match mask_sqlx(sql) {
        Ok(masked) => {
            assert!(!malformed);
            assert_eq!(masked.restorations.len(), groups.len(), "{sql:?}");
            let rescanned = mask_sqlx(&protected).unwrap();
            assert!(masked
                .restorations
                .iter()
                .map(|x| &x.original)
                .eq(rescanned.restorations.iter().map(|x| &x.original)));
            for item in masked.restorations {
                let start = item.span.start;
                let stop = item.span.end;
                assert_eq!(interpolation_end(sql, start), Some(stop - 1));
                spans.push((start, stop));
                expected.push_str(&sql[cursor..start]);
                if item.original == "${self()}" {
                    expected.push_str("`p.ds.daily`");
                } else {
                    expected.push_str(&item.original);
                }
                cursor = stop;
            }
        }
        Err(_) => {
            assert!(malformed);
            assert!(mask_sqlx(&protected).is_err());
        }
    }
    expected.push_str(&sql[cursor..]);
    let rendered = render(sql, &RefResolver::default(), &own, false);
    assert_eq!(rendered.sql, expected);
    assert!(rendered.refs.is_empty());
    println!(
        "SCAN example : observe [{}] {:?} = ({comments:?}, {spans:?}, {:?}, {malformed}) := by decide +kernel",
        groups.join(","),
        sql.as_bytes(),
        protected.as_bytes(),
    );
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn sqlx_comments() {
    let own = "[(.beginGroup .brace,1),(.atom,4),(.beginGroup .paren,1),(.finish .paren,1),(.finish .brace,1)]";
    let contexts = [
        ("", ""),
        ("'", "'"),
        ("\"", "\""),
        ("`", "`"),
        ("'''a''", "'''"),
        ("\"\"\"b\"", "\"\"\""),
        ("r'\\'", "'"),
        ("'\\", "'"),
        ("# don't ", ""),
    ];
    for (left, right) in contexts {
        for marker in ["", "--", "/*", "/* \" */", "水"] {
            let sql = format!("é {left}{marker}${{self()}}{right}\r\n-- ${{ignored}}\n${{self()}}");
            if left.is_empty() && marker == "/*" {
                compare(&sql, &[], false);
            } else if left.is_empty() && marker == "--" {
                compare(&sql, &[own], false);
            } else if left == "\"" && marker == "/* \" */" {
                // The inner double quote closes the string and the next
                // opens another. The later -- is inside that string.
                let ignored = "[(.beginGroup .brace,1),(.atom,7),(.finish .brace,1)]";
                compare(&sql, &[own, ignored, own], false);
            } else {
                compare(&sql, &[own, own], false);
            }
        }
    }
    for comment in [
        "-- $${a}${b}",
        "/* ${a} ${b} */",
        "/**//*${x}*/",
        "-- ${unclosed",
        "/*/ ${unclosed",
        "/* */ -- ${x}\r-- ${x}",
    ] {
        compare(comment, &[], false);
    }
    for atom in ["x", "'-- }'", "/[}]/", "`a${x}/*`"] {
        let shape = format!(
            "[(.beginGroup .brace,1),(.atom,{}),(.finish .brace,1)]",
            atom.len()
        );
        let sql = format!("\"${{{atom}}}\" /* ${{x}} */ ${{self()}}");
        compare(&sql, &[&shape, own], false);
    }
    for bad in ["${unfinished", "${([)]}", "'${/[/}'"] {
        compare(
            &format!("-- ${{ok}}\n{bad} /* ${{untouched}} */"),
            &[],
            true,
        );
    }
}
