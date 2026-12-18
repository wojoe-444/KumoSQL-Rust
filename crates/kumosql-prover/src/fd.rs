//! Functional dependencies: declared facts, Armstrong closure with premise paths, and the
//! dependencies a `SELECT` derives from its own text.
//!
//! A functional dependency `X -> Y` on a table says: **rows that agree on `X` agree on `Y`**, where
//! agreement on the determinant follows [`DeterminantMatching`] (`NULL` equals `NULL` for the
//! default [`DeterminantMatching::NullSafe`], the semantics of `GROUP BY`) and agreement on the
//! dependents is **always** `IS NOT DISTINCT FROM`: a group mixing `NULL` and a value violates the
//! dependency (`COUNT(DISTINCT y) > 1` alone misses it, see [`FunctionalDependency::violation_sql`]).
//!
//! **A dependency is not a key.** It holds on a bag with duplicate identical rows and says nothing
//! about uniqueness: nothing in this module (or in [`crate::fd_rewrite`]) ever infers that rows are
//! distinct from a functional dependency alone. Distinctness comes only from a declared unique key.
//!
//! # Closure
//!
//! [`FdSet`] holds [`Rule`]s over *elements*, which are lower-case `alias.column` strings (or the
//! text of an expression a caller treats as one value). [`FdSet::closure`] applies the Armstrong
//! axioms (reflexivity, augmentation and transitivity are exactly what the fixed-point loop does) and
//! remembers which rule first produced every element, so [`Closure::explain`] can list the **premise
//! path** of any conclusion: the declared dependencies, keys, join conditions and filters it rests
//! on, and nothing else. The set is bounded ([`MAX_RULES`]); rules beyond the bound are dropped,
//! which only loses conclusions.
//!
//! # Where rules come from
//!
//! [`select_rules`] derives, for one `SELECT`, rules from
//!
//! * declared dependencies of its base tables, **only when their scope is respected**: a scoped
//!   dependency (`WHERE status = 'active'` on the table) applies only if the query itself filters
//!   that table with the same conjuncts; a dependency whose determinant uses SQL matching applies
//!   only when the determinant columns are known non-`NULL` there;
//! * declared unique keys (`key -> every column of the table`);
//! * `WHERE` and inner-join `ON` conjuncts: `col = <constant>` and `col IS NULL` give `{} -> col`,
//!   and `a = b` gives `a -> b` and `b -> a`;
//! * an equi-join to a unique key (`l.x = r.k` with `r.k` a key of `r`): `l.x -> every column of r`
//!   for `INNER` and `LEFT` joins whose other `ON` conjuncts only read `r`;
//! * deterministic functions, lazily: [`Closure::determines_expr`] accepts `f(x)` when `x` is
//!   determined and `f` is deterministic.
//!
//! Equality rules (including join pairs) require identical known scalar domains. STRING
//! comparisons are skipped because the schema cannot verify collation.
//!
//! The null-supplying side of an outer join keeps a declared dependency or key only when its
//! determinant is nonempty and its columns are `NOT NULL` in the table: a null-extended row agrees with a real row on a
//! `NULL` determinant but not on the dependents.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::{Deserialize, Serialize};

use crate::util::{quote_ident, quote_path, split_conjuncts};

/// The most rules one [`FdSet`] keeps. More are dropped (never guessed).
pub const MAX_RULES: usize = 256;

/// How a determinant tuple containing `NULL` compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeterminantMatching {
    /// `IS NOT DISTINCT FROM`: `NULL` agrees with `NULL` (`GROUP BY`, `uniqueKey`). The default.
    #[default]
    NullSafe,
    /// SQL `=`: a determinant tuple with a `NULL` agrees with nothing, so such rows are exempt.
    Sql,
}

impl DeterminantMatching {
    fn is_null_safe(&self) -> bool {
        *self == DeterminantMatching::NullSafe
    }
}

/// A declared functional dependency of one table. Column names are lower-case.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FunctionalDependency {
    /// The determining columns; empty means the dependents are constant across the scope.
    #[serde(default)]
    pub determinant: Vec<String>,
    /// The determined columns.
    pub dependent: Vec<String>,
    /// SQL conjuncts over the table's own (unqualified) columns that a row must satisfy for the
    /// dependency to speak about it. Empty: every row. A query uses the dependency only when it
    /// applies the same conjuncts to the table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    /// How determinant tuples containing `NULL` compare.
    #[serde(default, skip_serializing_if = "DeterminantMatching::is_null_safe")]
    pub determinant_matching: DeterminantMatching,
}

impl FunctionalDependency {
    /// `determinant -> dependent` on every row, null-safe determinant.
    pub fn new<D: AsRef<str>, P: AsRef<str>>(
        determinant: impl IntoIterator<Item = D>,
        dependent: impl IntoIterator<Item = P>,
    ) -> Self {
        let lower = |c: &str| c.to_lowercase();
        FunctionalDependency {
            determinant: determinant.into_iter().map(|c| lower(c.as_ref())).collect(),
            dependent: dependent.into_iter().map(|c| lower(c.as_ref())).collect(),
            scope: Vec::new(),
            determinant_matching: DeterminantMatching::NullSafe,
        }
    }

    /// Limit the dependency to rows satisfying `conjunct` (SQL over the table's own columns).
    pub fn scoped(mut self, conjunct: impl Into<String>) -> Self {
        self.scope.push(conjunct.into());
        self
    }

    /// Read the determinant with SQL `=` matching (rows with a `NULL` determinant are exempt).
    pub fn sql_matching(mut self) -> Self {
        self.determinant_matching = DeterminantMatching::Sql;
        self
    }

    /// The dependency in words, structure only.
    pub fn text(&self, table: &str) -> String {
        let scope = if self.scope.is_empty() {
            String::new()
        } else {
            " within the declared scope".to_string()
        };
        let matching = match self.determinant_matching {
            DeterminantMatching::NullSafe => "",
            DeterminantMatching::Sql => ", determinant matched with SQL equality",
        };
        format!(
            "({}) -> ({}) in {table}{scope}{matching} (declared functional dependency)",
            self.determinant.join(", "),
            self.dependent.join(", ")
        )
    }

    /// A query that returns **no rows exactly when** the dependency holds on `table`.
    ///
    /// Dependents are compared null-safely: a group of rows agreeing on the determinant that mixes
    /// `NULL` and a value is a violation, which `COUNT(DISTINCT y) > 1` alone does not see. Duplicate
    /// identical rows are not violations. Under [`DeterminantMatching::Sql`] rows with a `NULL`
    /// determinant column are left out. The query reads the table and nothing else.
    pub fn violation_sql(&self, table: &str) -> String {
        let t = quote_path(table);
        let mut filters: Vec<String> = self.scope.iter().map(|s| format!("({s})")).collect();
        if self.determinant_matching == DeterminantMatching::Sql {
            filters.extend(
                self.determinant
                    .iter()
                    .map(|c| format!("{} IS NOT NULL", quote_ident(c))),
            );
        }
        let filter = if filters.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", filters.join(" AND "))
        };
        let disagree: Vec<String> = self
            .dependent
            .iter()
            .map(|y| {
                let y = quote_ident(y);
                format!("COUNT(DISTINCT {y}) > 1 OR (COUNT({y}) > 0 AND COUNT({y}) < COUNT(*))")
            })
            .collect();
        let having = disagree.join(" OR ");
        if self.determinant.is_empty() {
            // no grouping columns: a single group over the whole scope
            let counts: Vec<String> = self
                .dependent
                .iter()
                .enumerate()
                .map(|(i, y)| {
                    let y = quote_ident(y);
                    format!("COUNT(DISTINCT {y}) AS d{i}, COUNT({y}) AS c{i}")
                })
                .collect();
            let cond: Vec<String> = (0..self.dependent.len())
                .map(|i| format!("d{i} > 1 OR (c{i} > 0 AND c{i} < n)"))
                .collect();
            return format!(
                "SELECT n FROM (SELECT COUNT(*) AS n, {} FROM {t}{filter}) WHERE {}",
                counts.join(", "),
                cond.join(" OR ")
            );
        }
        let det: Vec<String> = self.determinant.iter().map(|c| quote_ident(c)).collect();
        format!(
            "SELECT {d} FROM {t}{filter} GROUP BY {d} HAVING {having}",
            d = det.join(", ")
        )
    }

    /// Lower-case, deduplicated, dependents that are determinants removed. `None` when nothing is
    /// left to determine.
    pub fn normalized(&self) -> Option<FunctionalDependency> {
        let mut det: Vec<String> = Vec::new();
        for c in &self.determinant {
            let c = c.to_lowercase();
            if !det.contains(&c) {
                det.push(c);
            }
        }
        let mut dep: Vec<String> = Vec::new();
        for c in &self.dependent {
            let c = c.to_lowercase();
            if !det.contains(&c) && !dep.contains(&c) {
                dep.push(c);
            }
        }
        if dep.is_empty() {
            return None;
        }
        Some(FunctionalDependency {
            determinant: det,
            dependent: dep,
            scope: self.scope.clone(),
            determinant_matching: self.determinant_matching,
        })
    }
}

// ------------------------------------------------------------------------------------ closure

/// What a rule determines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dependent {
    /// These elements.
    Elements(BTreeSet<String>),
    /// Every column of the source with this alias (a key determines its whole row).
    AllOf(String),
}

/// `determinant -> dependent`, with the premise it rests on in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The determining elements (empty: the dependents are constants).
    pub determinant: BTreeSet<String>,
    /// What they determine.
    pub dependent: Dependent,
    /// The premise, in words (a declared fact, a key, a filter, a join condition).
    pub premise: String,
}

/// A bounded set of rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FdSet {
    rules: Vec<Rule>,
}

impl FdSet {
    /// An empty set.
    pub fn new() -> Self {
        FdSet::default()
    }

    /// The rules, in insertion order.
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Whether there are no rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Add a rule unless it is trivial, a duplicate, or the set is full. Returns whether it was kept.
    pub fn push(&mut self, rule: Rule) -> bool {
        if let Dependent::Elements(dep) = &rule.dependent {
            if dep.is_subset(&rule.determinant) {
                return false;
            }
        }
        if self.rules.len() >= MAX_RULES || self.rules.contains(&rule) {
            return false;
        }
        self.rules.push(rule);
        true
    }

    /// `determinant -> dependent` with `premise`.
    pub fn add<D, P>(
        &mut self,
        determinant: impl IntoIterator<Item = D>,
        dependent: impl IntoIterator<Item = P>,
        premise: impl Into<String>,
    ) -> bool
    where
        D: Into<String>,
        P: Into<String>,
    {
        self.push(Rule {
            determinant: determinant.into_iter().map(Into::into).collect(),
            dependent: Dependent::Elements(dependent.into_iter().map(Into::into).collect()),
            premise: premise.into(),
        })
    }

    /// A key: `determinant -> every column of alias`.
    pub fn add_key<D: Into<String>>(
        &mut self,
        determinant: impl IntoIterator<Item = D>,
        alias: &str,
        premise: impl Into<String>,
    ) -> bool {
        self.push(Rule {
            determinant: determinant.into_iter().map(Into::into).collect(),
            dependent: Dependent::AllOf(alias.to_string()),
            premise: premise.into(),
        })
    }

    /// The closure of `start`: every element it determines under the rules.
    pub fn closure<S: Into<String>>(&self, start: impl IntoIterator<Item = S>) -> Closure<'_> {
        let start: BTreeSet<String> = start.into_iter().map(Into::into).collect();
        let mut closure = Closure {
            set: self,
            start,
            produced: BTreeMap::new(),
            full: BTreeMap::new(),
        };
        loop {
            let mut changed = false;
            for (i, rule) in self.rules.iter().enumerate() {
                if !rule.determinant.iter().all(|e| closure.contains(e)) {
                    continue;
                }
                match &rule.dependent {
                    Dependent::Elements(dep) => {
                        for e in dep {
                            if !closure.contains(e) {
                                closure.produced.insert(e.clone(), i);
                                changed = true;
                            }
                        }
                    }
                    Dependent::AllOf(alias) => {
                        if !closure.full.contains_key(alias) {
                            closure.full.insert(alias.clone(), i);
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                return closure;
            }
        }
    }

    /// The rules restricted to `exposed` `(element, name)` pairs: a rule survives when its whole
    /// determinant is exposed, and its dependents are everything exposed that the determinant's
    /// closure determines. Sound and incomplete: chains through hidden elements are kept only when
    /// they start from one rule's determinant. Premises are carried along.
    pub fn project(&self, exposed: &[(String, String)]) -> Vec<NamedRule> {
        let by_element: BTreeMap<&str, &str> = exposed
            .iter()
            .map(|(e, n)| (e.as_str(), n.as_str()))
            .collect();
        let mut out: Vec<NamedRule> = Vec::new();
        for rule in &self.rules {
            let Some(det): Option<Vec<String>> = rule
                .determinant
                .iter()
                .map(|e| by_element.get(e.as_str()).map(|n| (*n).to_string()))
                .collect()
            else {
                continue;
            };
            let closure = self.closure(rule.determinant.iter().cloned());
            let det_names: BTreeSet<&String> = det.iter().collect();
            let mut dep: Vec<String> = Vec::new();
            let mut premises: Vec<String> = Vec::new();
            for (element, name) in exposed {
                if det_names.contains(name) || !closure.contains(element) {
                    continue;
                }
                dep.push(name.clone());
                for p in closure.explain(std::slice::from_ref(element)) {
                    if !premises.contains(&p) {
                        premises.push(p);
                    }
                }
            }
            if dep.is_empty() {
                continue;
            }
            let candidate = NamedRule {
                determinant: det,
                dependent: dep,
                premise: premises.join("; "),
            };
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
        out
    }
}

/// A rule over output column names (what a subquery or CTE exposes), with its premises joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRule {
    /// The determining output columns.
    pub determinant: Vec<String>,
    /// The determined output columns.
    pub dependent: Vec<String>,
    /// The premises it rests on, in words.
    pub premise: String,
}

/// The elements determined by a starting set, with the rule that produced each.
#[derive(Debug, Clone)]
pub struct Closure<'a> {
    set: &'a FdSet,
    start: BTreeSet<String>,
    produced: BTreeMap<String, usize>,
    full: BTreeMap<String, usize>,
}

fn alias_of(element: &str) -> Option<&str> {
    element.split_once('.').map(|(a, _)| a)
}

impl Closure<'_> {
    /// Whether `element` is in the starting set, was derived, or belongs to a source whose every
    /// column is determined.
    pub fn contains(&self, element: &str) -> bool {
        self.start.contains(element)
            || self.produced.contains_key(element)
            || alias_of(element).is_some_and(|a| self.full.contains_key(a))
    }

    /// Whether every column of the source `alias` is determined.
    pub fn determines_source(&self, alias: &str) -> bool {
        self.full.contains_key(alias)
    }

    /// Whether `expr` is determined: a determined element, a literal or parameter, or a
    /// deterministic expression (no aggregate, window, subquery, lambda, or volatile or
    /// order-dependent call) whose every column is determined. `element_of` names a column
    /// reference as an element (`None` when it cannot be resolved, which is never determined).
    pub fn determines_expr(
        &self,
        expr: &Expr,
        element_of: &dyn Fn(&Expr) -> Option<String>,
    ) -> bool {
        if let Some(e) = element_of(expr) {
            if self.contains(&e) {
                return true;
            }
        }
        if expr_text_element(expr).is_some_and(|t| self.contains(&t)) {
            return true;
        }
        let e = expr.unnested();
        match e {
            Expr::Literal(_) | Expr::Parameter(_) => return true,
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => return false,
            _ => {}
        }
        if !is_pure(e) {
            return false;
        }
        let columns = collect_columns(e);
        if columns.is_empty() && !matches!(e, Expr::Literal(_)) {
            // a call with no column inside: constant only if the whole call is
            return crate::util::is_constant(e);
        }
        columns
            .iter()
            .all(|c| element_of(c).is_some_and(|el| self.contains(&el)))
    }

    /// The premises behind `goals`, each once, in the order the closure needed them. An element
    /// that was in the starting set needs none.
    pub fn explain(&self, goals: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<String> = goals.to_vec();
        while let Some(goal) = stack.pop() {
            if !seen.insert(goal.clone()) || self.start.contains(&goal) {
                continue;
            }
            let rule = if let Some(&i) = self.produced.get(&goal) {
                Some(i)
            } else {
                alias_of(&goal).and_then(|a| self.full.get(a).copied())
            };
            let Some(i) = rule else { continue };
            let rule = &self.set.rules[i];
            if !out.contains(&rule.premise) {
                out.push(rule.premise.clone());
            }
            stack.extend(rule.determinant.iter().cloned());
        }
        out
    }
}

/// The text of an expression used as a group or order element (qualifiers already normalized by
/// the caller are not assumed): printed SQL, lower-cased.
fn expr_text_element(e: &Expr) -> Option<String> {
    match e.unnested() {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => None,
        other => Some(expr_to_sql(other).to_lowercase()),
    }
}

fn collect_columns(e: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    crate::util::visit_shallow(e, &mut |x| {
        if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            out.push(x.clone());
        }
    });
    out
}

/// A deterministic, pure expression: nothing volatile, aggregated, windowed or subquery-based.
fn is_pure(e: &Expr) -> bool {
    use crate::volatile::scan_expr;
    if crate::util::contains_aggregate(e)
        || crate::util::contains_window(e)
        || crate::util::contains_subquery(e)
    {
        return false;
    }
    let mut ok = true;
    crate::util::visit_shallow(e, &mut |x| {
        if matches!(
            x,
            Expr::Lambda { .. }
                | Expr::ScalarWith { .. }
                | Expr::Default
                | Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
        ) {
            ok = false;
        }
    });
    if !ok {
        return false;
    }
    let n = scan_expr(e);
    n.per_row.is_empty()
        && n.stable.is_empty()
        && n.order_dependent.is_empty()
        && n.approximate.is_empty()
        && n.routines.is_empty()
}

// ------------------------------------------------------------------------ rules of one SELECT

/// A rule a derived source (subquery or CTE) exposes: unqualified output names.
pub type DerivedRule = NamedRule;

/// What is known about one source of a `FROM` clause, in `FROM` order (a flattened nested join
/// contributes one source per table).
#[derive(Debug, Clone, Default)]
pub struct SourceFacts {
    /// The alias, lower-case.
    pub alias: String,
    /// A label for premises: the base table's name, or `subquery x`.
    pub label: String,
    /// Unique keys as unqualified lower-case columns, each with its basis in words.
    pub keys: Vec<(Vec<String>, String)>,
    /// Declared functional dependencies of a base table.
    pub declared: Vec<FunctionalDependency>,
    /// Known BigQuery types by lower-case column name. Unknown domains cannot prove equality.
    pub types: BTreeMap<String, String>,
    /// Columns declared `NOT NULL` in the base table.
    pub not_null: BTreeSet<String>,
    /// Rules a subquery or CTE source exposes.
    pub derived: Vec<DerivedRule>,
    /// The join that introduced this source (`None` for the first source of a `FROM` item).
    pub join_kind: Option<JoinKind>,
    /// That join's `ON` condition.
    pub on: Option<Expr>,
    /// The source is nulled by an outer join.
    pub null_supplied: bool,
    /// Nothing may be derived from this source (a table function, a nested join, `UNNEST`).
    pub opaque: bool,
}

impl SourceFacts {
    pub(crate) fn base(
        alias: String,
        label: String,
        table: Option<&crate::schema::TableSchema>,
    ) -> Self {
        let mut facts = Self {
            alias,
            label,
            ..Self::default()
        };
        if let Some(t) = table {
            facts.keys = t
                .unique_keys
                .iter()
                .map(|k| {
                    let basis = format!(
                        "({}) is unique in {} (declared key)",
                        k.join(", "),
                        facts.label
                    );
                    (k.clone(), basis)
                })
                .collect();
            facts.declared = t.functional_dependencies.clone();
            facts.not_null = t.not_null.iter().cloned().collect();
            facts.types = t.types.clone().into_iter().collect();
            // Groups, partitions, ties and `IS NOT DISTINCT FROM` compare values the way BigQuery
            // does, which makes distinct FLOAT64, INTERVAL or collated values peers (`0.0` and
            // `-0.0`, `'A'` and `'a'` under `und:ci`). A key or dependency through such a column
            // says nothing about rows that only compare equal on it: neither is used. A dependent
            // of that kind is kept; rows that agree on it can still show different values.
            let types = facts.types.clone();
            let inexact = |c: &String| {
                types.get(&c.to_lowercase()).is_some_and(|t| {
                    crate::schema::key_comparison(c, Some(t))
                        == crate::schema::KeyComparison::Inexact
                })
            };
            facts.keys.retain(|(cols, _)| !cols.iter().any(inexact));
            facts
                .declared
                .retain(|d| !d.determinant.iter().any(inexact));
        }
        facts
    }
}

// GROUP BY names can refer to SELECT aliases, which take precedence over input columns.
// Refuse shadowing before attributing a grouping element to a source.
pub(crate) fn grouping_expr<'a>(e: &'a Expr, s: &'a Select) -> Option<&'a Expr> {
    // Ordinals refer directly to projection expressions, before alias lookup. A star
    // before the position makes its index unknowable without expanding the schema.
    if let Expr::Literal(Literal::Int(t)) = e.unnested() {
        let n = t.parse::<usize>().ok()?;
        let (item, preceding) = s.projection.get(..n)?.split_last()?;
        if preceding
            .iter()
            .any(|i| !matches!(i, SelectItem::Expr { .. }))
        {
            return None;
        }
        return match item {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        };
    }
    (!shadows_input(e, s)).then_some(e)
}

pub(crate) fn shadows_input(e: &Expr, s: &Select) -> bool {
    // A path can start with a struct-valued output alias as well as a table name.
    let id = match e.unnested() {
        Expr::Identifier(id) => id,
        Expr::CompoundIdentifier(parts) if !parts.is_empty() => &parts[0],
        _ => return false,
    };
    s.projection.iter().any(|item| {
        let SelectItem::Expr { expr, .. } = item else {
            return false;
        };
        // Field paths also supply implicit aliases (e.g. payload.b AS b).
        !matches!(expr.unnested(), Expr::Identifier(col) if col.value.eq_ignore_ascii_case(&id.value))
            && item.output_name().is_some_and(|name| name.eq_ignore_ascii_case(&id.value))
    })
}

/// How many sources a `FROM` factor contributes when flattened (a nested join one per table).
pub fn factor_width(f: &TableFactor) -> usize {
    match f {
        TableFactor::NestedJoin { table, .. } => {
            factor_width(&table.relation)
                + table
                    .joins
                    .iter()
                    .map(|j| factor_width(&j.relation))
                    .sum::<usize>()
        }
        _ => 1,
    }
}

/// The join structure of a `SELECT`'s `FROM`, one entry per flattened source:
/// `(join kind, ON, null_supplied, opaque)`.
pub fn from_layout(select: &Select) -> Vec<(Option<JoinKind>, Option<Expr>, bool, bool)> {
    let mut out = Vec::new();
    for item in &select.from {
        let start = out.len();
        let nested = factor_width(&item.relation);
        out.push((None, None, false, nested > 1));
        for _ in 1..nested {
            out.push((None, None, false, true));
        }
        for j in &item.joins {
            let width = factor_width(&j.relation);
            let on = match &j.constraint {
                JoinConstraint::On(e) => Some(e.clone()),
                _ => None,
            };
            // USING and NATURAL joins merge columns: nothing is derived from them
            let opaque = width > 1 || j.natural || matches!(j.constraint, JoinConstraint::Using(_));
            let idx = out.len();
            out.push((Some(j.kind), on, false, opaque));
            for _ in 1..width {
                out.push((Some(j.kind), None, false, true));
            }
            match j.kind {
                JoinKind::Left => out[idx].2 = true,
                JoinKind::Right => {
                    for e in &mut out[start..idx] {
                        e.2 = true;
                    }
                }
                JoinKind::Full => {
                    for e in &mut out[start..=idx] {
                        e.2 = true;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

struct Resolver<'a> {
    sources: &'a [SourceFacts],
}

impl Resolver<'_> {
    /// `(source index, column)` of a plain column reference.
    fn column(&self, e: &Expr) -> Option<(usize, String)> {
        match e.unnested() {
            Expr::Identifier(i) if self.sources.len() == 1 => Some((0, i.value.to_lowercase())),
            Expr::CompoundIdentifier(p) if p.len() == 2 => {
                let a = p[0].value.to_lowercase();
                let idx = self.sources.iter().position(|s| s.alias == a)?;
                Some((idx, p[1].value.to_lowercase()))
            }
            _ => None,
        }
    }

    // Only accept identical known comparison domains. In particular, conversion to FLOAT64
    // can collapse distinct integers. STRING needs collation metadata we do not have. FLOAT64
    // equality holds for 0.0 and -0.0, so it fixes no value either.
    fn domain(&self, e: &Expr) -> Option<&str> {
        let Some((idx, name)) = self.column(e) else {
            return Some(match e.unnested() {
                Expr::Literal(Literal::Int(_)) => "INT64",
                Expr::Literal(Literal::Numeric(_)) => "NUMERIC",
                Expr::Literal(Literal::BigNumeric(_)) => "BIGNUMERIC",
                Expr::Literal(Literal::Bool(_)) => "BOOL",
                Expr::Literal(Literal::Date(_)) => "DATE",
                Expr::Literal(Literal::Datetime(_)) => "DATETIME",
                Expr::Literal(Literal::Time(_)) => "TIME",
                Expr::Literal(Literal::Timestamp(_)) => "TIMESTAMP",
                Expr::Literal(Literal::Bytes(_)) => "BYTES",
                _ => return None,
            });
        };
        let ty = self.sources[idx].types.get(&name)?.as_str();
        matches!(
            ty,
            "INT64"
                | "NUMERIC"
                | "BIGNUMERIC"
                | "BOOL"
                | "DATE"
                | "DATETIME"
                | "TIME"
                | "TIMESTAMP"
                | "BYTES"
        )
        .then_some(ty)
    }

    fn compatible(&self, left: &Expr, right: &Expr) -> bool {
        self.domain(left)
            .is_some_and(|ty| self.domain(right) == Some(ty))
    }

    fn element(&self, e: &Expr) -> Option<String> {
        let (i, c) = self.column(e)?;
        Some(format!("{}.{c}", self.sources[i].alias))
    }
}

/// The element naming a plain column reference of a `SELECT` over `aliases`: `alias.column`,
/// lower-case, with an unqualified column attributed to the only source.
pub fn column_element(e: &Expr, aliases: &[String]) -> Option<String> {
    match e.unnested() {
        Expr::Identifier(i) if aliases.len() == 1 => {
            Some(format!("{}.{}", aliases[0], i.value.to_lowercase()))
        }
        Expr::CompoundIdentifier(p) if p.len() == 2 => {
            let a = p[0].value.to_lowercase();
            aliases
                .contains(&a)
                .then(|| format!("{a}.{}", p[1].value.to_lowercase()))
        }
        _ => None,
    }
}

fn lowercase_idents(e: &mut Expr) {
    walk_expr_mut(e, false, &mut |x| match x {
        Expr::Identifier(i) => *i = Ident::new(i.value.to_lowercase()),
        Expr::CompoundIdentifier(parts) => {
            for p in parts {
                *p = Ident::new(p.value.to_lowercase());
            }
        }
        _ => {}
    });
}

/// A conjunct's canonical text with every identifier lower-case, or `None` when it cannot be read.
pub fn canonical_conjunct(e: &Expr) -> Option<String> {
    let mut e = e.clone();
    lowercase_idents(&mut e);
    let e = crate::canonical::canonicalize_expr(&e).ok()?;
    Some(expr_to_sql(&e))
}

/// The canonical text of a declared scope conjunct (SQL over a table's unqualified columns).
pub(crate) fn canonical_scope_text(text: &str) -> Option<String> {
    let e = kumosql_sql::parse_expr(text).ok()?;
    // A declared scope is a fact about the table's own rows. A routine call would also make it a
    // fact about the routine, which an earlier statement of a script can replace without writing
    // the table (VP-07.O2): such a scope is never matched.
    if !crate::volatile::scan_expr(&e).routines.is_empty() {
        return None;
    }
    canonical_conjunct(&e)
}

/// The canonical text of `conjunct` with its `alias.` qualifiers stripped, when it filters
/// `alias` alone: it reads at least one column, every column it reads is `alias.column`, and it
/// has no subquery. An unqualified column could belong to another table, so it disqualifies the
/// conjunct. The text is comparable with [`canonical_scope_text`].
pub(crate) fn own_conjunct_text(conjunct: &Expr, alias: &str) -> Option<String> {
    let refs = column_refs(conjunct)?;
    let own =
        |r: &Expr| matches!(r, Expr::CompoundIdentifier(p) if p.len() == 2 && p[0].value == alias);
    if refs.is_empty() || !refs.iter().all(own) {
        return None;
    }
    let mut stripped = conjunct.clone();
    walk_expr_mut(&mut stripped, false, &mut |x| {
        if let Expr::CompoundIdentifier(p) = x {
            if p.len() == 2 {
                *x = Expr::Identifier(Ident::new(p[1].value.to_lowercase()));
            }
        }
    });
    canonical_conjunct(&stripped)
}

/// The columns of `e`: every identifier it mentions, or `None` for an expression with a subquery.
fn column_refs(e: &Expr) -> Option<Vec<Expr>> {
    if crate::util::contains_subquery(e) {
        return None;
    }
    let mut out = Vec::new();
    crate::util::visit_shallow(e, &mut |x| {
        if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            out.push(x.clone());
        }
    });
    Some(out)
}

/// The top-level conjuncts of `select`'s `WHERE` plus those of its inner and cross joins' `ON`.
fn filter_conjuncts(select: &Select, sources: &[SourceFacts]) -> Vec<Expr> {
    let mut out = Vec::new();
    if let Some(w) = &select.where_clause {
        out.extend(split_conjuncts(w));
    }
    for s in sources {
        if matches!(s.join_kind, Some(JoinKind::Inner | JoinKind::Cross)) {
            if let Some(on) = &s.on {
                out.extend(split_conjuncts(on));
            }
        }
    }
    out
}

/// Canonical texts of the conjuncts that filter source `idx` alone (qualifiers stripped).
fn scope_texts(select: &Select, sources: &[SourceFacts], idx: usize) -> BTreeSet<String> {
    let resolver = Resolver { sources };
    let mut conjuncts = filter_conjuncts(select, sources);
    // the right side of a LEFT JOIN is filtered by its own ON conjuncts on its matched rows
    if sources[idx].join_kind == Some(JoinKind::Left) {
        if let Some(on) = &sources[idx].on {
            conjuncts.extend(split_conjuncts(on));
        }
    }
    let mut out = BTreeSet::new();
    for c in conjuncts {
        let Some(refs) = column_refs(&c) else {
            continue;
        };
        if refs.is_empty() {
            continue;
        }
        let own = refs
            .iter()
            .all(|r| resolver.column(r).is_some_and(|(i, _)| i == idx));
        if !own {
            continue;
        }
        let mut stripped = c.clone();
        walk_expr_mut(&mut stripped, false, &mut |x| {
            if let Expr::CompoundIdentifier(p) = x {
                if p.len() == 2 {
                    *x = Expr::Identifier(Ident::new(p[1].value.to_lowercase()));
                }
            }
        });
        if let Some(t) = canonical_conjunct(&stripped) {
            out.insert(t);
        }
    }
    out
}

/// Elements `select`'s filters force to be non-`NULL` in every output row.
fn non_null_elements(select: &Select, sources: &[SourceFacts]) -> BTreeSet<String> {
    let resolver = Resolver { sources };
    let mut out = BTreeSet::new();
    for c in filter_conjuncts(select, sources) {
        let mut add = |e: &Expr| {
            if let Some(el) = resolver.element(e) {
                out.insert(el);
            }
        };
        match c.unnested() {
            Expr::IsNull {
                expr,
                negated: true,
            } => add(expr),
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Eq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::NotEq,
                right,
            } => {
                add(left);
                add(right);
            }
            Expr::InList {
                expr,
                negated: false,
                ..
            } => add(expr),
            Expr::Between {
                expr,
                negated: false,
                ..
            } => add(expr),
            _ => {}
        }
    }
    out
}

/// The rules one `SELECT` derives from its sources, filters and joins. See the [module](self).
pub fn select_rules(select: &Select, sources: &[SourceFacts]) -> FdSet {
    let mut set = FdSet::new();
    let resolver = Resolver { sources };
    let where_non_null = non_null_elements(select, sources);

    for (idx, s) in sources.iter().enumerate() {
        if s.opaque {
            continue;
        }
        let a = &s.alias;
        let el = |c: &str| format!("{a}.{c}");
        // keys: key -> every column
        for (cols, basis) in &s.keys {
            if s.null_supplied && (cols.is_empty() || !cols.iter().all(|c| s.not_null.contains(c)))
            {
                continue;
            }
            let premise = if s.null_supplied {
                format!("{basis}, ({}) NOT NULL in the base table", cols.join(", "))
            } else {
                basis.clone()
            };
            set.add_key(cols.iter().map(|c| el(c)), a, premise);
        }
        // declared dependencies, with their scope respected
        if !s.declared.is_empty() {
            let applied = scope_texts(select, sources, idx);
            for (index, fd) in s.declared.iter().enumerate() {
                let Some(fd) = fd.normalized() else { continue };
                let scope_ok = fd
                    .scope
                    .iter()
                    .all(|c| canonical_scope_text(c).is_some_and(|t| applied.contains(&t)));
                if !scope_ok {
                    continue;
                }
                let known_non_null =
                    |c: &String| s.not_null.contains(c) || where_non_null.contains(&el(c));
                if fd.determinant_matching == DeterminantMatching::Sql
                    && !fd.determinant.iter().all(known_non_null)
                {
                    continue;
                }
                if s.null_supplied
                    && (fd.determinant.is_empty()
                        || !fd.determinant.iter().all(|c| s.not_null.contains(c)))
                {
                    continue;
                }
                let mut premise = fd.text(&s.label);
                if !fd.scope.is_empty() {
                    premise.push_str(&format!(" [table FD #{}]", index + 1));
                }
                if s.null_supplied || fd.determinant_matching == DeterminantMatching::Sql {
                    for col in &fd.determinant {
                        let basis = if s.not_null.contains(col) {
                            "in the base table"
                        } else {
                            "by filter"
                        };
                        premise.push_str(&format!(", {} NOT NULL {basis}", el(col)));
                    }
                }
                set.add(
                    fd.determinant.iter().map(|c| el(c)),
                    fd.dependent.iter().map(|c| el(c)),
                    premise,
                );
            }
        }
        // rules a subquery or CTE exposes (they speak about its output rows)
        if !s.null_supplied {
            for r in &s.derived {
                set.add(
                    r.determinant.iter().map(|c| el(c)),
                    r.dependent.iter().map(|c| el(c)),
                    r.premise.clone(),
                );
            }
        }
    }

    // constants and equalities from WHERE and inner-join ON conjuncts
    for c in filter_conjuncts(select, sources) {
        match c.unnested() {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } if resolver.compatible(left, right) => {
                let (l, r) = (resolver.element(left), resolver.element(right));
                match (l, r) {
                    (Some(l), Some(r)) => {
                        let text = format!("a filter equates {l} and {r}");
                        set.add([l.clone()], [r.clone()], text.clone());
                        set.add([r], [l], text);
                    }
                    (Some(e), None) | (None, Some(e)) => {
                        // The domain check accepts only columns and typed literals.
                        set.add(
                            Vec::<String>::new(),
                            [e.clone()],
                            format!("a filter fixes {e} to one value"),
                        );
                    }
                    (None, None) => {}
                }
            }
            Expr::IsNull {
                expr,
                negated: false,
            } => {
                if let Some(e) = resolver.element(expr) {
                    set.add(
                        Vec::<String>::new(),
                        [e.clone()],
                        format!("a filter fixes {e} to NULL"),
                    );
                }
            }
            _ => {}
        }
    }

    // an equi-join to a unique key: the left columns determine the joined row
    for (idx, s) in sources.iter().enumerate() {
        if s.opaque || !matches!(s.join_kind, Some(JoinKind::Inner | JoinKind::Left)) {
            continue;
        }
        let Some(on) = &s.on else { continue };
        let left_join = s.join_kind == Some(JoinKind::Left);
        let mut pairs: Vec<(String, String)> = Vec::new(); // (own column, other element)
        let mut only_own_and_pairs = true;
        for c in split_conjuncts(on) {
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            {
                match (resolver.column(left), resolver.column(right)) {
                    (Some((li, lc)), Some((ri, rc)))
                        if li == idx && ri != idx && resolver.compatible(left, right) =>
                    {
                        pairs.push((lc, format!("{}.{rc}", sources[ri].alias)));
                        continue;
                    }
                    (Some((li, lc)), Some((ri, rc)))
                        if ri == idx && li != idx && resolver.compatible(left, right) =>
                    {
                        pairs.push((rc, format!("{}.{lc}", sources[li].alias)));
                        continue;
                    }
                    _ => {}
                }
            }
            // any other conjunct must read this source only
            let own_only = column_refs(&c).is_some_and(|refs| {
                !refs.is_empty()
                    && refs
                        .iter()
                        .all(|r| resolver.column(r).is_some_and(|(i, _)| i == idx))
            });
            only_own_and_pairs &= own_only;
        }
        if pairs.is_empty() {
            continue;
        }
        // INNER: a conjunct only discards rows, so the row that matches a key value is the one
        // unique row with it. LEFT: the match itself must depend on the determinant alone, so
        // every other conjunct reads the joined source only.
        if left_join && !only_own_and_pairs {
            continue;
        }
        if left_join {
            // rows agreeing on every left column of the condition match alike: the joined columns
            // are equal to them, or all NULL
            let det: Vec<String> = pairs.iter().map(|(_, o)| o.clone()).collect();
            let dep: Vec<String> = pairs
                .iter()
                .map(|(c, _)| format!("{}.{c}", s.alias))
                .collect();
            set.add(
                det.clone(),
                dep,
                format!(
                    "{} = the columns of {} in its LEFT JOIN condition (matched rows carry the left value, unmatched rows are NULL)",
                    det.join(", "),
                    s.alias
                ),
            );
        }
        for (cols, basis) in &s.keys {
            if left_join && !pairs.iter().all(|(own, _)| cols.contains(own)) {
                continue;
            }
            let mut det: Vec<String> = Vec::new();
            for k in cols {
                let mut inputs = pairs.iter().filter(|(own, _)| own == k);
                let Some((_, first)) = inputs.next() else {
                    det.clear();
                    break;
                };
                det.push(first.clone());
                if left_join {
                    // Every comparison to the same key column can decide whether
                    // the unique row or a NULL extension is returned.
                    det.extend(inputs.map(|(_, other)| other.clone()));
                }
            }
            if det.is_empty() {
                continue;
            }
            set.add_key(
                det.clone(),
                &s.alias,
                format!(
                    "{} joins to {} on its unique key ({}): {basis}",
                    det.join(", "),
                    s.label,
                    cols.join(", ")
                ),
            );
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(rules: &[(&[&str], &[&str])]) -> FdSet {
        let mut s = FdSet::new();
        for (i, (d, p)) in rules.iter().enumerate() {
            s.add(
                d.iter().map(|x| x.to_string()),
                p.iter().map(|x| x.to_string()),
                format!("rule {i}"),
            );
        }
        s
    }

    #[test]
    fn armstrong_transitivity_and_augmentation() {
        let s = set(&[
            (&["t.a"], &["t.b"]),
            (&["t.b"], &["t.c"]),
            (&["t.c", "t.d"], &["t.e"]),
        ]);
        let c = s.closure(["t.a".to_string()]);
        assert!(c.contains("t.b") && c.contains("t.c"));
        assert!(!c.contains("t.e"), "t.d is not determined");
        let c = s.closure(["t.a".to_string(), "t.d".to_string()]);
        assert!(c.contains("t.e"));
        assert_eq!(
            c.explain(&["t.e".to_string()]),
            ["rule 2", "rule 1", "rule 0"]
        );
        // reflexivity: the start set is always in
        assert!(s.closure(["t.z".to_string()]).contains("t.z"));
    }

    #[test]
    fn a_partial_determinant_does_not_fire() {
        let s = set(&[(&["t.a", "t.b"], &["t.c"])]);
        assert!(!s.closure(["t.a".to_string()]).contains("t.c"));
        assert!(!s.closure(["t.b".to_string()]).contains("t.c"));
        assert!(s
            .closure(["t.a".to_string(), "t.b".to_string()])
            .contains("t.c"));
    }

    #[test]
    fn constants_have_an_empty_determinant() {
        let s = set(&[(&[], &["t.region"])]);
        let c = s.closure(Vec::<String>::new());
        assert!(c.contains("t.region"));
        assert_eq!(c.explain(&["t.region".to_string()]), ["rule 0"]);
    }

    #[test]
    fn a_key_determines_the_whole_source() {
        let mut s = FdSet::new();
        s.add_key(["t.id".to_string()], "t", "(id) is unique in t");
        let c = s.closure(["t.id".to_string()]);
        assert!(c.contains("t.anything") && c.determines_source("t"));
        assert!(!c.contains("u.anything"));
    }

    #[test]
    fn cycles_terminate() {
        let s = set(&[(&["t.a"], &["t.b"]), (&["t.b"], &["t.a"])]);
        assert!(s.closure(["t.a".to_string()]).contains("t.b"));
    }

    #[test]
    fn the_rule_set_is_bounded() {
        let mut s = FdSet::new();
        for i in 0..(MAX_RULES + 10) {
            s.add([format!("t.a{i}")], [format!("t.b{i}")], "p");
        }
        assert_eq!(s.rules().len(), MAX_RULES);
    }

    #[test]
    fn violation_sql_sees_a_null_and_value_mix() {
        let fd = FunctionalDependency::new(["a"], ["b"]);
        let sql = fd.violation_sql("t");
        assert!(
            sql.contains("COUNT(b) > 0 AND COUNT(b) < COUNT(*)"),
            "{sql}"
        );
        let scoped = FunctionalDependency::new(["a"], ["b"])
            .scoped("status = 'x'")
            .sql_matching();
        let sql = scoped.violation_sql("t");
        assert!(
            sql.contains("WHERE (status = 'x') AND a IS NOT NULL"),
            "{sql}"
        );
        assert!(FunctionalDependency::new(Vec::<String>::new(), ["b"])
            .violation_sql("t")
            .contains("SELECT n FROM"));
    }

    #[test]
    fn normalization_drops_dependents_that_are_determinants() {
        let fd = FunctionalDependency::new(["A", "b"], ["b", "C"]);
        let n = fd.normalized().unwrap();
        assert_eq!(n.determinant, ["a", "b"]);
        assert_eq!(n.dependent, ["c"]);
        assert!(FunctionalDependency::new(["a"], ["a"])
            .normalized()
            .is_none());
    }
}
