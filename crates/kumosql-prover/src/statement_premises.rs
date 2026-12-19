//! Premises that a statement-by-statement proof needs beyond the inner query proofs.
//!
//! [`crate::equivalence::prove_statements`] proves scripts statement by statement. The inner
//! query proofs certify equal result bags on databases that meet the declared facts. Composing
//! them into statement and script equivalence also needs:
//!
//! * the written object's columns to agree: `CREATE TABLE ... AS`, `CREATE VIEW ... AS` and
//!   `INSERT ... SELECT` store the query's output column types (and, except for `INSERT`, names),
//!   which a bag proof does not certify ([`columns_agree`]). Type inference over the declared
//!   column types needs the `types` feature; without it, columns that the structural rules do not
//!   cover are not shown to agree and the pair is Unknown;
//! * identical statements the prover does not read to be deterministic
//!   ([`statement_nondeterminism`]), and two statements that write the same header from
//!   equivalent queries to consume the queries' rows and the target's column defaults
//!   deterministically ([`header_nondeterminism`]);
//! * the declared facts a later statement's proof uses to still hold after the earlier statements
//!   of the script ([`Writes`] and [`restrict`]): facts of a relation an earlier statement writes
//!   are not used;
//! * a stored view's definitions to agree on every later database, not just on databases that
//!   meet the declared facts: view queries are proven with no declared facts.
//!
//! See `experiments/sql-foundations/behavior/ScriptChecks.lean` for the model of these checks.

use std::collections::BTreeSet;

use kumosql_sql::ast::*;

use crate::canonical::ROUTINE_ASSUMPTION;
use crate::schema::{ProverSchema, RelationKind, TableSchema};

/// The relations a statement may write, by base name (lower-cased).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Writes {
    /// Relations whose rows may change; their columns and types stay.
    pub rows: BTreeSet<String>,
    /// Relations that may be created, replaced, altered or dropped.
    pub schema: BTreeSet<String>,
    /// The statement may write any relation (a procedure call, dynamic SQL, a statement the
    /// parser does not model).
    pub all: bool,
}

impl Writes {
    pub fn is_empty(&self) -> bool {
        !self.all && self.rows.is_empty() && self.schema.is_empty()
    }

    pub fn extend(&mut self, other: Writes) {
        self.all |= other.all;
        self.rows.extend(other.rows);
        self.schema.extend(other.schema);
    }

    fn rows(name: &ObjectName) -> Self {
        Writes {
            rows: BTreeSet::from([base(name)]),
            ..Writes::default()
        }
    }

    fn schema(name: &ObjectName) -> Self {
        Writes {
            schema: BTreeSet::from([base(name)]),
            ..Writes::default()
        }
    }

    fn all() -> Self {
        Writes {
            all: true,
            ..Writes::default()
        }
    }

    /// The relations written, for diagnostics.
    pub fn names(&self) -> Vec<String> {
        if self.all {
            return vec!["any relation".to_string()];
        }
        self.rows.union(&self.schema).cloned().collect()
    }
}

fn base(name: &ObjectName) -> String {
    name.base_name().to_lowercase()
}

/// The base name of a schema key (`p.d.t` -> `t`), lower-cased.
fn base_of_key(key: &str) -> String {
    key.rsplit('.').next().unwrap_or(key).to_lowercase()
}

fn written_in(statements: &[Statement]) -> Writes {
    let mut out = Writes::default();
    for s in statements {
        out.extend(written(s));
    }
    out
}

/// What a statement may write when it runs (an over-approximation).
pub(crate) fn written(statement: &Statement) -> Writes {
    match statement {
        Statement::Query(_)
        | Statement::CreateFunction(_)
        | Statement::CreateTableFunction(_)
        | Statement::CreateProcedure(_)
        | Statement::CreateSchema(_)
        | Statement::Declare { .. }
        | Statement::Control { .. }
        | Statement::Return
        | Statement::Raise { .. }
        | Statement::Assert { .. }
        | Statement::Transaction(_)
        | Statement::ExportData(_) => Writes::default(),
        Statement::CreateTable(c) => Writes::schema(&c.name),
        Statement::CreateView(c) => Writes::schema(&c.name),
        Statement::Insert(i) => Writes::rows(&i.table),
        Statement::Update(u) => Writes::rows(&u.table),
        Statement::Delete(d) => Writes::rows(&d.table),
        Statement::Merge(m) => Writes::rows(&m.target),
        Statement::Truncate { name } => Writes::rows(name),
        Statement::LoadData(l) => Writes::schema(&l.table),
        Statement::Drop(d) => match d.object_type {
            ObjectType::Schema => Writes::all(),
            t if t.is_relation() => Writes::schema(&d.name),
            _ => Writes::default(),
        },
        Statement::AlterTable(a) => {
            let mut out = Writes::schema(&a.name);
            for action in &a.actions {
                if let AlterAction::RenameTo(to) = action {
                    out.extend(Writes::schema(to));
                }
            }
            out
        }
        // Assigning a system variable (`@@dataset_id`) can change what a name refers to.
        Statement::Set { targets, .. } => {
            if targets
                .iter()
                .all(|t| matches!(t, Expr::Identifier(i) if !i.value.starts_with('@')))
            {
                Writes::default()
            } else {
                Writes::all()
            }
        }
        Statement::BeginEnd {
            body, exception, ..
        } => {
            let mut out = written_in(body);
            out.extend(written_in(exception.as_deref().unwrap_or_default()));
            out
        }
        Statement::If {
            branches,
            else_branch,
        }
        | Statement::Case {
            branches,
            else_branch,
            ..
        } => {
            let mut out = written_in(else_branch.as_deref().unwrap_or_default());
            for b in branches {
                out.extend(written_in(&b.body));
            }
            out
        }
        Statement::Loop { body, .. }
        | Statement::While { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::Repeat { body, .. } => written_in(body),
        Statement::Call { .. } | Statement::ExecuteImmediate { .. } | Statement::Raw(_) => {
            Writes::all()
        }
    }
}

/// The declared facts that still hold after statements with these writes: a relation whose rows
/// may have changed keeps its columns and types only, a relation that may have been replaced or
/// dropped loses its entry, and a foreign key to either is dropped. Names match by base name
/// (case-insensitively), which over-approximates the written relations. See
/// `experiments/sql-foundations/behavior/WritesProof.lean` for the proof over the translated source.
pub(crate) fn restrict(schema: &ProverSchema, writes: &Writes) -> ProverSchema {
    if writes.all {
        return ProverSchema::new();
    }
    if writes.is_empty() {
        return schema.clone();
    }
    let touched = |key: &str| {
        let b = base_of_key(key);
        writes.rows.contains(&b) || writes.schema.contains(&b)
    };
    let mut out = ProverSchema::new();
    for (key, table) in &schema.tables {
        let b = base_of_key(key);
        if writes.schema.contains(&b) {
            continue;
        }
        let mut kept = if writes.rows.contains(&b) {
            TableSchema {
                columns: table.columns.clone(),
                types: table.types.clone(),
                ..TableSchema::default()
            }
        } else {
            table.clone()
        };
        // Proofs resolve a parent through `normalize_table_key` (it may be spelled with backticks).
        kept.foreign_keys
            .retain(|fk| !touched(&crate::schema::normalize_table_key(&fk.parent)));
        out.tables.insert(key.clone(), kept);
    }
    out
}

// ------------------------------------------------------------------ output columns

/// An inferred output column: its name, and its type when inference gives a complete one.
#[derive(Debug, Clone, PartialEq)]
struct OutputColumn {
    name: Option<String>,
    ty: Option<ColumnType>,
}

/// A complete inferred column type. Without the `types` feature nothing is inferred, so no value
/// of this type exists.
#[cfg(feature = "types")]
type ColumnType = kumosql_types::GType;
#[cfg(not(feature = "types"))]
type ColumnType = std::convert::Infallible;

/// The type catalog of a schema's declared column lists and types. A table whose column list is
/// not declared is left out, so its columns are never typed.
#[cfg(feature = "types")]
fn catalog(schema: Option<&ProverSchema>) -> kumosql_types::TypeCatalog {
    let mut catalog = kumosql_types::TypeCatalog::new();
    for (key, table) in schema.map(|s| s.tables.iter()).into_iter().flatten() {
        if table.columns.is_empty() {
            continue;
        }
        let columns = table
            .columns
            .iter()
            .map(|c| {
                (
                    c.clone(),
                    table.type_of(c).and_then(kumosql_types::GType::parse),
                )
            })
            .collect();
        catalog.add_table(key, columns);
    }
    catalog
}

/// The output columns of both queries, inferred over the declared column types, where inference
/// gives them.
#[cfg(feature = "types")]
fn infer_columns(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
) -> (Option<Vec<OutputColumn>>, Option<Vec<OutputColumn>>) {
    let catalog = catalog(schema);
    let infer = |q: &Query| {
        kumosql_types::infer_ast(q, &catalog)
            .columns
            .map(|columns| {
                columns
                    .into_iter()
                    .map(|c| OutputColumn {
                        name: c.name,
                        ty: c.ty.filter(kumosql_types::GType::is_complete),
                    })
                    .collect()
            })
    };
    (infer(l), infer(r))
}

/// Without the `types` feature no output column is inferred: only the structural rules of
/// [`columns_agree`] apply.
#[cfg(not(feature = "types"))]
fn infer_columns(
    _l: &Query,
    _r: &Query,
    _schema: Option<&ProverSchema>,
) -> (Option<Vec<OutputColumn>>, Option<Vec<OutputColumn>>) {
    (None, None)
}

/// The simple `SELECT` a query consists of, if any.
fn plain_select(q: &Query) -> Option<&Select> {
    match (&q.body, q.pipes.is_empty()) {
        (SetExpr::Select(s), true) => Some(s),
        _ => None,
    }
}

/// The base table a bare column reference of a single-level `SELECT` reads, with the column.
fn base_column(s: &Select, expr: &Expr) -> Option<(String, String)> {
    let parts = expr.unnested().column_parts()?;
    let factors: Vec<&TableFactor> = s
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)))
        .collect();
    let range = |f: &TableFactor| match f {
        TableFactor::Table { name, alias, .. } => Some(
            alias
                .as_ref()
                .map_or_else(|| name.base_name(), |a| a.value.clone())
                .to_lowercase(),
        ),
        _ => None,
    };
    let (factor, column) = match parts.as_slice() {
        [column] => {
            let [factor] = factors.as_slice() else {
                return None;
            };
            // A bare name equal to a range variable is the whole row.
            if range(factor)? == column.to_lowercase() {
                return None;
            }
            (*factor, column)
        }
        [qualifier, column] => {
            let qualifier = qualifier.to_lowercase();
            let mut found = factors
                .iter()
                .filter(|f| range(f).is_some_and(|r| r == qualifier));
            let factor = found.next()?;
            if found.next().is_some() {
                return None;
            }
            (*factor, column)
        }
        _ => return None,
    };
    let TableFactor::Table {
        name,
        system_time: None,
        ..
    } = factor
    else {
        return None;
    };
    // Table names are case-sensitive. A CTE of the same name shadows the table: the caller
    // requires equal `WITH` clauses, so both names then read the same CTE.
    Some((name.dotted(), column.to_lowercase()))
}

/// Why the output columns of two queries could not be shown to agree, if they could not.
///
/// A column agrees when both queries are the same query, when both are single-level `SELECT`s over
/// the same `WITH` and `FROM` with the same item in that position, when both items are bare
/// references to the same column of the same base table, or (with the `types` feature) when type
/// inference over the declared column types gives both the same complete type. Without the
/// feature, a column no structural rule covers is not shown to agree. With `names`, the column
/// names must also be equal (exactly, not just case-insensitively).
pub(crate) fn columns_agree(
    l: &Query,
    r: &Query,
    schema: Option<&ProverSchema>,
    names: bool,
) -> Result<(), String> {
    if l == r {
        return Ok(());
    }
    let (li, ri) = infer_columns(l, r, schema);
    let (lc, rc) = (li.as_deref(), ri.as_deref());
    if let (Some(a), Some(b)) = (lc, rc) {
        if a.len() != b.len() {
            return Err(format!(
                "the queries write {} and {} columns",
                a.len(),
                b.len()
            ));
        }
    }
    let scoped = match (plain_select(l), plain_select(r)) {
        (Some(a), Some(b))
            if l.with == r.with
                && a.select_as == b.select_as
                && a.projection.len() == b.projection.len() =>
        {
            Some((a, b))
        }
        _ => None,
    };
    let starred = |s: &Select| s.projection.iter().any(SelectItem::is_star);
    let width = match (scoped, lc) {
        (Some((a, b)), _) if !starred(a) && !starred(b) => a.projection.len(),
        (Some((a, b)), _) if a.from == b.from && a.projection == b.projection => return Ok(()),
        (_, Some(cols)) => cols.len(),
        _ => return Err("the width of the written rows is not known".into()),
    };
    for i in 0..width {
        let inferred = |c: Option<&[OutputColumn]>| c.and_then(|c| c.get(i)).cloned();
        let (lt, rt) = (inferred(lc), inferred(rc));
        let mut same_type = matches!(
            (lt.as_ref().and_then(|c| c.ty.as_ref()), rt.as_ref().and_then(|c| c.ty.as_ref())),
            (Some(a), Some(b)) if a == b
        );
        let mut same_name = matches!(
            (lt.as_ref().and_then(|c| c.name.as_ref()), rt.as_ref().and_then(|c| c.name.as_ref())),
            (Some(a), Some(b)) if a == b
        );
        if let Some((a, b)) = scoped.filter(|(a, b)| !starred(a) && !starred(b)) {
            let (x, y) = (&a.projection[i], &b.projection[i]);
            if a.from == b.from && x == y {
                same_type = true;
                same_name = true;
            }
            if let (SelectItem::Expr { expr: ex, .. }, SelectItem::Expr { expr: ey, .. }) = (x, y) {
                if let (Some(p), Some(q)) = (base_column(a, ex), base_column(b, ey)) {
                    same_type |= p == q;
                }
                same_name |= matches!(
                    (x.output_name(), y.output_name()),
                    (Some(m), Some(n)) if m == n
                );
            }
        }
        if !same_type {
            return Err(format!(
                "the type of output column {} is not shown to be the same in both queries",
                i + 1
            ));
        }
        if names && !same_name {
            return Err(format!(
                "the name of output column {} is not shown to be the same in both queries",
                i + 1
            ));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ determinism

pub(crate) const ORDERED_LIMIT: &str =
    "ORDER BY ... LIMIT in a statement can select different tied rows on each run";
pub(crate) const PIPE_LIMIT: &str =
    "a pipe LIMIT in a statement can select different rows on each run";
pub(crate) const ROW_ORDER: &str =
    "ARRAY(SELECT ...) or FOR ... IN in a statement can read the rows in a different order on each run";
pub(crate) const NESTED_ROUTINE: &str =
    "a routine created inside a compound statement is not compared with the calls that use it";

/// Whether a statement or any statement nested in it creates a routine.
fn creates_routine(statement: &Statement) -> bool {
    struct Creates(bool);
    impl Visitor for Creates {
        fn visit_statement(&mut self, statement: &Statement) {
            self.0 |= matches!(statement, Statement::CreateFunction(_));
        }
    }
    let mut v = Creates(false);
    walk_statement(statement, &mut v);
    v.0
}

/// What a statement that omits a column, or sets it to `DEFAULT`, rests on when the schema does
/// not record the target's column defaults.
pub const DEFAULTS_PREMISE: &str =
    "the DEFAULT expressions of the columns a statement omits or sets to DEFAULT are deterministic (the schema does not record them)";

/// What a statement that reads a relation rests on when the schema does not record whether the
/// relation is a table or a view.
pub const VIEWS_PREMISE: &str =
    "the relations a statement reads are tables, or views whose bodies are deterministic (the schema does not record which)";

/// The row pick of the top of a query whose rows a statement consumes. The query gate lets an
/// ordered LIMIT there pick among tied rows (the output is the query's, and a query's own runs
/// differ the same way); a statement stores or acts on the rows, so the pick must be unique, or
/// rest on the shared tie-breaking assumption. The query gate reads only `q.limit` at the top; a
/// pipe LIMIT there picks rows too, and blocks.
fn top_limit(
    q: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    blocking: &mut Vec<String>,
    assumptions: &mut Vec<String>,
) {
    if q.limit.is_some() && !q.order_by.is_empty() {
        let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
        let report = crate::tie_determinism::check_query_ties_with(q, &facts);
        let tied = report
            .findings
            .iter()
            .any(|f| f.kind == crate::tie_determinism::TieKind::Limit);
        if report.unsupported.is_some() {
            blocking.push(ORDERED_LIMIT.to_string());
        } else if !tied {
            assumptions.extend(report.judged_assuming);
        } else if same_tie_breaking {
            assumptions.push(format!(
                "{}: {ORDERED_LIMIT}",
                crate::smt::SAME_TIE_BREAKING_ASSUMPTION
            ));
        } else {
            blocking.push(ORDERED_LIMIT.to_string());
        }
    }
    if q.pipes.iter().any(|p| matches!(p, PipeOperator::Limit(_))) {
        blocking.push(PIPE_LIMIT.to_string());
    }
}

/// Which columns of a written table take their `DEFAULT` value.
enum Defaulted {
    /// These columns, by name (lower case).
    Columns(Vec<String>),
    /// The column at this position of the table.
    Position(usize),
    /// Every column not in this list (lower case): an explicit column list.
    Omitted(Vec<String>),
    /// Any column.
    Any,
}

/// The column defaults a statement itself writes: columns an `INSERT` (or a `MERGE`'s `INSERT`)
/// leaves out of its column list, and values written as `DEFAULT`.
fn defaulted(statement: &Statement) -> Vec<(&ObjectName, Defaulted)> {
    fn lower(columns: &[Ident]) -> Vec<String> {
        columns.iter().map(|c| c.value.to_lowercase()).collect()
    }
    fn values<'a>(
        table: &'a ObjectName,
        columns: &[String],
        row: &[Expr],
        out: &mut Vec<(&'a ObjectName, Defaulted)>,
        direct: &mut usize,
    ) {
        for (i, e) in row.iter().enumerate() {
            if matches!(e, Expr::Default) {
                *direct += 1;
                out.push((
                    table,
                    columns.get(i).map_or(Defaulted::Position(i), |c| {
                        Defaulted::Columns(vec![c.clone()])
                    }),
                ));
            }
        }
    }
    fn assigned<'a>(
        table: &'a ObjectName,
        assignments: &[Assignment],
        out: &mut Vec<(&'a ObjectName, Defaulted)>,
        direct: &mut usize,
    ) {
        for a in assignments {
            if matches!(a.value, Expr::Default) {
                *direct += 1;
                out.push((
                    table,
                    Defaulted::Columns(lower(&a.target[..1.min(a.target.len())])),
                ));
            }
        }
    }
    let mut out = Vec::new();
    let mut direct = 0;
    let target = match statement {
        Statement::Insert(i) => {
            let columns = lower(&i.columns);
            if !columns.is_empty() {
                out.push((&i.table, Defaulted::Omitted(columns.clone())));
            }
            if let InsertSource::Values(rows) = &i.source {
                for row in rows {
                    values(&i.table, &columns, row, &mut out, &mut direct);
                }
            }
            &i.table
        }
        Statement::Update(u) => {
            assigned(&u.table, &u.assignments, &mut out, &mut direct);
            &u.table
        }
        Statement::Merge(m) => {
            for clause in &m.clauses {
                match &clause.action {
                    MergeAction::Update(assignments) => {
                        assigned(&m.target, assignments, &mut out, &mut direct)
                    }
                    MergeAction::Insert {
                        columns,
                        values: row,
                        row: false,
                    } => {
                        let columns = lower(columns);
                        if !columns.is_empty() {
                            out.push((&m.target, Defaulted::Omitted(columns.clone())));
                        }
                        values(&m.target, &columns, row, &mut out, &mut direct);
                    }
                    MergeAction::Insert { row: true, .. } | MergeAction::Delete => {}
                }
            }
            &m.target
        }
        _ => return out,
    };
    // A DEFAULT anywhere else is read as any column's.
    let mut all = 0;
    statement.walk_exprs(|e| all += usize::from(matches!(e, Expr::Default)));
    if all > direct {
        out.push((target, Defaulted::Any));
    }
    out
}

/// Judge the column defaults a statement writes: a declared default with the volatility catalog,
/// as an expression outside queries; a default the schema does not record by the disclosed
/// [`DEFAULTS_PREMISE`]. A table whose declared columns an `INSERT` lists in full takes none.
fn defaults_used(
    statement: &Statement,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    blocking: &mut Vec<String>,
    assumptions: &mut Vec<String>,
) {
    for (table, used) in defaulted(statement) {
        let known = schema.and_then(|s| s.table(&table.dotted()));
        let Some(defaults) = known.and_then(|t| t.defaults.as_ref()) else {
            let complete = matches!(&used, Defaulted::Omitted(listed)
                if known.is_some_and(|t| !t.columns.is_empty()
                    && t.columns.iter().all(|c| listed.contains(c))));
            if !complete {
                assumptions.push(DEFAULTS_PREMISE.to_string());
            }
            continue;
        };
        let position = |i: usize| known.and_then(|t| t.columns.get(i));
        for (column, sql) in defaults {
            let read = match &used {
                Defaulted::Columns(listed) => listed.contains(column),
                Defaulted::Position(i) => position(*i).is_none_or(|c| c == column),
                Defaulted::Omitted(listed) => !listed.contains(column),
                Defaulted::Any => true,
            };
            if read {
                judge_default(
                    &format!("{}.{column}", table.dotted()),
                    sql,
                    same_tie_breaking,
                    blocking,
                    assumptions,
                );
            }
        }
    }
}

/// Classify one declared `DEFAULT` expression with the volatility catalog.
fn judge_default(
    column: &str,
    sql: &str,
    same_tie_breaking: bool,
    blocking: &mut Vec<String>,
    assumptions: &mut Vec<String>,
) {
    let Ok(expr) = kumosql_sql::parse_expr(sql) else {
        blocking.push(format!("the DEFAULT of {column} could not be read"));
        return;
    };
    struct Reads(bool);
    impl Visitor for Reads {
        fn visit_query(&mut self, _query: &Query) {
            self.0 = true;
        }
    }
    let mut reads = Reads(false);
    walk_expr(&expr, &mut reads);
    let found = crate::volatile::scan_expr(&expr);
    if reads.0 || !found.positional_windows.is_empty() || !found.row_frames.is_empty() {
        blocking.push(format!("the DEFAULT of {column} reads rows"));
    }
    blocking.extend(
        found
            .hard_blocking()
            .into_iter()
            .map(|b| format!("the DEFAULT of {column}: {b}")),
    );
    for t in found.tie_dependent() {
        let t = format!("the DEFAULT of {column}: {t}");
        if same_tie_breaking {
            assumptions.push(format!("{}: {t}", crate::smt::SAME_TIE_BREAKING_ASSUMPTION));
        } else {
            blocking.push(t);
        }
    }
    if !found.stable.is_empty() {
        assumptions.push(STABLE_STATEMENT_ASSUMPTION.to_string());
    }
    if !found.routines.is_empty() {
        assumptions.push(ROUTINE_ASSUMPTION.to_string());
    }
}

/// Judge the relations a statement reads. A view runs its body each time it is read: a body the
/// schema records ([`RelationKind::View`]) is judged as a query the statement runs, through the
/// views it reads in turn; a relation the schema does not record as a table or a view rests on
/// the disclosed [`VIEWS_PREMISE`]. The relation a DML statement writes is a table (DML cannot
/// target a view).
fn views_read(
    statement: &Statement,
    relations: &[TableName],
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    open: &mut Vec<String>,
    blocking: &mut Vec<String>,
    assumptions: &mut Vec<String>,
) {
    let target = match statement {
        Statement::Insert(i) => Some(&i.table),
        Statement::Update(u) => Some(&u.table),
        Statement::Delete(d) => Some(&d.table),
        Statement::Merge(m) => Some(&m.target),
        _ => None,
    }
    .map(|t| t.table_name().key());
    for relation in relations {
        if target.as_ref() == Some(&relation.key()) {
            continue;
        }
        let name = relation.dotted();
        let entry = schema.and_then(|s| s.table(&name));
        match entry.and_then(|t| t.kind.as_ref()) {
            Some(RelationKind::Table) => {}
            None => assumptions.push(VIEWS_PREMISE.to_string()),
            Some(RelationKind::View(sql)) => {
                let key = schema
                    .and_then(|s| s.resolve_key(&name))
                    .unwrap_or_else(|| relation.key());
                if open.contains(&key) {
                    blocking.push(format!("the view {name} reads itself"));
                    continue;
                }
                let Ok(body) = kumosql_sql::parse_query(sql) else {
                    blocking.push(format!("the body of the view {name} could not be read"));
                    continue;
                };
                open.push(key);
                let (b, a) = gate(
                    &Statement::Query(Box::new(body)),
                    schema,
                    same_tie_breaking,
                    open,
                );
                open.pop();
                blocking.extend(b.into_iter().map(|b| format!("the view {name}: {b}")));
                assumptions.extend(a);
            }
        }
    }
}

/// What blocks treating two statements that write the same header (`CREATE TABLE ... AS`,
/// `CREATE VIEW ... AS`, `INSERT ... SELECT`) from queries proven equivalent as having the same
/// effect, and what doing so assumes, beyond the inner proof: the row pick at the top of either
/// query ([`top_limit`]), the column defaults the header writes and the views the queries read
/// ([`views_read`]; a `CREATE VIEW` stores its query and runs none). The inner proof's gate
/// (VP-03.O1) judges the rest of the queries.
pub(crate) fn header_nondeterminism(
    header: &Statement,
    left: &Query,
    right: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
) -> (Vec<String>, Vec<String>) {
    let summary = lower_header(header, left, right, schema);
    let (blocking, assumptions) = crate::gate_lower::rendered(&crate::gate_kernel::header_gate(
        same_tie_breaking,
        &summary,
    ));
    crate::gate_lower::agreed(
        (
            crate::util::dedup(blocking),
            crate::util::dedup(assumptions),
        ),
        legacy_header_nondeterminism(header, left, right, schema, same_tie_breaking),
    )
}

/// The earlier implementation of [`header_nondeterminism`], checked against the kernel.
fn legacy_header_nondeterminism(
    header: &Statement,
    left: &Query,
    right: &Query,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
) -> (Vec<String>, Vec<String>) {
    let mut blocking = Vec::new();
    let mut assumptions = Vec::new();
    for q in [left, right] {
        top_limit(
            q,
            schema,
            same_tie_breaking,
            &mut blocking,
            &mut assumptions,
        );
    }
    defaults_used(
        header,
        schema,
        same_tie_breaking,
        &mut blocking,
        &mut assumptions,
    );
    if !matches!(header, Statement::CreateView(_)) {
        for q in [left, right] {
            views_read(
                header,
                &q.referenced_tables(),
                schema,
                same_tie_breaking,
                &mut Vec::new(),
                &mut blocking,
                &mut assumptions,
            );
        }
    }
    (
        crate::util::dedup(blocking),
        crate::util::dedup(assumptions),
    )
}

/// What blocks treating two identical statements as having the same effect, and what doing so
/// assumes: the nondeterminism gate of the query paths, run on every query the statement holds
/// and on its expressions outside queries (system variables included), with the row orders a
/// statement keeps (an ordered or pipe LIMIT at the top of its queries, `ARRAY(SELECT ...)`
/// outside them, a `FOR ... IN` loop), the table functions it calls and the column defaults it
/// writes. A nested statement is judged without the facts the
/// statements that may run before it write (earlier statements of its block, the block an
/// exception handler interrupts, earlier iterations of its loop), and so is a loop's condition.
/// The views the statement reads run their bodies ([`views_read`]).
pub(crate) fn statement_nondeterminism(
    statement: &Statement,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
) -> (Vec<String>, Vec<String>) {
    let summary = lower_gate(statement, schema, &mut Vec::new());
    let (blocking, assumptions) =
        crate::gate_lower::rendered(&crate::gate_kernel::gate(same_tie_breaking, &summary));
    crate::gate_lower::agreed(
        (
            crate::util::dedup(blocking),
            crate::util::dedup(assumptions),
        ),
        gate(statement, schema, same_tie_breaking, &mut Vec::new()),
    )
}

/// The earlier implementation of [`statement_nondeterminism`], checked against the kernel,
/// inside the bodies of the views in `open` (by schema key).
fn gate(
    statement: &Statement,
    schema: Option<&ProverSchema>,
    same_tie_breaking: bool,
    open: &mut Vec<String>,
) -> (Vec<String>, Vec<String>) {
    let looped = matches!(
        statement,
        Statement::Loop { .. }
            | Statement::While { .. }
            | Statement::ForIn { .. }
            | Statement::Repeat { .. }
    );
    let unrestricted = schema;
    let restricted = looped
        .then(|| schema.map(|s| restrict(s, &written(statement))))
        .flatten();
    let schema = restricted.as_ref().or(schema);
    let mut blocking = Vec::new();
    let mut assumptions = Vec::new();
    match statement {
        Statement::ExecuteImmediate { .. } => {
            blocking.push("EXECUTE IMMEDIATE runs SQL the prover does not read".to_string())
        }
        Statement::Raw(_) => blocking.push("a statement the prover does not model".to_string()),
        Statement::Call { .. } => assumptions.push(ROUTINE_ASSUMPTION.to_string()),
        Statement::CreateFunction(_) => {}
        // script_routine_calls_match reads the routines a script creates at the top level
        // only. One created in a block, branch, loop or handler could shadow a built-in that
        // a later query calls with a different case on each side.
        _ if creates_routine(statement) => blocking.push(NESTED_ROUTINE.to_string()),
        _ => {}
    }
    let crate::volatile::Shallow {
        found: outside,
        queries,
        arrays,
        table_functions,
        relations,
    } = crate::volatile::scan_shallow(statement);
    blocking.extend(
        table_functions
            .iter()
            .map(|f| format!("table function {f}: the prover does not classify what it returns")),
    );
    blocking.extend(outside.hard_blocking());
    let ties = outside.tie_dependent();
    if same_tie_breaking {
        assumptions.extend(
            ties.iter()
                .map(|t| format!("{}: {t}", crate::smt::SAME_TIE_BREAKING_ASSUMPTION)),
        );
    } else {
        blocking.extend(ties);
    }
    if !outside.stable.is_empty() {
        assumptions.push(STABLE_STATEMENT_ASSUMPTION.to_string());
    }
    if !outside.routines.is_empty() {
        assumptions.push(ROUTINE_ASSUMPTION.to_string());
    }
    for q in &queries {
        let (b, a) = crate::smt::nondeterminism(q, schema, same_tie_breaking);
        blocking.extend(b);
        assumptions.extend(a);
        top_limit(
            q,
            schema,
            same_tie_breaking,
            &mut blocking,
            &mut assumptions,
        );
    }
    defaults_used(
        statement,
        schema,
        same_tie_breaking,
        &mut blocking,
        &mut assumptions,
    );
    views_read(
        statement,
        &relations,
        schema,
        same_tie_breaking,
        open,
        &mut blocking,
        &mut assumptions,
    );
    // A statement keeps the order an ARRAY outside its queries collects rows in, and a FOR ... IN
    // loop runs its body over the rows in order: the order must be total.
    let ordered = match statement {
        Statement::ForIn { query, .. } => Some(query.as_ref()),
        _ => None,
    };
    for q in arrays.iter().chain(ordered) {
        let probe = Query::from_select(Select::new(vec![SelectItem::Expr {
            expr: Expr::ArraySubquery(Box::new(q.clone())),
            alias: None,
        }]));
        let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
        let report = crate::tie_determinism::check_query_ties_with(&probe, &facts);
        let tied = report
            .findings
            .iter()
            .any(|f| f.kind == crate::tie_determinism::TieKind::Array);
        if report.unsupported.is_some() || q.is_pipe() {
            blocking.push(ROW_ORDER.to_string());
        } else if !tied {
            assumptions.extend(report.judged_assuming);
        } else if same_tie_breaking {
            assumptions.push(format!(
                "{}: {ROW_ORDER}",
                crate::smt::SAME_TIE_BREAKING_ASSUMPTION
            ));
        } else {
            blocking.push(ROW_ORDER.to_string());
        }
    }
    for (mut before, run) in runs(statement) {
        for s in run {
            let kept = unrestricted.map(|schema| restrict(schema, &before));
            let (b, a) = gate(s, kept.as_ref(), same_tie_breaking, open);
            blocking.extend(b);
            assumptions.extend(a);
            before.extend(written(s));
        }
    }
    (
        crate::util::dedup(blocking),
        crate::util::dedup(assumptions),
    )
}

/// What an identical statement with `CURRENT_DATE`-style calls outside its queries rests on.
pub const STABLE_STATEMENT_ASSUMPTION: &str =
    "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both statements (evaluated at the same time)";

/// The runs of statements nested in a control-flow statement (run as part of it), each with what
/// may be written before it starts. Procedure bodies run only when called, and a `CALL` is covered
/// by the routine assumption.
fn runs(statement: &Statement) -> Vec<(Writes, &[Statement])> {
    match statement {
        Statement::BeginEnd {
            body, exception, ..
        } => {
            let mut out = vec![(Writes::default(), body.as_slice())];
            if let Some(handler) = exception {
                out.push((written_in(body), handler.as_slice()));
            }
            out
        }
        Statement::If {
            branches,
            else_branch,
        }
        | Statement::Case {
            branches,
            else_branch,
            ..
        } => branches
            .iter()
            .map(|b| b.body.as_slice())
            .chain(else_branch.as_deref())
            .map(|run| (Writes::default(), run))
            .collect(),
        Statement::Loop { body, .. }
        | Statement::While { body, .. }
        | Statement::ForIn { body, .. }
        | Statement::Repeat { body, .. } => vec![(written_in(body), body.as_slice())],
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------------ lowering to the kernel

/// The summary [`crate::gate_kernel::gate`] decides on: what [`gate`] reads of a statement, with
/// raw sites, the tie reports and the facts each nested statement is judged with.
fn lower_gate(
    statement: &Statement,
    schema: Option<&ProverSchema>,
    open: &mut Vec<String>,
) -> crate::gate_kernel::Gate {
    use crate::gate_kernel as k;
    let looped = matches!(
        statement,
        Statement::Loop { .. }
            | Statement::While { .. }
            | Statement::ForIn { .. }
            | Statement::Repeat { .. }
    );
    let unrestricted = schema;
    let restricted = looped
        .then(|| schema.map(|s| restrict(s, &written(statement))))
        .flatten();
    let schema = restricted.as_ref().or(schema);
    let kind = match statement {
        Statement::ExecuteImmediate { .. } => k::StatementKind::ExecuteImmediate,
        Statement::Raw(_) => k::StatementKind::Unmodeled,
        Statement::Call { .. } => k::StatementKind::Call,
        Statement::CreateFunction(_) => k::StatementKind::CreateFunction,
        _ if creates_routine(statement) => k::StatementKind::NestedRoutine,
        _ => k::StatementKind::Other,
    };
    let crate::gate_lower::Shallow {
        outside,
        queries,
        arrays,
        table_functions,
        relations,
    } = crate::gate_lower::shallow(statement);
    let ordered = match statement {
        Statement::ForIn { query, .. } => Some(query.as_ref()),
        _ => None,
    };
    let orders = arrays
        .iter()
        .chain(ordered)
        .map(|q| crate::gate_lower::row_order(q, schema))
        .collect();
    let queries = queries
        .iter()
        .map(|q| k::StatementQuery {
            facts: crate::gate_lower::query_facts(q, schema, &[]),
            top: crate::gate_lower::top_limit(q, schema),
        })
        .collect();
    let defaults = lower_defaults(statement, schema);
    let views = lower_views(statement, &relations, schema, open);
    let mut nested = Vec::new();
    for (mut before, run) in runs(statement) {
        for s in run {
            let kept = unrestricted.map(|schema| restrict(schema, &before));
            nested.push(lower_gate(s, kept.as_ref(), open));
            before.extend(written(s));
        }
    }
    k::Gate {
        kind,
        outside,
        table_functions,
        queries,
        defaults,
        views,
        orders,
        runs: nested,
    }
}

/// The summary [`crate::gate_kernel::header_gate`] decides on.
fn lower_header(
    header: &Statement,
    left: &Query,
    right: &Query,
    schema: Option<&ProverSchema>,
) -> crate::gate_kernel::Header {
    let mut views = Vec::new();
    if !matches!(header, Statement::CreateView(_)) {
        for q in [left, right] {
            views.extend(lower_views(
                header,
                &q.referenced_tables(),
                schema,
                &mut Vec::new(),
            ));
        }
    }
    crate::gate_kernel::Header {
        tops: vec![
            crate::gate_lower::top_limit(left, schema),
            crate::gate_lower::top_limit(right, schema),
        ],
        defaults: lower_defaults(header, schema),
        views,
    }
}

/// The column defaults a statement writes, as [`defaults_used`] reads them.
fn lower_defaults(
    statement: &Statement,
    schema: Option<&ProverSchema>,
) -> Vec<crate::gate_kernel::DefaultUse> {
    use crate::gate_kernel::{DeclaredDefault, DefaultUse};
    let mut out = Vec::new();
    for (table, used) in defaulted(statement) {
        let known = schema.and_then(|s| s.table(&table.dotted()));
        let Some(defaults) = known.and_then(|t| t.defaults.as_ref()) else {
            let complete = matches!(&used, Defaulted::Omitted(listed)
                if known.is_some_and(|t| !t.columns.is_empty()
                    && t.columns.iter().all(|c| listed.contains(c))));
            if !complete {
                out.push(DefaultUse::Undeclared);
            }
            continue;
        };
        let position = |i: usize| known.and_then(|t| t.columns.get(i));
        for (column, sql) in defaults {
            let read = match &used {
                Defaulted::Columns(listed) => listed.contains(column),
                Defaulted::Position(i) => position(*i).is_none_or(|c| c == column),
                Defaulted::Omitted(listed) => !listed.contains(column),
                Defaulted::Any => true,
            };
            if !read {
                continue;
            }
            let column = format!("{}.{column}", table.dotted());
            let Ok(expr) = kumosql_sql::parse_expr(sql) else {
                out.push(DefaultUse::Unreadable(column));
                continue;
            };
            struct Reads(bool);
            impl Visitor for Reads {
                fn visit_query(&mut self, _query: &Query) {
                    self.0 = true;
                }
            }
            let mut reads = Reads(false);
            walk_expr(&expr, &mut reads);
            out.push(DefaultUse::Declared(DeclaredDefault {
                column,
                reads: reads.0,
                sites: crate::gate_lower::expr_sites(&expr),
            }));
        }
    }
    out
}

/// The relations a statement reads, as [`views_read`] reads them: a recorded view body is
/// lowered as a query statement, through the views it reads in turn.
fn lower_views(
    statement: &Statement,
    relations: &[TableName],
    schema: Option<&ProverSchema>,
    open: &mut Vec<String>,
) -> Vec<crate::gate_kernel::ViewRead> {
    use crate::gate_kernel::ViewRead;
    let target = match statement {
        Statement::Insert(i) => Some(&i.table),
        Statement::Update(u) => Some(&u.table),
        Statement::Delete(d) => Some(&d.table),
        Statement::Merge(m) => Some(&m.target),
        _ => None,
    }
    .map(|t| t.table_name().key());
    let mut out = Vec::new();
    for relation in relations {
        if target.as_ref() == Some(&relation.key()) {
            continue;
        }
        let name = relation.dotted();
        let entry = schema.and_then(|s| s.table(&name));
        out.push(match entry.and_then(|t| t.kind.as_ref()) {
            Some(RelationKind::Table) => ViewRead::Table,
            None => ViewRead::Unrecorded,
            Some(RelationKind::View(sql)) => {
                let key = schema
                    .and_then(|s| s.resolve_key(&name))
                    .unwrap_or_else(|| relation.key());
                if open.contains(&key) {
                    ViewRead::Cycle(name)
                } else if let Ok(body) = kumosql_sql::parse_query(sql) {
                    open.push(key);
                    let body = lower_gate(&Statement::Query(Box::new(body)), schema, open);
                    open.pop();
                    ViewRead::Body(name, Box::new(body))
                } else {
                    ViewRead::Unreadable(name)
                }
            }
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(sql: &str) -> Statement {
        kumosql_sql::parse_statements(sql).unwrap().remove(0)
    }

    #[test]
    fn writes_cover_dml_ddl_and_opaque_statements() {
        assert_eq!(
            written(&statement("INSERT INTO d.T (a) VALUES (1)")).rows,
            BTreeSet::from(["t".to_string()])
        );
        assert!(
            written(&statement("CREATE OR REPLACE TABLE d.t AS SELECT 1 AS a"))
                .schema
                .contains("t")
        );
        assert!(written(&statement("CALL d.p()")).all);
        assert!(written(&statement("SELECT 1")).is_empty());
        let block = statement("BEGIN DELETE FROM u WHERE TRUE; END");
        assert!(written(&block).rows.contains("u"));
    }

    #[test]
    fn restriction_keeps_types_of_rewritten_tables_only() {
        let schema = ProverSchema::new()
            .with_table(
                "d.t",
                TableSchema::new(["k"])
                    .with_types([("k", "INT64")])
                    .with_unique_key(["k"]),
            )
            .with_table(
                "d.c",
                TableSchema::new(["k"])
                    .with_unique_key(["k"])
                    .with_foreign_key(["k"], "d.t", ["k"]),
            );
        let rows = restrict(&schema, &written(&statement("DELETE FROM t WHERE TRUE")));
        let t = rows.table("d.t").unwrap();
        assert!(t.unique_keys.is_empty());
        assert_eq!(t.type_of("k"), Some("INT64"));
        let c = rows.table("d.c").unwrap();
        assert!(c.foreign_keys.is_empty());
        assert_eq!(c.unique_keys.len(), 1);
        let replaced = restrict(&schema, &written(&statement("DROP TABLE d.t")));
        assert!(replaced.table("d.t").is_none());
    }
}
