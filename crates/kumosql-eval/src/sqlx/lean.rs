//! Synthetic SQLX target and lookup replay. Input descriptions generate
//! JavaScript argument text and Lean values independently of parsing.
use super::{parse_statement, table_path, TableFactor};
use crate::{evaluate, Database, EvalFailure, EvalOptions, Table, Value};
use kumosql_sql::{
    mask_sqlx,
    sqlx::{is_relation_reference, is_table_reference},
};

#[derive(Clone, Copy)]
enum Field {
    Missing,
    Text(&'static str),
    Computed,
    Number,
}

impl Field {
    fn js(self) -> String {
        match self {
            Self::Missing => panic!("missing field in argument list"),
            Self::Text(s) => serde_json::to_string(s).unwrap(),
            Self::Computed => "vars.t".into(),
            Self::Number => "3".into(),
        }
    }

    fn lean(self) -> String {
        match self {
            Self::Missing => ".missing".into(),
            Self::Text(s) => format!("(.lit {s:?})"),
            Self::Computed | Self::Number => ".other".into(),
        }
    }
}

fn option(s: Option<&str>) -> String {
    s.map_or_else(|| "none".into(), |s| format!("(some {s:?})"))
}

fn observe(call: &str, config: &str, request: &str, literal: bool, simple: bool, names: &[&str]) {
    let interpolation = format!("${{{call}}}");
    let masked = mask_sqlx(&interpolation).unwrap();
    let [parsed] = masked.refs.as_slice() else {
        panic!("expected one call")
    };
    let strict = is_table_reference(&interpolation);
    let relation = is_relation_reference(&interpolation);
    let raw = parsed.target().map_or_else(
        || "none".into(),
        |t| {
            format!(
                "(some (Target.mk {} {} {:?}))",
                option(t.database.as_deref()),
                option(t.schema.as_deref()),
                t.name
            )
        },
    );
    let path = if relation {
        table_path(parsed, (!config.is_empty()).then_some(config))
    } else {
        None
    };
    let db = Database::with_tables(names.iter().enumerate().map(|(i, name)| {
        let table =
            Table::with_types(&[("id", "INT64")], vec![vec![Value::Int64(i as i64)]]).unwrap();
        (*name, table)
    }));
    assert_eq!(db.len(), names.len());
    let execute = |sql: &str| match evaluate(sql, &db, &EvalOptions::default()) {
        Ok(result) => {
            assert!(result.deterministic);
            assert_eq!(result.rows.len(), 1);
            let [Value::Int64(id)] = result.rows[0].as_slice() else {
                panic!("expected table marker")
            };
            format!("(.row {id})")
        }
        Err(EvalFailure::Unsupported(_)) => ".unsupported".into(),
        Err(EvalFailure::AnalysisError(_)) => ".absent".into(),
        Err(EvalFailure::RuntimeError(_)) => panic!("unexpected execution error"),
    };
    let sqlx = format!("{config}\nSELECT id FROM {interpolation}");
    let actual = execute(&sqlx);
    let parsed = parse_statement(&sqlx, "query");
    if let Some(p) = &path {
        // An ambiguous lookup and an earlier binding failure both surface
        // as Unsupported. Check that the evaluator reached the right table.
        let mut statement = parsed.expect("resolved SQLX should parse");
        let mut factors = 0;
        statement.visit_tables_mut(&mut |factor, is_cte| {
            assert!(!is_cte);
            let TableFactor::Table { name, .. } = factor else {
                panic!("expected base table")
            };
            let [ident] = name.0.as_slice() else {
                panic!("expected one quoted identifier")
            };
            assert!(ident.quoted && ident.value == *p);
            factors += 1;
        });
        assert_eq!(factors, 1);
        match db.lookup(p) {
            Ok(Some(table)) => {
                let [Value::Int64(id)] = table.rows[0].as_slice() else {
                    panic!("missing table marker")
                };
                assert_eq!(actual, format!("(.row {id})"));
            }
            Ok(None) => assert_eq!(actual, ".absent"),
            Err(e) => assert!(e.is_unsupported() && actual == ".unsupported"),
        }
        assert_eq!(execute(&format!("SELECT id FROM `{p}`")), actual);
    } else {
        assert!(matches!(parsed, Err(EvalFailure::Unsupported(_))));
    }
    let path = option(path.as_deref());
    println!(
        "TARGET example : replay {request} {literal} {simple} {names:?} = \
        Observation.mk {strict} {relation} {raw} {path} {actual} := by decide"
    );
}

fn external(args: &str, request: &str, literal: bool, names: &[&str]) {
    let simple = !args.contains(['`', '/', '\\']);
    for f in ["ref", "ctx.resolve"] {
        observe(&format!("{f}({args})"), "", request, literal, simple, names);
    }
}

fn positional(fields: &[Field], names: &[&str]) {
    let args = fields.iter().map(|f| f.js()).collect::<Vec<_>>().join(",");
    let values = fields
        .iter()
        .map(|f| f.lean())
        .collect::<Vec<_>>()
        .join(",");
    let literal = !fields.iter().any(|f| matches!(f, Field::Computed));
    external(&args, &format!("(.names [{values}])"), literal, names);
}

fn object(fields: [Field; 6], names: &[&str]) {
    use Field::*;
    let keys = [
        "database",
        "project",
        "schema",
        "dataset",
        "name",
        "description",
    ];
    let pairs = keys
        .into_iter()
        .zip(fields)
        .filter(|(_, f)| !matches!(f, Missing))
        .map(|(k, f)| format!("{k}:{}", f.js()))
        .collect::<Vec<_>>()
        .join(",");
    let obj = format!("{{{pairs}}}");
    let extra = match fields[5] {
        Missing => ".absent",
        Text(_) => ".strings",
        Computed | Number => ".nonString",
    };
    let values = fields[..5]
        .iter()
        .map(|f| f.lean())
        .collect::<Vec<_>>()
        .join(" ");
    let record = format!("(Fields.mk {values} {extra})");
    let literal = !fields.iter().any(|f| matches!(f, Computed));
    external(&obj, &format!("(.object {record})"), literal, names);
    observe(
        "self()",
        &format!("config {obj}"),
        &format!("(.selfRef (some {record}))"),
        true,
        true,
        names,
    );
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_targets() {
    use Field::{Computed as C, Missing as M, Number as N, Text as S};
    let (p, d, t, x) = (S("p"), S("d"), S("t"), S("x"));
    let names = &["p.d.t", "x.d.t", "x.x.t", "t", "twin", "at"];
    for fields in [
        &[][..],
        &[t],
        &[d, t],
        &[p, d, t],
        &[x, p, d, t],
        &[C],
        &[N],
        &[d, C],
        &[p, N, t],
        &[S("")],
        &[S(".t")],
        &[S("d.")],
        &[S("p..t")],
        &[S("p.d.t")],
        &[S("p.d"), t],
        &[S("p.d"), d, t],
        &[S("t ")],
        &[S(" d.t")],
        &[S("p. d.t")],
        &[S("d.\tt")],
        &[S("t`")],
        &[S("t/t")],
        &[S("a b")],
        &[S("P"), S("D"), S("T")],
        &[S("missing")],
    ] {
        positional(fields, names);
    }
    for fields in [
        [M, M, M, M, M, M],
        [M, M, M, M, t, M],
        [M, M, M, M, C, M],
        [M, M, M, M, N, M],
        [p, M, M, M, t, M],
        [M, p, M, d, t, M],
        [p, M, d, M, t, M],
        [p, x, d, x, t, M],
        [p, C, d, C, t, M],
        [C, p, d, M, t, M],
        [M, p, C, d, t, M],
        [M, C, M, d, t, M],
        [p, M, d, M, t, C],
        [p, M, d, M, t, N],
        [p, M, d, M, t, x],
        [p, M, d, M, S("t.t"), M],
        [p, M, d, M, S("t/t"), x],
        [M, M, M, M, S(""), M],
    ] {
        object(fields, names);
    }
    observe("self()", "", "(.selfRef none)", true, true, names);
    observe("when(true, 't', 'x')", "", ".when", true, true, names);
    // Exact beats suffix, ambiguous in both directions, component boundaries,
    // and normalization of quoted, padded and empty registration components.
    for tables in [
        &[][..],
        &["p.d.t"],
        &["t"],
        &["at"],
        &["p.d.t", "q.d.t"],
        &["t", "p.d.t"],
        &["t", "d.t", "p.d.t"],
        &["  `P`..D.T "],
    ] {
        for path in [t, S("d.t"), S("p.d.t")] {
            positional(&[path], tables);
        }
    }
}
