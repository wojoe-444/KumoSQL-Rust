//! What `cube-plan` takes from this translator for the Malloy its own planner does not read: a
//! measure as an aggregate over the fact's own columns, which a cube can store, and otherwise a
//! query of the base tables at the output's grain.

use super::*;
use crate::cube_plan::{scalar_over_fact, Agg};

/// The alias a cube's build query reads its fact table as.
const FACT: &str = "f";

/// A structured filter of a cube spec: the path it reads and the condition over that column's SQL.
pub(crate) struct CubeFilter<'a> {
    pub path: Vec<String>,
    pub condition: Box<dyn Fn(&str) -> String + 'a>,
}

/// One measure of one output, to read from the base tables.
pub(crate) struct CubeQuery<'a> {
    pub source: &'a str,
    /// `(path, output column)` of each group-by.
    pub group_by: &'a [(String, String)],
    /// `(output column, Malloy expression)`.
    pub measure: (&'a str, &'a str),
    /// Row filters in Malloy filter syntax.
    pub wheres: &'a [String],
    pub filters: &'a [CubeFilter<'a>],
}

/// One aggregate of a measure, over the fact table's own rows.
pub(crate) struct RolledAtom {
    pub agg: Agg,
    /// The fact column aggregated, when the argument is one and unfiltered.
    pub column: Option<String>,
    /// Otherwise the SQL aggregated, over `f.column`; neither for a count of rows.
    pub expr: Option<String>,
    /// `numerator`, `denominator` or `part`.
    pub role: &'static str,
}

/// A measure as aggregates over the fact and the arithmetic that joins them.
pub(crate) struct Rolled {
    ir: Ir,
    pub atoms: Vec<RolledAtom>,
}

impl Rolled {
    /// The measure is one aggregate and nothing more.
    pub fn single(&self) -> bool {
        matches!(self.ir, Ir::Agg { .. })
    }

    pub fn is_ratio(&self) -> bool {
        matches!(&self.ir, Ir::Bin(op, _, _) if op == "/")
    }

    pub fn is_case(&self) -> bool {
        matches!(self.ir, Ir::Case(..))
    }

    pub fn is_additive(&self) -> bool {
        self.ir.additivity() == Additivity::Additive
    }

    /// The arithmetic over the columns holding the atoms, named in the atoms' order.
    pub fn formula(&self, names: &[String]) -> String {
        fn put(ir: &mut Ir, names: &mut std::slice::Iter<'_, String>) {
            if matches!(ir, Ir::Agg { .. }) {
                *ir = Ir::Lit(names.next().cloned().unwrap_or_default(), None);
                return;
            }
            for kid in ir.kids_mut() {
                put(kid, names);
            }
        }
        let mut ir = self.ir.clone();
        put(&mut ir, &mut names.iter());
        ir.sql()
    }
}

impl Ir {
    fn kids(&self) -> Vec<&Ir> {
        match self {
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => Vec::new(),
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => vec![e],
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => vec![a, b],
            Ir::In(e, items, _) => std::iter::once(&**e).chain(items).collect(),
            Ir::Agg { arg, filter, .. } => arg.iter().chain(filter.iter()).map(|b| &**b).collect(),
            Ir::Func(_, args) => args.iter().collect(),
            Ir::Case(arms, other) => arms
                .iter()
                .flat_map(|(c, v)| [c, v])
                .chain(other.iter().map(|b| &**b))
                .collect(),
            Ir::Time(t) => t.kids(),
        }
    }

    fn kids_mut(&mut self) -> Vec<&mut Ir> {
        match self {
            Ir::Col { .. } | Ir::Lit(..) | Ir::Null => Vec::new(),
            Ir::Neg(e) | Ir::Not(e) | Ir::IsNull(e, _) | Ir::Cast(e, _) => vec![e],
            Ir::Bin(_, a, b) | Ir::Like(a, b, _) => vec![a, b],
            Ir::In(e, items, _) => std::iter::once(&mut **e).chain(items).collect(),
            Ir::Agg { arg, filter, .. } => arg
                .iter_mut()
                .chain(filter.iter_mut())
                .map(|b| &mut **b)
                .collect(),
            Ir::Func(_, args) => args.iter_mut().collect(),
            Ir::Case(arms, other) => arms
                .iter_mut()
                .flat_map(|(c, v)| [c, v])
                .chain(other.iter_mut().map(|b| &mut **b))
                .collect(),
            Ir::Time(t) => t.kids_mut(),
        }
    }

    /// SQL that would only fail when run: `serve` reports it, but a plan must not offer it.
    fn flaw(&self) -> Option<String> {
        match self {
            Ir::Func(name, args) if (name == "NULLIF" || name == "IFNULL") && args.len() != 2 => {
                return Some(format!(
                    "`{}` takes two arguments",
                    name.to_ascii_lowercase()
                ));
            }
            Ir::Agg {
                filter: Some(f), ..
            } if f.is_not_boolean() => {
                return Some("an aggregate is filtered on a value that is not boolean".into());
            }
            _ => {}
        }
        self.kids().into_iter().find_map(Ir::flaw)
    }

    fn is_not_boolean(&self) -> bool {
        match self {
            Ir::Bin(op, a, b) if op == "AND" || op == "OR" => {
                a.is_not_boolean() || b.is_not_boolean()
            }
            Ir::Func(name, _)
                if matches!(
                    name.as_str(),
                    "CONCAT" | "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" | "SUBSTR" | "LENGTH"
                ) =>
            {
                true
            }
            other => other.ty().is_some_and(|t| t != "BOOL"),
        }
    }

    /// The columns read outside every aggregate, `group` expressions aside.
    fn loose_columns(&self, group: &BTreeSet<String>, out: &mut BTreeSet<String>) {
        if matches!(self, Ir::Agg { .. }) || group.contains(&self.sql()) {
            return;
        }
        if matches!(self, Ir::Col { .. }) {
            out.insert(self.sql());
        }
        for kid in self.kids() {
            kid.loose_columns(group, out);
        }
    }

    fn aggregates<'i>(&'i self, role: &'static str, out: &mut Vec<(&'static str, &'i Ir)>) {
        if matches!(self, Ir::Agg { .. }) {
            out.push((role, self));
            return;
        }
        for kid in self.kids() {
            kid.aggregates(role, out);
        }
    }
}

impl Compiler<'_> {
    /// What keeps a compiled output from being an answer a cube spec can give: a column it reads
    /// outside its aggregates and grain, or a plain aggregate over a `join_many` whose rows are
    /// not shown to be repeated once.
    pub(super) fn cube_problems(&mut self, outputs: &[Output]) -> Vec<String> {
        let group: BTreeSet<String> = outputs
            .iter()
            .filter(|o| o.kind == ColumnKind::Dimension)
            .filter_map(|o| o.ir.as_ref().map(Ir::sql))
            .collect();
        let mut problems = Vec::new();
        for o in outputs.iter().filter(|o| o.kind == ColumnKind::Measure) {
            let Some(ir) = &o.ir else { continue };
            if let Some(flaw) = ir.flaw() {
                problems.push(format!("`{}`: {flaw}", o.name));
            }
            let mut loose = BTreeSet::new();
            ir.loose_columns(&group, &mut loose);
            if let Some(column) = loose.first() {
                problems.push(format!(
                    "`{}` reads {column} outside an aggregate and the group-by",
                    o.name
                ));
            }
            let mut aggregates = Vec::new();
            ir.aggregates("part", &mut aggregates);
            for (_, a) in aggregates {
                let Ir::Agg { grain: Some(g), .. } = a else {
                    continue;
                };
                if g.alias == self.base.alias || !self.rows_once(&g.alias) {
                    continue;
                }
                for (alias, link) in self.chain(&g.alias) {
                    if link.kind == "many" && !self.key_joined(&link) {
                        problems.push(format!(
                            "`{}` adds rows of join_many `{alias}`, which is not joined on a declared primary_key, so a row may be counted more than once",
                            o.name
                        ));
                    }
                }
            }
        }
        problems
    }

    /// Whether `link` compares the parent's primary key for equality, so that a joined row has at
    /// most one parent row.
    fn key_joined(&mut self, link: &JoinLink) -> bool {
        let scope = if link.parent == self.base.alias {
            Some(self.base.clone())
        } else {
            self.scopes.get(&link.parent).cloned()
        };
        let Some((scope, key)) = scope.and_then(|s| s.src.primary_key.clone().map(|k| (s, k)))
        else {
            return false;
        };
        let before = self.joins.len();
        let Ok(key) = self.path(&scope, std::slice::from_ref(&key), 0) else {
            return false;
        };
        if self.joins.len() != before {
            return false;
        }
        fn compared(ir: &Ir, key: &str) -> bool {
            match ir {
                Ir::Bin(op, a, b) if op.eq_ignore_ascii_case("and") => {
                    compared(a, key) || compared(b, key)
                }
                Ir::Bin(op, a, b) if op == "=" => a.sql() == key || b.sql() == key,
                _ => false,
            }
        }
        compared(&link.on, &key.sql())
    }
}

/// The `serve` translator over one file and what it imports.
pub(crate) struct CubeTranslator {
    model: Model,
}

impl CubeTranslator {
    pub fn read(file: (String, String), load: ImportLoader<'_>) -> Self {
        let input = ServingInput {
            run_file: file,
            files: Vec::new(),
            load_import: Some(load),
            target: String::new(),
            pipeline: None,
            schema: None,
            target_sql: None,
            target_grain: None,
            options: ServingOptions::default(),
        };
        CubeTranslator {
            model: build_model(&input),
        }
    }

    /// `text`, a measure of `source`, as aggregates over the source's own table.
    pub fn rolled(
        &self,
        schema: Option<&SchemaFile>,
        source: &str,
        text: &str,
    ) -> Result<Rolled, String> {
        let catalog = Catalog {
            schema,
            pipeline: None,
        };
        let src = self
            .model
            .sources
            .get(source)
            .ok_or_else(|| format!("source {source} was not read"))?;
        if src.table.is_none() {
            return Err(format!("the table of source {source} is unknown"));
        }
        if let Some(u) = src.unknown.first() {
            return Err(format!("source {source}: {u}"));
        }
        let mut compiler = Compiler::new(&self.model, &catalog, src.clone());
        compiler.validate_renames(src)?;
        compiler.base.alias = FACT.to_string();
        let base = compiler.base.clone();
        let parsed = lex(text)
            .map_err(|_| "the measure could not be read".to_string())
            .and_then(|t| Parser::whole(&t))?;
        let mut ir = compiler.expr(&base, &parsed, 0)?;
        if !ir.has_agg() {
            return Err("it has no aggregate".into());
        }
        if let Some(flaw) = ir.flaw() {
            return Err(flaw);
        }
        if !compiler.links.is_empty() || !compiler.joins.is_empty() {
            return Err("it reads a joined source".into());
        }
        compiler.settle(&mut ir)?;
        let mut loose = BTreeSet::new();
        ir.loose_columns(&BTreeSet::new(), &mut loose);
        if let Some(column) = loose.first() {
            return Err(format!("it reads {column} outside an aggregate"));
        }
        let mut found = Vec::new();
        match &ir {
            Ir::Bin(op, a, b) if op == "/" => {
                a.aggregates("numerator", &mut found);
                b.aggregates("denominator", &mut found);
            }
            other => other.aggregates("part", &mut found),
        }
        let mut atoms = Vec::new();
        for (role, aggregate) in found {
            atoms.push(atom(role, aggregate)?);
        }
        Ok(Rolled { ir, atoms })
    }

    /// The query giving `query`'s measure at its grain from the base tables, and what it assumes.
    pub fn base_query(
        &self,
        schema: Option<&SchemaFile>,
        query: &CubeQuery<'_>,
    ) -> Result<(String, Vec<String>), String> {
        // each piece is read on its own first, so none can add a clause to the query
        let whole = |text: &str| -> Result<(), String> {
            let tokens = lex(text).map_err(|_| "part of the query could not be read")?;
            Parser::whole(&tokens).map(|_| ())
        };
        let mut body = format!("{} -> {{\n", quote(query.source));
        for (i, (path, _)) in query.group_by.iter().enumerate() {
            whole(path)?;
            body.push_str(&format!("group_by: g{i} is {path}\n"));
        }
        whole(query.measure.1)?;
        body.push_str(&format!("aggregate: m is {}\n", query.measure.1));
        for text in query.wheres {
            let tokens = lex(text).map_err(|_| "a row filter could not be read".to_string())?;
            for item in split_items(&tokens) {
                Parser::whole(&item)?;
            }
            body.push_str(&format!("where: {text}\n"));
        }
        body.push('}');
        let tokens = lex(&body).map_err(|_| "the query could not be read".to_string())?;
        let catalog = Catalog {
            schema,
            pipeline: None,
        };
        let outcome = compile_run_with(&self.model, &catalog, 0, 0, &tokens, Some(query.filters));
        let Some(mut compiled) = outcome.compiled else {
            return Err(outcome
                .report
                .reason
                .unwrap_or_else(|| "the query did not compile".into()));
        };
        let names = query
            .group_by
            .iter()
            .map(|(_, name)| name.as_str())
            .chain(std::iter::once(query.measure.0));
        for (output, name) in compiled.outputs.iter_mut().zip(names) {
            output.0 = name.to_string();
        }
        Ok((
            compiled.sql(None, true),
            outcome.assumptions.into_iter().collect(),
        ))
    }
}

/// One aggregate over the fact's own rows as a cube measure.
fn atom(role: &'static str, aggregate: &Ir) -> Result<RolledAtom, String> {
    let Ir::Agg {
        func,
        distinct,
        arg,
        filter,
        ..
    } = aggregate
    else {
        return Err("not an aggregate".into());
    };
    let agg = match (func, distinct) {
        (AggFn::Count, true) => Agg::CountDistinct,
        (AggFn::Count, false) => Agg::Count,
        (AggFn::Sum, _) => Agg::Sum,
        (AggFn::Avg, _) => Agg::Avg,
        (AggFn::Min, _) => Agg::Min,
        (AggFn::Max, _) => Agg::Max,
    };
    let column = match (arg.as_deref(), filter) {
        (Some(Ir::Col { path, .. }), None) if path.len() == 1 => Some(path[0].clone()),
        _ => None,
    };
    let expr = match (&column, arg, filter) {
        (Some(_), _, _) | (None, None, None) => None,
        (None, arg, Some(filter)) => Some(format!(
            "CASE WHEN {} THEN {} END",
            filter.sql(),
            arg.as_ref().map_or_else(|| "1".to_string(), |a| a.sql())
        )),
        (None, Some(arg), None) => Some(arg.sql()),
    };
    if let Some(e) = &expr {
        if e.contains("CURRENT_TIMESTAMP") {
            return Err("it reads the current time, which a stored cube would freeze".into());
        }
        if !scalar_over_fact(e) {
            return Err("its argument is not SQL a cube column can hold".into());
        }
    }
    Ok(RolledAtom {
        agg,
        column,
        expr,
        role,
    })
}
