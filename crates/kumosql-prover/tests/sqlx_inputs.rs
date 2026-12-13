//! A single synthetic SQLX document exercises the public SQL boundaries without
//! requiring a Dataform project, JavaScript runtime or installed solver.
use std::path::Path;
use std::time::Duration;

use kumosql_prover::fd_rewrite::{simplify_sql, SimplifyOptions};
use kumosql_prover::sqlsolver::*;
use kumosql_prover::z3::{prove_equivalent_z3, Z3Output, Z3Runner};
use kumosql_prover::*;

const FULL: &str = r#"config { type: "incremental", name: "snapshot" }
js { const cutoff = 3; }
SELECT s.id FROM ${ref("source")} AS s JOIN ${self()} AS d ON s.id = d.id
${when(incremental(), "WHERE s.id > 3")}"#;
const STATIC: &str = r#"config { type: "table" }
js { const n = 3; }
SELECT id FROM ${ref("source")} WHERE id > 3"#;
const TIME: Duration = Duration::from_secs(5);

#[test]
fn scoped_predicates_and_shadowed_relations() {
    let expression = "config { type: 'assertion' }\njs { const n = 1; }\nid > 1";
    assert!(
        logic::filter_equivalent_sql(expression, expression, &PredicateFacts::default()).holds()
    );
    let condition = RowCondition::new("positive", Some(expression), expression).unwrap();
    assert!(!condition.check_sql("source").contains("config"));
    assert!(RowCondition::new("unsafe", None, "${predicate}").is_err());
    let shadow = r#"WITH source AS (SELECT 1 AS id) SELECT id FROM ${ref("source")}"#;
    assert!(translate_query(shadow, &schema()).is_err());
    let duplicate = r#"SELECT s.id FROM source s JOIN ${ref("source")} r ON s.id = r.id"#;
    assert!(translate_query(duplicate, &schema()).is_err());
    let dynamic = FULL.replace(
        "FROM ${ref(\"source\")}",
        "FROM (SELECT id FROM ${ref(\"source\")})",
    );
    assert_eq!(count_inline_subqueries(&dynamic), 1);
    assert_eq!(lift_subqueries(&dynamic).sql, dynamic);
}

struct Solver;
impl SqlSolverRunner for Solver {
    fn run(
        &self,
        pairs: &[(String, String)],
        ddl: &str,
        _: &SqlSolverRuntime,
        _: Duration,
    ) -> Result<Vec<String>, String> {
        assert!(ddl.contains("source"));
        assert_eq!(pairs.len(), 3);
        for (l, r) in pairs {
            for sql in [l, r] {
                assert!(!sql.contains("config") && !sql.contains("${") && !sql.contains("__sqlx_"));
            }
        }
        Ok(vec!["EQ".into(), "NEQ".into(), "NEQ".into()])
    }
}
impl Z3Runner for Solver {
    fn version(&self, _: &Path, _: Duration) -> Result<Option<String>, String> {
        Ok(Some("Z3 stand-in".into()))
    }
    fn run(&self, _: &Path, _: &str, _: Duration) -> Result<Z3Output, String> {
        Ok(Z3Output::Completed(
            "kumo:domain\nsat\nkumo:control\nunsat\nkumo:rows\nunsat\n".into(),
        ))
    }
}
fn schema() -> SqlSolverSchema {
    SqlSolverSchema::from_json(r#"{"source":[["id","INT64"],["k","INT64"]]}"#).unwrap()
}

#[test]
fn full_sqlx_identity_is_checked_and_dynamic_rewrites_are_conservative() {
    let opts = ProveOptions::default();
    for prove in [prove_equivalent, prove_statements] {
        let r = prove(FULL, FULL, &opts);
        assert!(r.proven(), "{r:?}");
        assert!(r.assumptions.iter().any(|a| a.contains("Dataform")));
        assert!(r.verifier_sql.is_none());
    }
    for prove in [prove_equivalent_smt, prove_equivalent_smt_extended] {
        let r = prove(FULL, FULL, &SmtOptions::default());
        assert!(r.proven(), "{r:?}");
        assert!(r.assumptions.iter().any(|a| a.contains("Dataform")));
    }
    assert_eq!(
        check_containment(FULL, FULL, None).status,
        ContainmentStatus::Contained
    );
    assert_eq!(
        check_containment_with(
            FULL,
            FULL,
            None,
            ContainmentSemantics::Set,
            &SearchConfig::default()
        )
        .status,
        ContainmentStatus::Contained
    );
    assert!(find_difference_surface(FULL, FULL, &opts).is_none());
    assert!(build_bag_verifier_sql(FULL, FULL).is_none());
    assert_eq!(
        canonicalize_sql(FULL, &CanonOptions::default())
            .unwrap()
            .text,
        FULL
    );
    let simplified = simplify_sql(FULL, &ProverSchema::new(), &SimplifyOptions::default()).unwrap();
    assert!(!simplified.changed());
    assert_eq!(simplified.sql(), FULL);
    assert_eq!(count_inline_subqueries(FULL), 0);
    assert_eq!(lift_subqueries(FULL).sql, FULL);
    for report in [
        check_tie_determinism(FULL, &Default::default()),
        check_tie_determinism_with(FULL, &TieFacts::default()),
    ] {
        assert!(report.unsupported.unwrap().contains("dynamic SQLX"));
    }
}

#[test]
fn uncompiled_fragments_are_never_executed_or_certified() {
    let schema = schema();
    assert!(translate_query(FULL, &schema)
        .unwrap_err()
        .0
        .contains("dynamic SQLX"));
    assert!(
        prove_equivalent_sqlsolver(FULL, FULL, &schema, None, TIME, &Solver)
            .reason
            .contains("dynamic SQLX")
    );
    for backend in [
        Backend::Auto,
        Backend::Algebraic,
        Backend::Sqlsolver,
        Backend::Z3,
    ] {
        let r =
            prove_equivalent_with_backend(FULL, FULL, Some(&schema), backend, TIME, &Solver, None);
        if matches!(backend, Backend::Auto | Backend::Algebraic) {
            assert!(r.proven(), "{r:?}");
        } else {
            assert!(r.reason.contains("dynamic SQLX"), "{r:?}");
        }
    }
    assert!(prove_equivalent_z3(FULL, FULL, None, TIME, &Solver, None)
        .reason
        .contains("dynamic SQLX"));
    assert!(evaluate_sql(FULL, &Database::new())
        .unwrap_err()
        .to_string()
        .contains("dynamic SQLX"));
    let tables = SyntheticSchema::new();
    assert_eq!(
        check_result_equivalence(FULL, FULL, &tables, &[1]).status,
        ResultEquivalenceStatus::Inconclusive
    );
    let never = |_: &str, _: &SyntheticDataset| -> Result<QueryOutput, RunnerError> {
        panic!("runner called")
    };
    assert_eq!(
        check_result_equivalence_with_runner(FULL, FULL, &tables, None, &[1], &never).status,
        ResultEquivalenceStatus::Inconclusive
    );
    let opts = ProveOptions::default().with_schema(schema.to_prover_schema());
    assert!(certificate::record(FULL, FULL, &opts).is_err());
    assert!(certificate::group_distinct::record(FULL, FULL, &opts).is_err());
}

#[test]
fn different_interpretations_cannot_share_a_proof() {
    for changed in [
        // Leading whitespace disappears when SQLX blocks are stripped.
        format!("  {FULL}"),
        FULL.replace("cutoff = 3", "cutoff = 4"),
        FULL.replace("snapshot", "snapshot2"),
        FULL.replace("source", "other"),
        FULL.replace("self()", "ref('source')"),
        FULL.replace("id > 3", "id > 4"),
        FULL.replace("${when", "WHERE ${when"),
        FULL.replace("s.id FROM", "d.id FROM"),
    ] {
        for prove in [prove_equivalent, prove_statements] {
            assert_eq!(
                prove(FULL, &changed, &ProveOptions::default()).status,
                EquivalenceStatus::Unknown
            );
        }
        for prove in [prove_equivalent_smt, prove_equivalent_smt_extended] {
            assert_eq!(
                prove(FULL, &changed, &SmtOptions::default()).status,
                SmtStatus::Unknown
            );
        }
        assert_eq!(
            check_containment(FULL, &changed, None).status,
            ContainmentStatus::Unknown
        );
        assert!(find_difference_surface(FULL, &changed, &ProveOptions::default()).is_none());
    }
    for sql in [
        "SELECT __sqlx_token_000__",
        "SELECT '${value}'",
        "config {\nSELECT 1",
        "SELECT RAND() AS n FROM t ${when(flag, 'WHERE true')}",
    ] {
        assert!(!prove_equivalent_smt(sql, sql, &SmtOptions::default()).proven());
    }
    let other = STATIC.replace("source", "other");
    assert!(!prove_equivalent(STATIC, &other, &ProveOptions::default()).proven());
    assert_ne!(
        canonicalize_sql(STATIC, &CanonOptions::default())
            .unwrap()
            .text,
        canonicalize_sql(&other, &CanonOptions::default())
            .unwrap()
            .text
    );
}

#[test]
fn relation_references_support_analysis_and_exact_local_bindings() {
    let canonical = canonicalize_sql(STATIC, &CanonOptions::default())
        .unwrap()
        .text;
    assert!(
        canonical.starts_with("config")
            && canonical.contains("js {")
            && canonical.contains("${ref(")
    );
    assert!(!canonical.contains("__sqlx_"));
    let broader = STATIC.replace("id > 3", "id > 1");
    let result = check_containment(STATIC, &broader, None);
    assert_eq!(result.status, ContainmentStatus::Contained, "{result:?}");
    let surface = find_difference_surface(STATIC, &broader, &ProveOptions::default()).unwrap();
    assert!(surface.verified);
    assert!(surface.check_sql.unwrap().contains("${ref("));
    assert!(check_tie_determinism(STATIC, &Default::default()).deterministic());
    let mut db = Database::new();
    db.insert(
        "source",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(5)]],
        },
    );
    assert_eq!(evaluate_sql(STATIC, &db).unwrap().rows.len(), 1);
    let mut tables = SyntheticSchema::new();
    tables.insert(
        "source".into(),
        [("id".into(), "INT64".into())].into_iter().collect(),
    );
    assert!(check_result_equivalence(STATIC, STATIC, &tables, &[1]).equivalent());
    let schema = schema();
    assert!(translate_query(STATIC, &schema).unwrap().contains("source"));
    let runtime = SqlSolverRuntime {
        java: "java".into(),
        jar: "stub".into(),
        lib_dir: "lib".into(),
    };
    assert!(
        prove_equivalent_sqlsolver(STATIC, STATIC, &schema, Some(&runtime), TIME, &Solver).proven()
    );
    let z3 = prove_equivalent_z3(
        STATIC,
        STATIC,
        Some(&schema),
        TIME,
        &Solver,
        Some(Path::new("stub")),
    );
    assert!(z3.proven(), "{z3:?}");
}

#[test]
fn blocks_are_kept_out_of_executable_sql_but_bound_in_certificates() {
    let opts = ProveOptions::default().with_schema(schema().to_prover_schema());
    let before = STATIC.replace("id > 3", "id > 3 AND id > 1");
    let cert = certificate::record(&before, STATIC, &opts).unwrap();
    certificate::replay(&cert, &before, STATIC, &opts).unwrap();
    assert!(certificate::replay(&cert, FULL, FULL, &opts).is_err());
    assert!(certificate::replay(
        &cert,
        &before.replace("n = 3", "n = 4"),
        &STATIC.replace("n = 3", "n = 4"),
        &opts
    )
    .is_err());
    let group = STATIC.replace("WHERE id > 3", "GROUP BY id");
    let distinct = STATIC
        .replace("WHERE id > 3", "")
        .replace("SELECT", "SELECT DISTINCT");
    let cert = certificate::group_distinct::record(&group, &distinct, &opts).unwrap();
    certificate::group_distinct::replay(&cert, &group, &distinct, &opts).unwrap();
    assert!(certificate::group_distinct::replay(&cert, FULL, FULL, &opts).is_err());
    let plain = "config { type: 'table' }\njs { const x = 1; }\nSELECT 1 AS id";
    let verifier = build_bag_verifier_sql(plain, plain).unwrap();
    assert!(!verifier.contains("config") && !verifier.contains("js {"));
    assert!(kumosql_sql::parse_query(&verifier).is_ok());
}

#[test]
fn concrete_references_require_literal_arguments_and_single_quoting() {
    let mut db = Database::new();
    db.insert(
        "source",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(5)]],
        },
    );
    let quoted = "SELECT id FROM `${ref('source')}`";
    assert_eq!(
        evaluate_sql(quoted, &db).unwrap().rows,
        vec![vec![Value::Int(5)]]
    );
    let computed = "SELECT id FROM ${ref({ name: 'source', extra: f() })}";
    assert!(evaluate_sql(computed, &db).is_err());
    assert!(translate_query(computed, &schema()).is_err());
    let changed = format!("{computed} WHERE TRUE");
    assert_eq!(
        prove_equivalent(computed, &changed, &ProveOptions::default()).status,
        EquivalenceStatus::Unknown
    );
}

#[test]
fn explicit_paths_never_shift_a_database_into_a_schema() {
    let mut db = Database::new();
    for key in ["p.orders", "p.s.orders", "a.b.c.orders"] {
        db.insert(
            key,
            Table {
                columns: vec!["id".into()],
                rows: vec![vec![Value::Int(7)]],
            },
        );
    }
    for call in [
        "${ref({database:'p',name:'orders'})}",
        "${resolve({project:'p',name:'orders'})}",
        "${ref('a.b.c.orders')}",
    ] {
        let sql = format!("SELECT id FROM {call}");
        assert!(evaluate_sql(&sql, &db).is_err(), "{call}");
        assert_eq!(
            prove_equivalent(&sql, &format!("{sql} WHERE TRUE"), &ProveOptions::default()).status,
            EquivalenceStatus::Unknown,
            "{call}"
        );
    }
    for call in [
        "${ref('p','orders')}",
        "${resolve({project:'p',dataset:'s',name:'orders'})}",
        "${ctx.ref('p','s','orders')}",
    ] {
        let sql = format!("SELECT id FROM {call}");
        assert_eq!(
            evaluate_sql(&sql, &db).unwrap().rows,
            vec![vec![Value::Int(7)]]
        );
    }
}
