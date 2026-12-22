//! Analysis and execution of queries: a `kumosql-sql` tree becomes typed, executable closures.
//!
//! Names are resolved and every expression typed once, before any row is read, the way BigQuery analyses a query;
//! execution then only runs closures. Anything this module does not recognise is `Unsupported` rather than guessed.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use kumosql_sql::{
    Corresponding, Expr, GroupBy, GroupByItem, Ident, Join, JoinConstraint, JoinKind, Limit,
    Literal, NamedWindow, OrderByExpr, PipeOperator, Query, Select, SelectAs, SelectItem, SetExpr,
    SetOpMode, SetOperator, SetQuantifier, TableFactor, TableWithJoins, WildcardOptions,
    WindowSpec,
};

use crate::aggregates::{self, AggSpec};
use crate::ast_util::{self as au, addr};
use crate::database::Database;
use crate::datetime::Zone;
use crate::error::{anal, rt, unsup, EvalFailure};
use crate::runtime::{bool_of, CExpr, CteFrame, Env, Lit, Row, RowsFn, R};
use crate::types::{self as ty, EvalType, Info};
use crate::value::{self as v, group_key, row_key, same_spelling, Key, Value};
use crate::windows::{self, WindowFn};

mod relational;

// ------------------------------------------------------------------------------------------------- scopes

/// A range variable of a FROM clause: a table, subquery, UNNEST or CTE reference.
#[derive(Clone, Debug)]
pub(crate) struct Source {
    pub name: Option<String>,
    /// `(name, slot, type)` of each column.
    pub cols: Vec<(Option<String>, usize, EvalType)>,
    /// Value tables (UNNEST, SELECT AS STRUCT/VALUE): the slot holding the value.
    pub value_slot: Option<usize>,
    pub value_type: Option<EvalType>,
}

impl Source {
    fn columns(name: Option<String>, cols: Vec<(Option<String>, usize, EvalType)>) -> Source {
        Source {
            name,
            cols,
            value_slot: None,
            value_type: None,
        }
    }
}

/// A `SELECT *` column: its name, the slot it reads, the slot's type and the field path into it.
#[derive(Clone, Debug)]
pub(crate) struct StarCol {
    pub name: Option<String>,
    pub slot: usize,
    pub ty: EvalType,
    pub fields: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FromData {
    pub sources: Vec<Source>,
    pub width: usize,
    /// JOIN USING: lowercase name -> (slot, type).
    pub merged: IndexMap<String, (usize, EvalType)>,
    pub star: Option<Vec<StarCol>>,
    /// Range variable names a pipe operator hid: reading one is declined.
    pub blocked: Vec<String>,
}

impl FromData {
    pub fn star(&self) -> Vec<StarCol> {
        if let Some(s) = &self.star {
            return s.clone();
        }
        self.sources.iter().flat_map(source_star).collect()
    }
}

pub(crate) fn source_star(s: &Source) -> Vec<StarCol> {
    if let (Some(slot), Some(t)) = (s.value_slot, &s.value_type) {
        if let EvalType::Struct(fields) = t {
            return fields
                .iter()
                .enumerate()
                .map(|(i, (n, _))| StarCol {
                    name: n.clone(),
                    slot,
                    ty: t.clone(),
                    fields: vec![i],
                })
                .collect();
        }
        let mut out = vec![StarCol {
            name: s.name.clone(),
            slot,
            ty: t.clone(),
            fields: vec![],
        }];
        out.extend(s.cols.iter().map(|(n, slot, t)| StarCol {
            name: n.clone(),
            slot: *slot,
            ty: t.clone(),
            fields: vec![],
        }));
        return out;
    }
    s.cols
        .iter()
        .map(|(n, slot, t)| StarCol {
            name: n.clone(),
            slot: *slot,
            ty: t.clone(),
            fields: vec![],
        })
        .collect()
}

pub(crate) struct GroupData {
    pub base: Rc<Scope>,
    /// `(signature, slot, type)` of each grouping item.
    pub items: Vec<(Sig, usize, EvalType)>,
}

pub(crate) enum ScopeKind {
    Empty,
    From(FromData),
    Group(GroupData),
}

pub(crate) struct Scope {
    pub id: usize,
    pub kind: ScopeKind,
    pub parent: Option<Rc<Scope>>,
}

impl Scope {
    pub fn as_from(&self) -> Option<&FromData> {
        match &self.kind {
            ScopeKind::From(d) => Some(d),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Ref {
    pub slot: usize,
    pub ty: EvalType,
    pub fields: Vec<usize>,
    pub consumed: usize,
    pub row_slots: Option<Vec<usize>>,
}

impl Ref {
    fn col(slot: usize, ty: EvalType) -> Ref {
        Ref {
            slot,
            ty,
            fields: vec![],
            consumed: 1,
            row_slots: None,
        }
    }
}

/// A structural key of an expression, for matching expressions against GROUP BY items.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Sig {
    Col {
        scope: usize,
        slot: usize,
        fields: Vec<usize>,
    },
    Outer {
        depth: usize,
        scope: usize,
        slot: usize,
        fields: Vec<usize>,
    },
    Row {
        depth: usize,
        scope: usize,
        slots: Vec<usize>,
    },
    Unresolved(Vec<String>),
    Unique(usize),
    Node(String, Vec<Sig>),
}

impl Sig {
    fn is_unresolved(&self) -> bool {
        matches!(self, Sig::Unresolved(_))
    }
}

// ------------------------------------------------------------------------------------------------- compile context

pub(crate) struct GroupInfo {
    pub base: Rc<Scope>,
    pub by_sig: HashMap<Sig, CExpr>,
    pub always: HashSet<Sig>,
    pub by_node: HashMap<usize, CExpr>,
    /// GROUPING(): the item signatures and the slot of the active-set mask.
    pub signatures: Vec<Sig>,
    pub mask_slot: usize,
}

#[derive(Clone)]
pub(crate) struct Cx {
    pub scope: Rc<Scope>,
    pub replace: Rc<RefCell<HashMap<usize, CExpr>>>,
    pub group: Option<Rc<GroupInfo>>,
    /// Why aggregates are not allowed here (`None`: allowed through `replace`).
    pub no_agg: Option<String>,
    pub in_agg: bool,
    pub windows: Rc<IndexMap<String, WindowSpec>>,
}

impl Cx {
    pub fn new(scope: Rc<Scope>) -> Cx {
        Cx {
            scope,
            replace: Rc::new(RefCell::new(HashMap::new())),
            group: None,
            no_agg: Some("this clause".into()),
            in_agg: false,
            windows: Rc::new(IndexMap::new()),
        }
    }

    pub fn clause(scope: Rc<Scope>, clause: &str) -> Cx {
        let mut cx = Cx::new(scope);
        cx.no_agg = Some(clause.into());
        cx
    }

    pub fn with_scope(&self, scope: Rc<Scope>) -> Cx {
        let mut cx = self.clone();
        cx.scope = scope;
        cx
    }
}

// ------------------------------------------------------------------------------------------------- plans

/// A compiled query: output columns and a function of the outer env returning its rows.
#[derive(Clone)]
pub(crate) struct Plan {
    pub columns: Vec<(Option<String>, EvalType)>,
    pub run: RowsFn,
    pub ordered: bool,
    pub value_table: bool,
    /// The SELECT-list expressions (literal and NULL columns keep their literal-ness in set operations).
    pub col_exprs: Option<Vec<CExpr>>,
}

impl Plan {
    fn new(columns: Vec<(Option<String>, EvalType)>, run: RowsFn) -> Plan {
        Plan {
            columns,
            run,
            ordered: false,
            value_table: false,
            col_exprs: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct CteEntry {
    pub id: usize,
    pub columns: Vec<(Option<String>, EvalType)>,
    pub value_table: bool,
}

/// A FROM item's rows, given the row of the items to its left (only a correlated UNNEST reads it).
pub(crate) type ItemRun = Rc<dyn Fn(&Env, &[Value]) -> R<Vec<Row>>>;

pub(crate) struct Item {
    pub sources: Vec<Source>,
    pub width: usize,
    pub run: ItemRun,
    pub star: Option<Vec<StarCol>>,
    pub correlated: bool,
}

/// The parts of a SELECT, borrowed from a `Select` or built for a pipe operator.
pub(crate) struct SelectParts<'q> {
    pub distinct: bool,
    pub select_as: Option<SelectAs>,
    pub projection: &'q [SelectItem],
    pub where_clause: Option<&'q Expr>,
    pub group_by: Option<&'q GroupBy>,
    pub having: Option<&'q Expr>,
    pub qualify: Option<&'q Expr>,
    pub windows: &'q [NamedWindow],
    pub order_by: &'q [OrderByExpr],
    pub limit: Option<&'q Limit>,
    /// Aggregates are an error here (pipe SELECT and EXTEND).
    pub no_aggregates: Option<&'static str>,
}

/// One SELECT-list item: its output name, and either its expression or the star column it reads.
struct SelItem<'q> {
    name: Option<String>,
    node: Option<&'q Expr>,
    star: Option<StarCol>,
}

enum GroupNode<'q> {
    Expr(&'q Expr),
    Star(StarCol),
}

enum OrderTarget {
    Position(usize),
    Expr(Box<Expr>),
}

// ------------------------------------------------------------------------------------------------- the compiler

pub(crate) struct Compiler<'d> {
    pub db: &'d Database,
    pub zone: Zone,
    pub params: &'d IndexMap<String, (EvalType, Value)>,
    pub ctes: RefCell<Rc<IndexMap<String, CteEntry>>>,
    ids: Cell<usize>,
}

impl<'d> Compiler<'d> {
    pub fn new(
        db: &'d Database,
        zone: Zone,
        params: &'d IndexMap<String, (EvalType, Value)>,
    ) -> Compiler<'d> {
        Compiler {
            db,
            zone,
            params,
            ctes: RefCell::new(Rc::new(IndexMap::new())),
            ids: Cell::new(1),
        }
    }

    pub fn next_id(&self) -> usize {
        let id = self.ids.get();
        self.ids.set(id + 1);
        id
    }

    pub fn scope(&self, kind: ScopeKind, parent: Option<Rc<Scope>>) -> Rc<Scope> {
        Rc::new(Scope {
            id: self.next_id(),
            kind,
            parent,
        })
    }

    pub fn empty_scope(&self, parent: Option<Rc<Scope>>) -> Rc<Scope> {
        self.scope(ScopeKind::Empty, parent)
    }

    pub fn new_from_scope(&self, data: FromData, parent: Option<Rc<Scope>>) -> Rc<Scope> {
        self.scope(ScopeKind::From(data), parent)
    }

    // --- names ---------------------------------------------------------------------------------------------

    fn lookup_from(&self, d: &FromData, parts: &[String]) -> R<Option<Ref>> {
        let first = parts[0].to_lowercase();
        let mut hits: Vec<Ref> = Vec::new();
        if let Some((slot, t)) = d.merged.get(&first) {
            hits.push(Ref::col(*slot, t.clone()));
        } else {
            for s in &d.sources {
                for (name, slot, t) in &s.cols {
                    if name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&first))
                    {
                        hits.push(Ref::col(*slot, t.clone()));
                    }
                }
                if let (Some(vs), Some(vt @ EvalType::Struct(_))) = (s.value_slot, &s.value_type) {
                    if let Some(i) = vt.field_index(&first)? {
                        hits.push(Ref {
                            slot: vs,
                            ty: vt.clone(),
                            fields: vec![i],
                            consumed: 1,
                            row_slots: None,
                        });
                    }
                }
            }
        }
        let aliases: Vec<&Source> = d
            .sources
            .iter()
            .filter(|s| {
                s.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&first))
            })
            .collect();
        if !hits.is_empty() && !aliases.is_empty() {
            if parts.len() == 1 && aliases.len() == 1 && aliases[0].value_slot.is_some() {
                hits.clear();
            } else {
                return Err(unsup(format!(
                    "{} names both a column and a range variable",
                    parts[0]
                )));
            }
        }
        if hits.len() > 1 {
            return Err(anal(format!("Column name {} is ambiguous", parts[0])));
        }
        if let Some(h) = hits.pop() {
            return Ok(Some(h));
        }
        if aliases.len() > 1 {
            return Err(anal(format!("Range variable {} is ambiguous", parts[0])));
        }
        let Some(source) = aliases.first() else {
            if d.blocked.contains(&first) {
                return Err(unsup(format!(
                    "{} after a pipe operator that changes its range variable",
                    parts[0]
                )));
            }
            return Ok(None);
        };
        if let (Some(vs), Some(vt)) = (source.value_slot, &source.value_type) {
            return Ok(Some(Ref::col(vs, vt.clone())));
        }
        if parts.len() == 1 {
            let fields: Vec<(Option<String>, EvalType)> = source
                .cols
                .iter()
                .map(|(n, _, t)| (n.clone(), t.clone()))
                .collect();
            return Ok(Some(Ref {
                slot: usize::MAX,
                ty: EvalType::Struct(fields),
                fields: vec![],
                consumed: 1,
                row_slots: Some(source.cols.iter().map(|(_, s, _)| *s).collect()),
            }));
        }
        let second = &parts[1];
        let found: Vec<&(Option<String>, usize, EvalType)> = source
            .cols
            .iter()
            .filter(|(n, _, _)| n.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(second)))
            .collect();
        if found.len() > 1 {
            return Err(anal(format!(
                "Column name {} is ambiguous in {}",
                parts[1], parts[0]
            )));
        }
        let Some((_, slot, t)) = found.first() else {
            return Err(anal(format!(
                "Name {} not found inside {}",
                parts[1], parts[0]
            )));
        };
        Ok(Some(Ref {
            slot: *slot,
            ty: t.clone(),
            fields: vec![],
            consumed: 2,
            row_slots: None,
        }))
    }

    pub(crate) fn lookup(&self, scope: &Scope, parts: &[String]) -> R<Option<Ref>> {
        match &scope.kind {
            ScopeKind::Empty => Ok(None),
            ScopeKind::From(d) => self.lookup_from(d, parts),
            ScopeKind::Group(g) => {
                let Some(r) = self.lookup(&g.base, parts)? else {
                    return Ok(None);
                };
                if r.row_slots.is_some() {
                    return Err(unsup("a whole table row after GROUP BY"));
                }
                let mut fields = r.fields.clone();
                let mut t = r.ty.clone();
                for i in &r.fields {
                    t = t.fields()[*i].1.clone();
                }
                for name in &parts[r.consumed..] {
                    if !t.is_struct() {
                        break;
                    }
                    let Some(i) = t.field_index(name)? else { break };
                    fields.push(i);
                    t = t.fields()[i].1.clone();
                }
                let consumed = r.consumed + (fields.len() - r.fields.len());
                let mut best: Option<(&Vec<usize>, usize, &EvalType)> = None;
                for (sig, slot, item_type) in &g.items {
                    if let Sig::Col {
                        scope: s,
                        slot: col,
                        fields: prefix,
                    } = sig
                    {
                        if *s == g.base.id
                            && *col == r.slot
                            && fields.len() >= prefix.len()
                            && fields[..prefix.len()] == prefix[..]
                            && best.is_none_or(|(p, _, _)| prefix.len() > p.len())
                        {
                            best = Some((prefix, *slot, item_type));
                        }
                    }
                }
                let Some((prefix, slot, item_type)) = best else {
                    return Err(anal(format!(
                        "{} is neither grouped nor aggregated",
                        parts.join(".")
                    )));
                };
                // the remaining fields are applied on the key's value (whose type is the item's own)
                Ok(Some(Ref {
                    slot,
                    ty: item_type.clone(),
                    fields: fields[prefix.len()..].to_vec(),
                    consumed,
                    row_slots: None,
                }))
            }
        }
    }

    pub(crate) fn resolve(&self, parts: &[String], scope: &Rc<Scope>) -> R<Option<CExpr>> {
        let mut depth = 0;
        let mut current = Some(scope.clone());
        while let Some(s) = current {
            if let Some(r) = self.lookup(&s, parts)? {
                return self.ref_expr(r, depth, parts).map(Some);
            }
            current = s.parent.clone();
            depth += 1;
        }
        Ok(None)
    }

    fn ref_expr(&self, r: Ref, depth: usize, parts: &[String]) -> R<CExpr> {
        if r.ty.foreign() {
            return Err(unsup(format!(
                "column of a type this evaluator does not compute with: {}",
                r.ty
            )));
        }
        let mut e = if let Some(slots) = r.row_slots.clone() {
            let names: Vec<Option<String>> = r.ty.fields().iter().map(|(n, _)| n.clone()).collect();
            CExpr::from_fn(r.ty.clone(), move |env| {
                let row = env.up(depth).row;
                let mut out = Vec::with_capacity(slots.len());
                for (n, s) in names.iter().zip(&slots) {
                    out.push((
                        n.clone(),
                        row.get(*s)
                            .cloned()
                            .ok_or_else(|| unsup("internal: slot"))?,
                    ));
                }
                Ok(Value::Struct(out))
            })
        } else {
            let slot = r.slot;
            CExpr::from_fn(r.ty.clone(), move |env| {
                env.up(depth)
                    .row
                    .get(slot)
                    .cloned()
                    .ok_or_else(|| unsup("internal: slot out of range"))
            })
        };
        for i in &r.fields {
            e = field_expr(&e, *i);
        }
        for name in &parts[r.consumed..] {
            e = self.field_access(&e, name)?;
        }
        Ok(e)
    }

    pub(crate) fn field_access(&self, value: &CExpr, name: &str) -> R<CExpr> {
        match &value.ty {
            EvalType::Struct(_) => {
                let Some(i) = value.ty.field_index(name)? else {
                    return Err(anal(format!(
                        "Field name {name} does not exist in {}",
                        value.ty
                    )));
                };
                Ok(field_expr(value, i))
            }
            EvalType::Array(_) => Err(unsup("field access through an array")),
            EvalType::Json => Err(unsup("JSON field access")),
            other => Err(anal(format!(
                "Cannot access field {name} on a value with type {other}"
            ))),
        }
    }

    // --- signatures ----------------------------------------------------------------------------------------

    pub(crate) fn signature(&self, e: &Expr, scope: &Rc<Scope>) -> Sig {
        if let Some(parts) = au::path_parts(e) {
            let lowered: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
            let mut depth = 0;
            let mut current = Some(scope.clone());
            while let Some(s) = current {
                match self.lookup(&s, &parts) {
                    Err(_) => return Sig::Unresolved(lowered),
                    Ok(Some(r)) => {
                        let mut fields = r.fields.clone();
                        let mut t = r.ty.clone();
                        for i in &r.fields {
                            t = t.fields()[*i].1.clone();
                        }
                        for name in &parts[r.consumed..] {
                            let Ok(Some(i)) = t.field_index(name) else {
                                return Sig::Unresolved(lowered);
                            };
                            if !t.is_struct() {
                                return Sig::Unresolved(lowered);
                            }
                            fields.push(i);
                            t = t.fields()[i].1.clone();
                        }
                        if let Some(slots) = r.row_slots {
                            return Sig::Row {
                                depth,
                                scope: s.id,
                                slots,
                            };
                        }
                        if depth == 0 && matches!(s.kind, ScopeKind::From(_)) {
                            return Sig::Col {
                                scope: s.id,
                                slot: r.slot,
                                fields,
                            };
                        }
                        return Sig::Outer {
                            depth,
                            scope: s.id,
                            slot: r.slot,
                            fields,
                        };
                    }
                    Ok(None) => {}
                }
                current = s.parent.clone();
                depth += 1;
            }
            return Sig::Unresolved(lowered);
        }
        if let Expr::Nested(inner) = e {
            return self.signature(inner, scope);
        }
        if au::has_query(e) || au::is_volatile(e) {
            return Sig::Unique(addr(e));
        }
        let kids: Vec<Sig> = e
            .children()
            .into_iter()
            .map(|c| self.signature(c, scope))
            .collect();
        Sig::Node(shallow(e), kids)
    }

    // --- coercion ------------------------------------------------------------------------------------------

    pub(crate) fn coerce(&self, value: &CExpr, target: &EvalType, what: &str) -> R<CExpr> {
        if value.ty == *target {
            return Ok(value.clone());
        }
        if value.lit == Lit::Null {
            let mut out = value.clone();
            out.ty = target.clone();
            return Ok(out);
        }
        if value.lit == Lit::Literal {
            if let (Some(Value::Array(items)), EvalType::Array(_), EvalType::Array(_)) =
                (&value.value, &value.ty, target)
            {
                if items.is_empty() {
                    return Ok(CExpr::constant(target.clone(), Value::Array(vec![])));
                }
            }
            if let Some(v) = value.value.as_ref().filter(|v| !v.is_null()) {
                if value.ty == EvalType::Float64 && *target == EvalType::BigNumeric {
                    let converted = match &value.exact {
                        Some(text) => text
                            .parse::<crate::numeric::BigNumeric>()
                            .map(Value::BigNumeric)
                            .map_err(|_| {
                                unsup("FLOAT64 literal that does not convert to BIGNUMERIC")
                            }),
                        None => v::cast(v, target, self.zone).map_err(|_| {
                            unsup("FLOAT64 literal that does not convert to BIGNUMERIC")
                        }),
                    }?;
                    return Ok(CExpr::constant(target.clone(), converted));
                }
                if value.ty == EvalType::Float64 && *target == EvalType::Numeric {
                    let converted = match &value.exact {
                        Some(text) => v::parse_scaled(text)
                            .and_then(|s| v::num_check(s).ok())
                            .ok_or_else(|| {
                                unsup("FLOAT64 literal that does not convert to NUMERIC")
                            })
                            .and_then(v::num_value),
                        None => v::cast(v, target, self.zone)
                            .map_err(|_| unsup("FLOAT64 literal that does not convert to NUMERIC")),
                    }?;
                    return Ok(CExpr::constant(target.clone(), converted));
                }
                let string_to = value.ty == EvalType::String
                    && matches!(
                        target,
                        EvalType::Date
                            | EvalType::Datetime
                            | EvalType::Time
                            | EvalType::Timestamp
                            | EvalType::Bytes
                    );
                if string_to || ty::implicitly_coercible(&value.ty, target) {
                    if value.ty == EvalType::String && *target == EvalType::Bytes {
                        return Err(anal("STRING literal does not coerce to BYTES in BigQuery"));
                    }
                    let converted = v::cast(v, target, self.zone).map_err(|e| match e {
                        EvalFailure::RuntimeError(m) => anal(format!(
                            "Could not cast literal to {target}: {}",
                            crate::error::runtime_text(&m)
                        )),
                        other => other,
                    })?;
                    return Ok(CExpr::constant(
                        target.clone(),
                        v::rename_struct(converted, target),
                    ));
                }
            }
        }
        if let (Some(_), EvalType::Struct(_)) = (&value.sub, &value.ty) {
            let info = value.info();
            if ty::coercible_with_info(&value.ty, target, &info) {
                let conv = struct_converter(&value.ty, target, &info);
                let f = value.f.clone();
                return Ok(CExpr::from_fn(target.clone(), move |env| {
                    let x = f(env)?;
                    if x.is_null() {
                        return Ok(Value::Null);
                    }
                    conv(x, env.ctx.zone)
                }));
            }
        }
        if !ty::implicitly_coercible(&value.ty, target) {
            let what = if what.is_empty() { "Value" } else { what };
            return Err(anal(format!(
                "{what} of type {} does not coerce to {target}",
                value.ty
            )));
        }
        let f = value.f.clone();
        let t = target.clone();
        let mut out = CExpr::from_fn(target.clone(), move |env| {
            let x = f(env)?;
            if x.is_null() {
                return Ok(Value::Null);
            }
            v::cast(&x, &t, env.ctx.zone)
        });
        if value.lit == Lit::Literal && value.value.as_ref().is_some_and(Value::is_null) {
            out.lit = Lit::Literal;
            out.value = Some(Value::Null);
        }
        Ok(out)
    }

    pub(crate) fn unify(&self, values: &[CExpr], what: &str) -> R<(EvalType, Vec<CExpr>)> {
        let pairs: Vec<(EvalType, Info)> =
            values.iter().map(|v| (v.ty.clone(), v.info())).collect();
        let target = ty::supertype(&pairs)?;
        let coerced = values
            .iter()
            .map(|v| self.coerce(v, &target, what))
            .collect::<R<Vec<_>>>()?;
        Ok((target, coerced))
    }

    pub(crate) fn as_bool(&self, value: CExpr, clause: &str) -> R<CExpr> {
        if value.lit == Lit::Null {
            let mut out = value;
            out.ty = EvalType::Bool;
            return Ok(out);
        }
        if value.ty != EvalType::Bool {
            return Err(anal(format!(
                "{clause} clause should return type BOOL, but returns {}",
                value.ty
            )));
        }
        Ok(value)
    }

    // --- queries -------------------------------------------------------------------------------------------

    pub(crate) fn query(&self, q: &Query, scope: &Rc<Scope>) -> R<Plan> {
        let saved = self.ctes.borrow().clone();
        let result = self.query_inner(q, scope);
        *self.ctes.borrow_mut() = saved;
        result
    }

    fn query_inner(&self, q: &Query, scope: &Rc<Scope>) -> R<Plan> {
        let entries = match &q.with {
            Some(with) => self.with(with, scope)?,
            None => Vec::new(),
        };
        let mut plan = match &q.body {
            SetExpr::Select(s)
                if q.pipes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() =>
            {
                self.select(s, &q.order_by, q.limit.as_ref(), scope)?
            }
            SetExpr::Select(s) => self.select(s, &[], None, scope)?,
            SetExpr::From(items) => {
                let rel = self.pipe_start(items, scope)?;
                let rel = if q.order_by.is_empty() && q.limit.is_none() {
                    rel
                } else {
                    self.pipe_order_limit(rel, &q.order_by, q.limit.as_ref(), scope)?
                };
                let rel = self.pipes(rel, &q.pipes, scope)?;
                let plan = self.rel_plan(rel)?;
                return Ok(self.wrap_with(entries, plan));
            }
            body => {
                let p = self.set_expr(body, scope)?;
                self.order_limit(p, &q.order_by, q.limit.as_ref(), scope)?
            }
        };
        if !q.pipes.is_empty() {
            if plan.value_table {
                return Err(unsup("pipe operators after a value table"));
            }
            let rel = self.plan_rel(plan);
            let rel = self.pipes(rel, &q.pipes, scope)?;
            plan = self.rel_plan(rel)?;
        }
        Ok(self.wrap_with(entries, plan))
    }

    fn set_expr(&self, body: &SetExpr, scope: &Rc<Scope>) -> R<Plan> {
        match body {
            SetExpr::Select(s) => self.select(s, &[], None, scope),
            SetExpr::Query(q) => self.query(q, scope),
            SetExpr::SetOperation { .. } => self.set_operation(body, scope),
            SetExpr::From(_) => Err(unsup("pipe FROM as a set operand")),
        }
    }

    // WITH: CTE plans are compiled in order; at run time each is computed once per activation of the query.

    fn with(&self, with: &kumosql_sql::With, scope: &Rc<Scope>) -> R<Vec<(usize, Plan)>> {
        let mut ctes = (*self.ctes.borrow().clone()).clone();
        let mut entries: Vec<(usize, Plan)> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let order: Vec<usize> = if with.recursive {
            dependency_order(&with.ctes)?
        } else {
            (0..with.ctes.len()).collect()
        };
        for index in order {
            let cte = &with.ctes[index];
            let name = cte.name.value.to_lowercase();
            if names.contains(&name) {
                return Err(anal(format!(
                    "Duplicate alias {} for WITH subquery",
                    cte.name.value
                )));
            }
            names.push(name.clone());
            let id = self.next_id();
            *self.ctes.borrow_mut() = Rc::new(ctes.clone());
            let plan = if with.recursive && au::references_table(&cte.query, &name) {
                self.recursive_cte(&cte.query, &name, id, scope, &ctes)?
            } else {
                self.query(&cte.query, scope)?
            };
            ctes.insert(
                name,
                CteEntry {
                    id,
                    columns: plan.columns.clone(),
                    value_table: plan.value_table,
                },
            );
            entries.push((id, plan));
        }
        *self.ctes.borrow_mut() = Rc::new(ctes);
        Ok(entries)
    }

    fn wrap_with(&self, entries: Vec<(usize, Plan)>, plan: Plan) -> Plan {
        if entries.is_empty() {
            return plan;
        }
        let body = plan.run.clone();
        let entries = Rc::new(entries);
        let run: RowsFn = Rc::new(move |env| run_ctes(&entries, 0, env, &body));
        Plan { run, ..plan }
    }

    fn recursive_cte(
        &self,
        q: &Query,
        name: &str,
        id: usize,
        scope: &Rc<Scope>,
        ctes: &IndexMap<String, CteEntry>,
    ) -> R<Plan> {
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            quantifier,
            mode: None,
            corresponding: None,
            left,
            right,
        } = &q.body
        else {
            return Err(unsup("recursive CTE that is not base UNION recursive"));
        };
        if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
            return Err(unsup("recursive CTE with WITH, ORDER BY, LIMIT or pipes"));
        }
        let distinct = match quantifier {
            SetQuantifier::All => false,
            SetQuantifier::Distinct => true,
            SetQuantifier::None => return Err(anal("Set operation needs ALL or DISTINCT")),
        };
        if set_references(left, name) {
            return Err(anal(
                "The base term of a recursive query must not reference it",
            ));
        }
        *self.ctes.borrow_mut() = Rc::new(ctes.clone());
        let base = self.set_expr(left, scope)?;
        let mut temp = ctes.clone();
        temp.insert(
            name.to_string(),
            CteEntry {
                id,
                columns: base.columns.clone(),
                value_table: base.value_table,
            },
        );
        *self.ctes.borrow_mut() = Rc::new(temp);
        let step = self.set_expr(right, scope)?;
        *self.ctes.borrow_mut() = Rc::new(ctes.clone());
        if step.columns.len() != base.columns.len() {
            return Err(anal(
                "Recursive query branches have different numbers of columns",
            ));
        }
        let mut types = Vec::new();
        for ((_, a), (_, b)) in base.columns.iter().zip(&step.columns) {
            if a != b && !ty::implicitly_coercible(b, a) {
                return Err(unsup("recursive CTE whose terms have different types"));
            }
            types.push(a.clone());
        }
        let converters: Vec<Option<EvalType>> = step
            .columns
            .iter()
            .zip(&types)
            .map(|((_, s), t)| if s == t { None } else { Some(t.clone()) })
            .collect();
        let (base_run, step_run) = (base.run.clone(), step.run.clone());
        let run: RowsFn = Rc::new(move |env| {
            let mut seen: HashSet<Vec<Key>> = HashSet::new();
            let mut rows = base_run(env)?;
            if distinct {
                rows.retain(|r| seen.insert(row_key(r)));
            }
            let mut result = rows.clone();
            let mut working = rows;
            let mut iterations = 0;
            let mut first = true;
            while !working.is_empty() || first {
                first = false;
                iterations += 1;
                if iterations > env.ctx.max_recursion {
                    return Err(rt(
                        "Recursive query exceeded the maximum number of iterations",
                    ));
                }
                let frame = CteFrame {
                    id,
                    rows: Rc::new(std::mem::take(&mut working)),
                    parent: env.ctes,
                };
                let inner = Env {
                    row: env.row,
                    outer: env.outer,
                    ctx: env.ctx,
                    ctes: Some(&frame),
                };
                let mut produced = Vec::new();
                for r in step_run(&inner)? {
                    produced.push(convert_row(&converters, r, env.ctx.zone)?);
                }
                if distinct {
                    produced.retain(|r| seen.insert(row_key(r)));
                }
                result.extend(produced.iter().cloned());
                working = produced;
                if result.len() > 1_000_000 {
                    return Err(unsup("recursive query too large"));
                }
            }
            Ok(result)
        });
        let columns = base
            .columns
            .iter()
            .map(|(n, _)| n.clone())
            .zip(types)
            .collect();
        Ok(Plan::new(columns, run))
    }

    // --- ORDER BY / LIMIT on a query (set operation or parenthesized query) ----------------------------------

    fn order_limit(
        &self,
        plan: Plan,
        order_by: &[OrderByExpr],
        limit: Option<&Limit>,
        scope: &Rc<Scope>,
    ) -> R<Plan> {
        if order_by.is_empty() && limit.is_none() {
            return Ok(plan);
        }
        let mut keys: Vec<(CExpr, bool, bool)> = Vec::new();
        if !order_by.is_empty() {
            let out_scope = self.new_from_scope(
                FromData {
                    sources: vec![Source::columns(
                        None,
                        plan.columns
                            .iter()
                            .enumerate()
                            .map(|(i, (n, t))| (n.clone(), i, t.clone()))
                            .collect(),
                    )],
                    width: plan.columns.len(),
                    ..Default::default()
                },
                Some(scope.clone()),
            );
            let cx = Cx::new(out_scope);
            for item in order_by {
                keys.push(self.order_key(item, &cx, &plan.columns)?);
            }
        }
        let limit_fn = self.limit(limit)?;
        let inner = plan.run.clone();
        let has_keys = !keys.is_empty();
        let spec: Vec<(bool, bool)> = keys.iter().map(|(_, d, n)| (*d, *n)).collect();
        let key_fns: Vec<CExpr> = keys.into_iter().map(|(k, _, _)| k).collect();
        let run: RowsFn = Rc::new(move |env| {
            let rows = inner(env)?;
            if has_keys {
                let mut extended = Vec::with_capacity(rows.len());
                for row in rows {
                    let ks = {
                        let e = env.child(&row);
                        key_fns.iter().map(|k| k.eval(&e)).collect::<R<Vec<_>>>()?
                    };
                    extended.push((row, ks));
                }
                let sorted = sort_items(extended, &spec)?;
                let (rows, ks): (Vec<Row>, Vec<Vec<Value>>) = sorted.into_iter().unzip();
                return match &limit_fn {
                    Some(l) => l.apply(rows, env, Some(&ks)),
                    None => Ok(rows),
                };
            }
            match &limit_fn {
                Some(l) => l.apply(rows, env, None),
                None => Ok(rows),
            }
        });
        Ok(Plan {
            run,
            ordered: has_keys,
            ..plan
        })
    }

    fn order_key(
        &self,
        item: &OrderByExpr,
        cx: &Cx,
        columns: &[(Option<String>, EvalType)],
    ) -> R<(CExpr, bool, bool)> {
        if item.collate.is_some() {
            return Err(unsup("ORDER BY ... COLLATE"));
        }
        let desc = item.asc == Some(false);
        let nulls_first = item.nulls_first.unwrap_or(!desc);
        let key = if let Expr::Literal(Literal::Int(text)) = &item.expr {
            let position: usize = text
                .parse()
                .map_err(|_| unsup("ORDER BY a numeric literal that is not an integer"))?;
            if position < 1 || position > columns.len() {
                return Err(anal(format!(
                    "ORDER BY column number exceeds input table column count: {position}"
                )));
            }
            let p = position - 1;
            CExpr::from_fn(columns[p].1.clone(), move |env| Ok(env.row[p].clone()))
        } else if let Expr::Literal(Literal::Float(_)) = &item.expr {
            return Err(unsup("ORDER BY a numeric literal that is not an integer"));
        } else {
            self.expr(&item.expr, cx)?
        };
        if !key.ty.comparable() {
            return Err(anal(format!(
                "ORDER BY does not support expressions of type {}",
                key.ty
            )));
        }
        Ok((key, desc, nulls_first))
    }

    pub(crate) fn limit(&self, limit: Option<&Limit>) -> R<Option<LimitFn>> {
        let Some(limit) = limit else { return Ok(None) };
        let count = self.constant_int(&limit.count, "LIMIT")?;
        let skip = match &limit.offset {
            Some(o) => self.constant_int(o, "OFFSET")?,
            None => 0,
        };
        Ok(Some(LimitFn {
            count: Some(count as usize),
            skip: skip as usize,
        }))
    }

    pub(crate) fn constant_int(&self, e: &Expr, what: &str) -> R<i64> {
        let value = self.expr(e, &Cx::new(self.empty_scope(None)))?;
        if value.lit == Lit::None {
            if matches!(e, Expr::Cast { .. }) {
                return Err(unsup(format!("{what} expression")));
            }
            return Err(anal(format!(
                "{what} expects an integer literal or parameter"
            )));
        }
        if value.ty != EvalType::Int64 && value.lit != Lit::Null {
            return Err(anal(format!("{what} expects an integer")));
        }
        match value.value {
            Some(Value::Int64(n)) if n >= 0 => Ok(n),
            Some(Value::Int64(_)) => Err(anal(format!("{what} expects a non-negative integer"))),
            _ => Err(anal(format!("{what} must not be NULL"))),
        }
    }

    // --- set operations ------------------------------------------------------------------------------------

    fn set_operation(&self, node: &SetExpr, scope: &Rc<Scope>) -> R<Plan> {
        let SetExpr::SetOperation {
            op,
            quantifier,
            mode,
            corresponding,
            left,
            right,
        } = node
        else {
            unreachable!()
        };
        // a chain `a UNION ALL b UNION ALL c` is one operation over three inputs: their column types unify together
        let mut operands: Vec<&SetExpr> = vec![right];
        let mut current: &SetExpr = left;
        while let SetExpr::SetOperation {
            op: o2,
            quantifier: q2,
            mode: m2,
            corresponding: c2,
            left: l2,
            right: r2,
        } = current
        {
            if o2 == op && q2 == quantifier && m2 == mode && c2 == corresponding {
                operands.push(r2);
                current = l2;
            } else {
                break;
            }
        }
        operands.push(current);
        operands.reverse();
        let mut plans = Vec::new();
        for o in &operands {
            plans.push(self.set_expr(o, scope)?);
        }
        self.combine_plans(plans, *op, *quantifier, *mode, corresponding.as_ref())
    }

    pub(crate) fn combine_plans(
        &self,
        plans: Vec<Plan>,
        op: SetOperator,
        quantifier: SetQuantifier,
        mode: Option<SetOpMode>,
        corresponding: Option<&Corresponding>,
    ) -> R<Plan> {
        let operation = op.keyword();
        let distinct = match quantifier {
            SetQuantifier::All => false,
            SetQuantifier::Distinct => true,
            SetQuantifier::None => return Err(anal(format!("{operation} needs ALL or DISTINCT"))),
        };
        if op != SetOperator::Union && !distinct {
            return Err(unsup(format!(
                "{operation} ALL (BigQuery has {operation} DISTINCT only)"
            )));
        }
        if plans.iter().any(|p| p.value_table)
            && (!plans.iter().all(|p| p.value_table) || corresponding.is_some())
        {
            return Err(unsup("set operation over value tables"));
        }
        let (outputs, positions): (Vec<Option<String>>, Vec<Vec<Option<usize>>>) =
            match corresponding {
                Some(c) => {
                    let (names, positions) = self.by_name_layout(c, mode, &plans)?;
                    (names.into_iter().map(Some).collect(), positions)
                }
                None => {
                    if mode.is_some() {
                        return Err(unsup("set operation mode without BY NAME or CORRESPONDING"));
                    }
                    let width = plans[0].columns.len();
                    if plans[1..].iter().any(|p| p.columns.len() != width) {
                        return Err(anal(format!(
                            "Queries in {operation} have mismatched column count"
                        )));
                    }
                    (
                        plans[0].columns.iter().map(|(n, _)| n.clone()).collect(),
                        plans
                            .iter()
                            .map(|_| (0..width).map(Some).collect())
                            .collect(),
                    )
                }
            };
        let mut types = Vec::new();
        for j in 0..outputs.len() {
            let members: Vec<(EvalType, Info)> = plans
                .iter()
                .zip(&positions)
                .filter_map(|(p, pos)| pos[j].map(|i| (p.columns[i].1.clone(), column_info(p, i))))
                .collect();
            types.push(ty::supertype(&members)?);
        }
        for t in &types {
            if (distinct || op != SetOperator::Union) && !t.groupable() {
                return Err(anal(format!(
                    "Column of type {t} cannot be used in {operation} DISTINCT"
                )));
            }
        }
        let mut aligned = Vec::new();
        for (p, pos) in plans.iter().zip(&positions) {
            aligned.push(self.align(p, pos, &types)?);
        }
        let columns: Vec<(Option<String>, EvalType)> =
            outputs.into_iter().zip(types.clone()).collect();
        let col_exprs = if plans[0].value_table {
            None
        } else {
            Some(
                (0..columns.len())
                    .map(|j| merged_column(&plans, &positions, j, &columns[j].1))
                    .collect(),
            )
        };
        let run: RowsFn = Rc::new(move |env| {
            let mut rows = aligned[0](env)?;
            for part in &aligned[1..] {
                let other = part(env)?;
                rows = combine(rows, other, op, distinct);
            }
            Ok(rows)
        });
        Ok(Plan {
            columns,
            run,
            ordered: false,
            value_table: plans[0].value_table,
            col_exprs,
        })
    }

    fn by_name_layout(
        &self,
        c: &Corresponding,
        mode: Option<SetOpMode>,
        plans: &[Plan],
    ) -> R<NameLayout> {
        #[derive(PartialEq, Clone, Copy)]
        enum M {
            Strict,
            Inner,
            Left,
            Full,
        }
        let (m, by_list, explicit_strict) = match c {
            Corresponding::ByName(on) => (
                match mode {
                    None => M::Strict,
                    Some(SetOpMode::Inner) => M::Inner,
                    Some(SetOpMode::Left) => M::Left,
                    Some(SetOpMode::Full) => M::Full,
                },
                on,
                false,
            ),
            Corresponding::Corresponding { strict, by } => {
                if *strict {
                    if mode.is_some() {
                        return Err(unsup(
                            "STRICT CORRESPONDING combined with a join-style mode",
                        ));
                    }
                    (M::Strict, by, true)
                } else {
                    (
                        match mode {
                            None | Some(SetOpMode::Inner) => M::Inner,
                            Some(SetOpMode::Left) => M::Left,
                            Some(SetOpMode::Full) => M::Full,
                        },
                        by,
                        false,
                    )
                }
            }
        };
        let by_list: Option<Vec<String>> = if by_list.is_empty() {
            None
        } else {
            let names: Vec<String> = by_list.iter().map(|i| i.value.clone()).collect();
            let lower: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
            if lower.len() != names.len() {
                return Err(unsup("CORRESPONDING BY with a repeated column"));
            }
            Some(names)
        };
        let lowered: Vec<HashMap<String, Vec<usize>>> = plans
            .iter()
            .map(|p| {
                let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                for (i, (n, _)) in p.columns.iter().enumerate() {
                    if let Some(n) = n {
                        index.entry(n.to_lowercase()).or_default().push(i);
                    }
                }
                index
            })
            .collect();
        let uncertain = |why: &str| -> EvalFailure {
            if explicit_strict {
                anal(format!("STRICT set operation: {why}"))
            } else {
                unsup(format!("set operation by name: {why}"))
            }
        };
        if by_list.is_none()
            && plans
                .iter()
                .any(|p| p.columns.iter().any(|(n, _)| n.is_none()))
        {
            return Err(unsup("set operation by name over unnamed columns"));
        }
        let name_set = |p: &Plan| -> HashSet<String> {
            p.columns
                .iter()
                .filter_map(|(n, _)| n.as_ref().map(|n| n.to_lowercase()))
                .collect()
        };
        let names: Vec<String> = match (m, &by_list) {
            (M::Strict, None) => {
                let names: Vec<String> = plans[0]
                    .columns
                    .iter()
                    .map(|(n, _)| n.clone().unwrap())
                    .collect();
                let first = name_set(&plans[0]);
                for p in &plans[1..] {
                    if name_set(p) != first || p.columns.len() != plans[0].columns.len() {
                        return Err(uncertain("the inputs have different column names"));
                    }
                }
                names
            }
            (M::Strict, Some(list)) => {
                let wanted: HashSet<String> = list.iter().map(|n| n.to_lowercase()).collect();
                for p in plans {
                    if name_set(p) != wanted || p.columns.len() != list.len() {
                        return Err(uncertain("the inputs' columns differ from the BY list"));
                    }
                }
                list.clone()
            }
            (_, Some(list)) => {
                for (k, index) in lowered.iter().enumerate() {
                    let missing = list.iter().any(|n| !index.contains_key(&n.to_lowercase()));
                    if m == M::Inner && missing {
                        return Err(unsup("CORRESPONDING BY column missing from an input"));
                    }
                    if m == M::Left && k == 0 && missing {
                        return Err(unsup("CORRESPONDING BY column missing from the left input"));
                    }
                }
                if m == M::Full
                    && list.iter().any(|n| {
                        lowered
                            .iter()
                            .all(|index| !index.contains_key(&n.to_lowercase()))
                    })
                {
                    return Err(unsup("CORRESPONDING BY column missing from every input"));
                }
                list.clone()
            }
            (M::Inner, None) => plans[0]
                .columns
                .iter()
                .filter_map(|(n, _)| n.clone())
                .filter(|n| {
                    lowered[1..]
                        .iter()
                        .all(|index| index.contains_key(&n.to_lowercase()))
                })
                .collect(),
            (M::Left, None) => plans[0]
                .columns
                .iter()
                .filter_map(|(n, _)| n.clone())
                .collect(),
            (M::Full, None) => {
                let mut seen = HashSet::new();
                let mut names = Vec::new();
                for p in plans {
                    for (n, _) in &p.columns {
                        let n = n.clone().unwrap();
                        if seen.insert(n.to_lowercase()) {
                            names.push(n);
                        }
                    }
                }
                names
            }
        };
        if names.is_empty() {
            return Err(unsup("set operation by name with no output columns"));
        }
        let mut positions = Vec::new();
        for index in &lowered {
            let mut row = Vec::new();
            for n in &names {
                match index.get(&n.to_lowercase()) {
                    None => row.push(None),
                    Some(hits) if hits.len() > 1 => {
                        return Err(unsup(format!(
                            "column {n} repeated in a set operation by name"
                        )))
                    }
                    Some(hits) => row.push(Some(hits[0])),
                }
            }
            positions.push(row);
        }
        Ok((names, positions))
    }

    fn align(&self, plan: &Plan, positions: &[Option<usize>], types: &[EvalType]) -> R<RowsFn> {
        enum Conv {
            Keep,
            Fold(Value),
            Cast(EvalType),
            Struct(Rc<dyn Fn(Value, Zone) -> R<Value>>),
        }
        let mut converters = Vec::new();
        for (pos, target) in positions.iter().zip(types) {
            let Some(pos) = pos else {
                converters.push(Conv::Keep);
                continue;
            };
            let source = &plan.columns[*pos].1;
            let item = plan.col_exprs.as_ref().map(|c| &c[*pos]);
            if source == target || item.is_some_and(|i| i.lit == Lit::Null) {
                converters.push(Conv::Keep);
            } else if let Some(i) = item
                .filter(|i| i.lit == Lit::Literal && i.value.as_ref().is_some_and(|v| !v.is_null()))
            {
                let folded = self.coerce(i, target, "")?;
                converters.push(Conv::Fold(folded.value.clone().unwrap_or(Value::Null)));
            } else if let Some(i) = item.filter(|i| i.sub.is_some() && source.is_struct()) {
                let info = i.info();
                if !ty::coercible_with_info(source, target, &info) {
                    return Err(anal(format!(
                        "Value of type {source} does not coerce to {target}"
                    )));
                }
                converters.push(Conv::Struct(struct_converter(source, target, &info)));
            } else {
                if !ty::implicitly_coercible(source, target) {
                    return Err(anal(format!(
                        "Value of type {source} does not coerce to {target}"
                    )));
                }
                converters.push(Conv::Cast(target.clone()));
            }
        }
        let run = plan.run.clone();
        let positions = positions.to_vec();
        let identity = positions.iter().enumerate().all(|(i, p)| *p == Some(i))
            && positions.len() == plan.columns.len();
        Ok(Rc::new(move |env| {
            let zone = env.ctx.zone;
            let mut out = Vec::new();
            for row in run(env)? {
                let row: Row = if identity {
                    row
                } else {
                    positions
                        .iter()
                        .map(|p| p.map_or(Value::Null, |i| row[i].clone()))
                        .collect()
                };
                let mut converted = Vec::with_capacity(row.len());
                for (x, c) in row.into_iter().zip(&converters) {
                    converted.push(match c {
                        _ if x.is_null() => Value::Null,
                        Conv::Keep => x,
                        Conv::Fold(v) => v.clone(),
                        Conv::Cast(t) => v::cast(&x, t, zone)?,
                        Conv::Struct(f) => f(x, zone)?,
                    });
                }
                out.push(converted);
            }
            Ok(out)
        }))
    }

    // --- SELECT --------------------------------------------------------------------------------------------

    fn select(
        &self,
        s: &Select,
        order_by: &[OrderByExpr],
        limit: Option<&Limit>,
        scope: &Rc<Scope>,
    ) -> R<Plan> {
        let (from_scope, from_run) = if s.from.is_empty() {
            let empty = self.new_from_scope(FromData::default(), Some(scope.clone()));
            let run: RowsFn = Rc::new(|_| Ok(vec![vec![]]));
            (empty, run)
        } else {
            self.compile_from(&s.from, scope)?
        };
        let parts = SelectParts {
            distinct: s.distinct,
            select_as: s.select_as,
            projection: &s.projection,
            where_clause: s.where_clause.as_ref(),
            group_by: s.group_by.as_ref(),
            having: s.having.as_ref(),
            qualify: s.qualify.as_ref(),
            windows: &s.window,
            order_by,
            limit,
            no_aggregates: None,
        };
        self.select_core(parts, from_scope, from_run, scope)
    }

    pub(crate) fn select_core(
        &self,
        parts: SelectParts,
        from_scope: Rc<Scope>,
        from_run: RowsFn,
        scope: &Rc<Scope>,
    ) -> R<Plan> {
        let from_data = from_scope.as_from().expect("a FROM scope").clone();
        let mut named_windows: IndexMap<String, WindowSpec> = IndexMap::new();
        for w in parts.windows {
            named_windows.insert(w.name.value.to_lowercase(), w.spec.clone());
        }
        let named_windows = Rc::new(named_windows);
        let items = self.select_items(parts.projection, &from_data, &from_scope)?;
        let mut alias_nodes: HashMap<String, Vec<&Expr>> = HashMap::new();
        for it in &items {
            if let (Some(n), Some(node)) = (&it.name, it.node) {
                alias_nodes.entry(n.to_lowercase()).or_default().push(node);
            }
        }
        let where_e = match parts.where_clause {
            Some(w) => {
                let cx = Cx::clause(from_scope.clone(), "WHERE");
                Some(self.as_bool(self.expr(w, &cx)?, "WHERE")?)
            }
            None => None,
        };
        let having_node: Option<Expr> = match parts.having {
            Some(h) => Some(self.substitute_aliases(h, &alias_nodes, &from_scope)?),
            None => None,
        };
        let qualify_node: Option<Expr> = match parts.qualify {
            Some(q) => Some(self.substitute_aliases(q, &alias_nodes, &from_scope)?),
            None => None,
        };
        let mut order_targets: Vec<OrderTarget> = Vec::new();
        for item in parts.order_by {
            order_targets.push(self.substitute_order(
                &item.expr,
                &alias_nodes,
                &from_scope,
                &items,
            )?);
        }
        // this level's aggregates and window functions
        let mut aggs: Vec<&Expr> = Vec::new();
        let mut wins: Vec<&Expr> = Vec::new();
        for it in &items {
            if let Some(n) = it.node {
                au::collect(n, &mut aggs, &mut wins);
            }
        }
        for n in having_node.iter().chain(qualify_node.iter()) {
            au::collect(n, &mut aggs, &mut wins);
        }
        for t in &order_targets {
            if let OrderTarget::Expr(e) = t {
                au::collect(e, &mut aggs, &mut wins);
            }
        }
        if let (Some(clause), false) = (parts.no_aggregates, aggs.is_empty()) {
            return Err(anal(format!("Aggregate function not allowed in {clause}")));
        }
        let aggregating = parts.group_by.is_some() || !aggs.is_empty() || having_node.is_some();
        let replace: Rc<RefCell<HashMap<usize, CExpr>>> = Rc::new(RefCell::new(HashMap::new()));
        let mut final_scope = from_scope.clone();
        let mut group_info: Option<Rc<GroupInfo>> = None;
        let mut group_stage: Option<Rc<GroupStage>> = None;
        if aggregating {
            let (stage, gscope, info) = self.group_stage(
                parts.group_by,
                &items,
                &aggs,
                &from_scope,
                scope,
                &replace,
                &named_windows,
            )?;
            group_stage = Some(Rc::new(stage));
            final_scope = gscope;
            group_info = Some(info);
        }
        let base_width = match &group_stage {
            Some(g) => g.width,
            None => from_data.width,
        };
        let cx_final = Cx {
            scope: final_scope.clone(),
            replace: replace.clone(),
            group: group_info.clone(),
            no_agg: None,
            in_agg: false,
            windows: named_windows.clone(),
        };
        let having_e = match &having_node {
            Some(h) => Some(self.as_bool(
                self.alias_guard(self.expr(h, &cx_final), &alias_nodes)?,
                "HAVING",
            )?),
            None => None,
        };
        let mut window_specs: Vec<WindowFn> = Vec::new();
        for (i, w) in wins.iter().enumerate() {
            let Expr::Function(f) = w else { unreachable!() };
            let spec = windows::compile_window(self, f, &cx_final)?;
            let t = spec.ty.clone();
            let slot = base_width + i;
            replace.borrow_mut().insert(
                addr(w),
                CExpr::from_fn(t, move |env| Ok(env.row[slot].clone())),
            );
            window_specs.push(spec);
        }
        let qualify_e = match &qualify_node {
            Some(q) => {
                if wins.is_empty() {
                    return Err(anal("QUALIFY needs a window function"));
                }
                Some(self.as_bool(
                    self.alias_guard(self.expr(q, &cx_final), &alias_nodes)?,
                    "QUALIFY",
                )?)
            }
            None => None,
        };
        // SELECT list
        let mut out_exprs: Vec<CExpr> = Vec::new();
        let mut out_columns: Vec<(Option<String>, EvalType)> = Vec::new();
        for it in &items {
            let value = if let Some(star) = &it.star {
                let value = if aggregating {
                    self.star_after_group(star, &from_scope, &final_scope)?
                } else {
                    star_expr(star, 0)
                };
                if value.ty.foreign() {
                    return Err(unsup(format!(
                        "column of a type this evaluator does not compute with: {}",
                        value.ty
                    )));
                }
                value
            } else {
                self.expr(it.node.unwrap(), &cx_final)?
            };
            out_columns.push((it.name.clone(), value.ty.clone()));
            out_exprs.push(value);
        }
        let item_columns = out_columns.clone();
        let mut value_table = false;
        let as_struct = parts.select_as == Some(SelectAs::Struct);
        match parts.select_as {
            Some(SelectAs::Struct) => {
                let st = EvalType::Struct(out_columns.clone());
                let fields = out_exprs.clone();
                let names: Vec<Option<String>> =
                    out_columns.iter().map(|(n, _)| n.clone()).collect();
                out_exprs = vec![CExpr::from_fn(st.clone(), move |env| {
                    let mut out = Vec::with_capacity(fields.len());
                    for (n, f) in names.iter().zip(&fields) {
                        out.push((n.clone(), f.eval(env)?));
                    }
                    Ok(Value::Struct(out))
                })];
                out_columns = vec![(None, st)];
                value_table = true;
            }
            Some(SelectAs::Value) => {
                if out_exprs.len() != 1 {
                    return Err(anal("SELECT AS VALUE needs exactly one column"));
                }
                out_columns = vec![(None, out_exprs[0].ty.clone())];
                value_table = true;
            }
            None => {}
        }
        if parts.distinct {
            for (_, t) in &out_columns {
                if !t.groupable() {
                    return Err(anal(format!(
                        "Column of type {t} cannot be used in SELECT DISTINCT"
                    )));
                }
            }
        }
        // ORDER BY keys: (key, desc, nulls_first, reads the output row)
        let mut order_keys: Vec<(CExpr, bool, bool, bool)> = Vec::new();
        for (item, target) in parts.order_by.iter().zip(&order_targets) {
            if item.collate.is_some() {
                return Err(unsup("ORDER BY ... COLLATE"));
            }
            let desc = item.asc == Some(false);
            let nulls_first = item.nulls_first.unwrap_or(!desc);
            match target {
                OrderTarget::Position(p) => {
                    let p = *p;
                    let key = if as_struct {
                        let t = item_columns[p].1.clone();
                        CExpr::from_fn(t, move |env| match &env.row[0] {
                            Value::Struct(f) => Ok(f[p].1.clone()),
                            _ => Ok(Value::Null),
                        })
                    } else {
                        let t = out_columns[p].1.clone();
                        CExpr::from_fn(t, move |env| Ok(env.row[p].clone()))
                    };
                    if !key.ty.comparable() {
                        return Err(anal(format!(
                            "ORDER BY does not support expressions of type {}",
                            key.ty
                        )));
                    }
                    order_keys.push((key, desc, nulls_first, true));
                }
                OrderTarget::Expr(e) => {
                    if parts.distinct {
                        return Err(unsup(
                            "ORDER BY an expression not in the SELECT DISTINCT list",
                        ));
                    }
                    if let Expr::Literal(Literal::Float(_)) = e.as_ref() {
                        return Err(unsup("ORDER BY a numeric literal that is not an integer"));
                    }
                    let key = self.alias_guard(self.expr(e, &cx_final), &alias_nodes)?;
                    if !key.ty.comparable() {
                        return Err(anal(format!(
                            "ORDER BY does not support expressions of type {}",
                            key.ty
                        )));
                    }
                    order_keys.push((key, desc, nulls_first, false));
                }
            }
        }
        let limit_fn = self.limit(parts.limit)?;
        let distinct = parts.distinct;
        let sort_spec: Vec<(bool, bool)> = order_keys.iter().map(|(_, d, n, _)| (*d, *n)).collect();
        let has_order = !order_keys.is_empty();
        let window_specs = Rc::new(window_specs);
        let exprs = out_exprs.clone();
        let run: RowsFn = Rc::new(move |env| {
            let mut rows = from_run(env)?;
            if let Some(w) = &where_e {
                let mut kept = Vec::with_capacity(rows.len());
                for r in rows {
                    let keep = bool_of(&w.eval(&env.child(&r))?) == Some(true);
                    if keep {
                        kept.push(r);
                    }
                }
                rows = kept;
            }
            if let Some(g) = &group_stage {
                rows = g.run(rows, env)?;
            }
            if let Some(h) = &having_e {
                let mut kept = Vec::with_capacity(rows.len());
                for r in rows {
                    if bool_of(&h.eval(&env.child(&r))?) == Some(true) {
                        kept.push(r);
                    }
                }
                rows = kept;
            }
            if !window_specs.is_empty() {
                rows = windows::apply_windows(&window_specs, rows, env)?;
            }
            if let Some(q) = &qualify_e {
                let mut kept = Vec::with_capacity(rows.len());
                for r in rows {
                    if bool_of(&q.eval(&env.child(&r))?) == Some(true) {
                        kept.push(r);
                    }
                }
                rows = kept;
            }
            let mut out: Vec<(Row, Vec<Value>)> = Vec::with_capacity(rows.len());
            for r in &rows {
                let row_env = env.child(r);
                let values = exprs
                    .iter()
                    .map(|e| e.eval(&row_env))
                    .collect::<R<Vec<_>>>()?;
                let keys = if has_order {
                    let out_env = env.child(&values);
                    order_keys
                        .iter()
                        .map(|(k, _, _, on_output)| {
                            if *on_output {
                                k.eval(&out_env)
                            } else {
                                k.eval(&row_env)
                            }
                        })
                        .collect::<R<Vec<_>>>()?
                } else {
                    Vec::new()
                };
                out.push((values, keys));
            }
            if distinct {
                let mut seen = HashSet::new();
                out.retain(|(values, _)| seen.insert(row_key(values)));
            }
            if has_order {
                out = sort_items(out, &sort_spec)?;
            }
            let (rows_out, keys): (Vec<Row>, Vec<Vec<Value>>) = out.into_iter().unzip();
            match &limit_fn {
                Some(l) => l.apply(rows_out, env, if has_order { Some(&keys) } else { None }),
                None => Ok(rows_out),
            }
        });
        Ok(Plan {
            columns: out_columns,
            run,
            ordered: has_order,
            value_table,
            col_exprs: if value_table { None } else { Some(out_exprs) },
        })
    }

    fn alias_guard(&self, result: R<CExpr>, alias_nodes: &HashMap<String, Vec<&Expr>>) -> R<CExpr> {
        match result {
            Err(EvalFailure::AnalysisError(m)) if m.starts_with("Unrecognized name: ") => {
                let name = m["Unrecognized name: ".len()..].trim().to_lowercase();
                if alias_nodes.contains_key(&name) {
                    return Err(unsup(
                        "a SELECT alias used where this evaluator does not substitute it",
                    ));
                }
                Err(EvalFailure::AnalysisError(m))
            }
            other => other,
        }
    }

    fn select_items<'q>(
        &self,
        projection: &'q [SelectItem],
        from: &FromData,
        from_scope: &Rc<Scope>,
    ) -> R<Vec<SelItem<'q>>> {
        let mut items = Vec::new();
        for item in projection {
            match item {
                SelectItem::Wildcard(options) => {
                    let columns = from.star();
                    if columns.is_empty() {
                        return Err(anal("SELECT * would expand to zero columns"));
                    }
                    items.extend(self.star_items(columns, options)?);
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let Some(parts) = au::path_parts(qualifier) else {
                        return Err(unsup("expression.* on a computed value"));
                    };
                    let columns = self.dot_star(&parts, from, from_scope)?;
                    items.extend(self.star_items(columns, options)?);
                }
                SelectItem::Expr { expr, alias } => {
                    let name = match alias {
                        Some(a) => Some(a.value.clone()),
                        None => expr.implicit_name(),
                    };
                    items.push(SelItem {
                        name,
                        node: Some(expr),
                        star: None,
                    });
                }
            }
        }
        Ok(items)
    }

    fn dot_star(
        &self,
        parts: &[String],
        from: &FromData,
        from_scope: &Rc<Scope>,
    ) -> R<Vec<StarCol>> {
        if parts.len() == 1 {
            let sources: Vec<&Source> = from
                .sources
                .iter()
                .filter(|s| {
                    s.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&parts[0]))
                })
                .collect();
            if sources.len() > 1 {
                return Err(anal(format!("Ambiguous {}.*", parts[0])));
            }
            if let Some(s) = sources.first() {
                return Ok(source_star(s));
            }
        }
        let Some(r) = self.lookup(from_scope, parts)? else {
            return Err(unsup(format!("{}.* outside this query", parts.join("."))));
        };
        if r.row_slots.is_some() {
            return Err(anal("Dot-star is only supported for STRUCT values"));
        }
        let mut fields = r.fields.clone();
        let mut t = r.ty.clone();
        for i in &r.fields {
            t = t.fields()[*i].1.clone();
        }
        for name in &parts[r.consumed..] {
            let i = if t.is_struct() {
                t.field_index(name)?
            } else {
                None
            };
            let Some(i) = i else {
                return Err(anal(format!("Field {name} not found")));
            };
            fields.push(i);
            t = t.fields()[i].1.clone();
        }
        let EvalType::Struct(tf) = &t else {
            return Err(anal("Dot-star is only supported for STRUCT values"));
        };
        Ok(tf
            .iter()
            .enumerate()
            .map(|(i, (n, _))| {
                let mut f = fields.clone();
                f.push(i);
                StarCol {
                    name: n.clone(),
                    slot: r.slot,
                    ty: r.ty.clone(),
                    fields: f,
                }
            })
            .collect())
    }

    fn star_items<'q>(
        &self,
        columns: Vec<StarCol>,
        options: &'q WildcardOptions,
    ) -> R<Vec<SelItem<'q>>> {
        let excluded: HashSet<String> = options
            .except
            .iter()
            .map(|i| i.value.to_lowercase())
            .collect();
        let names: HashSet<String> = columns
            .iter()
            .map(|c| c.name.clone().unwrap_or_default().to_lowercase())
            .collect();
        for n in &excluded {
            if !names.contains(n) {
                return Err(anal(format!(
                    "Column {n} in SELECT * EXCEPT list does not exist"
                )));
            }
        }
        let mut replacements: HashMap<String, &'q Expr> = HashMap::new();
        for r in &options.replace {
            let alias = r
                .alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .unwrap_or_default();
            if !names.contains(&alias) {
                return Err(anal(format!(
                    "Column {alias} in SELECT * REPLACE list does not exist"
                )));
            }
            replacements.insert(alias, &r.expr);
        }
        let mut out = Vec::new();
        for c in columns {
            let lowered = c.name.clone().unwrap_or_default().to_lowercase();
            if excluded.contains(&lowered) {
                continue;
            }
            if let Some(e) = replacements.get(&lowered) {
                out.push(SelItem {
                    name: c.name.clone(),
                    node: Some(e),
                    star: None,
                });
            } else {
                out.push(SelItem {
                    name: c.name.clone(),
                    node: None,
                    star: Some(c),
                });
            }
        }
        if out.is_empty() {
            return Err(anal("SELECT * EXCEPT removed every column"));
        }
        Ok(out)
    }

    fn star_after_group(
        &self,
        star: &StarCol,
        from_scope: &Rc<Scope>,
        final_scope: &Rc<Scope>,
    ) -> R<CExpr> {
        let ScopeKind::Group(g) = &final_scope.kind else {
            return Ok(star_expr(star, 0));
        };
        let mut best: Option<(&Vec<usize>, usize, &EvalType)> = None;
        for (sig, slot, t) in &g.items {
            if let Sig::Col {
                scope,
                slot: s,
                fields,
            } = sig
            {
                if *scope == from_scope.id
                    && *s == star.slot
                    && star.fields.len() >= fields.len()
                    && star.fields[..fields.len()] == fields[..]
                    && best.is_none_or(|(p, _, _)| fields.len() > p.len())
                {
                    best = Some((fields, *slot, t));
                }
            }
        }
        let Some((prefix, slot, t)) = best else {
            return Err(anal(
                "SELECT * expands to a column that is neither grouped nor aggregated",
            ));
        };
        let mut value = CExpr::from_fn(t.clone(), move |env| Ok(env.row[slot].clone()));
        for i in &star.fields[prefix.len()..] {
            value = field_expr(&value, *i);
        }
        Ok(value)
    }

    // Aliases in HAVING, QUALIFY and ORDER BY: a single name that is a SELECT alias (and not a different FROM column)
    // stands for the aliased expression.

    fn substitute_aliases(
        &self,
        node: &Expr,
        alias_nodes: &HashMap<String, Vec<&Expr>>,
        from_scope: &Rc<Scope>,
    ) -> R<Expr> {
        let mut copy = node.clone();
        if alias_nodes.is_empty() {
            return Ok(copy);
        }
        let mut error: Option<EvalFailure> = None;
        au::transform_level(&mut copy, &mut |n| {
            if error.is_some() {
                return true;
            }
            match n {
                Expr::Identifier(ident) => {
                    let Some(targets) = alias_nodes.get(&ident.value.to_lowercase()) else {
                        return false;
                    };
                    let column = self
                        .lookup(from_scope, std::slice::from_ref(&ident.value))
                        .ok()
                        .flatten();
                    if column.is_some() {
                        if targets.len() == 1 {
                            let same_name = au::path_parts(targets[0])
                                .is_some_and(|p| p == [ident.value.clone()]);
                            if same_name
                                || self.signature(targets[0], from_scope)
                                    == self.signature(&Expr::Identifier(ident.clone()), from_scope)
                            {
                                return true;
                            }
                        }
                        error = Some(unsup(format!(
                            "{} is both a SELECT alias and a column",
                            ident.value
                        )));
                        return true;
                    }
                    if targets.len() > 1 {
                        error = Some(anal(format!("Alias {} is ambiguous", ident.value)));
                        return true;
                    }
                    *n = Expr::Nested(Box::new(targets[0].clone()));
                    true
                }
                Expr::CompoundIdentifier(parts) => {
                    let first = parts[0].value.to_lowercase();
                    if alias_nodes.contains_key(&first)
                        && self
                            .lookup(from_scope, &[parts[0].value.clone()])
                            .ok()
                            .flatten()
                            .is_none()
                    {
                        error = Some(unsup(
                            "a field of a SELECT alias in HAVING, QUALIFY or ORDER BY",
                        ));
                    }
                    true
                }
                _ => false,
            }
        });
        match error {
            Some(e) => Err(e),
            None => Ok(copy),
        }
    }

    fn substitute_order(
        &self,
        target: &Expr,
        alias_nodes: &HashMap<String, Vec<&Expr>>,
        from_scope: &Rc<Scope>,
        items: &[SelItem],
    ) -> R<OrderTarget> {
        if let Expr::Literal(Literal::Int(text)) = target {
            let position: usize = text
                .parse()
                .map_err(|_| unsup("ORDER BY a numeric literal that is not an integer"))?;
            if position < 1 || position > items.len() {
                return Err(anal(format!(
                    "ORDER BY column number exceeds input table column count: {position}"
                )));
            }
            return Ok(OrderTarget::Position(position - 1));
        }
        if let Expr::Identifier(ident) = target {
            let positions: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    it.name
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(&ident.value))
                })
                .map(|(i, _)| i)
                .collect();
            if positions.len() > 1 {
                return Err(unsup(format!(
                    "ORDER BY {} names several SELECT items",
                    ident.value
                )));
            }
            if let Some(p) = positions.first() {
                return Ok(OrderTarget::Position(*p));
            }
        }
        Ok(OrderTarget::Expr(Box::new(self.substitute_aliases(
            target,
            alias_nodes,
            from_scope,
        )?)))
    }

    // --- GROUP BY ------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn group_stage(
        &self,
        group: Option<&GroupBy>,
        items: &[SelItem],
        aggs: &[&Expr],
        from_scope: &Rc<Scope>,
        scope: &Rc<Scope>,
        replace: &Rc<RefCell<HashMap<usize, CExpr>>>,
        named_windows: &Rc<IndexMap<String, WindowSpec>>,
    ) -> R<(GroupStage, Rc<Scope>, Rc<GroupInfo>)> {
        let (sets, nodes, named) = self.grouping_sets(group, items, from_scope)?;
        let cx_from = Cx::clause(from_scope.clone(), "GROUP BY");
        let mut item_exprs = Vec::new();
        let mut signatures = Vec::new();
        for g in &nodes {
            match g {
                GroupNode::Star(star) => {
                    item_exprs.push(star_expr(star, 0));
                    signatures.push(Sig::Col {
                        scope: from_scope.id,
                        slot: star.slot,
                        fields: star.fields.clone(),
                    });
                }
                GroupNode::Expr(e) => {
                    let value = self.expr(e, &cx_from)?;
                    if !value.ty.groupable() {
                        return Err(anal(format!(
                            "Grouping by expressions of type {} is not allowed",
                            value.ty
                        )));
                    }
                    item_exprs.push(value);
                    signatures.push(self.signature(e, from_scope));
                }
            }
        }
        let n_items = item_exprs.len();
        if n_items > 62 {
            return Err(unsup("more than 62 GROUP BY items"));
        }
        let mut group_items = Vec::new();
        let mut by_sig: HashMap<Sig, CExpr> = HashMap::new();
        for (i, (sig, value)) in signatures.iter().zip(&item_exprs).enumerate() {
            let t = value.ty.clone();
            group_items.push((sig.clone(), i, t.clone()));
            by_sig
                .entry(sig.clone())
                .or_insert_with(|| CExpr::from_fn(t, move |env| Ok(env.row[i].clone())));
        }
        let always: HashSet<Sig> = (0..n_items)
            .filter(|i| sets.iter().all(|s| s.contains(i)))
            .map(|i| signatures[i].clone())
            .collect();
        let by_node: HashMap<usize, CExpr> = named
            .iter()
            .map(|(node, slot)| {
                let slot = *slot;
                let t = item_exprs[slot].ty.clone();
                (
                    *node,
                    CExpr::from_fn(t, move |env| Ok(env.row[slot].clone())),
                )
            })
            .collect();
        let info = Rc::new(GroupInfo {
            base: from_scope.clone(),
            by_sig,
            always,
            by_node,
            signatures: signatures.clone(),
            mask_slot: n_items,
        });
        let group_scope = self.scope(
            ScopeKind::Group(GroupData {
                base: from_scope.clone(),
                items: group_items,
            }),
            Some(scope.clone()),
        );
        let mut specs = Vec::new();
        for (i, agg) in aggs.iter().enumerate() {
            let Expr::Function(f) = agg else {
                unreachable!()
            };
            let cx = Cx {
                scope: from_scope.clone(),
                replace: Rc::new(RefCell::new(HashMap::new())),
                group: None,
                no_agg: None,
                in_agg: true,
                windows: named_windows.clone(),
            };
            let spec = aggregates::compile_aggregate(self, f, &cx)?;
            let slot = n_items + 1 + i;
            replace.borrow_mut().insert(
                addr(agg),
                CExpr::from_fn(spec.ty.clone(), move |env| {
                    aggregates::read_slot(&env.row[slot])
                }),
            );
            specs.push(spec);
        }
        let stage = GroupStage {
            items: item_exprs,
            sets,
            width: n_items + 1 + specs.len(),
            aggs: specs,
        };
        Ok((stage, group_scope, info))
    }

    #[allow(clippy::type_complexity)]
    fn grouping_sets<'q>(
        &self,
        group: Option<&'q GroupBy>,
        items: &[SelItem<'q>],
        from_scope: &Rc<Scope>,
    ) -> R<(Vec<Vec<usize>>, Vec<GroupNode<'q>>, HashMap<usize, usize>)> {
        let Some(group) = group else {
            return Ok((vec![vec![]], vec![], HashMap::new()));
        };
        let mut pos = Positions {
            c: self,
            items,
            from_scope,
            nodes: Vec::new(),
            signatures: Vec::new(),
            named: HashMap::new(),
        };
        match group {
            GroupBy::All => {
                for it in items {
                    if it.star.is_some() {
                        return Err(unsup("GROUP BY ALL with SELECT *"));
                    }
                    let node = it.node.unwrap();
                    if !au::contains_aggregate(node) && !au::contains_window(node) {
                        if !au::has_column(node) {
                            return Err(unsup("GROUP BY ALL with a constant SELECT item"));
                        }
                        let p = pos.position(node)?;
                        pos.named.insert(addr(node), p);
                    }
                }
                if pos.nodes.is_empty() {
                    return Err(unsup("GROUP BY ALL without grouping keys"));
                }
                let all: Vec<usize> = (0..pos.nodes.len()).collect();
                Ok((vec![all], pos.nodes, pos.named))
            }
            GroupBy::Items(group_items) => {
                let mut factors: Vec<Vec<Vec<usize>>> = Vec::new();
                for g in group_items {
                    match g {
                        GroupByItem::Expr(e) => factors.push(vec![vec![pos.position(e)?]]),
                        GroupByItem::Rollup(es) => factors.push(rollup_sets(es, &mut pos)?),
                        GroupByItem::Cube(es) => factors.push(cube_sets(es, &mut pos)?),
                        GroupByItem::GroupingSets(sets) => {
                            let mut all = Vec::new();
                            for s in sets {
                                match s {
                                    GroupByItem::Rollup(es) => {
                                        all.extend(rollup_sets(es, &mut pos)?)
                                    }
                                    GroupByItem::Cube(es) => all.extend(cube_sets(es, &mut pos)?),
                                    GroupByItem::Empty => all.push(vec![]),
                                    GroupByItem::Expr(e) => all.push(set_items(e, &mut pos)?),
                                    GroupByItem::GroupingSets(_) => {
                                        return Err(unsup("nested GROUPING SETS"));
                                    }
                                }
                            }
                            factors.push(all);
                        }
                        GroupByItem::Empty => factors.push(vec![vec![]]),
                    }
                }
                let mut result: Vec<Vec<usize>> = vec![vec![]];
                for sets in factors {
                    let mut next = Vec::new();
                    for a in &result {
                        for b in &sets {
                            let mut s = a.clone();
                            s.extend(b.iter().copied());
                            next.push(s);
                        }
                    }
                    result = next;
                }
                let cleaned = result
                    .into_iter()
                    .map(|s| {
                        let mut unique = Vec::new();
                        for p in s {
                            if !unique.contains(&p) {
                                unique.push(p);
                            }
                        }
                        unique
                    })
                    .collect();
                Ok((cleaned, pos.nodes, pos.named))
            }
        }
    }

    fn group_item<'q>(
        &self,
        node: &'q Expr,
        items: &[SelItem<'q>],
        from_scope: &Rc<Scope>,
    ) -> R<GroupNode<'q>> {
        if let Expr::Literal(Literal::Int(text)) = node {
            let position: usize = text
                .parse()
                .map_err(|_| unsup("GROUP BY a numeric literal that is not an integer"))?;
            if position < 1 || position > items.len() {
                return Err(anal(format!(
                    "GROUP BY position {position} is out of range"
                )));
            }
            let it = &items[position - 1];
            if let Some(star) = &it.star {
                return Ok(GroupNode::Star(star.clone()));
            }
            let n = it.node.unwrap();
            if au::contains_aggregate(n) {
                return Err(anal("GROUP BY position refers to an aggregate"));
            }
            return Ok(GroupNode::Expr(n));
        }
        if let Expr::Literal(Literal::Float(_)) = node {
            return Err(unsup("GROUP BY a numeric literal that is not an integer"));
        }
        if let Expr::Identifier(ident) = node {
            let column = self
                .lookup(from_scope, std::slice::from_ref(&ident.value))
                .ok()
                .flatten();
            if column.is_none() {
                let matches: Vec<&'q Expr> = items
                    .iter()
                    .filter(|it| {
                        it.name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&ident.value))
                    })
                    .filter_map(|it| it.node)
                    .collect();
                if matches.len() == 1 {
                    if au::contains_aggregate(matches[0]) {
                        return Err(anal("GROUP BY refers to an aggregate"));
                    }
                    return Ok(GroupNode::Expr(matches[0]));
                }
                if matches.len() > 1 {
                    return Err(anal(format!("GROUP BY {} is ambiguous", ident.value)));
                }
            }
        }
        Ok(GroupNode::Expr(node))
    }

    // --- FROM ----------------------------------------------------------------------------------------------

    pub(crate) fn compile_from(
        &self,
        items: &[TableWithJoins],
        scope: &Rc<Scope>,
    ) -> R<(Rc<Scope>, RowsFn)> {
        let (data, run) = self.compile_from_data(items, scope)?;
        Ok((self.new_from_scope(data, Some(scope.clone())), run))
    }

    pub(crate) fn compile_from_data(
        &self,
        items: &[TableWithJoins],
        scope: &Rc<Scope>,
    ) -> R<(FromData, RowsFn)> {
        let empty = self.new_from_scope(FromData::default(), Some(scope.clone()));
        let first = self.compile_from_item(&items[0].relation, scope, &empty)?;
        let mut data = FromData {
            sources: first.sources,
            width: first.width,
            star: first.star,
            ..Default::default()
        };
        let item_run = first.run;
        let mut run: RowsFn = Rc::new(move |env| item_run(env, &[]));
        for j in &items[0].joins {
            (data, run) = self.join(data, run, JoinStep::Join(j), scope)?;
        }
        for t in &items[1..] {
            (data, run) = self.join(data, run, JoinStep::Comma(&t.relation), scope)?;
            for j in &t.joins {
                (data, run) = self.join(data, run, JoinStep::Join(j), scope)?;
            }
        }
        Ok((data, run))
    }

    pub(crate) fn compile_from_item(
        &self,
        factor: &TableFactor,
        scope: &Rc<Scope>,
        left: &Rc<Scope>,
    ) -> R<Item> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } => {
                if system_time.is_some() {
                    return Err(unsup("FOR SYSTEM_TIME AS OF"));
                }
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                let parts = name.parts();
                if parts.is_empty() {
                    return Err(unsup("table expression"));
                }
                // A single quoted table name (including a bound SQLX target) is
                // never an implicit UNNEST of a column on the left of a join.
                let array_path = name.0.len() >= 2 && self.names_value(&parts[0], left);
                if let Some(sample) = sample {
                    // only a stored table is sampled: an array path or a WITH query is not
                    let is_cte = parts.len() == 1
                        && self.ctes.borrow().contains_key(&parts[0].to_lowercase());
                    if is_cte || array_path {
                        return Err(unsup("TABLESAMPLE of something other than a table"));
                    }
                    let bare = TableFactor::Table {
                        name: name.clone(),
                        alias: alias.clone(),
                        system_time: None,
                        sample: None,
                    };
                    let item = self.compile_from_item(&bare, scope, left)?;
                    return self.sampled_item(item, sample);
                }
                if array_path {
                    return self.unnest_path(&parts, alias_name, scope, left);
                }
                if parts.len() == 1 {
                    let entry = self.ctes.borrow().get(&parts[0].to_lowercase()).cloned();
                    if let Some(entry) = entry {
                        let id = entry.id;
                        let run: ItemRun = Rc::new(move |env, _| Ok((*env.cte(id)?).clone()));
                        if entry.value_table {
                            return Ok(Item {
                                sources: vec![Source {
                                    name: Some(alias_name.unwrap_or_else(|| parts[0].clone())),
                                    cols: vec![],
                                    value_slot: Some(0),
                                    value_type: Some(entry.columns[0].1.clone()),
                                }],
                                width: 1,
                                run,
                                star: None,
                                correlated: false,
                            });
                        }
                        let cols: Vec<(Option<String>, usize, EvalType)> = entry
                            .columns
                            .iter()
                            .enumerate()
                            .map(|(i, (n, t))| (n.clone(), i, t.clone()))
                            .collect();
                        return Ok(Item {
                            width: cols.len(),
                            sources: vec![Source::columns(
                                Some(alias_name.unwrap_or_else(|| parts[0].clone())),
                                cols,
                            )],
                            run,
                            star: None,
                            correlated: false,
                        });
                    }
                }
                let dotted = parts.join(".");
                let Some(table) = self.db.lookup(&dotted)? else {
                    return Err(anal(format!("Table not found: {dotted}")));
                };
                let cols: Vec<(Option<String>, usize, EvalType)> = table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (Some(n.clone()), i, t.clone()))
                    .collect();
                let rows = Rc::new(table.rows.clone());
                let run: ItemRun = Rc::new(move |_, _| Ok((*rows).clone()));
                Ok(Item {
                    width: cols.len(),
                    sources: vec![Source::columns(
                        Some(alias_name.unwrap_or_else(|| parts.last().unwrap().clone())),
                        cols,
                    )],
                    run,
                    star: None,
                    correlated: false,
                })
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => {
                if sample.is_some() {
                    return Err(unsup("TABLESAMPLE"));
                }
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                let plan = self.query(subquery, scope)?;
                let plan_run = plan.run.clone();
                let run: ItemRun = Rc::new(move |env, _| plan_run(env));
                if plan.value_table {
                    return Ok(Item {
                        sources: vec![Source {
                            name: alias_name,
                            cols: vec![],
                            value_slot: Some(0),
                            value_type: Some(plan.columns[0].1.clone()),
                        }],
                        width: 1,
                        run,
                        star: None,
                        correlated: false,
                    });
                }
                let cols: Vec<(Option<String>, usize, EvalType)> = plan
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, (n, t))| (n.clone(), i, t.clone()))
                    .collect();
                Ok(Item {
                    width: cols.len(),
                    sources: vec![Source::columns(alias_name, cols)],
                    run,
                    star: None,
                    correlated: false,
                })
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                let alias_name = alias.as_ref().map(|a| a.value.clone());
                let (value, correlated) = self.array_expr(
                    &|s: &Rc<Scope>| self.path_expr(array, &Cx::clause(s.clone(), "UNNEST")),
                    scope,
                    left,
                )?;
                let offset_name = with_offset.as_ref().map(|o| {
                    o.as_ref()
                        .map(|i| i.value.clone())
                        .unwrap_or_else(|| "offset".into())
                });
                self.unnest_value(value, alias_name, offset_name, correlated)
            }
            TableFactor::NestedJoin { table, alias } => {
                if alias.is_some() {
                    return Err(unsup("aliased parenthesized join"));
                }
                let (data, inner) =
                    self.compile_from_data(std::slice::from_ref(table.as_ref()), scope)?;
                let run: ItemRun = Rc::new(move |env, _| inner(env));
                let star = data.star();
                Ok(Item {
                    sources: data.sources.clone(),
                    width: data.width,
                    run,
                    star: Some(star),
                    correlated: false,
                })
                .and_then(|item| {
                    if !data.merged.is_empty() {
                        return Err(unsup("parenthesized join with USING"));
                    }
                    Ok(item)
                })
            }
            TableFactor::TableFunction { function, alias } => {
                self.table_function_item(function, alias.as_ref())
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let base = self.compile_from_item(table, scope, left)?;
                self.pivot_item(
                    base,
                    aggregates,
                    value_column,
                    values,
                    alias.as_ref(),
                    scope,
                )
            }
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let base = self.compile_from_item(table, scope, left)?;
                self.unpivot_item(
                    base,
                    *include_nulls,
                    value_columns,
                    name_column,
                    columns,
                    alias.as_ref(),
                    scope,
                )
            }
            TableFactor::MatchRecognize { .. } => Err(unsup("MATCH_RECOGNIZE")),
            TableFactor::Align { .. } => Err(unsup("ALIGN")),
        }
    }

    fn names_value(&self, name: &str, left: &Rc<Scope>) -> bool {
        match self.resolve(&[name.to_string()], left) {
            Ok(v) => v.is_some(),
            Err(_) => true,
        }
    }

    /// Compile an UNNEST argument: uncorrelated if it compiles without the left items, else against them.
    fn array_expr(
        &self,
        compile: &dyn Fn(&Rc<Scope>) -> R<CExpr>,
        scope: &Rc<Scope>,
        left: &Rc<Scope>,
    ) -> R<(CExpr, bool)> {
        let has_left = left.as_from().is_some_and(|d| !d.sources.is_empty());
        let empty = self.empty_scope(Some(scope.clone()));
        if has_left {
            match compile(&empty) {
                Ok(v) => Ok((v, false)),
                Err(EvalFailure::RuntimeError(m)) => Err(EvalFailure::RuntimeError(m)),
                Err(_) => Ok((compile(left)?, true)),
            }
        } else {
            Ok((compile(&empty)?, false))
        }
    }

    fn unnest_path(
        &self,
        parts: &[String],
        alias: Option<String>,
        scope: &Rc<Scope>,
        left: &Rc<Scope>,
    ) -> R<Item> {
        let compile = |s: &Rc<Scope>| -> R<CExpr> {
            let Some(root) = self.resolve(&parts[..1], s)? else {
                return Err(anal(format!("Unrecognized name: {}", parts[0])));
            };
            let steps: Vec<PathStep> = parts[1..]
                .iter()
                .map(|n| PathStep::Field(n.clone()))
                .collect();
            self.path_steps(root, &steps, &Cx::clause(s.clone(), "UNNEST"))
        };
        let (value, correlated) = self.array_expr(&compile, scope, left)?;
        self.unnest_value(
            value,
            alias.or_else(|| parts.last().cloned()),
            None,
            correlated,
        )
    }

    fn unnest_value(
        &self,
        value: CExpr,
        alias: Option<String>,
        offset: Option<String>,
        correlated: bool,
    ) -> R<Item> {
        if value.lit == Lit::Null {
            return Err(anal("UNNEST of an untyped NULL"));
        }
        let EvalType::Array(elem) = &value.ty else {
            return Err(anal(format!(
                "Values referenced in UNNEST must be arrays. UNNEST contains expression of type {}",
                value.ty
            )));
        };
        if elem.foreign() {
            return Err(unsup(format!(
                "array of a type this evaluator does not compute with: {elem}"
            )));
        }
        let mut cols = Vec::new();
        let with_offset = offset.is_some();
        if let Some(o) = offset {
            cols.push((Some(o), 1, EvalType::Int64));
        }
        let f = value.f.clone();
        let run: ItemRun = Rc::new(move |env, row| {
            let e = env.child(row);
            match f(&e)? {
                Value::Null => Ok(vec![]),
                Value::Array(items) => Ok(items
                    .into_iter()
                    .enumerate()
                    .map(|(i, x)| {
                        if with_offset {
                            vec![x, Value::Int64(i as i64)]
                        } else {
                            vec![x]
                        }
                    })
                    .collect()),
                other => Err(unsup(format!("UNNEST of {other:?}"))),
            }
        });
        Ok(Item {
            sources: vec![Source {
                name: alias,
                cols,
                value_slot: Some(0),
                value_type: Some((**elem).clone()),
            }],
            width: 1 + with_offset as usize,
            run,
            star: None,
            correlated,
        })
    }

    fn join(
        &self,
        left: FromData,
        left_run: RowsFn,
        step: JoinStep,
        scope: &Rc<Scope>,
    ) -> R<(FromData, RowsFn)> {
        let (kind, relation, constraint, natural) = match step {
            JoinStep::Comma(r) => (None, r, &JoinConstraint::None, false),
            JoinStep::Join(j) => (Some(j.kind), &j.relation, &j.constraint, j.natural),
        };
        if natural {
            return Err(unsup("NATURAL JOIN"));
        }
        let left_scope = self.new_from_scope(left.clone(), Some(scope.clone()));
        let right = self.compile_from_item(relation, scope, &left_scope)?;
        let offset = left.width;
        let shifted: Vec<Source> = right.sources.iter().map(|s| shift(s, offset)).collect();
        let mut sources = left.sources.clone();
        sources.extend(shifted.iter().cloned());
        let width = left.width + right.width;
        let left_star = left.star();
        let right_star: Vec<StarCol> = right
            .star
            .clone()
            .unwrap_or_else(|| right.sources.iter().flat_map(source_star).collect())
            .into_iter()
            .map(|mut c| {
                c.slot += offset;
                c
            })
            .collect();
        let mut merged = left.merged.clone();
        let mut star: Vec<StarCol> = left_star
            .iter()
            .cloned()
            .chain(right_star.iter().cloned())
            .collect();
        let side_right = matches!(kind, Some(JoinKind::Right | JoinKind::Full));
        if right.correlated && side_right {
            return Err(anal("RIGHT or FULL JOIN with a correlated array"));
        }
        let array_item = matches!(relation, TableFactor::Unnest { .. }) || right.correlated;
        let (on, using): (Option<&Expr>, &[Ident]) = match constraint {
            JoinConstraint::On(e) => (Some(e), &[]),
            JoinConstraint::Using(cols) => (None, cols.as_slice()),
            JoinConstraint::None => (None, &[]),
        };
        if kind == Some(JoinKind::Cross) && (on.is_some() || !using.is_empty()) {
            return Err(anal("CROSS JOIN with a condition"));
        }
        let outer = matches!(
            kind,
            Some(JoinKind::Left | JoinKind::Right | JoinKind::Full)
        );
        if outer && on.is_none() && using.is_empty() && !array_item {
            return Err(anal("An outer join needs a join condition"));
        }
        if kind == Some(JoinKind::Inner) && on.is_none() && using.is_empty() && !array_item {
            return Err(anal("INNER JOIN needs a join condition"));
        }
        // JOIN USING: (left slot, right slot, common type)
        let mut extra: Vec<(usize, usize, EvalType)> = Vec::new();
        if !using.is_empty() {
            let rdata = FromData {
                sources: right.sources.clone(),
                width: right.width,
                ..Default::default()
            };
            let mut used: HashSet<usize> = HashSet::new();
            star = Vec::new();
            for (i, ident) in using.iter().enumerate() {
                let name = &ident.value;
                let lref = self.lookup_from(&left, std::slice::from_ref(name))?;
                let rref = self.lookup_from(&rdata, std::slice::from_ref(name))?;
                let (Some(l), Some(r)) = (lref, rref) else {
                    return Err(anal(format!(
                        "Column {name} in USING clause not found on both sides of the join"
                    )));
                };
                if !l.fields.is_empty()
                    || !r.fields.is_empty()
                    || l.row_slots.is_some()
                    || r.row_slots.is_some()
                {
                    return Err(anal(format!(
                        "Column {name} in USING clause not found on both sides of the join"
                    )));
                }
                let common =
                    ty::supertype(&[(l.ty.clone(), Info::Plain), (r.ty.clone(), Info::Plain)])?;
                if !common.equatable() {
                    return Err(anal(format!(
                        "Column {name} in USING has a type that cannot be compared"
                    )));
                }
                let slot = width + i;
                merged.insert(name.to_lowercase(), (slot, common.clone()));
                star.push(StarCol {
                    name: Some(name.clone()),
                    slot,
                    ty: common.clone(),
                    fields: vec![],
                });
                used.insert(l.slot);
                used.insert(r.slot + offset);
                extra.push((l.slot, r.slot + offset, common));
            }
            star.extend(
                left_star
                    .iter()
                    .filter(|c| !(used.contains(&c.slot) && c.fields.is_empty()))
                    .cloned(),
            );
            star.extend(
                right_star
                    .iter()
                    .filter(|c| !(used.contains(&c.slot) && c.fields.is_empty()))
                    .cloned(),
            );
        }
        let new_data = FromData {
            sources,
            width: width + extra.len(),
            merged,
            star: Some(star),
            blocked: left.blocked.clone(),
        };
        let condition = match on {
            Some(e) => {
                let s = self.new_from_scope(new_data.clone(), Some(scope.clone()));
                Some(self.as_bool(self.expr(e, &Cx::clause(s, "JOIN"))?, "ON")?)
            }
            None => None,
        };
        let right_width = right.width;
        let left_width = left.width;
        let right_run = right.run.clone();
        let correlated = right.correlated;
        let prefer_right_side = kind == Some(JoinKind::Right);
        let extra = Rc::new(extra);
        let side_left = matches!(kind, Some(JoinKind::Left | JoinKind::Full));
        let run: RowsFn = Rc::new(move |env| {
            let zone = env.ctx.zone;
            let merged_values = |row: &Row, prefer_right: bool| -> R<Vec<Value>> {
                let mut out = Vec::new();
                for (ls, rs, common) in extra.iter() {
                    let (lv, rv) = (&row[*ls], &row[*rs]);
                    let pick = if !lv.is_null() && !prefer_right {
                        lv
                    } else if !rv.is_null() {
                        rv
                    } else {
                        lv
                    };
                    out.push(v::cast(pick, common, zone)?);
                }
                Ok(out)
            };
            let matches = |row: &Row| -> R<bool> {
                let mut full = row.clone();
                if !extra.is_empty() {
                    for (ls, rs, common) in extra.iter() {
                        let (lv, rv) = (&row[*ls], &row[*rs]);
                        if lv.is_null() || rv.is_null() {
                            return Ok(false);
                        }
                        let (a, b) = (v::cast(lv, common, zone)?, v::cast(rv, common, zone)?);
                        if v::sql_equal(&a, &b)? != Some(true) {
                            return Ok(false);
                        }
                    }
                    full.extend(merged_values(row, prefer_right_side)?);
                }
                match &condition {
                    Some(c) => Ok(bool_of(&c.eval(&env.child(&full))?) == Some(true)),
                    None => Ok(true),
                }
            };
            let emit = |row: Row, prefer_right: bool| -> R<Row> {
                if extra.is_empty() {
                    return Ok(row);
                }
                let mut row = row;
                let m = merged_values(&row, prefer_right)?;
                row.extend(m);
                Ok(row)
            };
            let lrows = left_run(env)?;
            let mut out = Vec::new();
            if correlated {
                for lrow in lrows {
                    let mut hit = false;
                    for rrow in right_run(env, &lrow)? {
                        let mut row = lrow.clone();
                        row.extend(rrow);
                        if matches(&row)? {
                            hit = true;
                            out.push(emit(row, false)?);
                        }
                    }
                    if !hit && side_left {
                        let mut row = lrow.clone();
                        row.extend(std::iter::repeat_n(Value::Null, right_width));
                        out.push(emit(row, false)?);
                    }
                }
                return Ok(out);
            }
            let rrows = right_run(env, &[])?;
            let mut matched_right = vec![false; rrows.len()];
            for lrow in &lrows {
                let mut hit = false;
                for (j, rrow) in rrows.iter().enumerate() {
                    let mut row = lrow.clone();
                    row.extend(rrow.iter().cloned());
                    if matches(&row)? {
                        hit = true;
                        matched_right[j] = true;
                        out.push(emit(row, prefer_right_side)?);
                    }
                }
                if !hit && side_left {
                    let mut row = lrow.clone();
                    row.extend(std::iter::repeat_n(Value::Null, right_width));
                    out.push(emit(row, false)?);
                }
            }
            if side_right {
                for (j, rrow) in rrows.into_iter().enumerate() {
                    if !matched_right[j] {
                        let mut row: Row = std::iter::repeat_n(Value::Null, left_width).collect();
                        row.extend(rrow);
                        out.push(emit(row, true)?);
                    }
                }
            }
            Ok(out)
        });
        Ok((new_data, run))
    }

    // --- paths through arrays (UNNEST arguments) -----------------------------------------------------------

    pub(crate) fn path_expr(&self, node: &Expr, cx: &Cx) -> R<CExpr> {
        let mut steps: Vec<PathStep> = Vec::new();
        let mut current = node;
        loop {
            match current {
                Expr::Nested(inner) => current = inner,
                Expr::FieldAccess { expr, field } if au::path_parts(current).is_none() => {
                    steps.push(PathStep::Field(field.value.clone()));
                    current = expr;
                }
                Expr::Subscript { expr, kind, index } => {
                    steps.push(PathStep::Sub(*kind, index.as_ref().clone()));
                    current = expr;
                }
                _ => break,
            }
        }
        steps.reverse();
        let root = if let Some(parts) = au::path_parts(current) {
            let mut found = None;
            for k in 1..=parts.len() {
                if let Some(r) = self.resolve(&parts[..k], &cx.scope)? {
                    let mut s: Vec<PathStep> = parts[k..]
                        .iter()
                        .map(|n| PathStep::Field(n.clone()))
                        .collect();
                    s.append(&mut steps);
                    steps = s;
                    found = Some(r);
                    break;
                }
            }
            let Some(r) = found else {
                return Err(anal(format!("Unrecognized name: {}", parts[0])));
            };
            self.checked(r)?
        } else {
            self.expr(current, cx)?
        };
        if steps.is_empty() {
            return Ok(root);
        }
        self.path_steps(root, &steps, cx)
    }

    fn path_steps(&self, root: CExpr, steps: &[PathStep], cx: &Cx) -> R<CExpr> {
        #[derive(Clone)]
        enum Op {
            Iter,
            Field(usize),
            Sub(CExpr, i64, bool),
            Spread,
        }
        let mut t = root.ty.clone();
        let mut plan: Vec<Op> = Vec::new();
        let mut through_array = false;
        for step in steps {
            match step {
                PathStep::Field(name) => {
                    if let EvalType::Array(elem) = &t {
                        if !elem.is_struct() {
                            return Err(anal(format!(
                                "Cannot access field {name} on a value with type {t}"
                            )));
                        }
                        plan.push(Op::Iter);
                        through_array = true;
                        t = (**elem).clone();
                    }
                    if !t.is_struct() {
                        return Err(anal(format!(
                            "Cannot access field {name} on a value with type {t}"
                        )));
                    }
                    let Some(i) = t.field_index(name)? else {
                        return Err(anal(format!("Field name {name} does not exist in {t}")));
                    };
                    plan.push(Op::Field(i));
                    t = t.fields()[i].1.clone();
                }
                PathStep::Sub(kind, index) => {
                    let EvalType::Array(elem) = &t else {
                        return Err(anal(format!(
                            "Element access using [] is not supported on values of type {t}"
                        )));
                    };
                    let mut position = self.expr(index, cx)?;
                    if position.lit == Lit::Null {
                        position = self.coerce(&position, &EvalType::Int64, "")?;
                    }
                    if position.ty != EvalType::Int64 {
                        return Err(anal(format!(
                            "Array element access with array position of type {} is not supported",
                            position.ty
                        )));
                    }
                    let (base, safe) = subscript_kind(*kind)?;
                    plan.push(Op::Sub(position, base, safe));
                    t = (**elem).clone();
                }
            }
        }
        let spread = through_array && t.is_array();
        let result_type = if spread {
            plan.push(Op::Spread);
            t
        } else if through_array {
            EvalType::array(t)
        } else {
            t
        };
        let root_f = root.f.clone();
        let plan = Rc::new(plan);
        fn go(value: Value, i: usize, plan: &[Op], env: &Env, out: &mut Vec<Value>) -> R<()> {
            if i == plan.len() {
                out.push(value);
                return Ok(());
            }
            match &plan[i] {
                Op::Iter => {
                    if let Value::Array(items) = value {
                        for x in items {
                            go(x, i + 1, plan, env, out)?;
                        }
                    }
                    Ok(())
                }
                Op::Field(k) => {
                    let next = match value {
                        Value::Struct(f) => {
                            f.into_iter().nth(*k).map(|(_, v)| v).unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    go(next, i + 1, plan, env, out)
                }
                Op::Sub(pos, base, safe) => {
                    let p = pos.eval(env)?;
                    let (Value::Array(items), Value::Int64(p)) = (&value, &p) else {
                        return go(Value::Null, i + 1, plan, env, out);
                    };
                    let k = *p - base;
                    if k < 0 || k as usize >= items.len() {
                        if !safe {
                            return Err(rt(format!("Array index {p} is out of bounds")));
                        }
                        return go(Value::Null, i + 1, plan, env, out);
                    }
                    go(items[k as usize].clone(), i + 1, plan, env, out)
                }
                Op::Spread => {
                    if let Value::Array(items) = value {
                        out.extend(items);
                    }
                    Ok(())
                }
            }
        }
        let starts_iter = matches!(plan.first(), Some(Op::Iter));
        Ok(CExpr::from_fn(result_type, move |env| {
            let top = root_f(env)?;
            if top.is_null() && starts_iter {
                return Ok(Value::Null);
            }
            let mut out = Vec::new();
            go(top, 0, &plan, env, &mut out)?;
            if !through_array {
                return Ok(out.pop().unwrap_or(Value::Null));
            }
            Ok(Value::Array(out))
        }))
    }

    pub(crate) fn checked(&self, value: CExpr) -> R<CExpr> {
        if value.ty.nested_array() {
            return Err(anal("Arrays of arrays are not supported"));
        }
        Ok(value)
    }

    // --- pipe syntax ---------------------------------------------------------------------------------------

    fn plan_rel(&self, plan: Plan) -> Rel {
        let cols: Vec<(Option<String>, usize, EvalType)> = plan
            .columns
            .iter()
            .enumerate()
            .map(|(i, (n, t))| (n.clone(), i, t.clone()))
            .collect();
        Rel {
            data: FromData {
                width: cols.len(),
                sources: vec![Source::columns(None, cols)],
                ..Default::default()
            },
            run: plan.run,
            ordered: plan.ordered,
        }
    }

    fn rel_plan(&self, rel: Rel) -> R<Plan> {
        let star = rel.data.star();
        let mut columns = Vec::new();
        let mut getters = Vec::new();
        for c in &star {
            let e = star_expr(c, 0);
            if e.ty.foreign() {
                return Err(unsup(format!(
                    "column of a type this evaluator does not compute with: {}",
                    e.ty
                )));
            }
            columns.push((c.name.clone(), e.ty.clone()));
            getters.push(e);
        }
        let inner = rel.run.clone();
        let identity = star
            .iter()
            .enumerate()
            .all(|(i, c)| c.slot == i && c.fields.is_empty())
            && star.len() == rel.data.width;
        let run: RowsFn = if identity {
            inner
        } else {
            Rc::new(move |env| {
                let rows = inner(env)?;
                let mut out = Vec::with_capacity(rows.len());
                for r in &rows {
                    let e = env.child(r);
                    out.push(getters.iter().map(|g| g.eval(&e)).collect::<R<Vec<_>>>()?);
                }
                Ok(out)
            })
        };
        Ok(Plan {
            columns,
            run,
            ordered: rel.ordered,
            value_table: false,
            col_exprs: None,
        })
    }

    fn pipe_start(&self, items: &[TableWithJoins], scope: &Rc<Scope>) -> R<Rel> {
        let (data, run) = self.compile_from_data(items, scope)?;
        Ok(Rel {
            data,
            run,
            ordered: false,
        })
    }

    fn rel_scope(&self, rel: &Rel, scope: &Rc<Scope>) -> Rc<Scope> {
        self.new_from_scope(rel.data.clone(), Some(scope.clone()))
    }

    /// The pipe input as one FROM item (its visible columns under one unnamed source).
    fn rel_item(&self, rel: Rel) -> R<Item> {
        let flat = self.flatten_rel(rel, &HashMap::new(), &HashSet::new(), None)?;
        let run = flat.run.clone();
        Ok(Item {
            sources: flat.data.sources.clone(),
            width: flat.data.width,
            run: Rc::new(move |env, _| run(env)),
            star: flat.data.star.clone(),
            correlated: false,
        })
    }

    fn item_rel(&self, item: Item) -> Rel {
        let run = item.run.clone();
        Rel {
            data: FromData {
                sources: item.sources,
                width: item.width,
                star: item.star,
                ..Default::default()
            },
            run: Rc::new(move |env| run(env, &[])),
            ordered: false,
        }
    }

    /// The Rel's visible columns as a fresh single unnamed source; every range variable name becomes blocked.
    fn flatten_rel(
        &self,
        rel: Rel,
        renames: &HashMap<String, String>,
        drops: &HashSet<String>,
        alias: Option<String>,
    ) -> R<Rel> {
        let mut blocked = rel.data.blocked.clone();
        for s in &rel.data.sources {
            if let Some(n) = &s.name {
                blocked.push(n.to_lowercase());
            }
        }
        let star = rel.data.star();
        let mut getters = Vec::new();
        let mut cols = Vec::new();
        for c in &star {
            let lowered = c.name.clone().unwrap_or_default().to_lowercase();
            if drops.contains(&lowered) {
                continue;
            }
            let e = star_expr(c, 0);
            let name = match renames.get(&lowered) {
                Some(n) => Some(n.clone()),
                None => c.name.clone(),
            };
            cols.push((name, getters.len(), e.ty.clone()));
            getters.push(e);
        }
        if cols.is_empty() {
            return Err(anal("Pipe operator would leave zero columns"));
        }
        let inner = rel.run.clone();
        let run: RowsFn = Rc::new(move |env| {
            let rows = inner(env)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in &rows {
                let e = env.child(r);
                out.push(getters.iter().map(|g| g.eval(&e)).collect::<R<Vec<_>>>()?);
            }
            Ok(out)
        });
        if let Some(a) = &alias {
            blocked.retain(|b| !b.eq_ignore_ascii_case(a));
        }
        Ok(Rel {
            data: FromData {
                width: cols.len(),
                sources: vec![Source::columns(alias, cols)],
                blocked,
                ..Default::default()
            },
            run,
            ordered: rel.ordered,
        })
    }

    fn pipe_order_limit(
        &self,
        rel: Rel,
        order_by: &[OrderByExpr],
        limit: Option<&Limit>,
        scope: &Rc<Scope>,
    ) -> R<Rel> {
        let s = self.rel_scope(&rel, scope);
        let cx = Cx::clause(s, "ORDER BY");
        let mut keys = Vec::new();
        for item in order_by {
            if item.collate.is_some() {
                return Err(unsup("ORDER BY ... COLLATE"));
            }
            if matches!(
                item.expr,
                Expr::Literal(Literal::Int(_) | Literal::Float(_))
            ) {
                return Err(unsup("pipe ORDER BY a column position"));
            }
            let desc = item.asc == Some(false);
            let nulls_first = item.nulls_first.unwrap_or(!desc);
            let key = self.expr(&item.expr, &cx)?;
            if !key.ty.comparable() {
                return Err(anal(format!(
                    "ORDER BY does not support expressions of type {}",
                    key.ty
                )));
            }
            keys.push((key, desc, nulls_first));
        }
        let limit_fn = self.limit(limit)?;
        let inner = rel.run.clone();
        let has_keys = !keys.is_empty();
        let spec: Vec<(bool, bool)> = keys.iter().map(|(_, d, n)| (*d, *n)).collect();
        let key_fns: Vec<CExpr> = keys.into_iter().map(|(k, _, _)| k).collect();
        let was_ordered = rel.ordered;
        let run: RowsFn = Rc::new(move |env| {
            let rows = inner(env)?;
            if !has_keys {
                return match &limit_fn {
                    Some(l) => l.apply(rows, env, None),
                    None => Ok(rows),
                };
            }
            let mut extended = Vec::with_capacity(rows.len());
            for row in rows {
                let ks = {
                    let e = env.child(&row);
                    key_fns.iter().map(|k| k.eval(&e)).collect::<R<Vec<_>>>()?
                };
                extended.push((row, ks));
            }
            let sorted = sort_items(extended, &spec)?;
            let (rows, ks): (Vec<Row>, Vec<Vec<Value>>) = sorted.into_iter().unzip();
            match &limit_fn {
                Some(l) => l.apply(rows, env, Some(&ks)),
                None => Ok(rows),
            }
        });
        Ok(Rel {
            data: rel.data,
            run,
            ordered: has_keys || (was_ordered && limit.is_some()),
        })
    }

    fn pipes(&self, mut rel: Rel, pipes: &[PipeOperator], scope: &Rc<Scope>) -> R<Rel> {
        let mut i = 0;
        while i < pipes.len() {
            let op = &pipes[i];
            i += 1;
            rel = match op {
                PipeOperator::Where(cond) => {
                    let s = self.rel_scope(&rel, scope);
                    let c = self.expr(cond, &Cx::clause(s, "WHERE"))?;
                    let c = self.as_bool(c, "WHERE")?;
                    let inner = rel.run.clone();
                    let run: RowsFn = Rc::new(move |env| {
                        let mut out = Vec::new();
                        for r in inner(env)? {
                            if bool_of(&c.eval(&env.child(&r))?) == Some(true) {
                                out.push(r);
                            }
                        }
                        Ok(out)
                    });
                    Rel {
                        data: rel.data,
                        run,
                        ordered: false,
                    }
                }
                PipeOperator::Select {
                    distinct,
                    select_as,
                    items,
                } => {
                    if select_as.is_some() {
                        return Err(unsup("pipe SELECT AS STRUCT/VALUE"));
                    }
                    let s = self.rel_scope(&rel, scope);
                    let parts = SelectParts {
                        distinct: *distinct,
                        select_as: None,
                        projection: items,
                        where_clause: None,
                        group_by: None,
                        having: None,
                        qualify: None,
                        windows: &[],
                        order_by: &[],
                        limit: None,
                        no_aggregates: Some("pipe SELECT"),
                    };
                    let plan = self.select_core(parts, s, rel.run.clone(), scope)?;
                    self.plan_rel(plan)
                }
                PipeOperator::Extend(items) | PipeOperator::Window(items) => {
                    self.pipe_extend(rel, items, scope)?
                }
                PipeOperator::Set(assignments) => {
                    let s = self.rel_scope(&rel, scope);
                    let cx = Cx::clause(s.clone(), "pipe SET");
                    let mut updates: Vec<(usize, CExpr)> = Vec::new();
                    let mut data = rel.data.clone();
                    for a in assignments {
                        if a.target.len() != 1 {
                            return Err(unsup("pipe SET of a field path"));
                        }
                        let name = &a.target[0].value;
                        if au::contains_window(&a.value) {
                            return Err(unsup("window function in pipe SET"));
                        }
                        let Some(r) = self.lookup(&s, std::slice::from_ref(name))? else {
                            return Err(anal(format!("Column {name} in pipe SET does not exist")));
                        };
                        if !r.fields.is_empty() || r.row_slots.is_some() {
                            return Err(unsup("pipe SET of a value-table field"));
                        }
                        let value = self.expr(&a.value, &cx)?;
                        set_slot_type(&mut data, r.slot, &value.ty);
                        updates.push((r.slot, value));
                    }
                    let inner = rel.run.clone();
                    let run: RowsFn = Rc::new(move |env| {
                        let mut out = Vec::new();
                        for r in inner(env)? {
                            let values = {
                                let e = env.child(&r);
                                updates
                                    .iter()
                                    .map(|(_, u)| u.eval(&e))
                                    .collect::<R<Vec<_>>>()?
                            };
                            let mut row = r;
                            for ((slot, _), v) in updates.iter().zip(values) {
                                row[*slot] = v;
                            }
                            out.push(row);
                        }
                        Ok(out)
                    });
                    let updated = Rel {
                        data,
                        run,
                        ordered: rel.ordered,
                    };
                    self.flatten_rel(updated, &HashMap::new(), &HashSet::new(), None)?
                }
                PipeOperator::Drop(cols) => {
                    let s = self.rel_scope(&rel, scope);
                    let mut drops = HashSet::new();
                    for c in cols {
                        if self.lookup(&s, std::slice::from_ref(&c.value))?.is_none() {
                            return Err(anal(format!(
                                "Column {} in pipe DROP does not exist",
                                c.value
                            )));
                        }
                        drops.insert(c.value.to_lowercase());
                    }
                    self.flatten_rel(rel, &HashMap::new(), &drops, None)?
                }
                PipeOperator::Rename(pairs) => {
                    let s = self.rel_scope(&rel, scope);
                    let mut renames = HashMap::new();
                    for (from, to) in pairs {
                        if self
                            .lookup(&s, std::slice::from_ref(&from.value))?
                            .is_none()
                        {
                            return Err(anal(format!(
                                "Column {} in pipe RENAME does not exist",
                                from.value
                            )));
                        }
                        renames.insert(from.value.to_lowercase(), to.value.clone());
                    }
                    self.flatten_rel(rel, &renames, &HashSet::new(), None)?
                }
                PipeOperator::As(alias) => self.flatten_rel(
                    rel,
                    &HashMap::new(),
                    &HashSet::new(),
                    Some(alias.value.clone()),
                )?,
                PipeOperator::Aggregate {
                    items,
                    group_by,
                    group_and_order,
                } => self.pipe_aggregate(rel, items, group_by, *group_and_order, scope)?,
                PipeOperator::Join(j) => {
                    let (data, run) = self.join(rel.data, rel.run, JoinStep::Join(j), scope)?;
                    Rel {
                        data,
                        run,
                        ordered: false,
                    }
                }
                PipeOperator::OrderBy(order) => {
                    let limit = match pipes.get(i) {
                        Some(PipeOperator::Limit(l)) => {
                            i += 1;
                            Some(l)
                        }
                        _ => None,
                    };
                    self.pipe_order_limit(rel, order, limit, scope)?
                }
                PipeOperator::Limit(l) => {
                    let ordered = rel.ordered;
                    let mut out = self.pipe_order_limit(rel, &[], Some(l), scope)?;
                    out.ordered = ordered;
                    out
                }
                PipeOperator::Distinct => {
                    let flat = self.flatten_rel(rel, &HashMap::new(), &HashSet::new(), None)?;
                    for (_, _, t) in &flat.data.sources[0].cols {
                        if !t.groupable() {
                            return Err(anal(format!(
                                "Column of type {t} cannot be used in DISTINCT"
                            )));
                        }
                    }
                    let inner = flat.run.clone();
                    let run: RowsFn = Rc::new(move |env| {
                        let mut seen = HashSet::new();
                        let mut rows = inner(env)?;
                        rows.retain(|r| seen.insert(row_key(r)));
                        Ok(rows)
                    });
                    Rel {
                        data: flat.data,
                        run,
                        ordered: false,
                    }
                }
                PipeOperator::SetOperation {
                    op,
                    quantifier,
                    mode,
                    corresponding,
                    queries,
                } => {
                    let mut plans = vec![self.rel_plan(rel)?];
                    for q in queries {
                        plans.push(self.query(q, scope)?);
                    }
                    let plan =
                        self.combine_plans(plans, *op, *quantifier, *mode, corresponding.as_ref())?;
                    self.plan_rel(plan)
                }
                PipeOperator::Assert { condition, payload } => {
                    let s = self.rel_scope(&rel, scope);
                    let cx = Cx::clause(s, "pipe ASSERT");
                    let c = self.as_bool(self.expr(condition, &cx)?, "ASSERT")?;
                    let mut texts = Vec::new();
                    for p in payload {
                        let e = self.expr(p, &cx)?;
                        texts.push(self.coerce(&e, &EvalType::String, "ASSERT payload")?);
                    }
                    let inner = rel.run.clone();
                    let run: RowsFn = Rc::new(move |env| {
                        let rows = inner(env)?;
                        for r in &rows {
                            let e = env.child(r);
                            if bool_of(&c.eval(&e)?) != Some(true) {
                                let mut msg = String::from("Assertion failed");
                                for t in &texts {
                                    if let Value::String(s) = t.eval(&e)? {
                                        msg.push_str(": ");
                                        msg.push_str(&s);
                                    }
                                }
                                return Err(rt(msg));
                            }
                        }
                        Ok(rows)
                    });
                    Rel {
                        data: rel.data,
                        run,
                        ordered: rel.ordered,
                    }
                }
                PipeOperator::Call { .. } => return Err(unsup("pipe CALL")),
                PipeOperator::TableSample(sample) => match self.sample_outcome(sample)? {
                    relational::Sampled::Everything => rel,
                    relational::Sampled::Nothing => Rel {
                        data: rel.data,
                        run: Rc::new(|_| Ok(Vec::new())),
                        ordered: false,
                    },
                },
                PipeOperator::Pivot {
                    aggregates,
                    value_column,
                    values,
                    alias,
                } => {
                    let base = self.rel_item(rel)?;
                    let item = self.pivot_item(
                        base,
                        aggregates,
                        value_column,
                        values,
                        alias.as_ref(),
                        scope,
                    )?;
                    self.item_rel(item)
                }
                PipeOperator::Unpivot {
                    include_nulls,
                    value_columns,
                    name_column,
                    columns,
                    alias,
                } => {
                    let base = self.rel_item(rel)?;
                    let item = self.unpivot_item(
                        base,
                        *include_nulls,
                        value_columns,
                        name_column,
                        columns,
                        alias.as_ref(),
                        scope,
                    )?;
                    self.item_rel(item)
                }
                PipeOperator::MatchRecognize { .. } => return Err(unsup("pipe MATCH_RECOGNIZE")),
                PipeOperator::Align { .. } => return Err(unsup("pipe ALIGN")),
            };
        }
        Ok(rel)
    }

    fn pipe_extend(&self, rel: Rel, items: &[SelectItem], scope: &Rc<Scope>) -> R<Rel> {
        let s = self.rel_scope(&rel, scope);
        let mut exprs: Vec<(&Expr, Option<String>)> = Vec::new();
        for it in items {
            match it {
                SelectItem::Expr { expr, alias } => exprs.push((
                    expr,
                    alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| expr.implicit_name()),
                )),
                _ => return Err(unsup("pipe EXTEND with *")),
            }
        }
        let mut aggs = Vec::new();
        let mut wins = Vec::new();
        for (e, _) in &exprs {
            au::collect(e, &mut aggs, &mut wins);
        }
        if !aggs.is_empty() {
            return Err(anal("Aggregate function not allowed in pipe EXTEND"));
        }
        let cx = Cx {
            no_agg: None,
            ..Cx::new(s.clone())
        };
        let base_width = rel.data.width;
        let mut specs = Vec::new();
        for (i, w) in wins.iter().enumerate() {
            let Expr::Function(f) = w else { unreachable!() };
            let spec = windows::compile_window(self, f, &cx)?;
            let t = spec.ty.clone();
            let slot = base_width + i;
            cx.replace.borrow_mut().insert(
                addr(w),
                CExpr::from_fn(t, move |env| Ok(env.row[slot].clone())),
            );
            specs.push(spec);
        }
        let mut new_cols = Vec::new();
        let mut values = Vec::new();
        let existing: HashSet<String> = rel
            .data
            .star()
            .iter()
            .filter_map(|c| c.name.as_ref().map(|n| n.to_lowercase()))
            .collect();
        for (k, (e, name)) in exprs.iter().enumerate() {
            let value = self.expr(e, &cx)?;
            if let Some(n) = name {
                if existing.contains(&n.to_lowercase()) {
                    return Err(unsup(format!(
                        "pipe EXTEND adding a column named like an existing one: {n}"
                    )));
                }
            }
            new_cols.push((name.clone(), base_width + k, value.ty.clone()));
            values.push(value);
        }
        let mut data = rel.data.clone();
        data.width = base_width + values.len();
        data.sources.push(Source::columns(None, new_cols.clone()));
        if let Some(star) = &mut data.star {
            star.extend(new_cols.iter().map(|(n, slot, t)| StarCol {
                name: n.clone(),
                slot: *slot,
                ty: t.clone(),
                fields: vec![],
            }));
        }
        let inner = rel.run.clone();
        let specs = Rc::new(specs);
        let run: RowsFn = Rc::new(move |env| {
            let mut rows = inner(env)?;
            if !specs.is_empty() {
                rows = windows::apply_windows(&specs, rows, env)?;
            }
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let computed = {
                    let e = env.child(&r);
                    values.iter().map(|v| v.eval(&e)).collect::<R<Vec<_>>>()?
                };
                let mut row = r;
                row.truncate(base_width);
                row.extend(computed);
                out.push(row);
            }
            Ok(out)
        });
        Ok(Rel {
            data,
            run,
            ordered: false,
        })
    }

    fn pipe_aggregate(
        &self,
        rel: Rel,
        items: &[kumosql_sql::PipeExprItem],
        group_by: &[kumosql_sql::PipeExprItem],
        group_and_order: bool,
        scope: &Rc<Scope>,
    ) -> R<Rel> {
        let mut projection = Vec::new();
        for g in group_by {
            projection.push(SelectItem::Expr {
                expr: g.expr.clone(),
                alias: g.alias.clone(),
            });
        }
        for a in items {
            if a.asc.is_some() || a.nulls_first.is_some() {
                return Err(unsup("pipe AGGREGATE item with an ordering suffix"));
            }
            projection.push(SelectItem::Expr {
                expr: a.expr.clone(),
                alias: a.alias.clone(),
            });
        }
        if projection.is_empty() {
            return Err(anal("pipe AGGREGATE needs at least one item"));
        }
        let group = if group_by.is_empty() {
            None
        } else {
            Some(GroupBy::Items(
                (1..=group_by.len())
                    .map(|i| GroupByItem::Expr(Expr::Literal(Literal::int(i as i64))))
                    .collect(),
            ))
        };
        let mut order = Vec::new();
        for (i, g) in group_by.iter().enumerate() {
            if group_and_order || g.asc.is_some() || g.nulls_first.is_some() {
                order.push(OrderByExpr {
                    expr: Expr::Literal(Literal::int(i as i64 + 1)),
                    collate: None,
                    asc: g.asc,
                    nulls_first: g.nulls_first,
                });
            }
        }
        // the aggregate items must be aggregates
        for a in items {
            if !au::contains_aggregate(&a.expr) {
                return Err(anal("pipe AGGREGATE items must be aggregate expressions"));
            }
        }
        let s = self.rel_scope(&rel, scope);
        let parts = SelectParts {
            distinct: false,
            select_as: None,
            projection: &projection,
            where_clause: None,
            group_by: group.as_ref(),
            having: None,
            qualify: None,
            windows: &[],
            order_by: &order,
            limit: None,
            no_aggregates: None,
        };
        let mut plan = self.select_core(parts, s, rel.run.clone(), scope)?;
        if group.is_none() {
            // make sure the stage aggregates even when no item names an aggregate directly
            plan.ordered = false;
        }
        Ok(self.plan_rel(plan))
    }
}

// ------------------------------------------------------------------------------------------------- pipe state

/// The current table of a pipe query: range variables and columns, and its rows.
pub(crate) struct Rel {
    pub data: FromData,
    pub run: RowsFn,
    pub ordered: bool,
}

/// The output names of a set operation by name and, per input, where each one sits.
type NameLayout = (Vec<String>, Vec<Vec<Option<usize>>>);

pub(crate) enum JoinStep<'q> {
    Comma(&'q TableFactor),
    Join(&'q Join),
}

#[derive(Clone)]
pub(crate) enum PathStep {
    Field(String),
    Sub(kumosql_sql::SubscriptKind, Expr),
}

fn set_slot_type(data: &mut FromData, slot: usize, t: &EvalType) {
    for s in &mut data.sources {
        for c in &mut s.cols {
            if c.1 == slot {
                c.2 = t.clone();
            }
        }
    }
    for (_, (s, ty)) in data.merged.iter_mut() {
        if *s == slot {
            *ty = t.clone();
        }
    }
    if let Some(star) = &mut data.star {
        for c in star {
            if c.slot == slot && c.fields.is_empty() {
                c.ty = t.clone();
            }
        }
    }
}

pub(crate) fn subscript_kind(kind: kumosql_sql::SubscriptKind) -> R<(i64, bool)> {
    use kumosql_sql::SubscriptKind as K;
    Ok(match kind {
        K::Offset => (0, false),
        K::Ordinal => (1, false),
        K::SafeOffset => (0, true),
        K::SafeOrdinal => (1, true),
        K::Plain => return Err(unsup("array subscript without OFFSET or ORDINAL")),
    })
}

// ------------------------------------------------------------------------------------------------- GROUP BY execution

pub(crate) struct GroupStage {
    pub items: Vec<CExpr>,
    pub sets: Vec<Vec<usize>>,
    pub aggs: Vec<AggSpec>,
    pub width: usize,
}

impl GroupStage {
    fn run(&self, rows: Vec<Row>, env: &Env) -> R<Vec<Row>> {
        let n_items = self.items.len();
        let mut keyed: Vec<(Row, Vec<Value>)> = Vec::with_capacity(rows.len());
        for row in rows {
            let values = {
                let e = env.child(&row);
                self.items
                    .iter()
                    .map(|i| i.eval(&e))
                    .collect::<R<Vec<_>>>()?
            };
            keyed.push((row, values));
        }
        let mut out = Vec::new();
        for active in &self.sets {
            let mut groups: IndexMap<Vec<Key>, (Vec<Value>, Vec<Row>)> = IndexMap::new();
            for (row, values) in &keyed {
                let key: Vec<Key> = active.iter().map(|i| group_key(&values[*i])).collect();
                groups
                    .entry(key)
                    .or_insert_with(|| (values.clone(), Vec::new()))
                    .1
                    .push(row.clone());
            }
            if groups.is_empty() && active.is_empty() {
                groups.insert(vec![], (vec![Value::Null; n_items], vec![]));
            }
            let mask: i64 = active.iter().fold(0, |m, i| m | (1 << i));
            for (_, (values, members)) in groups {
                let mut row: Row = (0..n_items)
                    .map(|i| {
                        if active.contains(&i) {
                            values[i].clone()
                        } else {
                            Value::Null
                        }
                    })
                    .collect();
                row.push(Value::Int64(mask));
                for spec in &self.aggs {
                    row.push(match (spec.compute)(&members, env) {
                        Ok(v) => v,
                        Err(EvalFailure::RuntimeError(m)) => aggregates::failed_value(m),
                        Err(other) => return Err(other),
                    });
                }
                out.push(row);
            }
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------------------------------------- helpers

fn run_ctes(entries: &[(usize, Plan)], i: usize, env: &Env, body: &RowsFn) -> R<Vec<Row>> {
    if i == entries.len() {
        return body(env);
    }
    let rows = (entries[i].1.run)(env)?;
    let frame = CteFrame {
        id: entries[i].0,
        rows: Rc::new(rows),
        parent: env.ctes,
    };
    let inner = Env {
        row: env.row,
        outer: env.outer,
        ctx: env.ctx,
        ctes: Some(&frame),
    };
    run_ctes(entries, i + 1, &inner, body)
}

fn set_references(body: &SetExpr, name: &str) -> bool {
    let q = Query::from_body(body.clone());
    au::references_table(&q, name)
}

/// The CTEs of a WITH RECURSIVE with each one after those it reads; a cycle between different CTEs is refused.
fn dependency_order(ctes: &[kumosql_sql::Cte]) -> R<Vec<usize>> {
    let names: Vec<String> = ctes.iter().map(|c| c.name.value.to_lowercase()).collect();
    let reads: Vec<Vec<usize>> = ctes
        .iter()
        .enumerate()
        .map(|(i, c)| {
            (0..ctes.len())
                .filter(|j| *j != i && au::references_table(&c.query, &names[*j]))
                .collect()
        })
        .collect();
    let mut ordered = Vec::new();
    let mut done = vec![false; ctes.len()];
    let mut visiting = vec![false; ctes.len()];
    fn visit(
        i: usize,
        reads: &[Vec<usize>],
        done: &mut [bool],
        visiting: &mut [bool],
        out: &mut Vec<usize>,
    ) -> R<()> {
        if done[i] {
            return Ok(());
        }
        if visiting[i] {
            return Err(unsup("mutually recursive CTEs"));
        }
        visiting[i] = true;
        for d in &reads[i] {
            visit(*d, reads, done, visiting, out)?;
        }
        visiting[i] = false;
        done[i] = true;
        out.push(i);
        Ok(())
    }
    for i in 0..ctes.len() {
        visit(i, &reads, &mut done, &mut visiting, &mut ordered)?;
    }
    Ok(ordered)
}

pub(crate) fn field_expr(value: &CExpr, index: usize) -> CExpr {
    let t = value.ty.fields()[index].1.clone();
    let f = value.f.clone();
    CExpr::from_fn(t, move |env| match f(env)? {
        Value::Struct(fields) => Ok(fields
            .into_iter()
            .nth(index)
            .map(|(_, v)| v)
            .unwrap_or(Value::Null)),
        Value::Null => Ok(Value::Null),
        other => Err(unsup(format!("field access on {other:?}"))),
    })
}

pub(crate) fn star_expr(star: &StarCol, depth: usize) -> CExpr {
    let slot = star.slot;
    let mut e = CExpr::from_fn(star.ty.clone(), move |env| {
        Ok(env.up(depth).row[slot].clone())
    });
    for i in &star.fields {
        e = field_expr(&e, *i);
    }
    e
}

fn shift(s: &Source, offset: usize) -> Source {
    Source {
        name: s.name.clone(),
        cols: s
            .cols
            .iter()
            .map(|(n, slot, t)| (n.clone(), slot + offset, t.clone()))
            .collect(),
        value_slot: s.value_slot.map(|v| v + offset),
        value_type: s.value_type.clone(),
    }
}

fn column_info(plan: &Plan, i: usize) -> Info {
    match &plan.col_exprs {
        Some(c) => c[i].info(),
        None => Info::Plain,
    }
}

fn merged_column(
    plans: &[Plan],
    positions: &[Vec<Option<usize>>],
    j: usize,
    t: &EvalType,
) -> CExpr {
    let all_null = plans.iter().zip(positions).all(|(p, pos)| {
        pos[j].is_some_and(|i| p.col_exprs.as_ref().is_some_and(|c| c[i].lit == Lit::Null))
    });
    if all_null {
        let mut n = CExpr::null();
        n.ty = t.clone();
        return n;
    }
    CExpr::from_fn(t.clone(), |_| Ok(Value::Null))
}

/// Convert a STRUCT value whose NULL-literal fields may have any type (they only ever hold NULL).
pub(crate) fn struct_converter(
    source: &EvalType,
    target: &EvalType,
    info: &Info,
) -> Rc<dyn Fn(Value, Zone) -> R<Value>> {
    enum Part {
        Keep,
        Nested(Rc<dyn Fn(Value, Zone) -> R<Value>>),
        Cast(EvalType),
    }
    let infos = match info {
        Info::Struct(i) => i.clone(),
        _ => vec![],
    };
    let mut parts = Vec::new();
    for (k, ((_, s), (_, t))) in source.fields().iter().zip(target.fields()).enumerate() {
        let i = infos.get(k).cloned().unwrap_or(Info::Plain);
        if i == Info::Null || s == t {
            parts.push(Part::Keep);
        } else if matches!(i, Info::Struct(_)) && s.is_struct() {
            parts.push(Part::Nested(struct_converter(s, t, &i)));
        } else {
            parts.push(Part::Cast(t.clone()));
        }
    }
    let names: Vec<Option<String>> = target.fields().iter().map(|(n, _)| n.clone()).collect();
    let target = target.clone();
    Rc::new(move |value, zone| {
        let Value::Struct(fields) = value else {
            return Ok(value);
        };
        let mut out = Vec::with_capacity(fields.len());
        for (((_, x), p), n) in fields.into_iter().zip(&parts).zip(&names) {
            let y = match p {
                _ if x.is_null() => Value::Null,
                Part::Keep => x,
                Part::Nested(f) => f(x, zone)?,
                Part::Cast(t) => v::cast(&x, t, zone)?,
            };
            out.push((n.clone(), y));
        }
        Ok(v::rename_struct(Value::Struct(out), &target))
    })
}

fn convert_row(converters: &[Option<EvalType>], row: Row, zone: Zone) -> R<Row> {
    if converters.iter().all(Option::is_none) {
        return Ok(row);
    }
    row.into_iter()
        .zip(converters)
        .map(|(x, c)| match c {
            Some(t) if !x.is_null() => v::cast(&x, t, zone),
            _ => Ok(x),
        })
        .collect()
}

fn combine(a: Vec<Row>, b: Vec<Row>, op: SetOperator, distinct: bool) -> Vec<Row> {
    if op == SetOperator::Union {
        let mut rows = a;
        rows.extend(b);
        if distinct {
            let mut seen = HashSet::new();
            rows.retain(|r| seen.insert(row_key(r)));
        }
        return rows;
    }
    let mut counts_b: HashMap<Vec<Key>, usize> = HashMap::new();
    for row in &b {
        *counts_b.entry(row_key(row)).or_default() += 1;
    }
    let mut out = Vec::new();
    if distinct {
        let mut seen = HashSet::new();
        for row in a {
            let key = row_key(&row);
            if seen.contains(&key) {
                continue;
            }
            let present = counts_b.get(&key).copied().unwrap_or(0) > 0;
            if (op == SetOperator::Intersect) == present {
                seen.insert(key);
                out.push(row);
            }
        }
        return out;
    }
    let mut used: HashMap<Vec<Key>, usize> = HashMap::new();
    for row in a {
        let key = row_key(&row);
        let k = used.entry(key.clone()).or_default();
        let count = counts_b.get(&key).copied().unwrap_or(0);
        let keep = if op == SetOperator::Intersect {
            *k < count
        } else {
            *k >= count
        };
        *k += 1;
        if keep {
            out.push(row);
        }
    }
    out
}

/// Sort `(item, keys)` pairs by their keys, each `(desc, nulls_first)` (stable).
pub(crate) fn sort_items<T>(
    items: Vec<(T, Vec<Value>)>,
    spec: &[(bool, bool)],
) -> R<Vec<(T, Vec<Value>)>> {
    let mut error: Option<EvalFailure> = None;
    let mut items = items;
    items.sort_by(|(_, a), (_, b)| {
        for ((x, y), (desc, nulls_first)) in a.iter().zip(b).zip(spec) {
            let o = match (x.is_null(), y.is_null()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => {
                    if *nulls_first {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                }
                (false, true) => {
                    if *nulls_first {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                }
                (false, false) => match v::compare(x, y) {
                    Ok(o) => {
                        if *desc {
                            o.reverse()
                        } else {
                            o
                        }
                    }
                    Err(e) => {
                        error.get_or_insert(e);
                        std::cmp::Ordering::Equal
                    }
                },
            };
            if o != std::cmp::Ordering::Equal {
                return o;
            }
        }
        std::cmp::Ordering::Equal
    });
    match error {
        Some(e) => Err(e),
        None => Ok(items),
    }
}

/// LIMIT / OFFSET, marking the result nondeterministic when the cut falls among rows of undetermined order.
pub(crate) struct LimitFn {
    pub count: Option<usize>,
    pub skip: usize,
}

impl LimitFn {
    pub fn apply(
        &self,
        rows: Vec<Row>,
        env: &Env,
        sort_keys: Option<&[Vec<Value>]>,
    ) -> R<Vec<Row>> {
        let n = rows.len();
        let end = match self.count {
            Some(c) => n.min(self.skip.saturating_add(c)),
            None => n,
        };
        if (self.skip > 0 || end < n)
            && n > 0
            && !cut_is_determined(&rows, self.skip, end, sort_keys)
        {
            env.ctx.nondet("LIMIT over rows of undetermined order");
        }
        if self.skip >= n || end <= self.skip {
            return Ok(vec![]);
        }
        Ok(rows[self.skip..end].to_vec())
    }
}

fn rows_identical(a: &Row, b: &Row) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_spelling(x, y))
}

fn keys_equal(a: &[Value], b: &[Value]) -> bool {
    row_key(a) == row_key(b)
}

/// Whether LIMIT/OFFSET keeps the same multiset of rows whatever order ties come in.
pub(crate) fn cut_is_determined(
    rows: &[Row],
    start: usize,
    end: usize,
    sort_keys: Option<&[Vec<Value>]>,
) -> bool {
    let Some(keys) = sort_keys else {
        return rows.windows(2).all(|w| rows_identical(&w[0], &w[1]));
    };
    for boundary in [start, end] {
        if boundary == 0 || boundary >= rows.len() {
            continue;
        }
        if !keys_equal(&keys[boundary - 1], &keys[boundary]) {
            continue;
        }
        let tied: Vec<&Row> = (0..rows.len())
            .filter(|i| keys_equal(&keys[*i], &keys[boundary]))
            .map(|i| &rows[i])
            .collect();
        if tied.windows(2).any(|w| !rows_identical(w[0], w[1])) {
            return false;
        }
    }
    true
}

/// The GROUP BY items met so far, deduplicated by signature.
struct Positions<'q, 'c, 'd> {
    c: &'c Compiler<'d>,
    items: &'c [SelItem<'q>],
    from_scope: &'c Rc<Scope>,
    nodes: Vec<GroupNode<'q>>,
    signatures: Vec<Sig>,
    named: HashMap<usize, usize>,
}

impl<'q> Positions<'q, '_, '_> {
    fn position(&mut self, n: &'q Expr) -> R<usize> {
        let resolved = self.c.group_item(n, self.items, self.from_scope)?;
        let (sig, node_addr) = match &resolved {
            GroupNode::Star(s) => (
                Sig::Col {
                    scope: self.from_scope.id,
                    slot: s.slot,
                    fields: s.fields.clone(),
                },
                None,
            ),
            GroupNode::Expr(e) => (
                self.c.signature(e, self.from_scope),
                if std::ptr::eq(*e, n) {
                    None
                } else {
                    Some(addr(e))
                },
            ),
        };
        for (i, s) in self.signatures.iter().enumerate() {
            if *s == sig && !s.is_unresolved() {
                if let Some(a) = node_addr {
                    self.named.insert(a, i);
                }
                return Ok(i);
            }
        }
        self.nodes.push(resolved);
        self.signatures.push(sig);
        if let Some(a) = node_addr {
            self.named.insert(a, self.nodes.len() - 1);
        }
        Ok(self.nodes.len() - 1)
    }
}

fn rollup_sets<'q>(es: &'q [Expr], pos: &mut Positions<'q, '_, '_>) -> R<Vec<Vec<usize>>> {
    let mut parts = Vec::new();
    for e in es {
        parts.push(set_items(e, pos)?);
    }
    Ok((0..=parts.len())
        .rev()
        .map(|k| parts[..k].concat())
        .collect())
}

fn cube_sets<'q>(es: &'q [Expr], pos: &mut Positions<'q, '_, '_>) -> R<Vec<Vec<usize>>> {
    let mut parts = Vec::new();
    for e in es {
        parts.push(set_items(e, pos)?);
    }
    if parts.len() > 12 {
        return Err(unsup("CUBE with too many items"));
    }
    let n = parts.len();
    let mut sets = Vec::new();
    for mask in (0..(1usize << n)).rev() {
        let mut chosen = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            if mask & (1 << (n - 1 - i)) != 0 {
                chosen.extend(p.iter().copied());
            }
        }
        sets.push(chosen);
    }
    Ok(sets)
}

fn set_items<'q>(e: &'q Expr, pos: &mut Positions<'q, '_, '_>) -> R<Vec<usize>> {
    match e {
        Expr::Tuple(items) => items.iter().map(|x| pos.position(x)).collect(),
        Expr::Nested(inner) => match inner.as_ref() {
            Expr::Tuple(items) => items.iter().map(|x| pos.position(x)).collect(),
            other => Ok(vec![pos.position(other)?]),
        },
        other => Ok(vec![pos.position(other)?]),
    }
}

/// The non-expression content of a node, for signatures.
fn shallow(e: &Expr) -> String {
    match e {
        Expr::Literal(l) => match l {
            Literal::Null => "null".into(),
            Literal::Bool(b) => format!("bool:{b}"),
            Literal::Int(t) => format!("int:{}", t.to_ascii_lowercase()),
            Literal::Float(t) => format!("float:{t}"),
            Literal::Numeric(t) => format!("numeric:{t}"),
            Literal::BigNumeric(t) => format!("bignumeric:{t}"),
            Literal::String(s) => format!("str:{:?}", s.value),
            Literal::Bytes(b) => format!("bytes:{:?}", b.value),
            Literal::Date(t) => format!("date:{t}"),
            Literal::Datetime(t) => format!("datetime:{t}"),
            Literal::Time(t) => format!("time:{t}"),
            Literal::Timestamp(t) => format!("timestamp:{t}"),
            Literal::Interval(i) => format!("interval:{}:{:?}", i.leading, i.trailing),
            Literal::Json(t) => format!("json:{t}"),
            Literal::Range { element, value } => format!("range:{element:?}:{value}"),
        },
        Expr::Parameter(p) => format!("param:{p:?}").to_lowercase(),
        Expr::UnaryOp { op, .. } => format!("unary:{op:?}"),
        Expr::BinaryOp { op, .. } => format!("binary:{op:?}"),
        Expr::IsNull { negated, .. } => format!("isnull:{negated}"),
        Expr::IsBool { value, negated, .. } => format!("isbool:{value:?}:{negated}"),
        Expr::IsDistinctFrom { negated, .. } => format!("distinct:{negated}"),
        Expr::InList { negated, list, .. } => format!("inlist:{negated}:{}", list.len()),
        Expr::InSubquery { negated, .. } => format!("insub:{negated}"),
        Expr::InUnnest { negated, .. } => format!("inunnest:{negated}"),
        Expr::Between { negated, .. } => format!("between:{negated}"),
        Expr::Like { negated, .. } => format!("like:{negated}"),
        Expr::LikeQuantified {
            negated,
            quantifier,
            ..
        } => format!("likeq:{negated}:{quantifier:?}"),
        Expr::Case {
            operand,
            branches,
            else_result,
        } => format!(
            "case:{}:{}:{}",
            operand.is_some(),
            branches.len(),
            else_result.is_some()
        ),
        Expr::Cast {
            data_type,
            safe,
            format,
            time_zone,
            ..
        } => format!(
            "cast:{data_type:?}:{safe}:{}:{}",
            format.is_some(),
            time_zone.is_some()
        ),
        Expr::Extract { time_zone, .. } => format!("extract:{}", time_zone.is_some()),
        Expr::Struct { fields, typed } => format!(
            "struct:{:?}:{typed:?}",
            fields
                .iter()
                .map(|f| f.alias.as_ref().map(|a| a.value.to_lowercase()))
                .collect::<Vec<_>>()
        ),
        Expr::Tuple(items) => format!("tuple:{}", items.len()),
        Expr::Array {
            element_type,
            elements,
            ..
        } => format!("array:{element_type:?}:{}", elements.len()),
        Expr::Subscript { kind, .. } => format!("subscript:{kind:?}"),
        Expr::FieldAccess { field, .. } => format!("field:{}", field.value.to_lowercase()),
        Expr::Function(f) => {
            let (name, safe) = au::function_name(f);
            let args: Vec<String> = f
                .args
                .iter()
                .map(|a| match a {
                    kumosql_sql::FunctionArg::Expr(_) => "e".to_string(),
                    other => format!("{other:?}"),
                })
                .collect();
            let over = match &f.over {
                None => "none".to_string(),
                Some(kumosql_sql::WindowType::Named(n)) => {
                    format!("named:{}", n.value.to_lowercase())
                }
                Some(kumosql_sql::WindowType::Spec(s)) => format!(
                    "spec:{:?}:{}:{:?}:{:?}",
                    s.base.as_ref().map(|b| b.value.to_lowercase()),
                    s.partition_by.len(),
                    s.order_by
                        .iter()
                        .map(|o| (o.asc, o.nulls_first))
                        .collect::<Vec<_>>(),
                    s.frame.as_ref().map(|fr| format!("{:?}", fr.units))
                ),
            };
            format!(
                "fn:{name}:{safe}:{args:?}:{}:{:?}:{}:{:?}:{}:{over}:{}",
                f.distinct,
                f.null_treatment,
                f.having
                    .as_ref()
                    .map(|h| h.max)
                    .map_or("-".into(), |m| m.to_string()),
                f.order_by
                    .iter()
                    .map(|o| (o.asc, o.nulls_first))
                    .collect::<Vec<_>>(),
                f.limit.is_some(),
                f.no_parens
            )
        }
        Expr::ScalarWith { bindings, .. } => format!(
            "with:{:?}",
            bindings
                .iter()
                .map(|(n, _)| n.value.to_lowercase())
                .collect::<Vec<_>>()
        ),
        Expr::Lambda { params, .. } => format!(
            "lambda:{:?}",
            params
                .iter()
                .map(|p| p.value.to_lowercase())
                .collect::<Vec<_>>()
        ),
        Expr::NamedArg { name, .. } => format!("named:{}", name.value.to_lowercase()),
        Expr::Nested(_) => "nested".into(),
        Expr::Default => "default".into(),
        Expr::Identifier(i) => format!("id:{}", i.value.to_lowercase()),
        Expr::CompoundIdentifier(p) => format!(
            "ids:{:?}",
            p.iter().map(|i| i.value.to_lowercase()).collect::<Vec<_>>()
        ),
        Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => "query".into(),
    }
}
