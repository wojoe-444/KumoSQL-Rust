//! How each output column of a model is computed, and at what grain: its expression and its
//! aggregation keys.
//!
//! Mirrors `kumosql.lineage_logic`. Column lineage says which source columns a value is built
//! from, and [`crate::lineage_filters`] which conditions limit its rows. Neither says what the
//! value is. [`model_logic`] reads, for each output column of one query:
//!
//! * `expression`: the SQL that computes the column. A column read from a CTE or derived table
//!   of the same query is replaced by the expression that CTE computes it with. Table qualifiers
//!   are dropped when every column in the expression comes from one table, and kept (named by
//!   their table when two aliases collide) when two tables meet.
//! * `aggregation_keys`: the grain the value is computed at. `None` when no `GROUP BY` or
//!   aggregate computes it, `[]` for one aggregate over all rows, otherwise the grouping keys:
//!   `GROUP BY 1` and `GROUP BY ALL` are resolved, and a key that is also selected is named by its
//!   output column (`day` for `DATE(ts) AS day`). `ROLLUP`, `CUBE` and `GROUPING SETS` are kept as
//!   written.
//! * `partition_keys`: the `PARTITION BY` of the expression's window functions, when they share
//!   one.
//! * `steps`: values inside the query the expression names instead of inlining them.
//!
//! Inlining never hides a change of grain. A value computed per group (or after `DISTINCT`,
//! `QUALIFY`, `LIMIT`, a `UNION DISTINCT`) is inlined only into a query that does not aggregate it
//! again and whose expression reads nothing else, so `COALESCE(agg.m, 0)` becomes
//! `COALESCE(MAX(x), 0)` per `k`, while `SUM(agg.m)` and `agg.m + o.x` stay as written and list
//! `agg.m` (`MAX(x)` per `k`) as a step. A window value is not inlined into an aggregate or another
//! window. A set operation whose branches compute the column the same way has that expression;
//! otherwise its branches are steps.
//!
//! A column no projection item names comes from the `*` that holds it: the one source of an
//! unqualified `*`, or the source `alias.*` names. So `SELECT * FROM final` and
//! `SELECT *, x AS y FROM final` have the logic `final` computes each column with, and `EXCEPT`
//! drops a column from the `*`.
//!
//! Nothing is guessed: a column that cannot be matched to one projection (an unqualified `*` over
//! several sources, two `*`s that may both hold it, a column a `REPLACE` recomputes, a struct's
//! `s.*`, a name selected twice, a recursive CTE), a column of a set operation with a `*` branch,
//! or pipe syntax has no logic.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use kumosql_sql::ast::{
    Expr, FunctionArg, GroupBy, GroupByItem, Ident, Literal, Query, Select, SelectItem, SetExpr,
    SetOperator, SetQuantifier, TableFactor, TableName, WindowType,
};
use kumosql_sql::expr_to_sql;

use crate::types::LogicStep;

const MAX_DEPTH: usize = 40;
/// A value with more syntax nodes than this is named as a step instead of inlined.
const INLINE_NODES: usize = 250;
/// Marks a column the reader has resolved: `MARK<index>` as the qualifier.
const MARK: &str = "\u{1}kumo_logic_";

/// The logic of one output column (see the module text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnLogic {
    pub expression: Option<String>,
    pub aggregation_keys: Option<Vec<String>>,
    pub partition_keys: Option<Vec<String>>,
    pub steps: Vec<LogicStep>,
}

/// One column of one scope, as an expression of the scope's inputs with CTE values inlined.
#[derive(Debug, Clone)]
struct Part {
    /// `None` when unknown or when branches differ.
    node: Option<Expr>,
    keys: Option<Vec<String>>,
    /// Rows were grouped, deduplicated or cut on the way to this value.
    regrains: bool,
    /// The inlined value holds a window function.
    windowed: bool,
    steps: Vec<LogicStep>,
    /// Set operation branches that differ: (scope label, branch).
    branches: Vec<(String, Part)>,
    size: usize,
}

impl Part {
    fn unknown() -> Self {
        Part {
            node: None,
            keys: None,
            regrains: true,
            windowed: false,
            steps: Vec::new(),
            branches: Vec::new(),
            size: 0,
        }
    }
}

/// What a resolved column stands for.
#[derive(Debug, Clone)]
struct Meta {
    /// The qualifier to show (the source's alias; `""` for an unaliased derived table).
    alias: String,
    name: String,
    /// The table key, for a column of a stored table.
    owner: Option<String>,
    /// A column of `UNNEST(...) AS x`: shown as `x`.
    unnest: bool,
}

/// The CTEs visible in a scope, innermost first.
type Env<'q> = Vec<(String, &'q Query, bool)>;

#[derive(Clone, Copy)]
enum Source<'q> {
    Table {
        alias: &'q str,
    },
    Cte {
        alias: &'q str,
        name: &'q str,
        query: &'q Query,
        recursive: bool,
    },
    Derived {
        alias: &'q str,
        query: &'q Query,
    },
    Unnest {
        alias: &'q str,
    },
    Other {
        alias: &'q str,
    },
}

impl<'q> Source<'q> {
    fn alias(&self) -> &'q str {
        match self {
            Source::Table { alias, .. }
            | Source::Cte { alias, .. }
            | Source::Derived { alias, .. }
            | Source::Unnest { alias }
            | Source::Other { alias } => alias,
        }
    }
}

/// The logic of each output column of a query that can be worked out (see the module text).
/// `owner` names the table a table reference reads (a project key or the name as written);
/// `columns` gives a table's columns when known (to place unqualified names); `masked` puts
/// Dataform's `${...}` expressions back into the text.
pub fn model_logic(
    query: &Query,
    names: &[String],
    owner: &dyn Fn(&TableName) -> String,
    columns: &dyn Fn(&TableName) -> Option<Vec<String>>,
    masked: &[(String, String)],
) -> BTreeMap<String, ColumnLogic> {
    let reader = Reader {
        owner,
        columns,
        masked,
        memo: RefCell::new(HashMap::new()),
        metas: RefCell::new(Vec::new()),
    };
    let mut found = BTreeMap::new();
    for name in names {
        if name == "*" {
            continue;
        }
        let part = reader.query_part(query, &Vec::new(), name, "main", 0);
        if let Some(logic) = reader.logic(part, name) {
            found.insert(name.clone(), logic);
        }
    }
    found
}

struct Reader<'a> {
    owner: &'a dyn Fn(&TableName) -> String,
    columns: &'a dyn Fn(&TableName) -> Option<Vec<String>>,
    masked: &'a [(String, String)],
    memo: RefCell<HashMap<(usize, String), Part>>,
    metas: RefCell<Vec<Meta>>,
}

fn address<T>(value: &T) -> usize {
    value as *const T as usize
}

fn unique(steps: Vec<LogicStep>) -> Vec<LogicStep> {
    let mut out: Vec<LogicStep> = Vec::new();
    for step in steps {
        if !out.contains(&step) {
            out.push(step);
        }
    }
    out
}

impl<'a> Reader<'a> {
    // ------------------------------------------------------------------ results

    fn logic(&self, part: Part, name: &str) -> Option<ColumnLogic> {
        if let Some(node) = &part.node {
            let node = self.tidy(node.clone());
            let partition = self.partition_keys(&node);
            return Some(ColumnLogic {
                expression: Some(self.text(&node)),
                aggregation_keys: part.keys,
                partition_keys: partition,
                steps: part.steps,
            });
        }
        if part.branches.is_empty() {
            return None;
        }
        let mut steps = Vec::new();
        for (label, branch) in &part.branches {
            steps.extend(self.branch_steps(name, label, branch));
        }
        let first = part.branches[0].1.keys.clone();
        let keys = part
            .branches
            .iter()
            .all(|(_, b)| b.keys == first)
            .then_some(first)
            .flatten();
        Some(ColumnLogic {
            expression: None,
            aggregation_keys: keys,
            partition_keys: None,
            steps: unique(steps),
        })
    }

    fn branch_steps(&self, reference: &str, label: &str, branch: &Part) -> Vec<LogicStep> {
        let text = branch
            .node
            .as_ref()
            .map(|n| self.text(&self.tidy(n.clone())));
        let mut out = vec![LogicStep {
            reference: reference.to_string(),
            scope: label.to_string(),
            expression: text,
            aggregation_keys: branch.keys.clone(),
        }];
        out.extend(branch.steps.iter().cloned());
        out
    }

    /// The expression as text, with markers resolved and `${...}` put back.
    fn text(&self, node: &Expr) -> String {
        let finished = self.finish(node.clone());
        restore(&expr_to_sql(&finished), self.masked)
    }

    // ------------------------------------------------------------------ markers

    fn mark(&self, meta: Meta) -> Expr {
        let mut metas = self.metas.borrow_mut();
        metas.push(meta.clone());
        Expr::CompoundIdentifier(vec![
            Ident::new(format!("{MARK}{}", metas.len() - 1)),
            Ident::new(meta.name),
        ])
    }

    fn meta_of(&self, expr: &Expr) -> Option<Meta> {
        let Expr::CompoundIdentifier(parts) = expr else {
            return None;
        };
        let index: usize = parts.first()?.value.strip_prefix(MARK)?.parse().ok()?;
        self.metas.borrow().get(index).cloned()
    }

    /// Every marked column of `node` at its own query level.
    fn marked(&self, node: &Expr) -> Vec<Meta> {
        let mut found = Vec::new();
        node.walk_shallow(&mut |e| {
            if let Some(meta) = self.meta_of(e) {
                found.push(meta);
                return false;
            }
            true
        });
        found
    }

    /// Drop table qualifiers when every column the expression reads comes from one table; name
    /// columns by their table when one alias stands for two tables.
    fn tidy(&self, node: Expr) -> Expr {
        let columns: Vec<Meta> = self
            .marked(&node)
            .into_iter()
            .filter(|m| !m.unnest && !m.alias.is_empty())
            .collect();
        let owners: Vec<Option<String>> = {
            let mut o: Vec<Option<String>> = Vec::new();
            for m in &columns {
                if !o.contains(&m.owner) {
                    o.push(m.owner.clone());
                }
            }
            o
        };
        let mut node = node;
        if owners.len() == 1 && owners[0].is_some() {
            self.rewrite_marks(&mut node, &|_m| None);
            return node;
        }
        let mut spelled: HashMap<String, Vec<Option<String>>> = HashMap::new();
        for m in &columns {
            let entry = spelled.entry(m.alias.to_lowercase()).or_default();
            if !entry.contains(&m.owner) {
                entry.push(m.owner.clone());
            }
        }
        if spelled.values().all(|o| o.len() == 1) {
            return node;
        }
        let mut known: Vec<String> = owners.iter().flatten().cloned().collect();
        known.sort();
        let mut names: HashMap<String, String> = known
            .iter()
            .map(|o| (o.clone(), o.rsplit('.').next().unwrap_or(o).to_string()))
            .collect();
        let distinct: std::collections::HashSet<&String> = names.values().collect();
        if distinct.len() != names.len() {
            names = known.iter().map(|o| (o.clone(), o.clone())).collect();
        }
        self.rewrite_marks(&mut node, &|m| {
            Some(match &m.owner {
                Some(owner) => names.get(owner).cloned().unwrap_or_else(|| m.alias.clone()),
                None => m.alias.clone(),
            })
        });
        node
    }

    /// Replace each marked column by `qualifier.name` (`None`: the bare name).
    fn rewrite_marks(&self, node: &mut Expr, qualifier: &dyn Fn(&Meta) -> Option<String>) {
        let mut apply = |e: &mut Expr| {
            if let Some(meta) = self.meta_of(e) {
                *e = match qualifier(&meta) {
                    Some(q) if !q.is_empty() => {
                        Expr::CompoundIdentifier(vec![Ident::new(q), Ident::new(meta.name)])
                    }
                    _ => Expr::Identifier(Ident::new(meta.name)),
                };
            }
        };
        kumosql_sql::ast::walk_expr_mut(node, false, &mut apply);
    }

    /// Resolve the markers that are left: `alias.name`, or the bare name for an `UNNEST` element
    /// or an unaliased derived table.
    fn finish(&self, mut node: Expr) -> Expr {
        self.rewrite_marks(&mut node, &|m| {
            if m.unnest || m.alias.is_empty() {
                None
            } else {
                Some(m.alias.clone())
            }
        });
        node
    }

    fn partition_keys(&self, node: &Expr) -> Option<Vec<String>> {
        let mut windows: Vec<&Vec<Expr>> = Vec::new();
        let mut named = false;
        node.walk_shallow(&mut |e| {
            if let Expr::Function(f) = e {
                match &f.over {
                    Some(WindowType::Spec(spec)) if spec.base.is_none() => {
                        windows.push(&spec.partition_by)
                    }
                    Some(_) => named = true,
                    None => {}
                }
            }
            true
        });
        if windows.is_empty() || named {
            return None; // no window, or `OVER w`: a named window's PARTITION BY is elsewhere
        }
        let texts: Vec<Vec<String>> = windows
            .iter()
            .map(|keys| keys.iter().map(|k| self.text(k)).collect())
            .collect();
        texts
            .iter()
            .all(|t| *t == texts[0])
            .then(|| texts[0].clone())
    }

    // ------------------------------------------------------------------ parts

    fn query_part(
        &self,
        query: &Query,
        env: &Env<'_>,
        name: &str,
        label: &str,
        depth: usize,
    ) -> Part {
        if depth > MAX_DEPTH || !query.pipes.is_empty() {
            return Part::unknown();
        }
        let mut inner: Env<'_> = Vec::new();
        if let Some(with) = &query.with {
            for cte in with.ctes.iter().rev() {
                inner.push((cte.name.value.to_lowercase(), &*cte.query, with.recursive));
            }
        }
        inner.extend(env.iter().cloned());
        let limited = query.limit.is_some();
        self.set_part(&query.body, limited, &inner, name, label, depth)
    }

    fn set_part(
        &self,
        body: &SetExpr,
        limited: bool,
        env: &Env<'_>,
        name: &str,
        label: &str,
        depth: usize,
    ) -> Part {
        if depth > MAX_DEPTH {
            return Part::unknown();
        }
        let key = (address(body), name.to_lowercase());
        if let Some(found) = self.memo.borrow().get(&key) {
            return found.clone();
        }
        self.memo.borrow_mut().insert(key.clone(), Part::unknown()); // a CTE that reads itself
        let result = match body {
            SetExpr::Select(select) => self.select_part(select, limited, env, name, label, depth),
            SetExpr::Query(q) => self.query_part(q, env, name, label, depth + 1),
            SetExpr::SetOperation {
                op,
                quantifier,
                left,
                right,
                ..
            } => self.set_operation(
                body,
                (*op, *quantifier, left, right),
                limited,
                env,
                name,
                label,
                depth,
            ),
            SetExpr::From(_) => Part::unknown(),
        };
        self.memo.borrow_mut().insert(key, result.clone());
        result
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn set_operation(
        &self,
        body: &SetExpr,
        (op, quantifier, left, right): (SetOperator, SetQuantifier, &SetExpr, &SetExpr),
        limited: bool,
        env: &Env<'_>,
        name: &str,
        label: &str,
        depth: usize,
    ) -> Part {
        let Some(names) = set_names(body) else {
            return Part::unknown();
        };
        let folded: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
        let Some(index) = folded.iter().position(|n| *n == name.to_lowercase()) else {
            return Part::unknown();
        };
        let mut branches: Vec<(String, Part)> = Vec::new();
        for (number, branch) in [left, right].into_iter().enumerate() {
            let Some(branch_names) = set_names(branch) else {
                return Part::unknown(); // a `*` left unexpanded: positions cannot be matched
            };
            if index >= branch_names.len() {
                return Part::unknown();
            }
            let branch_label = format!("{label} branch {}", number + 1);
            let part = self.set_part(
                branch,
                false,
                env,
                &branch_names[index],
                &branch_label,
                depth + 1,
            );
            if part.branches.is_empty() {
                branches.push((branch_label, part));
            } else {
                branches.extend(part.branches);
            }
        }
        if branches.is_empty() {
            return Part::unknown();
        }
        let union_all = op == SetOperator::Union && quantifier == SetQuantifier::All;
        let regrains = limited || !union_all || branches.iter().any(|(_, p)| p.regrains);
        let windowed = branches.iter().any(|(_, p)| p.windowed);
        let first = branches[0].1.clone();
        if first.node.is_some() && branches.iter().all(|(_, p)| p.node.is_some()) {
            let texts: Vec<String> = branches
                .iter()
                .map(|(_, p)| self.text(&self.tidy(p.node.clone().expect("checked"))))
                .collect();
            if texts.iter().all(|t| *t == texts[0])
                && branches.iter().all(|(_, p)| p.keys == first.keys)
            {
                let steps = unique(
                    branches
                        .iter()
                        .flat_map(|(_, p)| p.steps.iter().cloned())
                        .collect(),
                );
                return Part {
                    node: first.node,
                    keys: first.keys,
                    regrains,
                    windowed,
                    steps,
                    branches: Vec::new(),
                    size: first.size,
                };
            }
        }
        Part {
            node: None,
            keys: None,
            regrains,
            windowed,
            steps: Vec::new(),
            branches,
            size: 0,
        }
    }

    fn sources<'q>(&self, select: &'q Select, env: &Env<'q>) -> Vec<Source<'q>> {
        fn factor<'q>(f: &'q TableFactor, env: &Env<'q>, out: &mut Vec<Source<'q>>) {
            match f {
                TableFactor::Table { name, alias, .. } => {
                    let table = name.table_name();
                    let shown: &'q str = match alias {
                        Some(a) => &a.value,
                        None => name.0.last().map(|i| i.value.as_str()).unwrap_or(""),
                    };
                    let cte = table
                        .dataset
                        .is_none()
                        .then(|| {
                            env.iter()
                                .find(|(n, _, _)| *n == table.name.to_lowercase())
                                .map(|(_, q, r)| (*q, *r))
                        })
                        .flatten();
                    match cte {
                        Some((query, recursive)) => out.push(Source::Cte {
                            alias: shown,
                            name: name.0.last().map(|i| i.value.as_str()).unwrap_or(""),
                            query,
                            recursive,
                        }),
                        None => out.push(Source::Table { alias: shown }),
                    }
                }
                TableFactor::Derived {
                    subquery, alias, ..
                } => out.push(Source::Derived {
                    alias: alias.as_ref().map(|a| a.value.as_str()).unwrap_or(""),
                    query: subquery,
                }),
                TableFactor::Unnest { alias, .. } => out.push(Source::Unnest {
                    alias: alias.as_ref().map(|a| a.value.as_str()).unwrap_or(""),
                }),
                TableFactor::NestedJoin { table, .. } => {
                    factor(&table.relation, env, out);
                    for j in &table.joins {
                        factor(&j.relation, env, out);
                    }
                }
                other => out.push(Source::Other {
                    alias: other.alias().map(|a| a.value.as_str()).unwrap_or(""),
                }),
            }
        }
        let mut out = Vec::new();
        for item in &select.from {
            factor(&item.relation, env, &mut out);
            for j in &item.joins {
                factor(&j.relation, env, &mut out);
            }
        }
        out
    }

    /// The table name a `Source::Table` stands for (looked up again from the FROM).
    fn table_of(select: &Select, alias: &str) -> Option<TableName> {
        fn find(f: &TableFactor, alias: &str) -> Option<TableName> {
            match f {
                TableFactor::Table { name, alias: a, .. } => {
                    let shown = a
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| name.0.last().map(|i| i.value.clone()))
                        .unwrap_or_default();
                    (shown.to_lowercase() == alias.to_lowercase()).then(|| name.table_name())
                }
                TableFactor::NestedJoin { table, .. } => find(&table.relation, alias)
                    .or_else(|| table.joins.iter().find_map(|j| find(&j.relation, alias))),
                _ => None,
            }
        }
        select.from.iter().find_map(|item| {
            find(&item.relation, alias)
                .or_else(|| item.joins.iter().find_map(|j| find(&j.relation, alias)))
        })
    }

    /// The output names of a source, when known.
    fn source_names(&self, select: &Select, source: &Source<'_>) -> Option<Vec<String>> {
        match source {
            Source::Table { alias, .. } => {
                let table = Self::table_of(select, alias)?;
                (self.columns)(&table)
            }
            Source::Cte { query, .. } | Source::Derived { query, .. } => {
                if !query.pipes.is_empty() {
                    return None;
                }
                set_names(&query.body)
            }
            Source::Unnest { alias } => Some(vec![alias.to_string()]),
            Source::Other { .. } => None,
        }
    }

    /// Which source a column reference reads, and the column's name there.
    fn resolve<'q>(
        &self,
        expr: &Expr,
        select: &Select,
        sources: &[Source<'q>],
    ) -> Option<(usize, Source<'q>, String)> {
        match expr {
            Expr::Identifier(ident) => {
                let name = ident.value.as_str();
                if sources.len() == 1 {
                    let only = sources[0];
                    // `SELECT t FROM t` reads the whole row
                    if !matches!(only, Source::Unnest { .. })
                        && only.alias().eq_ignore_ascii_case(name)
                        && self
                            .source_names(select, &only)
                            .is_none_or(|n| !n.iter().any(|c| c.eq_ignore_ascii_case(name)))
                    {
                        return None;
                    }
                    return Some((0, only, name.to_string()));
                }
                let mut owners = Vec::new();
                for (index, source) in sources.iter().enumerate() {
                    // a source of unknown columns may hold it
                    let names = self.source_names(select, source)?;
                    if names.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                        owners.push(index);
                    }
                }
                (owners.len() == 1).then(|| (owners[0], sources[owners[0]], name.to_string()))
            }
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                let index = sources.iter().position(|s| {
                    !s.alias().is_empty() && s.alias().eq_ignore_ascii_case(&parts[0].value)
                })?;
                Some((index, sources[index], parts[1].value.clone()))
            }
            _ => None,
        }
    }

    fn select_part(
        &self,
        select: &Select,
        limited: bool,
        env: &Env<'_>,
        name: &str,
        _label: &str,
        depth: usize,
    ) -> Part {
        let sources = self.sources(select, env);
        let matches: Vec<&SelectItem> = match name.strip_prefix(POSITION) {
            Some(index) => index
                .parse::<usize>()
                .ok()
                .and_then(|i| select.projection.get(i))
                .into_iter()
                .collect(),
            None => select
                .projection
                .iter()
                .filter(|p| {
                    p.output_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case(name))
                })
                .collect(),
        };
        if matches.len() != 1 {
            // a column no item names comes from the one `*` that can hold it
            if matches.is_empty() && !name.starts_with(POSITION) {
                if let Some(index) = self.star_source(select, &sources, name) {
                    return self.star_part(select, limited, env, &sources, index, name, depth);
                }
            }
            return Part::unknown();
        }
        let SelectItem::Expr { expr: inner, .. } = matches[0] else {
            return Part::unknown();
        };
        let own_keys = self.keys(select, &sources);
        let own_window = has_window(inner);
        let mut size = 0usize;
        inner.walk_shallow(&mut |_| {
            size += 1;
            true
        });

        // pass 1: what each column reads
        struct Child {
            source: usize,
            name: String,
            part: Part,
            label: String,
            reference: String,
        }
        let mut children: Vec<Child> = Vec::new();
        let mut tables = 0usize;
        let mut others = 0usize;
        let mut refs: Vec<&Expr> = Vec::new();
        collect_refs(inner, &mut refs);
        for r in &refs {
            match self.resolve(r, select, &sources) {
                Some((index, source, column)) => match source {
                    Source::Cte {
                        query,
                        recursive,
                        name: cte_name,
                        alias,
                    } => {
                        let part = if recursive {
                            Part::unknown()
                        } else {
                            self.query_part(query, env, &column, cte_name, depth + 1)
                        };
                        children.push(Child {
                            source: index,
                            name: column.clone(),
                            part,
                            label: cte_name.to_string(),
                            reference: reference_text(alias, &column),
                        });
                    }
                    Source::Derived { query, alias } => {
                        let label = if alias.is_empty() {
                            "subquery".to_string()
                        } else {
                            format!("subquery {alias}")
                        };
                        let part = self.query_part(query, env, &column, &label, depth + 1);
                        children.push(Child {
                            source: index,
                            name: column.clone(),
                            part,
                            label,
                            reference: reference_text(alias, &column),
                        });
                    }
                    Source::Table { .. } => tables += 1,
                    Source::Unnest { .. } | Source::Other { .. } => others += 1,
                },
                None => {
                    if !is_keyword_ref(r) {
                        others += 1; // an outer column, a name not placed: shown as written
                    }
                }
            }
        }
        let regrained = children.iter().any(|c| c.part.regrains);
        let lone_source = tables == 0
            && others == 0
            && !children.is_empty()
            && children.iter().all(|c| c.source == children[0].source)
            && children
                .iter()
                .all(|c| c.part.keys == children[0].part.keys);
        let inline_of = |c: &Child| -> bool {
            if c.part.node.is_none() || c.part.size > INLINE_NODES {
                return false;
            }
            if own_keys.is_some() || own_window {
                !(c.part.regrains || c.part.windowed)
            } else {
                !(c.part.regrains && !lone_source)
            }
        };
        let decisions: HashMap<(usize, String), bool> = children
            .iter()
            .map(|c| ((c.source, c.name.to_lowercase()), inline_of(c)))
            .collect();

        let mut steps: Vec<LogicStep> = Vec::new();
        let mut inlined_keys: Vec<Option<Vec<String>>> = Vec::new();
        let mut windowed = own_window;
        for child in &children {
            if decisions[&(child.source, child.name.to_lowercase())] {
                size += child.part.size;
                steps.extend(child.part.steps.iter().cloned());
                windowed = windowed || child.part.windowed;
                if child.part.regrains && !inlined_keys.contains(&child.part.keys) {
                    inlined_keys.push(child.part.keys.clone());
                }
                continue;
            }
            if child.part.node.is_some() {
                steps.extend(self.branch_steps(&child.reference, &child.label, &child.part));
            }
            for (branch_label, branch) in &child.part.branches {
                steps.extend(self.branch_steps(&child.reference, branch_label, branch));
            }
        }

        // pass 2: the expression with resolved columns marked and inlined values in place
        let mut copy = inner.clone();
        let parts_by: HashMap<(usize, String), Part> = children
            .iter()
            .map(|c| ((c.source, c.name.to_lowercase()), c.part.clone()))
            .collect();
        let mut apply = |e: &mut Expr| {
            if !matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                return;
            }
            if self.meta_of(e).is_some() {
                return;
            }
            let Some((index, source, column)) = self.resolve(e, select, &sources) else {
                return;
            };
            let key = (index, column.to_lowercase());
            if decisions.get(&key).copied().unwrap_or(false) {
                let replacement = parts_by[&key]
                    .node
                    .clone()
                    .expect("inlined parts have a node");
                *e = if compound(&replacement) {
                    Expr::Nested(Box::new(replacement))
                } else {
                    replacement
                };
                return;
            }
            let meta = match source {
                Source::Table { alias, .. } => Meta {
                    alias: alias.to_string(),
                    name: column.clone(),
                    owner: Self::table_of(select, alias).map(|t| (self.owner)(&t)),
                    unnest: false,
                },
                Source::Unnest { alias } => Meta {
                    alias: alias.to_string(),
                    name: column.clone(),
                    owner: None,
                    unnest: true,
                },
                other => Meta {
                    alias: other.alias().to_string(),
                    name: column.clone(),
                    owner: None,
                    unnest: false,
                },
            };
            *e = self.mark(meta);
        };
        kumosql_sql::ast::walk_expr_mut(&mut copy, false, &mut apply);
        // an inlined root needs no parentheses
        if let Expr::Nested(inner_copy) = &copy {
            if !matches!(inner.unnested(), Expr::Nested(_)) && !matches!(inner, Expr::Nested(_)) {
                copy = (**inner_copy).clone();
            }
        }

        let keys = if own_keys.is_some() {
            own_keys.clone()
        } else if inlined_keys.len() == 1 {
            inlined_keys[0].clone()
        } else {
            None
        };
        let regrains = own_keys.is_some() || regrains_select(select, limited) || regrained;
        Part {
            node: Some(copy),
            keys,
            regrains,
            windowed,
            steps: unique(steps),
            branches: Vec::new(),
            size,
        }
    }

    /// The source whose `*` gives the column `name`: the one source of an unqualified `*`, or the
    /// source `alias.*` names. `None` when no `*` or more than one can hold the column (a source
    /// of unknown columns may hold any), when the `*` recomputes it (`REPLACE (... AS name)`), when
    /// an unqualified `*` reads several sources, or when `s.*` expands a struct.
    fn star_source(&self, select: &Select, sources: &[Source<'_>], name: &str) -> Option<usize> {
        let mut found = None;
        for item in &select.projection {
            let (index, options) = match item {
                SelectItem::Expr { .. } => continue,
                SelectItem::Wildcard(options) if sources.len() == 1 => (0, options),
                SelectItem::QualifiedWildcard {
                    qualifier: Expr::Identifier(alias),
                    options,
                } => {
                    let index = sources.iter().position(|s| {
                        !s.alias().is_empty() && s.alias().eq_ignore_ascii_case(&alias.value)
                    })?;
                    (index, options)
                }
                _ => return None,
            };
            if options
                .except
                .iter()
                .any(|e| e.value.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if options.replace.iter().any(|r| {
                r.alias
                    .as_ref()
                    .is_some_and(|a| a.value.eq_ignore_ascii_case(name))
            }) {
                return None;
            }
            let holds = self
                .source_names(select, &sources[index])
                .is_none_or(|names| names.iter().any(|c| c.eq_ignore_ascii_case(name)));
            if holds && found.replace(index).is_some() {
                return None;
            }
        }
        found
    }

    /// A column a `*` gives (see [`Self::star_source`]): the column of `sources[index]`.
    #[allow(clippy::too_many_arguments)]
    fn star_part(
        &self,
        select: &Select,
        limited: bool,
        env: &Env<'_>,
        sources: &[Source<'_>],
        index: usize,
        name: &str,
        depth: usize,
    ) -> Part {
        let own_keys = self.keys(select, sources);
        let regrain = own_keys.is_some() || regrains_select(select, limited);
        let mut part = match sources[index] {
            Source::Cte {
                query,
                recursive: false,
                name: cte_name,
                ..
            } => self.query_part(query, env, name, cte_name, depth + 1),
            Source::Derived { query, alias } => {
                let label = if alias.is_empty() {
                    "subquery".to_string()
                } else {
                    format!("subquery {alias}")
                };
                self.query_part(query, env, name, &label, depth + 1)
            }
            Source::Table { alias, .. } => {
                let known = self
                    .source_names(select, &sources[index])
                    .is_some_and(|n| n.iter().any(|c| c.eq_ignore_ascii_case(name)));
                if !known {
                    return Part::unknown();
                }
                let meta = Meta {
                    alias: alias.to_string(),
                    name: name.to_string(),
                    owner: Self::table_of(select, alias).map(|t| (self.owner)(&t)),
                    unnest: false,
                };
                Part {
                    node: Some(self.mark(meta)),
                    keys: None,
                    regrains: false,
                    windowed: false,
                    steps: Vec::new(),
                    branches: Vec::new(),
                    size: 1,
                }
            }
            _ => return Part::unknown(),
        };
        if own_keys.is_some() {
            part.keys = own_keys;
        }
        part.regrains = part.regrains || regrain;
        part
    }

    // ------------------------------------------------------------------ grain

    /// The aggregation keys of a select: `None` when it does not aggregate, `[]` for one row.
    fn keys(&self, select: &Select, sources: &[Source<'_>]) -> Option<Vec<String>> {
        let projections: Vec<(&Expr, String)> = select
            .projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Expr { expr, .. } => Some((expr, p.output_name().unwrap_or_default())),
                _ => None,
            })
            .collect();
        let Some(group) = &select.group_by else {
            if select.having.is_some() || projections.iter().any(|(e, _)| aggregates(e)) {
                return Some(Vec::new());
            }
            return None;
        };
        let single = sources.len() == 1;
        let mut found: Vec<String> = Vec::new();
        let items: Vec<&GroupByItem> = match group {
            GroupBy::All => {
                for (inner, name) in &projections {
                    let mut refs = Vec::new();
                    collect_refs(inner, &mut refs);
                    if aggregates(inner) || has_window(inner) || refs.is_empty() {
                        continue;
                    }
                    found.push(name.clone());
                }
                Vec::new()
            }
            GroupBy::Items(items) => items.iter().collect(),
        };
        let aliases: HashMap<String, String> = projections
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(_, n)| (n.to_lowercase(), n.clone()))
            .collect();
        let resolved = |e: &Expr| -> Option<(usize, String)> {
            let (index, _, column) = self.resolve(e, select, sources)?;
            Some((index, column.to_lowercase()))
        };
        let mut selected: HashMap<(usize, String), String> = HashMap::new();
        for (inner, name) in &projections {
            if matches!(inner, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                if let Some(key) = resolved(inner) {
                    selected.entry(key).or_insert_with(|| name.clone());
                }
            }
        }
        let shown: HashMap<String, String> = projections
            .iter()
            .filter(|(e, _)| !matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)))
            .map(|(e, n)| (expr_to_sql(e), n.clone()))
            .collect();
        for item in items {
            let key = match item {
                GroupByItem::Expr(e) => e,
                other => {
                    // ROLLUP, CUBE, GROUPING SETS: kept as written
                    found.push(group_item_text(other, self.masked));
                    continue;
                }
            };
            if let Expr::Literal(Literal::Int(n)) = key {
                if let Ok(i) = n.parse::<usize>() {
                    if i > 0 && i <= select.projection.len() {
                        found.push(select.projection[i - 1].output_name().unwrap_or_default());
                        continue;
                    }
                }
            }
            if let Expr::Identifier(ident) = key {
                if let Some(alias) = aliases.get(&ident.value.to_lowercase()) {
                    found.push(alias.clone()); // an alias, or the column selected under its name
                    continue;
                }
            }
            let alias = if matches!(key, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                resolved(key).and_then(|k| selected.get(&k).cloned())
            } else {
                shown.get(&expr_to_sql(key)).cloned()
            };
            if let Some(alias) = alias {
                found.push(alias);
                continue;
            }
            if single {
                let mut bare = key.clone();
                kumosql_sql::ast::walk_expr_mut(&mut bare, false, &mut |e| {
                    if let Expr::CompoundIdentifier(parts) = e {
                        if parts.len() == 2 {
                            *e = Expr::Identifier(parts[1].clone());
                        }
                    }
                });
                found.push(restore(&expr_to_sql(&bare), self.masked));
            } else {
                found.push(restore(&expr_to_sql(key), self.masked));
            }
        }
        let mut deduped: Vec<String> = Vec::new();
        for k in found {
            if !deduped.contains(&k) {
                deduped.push(k);
            }
        }
        Some(deduped)
    }
}

fn group_item_text(item: &GroupByItem, masked: &[(String, String)]) -> String {
    let list = |items: &[Expr]| items.iter().map(expr_to_sql).collect::<Vec<_>>().join(", ");
    let text = match item {
        GroupByItem::Expr(e) => expr_to_sql(e),
        GroupByItem::Rollup(items) => format!("ROLLUP ({})", list(items)),
        GroupByItem::Cube(items) => format!("CUBE ({})", list(items)),
        GroupByItem::GroupingSets(items) => format!(
            "GROUPING SETS ({})",
            items
                .iter()
                .map(|i| group_item_text(i, &[]))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        GroupByItem::Empty => "()".to_string(),
    };
    restore(&text, masked)
}

fn reference_text(alias: &str, column: &str) -> String {
    if alias.is_empty() {
        expr_to_sql(&Expr::Identifier(Ident::new(column)))
    } else {
        expr_to_sql(&Expr::CompoundIdentifier(vec![
            Ident::new(alias),
            Ident::new(column),
        ]))
    }
}

/// Stands for "the projection at this position" when a set operation branch leaves it unnamed.
const POSITION: &str = "\u{0}#";

/// The output names of a set expression (its left-most `SELECT`), when no `*` hides one; an
/// unnamed projection is named by its position ([`POSITION`]).
fn set_names(body: &SetExpr) -> Option<Vec<String>> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if p.is_star() {
                    None
                } else {
                    Some(p.output_name().unwrap_or_else(|| format!("{POSITION}{i}")))
                }
            })
            .collect(),
        SetExpr::Query(q) => {
            if q.pipes.is_empty() {
                set_names(&q.body)
            } else {
                None
            }
        }
        SetExpr::SetOperation { left, .. } => set_names(left),
        SetExpr::From(_) => None,
    }
}

/// A select that groups, deduplicates or cuts its rows (its aggregation is checked apart).
fn regrains_select(select: &Select, limited: bool) -> bool {
    limited
        || select.group_by.is_some()
        || select.having.is_some()
        || select.distinct
        || select.qualify.is_some()
}

const DATE_PARTS: [&str; 21] = [
    "MICROSECOND",
    "MILLISECOND",
    "NANOSECOND",
    "SECOND",
    "MINUTE",
    "HOUR",
    "DAY",
    "DAYOFWEEK",
    "DAYOFYEAR",
    "WEEK",
    "ISOWEEK",
    "MONTH",
    "QUARTER",
    "YEAR",
    "ISOYEAR",
    "DATE",
    "TIME",
    "DATETIME",
    "DECADE",
    "CENTURY",
    "MILLENNIUM",
];

fn is_keyword_ref(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(i) if DATE_PARTS.contains(&i.value.to_ascii_uppercase().as_str()))
}

/// The column references of an expression at its own query level (not inside subqueries).
fn collect_refs<'q>(e: &'q Expr, out: &mut Vec<&'q Expr>) {
    e.walk_shallow(&mut |node| match node {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            out.push(node);
            false
        }
        Expr::Lambda { .. } => false,
        _ => true,
    });
}

fn is_aggregate_function(f: &kumosql_sql::ast::Function) -> bool {
    let name = f.upper_name();
    let name = name.strip_prefix("SAFE.").unwrap_or(&name);
    crate::lineage::AGGREGATES.contains(&name)
        || ((name.starts_with("HLL_COUNT.") || name.starts_with("KLL_QUANTILES."))
            && (name.contains(".INIT") || name.contains(".MERGE")))
}

/// An aggregate function of this query level: not one inside a window's function or a nested
/// query (an aggregate in a window's `PARTITION BY` or `ORDER BY` counts).
fn aggregates(node: &Expr) -> bool {
    let mut found = false;
    node.walk_shallow(&mut |e| {
        if found {
            return false;
        }
        if let Expr::Function(f) = e {
            if let Some(WindowType::Spec(spec)) = &f.over {
                if spec
                    .partition_by
                    .iter()
                    .chain(spec.order_by.iter().map(|o| &o.expr))
                    .any(aggregates)
                {
                    found = true;
                }
                return false;
            }
            if f.over.is_some() {
                return false;
            }
            if is_aggregate_function(f) {
                found = true;
                return false;
            }
            // COUNT(*) has no expression arguments but is an aggregate
            if f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard)) {
                found = true;
                return false;
            }
        }
        true
    });
    found
}

fn has_window(node: &Expr) -> bool {
    let mut found = false;
    node.walk_shallow(&mut |e| {
        if matches!(e, Expr::Function(f) if f.over.is_some()) {
            found = true;
        }
        !found
    });
    found
}

/// An expression that needs parentheses where a column stood (`a + b` in `x * 2`).
fn compound(node: &Expr) -> bool {
    matches!(
        node,
        Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::InUnnest { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::LikeQuantified { .. }
    )
}

/// Put Dataform's masked `${...}` expressions back into a text.
pub(crate) fn restore(text: &str, masked: &[(String, String)]) -> String {
    crate::lineage_filters::restore(text, masked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_query;

    fn logic(sql: &str, names: &[&str]) -> BTreeMap<String, ColumnLogic> {
        let query = parse_query(sql).unwrap();
        let schema: HashMap<&str, Vec<&str>> = HashMap::from([
            (
                "t",
                vec!["k", "j", "x", "a", "b", "ts", "d", "customer_id", "amount"],
            ),
            ("u", vec!["b"]),
            ("orders", vec!["id", "amount", "cur"]),
            ("fx", vec!["cur", "rate"]),
            ("o", vec!["k", "y"]),
        ]);
        let owner = |t: &TableName| format!("p.d.{}", t.name);
        let columns = |t: &TableName| {
            schema
                .get(t.name.as_str())
                .map(|c| c.iter().map(|s| s.to_string()).collect())
        };
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        model_logic(&query, &names, &owner, &columns, &[])
    }

    fn expr(found: &BTreeMap<String, ColumnLogic>, name: &str) -> Option<String> {
        found[name].expression.clone()
    }

    fn keys(found: &BTreeMap<String, ColumnLogic>, name: &str) -> Option<Vec<String>> {
        found[name].aggregation_keys.clone()
    }

    #[test]
    fn grouping_keys_are_named_by_their_output_column() {
        let found = logic(
            "SELECT DATE(ts) AS day, COUNT(*) AS n FROM t GROUP BY 1",
            &["day", "n"],
        );
        assert_eq!(expr(&found, "day").as_deref(), Some("DATE(ts)"));
        assert_eq!(keys(&found, "n"), Some(vec!["day".to_string()]));
        let found = logic(
            "SELECT customer_id, SUM(amount) AS total FROM t WHERE amount > 0 GROUP BY customer_id",
            &["customer_id", "total"],
        );
        assert_eq!(expr(&found, "total").as_deref(), Some("SUM(amount)"));
        assert_eq!(keys(&found, "total"), Some(vec!["customer_id".to_string()]));
        let found = logic("SELECT SUM(x) AS s FROM t", &["s"]);
        assert_eq!(keys(&found, "s"), Some(vec![]));
        let found = logic(
            "SELECT a, b, SUM(x) AS s FROM t GROUP BY ROLLUP(a, b)",
            &["s"],
        );
        assert_eq!(keys(&found, "s"), Some(vec!["ROLLUP (a, b)".to_string()]));
        let found = logic("SELECT a, SUM(x) AS s FROM t GROUP BY ALL", &["s"]);
        assert_eq!(keys(&found, "s"), Some(vec!["a".to_string()]));
    }

    #[test]
    fn cte_values_are_inlined_unless_regrained_again() {
        let found = logic(
            "WITH agg AS (SELECT k, MAX(x) AS m FROM t GROUP BY k) SELECT k, COALESCE(m, 0) AS m0, SUM(m) OVER () AS w FROM agg",
            &["k", "m0", "w"],
        );
        assert_eq!(expr(&found, "m0").as_deref(), Some("COALESCE(MAX(x), 0)"));
        assert_eq!(keys(&found, "m0"), Some(vec!["k".to_string()]));
        assert_eq!(expr(&found, "w").as_deref(), Some("SUM(agg.m) OVER ()"));
        assert_eq!(found["w"].partition_keys, Some(vec![]));
        assert_eq!(found["w"].steps.len(), 1);
        let step = &found["w"].steps[0];
        assert_eq!(
            (
                step.reference.as_str(),
                step.scope.as_str(),
                step.expression.as_deref()
            ),
            ("agg.m", "agg", Some("MAX(x)"))
        );
        assert_eq!(step.aggregation_keys, Some(vec!["k".to_string()]));
    }

    #[test]
    fn two_tables_keep_their_qualifiers() {
        let found = logic(
            "SELECT o.id, o.amount * f.rate AS usd FROM orders o JOIN fx f ON o.cur = f.cur",
            &["id", "usd"],
        );
        assert_eq!(expr(&found, "id").as_deref(), Some("id"));
        assert_eq!(expr(&found, "usd").as_deref(), Some("o.amount * f.rate"));
        let found = logic(
            "WITH d AS (SELECT k, MAX(x) AS daily_max FROM t GROUP BY k) SELECT o.k, d.daily_max + o.y AS z FROM o JOIN d ON o.k = d.k",
            &["z"],
        );
        assert_eq!(expr(&found, "z").as_deref(), Some("d.daily_max + o.y"));
        assert_eq!(found["z"].steps[0].expression.as_deref(), Some("MAX(x)"));
    }

    #[test]
    fn set_operations_and_windows() {
        let found = logic("SELECT a FROM t UNION ALL SELECT b FROM u", &["a"]);
        assert_eq!(expr(&found, "a"), None);
        let scopes: Vec<&str> = found["a"].steps.iter().map(|s| s.scope.as_str()).collect();
        assert_eq!(scopes, ["main branch 1", "main branch 2"]);
        let found = logic(
            "SELECT a + 1 AS a FROM t UNION ALL SELECT a + 1 FROM t",
            &["a"],
        );
        assert_eq!(expr(&found, "a").as_deref(), Some("a + 1"));
        let found = logic(
            "SELECT x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY d) AS rn FROM t",
            &["x", "rn"],
        );
        assert_eq!(found["rn"].partition_keys, Some(vec!["k".to_string()]));
        assert_eq!(found["x"].partition_keys, None);
    }

    #[test]
    fn a_subquery_grouped_again_is_a_step() {
        let found = logic(
            "SELECT k, SUM(m) AS s FROM (SELECT k, j, MAX(x) AS m FROM t GROUP BY k, j) GROUP BY k",
            &["k", "s"],
        );
        assert_eq!(expr(&found, "s").as_deref(), Some("SUM(m)"));
        assert_eq!(keys(&found, "s"), Some(vec!["k".to_string()]));
        let step = &found["s"].steps[0];
        assert_eq!(step.scope, "subquery");
        assert_eq!(
            step.aggregation_keys,
            Some(vec!["k".to_string(), "j".to_string()])
        );
    }

    #[test]
    fn unknowns_have_no_logic() {
        let found = logic("SELECT a, a AS a FROM t", &["a"]);
        assert!(found.is_empty());
        let found = logic(
            "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
            &["n"],
        );
        assert!(found.is_empty() || found["n"].expression.as_deref() == Some("r.n"));
        let found = logic("SELECT * FROM t", &["a"]);
        assert_eq!(expr(&found, "a").as_deref(), Some("a"));
        let found = logic("FROM t |> SELECT a", &["a"]);
        assert!(found.is_empty());
    }

    #[test]
    fn a_star_gives_the_logic_of_its_one_source() {
        // the dbt shape: a model ends `select * from final`
        let found = logic(
            "WITH agg AS (SELECT k, SUM(CASE WHEN a = 1 THEN x ELSE 0 END) AS s FROM t GROUP BY k), \
             final AS (SELECT agg.k, agg.s FROM agg) SELECT * FROM final",
            &["k", "s"],
        );
        assert_eq!(
            expr(&found, "s").as_deref(),
            Some("SUM(CASE WHEN a = 1 THEN x ELSE 0 END)")
        );
        assert_eq!(keys(&found, "s"), Some(vec!["k".to_string()]));
        assert_eq!(expr(&found, "k").as_deref(), Some("k"));
        // a `*` beside named items
        let found = logic(
            "WITH f AS (SELECT a / 100 AS c, k FROM t) SELECT *, c * 2 AS d FROM f",
            &["c", "k", "d"],
        );
        assert_eq!(expr(&found, "c").as_deref(), Some("a / 100"));
        assert_eq!(expr(&found, "k").as_deref(), Some("k"));
        assert_eq!(expr(&found, "d").as_deref(), Some("(a / 100) * 2"));
        let found = logic("SELECT * EXCEPT (a), x AS a FROM t", &["a", "b"]);
        assert_eq!(expr(&found, "a").as_deref(), Some("x"));
        assert_eq!(expr(&found, "b").as_deref(), Some("b"));
        // `alias.*` names its source in a join
        let found = logic(
            "SELECT o.*, t.a FROM o JOIN t ON o.k = t.k",
            &["k", "y", "a"],
        );
        assert_eq!(expr(&found, "k").as_deref(), Some("k"));
        assert_eq!(expr(&found, "y").as_deref(), Some("y"));
        let found = logic("SELECT o.*, u.* FROM o CROSS JOIN u", &["y", "b"]);
        assert_eq!(expr(&found, "y").as_deref(), Some("y"));
        assert_eq!(expr(&found, "b").as_deref(), Some("b"));
    }

    #[test]
    fn a_star_that_cannot_be_placed_has_no_logic() {
        // an unqualified `*` over two sources, two stars that hold the column
        let found = logic("SELECT * FROM o JOIN t ON o.k = t.k", &["k", "y"]);
        assert!(found.is_empty(), "{found:?}");
        let found = logic("SELECT o.*, t.* FROM o JOIN t ON o.k = t.k", &["k"]);
        assert!(found.is_empty(), "{found:?}");
        // a column the `*` replaces, a struct's fields
        let found = logic("SELECT t.* REPLACE (x + 1 AS x) FROM t", &["x"]);
        assert!(found.is_empty(), "{found:?}");
        let found = logic("SELECT d.* FROM t", &["k"]);
        assert!(found.is_empty(), "{found:?}");
        // a column the `*` drops
        let found = logic("SELECT * EXCEPT (a) FROM t", &["a"]);
        assert!(found.is_empty(), "{found:?}");
    }
}
