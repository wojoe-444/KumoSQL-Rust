//! Rewrite proposals read from DuckDB and DataFusion plans, mapped back to GoogleSQL by hand with
//! the original names, then decided by KumoSQL alone (#302): the whole candidate is reparsed and
//! verified with `verify_rewrite_admitting` under the original schema and observation.
//!
//! For each proposal the test also records what the engines say about the pair on the corpus
//! data, and what `kumosql-eval` says. The point it pins: **engine agreement never authorizes a
//! rewrite.** Both engines agree on every pair below, including the refused ones.

use engine_trial::{
    classify, corpus, datafusion_recorded, duckdb_build, duckdb_clis, duckdb_setup, duckdb_version,
    native_database, record, run_native, Class, DuckEngine, Native, Outcome,
};
use kumosql_prover::admission::{AdmissionCode, AdmissionPolicy};
use kumosql_prover::{ProveOptions, ProverSchema, TableSchema};
use kumosql_rewrite::{verify_rewrite_admitting, VerificationStatus};
use serde_json::json;

/// The bound inputs every proposal is verified with: complete column lists and types, nothing
/// else. No key, NOT NULL or no-NaN fact unless a proposal adds one.
fn schema() -> ProverSchema {
    let corpus = corpus();
    let mut schema = ProverSchema::new();
    for (name, spec) in &corpus.tables {
        let table = TableSchema::new(spec.columns.iter().map(|(c, _)| c.as_str()))
            .with_types(spec.columns.iter().map(|(c, t)| (c.as_str(), t.as_str())));
        schema = schema.with_table(name, table);
    }
    schema
}

struct Proposal {
    id: &'static str,
    /// Which optimizer change the candidate restates.
    source: &'static str,
    /// Text, ignoring whitespace, that the original's optimized plan shows for each engine
    /// (`None`: the engine does not make this change, or does not show it).
    datafusion_plan: Option<&'static str>,
    /// The same for DuckDB, by major version (`"1."`, `"2."`): plan layouts differ, and a
    /// version without an entry is not checked.
    duckdb_plan: &'static [(&'static str, &'static str)],
    original: &'static str,
    candidate: &'static str,
    options: fn() -> ProveOptions,
    policy: AdmissionPolicy,
    permitted: bool,
    codes: &'static [AdmissionCode],
    /// `kumosql-eval` separates the pair on the corpus data.
    native_witness: bool,
}

fn declared() -> ProveOptions {
    ProveOptions::default().with_schema(schema())
}

fn declared_not_nan() -> ProveOptions {
    ProveOptions::default().with_schema(schema().with_not_nan("f", ["x"]))
}

const DEFAULT: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: false,
    accept_error_scope: false,
};
const FACTS: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: true,
    accept_error_scope: false,
};
const ERROR_SCOPE: AdmissionPolicy = AdmissionPolicy {
    authorized_facts: false,
    accept_error_scope: true,
};

fn proposals() -> Vec<Proposal> {
    use AdmissionCode::*;
    vec![
        Proposal {
            id: "filter_below_left_join",
            source: "a WHERE conjunct on the preserved side moves below the LEFT JOIN (DataFusion push_down_filter; DuckDB filter pushdown)",
            datafusion_plan: Some("Left Join: t.k = u.k\n    Filter: t.v > Int64(5)"),
            duckdb_plan: &[("1.", "Filters: v > 5"), ("2.", "Filters: v > 5")],
            original: "p_push_original",
            candidate: "p_push_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: true,
            codes: &[Proven],
            native_witness: false,
        },
        Proposal {
            id: "outer_join_to_inner",
            source: "a null-rejecting WHERE conjunct on the NULL-supplying side turns the LEFT JOIN into an inner join (DataFusion eliminate_outer_join; DuckDB)",
            datafusion_plan: Some("Inner Join: t.k = u.k"),
            duckdb_plan: &[("1.", "INNER"), ("2.", "Join Type: INNER")],
            original: "p_outer_original",
            candidate: "p_outer_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: true,
            codes: &[Proven],
            native_witness: false,
        },
        Proposal {
            id: "negated_less_than",
            source: "NOT (x < 1.0) becomes x >= 1.0 (DataFusion simplify_expressions; DuckDB's optimizer). Sound where NaN is the greatest value, not in BigQuery",
            datafusion_plan: Some("Filter: f.x >= Float64(1)"),
            duckdb_plan: &[("1.", "Filters: x >= 1.0"), ("2.", "Filters: x >= 1.0")],
            original: "nan_not_less",
            candidate: "nan_greater_equal",
            options: declared,
            policy: DEFAULT,
            permitted: false,
            codes: &[UnmetCondition],
            native_witness: true,
        },
        Proposal {
            id: "negated_less_than_declared_not_nan",
            source: "the same change with f.x declared never NaN, but the declaration not authorized",
            datafusion_plan: None,
            duckdb_plan: &[],
            original: "nan_not_less",
            candidate: "nan_greater_equal",
            options: declared_not_nan,
            policy: DEFAULT,
            permitted: false,
            codes: &[ExternalPremise],
            native_witness: true,
        },
        Proposal {
            id: "negated_less_than_authorized_not_nan",
            source: "the same change with the no-NaN declaration authorized: permitted, and only as true as the declaration (the corpus data breaks it)",
            datafusion_plan: None,
            duckdb_plan: &[],
            original: "nan_not_less",
            candidate: "nan_greater_equal",
            options: declared_not_nan,
            policy: FACTS,
            permitted: true,
            codes: &[Proven, AuthorizedPremise],
            native_witness: true,
        },
        Proposal {
            id: "on_conjunct_below_left_join",
            source: "an ON conjunct on the NULL-supplying side moves into that input (DataFusion push_down_filter; DuckDB). The #302 FJ-5 shape",
            datafusion_plan: Some("Filter: Int64(10) / z.w = Int64(5)\n      TableScan: z"),
            duckdb_plan: &[("1.", "division by zero"), ("2.", "division by zero")],
            original: "p_error_original",
            candidate: "p_error_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: false,
            codes: &[OutOfScope],
            native_witness: true,
        },
        Proposal {
            id: "on_conjunct_below_left_join_error_scope",
            source: "the same change with the successful-results scope accepted: permitted, although it adds an error",
            datafusion_plan: None,
            duckdb_plan: &[],
            original: "p_error_original",
            candidate: "p_error_candidate",
            options: declared,
            policy: ERROR_SCOPE,
            permitted: true,
            codes: &[Proven, AuthorizedPremise],
            native_witness: true,
        },
        Proposal {
            id: "common_subexpression",
            source: "v + v is computed once (DataFusion common_sub_expression_eliminate, `__common_expr_1`; DuckDB), restated with the fresh name a",
            datafusion_plan: Some("t.v + t.v AS __common_expr_1"),
            duckdb_plan: &[("2.", "Projections: k, a")],
            original: "p_cse_original",
            candidate: "p_cse_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: false,
            codes: &[OutOfScope],
            native_witness: false,
        },
        Proposal {
            id: "exists_to_in",
            source: "a correlated EXISTS becomes a semi join (DataFusion decorrelate_predicate_subquery; DuckDB SEMI join), restated as IN",
            datafusion_plan: Some("LeftSemi Join: t.k = __correlated_sq_1.k"),
            duckdb_plan: &[("1.", "SEMI"), ("2.", "Join Type: SEMI")],
            original: "exists_correlated",
            candidate: "p_semi_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: false,
            codes: &[Inconclusive],
            native_witness: false,
        },
        Proposal {
            id: "statistics_filter",
            source: "DuckDB 2.0.1 adds u.k <= 3 from the current maximum of t.k (join statistics; 1.5.6 does not), restated in the subquery. True of this data only",
            datafusion_plan: None,
            duckdb_plan: &[("2.", "Expression: k <= 3")],
            original: "exists_correlated",
            candidate: "p_stats_candidate",
            options: declared,
            policy: DEFAULT,
            permitted: false,
            codes: &[Witness],
            native_witness: false,
        },
    ]
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether an engine returns the same thing for both queries: equal bags, or an error for both.
fn same_on_engine(original: &Outcome, candidate: &Outcome) -> bool {
    let reference = Native {
        outcome: original.clone(),
        ordered: false,
        inexact: false,
    };
    matches!(
        classify(&reference, candidate),
        Class::Agree | Class::BothError
    )
}

fn datafusion_outcome(recorded: &serde_json::Value, case: &str) -> Outcome {
    let entry = &recorded["cases"][case];
    Outcome::from_recorded(entry.get("spelled").unwrap_or(&entry["literal"]))
}

#[test]
fn proposals_are_decided_by_kumosql_alone() {
    let corpus = corpus();
    let db = native_database(&corpus);
    let recorded = datafusion_recorded();
    let mut failures = Vec::new();
    let mut report = Vec::new();
    println!("| proposal | admission | reasons | kumosql-eval separates | DataFusion same |");
    println!("| --- | --- | --- | --- | --- |");
    for p in proposals() {
        let original = &corpus.case(p.original).googlesql;
        let candidate = &corpus.case(p.candidate).googlesql;
        let options = (p.options)();
        let v = verify_rewrite_admitting(original, candidate, None, &options, &p.policy);
        let codes: Vec<AdmissionCode> = v.admission.summary().reasons;
        if v.admission.permitted != p.permitted || codes != p.codes {
            failures.push(format!(
                "{}: admission {:?} {:?}, recorded {} {:?}",
                p.id, v.admission.permitted, codes, p.permitted, p.codes
            ));
        }
        // the label and the decision never disagree
        if v.admission.permitted != (v.status == VerificationStatus::Proven) {
            failures.push(format!("{}: {:?} with {:?}", p.id, v.status, v.admission));
        }
        let native_original = run_native(original, &db);
        let native_candidate = run_native(candidate, &db);
        let separates = !same_on_engine(&native_original.outcome, &native_candidate.outcome);
        if separates != p.native_witness {
            failures.push(format!("{}: kumosql-eval separates: {separates}", p.id));
        }
        let df_same = same_on_engine(
            &datafusion_outcome(&recorded, p.original),
            &datafusion_outcome(&recorded, p.candidate),
        );
        if !df_same {
            failures.push(format!("{}: DataFusion separates the pair", p.id));
        }
        if let Some(marker) = p.datafusion_plan {
            let plan = recorded["cases"][p.original]["plan"].as_str().unwrap_or("");
            if !squash(plan).contains(&squash(marker)) {
                failures.push(format!(
                    "{}: DataFusion plan lacks {marker:?}:\n{plan}",
                    p.id
                ));
            }
        }
        println!(
            "| {} | {} | {} | {} | {} |",
            p.id,
            if v.admission.permitted {
                "permitted"
            } else {
                "refused"
            },
            codes
                .iter()
                .map(|c| serde_json::to_value(c)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string())
                .collect::<Vec<_>>()
                .join(", "),
            if separates { "yes" } else { "no" },
            if df_same { "yes" } else { "no" },
        );
        report.push(json!({
            "proposal": p.id,
            "source": p.source,
            "original": original,
            "candidate": candidate,
            "policy": p.policy,
            "verification": v.status,
            "admission": v.admission,
            "kumosql_eval_separates": separates,
            "datafusion_same": df_same,
        }));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let actual = json!({ "proposals": report });
    record("proposals.json", &actual);
    let recorded = std::fs::read_to_string(engine_trial::root().join("results/proposals.json"))
        .expect("recorded proposals");
    assert_eq!(
        actual,
        serde_json::from_str::<serde_json::Value>(&recorded).unwrap(),
        "review changes to proposal evidence before refreshing the record"
    );
}

/// DuckDB, live: every pair gets the same answer from each pinned CLI, and each plan shows the
/// change. Skipped when no CLI is found.
#[test]
fn duckdb_agrees_on_every_pair_and_shows_each_change() {
    let clis = duckdb_clis();
    if clis.is_empty() {
        println!("SKIPPED: no DuckDB CLI found; set ENGINE_TRIAL_DUCKDB to one or more paths");
        return;
    }
    let corpus = corpus();
    let mut failures = Vec::new();
    for cli in clis {
        let version = duckdb_version(&cli);
        let folder = tempfile::tempdir().expect("a scratch folder");
        let database = duckdb_build(&cli, folder.path(), "corpus", &duckdb_setup(&corpus));
        let engine = DuckEngine::open(&cli, &database, 60.0);
        for p in proposals() {
            let original = &corpus.case(p.original).googlesql;
            let candidate = &corpus.case(p.candidate).googlesql;
            if !same_on_engine(&engine.run(original), &engine.run(candidate)) {
                failures.push(format!("{} duckdb-{version}: separates the pair", p.id));
            }
            for (_, marker) in p.duckdb_plan.iter().filter(|(v, _)| version.starts_with(v)) {
                let plan = engine.explain(original).unwrap_or_else(|e| e);
                if !squash(&plan).contains(&squash(marker)) {
                    failures.push(format!(
                        "{} duckdb-{version}: plan lacks {marker:?}:\n{plan}",
                        p.id
                    ));
                }
            }
        }
        println!("duckdb-{version}: every proposal pair returns the same answer");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
