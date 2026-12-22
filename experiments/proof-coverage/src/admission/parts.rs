//! The children of each syntax node, as the walks in `kumosql-sql` read them.
//! `expr_walk.rs` lists them once, in the `part_walkers!` macro, and expands it
//! for shared borrows (`Part`, module `parts`) and mutable borrows (`PartMut`,
//! module `parts_mut`). Make the same substitutions here, parse the result as
//! plain Rust and match each function a walk can reach from a query or an
//! expression. Statement and DDL clauses are not reached from there and are
//! not read.
//!
//! A slot is one fragment a mutation control may change. `walkers` reports the
//! slots it found changed, and each projection translates the ones it models
//! and refuses the rest, so any other difference fails closed.
use super::{check, domain, text, Result};
use proc_macro2::{Delimiter, Group, Ident, Span, TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::BTreeSet;
use std::fs;
use syn::{Block, File, ImplItem, Item, Signature};

const SOURCE: &str = "crates/kumosql-sql/src/expr_walk.rs";

const MATCHER: &str = "($module:ident, $part:ident, $iter:ident, $exprs:ident, $($m:tt)?)";

/// One of the two expansions.
#[derive(Clone, Copy)]
pub struct Expansion {
    invocation: &'static str,
    part: &'static str,
    mutable: bool,
}

pub const SHARED: Expansion = Expansion {
    invocation: "parts, Part, iter, exprs,",
    part: "Part",
    mutable: false,
};
pub const MUTABLE: Expansion = Expansion {
    invocation: "parts_mut, PartMut, iter_mut, exprs_mut, mut",
    part: "PartMut",
    mutable: true,
};

/// The functions of `FUNCTIONS` a walk of a query reaches: all of them.
pub const QUERY: &[&str] = &[
    "query",
    "set_expr",
    "select",
    "items",
    "group_by",
    "group_item",
    "window",
    "order_by",
    "limit",
    "join",
    "table_with_joins",
    "factor",
    "pivot",
    "unpivot",
    "pipe",
    "function",
    "expr",
];

impl Expansion {
    /// The words of the invocation, in the order of the matcher.
    fn substitute(self, name: &str) -> Option<&'static str> {
        let index = ["module", "part", "iter", "exprs"]
            .iter()
            .position(|n| *n == name)?;
        self.invocation.split(',').map(str::trim).nth(index)
    }

    /// `$name` becomes its word and `$($m)?` becomes `mut` or nothing. Any
    /// other use of `$` is refused.
    fn expand(self, tokens: TokenStream) -> Result<TokenStream> {
        let error = || "unsupported Rust in part walker expansion".to_string();
        let mut out = Vec::new();
        let mut tokens = tokens.into_iter();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Punct(p) if p.as_char() == '$' => match tokens.next() {
                    Some(TokenTree::Ident(name)) => {
                        let word = self.substitute(&name.to_string()).ok_or_else(error)?;
                        out.push(TokenTree::Ident(Ident::new(word, Span::call_site())));
                    }
                    Some(TokenTree::Group(g))
                        if g.delimiter() == Delimiter::Parenthesis
                            && canonical(g.stream()) == " $ m " =>
                    {
                        match tokens.next() {
                            Some(TokenTree::Punct(q)) if q.as_char() == '?' => {}
                            _ => return Err(error().into()),
                        }
                        if self.mutable {
                            out.push(TokenTree::Ident(Ident::new("mut", Span::call_site())));
                        }
                    }
                    _ => return Err(error().into()),
                },
                TokenTree::Group(g) => {
                    let inner = self.expand(g.stream())?;
                    out.push(TokenTree::Group(Group::new(g.delimiter(), inner)));
                }
                other => out.push(other),
            }
        }
        Ok(out.into_iter().collect())
    }

    fn expand_str(self, source: &str) -> Result<TokenStream> {
        let tokens = source
            .parse::<TokenStream>()
            .map_err(|_| "unsupported Rust in part walker template")?;
        self.expand(tokens)
    }
}

/// The token sequence without spacing, to find a fragment inside a function.
fn canonical(tokens: TokenStream) -> String {
    fn push(tokens: TokenStream, out: &mut String) {
        for token in tokens {
            match token {
                TokenTree::Group(g) => {
                    let (open, close) = match g.delimiter() {
                        Delimiter::Parenthesis => ('(', ')'),
                        Delimiter::Brace => ('{', '}'),
                        Delimiter::Bracket => ('[', ']'),
                        Delimiter::None => (' ', ' '),
                    };
                    out.push(open);
                    out.push(' ');
                    push(g.stream(), out);
                    out.push(close);
                    out.push(' ');
                }
                other => {
                    out.push_str(&other.to_string());
                    out.push(' ');
                }
            }
        }
    }
    let mut out = String::from(" ");
    push(tokens, &mut out);
    out
}

/// The expansion of `part_walkers!`: the module of walker functions and the
/// `visit_parts` method.
struct Expanded {
    functions: Vec<(Vec<syn::Attribute>, Signature, Block)>,
}

fn walker_macro(file: &File) -> Result<TokenStream> {
    let error = "unsupported Rust in part_walkers";
    let mut definitions = Vec::new();
    let mut invocations = Vec::new();
    for item in &file.items {
        let Item::Macro(m) = item else { continue };
        if m.ident.as_ref().is_some_and(|n| n == "part_walkers") {
            check(
                m.mac.path.is_ident("macro_rules") && m.attrs.is_empty(),
                "part_walkers",
            )?;
            definitions.push(m.mac.tokens.clone());
        } else if m.mac.path.is_ident("part_walkers") {
            check(m.attrs.is_empty(), "part_walkers")?;
            invocations.push(canonical(m.mac.tokens.clone()));
        }
    }
    let expected: Vec<String> = [SHARED, MUTABLE]
        .iter()
        .map(|e| Ok(canonical(e.invocation.parse().map_err(|_| error)?)))
        .collect::<Result<_>>()?;
    check(invocations == expected, "part_walkers invocations")?;
    let [rules] = definitions.as_slice() else {
        return Err(error.into());
    };
    // exactly one rule: `(matcher) => { transcriber };`
    let rules: Vec<TokenTree> = rules.clone().into_iter().collect();
    let [TokenTree::Group(matcher), TokenTree::Punct(eq), TokenTree::Punct(gt), TokenTree::Group(body), TokenTree::Punct(semi)] =
        rules.as_slice()
    else {
        return Err(error.into());
    };
    let matcher = TokenStream::from(TokenTree::Group(matcher.clone()));
    check(
        canonical(matcher) == canonical(MATCHER.parse().map_err(|_| error)?)
            && eq.as_char() == '='
            && gt.as_char() == '>'
            && semi.as_char() == ';'
            && body.delimiter() == Delimiter::Brace,
        "part_walkers",
    )?;
    Ok(body.stream())
}

fn expanded(file: &File, expansion: Expansion) -> Result<Expanded> {
    let source = expansion.expand(walker_macro(file)?)?;
    let source: File = syn::parse2(source)?;
    let [Item::Mod(module), Item::Impl(methods)] = source.items.as_slice() else {
        return Err("unsupported Rust in part_walkers items".into());
    };
    let module_name = expansion.substitute("module").unwrap_or_default();
    check(module.ident == module_name, "part_walkers module")?;
    let Some((_, items)) = &module.content else {
        return Err("unsupported Rust in part_walkers module".into());
    };
    let mut functions = Vec::new();
    for item in items {
        match item {
            Item::Fn(f) => functions.push((f.attrs.clone(), f.sig.clone(), (*f.block).clone())),
            Item::Use(u) => check(
                u.attrs.is_empty() && text(&u.tree) == "super :: *",
                "part_walkers imports",
            )?,
            _ => return Err("unsupported Rust in part_walkers module".into()),
        }
    }
    let part = expansion.part;
    check(
        methods.trait_.is_none()
            && methods.attrs.is_empty()
            && text(&methods.self_ty) == format!("{part} < 'a >"),
        "part_walkers impl",
    )?;
    let [ImplItem::Fn(f)] = methods.items.as_slice() else {
        return Err("unsupported Rust in part_walkers impl".into());
    };
    functions.push((f.attrs.clone(), f.sig.clone(), f.block.clone()));
    Ok(Expanded { functions })
}

/// Match `visit_parts` and the walker functions `reached`, and return the
/// slots that hold their mutation. The `Part` enum of the expansion is checked
/// too, so that no kind of child appears unread.
pub fn walkers(expansion: Expansion, reached: &[&str]) -> Result<BTreeSet<&'static str>> {
    let file = syn::parse_file(&fs::read_to_string(SOURCE)?)?;
    let (m, part) = (if expansion.mutable { "mut " } else { "" }, expansion.part);
    let variants = [
        ("Statement", "Statement"),
        ("Query", "Query"),
        ("With", "With"),
        ("Select", "Select"),
        ("Factor", "TableFactor"),
        ("Expr", "Expr"),
        ("TableArg", "ObjectName"),
        ("Label", "Expr"),
    ]
    .map(|(variant, ty)| format!("{variant} (& 'a {m}{ty})"))
    .join(",");
    domain(&file, part, &variants)?;
    let source = expanded(&file, expansion)?;
    let mut mutated = BTreeSet::new();
    for name in std::iter::once("visit_parts").chain(reached.iter().copied()) {
        let found: Vec<_> = source
            .functions
            .iter()
            .filter(|(_, sig, _)| sig.ident == name)
            .collect();
        let [(attrs, sig, block)] = found.as_slice() else {
            return Err(format!("missing or ambiguous part walker {name}").into());
        };
        let actual = canonical(block.to_token_stream());
        let mut template = FUNCTIONS
            .iter()
            .find(|(f, _)| *f == name)
            .ok_or("missing walker template")?
            .1
            .to_string();
        for (slot, function, original, mutation) in SLOTS {
            if *function != name {
                continue;
            }
            let needle = canonical(expansion.expand_str(mutation)?);
            let code = if actual.contains(&needle) {
                mutated.insert(*slot);
                mutation
            } else {
                original
            };
            template = template.replace(&format!("@{slot}@"), code);
        }
        let expected: syn::ItemFn = syn::parse2(expansion.expand_str(&template)?)?;
        check(
            attrs
                .iter()
                .all(|a| a.path().is_ident("doc") || a.path().is_ident("inline"))
                && text(sig) == text(&expected.sig)
                && text(block) == text(&expected.block),
            &format!("{part} walker {name}"),
        )?;
    }
    Ok(mutated)
}

/// Refuse a changed slot the projection does not translate.
pub fn translated(
    projection: &str,
    mutated: &BTreeSet<&'static str>,
    slots: &[&str],
) -> Result<()> {
    check(
        mutated.iter().all(|slot| slots.contains(slot)),
        &format!("{projection} traversal"),
    )
}

/// The Lean text of one slot: `changed` when its mutation was found.
pub fn pick(
    mutated: &BTreeSet<&'static str>,
    slot: &str,
    original: &'static str,
    changed: &'static str,
) -> &'static str {
    if mutated.contains(slot) {
        changed
    } else {
        original
    }
}

/// Each function of the expanded module a walk from a query or an
/// expression can reach, as written in the macro. `@name@` marks a slot.
#[rustfmt::skip]
const FUNCTIONS: &[(&str, &str)] = &[
    ("visit_parts", r#"
fn visit_parts<B>(
    self,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match self {
        $part::Statement(s) => $module::statement(s, false, f),
        $part::Query(q) => $module::query(q, f),
        $part::With(w) => w
            .ctes
            .$iter()
            .try_for_each(|c| f($part::Query(& $($m)? c.query))),
        $part::Select(s) => $module::select(s, false, f),
        $part::Factor(t) => $module::factor(t, f),
        $part::Expr(e) => $module::expr(e, f),
        $part::TableArg(_) => ControlFlow::Continue(()),
        $part::Label(e) => f($part::Expr(e)),
    }
}
"#),
    ("query", r#"
fn query<'a, B>(
    q: &'a $($m)? Query,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let Some(with) = & $($m)? q.with {
        f($part::With(with))?;
    }
    set_expr(& $($m)? q.body, f)?;
    @orders@
    if let Some(l) = & $($m)? q.limit {
        @limit@
    }
    q.pipes.$iter().try_for_each(|p| pipe(p, f))
}
"#),
    ("set_expr", r#"
fn set_expr<'a, B>(
    body: &'a $($m)? SetExpr,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        SetExpr::Select(s) => f($part::Select(s)),
        SetExpr::Query(q) => f($part::Query(q)),
        SetExpr::SetOperation { left, right, .. } => {
            @rhs_set@
        }
        SetExpr::From(from) => {
            from.$iter().try_for_each(|t| table_with_joins(t, f))
        }
    }
}
"#),
    ("select", r#"
fn select<'a, B>(
    s: &'a $($m)? Select,
    written_order: bool,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    items(& $($m)? s.projection, f)?;
    for t in & $($m)? s.from {
        table_with_joins(t, f)?;
    }
    if let Some(e) = & $($m)? s.where_clause {
        f($part::Expr(e))?;
    }
    let (written, deferred) = if written_order {
        (Some(& $($m)? s.group_by), None)
    } else {
        (None, Some(& $($m)? s.group_by))
    };
    if let Some(g) = written {
        group_by(g, f)?;
    }
    for e in s.having.$iter()@qualify@ {
        f($part::Expr(e))?;
    }
    if let Some(g) = deferred {
        group_by(g, f)?;
    }
    @windows@
        .try_for_each(|w| window(& $($m)? w.spec, f))
}
"#),
    ("items", r#"
fn items<'a, B>(
    items: &'a $($m)? [SelectItem],
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for item in items {
        let options = match item {
            SelectItem::Expr { expr, .. } => {
                f($part::Expr(expr))?;
                continue;
            }
            SelectItem::Wildcard(options) => options,
            SelectItem::QualifiedWildcard { qualifier, options } => {
                @qualifier@
                options
            }
        };
        for r in & $($m)? options.replace {
            @replace@
        }
    }
    ControlFlow::Continue(())
}
"#),
    ("group_by", r#"
fn group_by<'a, B>(
    group_by: &'a $($m)? Option<GroupBy>,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match group_by {
        Some(GroupBy::Items(items)) => {
            items.$iter().try_for_each(|i| group_item(i, f))
        }
        Some(GroupBy::All) | None => ControlFlow::Continue(()),
    }
}
"#),
    ("group_item", r#"
fn group_item<'a, B>(
    item: &'a $($m)? GroupByItem,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match item {
        GroupByItem::Expr(e) => f($part::Expr(e)),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            es.$iter().try_for_each(|e| f($part::Expr(e)))
        }
        GroupByItem::GroupingSets(sets) => {
            @nested@
        }
        GroupByItem::Empty => ControlFlow::Continue(()),
    }
}
"#),
    ("window", r#"
fn window<'a, B>(
    spec: &'a $($m)? WindowSpec,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for e in @partition@ {
        f($part::Expr(e))?;
    }
    order_by(& $($m)? spec.order_by, f)?;
    if let Some(frame) = & $($m)? spec.frame {
        for bound in std::iter::once(& $($m)? frame.start)@ends@ {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                f($part::Expr(e))?;
            }
        }
    }
    ControlFlow::Continue(())
}
"#),
    ("order_by", r#"
fn order_by<'a, B>(
    orders: &'a $($m)? [OrderByExpr],
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for o in orders {
        f($part::Expr(& $($m)? o.expr))?;
        if let Some(collate) = & $($m)? o.collate {
            @collation@
        }
    }
    ControlFlow::Continue(())
}
"#),
    ("limit", r#"
fn limit<'a, B>(
    limit: &'a $($m)? Limit,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f($part::Expr(& $($m)? limit.count))?;
    match & $($m)? limit.offset {
        @offset@
        None => ControlFlow::Continue(()),
    }
}
"#),
    ("join", r#"
fn join<'a, B>(
    join: &'a $($m)? Join,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f($part::Factor(& $($m)? join.relation))?;
    match & $($m)? join.constraint {
        JoinConstraint::On(e) => f($part::Expr(e)),
        JoinConstraint::Using(_) | JoinConstraint::None => ControlFlow::Continue(()),
    }
}
"#),
    ("table_with_joins", r#"
fn table_with_joins<'a, B>(
    t: &'a $($m)? TableWithJoins,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    f($part::Factor(& $($m)? t.relation))?;
    t.joins.$iter().try_for_each(|j| join(j, f))
}
"#),
    ("factor", r#"
fn factor<'a, B>(
    factor: &'a $($m)? TableFactor,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match factor {
        TableFactor::Table { system_time, sample, .. } => {
            @times@
            if let Some(s) = sample {
                f($part::Expr(& $($m)? s.size))?;
            }
        }
        TableFactor::Derived { subquery, sample, .. } => {
            @sample@
        }
        TableFactor::Unnest { array, .. } => f($part::Expr(array))?,
        TableFactor::TableFunction { function: call, .. } => function(call, f)?,
        TableFactor::NestedJoin { table, .. } => table_with_joins(table, f)?,
        TableFactor::Pivot { table, aggregates, value_column, values, .. } => {
            f($part::Factor(table))?;
            pivot(aggregates, values, value_column, f)?;
        }
        TableFactor::Unpivot { table, columns, .. } => {
            f($part::Factor(table))?;
            unpivot(columns, f)?;
        }
        TableFactor::MatchRecognize { table, spec, .. } => {
            f($part::Factor(table))?;
            spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))?;
        }
        TableFactor::Align { table, spec, .. } => {
            f($part::Factor(table))?;
            spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))?;
        }
    }
    ControlFlow::Continue(())
}
"#),
    ("pivot", r#"
fn pivot<'a, B>(
    aggregates: &'a $($m)? [ExprWithAlias],
    values: &'a $($m)? [ExprWithAlias],
    value_column: &'a $($m)? Expr,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for a in aggregates.$iter()@values@ {
        f($part::Expr(& $($m)? a.expr))?;
    }
    f($part::Expr(value_column))
}
"#),
    ("unpivot", r#"
fn unpivot<'a, B>(
    columns: &'a $($m)? [UnpivotColumns],
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    columns
        .$iter()
        @keys@
        .try_for_each(|e| f($part::Label(e)))
}
"#),
    ("pipe", r#"
fn pipe<'a, B>(
    pipe: &'a $($m)? PipeOperator,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match pipe {
        PipeOperator::Where(e) => f($part::Expr(e)),
        PipeOperator::Select { items: list, .. }
        | PipeOperator::Extend(list)
        | PipeOperator::Window(list) => items(list, f),
        PipeOperator::Set(assignments) => assignments
            .$iter()
            .try_for_each(|a| f($part::Expr(& $($m)? a.value))),
        PipeOperator::Aggregate { items, group_by, .. } => items
            .$iter()
            .chain(group_by.$iter())
            .try_for_each(|i| f($part::Expr(& $($m)? i.expr))),
        PipeOperator::Join(j) => join(j, f),
        PipeOperator::OrderBy(orders) => order_by(orders, f),
        PipeOperator::Limit(l) => limit(l, f),
        PipeOperator::SetOperation { queries, .. } => {
            queries.$iter().try_for_each(|q| f($part::Query(q)))
        }
        PipeOperator::Call { function: call, .. } => function(call, f),
        PipeOperator::TableSample(s) => f($part::Expr(& $($m)? s.size)),
        PipeOperator::Pivot { aggregates, value_column, values, .. } => {
            pivot(aggregates, values, value_column, f)
        }
        PipeOperator::Unpivot { columns, .. } => unpivot(columns, f),
        PipeOperator::Assert { condition, payload } => {
            f($part::Expr(condition))?;
            @payload@.try_for_each(|e| f($part::Expr(e)))
        }
        PipeOperator::MatchRecognize { spec, .. } => {
            spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))
        }
        PipeOperator::Align { spec, .. } => {
            spec.$exprs().into_iter().try_for_each(|e| f($part::Expr(e)))
        }
        PipeOperator::Drop(_)
        | PipeOperator::Rename(_)
        | PipeOperator::As(_)
        | PipeOperator::Distinct => ControlFlow::Continue(()),
    }
}
"#),
    ("function", r#"
fn function<'a, B>(
    call: &'a $($m)? Function,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for arg in & $($m)? call.args {
        match arg {
            FunctionArg::Expr(e) => f($part::Expr(e))?,
            FunctionArg::Table(name) => f($part::TableArg(name))?,
            FunctionArg::Wildcard | FunctionArg::Model(_) => {}
        }
    }
    if let Some(h) = & $($m)? call.having {
        f($part::Expr(& $($m)? h.expr))?;
    }
    order_by(& $($m)? call.order_by, f)?;
    if let Some(l) = & $($m)? call.limit {
        f($part::Expr(l))?;
    }
    match & $($m)? call.over {
        @over@
        _ => ControlFlow::Continue(()),
    }
}
"#),
    ("expr", r#"
fn expr<'a, B>(
    e: &'a $($m)? Expr,
    f: &mut impl FnMut($part<'a>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Default => ControlFlow::Continue(()),
        Expr::Literal(Literal::Interval(i)) => f($part::Expr(& $($m)? i.value)),
        Expr::Literal(_) => ControlFlow::Continue(()),
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
            f($part::Query(q))
        }
        Expr::InSubquery { expr, subquery, .. } => {
            f($part::Expr(expr))?;
            f($part::Query(subquery))
        }
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Nested(expr)
        | Expr::FieldAccess { expr, .. }
        | Expr::NamedArg { value: expr, .. }
        | Expr::Lambda { body: expr, .. } => f($part::Expr(expr)),
        @binary@
        | Expr::IsDistinctFrom { left: a, right: b, .. }
        | Expr::InUnnest { expr: a, array: b, .. }
        | Expr::Like { expr: a, pattern: b, .. }
        | Expr::Subscript { expr: a, index: b, .. } => {
            f($part::Expr(a))?;
            f($part::Expr(b))
        }
        Expr::InList { expr, list, .. } => {
            f($part::Expr(expr))?;
            list.$iter().try_for_each(|e| f($part::Expr(e)))
        }
        Expr::Between { expr, low, high, .. } => {
            [expr, low, high].into_iter().try_for_each(|e| f($part::Expr(e)))
        }
        Expr::LikeQuantified { expr, patterns, .. } => {
            f($part::Expr(expr))?;
            match patterns {
                LikePatterns::List(list) => {
                    list.$iter().try_for_each(|e| f($part::Expr(e)))
                }
                LikePatterns::Unnest(e) => f($part::Expr(e)),
                LikePatterns::Subquery(q) => f($part::Query(q)),
            }
        }
        Expr::Case { operand, branches, else_result } => {
            if let Some(e) = operand {
                f($part::Expr(e))?;
            }
            for b in branches {
                f($part::Expr(& $($m)? b.condition))?;
                @result@
            }
            else_result.$iter().try_for_each(|e| f($part::Expr(e)))
        }
        Expr::Cast { expr, format, time_zone, .. } => {
            f($part::Expr(expr))?;
            @zones@
                .try_for_each(|e| f($part::Expr(e)))
        }
        Expr::Extract { part, expr, time_zone } => {
            f($part::Expr(part))?;
            @zone@.try_for_each(|e| f($part::Expr(e)))
        }
        Expr::Struct { fields, .. } => fields
            .$iter()
            .try_for_each(|x| f($part::Expr(& $($m)? x.expr))),
        Expr::Tuple(items) | Expr::Array { elements: items, .. } => {
            items.$iter().try_for_each(|e| f($part::Expr(e)))
        }
        Expr::Function(call) => function(call, f),
        Expr::ScalarWith { bindings, body } => {
            bindings.$iter().try_for_each(|(_, e)| f($part::Expr(e)))?;
            f($part::Expr(body))
        }
    }
}
"#),
];

/// The fragments a mutation control may change: slot name, function, the
/// source fragment and its mutation. A projection that does not translate a
/// slot must refuse its mutation.
#[rustfmt::skip]
const SLOTS: &[(&str, &str, &str, &str)] = &[
    ("collation", "order_by",
        r#"f($part::Expr(collate))?;"#,
        r#"let _ = collate;"#),
    ("offset", "limit",
        r#"Some(offset) => f($part::Expr(offset)),"#,
        r#"Some(offset) => { let _ = offset; ControlFlow::Continue(()) }"#),
    ("partition", "window",
        r#"& $($m)? spec.partition_by"#,
        r#"spec.partition_by.$iter().take(0)"#),
    ("ends", "window",
        r#".chain(frame.end.$iter())"#,
        r#".chain(frame.end.$iter().take(0))"#),
    ("over", "function",
        r#"Some(WindowType::Spec(spec)) => window(spec, f),"#,
        r#"Some(WindowType::Spec(spec)) => { let _ = spec; ControlFlow::Continue(()) }"#),
    ("qualifier", "items",
        r#"f($part::Expr(qualifier))?;"#,
        r#"let _ = qualifier;"#),
    ("replace", "items",
        r#"f($part::Expr(& $($m)? r.expr))?;"#,
        r#"let _ = & $($m)? r.expr;"#),
    ("nested", "group_item",
        r#"sets.$iter().try_for_each(|i| group_item(i, f))"#,
        r#"sets.$iter().try_for_each(|i| { let _ = i; ControlFlow::Continue(()) })"#),
    ("values", "pivot",
        r#".chain(values.$iter())"#,
        r#".chain(values.$iter().take(0))"#),
    ("keys", "unpivot",
        r#".flat_map(|c| c.alias.$iter())"#,
        r#".flat_map(|c| c.alias.$iter().take(0))"#),
    ("times", "factor",
        r#"if let Some(e) = system_time { f($part::Expr(e))?; }"#,
        r#"if let Some(e) = system_time { let _ = e; }"#),
    ("sample", "factor",
        r#"f($part::Query(subquery))?; if let Some(s) = sample { f($part::Expr(& $($m)? s.size))?; }"#,
        r#"f($part::Query(subquery))?; if let Some(s) = sample { let _ = & $($m)? s.size; }"#),
    ("qualify", "select",
        r#".chain(s.qualify.$iter())"#,
        r#".chain(s.qualify.$iter().take(0))"#),
    ("windows", "select",
        r#"s.window .$iter()"#,
        r#"s.window .$iter().take(0)"#),
    ("rhs_set", "set_expr",
        r#"set_expr(left, f)?; set_expr(right, f)"#,
        r#"set_expr(left, f)?; let _ = right; ControlFlow::Continue(())"#),
    ("payload", "pipe",
        r#"payload.$iter()"#,
        r#"payload.$iter().take(0)"#),
    ("orders", "query",
        r#"order_by(& $($m)? q.order_by, f)?;"#,
        r#"let _ = & $($m)? q.order_by;"#),
    ("limit", "query",
        r#"limit(l, f)?;"#,
        r#"let _ = l;"#),
    ("binary", "expr",
        r#"Expr::BinaryOp { left: a, right: b, .. }"#,
        r#"Expr::BinaryOp { left, .. } => f($part::Expr(left)), Expr::BinaryOp { left: a, right: b, .. }"#),
    ("result", "expr",
        r#"f($part::Expr(& $($m)? b.result))?;"#,
        r#"let _ = & $($m)? b.result;"#),
    ("zones", "expr",
        r#"format .$iter() .chain(time_zone.$iter())"#,
        r#"format .$iter() .chain(time_zone.$iter().take(0))"#),
    ("zone", "expr",
        r#"f($part::Expr(expr))?; time_zone.$iter()"#,
        r#"f($part::Expr(expr))?; time_zone.$iter().take(0)"#),
];
