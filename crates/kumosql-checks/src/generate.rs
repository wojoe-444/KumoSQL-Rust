//! The SQL generator: one query shape per fact kind.
//!
//! Every query returns **zero rows exactly when the fact holds**. A returned row is a violating
//! group (or, for row-level facts with identity columns, a violating row). The shapes mirror
//! the reference semantics in `kumosql_facts::check`, which the tests replay on exhaustive tiny
//! instances.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use kumosql_facts::{
    AgreementMode, Column, ColumnAgreementFact, Fact, FunctionalDependencyFact, InclusionFact,
    InclusionMultiplicity, Matching, NotNullFact, Predicate, Relation, RowPredicateFact, Scope,
    UniqueFact, UnknownHandling, Value,
};
use kumosql_facts::{CmpOp, Term};

use crate::error::{CheckError, Unsupported};
use crate::options::{CheckOptions, TableRef};

/// Which dialect of text is being produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Plain BigQuery SQL.
    Sql,
    /// The body of a Dataform `.sqlx` file.
    Sqlx,
}

/// A generated query.
pub(crate) struct Built {
    pub sql: String,
    pub columns: Vec<String>,
    /// Dataform action references the query depends on, as written (`schema.name` or `name`).
    pub dependencies: Vec<String>,
}

pub(crate) struct Gen<'a> {
    opts: &'a CheckOptions,
    mode: Mode,
    /// Set when rendered text could be misread by SQLX.
    hazard: Cell<Option<&'static str>>,
    deps: RefCell<BTreeSet<String>>,
}

pub(crate) const INDENT: &str = "  ";

pub(crate) fn indent(text: &str, levels: usize) -> String {
    let pad = INDENT.repeat(levels);
    text.lines()
        .map(|l| format!("{pad}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn fresh(base: &str, taken: &BTreeSet<String>) -> String {
    // BigQuery column names are case-insensitive: `Violation` and `violation` collide.
    let mut s = base.to_owned();
    while taken.iter().any(|t| t.to_lowercase() == s.to_lowercase()) {
        s.push('_');
    }
    s
}

/// Every column name the fact mentions, in any relation.
fn column_names(fact: &Fact) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for scope in fact.scopes() {
        for c in scope.filter.columns() {
            out.insert(c.as_str().to_owned());
        }
    }
    match fact {
        Fact::RowPredicate(f) => {
            for c in f.predicate.columns() {
                out.insert(c.as_str().to_owned());
            }
        }
        Fact::Unique(f) => out.extend(f.columns.iter().map(|c| c.as_str().to_owned())),
        Fact::NotNull(f) => {
            out.insert(f.column.as_str().to_owned());
        }
        Fact::Inclusion(f) => out.extend(
            f.child_columns
                .iter()
                .chain(&f.parent_columns)
                .map(|c| c.as_str().to_owned()),
        ),
        Fact::FunctionalDependency(f) => out.extend(
            f.determinant
                .iter()
                .chain(&f.dependent)
                .map(|c| c.as_str().to_owned()),
        ),
        Fact::DisjointKeys(f) => out.extend(
            f.left_columns
                .iter()
                .chain(&f.right_columns)
                .map(|c| c.as_str().to_owned()),
        ),
        Fact::ColumnAgreement(f) => out.extend(
            f.child_keys
                .iter()
                .chain(&f.parent_keys)
                .chain(&f.child_columns)
                .chain(&f.parent_columns)
                .map(|c| c.as_str().to_owned()),
        ),
        _ => {}
    }
    out
}

pub(crate) fn distinct_columns(columns: &[Column]) -> Vec<&Column> {
    let mut seen = BTreeSet::new();
    columns.iter().filter(|c| seen.insert(*c)).collect()
}

impl<'a> Gen<'a> {
    pub(crate) fn new(opts: &'a CheckOptions, mode: Mode) -> Self {
        Self {
            opts,
            mode,
            hazard: Cell::new(None),
            deps: RefCell::new(BTreeSet::new()),
        }
    }

    pub(crate) fn build(&self, fact: &Fact) -> Result<Built, CheckError> {
        let fact = fact.checked()?;
        let taken = column_names(&fact);
        let (sql, columns) = match &fact {
            Fact::RowPredicate(f) => self.row_predicate(f, &taken)?,
            Fact::Unique(f) => self.unique(f, &taken)?,
            Fact::NotNull(f) => self.not_null(f, &taken)?,
            Fact::Inclusion(f) => match f.multiplicity {
                InclusionMultiplicity::Set => self.inclusion_set(f, &taken)?,
                InclusionMultiplicity::Bag => self.inclusion_bag(f, &taken)?,
            },
            Fact::FunctionalDependency(f) => self.functional_dependency(f, &taken)?,
            Fact::DisjointKeys(f) => crate::relational::disjoint_query(
                self,
                (&f.left, &f.left_columns),
                (&f.right, &f.right_columns),
                f.matching,
                &taken,
            )?,
            Fact::ColumnAgreement(f) => self.column_agreement(f, &taken)?,
            Fact::Custom(f) => {
                return Err(Unsupported::CustomFact {
                    kind: f.kind.clone(),
                }
                .into())
            }
            // `Fact` is non-exhaustive: a kind added later has no check until it is taught here.
            other => {
                return Err(Unsupported::CustomFact {
                    kind: other.kind_name().to_owned(),
                }
                .into())
            }
        };
        if let Some(what) = self.hazard.get() {
            return Err(Unsupported::SqlxText { what }.into());
        }
        Ok(Built {
            sql,
            columns,
            dependencies: self.deps.borrow().iter().cloned().collect(),
        })
    }

    // ---------------------------------------------------------------------------------------
    // text
    // ---------------------------------------------------------------------------------------

    fn note_hazard(&self, text: &str, what: &'static str) {
        if self.mode == Mode::Sqlx && (text.contains("${") || text.contains('\\')) {
            self.hazard.set(Some(what));
        }
    }

    /// A backtick-quoted identifier. Backtick and backslash are escaped.
    pub(crate) fn ident(&self, name: &str) -> String {
        let mut out = String::with_capacity(name.len() + 2);
        out.push('`');
        for c in name.chars() {
            match c {
                '`' => out.push_str("\\`"),
                '\\' => out.push_str("\\\\"),
                c => out.push(c),
            }
        }
        out.push('`');
        self.note_hazard(&out, "identifier");
        out
    }

    pub(crate) fn column(&self, alias: &str, column: &Column) -> String {
        format!("{alias}.{}", self.ident(column.as_str()))
    }

    pub(crate) fn string_literal(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('\'');
        self.note_hazard(&out, "string literal");
        out
    }

    fn literal(&self, value: &Value) -> String {
        match value {
            Value::Null => "NULL".to_owned(),
            Value::Bool(true) => "TRUE".to_owned(),
            Value::Bool(false) => "FALSE".to_owned(),
            Value::Int(i64::MIN) => "CAST('-9223372036854775808' AS INT64)".to_owned(),
            Value::Int(i) if *i < 0 => format!("({i})"),
            Value::Int(i) => i.to_string(),
            Value::Str(s) => self.string_literal(s),
            // `Value` covers NULL, BOOL, INT64 and STRING today; a new type needs an agreed
            // literal form before it can be rendered.
            #[allow(unreachable_patterns)]
            _ => "NULL".to_owned(),
        }
    }

    fn term(&self, alias: &str, term: &Term) -> String {
        match term {
            Term::Column { name } => self.column(alias, name),
            Term::Value { value } => self.literal(value),
        }
    }

    /// A predicate in three-valued logic. Every compound is parenthesized, so precedence never
    /// matters.
    pub(crate) fn predicate(&self, alias: &str, p: &Predicate) -> String {
        match p {
            Predicate::True => "TRUE".to_owned(),
            Predicate::False => "FALSE".to_owned(),
            Predicate::Compare { cmp, left, right } => {
                let op = match cmp {
                    CmpOp::Eq => "=",
                    CmpOp::Ne => "<>",
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                    CmpOp::NotDistinct => "IS NOT DISTINCT FROM",
                    CmpOp::Distinct => "IS DISTINCT FROM",
                    #[allow(unreachable_patterns)]
                    _ => "=",
                };
                format!(
                    "({} {op} {})",
                    self.term(alias, left),
                    self.term(alias, right)
                )
            }
            Predicate::IsNull { term } => format!("({} IS NULL)", self.term(alias, term)),
            Predicate::In { term, values } => {
                let list: Vec<String> = values.iter().map(|v| self.literal(v)).collect();
                format!("({} IN ({}))", self.term(alias, term), list.join(", "))
            }
            Predicate::Not { operand } => format!("(NOT {})", self.predicate(alias, operand)),
            Predicate::And { operands } => self.junction(alias, operands, "AND", "TRUE"),
            Predicate::Or { operands } => self.junction(alias, operands, "OR", "FALSE"),
        }
    }

    fn junction(&self, alias: &str, operands: &[Predicate], word: &str, empty: &str) -> String {
        match operands {
            [] => empty.to_owned(),
            [only] => self.predicate(alias, only),
            many => {
                let parts: Vec<String> = many.iter().map(|o| self.predicate(alias, o)).collect();
                format!("({})", parts.join(&format!(" {word} ")))
            }
        }
    }

    pub(crate) fn table(&self, relation: &Relation) -> Result<String, CheckError> {
        let bound = self.opts.references.get(relation);
        match (self.mode, bound) {
            (_, Some(TableRef::Table(path))) => Ok(self.ident(path)),
            (Mode::Sql, Some(TableRef::Dataform { .. })) => {
                Err(Unsupported::DataformReferenceInSql {
                    relation: relation.as_str().to_owned(),
                }
                .into())
            }
            (Mode::Sql, None) => Ok(self.ident(relation.as_str())),
            (Mode::Sqlx, Some(TableRef::Dataform { schema, name })) => {
                self.dataform_ref(relation, schema.as_deref(), name)
            }
            (Mode::Sqlx, None) => self.dataform_ref(relation, None, relation.as_str()),
        }
    }

    fn dataform_ref(
        &self,
        relation: &Relation,
        schema: Option<&str>,
        name: &str,
    ) -> Result<String, CheckError> {
        let plain = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        if !plain(name) || schema.is_some_and(|s| !plain(s)) {
            return Err(Unsupported::DataformName {
                relation: relation.as_str().to_owned(),
            }
            .into());
        }
        match schema {
            Some(s) => {
                self.deps.borrow_mut().insert(format!("{s}.{name}"));
                Ok(format!("${{ref(\"{s}\", \"{name}\")}}"))
            }
            None => {
                self.deps.borrow_mut().insert(name.to_owned());
                Ok(format!("${{ref(\"{name}\")}}"))
            }
        }
    }

    /// The `WHERE` terms that put only the scope's `TRUE` rows in play.
    pub(crate) fn scope_conditions(&self, scope: &Scope, alias: &str) -> Vec<String> {
        if scope.filter.is_always() {
            Vec::new()
        } else {
            vec![self.predicate(alias, &scope.filter)]
        }
    }

    pub(crate) fn not_null_conditions(&self, alias: &str, columns: &[&Column]) -> Vec<String> {
        columns
            .iter()
            .map(|c| format!("{} IS NOT NULL", self.column(alias, c)))
            .collect()
    }

    // ---------------------------------------------------------------------------------------
    // shapes
    // ---------------------------------------------------------------------------------------

    pub(crate) fn assemble(
        select: &[String],
        from: &str,
        conditions: &[String],
        group_by: &[String],
        having: Option<&str>,
    ) -> String {
        let mut sql = format!("SELECT\n{}\nFROM {from}", indent(&select.join(",\n"), 1));
        if let Some((first, rest)) = conditions.split_first() {
            sql.push_str(&format!("\nWHERE {first}"));
            for c in rest {
                sql.push_str(&format!("\n{INDENT}AND {c}"));
            }
        }
        if !group_by.is_empty() {
            sql.push_str(&format!("\nGROUP BY {}", group_by.join(", ")));
        }
        if let Some(h) = having {
            sql.push_str(&format!("\nHAVING {h}"));
        }
        sql
    }

    /// A key column list, each selected under its own name, plus the violation count.
    fn keyed_select(
        &self,
        alias: &str,
        keys: &[&Column],
        count: &str,
    ) -> (Vec<String>, Vec<String>) {
        let mut select: Vec<String> = keys
            .iter()
            .map(|c| format!("{} AS {}", self.column(alias, c), self.ident(c.as_str())))
            .collect();
        select.push(format!("COUNT(*) AS {}", self.ident(count)));
        let mut names: Vec<String> = keys.iter().map(|c| c.as_str().to_owned()).collect();
        names.push(count.to_owned());
        (select, names)
    }

    fn unique(
        &self,
        f: &UniqueFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let t = fresh("_t", taken);
        let keys = distinct_columns(&f.columns);
        let count = fresh("violating_rows", &key_names(&keys));
        let mut conds = self.scope_conditions(&f.scope, &t);
        if f.matching == Matching::Sql {
            // SQL UNIQUE: a key with a NULL component conflicts with nothing.
            conds.extend(self.not_null_conditions(&t, &keys));
        }
        let (select, names) = self.keyed_select(&t, &keys, &count);
        let group: Vec<String> = keys.iter().map(|c| self.column(&t, c)).collect();
        let from = format!("{} AS {t}", self.table(&f.scope.relation)?);
        // GROUP BY treats NULLs as equal, which is the null-safe reading.
        Ok((
            Self::assemble(&select, &from, &conds, &group, Some("COUNT(*) > 1")),
            names,
        ))
    }

    fn functional_dependency(
        &self,
        f: &FunctionalDependencyFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let t = fresh("_t", taken);
        let keys = distinct_columns(&f.determinant);
        let count = fresh("violating_rows", &key_names(&keys));
        let mut conds = self.scope_conditions(&f.scope, &t);
        if f.determinant_matching == Matching::Sql {
            conds.extend(self.not_null_conditions(&t, &keys));
        }
        // Dependent agreement is null-safe. A group conflicts in column `d` when it holds two
        // distinct non-NULL values, or a mix of NULL and non-NULL values. COUNT(DISTINCT d) > 1
        // alone misses the mix.
        let per_dependent: Vec<String> = distinct_columns(&f.dependent)
            .iter()
            .map(|d| {
                let d = self.column(&t, d);
                format!("COUNT(DISTINCT {d}) > 1 OR (COUNT({d}) > 0 AND COUNT({d}) < COUNT(*))")
            })
            .collect();
        let having = if per_dependent.len() == 1 {
            per_dependent[0].clone()
        } else {
            per_dependent
                .iter()
                .map(|c| format!("({c})"))
                .collect::<Vec<_>>()
                .join("\n  OR ")
        };
        let (select, names) = self.keyed_select(&t, &keys, &count);
        let group: Vec<String> = keys.iter().map(|c| self.column(&t, c)).collect();
        let from = format!("{} AS {t}", self.table(&f.scope.relation)?);
        Ok((
            Self::assemble(&select, &from, &conds, &group, Some(&having)),
            names,
        ))
    }

    /// Row-level facts: one grouped count over the offending columns, or, with identity
    /// columns, one row per violating row.
    fn row_level(
        &self,
        scope: &Scope,
        violation: String,
        fact_columns: &[&Column],
        t: &str,
        _taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let mut conds = self.scope_conditions(scope, t);
        conds.push(violation);
        let from = format!("{} AS {t}", self.table(&scope.relation)?);
        if let Some(identity) = self.opts.identity.get(&scope.relation) {
            let mut cols = distinct_columns(identity);
            for c in fact_columns {
                if !cols.contains(c) {
                    cols.push(c);
                }
            }
            let select: Vec<String> = cols
                .iter()
                .map(|c| format!("{} AS {}", self.column(t, c), self.ident(c.as_str())))
                .collect();
            let names = cols.iter().map(|c| c.as_str().to_owned()).collect();
            return Ok((Self::assemble(&select, &from, &conds, &[], None), names));
        }
        let keys = distinct_columns_ref(fact_columns);
        let count = fresh("violating_rows", &key_names(&keys));
        let (select, names) = self.keyed_select(t, &keys, &count);
        let group: Vec<String> = keys.iter().map(|c| self.column(t, c)).collect();
        // With no grouping columns the aggregate is global and always yields one row, so the
        // count itself must be filtered.
        let having = group.is_empty().then_some("COUNT(*) > 0");
        Ok((
            Self::assemble(&select, &from, &conds, &group, having),
            names,
        ))
    }

    fn not_null(
        &self,
        f: &NotNullFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let t = fresh("_t", taken);
        let violation = format!("{} IS NULL", self.column(&t, &f.column));
        // The column is always NULL in a violating row, so it is not worth returning.
        self.row_level(&f.scope, violation, &[], &t, taken)
    }

    fn row_predicate(
        &self,
        f: &RowPredicateFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let t = fresh("_t", taken);
        let p = self.predicate(&t, &f.predicate);
        let violation = match f.unknown {
            // The row must make the predicate TRUE: FALSE and UNKNOWN both violate.
            UnknownHandling::Violates => format!("NOT COALESCE({p}, FALSE)"),
            // Only FALSE violates (Dataform rowConditions, SQL CHECK): NOT UNKNOWN is UNKNOWN,
            // which WHERE drops.
            UnknownHandling::Permitted => format!("NOT {p}"),
            #[allow(unreachable_patterns)]
            _ => format!("NOT COALESCE({p}, FALSE)"),
        };
        let columns: Vec<Column> = f.predicate.columns().into_iter().collect();
        let refs: Vec<&Column> = columns.iter().collect();
        self.row_level(&f.scope, violation, &refs, &t, taken)
    }

    pub(crate) fn match_condition(&self, matching: Matching, left: &str, right: &str) -> String {
        match matching {
            Matching::Sql => format!("{left} = {right}"),
            Matching::NullSafe => format!("{left} IS NOT DISTINCT FROM {right}"),
            #[allow(unreachable_patterns)]
            _ => format!("{left} = {right}"),
        }
    }

    fn inclusion_set(
        &self,
        f: &InclusionFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let c = fresh("_c", taken);
        let p = fresh("_p", taken);
        let keys = distinct_columns(&f.child_columns);
        let count = fresh("violating_rows", &key_names(&keys));

        let mut parent_conds = self.scope_conditions(&f.parent, &p);
        for (child, parent) in f.child_columns.iter().zip(&f.parent_columns) {
            parent_conds.push(self.match_condition(
                f.matching,
                &self.column(&p, parent),
                &self.column(&c, child),
            ));
        }
        let parent_from = format!("{} AS {p}", self.table(&f.parent.relation)?);
        let mut subquery = format!("SELECT 1\nFROM {parent_from}");
        for (i, cond) in parent_conds.iter().enumerate() {
            subquery.push_str(&format!(
                "\n{}{cond}",
                if i == 0 { "WHERE " } else { "  AND " }
            ));
        }

        let mut conds = self.scope_conditions(&f.child, &c);
        if f.matching == Matching::Sql {
            // MATCH SIMPLE: a child tuple with a NULL needs no parent.
            conds.extend(self.not_null_conditions(&c, &keys));
        }
        conds.push(format!("NOT EXISTS (\n{}\n{INDENT})", indent(&subquery, 2)));

        let (select, names) = self.keyed_select(&c, &keys, &count);
        let group: Vec<String> = keys.iter().map(|k| self.column(&c, k)).collect();
        let from = format!("{} AS {c}", self.table(&f.child.relation)?);
        Ok((Self::assemble(&select, &from, &conds, &group, None), names))
    }

    /// The joined rows that disagree, counted per child key:
    ///
    /// ```sql
    /// SELECT _c.k AS k, COUNT(*) AS violating_rows
    /// FROM child AS _c
    /// LEFT JOIN parent AS _p              -- INNER JOIN for matched-only agreement
    ///   ON _c.k = _p.k AND <parent scope>  -- the scope stays in ON: in WHERE it would drop the
    ///                                      -- unmatched child rows a LEFT JOIN must compare
    /// WHERE <child scope>
    ///   AND (_c.a IS DISTINCT FROM _p.a OR ...)
    /// GROUP BY _c.k
    /// ```
    ///
    /// `=` never matches a `NULL` key, so such a child row is unmatched, as in
    /// [`kumosql_facts::Fact::check`]. `IS DISTINCT FROM` compares `NULL` with `NULL` as equal
    /// and `NULL` with a value as different (`<>` would miss the second). Every matched parent row
    /// is its own joined row, so a parent key that repeats with different payloads is reported.
    /// `violating_rows` counts disagreeing joined rows (child row, matched parent row), or one for
    /// an unmatched child row.
    fn column_agreement(
        &self,
        f: &ColumnAgreementFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let c = fresh("_c", taken);
        let p = fresh("_p", taken);
        let keys = distinct_columns(&f.child_keys);
        let count = fresh("violating_rows", &key_names(&keys));
        let mut on: Vec<String> = f
            .child_keys
            .iter()
            .zip(&f.parent_keys)
            .map(|(ck, pk)| format!("{} = {}", self.column(&c, ck), self.column(&p, pk)))
            .collect();
        on.extend(self.scope_conditions(&f.parent, &p));
        let distinct: Vec<String> = f
            .child_columns
            .iter()
            .zip(&f.parent_columns)
            .map(|(cc, pc)| {
                format!(
                    "{} IS DISTINCT FROM {}",
                    self.column(&c, cc),
                    self.column(&p, pc)
                )
            })
            .collect();
        let disagreement = match distinct.as_slice() {
            [one] => one.clone(),
            many => format!("({})", many.join(" OR ")),
        };
        let mut conds = self.scope_conditions(&f.child, &c);
        conds.push(disagreement);
        let join = match f.mode {
            AgreementMode::LeftJoin => "LEFT JOIN",
            AgreementMode::MatchedOnly => "INNER JOIN",
        };
        let from = format!(
            "{} AS {c}\n{join} {} AS {p}\n{INDENT}ON {}",
            self.table(&f.child.relation)?,
            self.table(&f.parent.relation)?,
            on.join(&format!("\n{INDENT}AND "))
        );
        let (select, names) = self.keyed_select(&c, &keys, &count);
        let group: Vec<String> = keys.iter().map(|k| self.column(&c, k)).collect();
        Ok((Self::assemble(&select, &from, &conds, &group, None), names))
    }

    /// Per-tuple counts of one side of a bag containment: key positions are `_k0, _k1, ...`
    /// (one per matched column pair, so a repeated column appears under each position) and the
    /// number of in-scope rows with that tuple is `_n`.
    pub(crate) fn tuple_counts(
        &self,
        scope: &Scope,
        columns: &[Column],
        matching: Matching,
        taken: &BTreeSet<String>,
    ) -> Result<String, CheckError> {
        let t = fresh("_t", taken);
        let distinct = distinct_columns(columns);
        let mut conds = self.scope_conditions(scope, &t);
        if matching == Matching::Sql {
            conds.extend(self.not_null_conditions(&t, &distinct));
        }
        let mut select: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} AS _k{i}", self.column(&t, c)))
            .collect();
        select.push("COUNT(*) AS _n".to_owned());
        let group: Vec<String> = distinct.iter().map(|c| self.column(&t, c)).collect();
        let from = format!("{} AS {t}", self.table(&scope.relation)?);
        Ok(Self::assemble(&select, &from, &conds, &group, None))
    }

    fn inclusion_bag(
        &self,
        f: &InclusionFact,
        taken: &BTreeSet<String>,
    ) -> Result<(String, Vec<String>), CheckError> {
        let c = fresh("_c", taken);
        let p = fresh("_p", taken);
        let child = self.tuple_counts(&f.child, &f.child_columns, f.matching, taken)?;
        let parent = self.tuple_counts(&f.parent, &f.parent_columns, f.matching, taken)?;

        // Output: each distinct child column once, under its own name (first position).
        let mut seen = BTreeSet::new();
        let mut select = Vec::new();
        let mut names = Vec::new();
        for (i, col) in f.child_columns.iter().enumerate() {
            if seen.insert(col) {
                select.push(format!("{c}._k{i} AS {}", self.ident(col.as_str())));
                names.push(col.as_str().to_owned());
            }
        }
        let count = fresh("violating_rows", &names.iter().cloned().collect());
        select.push(format!("{c}._n AS {}", self.ident(&count)));
        names.push(count);
        let reason = fresh("violation", &names.iter().cloned().collect());
        select.push(format!(
            "IF({p}._n IS NULL, 'missing_parent', 'excess_multiplicity') AS {}",
            self.ident(&reason)
        ));
        names.push(reason);

        let on: Vec<String> = (0..f.child_columns.len())
            .map(|i| self.match_condition(f.matching, &format!("{p}._k{i}"), &format!("{c}._k{i}")))
            .collect();
        let sql = format!(
            "SELECT\n{}\nFROM (\n{}\n) AS {c}\nLEFT JOIN (\n{}\n) AS {p}\n{INDENT}ON {}\nWHERE {p}._n IS NULL OR {c}._n > {p}._n",
            indent(&select.join(",\n"), 1),
            indent(&child, 1),
            indent(&parent, 1),
            on.join(&format!("\n{INDENT}{INDENT}AND ")),
        );
        Ok((sql, names))
    }
}

fn key_names(keys: &[&Column]) -> BTreeSet<String> {
    keys.iter().map(|c| c.as_str().to_owned()).collect()
}

fn distinct_columns_ref<'c>(columns: &[&'c Column]) -> Vec<&'c Column> {
    let mut seen = BTreeSet::new();
    columns
        .iter()
        .copied()
        .filter(|c| seen.insert(*c))
        .collect()
}
