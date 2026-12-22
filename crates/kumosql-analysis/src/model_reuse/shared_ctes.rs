//! A CTE the splicer cannot read (a set operation, `DISTINCT`, `GROUP BY`, a window or `QUALIFY`,
//! `LIMIT`) that the query and the model both define is read as one opaque relation.
//!
//! When a CTE of the query and a CTE of the model are proven equivalent (positionally, by the
//! prover, each with the CTEs before it in scope), both bodies are replaced by a plain projection
//! of one synthetic base table, `__kumo_shared_<n>`, whose columns are the model CTE's outputs.
//! The splicer then reads both sides as select-project-join blocks over that table, and the usual
//! proposer and prover run on the pair. A proof over the pair is a proof over the originals: two
//! relations that are equal on every database can be substituted for each other in both queries.
//! That needs the bodies to compute one relation each time they run, so a body is shared only when
//! it calls nothing non-deterministic (volatile, time-dependent, approximate or order-dependent
//! functions, sampling, routines) and no row it keeps depends on how ties are broken.
//!
//! A replacement that reads the synthetic table directly is never returned. The premises of the
//! body proofs, and the note that the relation was shared, are reported with the rewrite and
//! judged by the same admission policy.

use kumosql_prover::admission::{assess, decide, Admission};
use kumosql_prover::{prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions};
use kumosql_sql::ast::*;
use kumosql_sql::printer::query_to_sql_compact;

use super::{plain, ModelReuse, ReuseOptions};
use crate::sqlutil;

/// The prefix of the synthetic relation names.
pub const SHARED_PREFIX: &str = "__kumo_shared_";

/// The note a rewrite over a shared CTE carries.
pub const SHARED_CTE_ASSUMPTION: &str = "a CTE of the query and a CTE of the model are read as one opaque relation: their bodies are proven equivalent and deterministic";

/// The query and the model with their shared CTEs read through synthetic relations.
pub(super) struct Shared {
    pub query_sql: String,
    pub model_sql: String,
    pub options: ReuseOptions,
    /// The synthetic relation names.
    pub relations: Vec<String>,
    /// `(query body, model body, proof)` of each shared pair.
    proofs: Vec<(String, String, EquivalenceResult)>,
}

/// Why no CTE was shared.
pub(super) enum NotShared {
    /// One side has no CTE the splicer refuses.
    NoOpaqueCte,
    /// Both do, and none of the query's is proven equivalent to one of the model's.
    NotEquivalent,
}

/// A CTE body the splicer does not read as a select-project-join.
fn opaque(body: &Query) -> bool {
    if body.limit.is_some() || !body.pipes.is_empty() {
        return true;
    }
    match &body.body {
        SetExpr::Select(s) => {
            s.distinct
                || s.group_by.is_some()
                || s.having.is_some()
                || s.qualify.is_some()
                || !s.window.is_empty()
                || s.projection.iter().any(|i| match i {
                    SelectItem::Expr { expr, .. } => {
                        sqlutil::has_aggregate(expr) || sqlutil::has_window(expr)
                    }
                    _ => false,
                })
        }
        _ => true,
    }
}

/// The CTE `index` of `q` as a query of its own, with the CTEs before it in scope.
fn standalone(q: &Query, index: usize) -> Option<Query> {
    let with = q.with.as_ref()?;
    let mut body = (*with.ctes[index].query).clone();
    if body.with.is_some() {
        return None;
    }
    if index > 0 {
        body.with = Some(With {
            recursive: false,
            ctes: with.ctes[..index].to_vec(),
        });
    }
    Some(body)
}

/// Every run of `q` computes the same relation: nothing volatile, approximate or
/// order-dependent, and no row it keeps depends on how ties are broken.
fn stable(q: &Query, options: &ProveOptions) -> Option<Vec<String>> {
    let found = kumosql_prover::volatile::scan_query(q);
    if !(found.per_row.is_empty()
        && found.stable.is_empty()
        && found.system.is_empty()
        && found.routines.is_empty()
        && found.order_dependent.is_empty()
        && found.approximate.is_empty()
        && !found.sampling)
    {
        return None;
    }
    let facts = options
        .schema
        .as_ref()
        .map(|s| s.tie_facts())
        .unwrap_or_default();
    let report = kumosql_prover::tie_determinism::check_query_ties_with(q, &facts);
    (report.unsupported.is_none() && report.findings.is_empty()).then_some(report.judged_assuming)
}

/// `SELECT __s.c0 AS n0, ... FROM <relation> AS __s`.
fn read_through(relation: &str, columns: &[String], names: &[String]) -> Query {
    let items = columns
        .iter()
        .zip(names)
        .map(|(c, n)| SelectItem::Expr {
            expr: Expr::CompoundIdentifier(vec![Ident::new("__s"), Ident::new(c.clone())]),
            alias: Some(Ident::new(n.clone())),
        })
        .collect();
    let mut select = Select::new(items);
    select.from = vec![TableWithJoins {
        relation: TableFactor::table(ObjectName::new([relation]), Some(Ident::new("__s"))),
        joins: Vec::new(),
    }];
    Query::from_select(select)
}

fn names_of(q: &Query) -> Option<Vec<String>> {
    let names: Vec<String> = q.output_names()?.iter().map(|n| n.to_lowercase()).collect();
    let mut seen = std::collections::BTreeSet::new();
    (!names.is_empty()
        && names
            .iter()
            .all(|n| !n.is_empty() && seen.insert(n.clone())))
    .then_some(names)
}

/// Read every pair of equivalent opaque CTEs of the query and the model through one synthetic
/// relation.
pub(super) fn share(
    query_sql: &str,
    model_sql: &str,
    options: &ReuseOptions,
) -> Result<Shared, NotShared> {
    let (Ok(mut q), Ok(mut m)) = (plain(query_sql), plain(model_sql)) else {
        return Err(NotShared::NoOpaqueCte);
    };
    let opaque_ctes = |x: &Query| -> Vec<usize> {
        match &x.with {
            Some(w) if !w.recursive => (0..w.ctes.len())
                .filter(|i| opaque(&w.ctes[*i].query))
                .collect(),
            _ => Vec::new(),
        }
    };
    let query_ctes = opaque_ctes(&q);
    let model_ctes = opaque_ctes(&m);
    if query_ctes.is_empty() || model_ctes.is_empty() {
        return Err(NotShared::NoOpaqueCte);
    }
    let mut options = options.clone();
    let mut relations: Vec<String> = Vec::new();
    let mut proofs = Vec::new();
    let mut taken: Vec<usize> = Vec::new();
    for qi in query_ctes {
        let prove_options = ProveOptions {
            compare_names: false,
            schema: Some(options.prover_schema()),
            ..ProveOptions::default()
        };
        let Some(q_body) = standalone(&q, qi) else {
            continue;
        };
        let Some(q_names) = names_of(&q_body) else {
            continue;
        };
        let Some(q_judged) = stable(&q_body, &prove_options) else {
            continue;
        };
        let q_sql = query_to_sql_compact(&q_body);
        for &mi in &model_ctes {
            if taken.contains(&mi) {
                continue;
            }
            let Some(m_body) = standalone(&m, mi) else {
                continue;
            };
            let Some(m_names) = names_of(&m_body) else {
                continue;
            };
            if m_names.len() != q_names.len() {
                continue;
            }
            let Some(m_judged) = stable(&m_body, &prove_options) else {
                continue;
            };
            let m_sql = query_to_sql_compact(&m_body);
            let mut proof = prove_equivalent(&q_sql, &m_sql, &prove_options);
            if proof.status != EquivalenceStatus::Proven {
                continue;
            }
            proof.assumptions.extend(q_judged.iter().cloned());
            proof.assumptions.extend(m_judged);
            let relation = format!("{SHARED_PREFIX}{}", relations.len() + 1);
            if let Some(w) = &mut q.with {
                *w.ctes[qi].query = read_through(&relation, &m_names, &q_names);
            }
            if let Some(w) = &mut m.with {
                *w.ctes[mi].query = read_through(&relation, &m_names, &m_names);
            }
            options.schema.insert(relation.clone(), m_names.clone());
            relations.push(relation);
            proofs.push((q_sql.clone(), m_sql, proof));
            taken.push(mi);
            break;
        }
    }
    if relations.is_empty() {
        return Err(NotShared::NotEquivalent);
    }
    Ok(Shared {
        query_sql: query_to_sql_compact(&q),
        model_sql: query_to_sql_compact(&m),
        options,
        relations,
        proofs,
    })
}

impl Shared {
    /// Report the shared relations on a rewrite over them: the note, the body proofs' premises,
    /// and the admission of each body proof under the caller's policy.
    pub(super) fn apply(&self, reuse: &mut ModelReuse, caller: &ReuseOptions) {
        use kumosql_prover::admission::ProofOutcome;
        let rank = |o: ProofOutcome| match o {
            ProofOutcome::Unconditional => 0,
            ProofOutcome::Scoped => 1,
            _ => 2,
        };
        let mut assumptions = std::mem::take(&mut reuse.assumptions);
        assumptions.push(SHARED_CTE_ASSUMPTION.to_string());
        let mut admission = reuse.admission.take();
        let mut outcome = reuse.outcome;
        // the body proofs read the synthetic relations of the CTEs before them
        let schema_options = ProveOptions {
            compare_names: false,
            schema: Some(self.options.prover_schema()),
            ..ProveOptions::default()
        };
        for (left, right, proof) in &self.proofs {
            for a in &proof.assumptions {
                if !assumptions.contains(a) {
                    assumptions.push(a.clone());
                }
            }
            let mut assessment = assess(left, right, proof, &schema_options);
            // the bodies are aligned by position, and a CTE has no row order
            assessment.observation.names = true;
            assessment.observation.order_change_ignored = false;
            if let Some(o) = outcome {
                if rank(assessment.outcome) > rank(o) {
                    outcome = Some(assessment.outcome);
                }
            }
            let body = decide(&assessment, &caller.admission);
            reuse.missing.extend(super::unproven::missing_premises(
                &body,
                &caller.admission,
                |policy| decide(&assessment, &policy),
            ));
            admission = Some(match admission {
                Some(a) => a.and(body),
                None => body,
            });
        }
        reuse.assumptions = assumptions;
        reuse.outcome = outcome;
        let permitted = admission.as_ref().is_some_and(|a: &Admission| a.permitted);
        if reuse.status == "rewritten" && !permitted {
            reuse.status = "proven_not_admitted".into();
            reuse.reason = format!(
                "proven equivalent over a CTE shared with the model, but not admitted for automatic use: {}",
                admission
                    .as_ref()
                    .map(|a| a
                        .reasons
                        .iter()
                        .map(|r| r.detail.as_str())
                        .collect::<Vec<_>>()
                        .join("; "))
                    .unwrap_or_default()
            );
            reuse.sql = None;
        } else if reuse.status == "rewritten" {
            reuse.reason = "proven equivalent to the query with the model's definition substituted, reading a CTE shared with the model as one relation".into();
        }
        reuse.admission = admission;
        reuse.strategy = reuse.strategy.take().map(|s| format!("{s}+shared-cte"));
    }
}
