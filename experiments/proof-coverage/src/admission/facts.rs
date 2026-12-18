//! Projection of the provenance of the per-row facts the predicate solver
//! receives: `facts_for` and the WHERE and ON slots of `slots_select` in
//! `crates/kumosql-prover/src/smt.rs`, with `factor_aliases`,
//! `select_aliases` and the `null_supplied` family in
//! `crates/kumosql-prover/src/canonical.rs`.
//!
//! `JoinKind`, `TableFactor`, `TableWithJoins`, `Join`, `TableFactor::alias`,
//! `factor_aliases`, `select_aliases`, `null_supplied`,
//! `null_supplied_inside` and `null_supplied_nested` are pinned token for
//! token. `null_supplied_twj` is pinned with its join-kind match as a slot,
//! and the match is translated. `facts_for` is pinned with its NOT NULL guard
//! and its declared-type match as slots, and both are translated.
//! `slots_select` is pinned with these slots translated: the WHERE slot's
//! nullable set and its argument, the initial `extended` set of the ON slots,
//! the guard that filters `visible`, the nullable argument of the ON slots and
//! the join-kind match that extends `extended`. Every other change fails
//! closed.
use super::writes::{fields, unblock, variants};
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, ExprMatch, File, Pat, Stmt};

fn source(path: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(path)?)?)
}

/// Pin a function: its body must equal `expected`.
fn pin(file: &File, expected: syn::ItemFn) -> Result<()> {
    let name = expected.sig.ident.to_string();
    let body = function(file, "", &name, &text(&expected.sig))?;
    check(text(body) == text(expected.block), &name)
}

const KINDS: &[(&str, &str)] = &[
    ("Inner", "inner"),
    ("Left", "left"),
    ("Right", "right"),
    ("Full", "full"),
    ("Cross", "cross"),
];

/// A join-kind match whose arms extend `target` with the named lists: for
/// each kind, the Lean lists it adds, in order.
fn kind_match(m: &ExprMatch, target: &str, names: &[(&str, &str)]) -> Result<String> {
    let part = format!("{target} join-kind match");
    check(m.attrs.is_empty() && text(&m.expr) == "j . kind", &part)?;
    let mut added: Vec<Option<Vec<String>>> = vec![None; KINDS.len()];
    let mut closed = false;
    for arm in &m.arms {
        check(
            !closed && arm.attrs.is_empty() && arm.guard.is_none(),
            &part,
        )?;
        let mut lists = Vec::new();
        let stmts: Vec<Expr> = match unblock(&arm.body) {
            Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => b
                .block
                .stmts
                .iter()
                .map(|s| match s {
                    Stmt::Expr(e, Some(_)) => Ok(e.clone()),
                    _ => Err(format!("unsupported Rust in {part}")),
                })
                .collect::<std::result::Result<_, _>>()?,
            e => vec![e.clone()],
        };
        for e in &stmts {
            let t = text(e);
            let lean = names
                .iter()
                .find(|(rust, _)| t == format!("{target} . extend ({rust} . iter () . cloned ())"))
                .map(|(_, lean)| *lean)
                .ok_or_else(|| format!("unsupported Rust in {part}: {t}"))?;
            lists.push(lean.to_string());
        }
        let cases: Vec<&Pat> = match &arm.pat {
            Pat::Or(o) => o.cases.iter().collect(),
            p => vec![p],
        };
        for p in cases {
            if matches!(p, Pat::Wild(_)) {
                for slot in added.iter_mut().filter(|s| s.is_none()) {
                    *slot = Some(lists.clone());
                }
                closed = true;
                continue;
            }
            let t = text(p);
            let i = KINDS
                .iter()
                .position(|(rust, _)| t == format!("JoinKind :: {rust}"))
                .ok_or_else(|| format!("unsupported Rust in {part}: {t}"))?;
            check(added[i].is_none(), &part)?;
            added[i] = Some(lists.clone());
        }
    }
    let mut out = String::from("match k with");
    for ((_, lean), lists) in KINDS.iter().zip(added) {
        let lists = lists.ok_or_else(|| format!("unsupported Rust in {part}"))?;
        let rhs = if lists.is_empty() {
            "[]".to_string()
        } else {
            lists.join(" ++ ")
        };
        out.push_str(&format!("\n  | .{lean} => {rhs}"));
    }
    Ok(out)
}

/// A Boolean guard over named membership tests.
fn guard(e: &Expr, vocabulary: &[(&str, &str)], part: &str) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => guard(&p.expr, vocabulary, part),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", guard(&u.expr, vocabulary, part)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty() && matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) =>
        {
            Ok(format!(
                "({} {} {})",
                guard(&b.left, vocabulary, part)?,
                text(b.op),
                guard(&b.right, vocabulary, part)?
            ))
        }
        _ => {
            let t = text(e);
            if t == "true" || t == "false" {
                return Ok(t);
            }
            vocabulary
                .iter()
                .find(|(rust, _)| t == *rust)
                .map(|(_, lean)| format!("({lean})"))
                .ok_or_else(|| format!("unsupported Rust in {part}: {t}").into())
        }
    }
}

/// An expression from a fixed vocabulary.
fn word(e: &Expr, vocabulary: &[(&str, &str)], part: &str) -> Result<String> {
    let t = text(e);
    vocabulary
        .iter()
        .find(|(rust, _)| t == *rust)
        .map(|(_, lean)| lean.to_string())
        .ok_or_else(|| format!("unsupported Rust in {part}: {t}").into())
}

/// `texts.push(format!("..."))` with a single string literal: a diagnostic
/// that cannot touch the facts.
fn is_text_push(e: &Expr) -> bool {
    let Expr::MethodCall(c) = e else {
        return false;
    };
    let [Expr::Macro(m)] = c.args.iter().collect::<Vec<_>>().as_slice() else {
        return false;
    };
    c.attrs.is_empty()
        && c.method == "push"
        && c.turbofish.is_none()
        && text(&c.receiver) == "texts"
        && m.attrs.is_empty()
        && m.mac.path.is_ident("format")
        && syn::parse2::<syn::LitStr>(m.mac.tokens.clone()).is_ok()
}

/// The declared-type match of `facts_for`: for `integer` and `exact`, the
/// type names whose arm inserts the term, and whether the wildcard does.
fn type_match(m: &ExprMatch) -> Result<(String, String)> {
    let part = "facts_for type match";
    check(
        m.attrs.is_empty() && text(&m.expr) == "table . base_type_of (& c) . as_deref ()",
        part,
    )?;
    let mut literals: Vec<(String, bool, bool)> = Vec::new();
    let mut wild: Option<(bool, bool)> = None;
    for arm in &m.arms {
        check(
            wild.is_none() && arm.attrs.is_empty() && arm.guard.is_none(),
            part,
        )?;
        let stmts: Vec<&Stmt> = match unblock(&arm.body) {
            Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => {
                b.block.stmts.iter().collect()
            }
            _ => return Err(format!("unsupported Rust in {part}").into()),
        };
        let (mut integer, mut exact) = (false, false);
        for s in stmts {
            let Stmt::Expr(e, Some(_)) = s else {
                return Err(format!("unsupported Rust in {part}").into());
            };
            let t = text(e);
            match t.as_str() {
                "facts . integer . insert (term . clone ())"
                | "facts . integer . insert (term)" => integer = true,
                "facts . exact . insert (term . clone ())" | "facts . exact . insert (term)" => {
                    exact = true
                }
                _ if is_text_push(e) => {}
                _ => return Err(format!("unsupported Rust in {part}: {t}").into()),
            }
        }
        let cases: Vec<&Pat> = match &arm.pat {
            Pat::Or(o) => o.cases.iter().collect(),
            p => vec![p],
        };
        for p in cases {
            if matches!(p, Pat::Wild(_)) {
                wild = Some((integer, exact));
                continue;
            }
            let Pat::TupleStruct(ts) = p else {
                return Err(format!("unsupported Rust in {part}: {}", text(p)).into());
            };
            let elems: Vec<&Pat> = ts.elems.iter().collect();
            let ([Pat::Lit(lit)], true) = (elems.as_slice(), text(&ts.path) == "Some") else {
                return Err(format!("unsupported Rust in {part}: {}", text(p)).into());
            };
            let syn::Lit::Str(s) = &lit.lit else {
                return Err(format!("unsupported Rust in {part}").into());
            };
            let name = s.value();
            check(
                name.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    && literals.iter().all(|(n, _, _)| *n != name),
                part,
            )?;
            literals.push((name, integer, exact));
        }
    }
    let (wi, we) = wild.ok_or_else(|| format!("unsupported Rust in {part}"))?;
    let lean = |pick: fn(&(String, bool, bool)) -> bool, default: bool| {
        let mut out = String::new();
        for l in &literals {
            out.push_str(&format!("\n  | some {:?} => {}", l.0, pick(l)));
        }
        out.push_str(&format!("\n  | _ => {default}"));
        out
    };
    Ok((lean(|l| l.1, wi), lean(|l| l.2, we)))
}

/// The body of the last `for` loop of a block over `over` binding `pat`.
fn for_body<'a>(stmts: &'a [Stmt], pat: &str, over: &str) -> Result<&'a syn::Block> {
    stmts
        .iter()
        .rev()
        .find_map(|s| match s {
            Stmt::Expr(Expr::ForLoop(f), _)
                if text(&f.pat) == pat && text(&f.expr) == over && f.label.is_none() =>
            {
                Some(&f.body)
            }
            _ => None,
        })
        .ok_or_else(|| format!("unsupported Rust: missing for {pat} in {over}").into())
}

/// The initializer of `let <name>` among the statements.
fn init<'a>(stmts: &'a [Stmt], name: &str) -> Result<&'a Expr> {
    stmts
        .iter()
        .find_map(|s| match s {
            Stmt::Local(l) if text(&l.pat).trim_start_matches("mut ").starts_with(name) => {
                l.init.as_ref().map(|i| &*i.expr)
            }
            _ => None,
        })
        .ok_or_else(|| format!("unsupported Rust: missing let {name}").into())
}

/// The `match` statement among the statements.
fn match_stmt(stmts: &[Stmt]) -> Result<&ExprMatch> {
    let mut found = stmts.iter().filter_map(|s| match s {
        Stmt::Expr(Expr::Match(m), None) => Some(m),
        _ => None,
    });
    let m = found.next().ok_or("unsupported Rust: missing match")?;
    check(found.next().is_none(), "match")?;
    Ok(m)
}

/// The arguments of every call of `facts_for` in a block, in source order.
fn facts_calls(block: &syn::Block) -> Vec<Vec<Expr>> {
    #[derive(Default)]
    struct Find(Vec<Vec<Expr>>);
    impl<'a> syn::visit::Visit<'a> for Find {
        fn visit_expr_call(&mut self, node: &'a syn::ExprCall) {
            if text(&node.func) == "facts_for" {
                self.0.push(node.args.iter().cloned().collect());
            }
            syn::visit::visit_expr_call(self, node);
        }
    }
    let mut found = Find::default();
    syn::visit::Visit::visit_block(&mut found, block);
    found.0
}

pub fn run() -> Result<()> {
    let ast = source("crates/kumosql-sql/src/ast.rs")?;
    let canonical = source("crates/kumosql-prover/src/canonical.rs")?;
    let smt = source("crates/kumosql-prover/src/smt.rs")?;

    // The FROM shapes the projection reads.
    let kinds: Vec<&str> = KINDS.iter().map(|(rust, _)| *rust).collect();
    check(variants(&ast, "JoinKind")? == kinds, "JoinKind")?;
    // Field doc comments are not part of the shape.
    let factors: Vec<String> = variants(&ast, "TableFactor")?
        .into_iter()
        .map(|v| {
            v.replace(
                "# [doc = \" `WITH OFFSET [AS name]`: `Some(None)` without a name.\"] ",
                "",
            )
        })
        .collect();
    check(
        factors
            == [
                "Table { name : ObjectName , alias : Option < Ident > , system_time : Option < Expr > , sample : Option < TableSample > , }",
                "Derived { subquery : Box < Query > , alias : Option < Ident > , sample : Option < TableSample > , }",
                "Unnest { array : Box < Expr > , alias : Option < Ident > , with_offset : Option < Option < Ident > > , }",
                "TableFunction { function : Function , alias : Option < Ident > , }",
                "NestedJoin { table : Box < TableWithJoins > , alias : Option < Ident > , }",
                "Pivot { table : Box < TableFactor > , aggregates : Vec < ExprWithAlias > , value_column : Box < Expr > , values : Vec < ExprWithAlias > , alias : Option < Ident > , }",
                "Unpivot { table : Box < TableFactor > , include_nulls : Option < bool > , value_columns : Vec < Ident > , name_column : Ident , columns : Vec < UnpivotColumns > , alias : Option < Ident > , }",
                "MatchRecognize { table : Box < TableFactor > , spec : Box < MatchRecognize > , alias : Option < Ident > , }",
                "Align { table : Box < TableFactor > , spec : Box < Align > , alias : Option < Ident > , }",
            ],
        "TableFactor",
    )?;
    check(
        fields(&ast, "TableWithJoins")? == ["relation : TableFactor", "joins : Vec < Join >"],
        "TableWithJoins",
    )?;
    check(
        fields(&ast, "Join")?
            == [
                "kind : JoinKind",
                "natural : bool",
                "relation : TableFactor",
                "constraint : JoinConstraint",
            ],
        "Join",
    )?;
    let alias = function(
        &ast,
        "TableFactor",
        "alias",
        &text(quote!(fn alias(&self) -> Option<&Ident>)),
    )?;
    let expected: syn::Block = syn::parse_quote!({
        match self {
            TableFactor::Table { alias, .. }
            | TableFactor::Derived { alias, .. }
            | TableFactor::Unnest { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::Align { alias, .. } => alias.as_ref(),
        }
    });
    check(text(alias) == text(expected), "TableFactor::alias")?;

    // The aliases of FROM items and the NULL-supplied ones.
    pin(
        &canonical,
        syn::parse_quote!(
            pub(crate) fn factor_aliases(f: &TableFactor) -> Vec<String> {
                match f {
                    TableFactor::Unnest {
                        alias, with_offset, ..
                    } => alias
                        .iter()
                        .chain(with_offset.iter().flatten())
                        .map(|a| a.value.clone())
                        .collect(),
                    TableFactor::NestedJoin { table, .. } => {
                        let mut out = factor_aliases(&table.relation);
                        for j in &table.joins {
                            out.extend(factor_aliases(&j.relation));
                        }
                        out
                    }
                    other => other
                        .alias()
                        .map(|a| vec![a.value.clone()])
                        .unwrap_or_default(),
                }
            }
        ),
    )?;
    pin(
        &canonical,
        syn::parse_quote!(
            pub(crate) fn select_aliases(s: &Select) -> Vec<String> {
                let mut out = Vec::new();
                for t in &s.from {
                    out.extend(factor_aliases(&t.relation));
                    for j in &t.joins {
                        out.extend(factor_aliases(&j.relation));
                    }
                }
                out
            }
        ),
    )?;
    pin(
        &canonical,
        syn::parse_quote!(
            pub(crate) fn null_supplied(s: &Select) -> HashSet<String> {
                let mut out = HashSet::new();
                for t in &s.from {
                    null_supplied_twj(t, &mut out);
                }
                out
            }
        ),
    )?;
    pin(
        &canonical,
        syn::parse_quote!(
            pub(crate) fn null_supplied_inside(f: &TableFactor) -> HashSet<String> {
                let mut out = HashSet::new();
                null_supplied_nested(f, &mut out);
                out
            }
        ),
    )?;
    pin(
        &canonical,
        syn::parse_quote!(
            fn null_supplied_nested(f: &TableFactor, out: &mut HashSet<String>) {
                if let TableFactor::NestedJoin { table, .. } = f {
                    null_supplied_twj(table, out);
                }
            }
        ),
    )?;
    let twj = function(
        &canonical,
        "",
        "null_supplied_twj",
        &text(quote!(fn null_supplied_twj(t: &TableWithJoins, out: &mut HashSet<String>))),
    )?;
    let joins = for_body(&twj.stmts, "j", "& t . joins")?;
    let supplied = match_stmt(&joins.stmts)?;
    let expected: syn::Block = syn::parse_quote!({
        null_supplied_nested(&t.relation, out);
        let mut left = factor_aliases(&t.relation);
        for j in &t.joins {
            null_supplied_nested(&j.relation, out);
            let right = factor_aliases(&j.relation);
            #supplied
            left.extend(right);
        }
    });
    check(text(&twj) == text(expected), "null_supplied_twj")?;
    let supplied = kind_match(supplied, "out", &[("left", "left"), ("right", "right")])?;

    // The facts of a list of aliases.
    let facts = function(
        &smt,
        "",
        "facts_for",
        &text(quote!(
            fn facts_for(
                aliases_here: &[String],
                nullable: &HashSet<String>,
                aliases: &IndexMap<String, AliasInfo>,
                schema: Option<&ProverSchema>,
                rows: bool,
            ) -> (PredicateFacts, Vec<String>)
        )),
    )?;
    let aliases_loop = for_body(&facts.stmts, "alias", "aliases_here")?;
    let columns_loop = for_body(&aliases_loop.stmts, "c", "columns")?;
    let not_null = columns_loop
        .stmts
        .iter()
        .find_map(|s| match s {
            Stmt::Expr(Expr::If(i), None)
                if i.else_branch.is_none()
                    && text(&i.then_branch).starts_with("{ facts . not_null . insert") =>
            {
                Some(&*i.cond)
            }
            _ => None,
        })
        .ok_or("unsupported Rust: missing NOT NULL guard")?;
    let types = match_stmt(&columns_loop.stmts)?;
    let expected: syn::Block = syn::parse_quote!({
        let mut facts = PredicateFacts::default();
        let mut texts = Vec::new();
        let Some(schema) = schema else {
            return (facts, texts);
        };
        for alias in aliases_here {
            let Some(key) = aliases.get(alias).and_then(|a| a.table.clone()) else {
                continue;
            };
            let Some(table) = schema.tables.get(&key) else {
                continue;
            };
            let mut columns: Vec<String> = table.columns.clone();
            for c in table.types.keys().chain(table.not_null.iter()) {
                if !columns.contains(c) {
                    columns.push(c.clone());
                }
            }
            for c in columns {
                let term = expr_to_sql(&Expr::CompoundIdentifier(vec![
                    Ident::new(alias.clone()),
                    Ident::new(c.clone()),
                ]));
                if rows {
                    if let Some(t) = table.base_type_of(&c) {
                        facts.types.insert(term.clone(), t);
                    }
                }
                if #not_null {
                    facts.not_null.insert(term.clone());
                    texts.push(format!("{key}.{c} is NOT NULL (declared)"));
                }
                #types
            }
            if rows {
                crate::row_conditions::add_axioms(
                    &mut facts,
                    &key,
                    alias,
                    table,
                    nullable.contains(alias),
                );
            }
        }
        (facts, texts)
    });
    check(text(&facts) == text(expected), "facts_for")?;
    let not_null = guard(
        not_null,
        &[
            ("nullable . contains (alias)", "nullable.contains alias"),
            ("table . is_not_null (& c)", "isNotNull table c"),
        ],
        "facts_for NOT NULL guard",
    )?;
    let (integer, exact) = type_match(types)?;

    // The slots of one SELECT.
    let slots = function(
        &smt,
        "",
        "slots_select",
        &text(quote!(
            fn slots_select(
                s: &mut Select,
                aliases: &IndexMap<String, AliasInfo>,
                schema: Option<&ProverSchema>,
                out: &mut Vec<Slot>,
                n: &mut usize,
                rows: bool,
            )
        )),
    )?;
    let nullable = init(&slots.stmts, "nullable")?;
    let from = for_body(&slots.stmts, "t", "& mut s . from")?;
    let extended = init(&from.stmts, "extended")?;
    let on_joins = for_body(&from.stmts, "j", "& mut t . joins")?;
    let visible = init(&on_joins.stmts, "visible")?;
    let filter = {
        let mut found = None;
        let mut e = visible;
        while let Expr::MethodCall(c) = e {
            if c.method == "filter" {
                if let [Expr::Closure(f)] = c.args.iter().collect::<Vec<_>>().as_slice() {
                    found = Some(&*f.body);
                }
            }
            e = &c.receiver;
        }
        found.ok_or("unsupported Rust: missing visible filter")?
    };
    let extend = match_stmt(&on_joins.stmts)?;
    let calls = facts_calls(&slots);
    let [on_call, where_call] = calls.as_slice() else {
        return Err("unsupported Rust in slots_select facts_for calls".into());
    };
    let (on_nullable, where_nullable) = (&on_call[1], &where_call[1]);
    let expected: syn::Block = syn::parse_quote!({
        fn factors(
            f: &mut TableFactor,
            aliases: &IndexMap<String, AliasInfo>,
            schema: Option<&ProverSchema>,
            out: &mut Vec<Slot>,
            n: &mut usize,
            rows: bool,
        ) {
            match f {
                TableFactor::Derived { subquery, .. } => {
                    slots_query(subquery, aliases, schema, out, n, rows)
                }
                TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
                    factors(table, aliases, schema, out, n, rows);
                }
                TableFactor::NestedJoin { table, .. } => {
                    factors(&mut table.relation, aliases, schema, out, n, rows);
                    for j in &mut table.joins {
                        factors(&mut j.relation, aliases, schema, out, n, rows);
                    }
                }
                _ => {}
            }
        }
        for t in &mut s.from {
            factors(&mut t.relation, aliases, schema, out, n, rows);
            for j in &mut t.joins {
                factors(&mut j.relation, aliases, schema, out, n, rows);
            }
        }
        let nullable = #nullable;
        let here = select_aliases(s);
        let sources: Vec<(String, Option<String>)> = here
            .iter()
            .map(|a| (a.clone(), aliases.get(a).and_then(|i| i.table.clone())))
            .collect();
        for t in &mut s.from {
            let mut seen: Vec<String> = crate::canonical::factor_aliases(&t.relation);
            let mut extended: HashSet<String> = #extended;
            for j in &mut t.joins {
                let right = crate::canonical::factor_aliases(&j.relation);
                extended.extend(crate::canonical::null_supplied_inside(&j.relation));
                let visible: Vec<String> = seen
                    .iter()
                    .chain(&right)
                    .filter(|a| #filter)
                    .cloned()
                    .collect();
                if let JoinConstraint::On(e) = &mut j.constraint {
                    let (facts, texts) = facts_for(&visible, #on_nullable, aliases, schema, rows);
                    let expr = std::mem::replace(e, placeholder(n));
                    out.push(Slot {
                        kind: SlotKind::On,
                        expr,
                        facts,
                        fact_texts: texts,
                        sources: sources.clone(),
                    });
                }
                #extend
                seen.extend(right);
            }
        }
        let (facts, texts) = facts_for(&here, #where_nullable, aliases, schema, rows);
        let w = s
            .where_clause
            .take()
            .unwrap_or_else(|| crate::util::bool_lit(true));
        let projection_facts = (rows && !crate::util::is_true_lit(&w)).then(|| {
            let mut f = facts.clone();
            f.row_axioms.push(crate::logic::RowAxiom {
                label: None,
                scope: None,
                predicate: w.clone(),
                unknown_permitted: false,
                present_when: None,
            });
            f
        });
        out.push(Slot {
            kind: SlotKind::Where,
            expr: w,
            facts: facts.clone(),
            fact_texts: texts.clone(),
            sources: sources.clone(),
        });
        s.where_clause = Some(placeholder(n));
        if rows && s.group_by.is_none() && s.having.is_none() {
            let projection_facts = projection_facts.unwrap_or_else(|| facts.clone());
            for item in &mut s.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    continue;
                };
                if !crate::row_conditions::projection_eligible(expr) {
                    continue;
                }
                let taken = std::mem::replace(expr, placeholder(n));
                out.push(Slot {
                    kind: SlotKind::Projection,
                    expr: taken,
                    facts: projection_facts.clone(),
                    fact_texts: texts.clone(),
                    sources: sources.clone(),
                });
            }
        }
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(
                |i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)),
            );
        if aggregated {
            let h = s
                .having
                .take()
                .unwrap_or_else(|| crate::util::bool_lit(true));
            out.push(Slot {
                kind: SlotKind::Having,
                expr: h,
                facts: PredicateFacts::default(),
                fact_texts: Vec::new(),
                sources: sources.clone(),
            });
            s.having = Some(placeholder(n));
        }
        if let Some(q) = s.qualify.take() {
            out.push(Slot {
                kind: SlotKind::Qualify,
                expr: q,
                facts: PredicateFacts::default(),
                fact_texts: Vec::new(),
                sources,
            });
            s.qualify = Some(placeholder(n));
        }
    });
    check(text(&slots) == text(expected), "slots_select")?;
    let sets = [
        ("null_supplied (s)", "nullSupplied items"),
        ("HashSet :: new ()", "[]"),
    ];
    let nullable = word(nullable, &sets, "slots_select nullable")?;
    let extended = word(
        extended,
        &[
            (
                "crate :: canonical :: null_supplied_inside (& t . relation)",
                "nestedSupplied t.relation",
            ),
            ("HashSet :: new ()", "[]"),
        ],
        "slots_select extended",
    )?;
    let filter = guard(
        filter,
        &[("extended . contains (* a)", "extended.contains a")],
        "slots_select visible",
    )?;
    let arguments = [("& nullable", "nullable"), ("& HashSet :: new ()", "[]")];
    let on_nullable = word(on_nullable, &arguments, "slots_select ON facts")?;
    let where_nullable = word(where_nullable, &arguments, "slots_select WHERE facts")?;
    let extend = kind_match(extend, "extended", &[("seen", "seen"), ("right", "right")])?;

    println!(
        r#"/- Generated with --facts from crates/kumosql-prover/src/canonical.rs and crates/kumosql-prover/src/smt.rs. Do not edit. -/
namespace RustFacts

/-- `JoinKind`. -/
inductive Kind where
  | inner | left | right | full | cross
  deriving DecidableEq

/-- A `TableFactor`: a base table, an `UNNEST` with its alias and `WITH
    OFFSET` alias, a parenthesized join (`NestedJoin`, a `TableWithJoins` as
    its relation and its joins, each with its kind) or another item
    (`Derived`, `TableFunction`, `Pivot`, `Unpivot`, `MatchRecognize`,
    `Align`), each with its alias. -/
inductive Factor where
  | table (alias : Option String)
  | unnest (alias : Option String) (offset : Option (Option String))
  | nested (relation : Factor) (joins : List (Kind × Factor)) (alias : Option String)
  | other (alias : Option String)

/-- A `TableWithJoins` of a `FROM` clause. -/
structure Twj where
  relation : Factor
  joins : List (Kind × Factor)

mutual
/-- `factor_aliases`. -/
def Factor.aliases : Factor → List String
  | .unnest alias offset => alias.toList ++ (offset.bind id).toList
  | .nested relation joins _ => relation.aliases ++ joinAliases joins
  | .table alias => alias.toList
  | .other alias => alias.toList
/-- The loop of the `NestedJoin` arm of `factor_aliases`. -/
def joinAliases : List (Kind × Factor) → List String
  | [] => []
  | (_, f) :: js => f.aliases ++ joinAliases js
end

/-- `select_aliases`. -/
def selectAliases (items : List Twj) : List String :=
  items.flatMap fun t => t.relation.aliases ++ joinAliases t.joins

set_option linter.unusedVariables false in
/-- The join-kind match of `null_supplied_twj`: what a join adds to the
    NULL-supplied aliases, from the aliases to its left and its own. -/
def supplied (k : Kind) (left right : List String) : List String :=
  {supplied}

mutual
/-- `null_supplied_nested`, and `null_supplied_inside` of a factor: for a
    parenthesized join, `null_supplied_twj` of its `TableWithJoins`. -/
def nestedSupplied : Factor → List String
  | .nested relation joins _ => nestedSupplied relation ++ joinsSupplied relation.aliases joins
  | _ => []
/-- The loop of `null_supplied_twj`, with `left` the aliases so far. -/
def joinsSupplied : List String → List (Kind × Factor) → List String
  | _, [] => []
  | left, (k, f) :: js =>
    nestedSupplied f ++ supplied k left f.aliases ++ joinsSupplied (left ++ f.aliases) js
end

/-- `null_supplied_twj`. -/
def twjSupplied (relation : Factor) (joins : List (Kind × Factor)) : List String :=
  nestedSupplied relation ++ joinsSupplied relation.aliases joins

/-- `null_supplied`. -/
def nullSupplied (items : List Twj) : List String :=
  items.flatMap fun t => twjSupplied t.relation t.joins

set_option linter.unusedVariables false in
/-- The join-kind match of the ON slots of `slots_select`. -/
def extendedBy (k : Kind) (seen right : List String) : List String :=
  {extend}

set_option linter.unusedVariables false in
/-- The ON-slot loop of `slots_select` over one `TableWithJoins`: the
    `visible` aliases of each join, in order. -/
def onLoop : List String → List String → List (Kind × Factor) → List (List String)
  | _, _, [] => []
  | seen, extended, (k, f) :: js =>
    let right := f.aliases
    let extended := extended ++ nestedSupplied f
    let visible := (seen ++ right).filter fun a => {filter}
    visible :: onLoop (seen ++ right) (extended ++ extendedBy k seen right) js

/-- The facts `facts_for` supplies: NOT NULL, integer and exact terms, each
    an alias and a column. -/
structure Facts where
  notNull : List (String × String)
  integer : List (String × String)
  exact : List (String × String)

/-- The arms of the declared-type match of `facts_for` that insert an
    integer term. -/
def integerType : Option String → Bool{integer}

/-- The arms that insert an exact term. -/
def exactType : Option String → Bool{exact}

section
variable {{T : Type}} (keyOf : String → Option String) (tableOf : String → Option T)
  (columns : T → List String) (isNotNull : T → String → Bool) (baseType : T → String → Option String)

/-- The columns `facts_for` reads for each alias: the alias, its table and
    each column of the table. -/
def entries (here : List String) : List (String × T × String) :=
  here.flatMap fun alias =>
    match keyOf alias with
    | none => []
    | some key =>
      match tableOf key with
      | none => []
      | some table => (columns table).map fun c => (alias, table, c)

set_option linter.unusedVariables false in
/-- `facts_for`. -/
def factsFor (here nullable : List String) : Facts where
  notNull := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if {not_null} then some (alias, c) else none
  integer := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if integerType (baseType table c) then some (alias, c) else none
  exact := (entries keyOf tableOf columns here).filterMap fun (alias, table, c) =>
    if exactType (baseType table c) then some (alias, c) else none

set_option linter.unusedVariables false in
/-- The facts of the WHERE slot of a `SELECT`. -/
def whereFacts (items : List Twj) : Facts :=
  let nullable : List String := {nullable}
  factsFor keyOf tableOf columns isNotNull baseType (selectAliases items) {where_nullable}

set_option linter.unusedVariables false in
/-- The facts of the ON slot of each join of a `TableWithJoins`, with the
    `SELECT`'s NULL-supplied aliases. -/
def onFacts (items : List Twj) (t : Twj) : List Facts :=
  let nullable : List String := {nullable}
  (onLoop t.relation.aliases ({extended}) t.joins).map fun visible =>
    factsFor keyOf tableOf columns isNotNull baseType visible {on_nullable}
end

end RustFacts"#
    );
    Ok(())
}
