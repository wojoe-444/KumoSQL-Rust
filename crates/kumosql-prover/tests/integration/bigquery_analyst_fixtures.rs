//! Offline checks of the BigQuery analyst fixture set `tests/fixtures/bigquery_v1` of this crate.
//!
//! The fixtures are expected answers written by hand (see that directory's `README.md`). This file
//! re-derives every database-backed claim with the pure-Rust reference evaluator `kumosql-eval` (a
//! dev-dependency of this crate), which does not depend on the prover, so the expected bags are checked independently of the engine under
//! test. It also pins the structure of the set: formats, the four input modes, the coverage matrix and
//! the held-out partition. Nothing here touches a warehouse or the network.
//!
//! Run it with `cargo test -p kumosql-prover --test bigquery_analyst_fixtures`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate};
use indexmap::IndexMap;
use kumosql_eval::{
    evaluate, Database, EvalFailure, EvalOptions, EvalResult, EvalType, Table, Value,
};
use serde::Deserialize;
use serde_json::Value as J;

type Rows = Vec<IndexMap<String, J>>;
type Tables = IndexMap<String, Rows>;

const MODES: [&str; 4] = ["sql", "schema", "project", "contracts"];
const FAMILIES: [&str; 9] = [
    "join", "filter", "grouping", "dedup", "window", "array", "calendar", "set_op", "fanout",
];
/// The families the issue requires a valid pair and a deceptive change for.
const CORE_FAMILIES: [&str; 8] = [
    "join", "filter", "grouping", "dedup", "window", "array", "calendar", "set_op",
];
/// Fixed clock, so `CURRENT_DATE()` fixtures evaluate the same way everywhere.
const NOW_MICROS: i64 = 1_710_072_000_000_000; // 2024-03-10T12:00:00Z

#[derive(Debug, Clone, Deserialize)]
struct Contract {
    kind: String,
    table: String,
    columns: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Witness {
    tables: Tables,
    left_bag: Vec<Vec<J>>,
    right_bag: Vec<Vec<J>>,
}

#[derive(Debug, Deserialize)]
struct Check {
    name: String,
    tables: Tables,
    bag: Vec<Vec<J>>,
}

#[derive(Debug, Deserialize)]
struct RefCheck {
    status: String,
    reason_contains: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Fixture {
    id: String,
    family: String,
    split: String,
    expected: String,
    weakest_mode: String,
    left_sql: String,
    right_sql: String,
    schema: IndexMap<String, IndexMap<String, String>>,
    mode_verdicts: IndexMap<String, String>,
    notes: String,
    #[serde(default)]
    contracts: Vec<Contract>,
    #[serde(default)]
    project_models: IndexMap<String, String>,
    #[serde(default)]
    invalid_side: Option<String>,
    #[serde(default)]
    invalid_kind: Option<String>,
    #[serde(default)]
    nondeterministic_sides: Vec<String>,
    #[serde(default)]
    settling_facts: Vec<J>,
    #[serde(default)]
    unknown_reason: Option<String>,
    #[serde(default)]
    inexact_sides: Vec<String>,
    #[serde(default)]
    witness: Option<Witness>,
    #[serde(default)]
    agreement_checks: Vec<Check>,
    #[serde(default)]
    below_mode_witness: Option<Witness>,
    #[serde(default)]
    reference_check: Option<RefCheck>,
    #[serde(default)]
    tags: Vec<String>,
}

// ------------------------------------------------------------------------------------------------
// loading
// ------------------------------------------------------------------------------------------------

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bigquery_v1")
}

fn load() -> Vec<Fixture> {
    let dir = fixture_dir();
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no fixtures in {}", dir.display());
    paths
        .iter()
        .map(|p| {
            let text = fs::read_to_string(p).unwrap();
            let f: Fixture =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            let stem = p.file_stem().unwrap().to_string_lossy();
            assert_eq!(
                f.id,
                stem,
                "the id of {} must equal its file name",
                p.display()
            );
            f
        })
        .collect()
}

/// The verdict an ideal engine reaches with exactly the inputs of `mode`.
fn derived_mode_verdicts(f: &Fixture) -> IndexMap<String, String> {
    let weakest = MODES.iter().position(|m| *m == f.weakest_mode).unwrap();
    MODES
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let v = if f.expected == "unknown" || i < weakest {
                "unknown"
            } else {
                f.expected.as_str()
            };
            (m.to_string(), v.to_string())
        })
        .collect()
}

// ------------------------------------------------------------------------------------------------
// values, databases, bags
// ------------------------------------------------------------------------------------------------

fn to_value(j: &J, ty: &EvalType) -> Result<Value, String> {
    if j.is_null() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        EvalType::Int64 => Value::Int64(j.as_i64().ok_or("expected an integer")?),
        EvalType::Float64 => Value::Float64(j.as_f64().ok_or("expected a number")?),
        EvalType::Bool => Value::Bool(j.as_bool().ok_or("expected a bool")?),
        EvalType::String => Value::String(j.as_str().ok_or("expected a string")?.to_string()),
        EvalType::Date => Value::Date(
            NaiveDate::parse_from_str(j.as_str().ok_or("expected a date string")?, "%Y-%m-%d")
                .map_err(|e| e.to_string())?,
        ),
        EvalType::Timestamp => Value::Timestamp(
            DateTime::parse_from_rfc3339(j.as_str().ok_or("expected a timestamp string")?)
                .map_err(|e| e.to_string())?
                .timestamp_micros(),
        ),
        EvalType::Array(elem) => Value::Array(
            j.as_array()
                .ok_or("expected an array")?
                .iter()
                .map(|x| to_value(x, elem))
                .collect::<Result<_, _>>()?,
        ),
        other => return Err(format!("fixture values of type {other} are not supported")),
    })
}

fn to_json(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Int64(i) => J::from(*i),
        Value::Float64(x) => J::Number(serde_json::Number::from_f64(*x).expect("finite float")),
        Value::String(s) => J::String(s.clone()),
        Value::Date(d) => J::String(d.format("%Y-%m-%d").to_string()),
        Value::Timestamp(us) => {
            let t = DateTime::from_timestamp_micros(*us).expect("timestamp in range");
            let text = if us % 1_000_000 == 0 {
                t.format("%Y-%m-%dT%H:%M:%SZ")
            } else {
                t.format("%Y-%m-%dT%H:%M:%S%.6fZ")
            };
            J::String(text.to_string())
        }
        Value::Array(items) => J::Array(items.iter().map(to_json).collect()),
        other => panic!("result value {other:?} is not representable in fixtures"),
    }
}

/// A canonical text of a JSON cell: numbers compare as numbers whatever their JSON spelling.
fn canon(j: &J) -> String {
    match j {
        J::Number(n) => format!("n:{}", n.as_f64().expect("finite")),
        J::Array(items) => format!(
            "[{}]",
            items.iter().map(canon).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn canon_bag(rows: &[Vec<J>]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(canon).collect::<Vec<_>>().join("|"))
        .collect();
    out.sort();
    out
}

fn schema_types(f: &Fixture, table: &str) -> Vec<(String, EvalType)> {
    f.schema[table]
        .iter()
        .map(|(c, t)| {
            (
                c.clone(),
                EvalType::parse(t).unwrap_or_else(|| panic!("{}: bad type {t}", f.id)),
            )
        })
        .collect()
}

/// Build the database of one check. Every row must carry exactly the declared columns.
fn build_db(f: &Fixture, tables: &Tables) -> Result<Database, String> {
    for t in tables.keys() {
        if !f.schema.contains_key(t) {
            return Err(format!("rows for undeclared table {t}"));
        }
    }
    let mut db = Database::new();
    for table in f.schema.keys() {
        let cols = schema_types(f, table);
        let mut rows = Vec::new();
        for obj in tables.get(table).map(|r| r.as_slice()).unwrap_or(&[]) {
            let keys: BTreeSet<&str> = obj.keys().map(|k| k.as_str()).collect();
            let want: BTreeSet<&str> = cols.iter().map(|(c, _)| c.as_str()).collect();
            if keys != want {
                return Err(format!(
                    "{table}: row keys {keys:?} differ from the schema {want:?}"
                ));
            }
            // BigQuery stores a NULL array as an empty array and rejects NULL array elements, so
            // a database holding either cannot exist and must not serve as a witness or agreement.
            for (c, ty) in &cols {
                if matches!(ty, EvalType::Array(_)) {
                    match &obj[c] {
                        J::Null => {
                            return Err(format!("{table}.{c}: a stored ARRAY is never NULL"))
                        }
                        J::Array(items) if items.iter().any(J::is_null) => {
                            return Err(format!("{table}.{c}: a stored ARRAY has no NULL element"))
                        }
                        _ => {}
                    }
                }
            }
            let row = cols
                .iter()
                .map(|(c, ty)| to_value(&obj[c], ty).map_err(|e| format!("{table}.{c}: {e}")))
                .collect::<Result<Vec<_>, _>>()?;
            rows.push(row);
        }
        let t = Table::new(cols, rows);
        t.validate().map_err(|e| format!("{table}: {e}"))?;
        db.add(table, t);
    }
    Ok(db)
}

fn run(sql: &str, db: &Database) -> Result<EvalResult, EvalFailure> {
    let opts = EvalOptions {
        now_micros: Some(NOW_MICROS),
        ..EvalOptions::default()
    };
    evaluate(sql, db, &opts)
}

fn result_rows(r: &EvalResult) -> Vec<Vec<J>> {
    r.rows
        .iter()
        .map(|row| row.iter().map(to_json).collect())
        .collect()
}

fn bag_of_table(f: &Fixture, tables: &Tables, table: &str) -> Vec<Vec<J>> {
    let cols: Vec<String> = f.schema[table].keys().cloned().collect();
    tables
        .get(table)
        .map(|rows| {
            rows.iter()
                .map(|o| cols.iter().map(|c| o[c].clone()).collect())
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------
// facts of a database: project models and contracts
// ------------------------------------------------------------------------------------------------

/// Whether every model table holds exactly the output of its definition on the other tables.
fn models_consistent(f: &Fixture, tables: &Tables) -> bool {
    if f.project_models.is_empty() {
        return true;
    }
    let db = build_db(f, tables).expect("database builds");
    f.project_models.iter().all(|(model, sql)| {
        let out = run(sql, &db).unwrap_or_else(|e| panic!("{}: model {model}: {e}", f.id));
        canon_bag(&result_rows(&out)) == canon_bag(&bag_of_table(f, tables, model))
    })
}

/// The contracts a database breaks. Keys compare as GROUP BY does: NULLs are equal.
fn violated_contracts(f: &Fixture, tables: &Tables) -> Vec<String> {
    let mut out = Vec::new();
    for c in &f.contracts {
        let rows = tables.get(&c.table).map(|r| r.as_slice()).unwrap_or(&[]);
        match c.kind.as_str() {
            "not_null" => {
                if rows
                    .iter()
                    .any(|r| c.columns.iter().any(|col| r[col].is_null()))
                {
                    out.push(format!("not_null {}.{:?}", c.table, c.columns));
                }
            }
            "unique_key" => {
                let mut seen = BTreeSet::new();
                for r in rows {
                    let key: Vec<String> = c.columns.iter().map(|col| canon(&r[col])).collect();
                    if !seen.insert(key) {
                        out.push(format!("unique_key {}.{:?}", c.table, c.columns));
                        break;
                    }
                }
            }
            other => panic!("{}: unknown contract kind {other}", f.id),
        }
    }
    out
}

fn is_consistent(f: &Fixture, tables: &Tables) -> bool {
    violated_contracts(f, tables).is_empty() && models_consistent(f, tables)
}

// ------------------------------------------------------------------------------------------------
// tests
// ------------------------------------------------------------------------------------------------

#[test]
fn every_fixture_is_well_formed() {
    let fixtures = load();
    let mut ids = BTreeSet::new();
    for f in &fixtures {
        let id = &f.id;
        assert!(ids.insert(id.clone()), "duplicate id {id}");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{id}: ids are kebab-case"
        );
        assert!(
            FAMILIES.contains(&f.family.as_str()),
            "{id}: family {}",
            f.family
        );
        assert!(
            ["development", "held_out"].contains(&f.split.as_str()),
            "{id}: split"
        );
        assert!(
            ["equivalent", "different", "invalid", "unknown"].contains(&f.expected.as_str()),
            "{id}: expected {}",
            f.expected
        );
        assert!(
            MODES.contains(&f.weakest_mode.as_str()),
            "{id}: weakest_mode"
        );
        assert_eq!(
            f.mode_verdicts,
            derived_mode_verdicts(f),
            "{id}: mode_verdicts"
        );
        assert!(!f.notes.trim().is_empty(), "{id}: notes");
        assert!(
            !f.left_sql.trim().is_empty() && !f.right_sql.trim().is_empty(),
            "{id}: sql"
        );

        assert!(!f.schema.is_empty(), "{id}: a schema is required");
        for (table, cols) in &f.schema {
            assert!(!cols.is_empty(), "{id}: table {table} has no columns");
            for (c, ty) in cols {
                let parsed = EvalType::parse(ty);
                assert!(
                    matches!(&parsed, Some(t) if !matches!(t, EvalType::Other(_))),
                    "{id}: {table}.{c} has unsupported type {ty}"
                );
            }
        }
        for model in f.project_models.keys() {
            assert!(
                f.schema.contains_key(model),
                "{id}: model {model} missing from schema"
            );
        }
        for c in &f.contracts {
            assert!(
                f.schema.contains_key(&c.table),
                "{id}: contract on unknown table"
            );
            for col in &c.columns {
                assert!(
                    f.schema[&c.table].contains_key(col),
                    "{id}: contract on unknown column"
                );
            }
        }

        // Every database parses against the schema (exact columns, typed values).
        let mut all_dbs: Vec<&Tables> = f.agreement_checks.iter().map(|c| &c.tables).collect();
        all_dbs.extend(f.witness.iter().map(|w| &w.tables));
        all_dbs.extend(f.below_mode_witness.iter().map(|w| &w.tables));
        for tables in all_dbs {
            build_db(f, tables).unwrap_or_else(|e| panic!("{id}: {e}"));
        }

        match f.expected.as_str() {
            "equivalent" => {
                assert!(
                    !f.agreement_checks.is_empty(),
                    "{id}: an equivalent pair needs agreement checks"
                );
                assert!(
                    f.witness.is_none(),
                    "{id}: an equivalent pair has no difference witness"
                );
                match f.weakest_mode.as_str() {
                    "contracts" => assert!(
                        !f.contracts.is_empty(),
                        "{id}: contracts mode needs contracts"
                    ),
                    "project" => assert!(
                        !f.project_models.is_empty(),
                        "{id}: project mode needs models"
                    ),
                    _ => {}
                }
                if ["contracts", "project"].contains(&f.weakest_mode.as_str()) {
                    assert!(
                        f.below_mode_witness.is_some(),
                        "{id}: a pair that needs extra facts needs a below_mode_witness"
                    );
                } else {
                    assert!(
                        f.below_mode_witness.is_none(),
                        "{id}: below_mode_witness without needed facts"
                    );
                }
            }
            "different" => {
                let w = f
                    .witness
                    .as_ref()
                    .unwrap_or_else(|| panic!("{id}: different needs a witness"));
                assert_ne!(
                    canon_bag(&w.left_bag),
                    canon_bag(&w.right_bag),
                    "{id}: the witness bags must differ"
                );
                assert_ne!(
                    f.weakest_mode, "contracts",
                    "{id}: only equivalence can need contracts"
                );
            }
            "invalid" => {
                assert!(
                    ["left", "right", "both"].contains(&f.invalid_side.as_deref().unwrap_or("")),
                    "{id}: invalid_side"
                );
                assert!(
                    ["syntax", "analysis"].contains(&f.invalid_kind.as_deref().unwrap_or("")),
                    "{id}: invalid_kind"
                );
                assert!(
                    f.witness.is_none() && f.agreement_checks.is_empty(),
                    "{id}: invalid has no data"
                );
            }
            "unknown" => {
                assert!(
                    f.unknown_reason.as_deref().is_some_and(|r| !r.is_empty()),
                    "{id}: unknown must carry an unknown_reason"
                );
                assert!(
                    !f.nondeterministic_sides.is_empty() || !f.inexact_sides.is_empty(),
                    "{id}: unknown must name nondeterministic or inexact sides"
                );
                assert!(
                    f.settling_facts.is_empty(),
                    "{id}: an unknown pair has no settling facts; undeclared facts make a pair different"
                );
            }
            _ => unreachable!(),
        }
        assert!(
            f.expected == "unknown" || f.mode_verdicts.values().any(|v| *v == f.expected),
            "{id}: the verdict is reached in some mode"
        );
    }
}

#[test]
fn coverage_matrix_and_held_out_partition() {
    let fixtures = load();
    let count = |pred: &dyn Fn(&Fixture) -> bool| fixtures.iter().filter(|f| pred(f)).count();

    for fam in CORE_FAMILIES {
        for verdict in ["equivalent", "different"] {
            assert!(
                count(&|f| f.family == fam && f.expected == verdict && f.split == "development")
                    >= 1,
                "family {fam} needs a development {verdict} pair"
            );
            assert!(
                count(&|f| f.family == fam && f.expected == verdict && f.split == "held_out") >= 1,
                "family {fam} needs a held-out {verdict} pair"
            );
        }
    }
    assert!(count(&|f| f.family == "fanout" && f.expected == "equivalent") >= 3);
    assert!(count(&|f| f.family == "fanout" && f.expected == "different") >= 3);

    // Invalid inputs: both kinds, and unknowns: both causes, in both splits.
    for kind in ["syntax", "analysis"] {
        assert!(
            count(&|f| f.invalid_kind.as_deref() == Some(kind)) >= 2,
            "invalid {kind}"
        );
    }
    assert!(count(&|f| f.expected == "unknown" && !f.nondeterministic_sides.is_empty()) >= 2);
    assert!(count(&|f| f.expected == "different" && !f.settling_facts.is_empty()) >= 1);
    for verdict in ["invalid", "unknown"] {
        assert!(
            count(&|f| f.expected == verdict && f.split == "held_out") >= 1,
            "held-out {verdict}"
        );
    }

    // Every input mode is the weakest sufficient one for some equivalence.
    for mode in MODES {
        assert!(
            count(&|f| f.expected == "equivalent" && f.weakest_mode == mode) >= 1,
            "no equivalence whose weakest mode is {mode}"
        );
    }

    // A held-out share large enough to evaluate, small enough to leave development work.
    let held = count(&|f| f.split == "held_out");
    let share = held as f64 / fixtures.len() as f64;
    assert!((0.2..=0.4).contains(&share), "held-out share {share:.2}");

    // Data-derived properties (not trusted tags): an empty table and an all-NULL column occur.
    let mut empty_input = false;
    let mut all_null_column = false;
    for f in &fixtures {
        let mut dbs: Vec<&Tables> = f.agreement_checks.iter().map(|c| &c.tables).collect();
        dbs.extend(f.witness.iter().map(|w| &w.tables));
        for tables in dbs {
            let base: Vec<&String> = f
                .schema
                .keys()
                .filter(|t| !f.project_models.contains_key(*t))
                .collect();
            if base
                .iter()
                .all(|t| tables.get(*t).is_none_or(|r| r.is_empty()))
            {
                empty_input = true;
            }
            for t in tables.keys() {
                let rows = &tables[t];
                if rows.len() >= 2 {
                    for c in f.schema[t].keys() {
                        if rows.iter().all(|r| r[c].is_null()) {
                            all_null_column = true;
                        }
                    }
                }
            }
        }
    }
    assert!(empty_input, "no database with only empty tables");
    assert!(
        all_null_column,
        "no database with an all-NULL column in a non-empty table"
    );

    // The orders fanout examples the analyst walkthroughs (#117, #124) rely on.
    let ids: BTreeSet<&str> = fixtures.iter().map(|f| f.id.as_str()).collect();
    for id in [
        "fanout-promotions-sum-amount",
        "fanout-left-join-count-distinct-order-id",
        "fanout-grouped-dimension-cte-left-join",
        "fanout-upstream-model-grouped-dimension",
        "fanout-declared-unique-key-left-join",
        "fanout-undeclared-unique-key-left-join",
        "fanout-collated-comparison-defeats-binary-grouped-key",
    ] {
        assert!(ids.contains(id), "missing orders fanout fixture {id}");
    }

    // No identity pairs and no duplicated pairs (in either order), which would inflate coverage.
    // The same SQL may appear again only under different facts (contracts or models), where the
    // verdict legitimately changes.
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let mut pairs = BTreeSet::new();
    for f in &fixtures {
        let (l, r) = (norm(&f.left_sql), norm(&f.right_sql));
        assert_ne!(l, r, "{}: identity pair", f.id);
        let facts = serde_json::to_string(&(&f.contracts_json(), &f.project_models)).unwrap();
        assert!(
            pairs.insert((l.clone(), r.clone(), facts.clone())) && pairs.insert((r, l, facts)),
            "{}: duplicate pair under the same facts",
            f.id
        );
    }
}

/// (label, tables, expected left bag, expected right bag, role: agree | witness | below)
type CheckDb<'a> = (String, &'a Tables, Vec<Vec<J>>, Vec<Vec<J>>, &'a str);

#[test]
fn expected_bags_agree_with_the_reference_evaluator() {
    let fixtures = load();
    let mut checked = 0usize;
    let mut declined: Vec<String> = Vec::new();
    for f in fixtures.iter().filter(|f| f.expected != "invalid") {
        // (label, tables, left expectation, right expectation)
        let mut dbs: Vec<CheckDb> = Vec::new();
        for c in &f.agreement_checks {
            dbs.push((
                format!("agreement `{}`", c.name),
                &c.tables,
                c.bag.clone(),
                c.bag.clone(),
                "agree",
            ));
        }
        if let Some(w) = &f.witness {
            dbs.push((
                "witness".into(),
                &w.tables,
                w.left_bag.clone(),
                w.right_bag.clone(),
                "witness",
            ));
        }
        if let Some(w) = &f.below_mode_witness {
            dbs.push((
                "below_mode_witness".into(),
                &w.tables,
                w.left_bag.clone(),
                w.right_bag.clone(),
                "below",
            ));
        }

        for (label, tables, lbag, rbag, role) in dbs {
            let id = &f.id;
            let db = build_db(f, tables).unwrap_or_else(|e| panic!("{id} {label}: {e}"));

            // Facts: agreements and witnesses respect every contract and model; the below-mode
            // witness breaks at least one, otherwise it would not be below the mode.
            let consistent = is_consistent(f, tables);
            match role {
                "below" => assert!(
                    !consistent,
                    "{id}: the below_mode_witness satisfies every contract and model, so it is not below the mode"
                ),
                _ => assert!(
                    consistent,
                    "{id} {label}: violates {:?} or a model definition",
                    violated_contracts(f, tables)
                ),
            }

            let (l, r) = (run(&f.left_sql, &db), run(&f.right_sql, &db));
            if let Some(rc) = &f.reference_check {
                assert_eq!(rc.status, "unsupported", "{id}: reference_check.status");
                let msg = [&l, &r]
                    .iter()
                    .filter_map(|x| x.as_ref().err())
                    .find(|e| e.is_unsupported() && e.message().contains(&rc.reason_contains))
                    .map(|e| e.to_string());
                assert!(
                    msg.is_some(),
                    "{id}: declared unsupported ({}) but the evaluator ran: {l:?} / {r:?}",
                    rc.reason_contains
                );
                declined.push(id.clone());
                continue;
            }
            let l = l.unwrap_or_else(|e| panic!("{id} {label}: left: {e}"));
            let r = r.unwrap_or_else(|e| panic!("{id} {label}: right: {e}"));
            for (side, res) in [("left", &l), ("right", &r)] {
                if !f.nondeterministic_sides.iter().any(|s| s == side) {
                    assert!(
                        res.deterministic,
                        "{id} {label}: {side} is not deterministic: {:?}",
                        res.reasons
                    );
                }
            }
            assert_eq!(
                canon_bag(&result_rows(&l)),
                canon_bag(&lbag),
                "{id} {label}: left bag"
            );
            assert_eq!(
                canon_bag(&result_rows(&r)),
                canon_bag(&rbag),
                "{id} {label}: right bag"
            );
            match role {
                "agree" => assert_eq!(canon_bag(&lbag), canon_bag(&rbag)),
                _ => assert_ne!(
                    canon_bag(&lbag),
                    canon_bag(&rbag),
                    "{id} {label}: bags must differ"
                ),
            }
            checked += 1;
        }
    }
    eprintln!("checked {checked} databases; reference engine declined {declined:?}");
    assert!(checked > 100, "only {checked} databases were checked");
    assert_eq!(
        declined,
        ["fanout-collated-comparison-defeats-binary-grouped-key"]
    );
}

#[test]
fn invalid_pairs_are_rejected_and_the_other_side_runs() {
    let fixtures = load();
    for f in fixtures.iter().filter(|f| f.expected == "invalid") {
        let id = &f.id;
        let db = build_db(f, &Tables::new()).unwrap();
        let side = f.invalid_side.as_deref().unwrap();
        for (name, sql) in [("left", &f.left_sql), ("right", &f.right_sql)] {
            let result = run(sql, &db);
            if side == "both" || side == name {
                let err = result.expect_err(&format!("{id}: {name} must be rejected"));
                // A deliberate, named refusal (declared in reference_check) also counts: the
                // evaluator knows the construct is not BigQuery and says so.
                let declared_refusal = f.reference_check.as_ref().is_some_and(|rc| {
                    err.is_unsupported() && err.message().contains(&rc.reason_contains)
                });
                match f.invalid_kind.as_deref().unwrap() {
                    _ if declared_refusal => {}
                    "syntax" => assert!(
                        err.message().contains("does not parse") || err.is_analysis_error(),
                        "{id}: {name} should fail to parse: {err}"
                    ),
                    _ => assert!(
                        err.is_analysis_error(),
                        "{id}: {name} should be an analysis error: {err}"
                    ),
                }
            } else {
                result.unwrap_or_else(|e| panic!("{id}: {name} must be valid: {e}"));
            }
        }
    }
}

/// A tiny filled database: two rows per table, so `LIMIT`, `RAND()` and friends have a choice to make.
fn filler_db(f: &Fixture) -> Database {
    let mut db = Database::new();
    for table in f.schema.keys() {
        let cols = schema_types(f, table);
        let rows = (1..=2i64)
            .map(|i| {
                cols.iter()
                    .map(|(_, ty)| match ty {
                        EvalType::Int64 => Value::Int64(i),
                        EvalType::Float64 => Value::Float64(i as f64 * 0.1),
                        EvalType::Date => {
                            Value::Date(NaiveDate::from_ymd_opt(2024, 3, i as u32).unwrap())
                        }
                        EvalType::Timestamp => Value::Timestamp(NOW_MICROS + i),
                        _ => Value::String(format!("s{i}")),
                    })
                    .collect()
            })
            .collect();
        db.add(table, Table::new(cols, rows));
    }
    db
}

impl Fixture {
    fn contracts_json(&self) -> Vec<(String, String, Vec<String>)> {
        self.contracts
            .iter()
            .map(|c| (c.kind.clone(), c.table.clone(), c.columns.clone()))
            .collect()
    }
}

#[test]
fn inexact_unknowns_are_flagged_by_the_reference_evaluator() {
    let fixtures = load();
    let mut seen = 0;
    for f in fixtures.iter().filter(|f| !f.inexact_sides.is_empty()) {
        let db = filler_db(f);
        for side in &f.inexact_sides {
            let sql = if side == "left" {
                &f.left_sql
            } else {
                &f.right_sql
            };
            let r = run(sql, &db).unwrap_or_else(|e| panic!("{}: {side}: {e}", f.id));
            assert!(
                r.inexact,
                "{}: the evaluator should call the {side} result inexact",
                f.id
            );
            seen += 1;
        }
    }
    assert!(seen >= 2);
}

#[test]
fn nondeterministic_unknowns_are_flagged_by_the_reference_evaluator() {
    let fixtures = load();
    let mut seen = 0;
    for f in fixtures.iter().filter(|f| f.expected == "unknown") {
        let db = filler_db(f);
        for side in &f.nondeterministic_sides {
            let sql = if side == "left" {
                &f.left_sql
            } else {
                &f.right_sql
            };
            let r = run(sql, &db).unwrap_or_else(|e| panic!("{}: {side}: {e}", f.id));
            assert!(
                !r.deterministic,
                "{}: the evaluator should not call the {side} query deterministic",
                f.id
            );
            seen += 1;
        }
    }
    assert!(seen >= 4);
}

#[test]
fn settling_facts_flip_a_different_pair_to_equivalent() {
    // The settling fact must really be the one that flips the pair: it holds on the agreement
    // databases and fails on the witness.
    let fixtures = load();
    for f in fixtures.iter().filter(|f| !f.settling_facts.is_empty()) {
        assert_eq!(
            f.expected, "different",
            "{}: settling_facts belong to a different pair",
            f.id
        );
        let settling: Vec<Contract> = f
            .settling_facts
            .iter()
            .map(|j| serde_json::from_value(j.clone()).unwrap())
            .collect();
        let mut probe = Fixture {
            contracts: settling,
            ..shallow_clone(f)
        };
        probe.project_models = IndexMap::new();
        let w = f
            .witness
            .as_ref()
            .expect("a settled-by fact needs a witness");
        assert!(
            !violated_contracts(&probe, &w.tables).is_empty(),
            "{}: witness must break the settling fact",
            f.id
        );
        for c in &f.agreement_checks {
            assert!(
                violated_contracts(&probe, &c.tables).is_empty(),
                "{}: agreement `{}` must satisfy the settling fact",
                f.id,
                c.name
            );
        }
    }
}

fn shallow_clone(f: &Fixture) -> Fixture {
    Fixture {
        id: f.id.clone(),
        family: f.family.clone(),
        split: f.split.clone(),
        expected: f.expected.clone(),
        weakest_mode: f.weakest_mode.clone(),
        left_sql: f.left_sql.clone(),
        right_sql: f.right_sql.clone(),
        schema: f.schema.clone(),
        mode_verdicts: f.mode_verdicts.clone(),
        notes: f.notes.clone(),
        contracts: Vec::new(),
        project_models: IndexMap::new(),
        invalid_side: None,
        invalid_kind: None,
        nondeterministic_sides: Vec::new(),
        settling_facts: Vec::new(),
        unknown_reason: None,
        inexact_sides: Vec::new(),
        witness: None,
        agreement_checks: Vec::new(),
        below_mode_witness: None,
        reference_check: None,
        tags: Vec::new(),
    }
}

#[test]
fn summary_by_family_and_verdict() {
    // Printed with `-- --nocapture`; also guards against a family silently losing all its cases.
    let fixtures = load();
    let mut table: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for f in &fixtures {
        *table
            .entry((f.family.clone(), f.split.clone(), f.expected.clone()))
            .or_default() += 1;
    }
    for ((family, split, expected), n) in &table {
        eprintln!("{family:9} {split:12} {expected:10} {n}");
    }
    assert_eq!(table.values().sum::<usize>(), fixtures.len());
}

#[test]
fn development_cases_never_name_held_out_cases() {
    // A development file that mentions a held-out id would reveal part of the held-out set.
    let fixtures = load();
    let held: Vec<&str> = fixtures
        .iter()
        .filter(|f| f.split == "held_out")
        .map(|f| f.id.as_str())
        .collect();
    for f in fixtures.iter().filter(|f| f.split == "development") {
        let text = fs::read_to_string(fixture_dir().join(format!("{}.json", f.id))).unwrap();
        for id in &held {
            assert!(
                !text.contains(id),
                "{}: a development case must not name the held-out case {id}",
                f.id
            );
        }
    }
}

#[test]
fn window_order_by_has_no_null_ordering_modifier() {
    // The documented window specification is `ORDER BY expression [ASC | DESC]`; NULLS FIRST and
    // NULLS LAST belong to the query-level ORDER BY only.
    let over_nulls =
        regex::Regex::new(r"(?is)\bover\s*\((?:[^()]|\([^()]*\))*\bnulls\s+(?:first|last)\b")
            .unwrap();
    for f in load() {
        for sql in [&f.left_sql, &f.right_sql] {
            assert!(
                !over_nulls.is_match(sql),
                "{}: NULLS FIRST/LAST inside OVER (...) is not BigQuery syntax: {sql}",
                f.id
            );
        }
    }
}
