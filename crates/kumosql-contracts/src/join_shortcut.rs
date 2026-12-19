//! Sound join-shortcut rewriting driven by admitted [`Fact::ColumnAgreement`] facts.
//!
//! When a query joins `source` to `reference` (`LEFT JOIN` or `INNER JOIN`) and every column of
//! `reference` used anywhere in the query is covered by an admitted column-agreement contract for
//! `(source, reference)` on the exact join keys, the join can be eliminated and every
//! `ref_alias.col` replaced by `src_alias.source_col` **only when** row multiplicity and values are
//! preserved exactly:
//!
//! * **Scope match**: every conjunct of a contract's `source` or `reference` scope filter must be
//!   guaranteed by the query's corresponding filter conjuncts.
//! * **At most one match (no fanout)**: `reference` must be uniquely keyed on the join keys under
//!   a matching scope and compatible null matching (`NullSafe`, or `Sql` when the join uses `=`).
//! * **At least one match (no dropped or null-padded rows)**: both `INNER JOIN` (which would drop
//!   unmatched source rows) and `LEFT JOIN` (which would replace `reference.col` with `NULL`,
//!   whereas `source.col` may be non-`NULL`) require an admitted inclusion from `source_keys` into
//!   `reference_keys` under compatible scopes — plus `NOT NULL` on every `source_key` when the
//!   join uses SQL `=` matching (unless the query itself filters `source.key IS NOT NULL`).
//! * **No ambiguity or hidden columns**: wildcards (`*`, `ref.*`), whole-row references (`ref`),
//!   nested field access on `ref`, and unqualified columns outside unambiguous `ORDER BY` output
//!   aliases are refused.
//! * **Policy guard**: nothing is rewritten under [`PolicyKind::Exploratory`].
//!
//! All applied shortcut premises are appended to [`EquivalenceResult::assumptions`] so the
//! prover's admission layer fails closed (never reporting an unconditional proof over an external
//! contract premise). No file, clock, or network is touched.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_facts::{
    col, lit, CmpOp, Column, ColumnAgreementFact, Fact, FactId, InclusionFact, Matching,
    NotNullFact, PolicyKind, Predicate, Term, UniqueFact, Value,
};
use kumosql_prover::{prove_equivalent, EquivalenceResult, ProveOptions, ProverSchema};
use kumosql_sql::ast::{
    BinaryOperator, Expr, FunctionArg, GroupBy, GroupByItem, Ident, Join, JoinConstraint, JoinKind,
    Literal, OrderByExpr, Query, Select, SelectItem, SetExpr, TableFactor, UnaryOperator,
};
use kumosql_sql::{parse_expr, parse_query, query_to_sql};

use crate::bridge::{ApplyReport, CarriedFact, ContractNotes, ProverBridge, Resolver, Spellings};

/// One join-shortcut rewrite applied using admitted [`Fact::ColumnAgreement`] premises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedShortcut {
    /// Query side: `"left"` or `"right"`.
    pub side: &'static str,
    /// Source relation name as written in the query.
    pub source: String,
    /// Reference (eliminated) relation name as written in the query.
    pub reference: String,
    /// Rewritten `(reference_column, source_column)` pairs, sorted.
    pub rewritten_columns: Vec<(String, String)>,
    /// All admitted fact IDs the shortcut relied on (column agreement, unique, inclusion, not null).
    pub premises: Vec<FactId>,
    /// Evidence labels associated with those facts.
    pub labels: Vec<String>,
    /// Human-readable assumption text (structure only, never row or predicate literals).
    pub assumption: String,
}

/// A candidate join shortcut that was not applied, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedShortcut {
    /// Query side: `"left"` or `"right"`.
    pub side: &'static str,
    /// Source relation name as written in the query.
    pub source: String,
    /// Reference relation name as written in the query.
    pub reference: String,
    /// Why the join could not be soundly eliminated.
    pub reason: String,
}

/// Result of proving query equivalence after applying admitted join shortcuts.
#[derive(Clone, Debug)]
pub struct ShortcutProofResult {
    /// The equivalence prover result on the rewritten queries.
    pub result: EquivalenceResult,
    /// The schema application report from [`ProverBridge::apply`].
    pub applied: ApplyReport,
    /// Contract notes from [`ProverBridge::notes`] plus shortcut assumption lines.
    pub notes: ContractNotes,
    /// Rewritten SQL for the left side (`None` if unchanged).
    pub rewritten_left: Option<String>,
    /// Rewritten SQL for the right side (`None` if unchanged).
    pub rewritten_right: Option<String>,
    /// Shortcuts applied across both sides.
    pub applied_shortcuts: Vec<AppliedShortcut>,
    /// Candidate shortcuts skipped and why.
    pub skipped_shortcuts: Vec<SkippedShortcut>,
    /// Additional assumption lines produced by applied shortcuts.
    pub extra_assumptions: Vec<String>,
}

/// Applies admitted `bridge` facts to a clone of `opts.schema`, rewrites sound join shortcuts on
/// both queries using admitted [`Fact::ColumnAgreement`] entries, runs [`prove_equivalent`], and
/// appends shortcut assumptions to the result so admission stays conservative.
pub fn prove_equivalent_with_bridge(
    left: &str,
    right: &str,
    bridge: &ProverBridge,
    opts: &ProveOptions,
) -> ShortcutProofResult {
    let mut schema = opts.schema.clone().unwrap_or_default();
    let applied = bridge.apply(&mut schema);
    let mut notes = bridge.notes(&applied);
    let mut applied_shortcuts = Vec::new();
    let mut skipped_shortcuts = Vec::new();
    let mut extra_assumptions = Vec::new();

    let (rewritten_left, rewritten_right) = if bridge.policy().kind == PolicyKind::Exploratory {
        (None, None)
    } else {
        let rl = rewrite_side(
            "left",
            left,
            bridge,
            &schema,
            &mut applied_shortcuts,
            &mut skipped_shortcuts,
            &mut extra_assumptions,
        );
        let rr = rewrite_side(
            "right",
            right,
            bridge,
            &schema,
            &mut applied_shortcuts,
            &mut skipped_shortcuts,
            &mut extra_assumptions,
        );
        (rl, rr)
    };

    let eff_left = rewritten_left.as_deref().unwrap_or(left);
    let eff_right = rewritten_right.as_deref().unwrap_or(right);
    let mut eff_opts = opts.clone();
    eff_opts.schema = (!schema.is_empty()).then_some(schema);
    let mut result = prove_equivalent(eff_left, eff_right, &eff_opts);

    if !applied_shortcuts.is_empty() {
        for line in &extra_assumptions {
            if !result.assumptions.contains(line) {
                result.assumptions.push(line.clone());
            }
            if !notes.assumptions.contains(line) {
                notes.assumptions.push(line.clone());
            }
        }
        result
            .diagnostics
            .push("applied join-shortcut rewrite from admitted column_agreement contract".into());
    }

    ShortcutProofResult {
        result,
        applied,
        notes,
        rewritten_left,
        rewritten_right,
        applied_shortcuts,
        skipped_shortcuts,
        extra_assumptions,
    }
}

fn rewrite_side(
    side: &'static str,
    sql: &str,
    bridge: &ProverBridge,
    schema: &ProverSchema,
    applied_out: &mut Vec<AppliedShortcut>,
    skipped_out: &mut Vec<SkippedShortcut>,
    assumptions_out: &mut Vec<String>,
) -> Option<String> {
    let has_agreements = bridge
        .carried()
        .iter()
        .any(|c| matches!(c.fact, Fact::ColumnAgreement(_)));
    if !has_agreements {
        return None;
    }
    let mut query = parse_query(sql).ok()?;
    let env = ShortcutEnv::new(bridge, schema);
    let mut changed = false;
    env.rewrite_query(
        &mut query,
        side,
        &mut changed,
        applied_out,
        skipped_out,
        assumptions_out,
    );
    if !changed {
        return None;
    }
    for sc in applied_out.iter().filter(|s| s.side == side) {
        if !assumptions_out.contains(&sc.assumption) {
            assumptions_out.push(sc.assumption.clone());
        }
    }
    Some(query_to_sql(&query))
}

struct AgreementEntry<'a> {
    carried: &'a CarriedFact,
    fact: &'a ColumnAgreementFact,
    source_key: String,
    reference_key: String,
}

struct ShortcutEnv<'a> {
    bridge: &'a ProverBridge,
    schema: &'a ProverSchema,
    resolver: Resolver,
    spellings: Spellings,
    agreements: Vec<AgreementEntry<'a>>,
    carried_uniques: Vec<(&'a CarriedFact, &'a UniqueFact, String)>,
    carried_inclusions: Vec<(&'a CarriedFact, &'a InclusionFact, String, String)>,
    carried_not_nulls: Vec<(&'a CarriedFact, &'a NotNullFact, String)>,
    applied_by_fact: BTreeMap<FactId, Vec<String>>,
}

impl<'a> ShortcutEnv<'a> {
    fn new(bridge: &'a ProverBridge, schema: &'a ProverSchema) -> Self {
        let resolver = Resolver::new(schema, &bridge.mentions);
        let spellings = Spellings::new(&resolver, &bridge.mentions);
        let resolve = |name: &str| resolver.resolve(name).ok();

        let mut agreements = Vec::new();
        let mut carried_uniques = Vec::new();
        let mut carried_inclusions = Vec::new();
        let mut carried_not_nulls = Vec::new();
        let mut applied_by_fact: BTreeMap<FactId, Vec<String>> = BTreeMap::new();

        for c in bridge.converted() {
            applied_by_fact.insert(c.fact.clone(), c.labels.clone());
        }

        for c in bridge.carried() {
            match &c.fact {
                Fact::ColumnAgreement(ca) => {
                    if let (Some(sk), Some(rk)) = (
                        resolve(ca.source.relation.as_str()),
                        resolve(ca.reference.relation.as_str()),
                    ) {
                        agreements.push(AgreementEntry {
                            carried: c,
                            fact: ca,
                            source_key: sk,
                            reference_key: rk,
                        });
                    }
                }
                Fact::Unique(u) => {
                    if let Some(k) = resolve(u.scope.relation.as_str()) {
                        carried_uniques.push((c, u, k));
                    }
                }
                Fact::Inclusion(inc) => {
                    if let (Some(ck), Some(pk)) = (
                        resolve(inc.child.relation.as_str()),
                        resolve(inc.parent.relation.as_str()),
                    ) {
                        carried_inclusions.push((c, inc, ck, pk));
                    }
                }
                Fact::NotNull(nn) => {
                    if let Some(k) = resolve(nn.scope.relation.as_str()) {
                        carried_not_nulls.push((c, nn, k));
                    }
                }
                _ => {}
            }
        }

        Self {
            bridge,
            schema,
            resolver,
            spellings,
            agreements,
            carried_uniques,
            carried_inclusions,
            carried_not_nulls,
            applied_by_fact,
        }
    }

    fn resolve_query_table(&self, written: &str) -> Result<String, String> {
        self.resolver.resolve(written)
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        side: &'static str,
        changed: &mut bool,
        applied: &mut Vec<AppliedShortcut>,
        skipped: &mut Vec<SkippedShortcut>,
        assumptions_out: &mut Vec<String>,
    ) {
        if let Some(with) = &mut query.with {
            for cte in &mut with.ctes {
                self.rewrite_query(
                    &mut cte.query,
                    side,
                    changed,
                    applied,
                    skipped,
                    assumptions_out,
                );
            }
        }
        let order_by_opt = if matches!(query.body, SetExpr::Select(_)) {
            Some(&mut query.order_by)
        } else {
            None
        };
        match &mut query.body {
            SetExpr::Select(sel) => {
                self.rewrite_select(
                    sel,
                    order_by_opt,
                    side,
                    changed,
                    applied,
                    skipped,
                    assumptions_out,
                );
            }
            SetExpr::Query(inner) => {
                self.rewrite_query(inner, side, changed, applied, skipped, assumptions_out);
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.rewrite_set_expr(left, side, changed, applied, skipped, assumptions_out);
                self.rewrite_set_expr(right, side, changed, applied, skipped, assumptions_out);
            }
            SetExpr::From(_) => {}
        }
    }

    fn rewrite_set_expr(
        &self,
        expr: &mut SetExpr,
        side: &'static str,
        changed: &mut bool,
        applied: &mut Vec<AppliedShortcut>,
        skipped: &mut Vec<SkippedShortcut>,
        assumptions_out: &mut Vec<String>,
    ) {
        match expr {
            SetExpr::Select(sel) => {
                self.rewrite_select(sel, None, side, changed, applied, skipped, assumptions_out)
            }
            SetExpr::Query(q) => {
                self.rewrite_query(q, side, changed, applied, skipped, assumptions_out)
            }
            SetExpr::SetOperation { left, right, .. } => {
                self.rewrite_set_expr(left, side, changed, applied, skipped, assumptions_out);
                self.rewrite_set_expr(right, side, changed, applied, skipped, assumptions_out);
            }
            SetExpr::From(_) => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rewrite_select(
        &self,
        sel: &mut Select,
        mut order_by: Option<&mut Vec<OrderByExpr>>,
        side: &'static str,
        changed: &mut bool,
        applied: &mut Vec<AppliedShortcut>,
        skipped: &mut Vec<SkippedShortcut>,
        assumptions_out: &mut Vec<String>,
    ) {
        // First rewrite any derived subqueries inside FROM.
        for twj in &mut sel.from {
            self.rewrite_table_factor(
                &mut twj.relation,
                side,
                changed,
                applied,
                skipped,
                assumptions_out,
            );
            for join in &mut twj.joins {
                self.rewrite_table_factor(
                    &mut join.relation,
                    side,
                    changed,
                    applied,
                    skipped,
                    assumptions_out,
                );
            }
        }
        if sel.from.len() != 1 {
            return;
        }
        let Some((src_written, src_alias)) = plain_table(&sel.from[0].relation) else {
            return;
        };
        let Ok(src_key) = self.resolve_query_table(&src_written) else {
            return;
        };

        // Ensure no RIGHT/FULL join appears after a candidate join (which could null-pad source).
        let has_right_or_full = sel.from[0]
            .joins
            .iter()
            .any(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full));

        // Ensure all aliases in this FROM clause are distinct (case-insensitive).
        let aliases = collect_from_aliases(&sel.from[0]);
        if has_duplicate_aliases(&aliases) {
            return;
        }

        // Try eliminating matching joins one at a time (right to left is fine; iterate index).
        let mut idx = 0;
        while idx < sel.from[0].joins.len() {
            let candidate = {
                let join = &sel.from[0].joins[idx];
                let Some((ref_written, ref_alias)) = plain_table(&join.relation) else {
                    idx += 1;
                    continue;
                };
                let Ok(ref_key) = self.resolve_query_table(&ref_written) else {
                    idx += 1;
                    continue;
                };
                // Only inspect joins that have at least one admitted ColumnAgreement candidate.
                let matching_cas: Vec<&AgreementEntry<'a>> = self
                    .agreements
                    .iter()
                    .filter(|a| a.source_key == src_key && a.reference_key == ref_key)
                    .collect();
                if matching_cas.is_empty() {
                    idx += 1;
                    continue;
                }
                (ref_written, ref_alias, ref_key, matching_cas)
            };
            let (ref_written, ref_alias, ref_key, matching_cas) = candidate;

            if has_right_or_full {
                skipped.push(SkippedShortcut {
                    side,
                    source: src_written.clone(),
                    reference: ref_written,
                    reason: "a RIGHT or FULL JOIN in the same FROM clause may null-pad the source"
                        .to_owned(),
                });
                idx += 1;
                continue;
            }

            let join = &sel.from[0].joins[idx];
            let plan = self.plan_join_shortcut(
                side,
                sel,
                order_by.as_deref().map(Vec::as_slice),
                idx,
                join,
                &src_written,
                &src_alias,
                &src_key,
                &ref_written,
                &ref_alias,
                &ref_key,
                &matching_cas,
            );
            match plan {
                Ok(None) => {
                    // Join didn't use any ColumnAgreement value column; leave to native prover.
                    idx += 1;
                }
                Ok(Some(shortcut)) => {
                    apply_shortcut(
                        sel,
                        order_by.as_deref_mut(),
                        idx,
                        &src_alias,
                        &ref_alias,
                        &shortcut.col_map,
                    );
                    let mut extra_notes = Vec::new();
                    for id in &shortcut.premises {
                        if let Some(c) = self.bridge.carried().iter().find(|c| c.id == *id) {
                            if let Some(line) = self.bridge.assumption_line(
                                &c.id,
                                &c.description,
                                &c.conditions,
                                false,
                            ) {
                                extra_notes.push(line);
                            }
                            self.bridge.claim_lines(&c.id, c.support, &mut extra_notes);
                        }
                    }
                    let assumption = format!(
                        "join shortcut replaced {}.* with {}.* using column agreement ({})",
                        ref_written,
                        src_written,
                        shortcut
                            .agreement_ids
                            .iter()
                            .map(FactId::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    // Preserve any residual contract assumption lines alongside the shortcut text.
                    for line in extra_notes {
                        if !assumptions_out.contains(&line) {
                            assumptions_out.push(line);
                        }
                    }
                    applied.push(AppliedShortcut {
                        side,
                        source: src_written.clone(),
                        reference: ref_written,
                        rewritten_columns: shortcut.rewritten_columns,
                        premises: shortcut.premises,
                        labels: shortcut.labels,
                        assumption,
                    });
                    *changed = true;
                    // Do not increment idx because we removed sel.from[0].joins[idx].
                }
                Err(reason) => {
                    skipped.push(SkippedShortcut {
                        side,
                        source: src_written.clone(),
                        reference: ref_written,
                        reason,
                    });
                    idx += 1;
                }
            }
        }
    }

    fn rewrite_table_factor(
        &self,
        factor: &mut TableFactor,
        side: &'static str,
        changed: &mut bool,
        applied: &mut Vec<AppliedShortcut>,
        skipped: &mut Vec<SkippedShortcut>,
        assumptions_out: &mut Vec<String>,
    ) {
        match factor {
            TableFactor::Derived { subquery, .. } => {
                self.rewrite_query(subquery, side, changed, applied, skipped, assumptions_out);
            }
            TableFactor::NestedJoin { table, .. } => {
                self.rewrite_table_factor(
                    &mut table.relation,
                    side,
                    changed,
                    applied,
                    skipped,
                    assumptions_out,
                );
                for j in &mut table.joins {
                    self.rewrite_table_factor(
                        &mut j.relation,
                        side,
                        changed,
                        applied,
                        skipped,
                        assumptions_out,
                    );
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_join_shortcut(
        &self,
        _side: &'static str,
        sel: &Select,
        order_by: Option<&[OrderByExpr]>,
        join_idx: usize,
        join: &Join,
        _src_written: &str,
        src_alias: &str,
        src_key: &str,
        _ref_written: &str,
        ref_alias: &str,
        ref_key: &str,
        matching_cas: &[&AgreementEntry<'a>],
    ) -> Result<Option<ShortcutPlan>, String> {
        if join.natural || !matches!(join.kind, JoinKind::Left | JoinKind::Inner) {
            return Err("only non-natural LEFT JOIN and INNER JOIN are eligible".to_owned());
        }
        let JoinConstraint::On(on_expr) = &join.constraint else {
            return Err(
                "only JOIN ... ON clauses are eligible for join-shortcut rewriting".to_owned(),
            );
        };
        let src_lower = src_alias.to_lowercase();
        let ref_lower = ref_alias.to_lowercase();

        // Parse ON clause into key equality pairs and residual single-table filters.
        let mut key_pairs: Vec<(Column, Column)> = Vec::new();
        let mut matchings: Vec<Matching> = Vec::new();
        let mut ref_on_filters: Vec<Predicate> = Vec::new();
        let mut src_on_filters: Vec<Predicate> = Vec::new();

        for conjunct in split_and(on_expr) {
            if let Some((sk, rk, m)) = parse_join_key_pair(conjunct, &src_lower, &ref_lower) {
                key_pairs.push((sk, rk));
                matchings.push(m);
            } else if let Some(pred) = translate_single_table(conjunct, &ref_lower) {
                ref_on_filters.push(pred);
            } else if join.kind == JoinKind::Inner {
                if let Some(pred) = translate_single_table(conjunct, &src_lower) {
                    src_on_filters.push(pred);
                } else {
                    return Err("the ON clause contains a condition that is neither a plain key match nor a supported single-table scope filter".to_owned());
                }
            } else {
                return Err("a LEFT JOIN ON clause contains a condition referencing the source or both sides beyond plain key matches".to_owned());
            }
        }
        if key_pairs.is_empty() {
            return Err("the JOIN ON clause contains no plain column equality".to_owned());
        }
        let key_matching = matchings[0];
        if matchings.iter().any(|m| *m != key_matching) {
            return Err("the JOIN ON clause mixes = and IS NOT DISTINCT FROM".to_owned());
        }
        // Normalize key pairs (sorted, deduped) for comparison against facts.
        key_pairs.sort();
        key_pairs.dedup();
        // Check no duplicate key column on either side after dedup.
        {
            let sks: BTreeSet<&Column> = key_pairs.iter().map(|(s, _)| s).collect();
            let rks: BTreeSet<&Column> = key_pairs.iter().map(|(_, r)| r).collect();
            if sks.len() != key_pairs.len() || rks.len() != key_pairs.len() {
                return Err("the JOIN ON clause reuses a key column on one side".to_owned());
            }
        }

        // Collect WHERE conjuncts attributable purely to source (or reference for INNER JOIN).
        let mut src_conjuncts = src_on_filters;
        let mut ref_conjuncts = ref_on_filters;
        if let Some(w) = &sel.where_clause {
            for c in split_and(w) {
                if let Some(p) = translate_single_table(c, &src_lower) {
                    src_conjuncts.push(p);
                } else if join.kind == JoinKind::Inner {
                    if let Some(p) = translate_single_table(c, &ref_lower) {
                        ref_conjuncts.push(p);
                    }
                }
            }
        }
        let src_scope_conjuncts = flatten_conjuncts(&src_conjuncts);
        let ref_scope_conjuncts = flatten_conjuncts(&ref_conjuncts);

        // Collect every column of ref_alias referenced anywhere in the SELECT / ORDER BY.
        let output_names = select_output_names(sel);
        let used_ref_cols =
            collect_ref_columns(sel, order_by, join_idx, &ref_lower, &output_names)?;
        if used_ref_cols.is_empty() {
            return Ok(None);
        }

        // Spelling guard: refuse if any table or column has conflicting spellings in the bridge.
        let mut all_src_cols: Vec<String> = key_pairs
            .iter()
            .map(|(s, _)| s.as_str().to_owned())
            .collect();
        let mut all_ref_cols: Vec<String> = key_pairs
            .iter()
            .map(|(_, r)| r.as_str().to_owned())
            .collect();
        all_ref_cols.extend(used_ref_cols.iter().cloned());

        // Filter ColumnAgreement candidates compatible with key_matching, key_pairs, and scopes.
        let mut col_map: BTreeMap<String, String> = BTreeMap::new();
        let mut value_map: BTreeMap<String, (String, FactId, Vec<String>)> = BTreeMap::new();
        // Join keys themselves agree between matched rows.
        for (sk, rk) in &key_pairs {
            col_map.insert(rk.as_str().to_lowercase(), sk.as_str().to_lowercase());
        }
        let mut compatible_agreements = Vec::new();
        for entry in matching_cas {
            let ca = entry.fact;
            if !(ca.key_matching == Matching::NullSafe || key_matching == Matching::Sql) {
                continue;
            }
            let ca_keys = normalized_lower_pairs(&ca.source_keys, &ca.reference_keys);
            let q_keys: Vec<(String, String)> = key_pairs
                .iter()
                .map(|(s, r)| (s.as_str().to_lowercase(), r.as_str().to_lowercase()))
                .collect();
            if ca_keys != q_keys {
                continue;
            }
            if !scope_covers(&ca.source.filter, &src_scope_conjuncts)
                || !scope_covers(&ca.reference.filter, &ref_scope_conjuncts)
            {
                continue;
            }
            compatible_agreements.push(*entry);
            for (sc, rc) in ca.source_columns.iter().zip(&ca.reference_columns) {
                let rc_low = rc.as_str().to_lowercase();
                let sc_low = sc.as_str().to_lowercase();
                value_map.entry(rc_low).or_insert_with(|| {
                    (
                        sc_low,
                        entry.carried.id.clone(),
                        entry.carried.labels.clone(),
                    )
                });
            }
        }
        if compatible_agreements.is_empty() {
            return Err(
                "no admitted column_agreement contract matches the join keys, matching mode, and scope filters"
                    .to_owned(),
            );
        }

        // Check every referenced column is covered (by join keys or by ColumnAgreement).
        let mut used_agreement_ids: BTreeSet<FactId> = BTreeSet::new();
        let mut premises: BTreeSet<FactId> = BTreeSet::new();
        let mut labels: BTreeSet<String> = BTreeSet::new();
        let mut rewritten_columns: Vec<(String, String)> = Vec::new();
        let mut used_any_value_col = false;
        for rc in &used_ref_cols {
            if let Some((sc, fid, flabels)) = value_map.get(rc) {
                col_map.insert(rc.clone(), sc.clone());
                all_src_cols.push(sc.clone());
                rewritten_columns.push((rc.clone(), sc.clone()));
                used_agreement_ids.insert(fid.clone());
                premises.insert(fid.clone());
                labels.extend(flabels.iter().cloned());
                used_any_value_col = true;
            } else if let Some(sc) = col_map.get(rc) {
                rewritten_columns.push((rc.clone(), sc.clone()));
            } else {
                return Err(format!(
                    "referenced column `{rc}` is not covered by an admitted column_agreement contract"
                ));
            }
        }
        if !used_any_value_col {
            // Only join keys were referenced; leave elimination to the prover's native rules.
            return Ok(None);
        }
        if let Some(why) = self.spellings.conflict(src_key, &all_src_cols) {
            return Err(why);
        }
        if let Some(why) = self.spellings.conflict(ref_key, &all_ref_cols) {
            return Err(why);
        }

        // Check uniqueness on reference (at most one match per source row).
        let ref_key_names: BTreeSet<String> = key_pairs
            .iter()
            .map(|(_, r)| r.as_str().to_lowercase())
            .collect();
        let unique_proof =
            self.find_reference_unique(ref_key, &ref_key_names, &ref_scope_conjuncts, key_matching);
        let Some((uniq_ids, uniq_labels)) = unique_proof else {
            return Err(
                "reference table lacks an admitted unique key covering the join keys under the join scope and matching mode (risk of fanout)"
                    .to_owned(),
            );
        };
        premises.extend(uniq_ids);
        labels.extend(uniq_labels);

        // Check inclusion (every source row matches at least one reference row).
        let q_key_pairs_lower: Vec<(String, String)> = key_pairs
            .iter()
            .map(|(s, r)| (s.as_str().to_lowercase(), r.as_str().to_lowercase()))
            .collect();
        let inc_proof = self.find_inclusion(
            src_key,
            ref_key,
            &q_key_pairs_lower,
            &src_scope_conjuncts,
            &ref_scope_conjuncts,
            key_matching,
        );
        let Some((inc_ids, inc_labels)) = inc_proof else {
            return Err(match join.kind {
                JoinKind::Left => {
                    "LEFT JOIN cannot be dropped without an admitted inclusion proving every source row matches reference (unmatched rows yield NULL)"
                        .to_owned()
                }
                _ => {
                    "INNER JOIN cannot be dropped without an admitted inclusion proving every source row matches reference"
                        .to_owned()
                }
            });
        };
        premises.extend(inc_ids);
        labels.extend(inc_labels);

        // Under SQL `=` matching, NULL source keys never match (dropping row for INNER JOIN or
        // producing NULL for LEFT JOIN), so every source key must be proven NOT NULL.
        if key_matching == Matching::Sql {
            for (sk, _) in &key_pairs {
                let sk_low = sk.as_str().to_lowercase();
                let query_guards_not_null = src_scope_conjuncts
                    .contains(&Predicate::is_not_null(col(sk_low.as_str())).normalized());
                if query_guards_not_null {
                    continue;
                }
                let Some((nn_ids, nn_labels)) =
                    self.find_not_null(src_key, &sk_low, &src_scope_conjuncts)
                else {
                    return Err(format!(
                        "source key column `{sk_low}` is not proven NOT NULL under SQL `=` matching"
                    ));
                };
                premises.extend(nn_ids);
                labels.extend(nn_labels);
            }
        }

        rewritten_columns.sort();
        Ok(Some(ShortcutPlan {
            col_map,
            rewritten_columns,
            agreement_ids: used_agreement_ids.into_iter().collect(),
            premises: premises.into_iter().collect(),
            labels: labels.into_iter().collect(),
        }))
    }

    fn find_reference_unique(
        &self,
        ref_key: &str,
        ref_key_cols: &BTreeSet<String>,
        ref_scope: &BTreeSet<Predicate>,
        key_matching: Matching,
    ) -> Option<(Vec<FactId>, Vec<String>)> {
        // Check carried Unique facts (supports Sql matching and scoped uniques).
        for (c, u, k) in &self.carried_uniques {
            if k != ref_key {
                continue;
            }
            if !(u.matching == Matching::NullSafe || key_matching == Matching::Sql) {
                continue;
            }
            if !scope_covers(&u.scope.filter, ref_scope) {
                continue;
            }
            if u.columns
                .iter()
                .all(|col| ref_key_cols.contains(&col.as_str().to_lowercase()))
            {
                return Some((vec![c.id.clone()], c.labels.clone()));
            }
        }
        // Check converted UniqueKey / ScopedUniqueKey (has FactId and labels).
        for c in self.bridge.converted() {
            match &c.target {
                crate::bridge::ProverFact::UniqueKey { table, columns } => {
                    if self.resolver.resolve(table).ok().as_deref() == Some(ref_key)
                        && columns.iter().all(|col| ref_key_cols.contains(col))
                    {
                        return Some((vec![c.fact.clone()], c.labels.clone()));
                    }
                }
                crate::bridge::ProverFact::ScopedUniqueKey {
                    table,
                    columns,
                    scope,
                    null_safe,
                } => {
                    if self.resolver.resolve(table).ok().as_deref() != Some(ref_key) {
                        continue;
                    }
                    if !(*null_safe || key_matching == Matching::Sql) {
                        continue;
                    }
                    if !sql_scope_covers(scope, ref_scope) {
                        continue;
                    }
                    if columns.iter().all(|col| ref_key_cols.contains(col)) {
                        return Some((vec![c.fact.clone()], c.labels.clone()));
                    }
                }
                _ => {}
            }
        }
        // Check base schema (may contain caller-provided keys without a contract FactId).
        if let Some(ts) = self.schema.table(ref_key) {
            if ts
                .unique_keys
                .iter()
                .any(|cols| cols.iter().all(|col| ref_key_cols.contains(col)))
            {
                return Some((Vec::new(), Vec::new()));
            }
            for su in &ts.scoped_unique_keys {
                if !(su.matching == kumosql_prover::DeterminantMatching::NullSafe
                    || key_matching == Matching::Sql)
                {
                    continue;
                }
                if !sql_scope_covers(&su.scope, ref_scope) {
                    continue;
                }
                if su.columns.iter().all(|col| ref_key_cols.contains(col)) {
                    return Some((Vec::new(), Vec::new()));
                }
            }
        }
        None
    }

    fn find_inclusion(
        &self,
        src_key: &str,
        ref_key: &str,
        q_key_pairs: &[(String, String)],
        src_scope: &BTreeSet<Predicate>,
        ref_scope: &BTreeSet<Predicate>,
        key_matching: Matching,
    ) -> Option<(Vec<FactId>, Vec<String>)> {
        // Check admitted null-safe inclusions (includes unscoped ones converted to ForeignKey,
        // which otherwise drop the null-safe matching flag).
        for (id, inc, labels) in &self.bridge.null_safe_inclusions {
            let (Ok(ck), Ok(pk)) = (
                self.resolver.resolve(inc.child.relation.as_str()),
                self.resolver.resolve(inc.parent.relation.as_str()),
            ) else {
                continue;
            };
            if ck != src_key || pk != ref_key {
                continue;
            }
            if !scope_covers(&inc.child.filter, src_scope) {
                continue;
            }
            let inc_parent = flatten_conjuncts(std::slice::from_ref(&inc.parent.filter));
            if !ref_scope.iter().all(|p| inc_parent.contains(p)) {
                continue;
            }
            let inc_pairs = normalized_lower_pairs(&inc.child_columns, &inc.parent_columns);
            if inc_pairs == q_key_pairs {
                return Some((vec![id.clone()], labels.clone()));
            }
        }
        // Check carried Inclusion facts (supports scoped child/parent and Sql matching).
        for (c, inc, ck, pk) in &self.carried_inclusions {
            if ck != src_key || pk != ref_key {
                continue;
            }
            if key_matching == Matching::NullSafe && inc.matching != Matching::NullSafe {
                continue;
            }
            if !scope_covers(&inc.child.filter, src_scope) {
                continue;
            }
            // Parent inclusion must guarantee a row inside the query's reference scope:
            // query's ref conjuncts must be a subset of the inclusion's parent conjuncts.
            let inc_parent = flatten_conjuncts(std::slice::from_ref(&inc.parent.filter));
            if !ref_scope.iter().all(|p| inc_parent.contains(p)) {
                continue;
            }
            let inc_pairs = normalized_lower_pairs(&inc.child_columns, &inc.parent_columns);
            if inc_pairs == q_key_pairs {
                return Some((vec![c.id.clone()], c.labels.clone()));
            }
        }
        // Check converted ForeignKey facts (unscoped, Sql matching).
        if ref_scope.is_empty() {
            for c in self.bridge.converted() {
                if let crate::bridge::ProverFact::ForeignKey {
                    table,
                    columns,
                    parent,
                    parent_columns,
                } = &c.target
                {
                    if key_matching == Matching::NullSafe {
                        continue;
                    }
                    if self.resolver.resolve(table).ok().as_deref() == Some(src_key)
                        && self.resolver.resolve(parent).ok().as_deref() == Some(ref_key)
                    {
                        let mut fk_pairs: Vec<(String, String)> = columns
                            .iter()
                            .cloned()
                            .zip(parent_columns.iter().cloned())
                            .collect();
                        fk_pairs.sort();
                        fk_pairs.dedup();
                        if fk_pairs == q_key_pairs {
                            return Some((vec![c.fact.clone()], c.labels.clone()));
                        }
                    }
                }
            }
            // Check base schema foreign_keys (may have no contract FactId).
            if key_matching == Matching::Sql {
                if let Some(ts) = self.schema.table(src_key) {
                    for fk in &ts.foreign_keys {
                        if self.resolver.resolve(&fk.parent).ok().as_deref() != Some(ref_key) {
                            continue;
                        }
                        let mut fk_pairs: Vec<(String, String)> = fk
                            .columns
                            .iter()
                            .map(|s| s.to_lowercase())
                            .zip(fk.parent_columns.iter().map(|s| s.to_lowercase()))
                            .collect();
                        fk_pairs.sort();
                        fk_pairs.dedup();
                        if fk_pairs == q_key_pairs {
                            return Some((Vec::new(), Vec::new()));
                        }
                    }
                }
            }
        }
        None
    }

    fn find_not_null(
        &self,
        src_key: &str,
        col_low: &str,
        src_scope: &BTreeSet<Predicate>,
    ) -> Option<(Vec<FactId>, Vec<String>)> {
        for (c, nn, k) in &self.carried_not_nulls {
            if k == src_key
                && nn.column.as_str().eq_ignore_ascii_case(col_low)
                && scope_covers(&nn.scope.filter, src_scope)
            {
                return Some((vec![c.id.clone()], c.labels.clone()));
            }
        }
        for c in self.bridge.converted() {
            if let crate::bridge::ProverFact::NotNull { table, column } = &c.target {
                if self.resolver.resolve(table).ok().as_deref() == Some(src_key)
                    && column == col_low
                {
                    let labels = self
                        .applied_by_fact
                        .get(&c.fact)
                        .cloned()
                        .unwrap_or_else(|| c.labels.clone());
                    return Some((vec![c.fact.clone()], labels));
                }
            }
        }
        if let Some(ts) = self.schema.table(src_key) {
            if ts.not_null.iter().any(|c| c == col_low) {
                return Some((Vec::new(), Vec::new()));
            }
        }
        None
    }
}

struct ShortcutPlan {
    col_map: BTreeMap<String, String>,
    rewritten_columns: Vec<(String, String)>,
    agreement_ids: Vec<FactId>,
    premises: Vec<FactId>,
    labels: Vec<String>,
}

fn plain_table(factor: &TableFactor) -> Option<(String, String)> {
    match factor {
        TableFactor::Table {
            name,
            alias,
            system_time: None,
            sample: None,
        } => {
            let written = name.parts().join(".");
            let a = alias
                .as_ref()
                .map_or_else(|| name.base_name(), |id| id.value.clone());
            Some((written, a))
        }
        _ => None,
    }
}

fn collect_from_aliases(twj: &kumosql_sql::ast::TableWithJoins) -> Vec<String> {
    let mut out = Vec::new();
    fn push_factor(f: &TableFactor, out: &mut Vec<String>) {
        match f {
            TableFactor::Table { name, alias, .. } => {
                out.push(
                    alias
                        .as_ref()
                        .map_or_else(|| name.base_name(), |id| id.value.clone())
                        .to_lowercase(),
                );
            }
            TableFactor::Derived { alias: Some(a), .. }
            | TableFactor::Unnest { alias: Some(a), .. }
            | TableFactor::TableFunction { alias: Some(a), .. }
            | TableFactor::NestedJoin { alias: Some(a), .. }
            | TableFactor::Pivot { alias: Some(a), .. }
            | TableFactor::Unpivot { alias: Some(a), .. } => out.push(a.value.to_lowercase()),
            TableFactor::NestedJoin { table, alias: None } => {
                push_factor(&table.relation, out);
                for j in &table.joins {
                    push_factor(&j.relation, out);
                }
            }
            _ => {}
        }
    }
    push_factor(&twj.relation, &mut out);
    for j in &twj.joins {
        push_factor(&j.relation, &mut out);
    }
    out
}

fn has_duplicate_aliases(aliases: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    aliases.iter().any(|a| !seen.insert(a.as_str()))
}

fn split_and(expr: &Expr) -> Vec<&Expr> {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = split_and(left);
            out.extend(split_and(right));
            out
        }
        other => vec![other],
    }
}

fn qualified_col(e: &Expr) -> Option<(String, Column)> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some((
            parts[0].value.to_lowercase(),
            Column::new(parts[1].value.to_lowercase()),
        )),
        _ => None,
    }
}

fn parse_join_key_pair(e: &Expr, src: &str, ref_: &str) -> Option<(Column, Column, Matching)> {
    let (left, right, matching) = match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => (left, right, Matching::Sql),
        Expr::IsDistinctFrom {
            left,
            right,
            negated: true,
        } => (left, right, Matching::NullSafe),
        _ => return None,
    };
    let (lq, lc) = qualified_col(left)?;
    let (rq, rc) = qualified_col(right)?;
    if lq == src && rq == ref_ {
        Some((lc, rc, matching))
    } else if lq == ref_ && rq == src {
        Some((rc, lc, matching))
    } else {
        None
    }
}

fn translate_single_table(e: &Expr, qualifier: &str) -> Option<Predicate> {
    translate_predicate(e, Some(qualifier))
}

fn translate_unqualified_predicate(sql: &str) -> Option<Predicate> {
    let expr = parse_expr(sql).ok()?;
    translate_predicate(&expr, None)
}

fn translate_predicate(e: &Expr, qualifier: Option<&str>) -> Option<Predicate> {
    fn lit_val(e: &Expr) -> Option<Value> {
        match e.unnested() {
            Expr::Literal(Literal::Null) => Some(Value::Null),
            Expr::Literal(Literal::Bool(b)) => Some(Value::Bool(*b)),
            Expr::Literal(Literal::Int(s)) => s.parse::<i64>().ok().map(Value::Int),
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => match expr.unnested() {
                Expr::Literal(Literal::Int(s)) => {
                    let v = s.parse::<i128>().ok()?;
                    i64::try_from(-v).ok().map(Value::Int)
                }
                _ => None,
            },
            Expr::Literal(Literal::String(s)) => Some(Value::Str(s.value.clone())),
            _ => None,
        }
    }
    fn term(e: &Expr, qualifier: Option<&str>) -> Option<Term> {
        if let Some(v) = lit_val(e) {
            return Some(lit(v));
        }
        match e.unnested() {
            Expr::Identifier(id) if qualifier.is_none() => Some(col(id.value.to_lowercase())),
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                let q = qualifier?;
                if parts[0].value.eq_ignore_ascii_case(q) {
                    Some(col(parts[1].value.to_lowercase()))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
    fn go(e: &Expr, qualifier: Option<&str>) -> Option<Predicate> {
        Some(match e.unnested() {
            Expr::Literal(Literal::Bool(b)) => {
                if *b {
                    Predicate::True
                } else {
                    Predicate::False
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => Predicate::all([go(left, qualifier)?, go(right, qualifier)?]),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Or,
                right,
            } => Predicate::any([go(left, qualifier)?, go(right, qualifier)?]),
            Expr::BinaryOp { left, op, right } => {
                let cmp = match op {
                    BinaryOperator::Eq => CmpOp::Eq,
                    BinaryOperator::NotEq => CmpOp::Ne,
                    BinaryOperator::Lt => CmpOp::Lt,
                    BinaryOperator::LtEq => CmpOp::Le,
                    BinaryOperator::Gt => CmpOp::Gt,
                    BinaryOperator::GtEq => CmpOp::Ge,
                    _ => return None,
                };
                Predicate::compare(cmp, term(left, qualifier)?, term(right, qualifier)?)
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => go(expr, qualifier)?.negate(),
            Expr::IsNull { expr, negated } => {
                let p = Predicate::is_null(term(expr, qualifier)?);
                if *negated {
                    p.negate()
                } else {
                    p
                }
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => Predicate::compare(
                if *negated {
                    CmpOp::NotDistinct
                } else {
                    CmpOp::Distinct
                },
                term(left, qualifier)?,
                term(right, qualifier)?,
            ),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let mut vals = Vec::with_capacity(list.len());
                for item in list {
                    vals.push(lit_val(item)?);
                }
                let p = Predicate::in_list(term(expr, qualifier)?, vals);
                if *negated {
                    p.negate()
                } else {
                    p
                }
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let s = term(expr, qualifier)?;
                let p = Predicate::all([
                    Predicate::ge(s.clone(), term(low, qualifier)?),
                    Predicate::le(s, term(high, qualifier)?),
                ]);
                if *negated {
                    p.negate()
                } else {
                    p
                }
            }
            Expr::IsBool {
                expr,
                value: Some(wanted),
                negated,
            } => {
                let s = term(expr, qualifier)?;
                let p = Predicate::all([
                    Predicate::eq(s.clone(), lit(*wanted)),
                    Predicate::is_not_null(s),
                ]);
                if *negated {
                    p.negate()
                } else {
                    p
                }
            }
            e @ (Expr::Identifier(_) | Expr::CompoundIdentifier(_)) => {
                let t = term(e, qualifier)?;
                Predicate::eq(t, lit(true))
            }
            _ => return None,
        })
    }
    go(e, qualifier).map(|p| p.normalized())
}

fn lower_predicate(p: &Predicate) -> Predicate {
    fn lt(t: &Term) -> Term {
        match t {
            Term::Column { name } => col(name.as_str().to_lowercase()),
            Term::Value { value } => lit(value.clone()),
            Term::Arith { op, left, right } => Term::arith(*op, lt(left), lt(right)),
        }
    }
    let out = match p {
        Predicate::True => Predicate::True,
        Predicate::False => Predicate::False,
        Predicate::Compare { cmp, left, right } => Predicate::compare(*cmp, lt(left), lt(right)),
        Predicate::IsNull { term } => Predicate::is_null(lt(term)),
        Predicate::In { term, values } => Predicate::in_list(lt(term), values.clone()),
        Predicate::Not { operand } => lower_predicate(operand).negate(),
        Predicate::And { operands } => Predicate::all(operands.iter().map(lower_predicate)),
        Predicate::Or { operands } => Predicate::any(operands.iter().map(lower_predicate)),
    };
    out.normalized()
}

fn flatten_conjuncts(preds: &[Predicate]) -> BTreeSet<Predicate> {
    let mut out = BTreeSet::new();
    fn push(p: &Predicate, out: &mut BTreeSet<Predicate>) {
        match p {
            Predicate::True => {}
            Predicate::And { operands } => {
                for o in operands {
                    push(o, out);
                }
            }
            other => {
                out.insert(other.clone());
            }
        }
    }
    for p in preds {
        push(&lower_predicate(p), &mut out);
    }
    out
}

fn scope_covers(required: &Predicate, query_conjuncts: &BTreeSet<Predicate>) -> bool {
    let req = flatten_conjuncts(std::slice::from_ref(required));
    req.iter().all(|c| query_conjuncts.contains(c))
}

fn sql_scope_covers(sql_conjuncts: &[String], query_conjuncts: &BTreeSet<Predicate>) -> bool {
    for sql in sql_conjuncts {
        let Some(p) = translate_unqualified_predicate(sql) else {
            return false;
        };
        if !scope_covers(&p, query_conjuncts) {
            return false;
        }
    }
    true
}

fn normalized_lower_pairs(a: &[Column], b: &[Column]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = a
        .iter()
        .map(|c| c.as_str().to_lowercase())
        .zip(b.iter().map(|c| c.as_str().to_lowercase()))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

fn select_output_names(sel: &Select) -> BTreeSet<String> {
    sel.projection
        .iter()
        .filter_map(|item| item.output_name().map(|n| n.to_lowercase()))
        .collect()
}

/// Checks every expression in `sel` (excluding the candidate join's own `ON` clause) and optional
/// enclosing `ORDER BY`, collecting every column of `ref_lower` referenced and refusing wildcards,
/// whole-row references, nested field access on `ref_lower`, and unqualified columns outside
/// `ORDER BY` output names.
fn collect_ref_columns(
    sel: &Select,
    order_by: Option<&[OrderByExpr]>,
    skip_join_idx: usize,
    ref_lower: &str,
    output_names: &BTreeSet<String>,
) -> Result<BTreeSet<String>, String> {
    let mut used = BTreeSet::new();
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard(_) => {
                return Err("SELECT * references all columns of the joined table".to_owned());
            }
            SelectItem::QualifiedWildcard { qualifier, .. } => {
                if expr_is_alias(qualifier, ref_lower) {
                    return Err(
                        "SELECT ref.* references all columns of the joined table".to_owned()
                    );
                }
                check_expr(qualifier, ref_lower, None, &mut used)?;
            }
            SelectItem::Expr { expr, .. } => {
                check_expr(expr, ref_lower, None, &mut used)?;
            }
        }
    }
    for (i, j) in sel.from[0].joins.iter().enumerate() {
        if i == skip_join_idx {
            continue;
        }
        if let JoinConstraint::On(on) = &j.constraint {
            check_expr(on, ref_lower, None, &mut used)?;
        }
    }
    if let Some(w) = &sel.where_clause {
        check_expr(w, ref_lower, None, &mut used)?;
    }
    if let Some(gb) = &sel.group_by {
        match gb {
            GroupBy::All => {}
            GroupBy::Items(items) => {
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => check_expr(e, ref_lower, None, &mut used)?,
                        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                            for e in es {
                                check_expr(e, ref_lower, None, &mut used)?;
                            }
                        }
                        GroupByItem::GroupingSets(gs) => {
                            for g in gs {
                                if let GroupByItem::Expr(e) = g {
                                    check_expr(e, ref_lower, None, &mut used)?;
                                } else {
                                    return Err("unsupported GROUPING SETS item".to_owned());
                                }
                            }
                        }
                        GroupByItem::Empty => {}
                    }
                }
            }
        }
    }
    if let Some(h) = &sel.having {
        check_expr(h, ref_lower, None, &mut used)?;
    }
    if let Some(q) = &sel.qualify {
        check_expr(q, ref_lower, None, &mut used)?;
    }
    for w in &sel.window {
        for e in &w.spec.partition_by {
            check_expr(e, ref_lower, None, &mut used)?;
        }
        for o in &w.spec.order_by {
            check_expr(&o.expr, ref_lower, None, &mut used)?;
        }
    }
    if let Some(obs) = order_by {
        for o in obs {
            check_expr(&o.expr, ref_lower, Some(output_names), &mut used)?;
        }
    }
    Ok(used)
}

fn expr_is_alias(e: &Expr, ref_lower: &str) -> bool {
    matches!(e.unnested(), Expr::Identifier(id) if id.value.eq_ignore_ascii_case(ref_lower))
}

fn check_expr(
    e: &Expr,
    ref_lower: &str,
    allowed_aliases: Option<&BTreeSet<String>>,
    used: &mut BTreeSet<String>,
) -> Result<(), String> {
    match e {
        Expr::Identifier(id) => {
            if id.value.eq_ignore_ascii_case(ref_lower) {
                return Err("whole-row reference to the joined table".to_owned());
            }
            if let Some(aliases) = allowed_aliases {
                if aliases.contains(&id.value.to_lowercase()) {
                    return Ok(());
                }
            }
            Err("unqualified column reference could belong to the joined table".to_owned())
        }
        Expr::CompoundIdentifier(parts) => {
            if let Some(first) = parts.first() {
                if first.value.eq_ignore_ascii_case(ref_lower) {
                    if parts.len() == 2 {
                        used.insert(parts[1].value.to_lowercase());
                        return Ok(());
                    }
                    return Err(
                        "nested field access on a joined table column is not supported for join-shortcut rewriting"
                            .to_owned(),
                    );
                }
            }
            Ok(())
        }
        Expr::FieldAccess { expr, .. } => {
            if expr_is_alias(expr, ref_lower) {
                return Err("field access on the joined table alias is not supported".to_owned());
            }
            check_expr(expr, ref_lower, allowed_aliases, used)
        }
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
            check_subquery(q, ref_lower, used)
        }
        Expr::InSubquery { expr, subquery, .. } => {
            check_expr(expr, ref_lower, allowed_aliases, used)?;
            check_subquery(subquery, ref_lower, used)
        }
        Expr::Function(f) => {
            for arg in &f.args {
                match arg {
                    FunctionArg::Expr(a) => check_expr(a, ref_lower, allowed_aliases, used)?,
                    FunctionArg::Wildcard | FunctionArg::Table(_) | FunctionArg::Model(_) => {}
                }
            }
            for o in &f.order_by {
                check_expr(&o.expr, ref_lower, allowed_aliases, used)?;
            }
            if let Some(limit) = &f.limit {
                check_expr(limit, ref_lower, allowed_aliases, used)?;
            }
            if let Some(kumosql_sql::ast::WindowType::Spec(spec)) = &f.over {
                for p in &spec.partition_by {
                    check_expr(p, ref_lower, allowed_aliases, used)?;
                }
                for o in &spec.order_by {
                    check_expr(&o.expr, ref_lower, allowed_aliases, used)?;
                }
            }
            Ok(())
        }
        Expr::Nested(inner)
        | Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::IsBool { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. }
        | Expr::InUnnest { expr: inner, .. } => check_expr(inner, ref_lower, allowed_aliases, used),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            check_expr(left, ref_lower, allowed_aliases, used)?;
            check_expr(right, ref_lower, allowed_aliases, used)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_expr(expr, ref_lower, allowed_aliases, used)?;
            check_expr(low, ref_lower, allowed_aliases, used)?;
            check_expr(high, ref_lower, allowed_aliases, used)
        }
        Expr::InList { expr, list, .. } => {
            check_expr(expr, ref_lower, allowed_aliases, used)?;
            for item in list {
                check_expr(item, ref_lower, allowed_aliases, used)?;
            }
            Ok(())
        }
        Expr::Like { expr, pattern, .. } => {
            check_expr(expr, ref_lower, allowed_aliases, used)?;
            check_expr(pattern, ref_lower, allowed_aliases, used)
        }
        Expr::Case {
            operand,
            branches,
            else_result,
        } => {
            if let Some(op) = operand {
                check_expr(op, ref_lower, allowed_aliases, used)?;
            }
            for branch in branches {
                check_expr(&branch.condition, ref_lower, allowed_aliases, used)?;
                check_expr(&branch.result, ref_lower, allowed_aliases, used)?;
            }
            if let Some(el) = else_result {
                check_expr(el, ref_lower, allowed_aliases, used)?;
            }
            Ok(())
        }
        Expr::Literal(_) | Expr::Parameter(_) => Ok(()),
        other => {
            let mut err = None;
            other.walk_shallow(&mut |child| {
                if err.is_none() {
                    if let Err(e) = check_expr(child, ref_lower, allowed_aliases, used) {
                        err = Some(e);
                        return false;
                    }
                }
                true
            });
            match err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }
}

fn check_subquery(q: &Query, ref_lower: &str, used: &mut BTreeSet<String>) -> Result<(), String> {
    if q.with.is_some() {
        return Err("complex correlated subquery may reference the joined table".to_owned());
    }
    let SetExpr::Select(sel) = &q.body else {
        return Err("complex correlated subquery may reference the joined table".to_owned());
    };
    let shadowed = sel
        .from
        .iter()
        .any(|twj| collect_from_aliases(twj).iter().any(|a| a == ref_lower));
    if shadowed {
        return Ok(());
    }
    let mut err = None;
    q.walk_exprs(|e| {
        if err.is_none() {
            match e {
                Expr::Identifier(id) if id.value.eq_ignore_ascii_case(ref_lower) => {
                    err = Some("whole-row reference to the joined table in subquery".to_owned());
                }
                Expr::CompoundIdentifier(parts) => {
                    if let Some(first) = parts.first() {
                        if first.value.eq_ignore_ascii_case(ref_lower) {
                            if parts.len() == 2 {
                                used.insert(parts[1].value.to_lowercase());
                            } else {
                                err = Some(
                                    "nested field access on joined table in subquery".to_owned(),
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn apply_shortcut(
    sel: &mut Select,
    order_by: Option<&mut Vec<OrderByExpr>>,
    join_idx: usize,
    src_alias: &str,
    ref_alias: &str,
    col_map: &BTreeMap<String, String>,
) {
    let ref_lower = ref_alias.to_lowercase();
    sel.from[0].joins.remove(join_idx);

    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, alias } = item {
            if alias.is_none() {
                if let Expr::CompoundIdentifier(parts) = expr {
                    if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(&ref_lower) {
                        let ref_col_low = parts[1].value.to_lowercase();
                        if let Some(src_col) = col_map.get(&ref_col_low) {
                            if !src_col.eq_ignore_ascii_case(&parts[1].value) {
                                *alias = Some(parts[1].clone());
                            }
                        }
                    }
                }
            }
            rewrite_expr(expr, src_alias, &ref_lower, col_map);
        }
    }
    for j in &mut sel.from[0].joins {
        if let JoinConstraint::On(on) = &mut j.constraint {
            rewrite_expr(on, src_alias, &ref_lower, col_map);
        }
    }
    if let Some(w) = &mut sel.where_clause {
        rewrite_expr(w, src_alias, &ref_lower, col_map);
    }
    if let Some(GroupBy::Items(items)) = &mut sel.group_by {
        for item in items {
            match item {
                GroupByItem::Expr(e) => rewrite_expr(e, src_alias, &ref_lower, col_map),
                GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                    for e in es {
                        rewrite_expr(e, src_alias, &ref_lower, col_map);
                    }
                }
                GroupByItem::GroupingSets(gs) => {
                    for g in gs {
                        if let GroupByItem::Expr(e) = g {
                            rewrite_expr(e, src_alias, &ref_lower, col_map);
                        }
                    }
                }
                GroupByItem::Empty => {}
            }
        }
    }
    if let Some(h) = &mut sel.having {
        rewrite_expr(h, src_alias, &ref_lower, col_map);
    }
    if let Some(q) = &mut sel.qualify {
        rewrite_expr(q, src_alias, &ref_lower, col_map);
    }
    for w in &mut sel.window {
        for p in &mut w.spec.partition_by {
            rewrite_expr(p, src_alias, &ref_lower, col_map);
        }
        for o in &mut w.spec.order_by {
            rewrite_expr(&mut o.expr, src_alias, &ref_lower, col_map);
        }
    }
    if let Some(obs) = order_by {
        for o in obs {
            rewrite_expr(&mut o.expr, src_alias, &ref_lower, col_map);
        }
    }
}

fn rewrite_expr(
    expr: &mut Expr,
    src_alias: &str,
    ref_lower: &str,
    col_map: &BTreeMap<String, String>,
) {
    kumosql_sql::ast::walk_expr_mut(expr, false, &mut |e| {
        if let Expr::CompoundIdentifier(parts) = e {
            if parts.len() == 2 && parts[0].value.eq_ignore_ascii_case(ref_lower) {
                if let Some(src_col) = col_map.get(&parts[1].value.to_lowercase()) {
                    parts[0] = Ident::new(src_alias);
                    parts[1] = Ident::new(src_col.clone());
                }
            }
        }
        // Rewrite correlated references inside subqueries that don't shadow ref_lower.
        match e {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                rewrite_subquery(q, src_alias, ref_lower, col_map);
            }
            Expr::InSubquery { subquery, .. } => {
                rewrite_subquery(subquery, src_alias, ref_lower, col_map);
            }
            _ => {}
        }
    });
}

fn rewrite_subquery(
    q: &mut Query,
    src_alias: &str,
    ref_lower: &str,
    col_map: &BTreeMap<String, String>,
) {
    let SetExpr::Select(sel) = &mut q.body else {
        return;
    };
    if sel
        .from
        .iter()
        .any(|twj| collect_from_aliases(twj).iter().any(|a| a == ref_lower))
    {
        return;
    }
    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_expr(expr, src_alias, ref_lower, col_map);
        }
    }
    if let Some(w) = &mut sel.where_clause {
        rewrite_expr(w, src_alias, ref_lower, col_map);
    }
    if let Some(GroupBy::Items(items)) = &mut sel.group_by {
        for item in items {
            match item {
                GroupByItem::Expr(e) => rewrite_expr(e, src_alias, ref_lower, col_map),
                GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                    for e in es {
                        rewrite_expr(e, src_alias, ref_lower, col_map);
                    }
                }
                GroupByItem::GroupingSets(gs) => {
                    for g in gs {
                        if let GroupByItem::Expr(e) = g {
                            rewrite_expr(e, src_alias, ref_lower, col_map);
                        }
                    }
                }
                GroupByItem::Empty => {}
            }
        }
    }
    if let Some(h) = &mut sel.having {
        rewrite_expr(h, src_alias, ref_lower, col_map);
    }
    if let Some(qual) = &mut sel.qualify {
        rewrite_expr(qual, src_alias, ref_lower, col_map);
    }
    for w in &mut sel.window {
        for p in &mut w.spec.partition_by {
            rewrite_expr(p, src_alias, ref_lower, col_map);
        }
        for o in &mut w.spec.order_by {
            rewrite_expr(&mut o.expr, src_alias, ref_lower, col_map);
        }
    }
    for o in &mut q.order_by {
        rewrite_expr(&mut o.expr, src_alias, ref_lower, col_map);
    }
    for j in sel.from.iter_mut().flat_map(|t| &mut t.joins) {
        if let JoinConstraint::On(on) = &mut j.constraint {
            rewrite_expr(on, src_alias, ref_lower, col_map);
        }
    }
}
