//! Decision projection of `fd_rewrite::simplify_query`: the passes that drop
//! grouping, DISTINCT and PARTITION BY items and that rewrite MIN and
//! ANY_VALUE as MAX. Every function on the path is matched token for token
//! against the template below. Only the slots, the decisions the passes take,
//! are translated; any other change fails closed. `ORDERABLE`, `KeyComparison`
//! and `Representative` are read from the source. The FD closure, the
//! comparison of a column, the resolution of an item to a column and the rest
//! of the rewrite are parameters of the Lean model.
use super::{check, domain, function, text, Result};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::BTreeMap;
use std::fs;
use syn::{parse::Parser, BinOp, Expr, File, ImplItem, Item, Pat, Stmt, UnOp};

const SOURCE: &str = "crates/kumosql-prover/src/fd_rewrite.rs";

fn unsupported(part: &str, e: impl ToTokens) -> Box<dyn std::error::Error> {
    format!("unsupported Rust in fd-rewrite {part}: {}", text(e)).into()
}

fn leaf(a: &TokenTree, b: &TokenTree) -> bool {
    match (a, b) {
        (TokenTree::Group(x), TokenTree::Group(y)) => x.delimiter() == y.delimiter(),
        (TokenTree::Punct(x), TokenTree::Punct(y)) => {
            x.as_char() == y.as_char() && x.spacing() == y.spacing()
        }
        (TokenTree::Ident(x), TokenTree::Ident(y)) => x == y,
        (TokenTree::Literal(x), TokenTree::Literal(y)) => x.to_string() == y.to_string(),
        _ => false,
    }
}

/// Match `actual` against `template` token for token. A `__slot_*` identifier
/// takes the actual tokens up to the next template token at its level.
fn unify(
    template: TokenStream,
    actual: TokenStream,
    slots: &mut BTreeMap<String, TokenStream>,
    part: &str,
) -> Result<()> {
    let t: Vec<TokenTree> = template.into_iter().collect();
    let a: Vec<TokenTree> = actual.into_iter().collect();
    let mut j = 0;
    for (i, x) in t.iter().enumerate() {
        match x {
            TokenTree::Ident(id) if id.to_string().starts_with("__slot_") => {
                let end = match t.get(i + 1) {
                    None => a.len(),
                    Some(next) => (j..a.len())
                        .find(|&k| leaf(next, &a[k]))
                        .ok_or_else(|| format!("unsupported Rust in {part}"))?,
                };
                check(end > j, part)?;
                let captured = a[j..end].iter().cloned().collect();
                check(slots.insert(id.to_string(), captured).is_none(), part)?;
                j = end;
            }
            _ => {
                let y = a
                    .get(j)
                    .ok_or_else(|| format!("unsupported Rust in {part}"))?;
                check(leaf(x, y), part)?;
                if let (TokenTree::Group(g), TokenTree::Group(h)) = (x, y) {
                    unify(g.stream(), h.stream(), slots, part)?;
                }
                j += 1;
            }
        }
    }
    check(j == a.len(), part)
}

fn matched(
    file: &File,
    owner: &str,
    f: &syn::Signature,
    block: &syn::Block,
    slots: &mut BTreeMap<String, TokenStream>,
) -> Result<()> {
    let name = f.ident.to_string();
    let body = function(file, owner, &name, &text(f))?;
    unify(
        block.to_token_stream(),
        body.to_token_stream(),
        slots,
        &name,
    )
}

/// A decision: Boolean connectives and comparisons over the atoms of its slot.
fn guard(e: &Expr, atoms: &[(&str, &str)]) -> Result<String> {
    for (rust, lean) in atoms {
        if text(syn::parse_str::<Expr>(rust)?) == text(e) {
            return Ok(lean.to_string());
        }
    }
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => guard(&p.expr, atoms),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, UnOp::Not(_)) => {
            Ok(format!("(!{})", guard(&u.expr, atoms)?))
        }
        Expr::Binary(b) if b.attrs.is_empty() => {
            let op = match b.op {
                BinOp::And(_) => "&&",
                BinOp::Or(_) => "||",
                BinOp::Eq(_) => "==",
                BinOp::Ne(_) => "!=",
                BinOp::Lt(_) => "<",
                BinOp::Le(_) => "<=",
                BinOp::Gt(_) => ">",
                BinOp::Ge(_) => ">=",
                _ => return Err(unsupported("guard", e)),
            };
            let (l, r) = (guard(&b.left, atoms)?, guard(&b.right, atoms)?);
            Ok(format!("({l} {op} {r})"))
        }
        Expr::Lit(syn::ExprLit {
            attrs,
            lit: syn::Lit::Int(n),
        }) if attrs.is_empty() && n.suffix().is_empty() => Ok(n.base10_digits().into()),
        Expr::MethodCall(m)
            if m.attrs.is_empty()
                && m.turbofish.is_none()
                && text(&m.receiver) == "env . aliases . iter ()"
                && (m.method == "all" || m.method == "any")
                && m.args.len() == 1 =>
        {
            let Expr::Closure(c) = &m.args[0] else {
                return Err(unsupported("guard", e));
            };
            check(
                c.attrs.is_empty()
                    && c.lifetimes.is_none()
                    && c.constness.is_none()
                    && c.movability.is_none()
                    && c.asyncness.is_none()
                    && c.capture.is_none()
                    && matches!(c.output, syn::ReturnType::Default)
                    && text(&c.inputs) == "a",
                "fd-rewrite guard",
            )?;
            Ok(format!(
                "aliases.{} (fun a => {})",
                m.method,
                guard(&c.body, atoms)?
            ))
        }
        _ => Err(unsupported("guard", e)),
    }
}

fn parse(slots: &BTreeMap<String, TokenStream>, name: &str) -> Result<Expr> {
    let tokens = slots.get(name).ok_or("missing fd-rewrite slot")?;
    syn::parse2(tokens.clone()).map_err(|_| unsupported(name, tokens))
}

/// The arms of a match on `KeyComparison`, one Lean arm per variant.
fn comparison_arms(
    e: &Expr,
    scrutinee: &str,
    body: impl Fn(&Expr) -> Result<String>,
    part: &str,
) -> Result<String> {
    let Expr::Match(m) = e else {
        return Err(unsupported(part, e));
    };
    check(m.attrs.is_empty() && text(&m.expr) == scrutinee, part)?;
    let mut out = vec![];
    for arm in &m.arms {
        check(arm.attrs.is_empty() && arm.guard.is_none(), part)?;
        let cases: Vec<&Pat> = match &arm.pat {
            Pat::Or(o) if o.attrs.is_empty() && o.leading_vert.is_none() => {
                o.cases.iter().collect()
            }
            p => vec![p],
        };
        let translated = body(&arm.body)?;
        // An arm that drops its premise must not bind it: Lean rejects an unused name.
        let uses = translated
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|w| w == "p");
        let premise = if uses { "p" } else { "_" };
        for p in cases {
            let variant = match text(p).as_str() {
                "KeyComparison :: Exact (p)" => format!(".exact {premise}"),
                "KeyComparison :: Assumed (p)" => format!(".assumed {premise}"),
                "KeyComparison :: Inexact" => ".inexact".to_string(),
                _ => return Err(unsupported(part, p)),
            };
            out.push(format!("    | {variant} => {translated}"));
        }
    }
    Ok(out.join("\n"))
}

fn compare(e: &Expr) -> Result<String> {
    if text(e) == "premises . push (p)" {
        return Ok("(exactComparison cmp es).map (p :: ·)".into());
    }
    let Expr::Block(b) = e else {
        return Err(unsupported("exact_comparison", e));
    };
    check(b.attrs.is_empty() && b.label.is_none(), "exact_comparison")?;
    match b.block.stmts.as_slice() {
        [] => Ok("exactComparison cmp es".into()),
        [Stmt::Expr(Expr::Return(r), _)] if r.attrs.is_empty() => match r.expr.as_deref() {
            Some(Expr::Call(c)) if text(&c.func) == "Err" && c.args.len() == 1 => Ok("none".into()),
            _ => Err(unsupported("exact_comparison", e)),
        },
        _ => Err(unsupported("exact_comparison", e)),
    }
}

fn classify(e: &Expr) -> Result<String> {
    Ok(match text(e).as_str() {
        "exact . push ((e . clone () , p))" => "((e, p) :: x, a)",
        "assumed . push ((e . clone () , p))" => "(x, (e, p) :: a)",
        "{ }" => "(x, a)",
        _ => return Err(unsupported("distinct", e)),
    }
    .into())
}

fn name(s: &syn::LitStr) -> Result<String> {
    let v = s.value();
    check(
        !v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "fd-rewrite name",
    )?;
    Ok(format!("\"{v}\""))
}

/// A result of `representative`: the aggregate, or none on a refusal.
fn outcome(e: &Expr) -> Result<String> {
    match e {
        Expr::Call(c) if c.attrs.is_empty() && c.args.len() == 1 && text(&c.func) == "Ok" => {
            match &c.args[0] {
                Expr::Lit(syn::ExprLit {
                    attrs,
                    lit: syn::Lit::Str(s),
                }) if attrs.is_empty() => Ok(format!("some {}", name(s)?)),
                _ => Err(unsupported("representative", e)),
            }
        }
        Expr::Call(c) if c.attrs.is_empty() && c.args.len() == 1 && text(&c.func) == "Err" => {
            Ok("none".into())
        }
        Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => {
            let [prefix @ .., Stmt::Expr(last, None)] = b.block.stmts.as_slice() else {
                return Err(unsupported("representative", e));
            };
            let note: syn::Block = syn::parse_quote!({
                if !self.opts.comparison_only {
                    self.assumptions
                        .push(format!("MAX is defined for the type of {element}"));
                }
            });
            check(
                prefix.is_empty() || text(quote::quote!(#(#prefix)*)) == text(&note.stmts[0]),
                "representative",
            )?;
            outcome(last)
        }
        _ => Err(unsupported("representative", e)),
    }
}

fn representative(e: &Expr) -> Result<String> {
    let Expr::Match(m) = e else {
        return Err(unsupported("representative", e));
    };
    check(
        m.attrs.is_empty() && text(&m.expr) == "(self . opts . representative , ty . as_deref ())",
        "representative",
    )?;
    let mut out = vec![];
    for arm in &m.arms {
        let Pat::Tuple(t) = &arm.pat else {
            return Err(unsupported("representative", &arm.pat));
        };
        check(
            arm.attrs.is_empty() && t.attrs.is_empty() && t.elems.len() == 2,
            "representative",
        )?;
        let mut cond = vec![match text(&t.elems[0]).as_str() {
            "Representative :: Auto" => "mode == .auto",
            "Representative :: Max" => "mode == .max",
            "Representative :: AnyValue" => "mode == .anyValue",
            _ => return Err(unsupported("representative", &t.elems[0])),
        }];
        match text(&t.elems[1]).as_str() {
            "_" => {}
            "Some (t)" => cond.push("ty.isSome"),
            "None" => cond.push("ty.isNone"),
            _ => return Err(unsupported("representative", &t.elems[1])),
        }
        match &arm.guard {
            None => {}
            Some((_, g)) if text(g) == "orderable" => cond.push("ordered"),
            Some((_, g)) => return Err(unsupported("representative", g)),
        }
        out.push(format!(
            "  if {} then {} else",
            cond.join(" && "),
            outcome(&arm.body)?
        ));
    }
    Ok(out.join("\n"))
}

/// `!matches!(name.as_str(), ..) || <not plain>`: the names the pass rewrites.
fn names(e: &Expr) -> Result<String> {
    fn disjuncts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        match e {
            Expr::Binary(b) if b.attrs.is_empty() && matches!(b.op, BinOp::Or(_)) => {
                disjuncts(&b.left, out);
                out.push(&b.right);
            }
            _ => out.push(e),
        }
    }
    let plain: Expr = syn::parse_quote!(
        x || func.distinct
            || func.null_treatment.is_some()
            || func.having.is_some()
            || !func.order_by.is_empty()
            || func.limit.is_some()
            || func.args.len() != 1
    );
    let (mut actual, mut expected) = (vec![], vec![]);
    disjuncts(e, &mut actual);
    disjuncts(&plain, &mut expected);
    check(
        actual.len() == expected.len()
            && actual[1..]
                .iter()
                .map(text)
                .eq(expected[1..].iter().map(text)),
        "canonical_aggregates",
    )?;
    let Expr::Unary(u) = actual[0] else {
        return Err(unsupported("canonical_aggregates", e));
    };
    let Expr::Macro(m) = &*u.expr else {
        return Err(unsupported("canonical_aggregates", e));
    };
    check(
        u.attrs.is_empty()
            && matches!(u.op, UnOp::Not(_))
            && m.attrs.is_empty()
            && m.mac.path.is_ident("matches"),
        "canonical_aggregates",
    )?;
    let parser = |input: syn::parse::ParseStream| {
        let value: Expr = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        Ok((value, Pat::parse_multi(input)?))
    };
    let (value, pat) = parser.parse2(m.mac.tokens.clone())?;
    check(text(value) == "name . as_str ()", "canonical_aggregates")?;
    let cases: Vec<&Pat> = match &pat {
        Pat::Or(o) if o.attrs.is_empty() && o.leading_vert.is_none() => o.cases.iter().collect(),
        p => vec![p],
    };
    let mut out = vec![];
    for p in cases {
        let Pat::Lit(syn::ExprLit {
            attrs,
            lit: syn::Lit::Str(s),
        }) = p
        else {
            return Err(unsupported("canonical_aggregates", p));
        };
        check(attrs.is_empty(), "canonical_aggregates")?;
        out.push(name(s)?);
    }
    Ok(format!(
        "((![{}].contains c.name) || !c.plain)",
        out.join(", ")
    ))
}

fn orderable(file: &File) -> Result<String> {
    let consts: Vec<_> = file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Const(c) if c.ident == "ORDERABLE" => Some(c),
            _ => None,
        })
        .collect();
    let [c] = consts.as_slice() else {
        return Err("unsupported Rust in ORDERABLE".into());
    };
    check(
        c.attrs.is_empty() && c.generics.params.is_empty() && text(&c.ty) == "& [& str]",
        "ORDERABLE",
    )?;
    let Expr::Reference(r) = &*c.expr else {
        return Err(unsupported("ORDERABLE", &c.expr));
    };
    let Expr::Array(a) = &*r.expr else {
        return Err(unsupported("ORDERABLE", &c.expr));
    };
    check(
        r.attrs.is_empty() && r.mutability.is_none() && a.attrs.is_empty(),
        "ORDERABLE",
    )?;
    let mut out = vec![];
    for e in &a.elems {
        let Expr::Lit(syn::ExprLit {
            attrs,
            lit: syn::Lit::Str(s),
        }) = e
        else {
            return Err(unsupported("ORDERABLE", e));
        };
        check(attrs.is_empty(), "ORDERABLE")?;
        out.push(name(s)?);
    }
    Ok(out.join(", "))
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string(SOURCE)?)?;
    let schema = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/schema.rs")?)?;
    domain(
        &schema,
        "KeyComparison",
        "Exact (String),Assumed (String),Inexact",
    )?;
    domain(&file, "Representative", "Auto,Max,AnyValue")?;
    let template = syn::parse_file(TEMPLATE)?;
    let mut slots = BTreeMap::new();
    for item in &template.items {
        match item {
            Item::Fn(f) => matched(&file, "", &f.sig, &f.block, &mut slots)?,
            Item::Impl(i) => {
                for member in &i.items {
                    let ImplItem::Fn(f) = member else {
                        return Err("fd-rewrite template".into());
                    };
                    matched(&file, &text(&i.self_ty), &f.sig, &f.block, &mut slots)?;
                }
            }
            _ => return Err("fd-rewrite template".into()),
        }
    }
    // canonical_aggregates and rewrite_outside_aggregates read only aggregate calls; a window
    // call (MIN(b) OVER ()) must not count as one
    let volatile = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/volatile.rs",
    )?)?;
    for item in &syn::parse_file(AGGREGATE_CALL)?.items {
        let Item::Fn(f) = item else {
            return Err("fd-rewrite template".into());
        };
        matched(&volatile, "", &f.sig, &f.block, &mut slots)?;
    }
    check(slots.len() == 15, "fd-rewrite slots")?;
    let g = |slot: &str, atoms: &[(&str, &str)]| guard(&parse(&slots, slot)?, atoms);
    let stop = [("kept.len()", "d.kept.length")];
    let shape = [
        ("s.distinct", "sh.distinct"),
        ("s.group_by.is_some()", "sh.grouped"),
        ("s.having.is_some()", "sh.having"),
        ("s.qualify.is_some()", "sh.qualify"),
        (
            "s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))",
            "sh.aggregates",
        ),
        ("!s.window.is_empty()", "sh.windows"),
    ];
    let drop = [("closure.contains(el)", "(cl rest el)")];
    let lean = LEAN
        .replace(
            "{compare}",
            &comparison_arms(
                &parse(&slots, "__slot_compare")?,
                "self . comparison (e)",
                compare,
                "exact_comparison",
            )?,
        )
        .replace("{orderable}", &orderable(&file)?)
        .replace("{arms}", &representative(&parse(&slots, "__slot_arms")?)?)
        .replace(
            "{group_few}",
            &g("__slot_group_few", &[("exprs.len()", "elems.length")])?,
        )
        .replace("{group_stop}", &g("__slot_group_stop", &stop)?)
        .replace("{group_drop}", &g("__slot_group_drop", &drop)?)
        .replace("{distinct_stop}", &g("__slot_distinct_stop", &stop)?)
        .replace(
            "{distinct_drop}",
            &g(
                "__slot_distinct_drop",
                &[("c.contains(&elems[i])", "(cl rest el)")],
            )?,
        )
        .replace("{partition_drop}", &g("__slot_partition_drop", &drop)?)
        .replace(
            "{classify}",
            &comparison_arms(
                &parse(&slots, "__slot_classify")?,
                "env . comparison (e)",
                classify,
                "distinct",
            )?,
        )
        .replace(
            "{determines}",
            &g(
                "__slot_determines",
                &[
                    ("env.aliases.is_empty()", "aliases.isEmpty"),
                    ("a.is_empty()", "a.isEmpty"),
                    ("closure.determines_source(a)", "det columns a"),
                ],
            )?,
        )
        .replace("{distinct_entry}", &g("__slot_distinct_entry", &shape)?)
        .replace("{partition_entry}", &g("__slot_partition_entry", &shape)?)
        .replace(
            "{canonical_qualify}",
            &g("__slot_canonical_qualify", &shape)?,
        )
        .replace(
            "{canonical_name}",
            &names(&parse(&slots, "__slot_canonical_name")?)?,
        )
        .replace(
            "{canonical_closed}",
            &g(
                "__slot_canonical_closed",
                &[("closure.contains(&el)", "cl group el")],
            )?,
        );
    print!("{lean}");
    Ok(())
}

const AGGREGATE_CALL: &str = r####"pub fn is_aggregate_call(f: &Function) -> bool {
    f.over.is_none() && is_aggregate_name(&f.upper_name())
}
"####;

const TEMPLATE: &str = r####"pub fn simplify_query(q: &Query, schema: &ProverSchema, opts: &SimplifyOptions) -> Simplification {
    let mut ctx = Ctx {
        schema,
        opts,
        applied: Vec::new(),
        declined: Vec::new(),
        assumptions: Vec::new(),
        ctes: Vec::new(),
    };
    let mut out = q.clone();
    let _ = ctx.query(&mut out, "query");
    Simplification {
        sqlx: None,
        query: out,
        applied: ctx.applied,
        declined: ctx.declined,
        assumptions: crate::util::dedup(ctx.assumptions),
    }
}

fn column_name(e: &Expr) -> Option<Ident> {
    match e.unnested() {
        Expr::Identifier(i) => Some(i.clone()),
        Expr::CompoundIdentifier(p) => p.last().cloned(),
        _ => None,
    }
}

fn order_by_allows(
    order: &[OrderByExpr],
    s: &Select,
    targets: &[(String, Expr, &'static str)],
    env: &Env,
) -> Result<(), String> {
    if let Some(reference) = unresolved_target(order, s, targets, env) {
        return Err(format!(
            "{reference} may read a dependent column but does not name it as alias.column, so it cannot be rewritten"
        ));
    }
    let names: BTreeSet<&String> = targets.iter().map(|(el, _, _)| el).collect();
    for o in order {
        let mut mentioned = false;
        crate::util::visit_shallow(&o.expr, &mut |x| {
            if let Some(el) = env.element(x) {
                if names.contains(&el) {
                    mentioned = true;
                }
            }
        });
        if !mentioned {
            continue;
        }
        let Expr::Identifier(id) = o.expr.unnested() else {
            return Err(
                "ORDER BY reads a dependent column in an expression that cannot be rewritten"
                    .into(),
            );
        };
        let is_output_name = s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, alias } => {
                env.element(expr).is_some_and(|el| names.contains(&el))
                    && alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .or_else(|| column_name(expr).map(|c| c.value))
                        .is_some_and(|n| n.eq_ignore_ascii_case(&id.value))
            }
            _ => false,
        });
        if !is_output_name {
            return Err("ORDER BY reads a dependent column that the projection does not expose under that name".into());
        }
    }
    Ok(())
}

fn unresolved_target(
    order: &[OrderByExpr],
    s: &Select,
    targets: &[(String, Expr, &'static str)],
    env: &Env,
) -> Option<String> {
    fn scan(e: &Expr, columns: &BTreeSet<String>, env: &Env, found: &mut Option<String>) {
        match e {
            Expr::Function(f) if is_aggregate_call(f) => {}
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts: Vec<String> = match e {
                    Expr::Identifier(i) => vec![i.value.to_lowercase()],
                    Expr::CompoundIdentifier(p) => {
                        p.iter().map(|i| i.value.to_lowercase()).collect()
                    }
                    _ => Vec::new(),
                };
                if env.element(e).is_none() && parts.iter().any(|p| columns.contains(p)) {
                    found.get_or_insert_with(|| parts.join("."));
                }
            }
            other => {
                for child in crate::util::children(other) {
                    scan(child, columns, env, found);
                }
            }
        }
    }
    let columns: BTreeSet<String> = targets
        .iter()
        .filter_map(|(el, _, _)| el.split_once('.').map(|(_, c)| c.to_string()))
        .collect();
    let outputs: BTreeSet<String> = s
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { expr, alias } => alias.clone().or_else(|| column_name(expr)),
            _ => None,
        })
        .map(|n| n.value.to_lowercase())
        .collect();
    let mut found = None;
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            scan(expr, &columns, env, &mut found);
        }
    }
    if let Some(h) = &s.having {
        scan(h, &columns, env, &mut found);
    }
    for o in order {
        match o.expr.unnested() {
            Expr::Identifier(id) if outputs.contains(&id.value.to_lowercase()) => {}
            e => scan(e, &columns, env, &mut found),
        }
    }
    found
}

fn apply_targets(s: &mut Select, targets: &[(String, Expr, &'static str)], env: &Env) {
    let agg_of = |el: &str, col: &Expr| -> Option<Expr> {
        targets
            .iter()
            .find(|(t, _, _)| t == el)
            .map(|(_, _, agg)| Expr::Function(Box::new(Function::new(agg, vec![col.clone()]))))
    };
    for item in &mut s.projection {
        let SelectItem::Expr { expr, alias } = item else {
            continue;
        };
        // a bare dependent column keeps its output name
        if let Some(el) = env.element(expr) {
            if let Some(replacement) = agg_of(&el, expr) {
                if alias.is_none() {
                    *alias = column_name(expr);
                }
                *expr = replacement;
                continue;
            }
        }
        rewrite_outside_aggregates(expr, env, &agg_of);
    }
    if let Some(h) = &mut s.having {
        rewrite_outside_aggregates(h, env, &agg_of);
    }
}

fn rewrite_outside_aggregates(
    e: &mut Expr,
    env: &Env,
    agg_of: &dyn Fn(&str, &Expr) -> Option<Expr>,
) {
    // shield aggregate calls (their arguments are already aggregated), rewrite, then restore
    let mut shelf: Vec<Expr> = Vec::new();
    walk_expr_mut(e, false, &mut |x| {
        if matches!(x, Expr::Function(f) if is_aggregate_call(f)) {
            let id = format!("__kumosql_aggregate_{}", shelf.len());
            shelf.push(std::mem::replace(x, Expr::Identifier(Ident::new(id))));
        }
    });
    walk_expr_mut(e, false, &mut |x| {
        if let Some(el) = env.element(x) {
            if let Some(replacement) = agg_of(&el, x) {
                *x = replacement;
            }
        }
    });
    walk_expr_mut(e, false, &mut |x| {
        if let Expr::Identifier(i) = x {
            if let Some(n) = i
                .value
                .strip_prefix("__kumosql_aggregate_")
                .and_then(|n| n.parse::<usize>().ok())
            {
                *x = shelf[n].clone();
            }
        }
    });
}

impl Env {
    fn element(&self, e: &Expr) -> Option<String> {
        fd::column_element(e, &self.aliases)
    }

    fn type_of(&self, element: &str) -> Option<String> {
        let (alias, column) = element.split_once('.')?;
        let idx = self.aliases.iter().position(|a| a == alias)?;
        self.tables[idx].as_ref()?.base_type_of(column)
    }

    fn declared(&self, element: &str) -> Option<String> {
        let (alias, column) = element.split_once('.')?;
        let idx = self.aliases.iter().position(|a| a == alias)?;
        self.tables[idx].as_ref()?.type_of(column).map(str::to_string)
    }

    fn comparison(&self, element: &str) -> KeyComparison {
        key_comparison(element, self.declared(element).as_deref())
    }

    fn exact_comparison(&self, elements: &[String]) -> Result<Vec<String>, String> {
        let mut premises = Vec::new();
        for e in elements {
            __slot_compare
        }
        Ok(premises)
    }
}

impl Ctx<'_> {
    fn query(&mut self, q: &mut Query, label: &str) -> Columns {
        let before = self.ctes.len();
        if let Some(with) = &mut q.with {
            for cte in &mut with.ctes {
                let name = cte.name.value.to_lowercase();
                let columns = self.query(&mut cte.query, &format!("WITH {}", cte.name.value));
                self.ctes.push((name, columns));
            }
        }
        let order = q.order_by.clone();
        let columns = self.set_expr(&mut q.body, &order, label);
        self.ctes.truncate(before);
        if q.pipes.is_empty() {
            columns
        } else {
            Err(WildcardError::unsupported(
                label,
                "pipe operators change the output columns",
            ))
        }
    }

    fn set_expr(&mut self, body: &mut SetExpr, order: &[OrderByExpr], label: &str) -> Columns {
        match body {
            SetExpr::Select(s) => self.select(s, order, label),
            SetExpr::Query(q) => self.query(q, label),
            SetExpr::SetOperation { left, right, .. } => {
                // The columns of a set operation are its left side's.
                let columns = self.set_expr(left, &[], label);
                let _ = self.set_expr(right, &[], label);
                columns
            }
            SetExpr::From(_) => Err(WildcardError::unsupported(
                label,
                "a FROM query has no known output columns",
            )),
        }
    }

    fn factor(&mut self, f: &mut TableFactor) -> Columns {
        match f {
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let label = match alias {
                    Some(a) => format!("subquery {}", a.value),
                    None => "subquery".to_string(),
                };
                self.query(subquery, &label)
            }
            TableFactor::NestedJoin { table, .. } => {
                let _ = self.factor(&mut table.relation);
                for j in &mut table.joins {
                    let _ = self.factor(&mut j.relation);
                }
                Err(not_a_wildcard_source())
            }
            _ => Err(not_a_wildcard_source()),
        }
    }

    fn decline(&mut self, location: &str, reason: impl Into<String>) {
        self.declined.push(Declined {
            location: location.to_string(),
            reason: reason.into(),
            code: None,
        });
    }

    fn sources(&self, f: &TableFactor, out: &mut Vec<(SourceFacts, Option<TableSchema>)>) {
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                let alias = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| name.base_name().to_lowercase());
                let parts = name.parts();
                let shadowed = parts.len() == 1
                    && self.ctes.iter().any(|(n, _)| *n == parts[0].to_lowercase());
                // A snapshot need not meet the declarations about the current table.
                let table = if shadowed || system_time.is_some() {
                    None
                } else {
                    self.schema.table(&name.dotted()).cloned()
                };
                let facts = SourceFacts::base(alias, name.dotted(), table.as_ref());
                out.push((facts, table));
            }
            TableFactor::Derived { alias, .. } => out.push((
                SourceFacts {
                    alias: alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    label: "subquery".into(),
                    ..SourceFacts::default()
                },
                None,
            )),
            TableFactor::NestedJoin { table, .. } => {
                self.sources(&table.relation, out);
                for j in &table.joins {
                    self.sources(&j.relation, out);
                }
            }
            other => {
                let alias = match other {
                    TableFactor::Unnest { alias, .. }
                    | TableFactor::TableFunction { alias, .. }
                    | TableFactor::Pivot { alias, .. }
                    | TableFactor::Unpivot { alias, .. }
                    | TableFactor::MatchRecognize { alias, .. }
                    | TableFactor::Align { alias, .. } => alias
                        .as_ref()
                        .map(|a| a.value.to_lowercase())
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                out.push((
                    SourceFacts {
                        alias,
                        opaque: true,
                        ..SourceFacts::default()
                    },
                    None,
                ));
            }
        }
    }

    fn env(&self, s: &Select) -> Env {
        let mut flat: Vec<(SourceFacts, Option<TableSchema>)> = Vec::new();
        for t in &s.from {
            self.sources(&t.relation, &mut flat);
            for j in &t.joins {
                self.sources(&j.relation, &mut flat);
            }
        }
        let layout = fd::from_layout(s);
        let usable = layout.len() == flat.len();
        let mut facts = Vec::new();
        let mut aliases = Vec::new();
        let mut tables = Vec::new();
        for (i, (mut f, t)) in flat.into_iter().enumerate() {
            if usable {
                let (kind, on, null_supplied, opaque) = layout[i].clone();
                f.join_kind = kind;
                f.on = on;
                f.null_supplied = null_supplied;
                f.opaque = f.opaque || opaque;
            } else {
                f.opaque = true;
            }
            aliases.push(f.alias.clone());
            tables.push(t);
            facts.push(f);
        }
        // a repeated alias makes every column reference ambiguous
        let distinct: BTreeSet<&String> = aliases.iter().collect();
        let fds = if distinct.len() == aliases.len() {
            fd::select_rules(s, &facts)
        } else {
            FdSet::new()
        };
        Env {
            aliases,
            tables,
            fds,
        }
    }

    fn select(&mut self, s: &mut Select, order: &[OrderByExpr], label: &str) -> Columns {
        let mut derived: Vec<Columns> = Vec::new();
        for t in &mut s.from {
            derived.push(self.factor(&mut t.relation));
            for j in &mut t.joins {
                derived.push(self.factor(&mut j.relation));
            }
        }
        // Expand the wildcards first, so the analysis sees explicit columns. A select that no
        // rewrite then changes gets its own projection back.
        let original = self.opts.expand_wildcards.then(|| s.projection.clone());
        let tables = RefCell::new(Vec::new());
        let mut expanded = false;
        let mut unexpanded: Option<WildcardError> = None;
        if original.is_some() {
            match expand_select_wildcards(s, &|i, f| self.source_columns(i, f, &derived, &tables)) {
                Ok(done) => expanded = done,
                Err(e) => unexpanded = Some(e),
            }
        }
        let tables = crate::util::dedup(tables.into_inner());
        let columns = match (&original, &unexpanded) {
            (None, _) => Err(WildcardError::unsupported(
                label,
                "wildcard expansion is off",
            )),
            (Some(_), Some(e)) => Err(e.clone()),
            (Some(_), None) => select_output_columns(s, label).map(|names| Known {
                names,
                tables: tables.clone(),
            }),
        };
        let before = self.applied.len();
        self.select_passes(s, order, label, unexpanded.as_ref());
        if let Some(original) = original {
            if expanded {
                if self.applied.len() == before {
                    s.projection = original;
                } else {
                    for table in tables {
                        self.assumptions.push(format!(
                            "SELECT * over table {table} stands for the columns the schema declares for it, in that order: the schema lists every column of {table}"
                        ));
                    }
                }
            }
        }
        columns
    }

    fn select_passes(
        &mut self,
        s: &mut Select,
        order: &[OrderByExpr],
        label: &str,
        unexpanded: Option<&WildcardError>,
    ) {
        let env = self.env(s);
        if env.fds.is_empty() {
            return;
        }
        if let Some(error) = unexpanded {
            self.declined.push(Declined {
                location: label.to_string(),
                reason: format!(
                    "the projection contains a wildcard that is not expanded: {}",
                    error.text
                ),
                code: Some(error.reason.code),
            });
            return;
        }
        if let Some(why) = Self::binding_blocker(s, order) {
            self.decline(label, why);
            return;
        }
        self.group_by(s, order, &env, label);
        if self.opts.distinct {
            self.distinct(s, order, &env, label);
        }
        if self.opts.partition_by {
            self.partition_by(s, &env, label);
        }
        if self.opts.canonical_aggregates {
            self.canonical_aggregates(s, &env, label);
        }
    }

    fn binding_blocker(s: &Select, order: &[OrderByExpr]) -> Option<&'static str> {
        if s.projection.iter().any(SelectItem::is_star) {
            return Some("the projection contains an unexpanded wildcard");
        }
        if order.iter().any(|o| contains_subquery(&o.expr)) {
            return Some("an ORDER BY subquery may read a grouping column");
        }
        let shadowed = |expr: &Expr| {
            let mut found = false;
            crate::util::visit_shallow(expr, &mut |e| found |= fd::shadows_input(e, s));
            found
        };
        if let Some(GroupBy::Items(items)) = &s.group_by {
            if items
                .iter()
                .any(|item| matches!(item, GroupByItem::Expr(e) if shadowed(e)))
            {
                return Some("GROUP BY may refer to a shadowing SELECT alias");
            }
        }
        if s.having.as_ref().is_some_and(shadowed) {
            return Some("HAVING may refer to a shadowing SELECT alias");
        }
        if order.iter().any(|o| shadowed(&o.expr)) {
            return Some("ORDER BY may refer to a shadowing SELECT alias");
        }
        None
    }

    fn grouping_blocker(s: &Select) -> Option<&'static str> {
        if s.qualify.is_some() || !s.window.is_empty() {
            return Some("the select has QUALIFY or named windows");
        }
        let exprs = s
            .projection
            .iter()
            .filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => Some(expr),
                _ => None,
            })
            .chain(s.having.iter());
        for e in exprs {
            if contains_window(e) {
                return Some("a window function is computed over the grouped rows");
            }
            if contains_subquery(e) {
                return Some("a subquery in the projection or HAVING may read the grouping column");
            }
        }
        None
    }

    fn representative(&mut self, env: &Env, element: &str) -> Result<&'static str, String> {
        let ty = env.type_of(element);
        match env.comparison(element) {
            KeyComparison::Inexact => {
                return Err(format!(
                    "{element} is FLOAT64, INTERVAL or collated: values that group together (0.0 and -0.0, 'A' and 'a') can still be told apart"
                ))
            }
            KeyComparison::Assumed(_) => self.assumptions.push(UNKNOWN_DEPENDENT.to_string()),
            KeyComparison::Exact(_) => {}
        }
        let orderable = ty.as_deref().is_some_and(|t| ORDERABLE.contains(&t));
        __slot_arms
    }

    fn group_by(&mut self, s: &mut Select, order: &[OrderByExpr], env: &Env, label: &str) {
        let Some(GroupBy::Items(items)) = &s.group_by else {
            return;
        };
        let mut exprs: Vec<Expr> = Vec::new();
        for item in items {
            match item {
                GroupByItem::Expr(e) => {
                    let Some(resolved) = fd::grouping_expr(e, s) else {
                        self.decline(label, "GROUP BY alias or ordinal cannot be bound safely");
                        return;
                    };
                    exprs.push(resolved.clone());
                }
                _ => {
                    self.decline(label, "GROUP BY uses ROLLUP, CUBE or GROUPING SETS");
                    return;
                }
            }
        }
        if __slot_group_few {
            return;
        }
        let elems: Vec<Option<String>> = exprs.iter().map(|e| env.element(e)).collect();
        let mut kept: Vec<usize> = (0..exprs.len()).collect();
        let mut dropped: Vec<(usize, Vec<String>)> = Vec::new();
        for i in (0..exprs.len()).rev() {
            let Some(el) = &elems[i] else { continue };
            if __slot_group_stop {
                // never a GROUP BY with no column: that is a global aggregate
                break;
            }
            let rest: Vec<String> = kept
                .iter()
                .filter(|&&j| j != i)
                .filter_map(|&j| elems[j].clone())
                .collect();
            let closure = env.fds.closure(rest);
            if __slot_group_drop {
                dropped.push((i, closure.explain(std::slice::from_ref(el))));
                kept.retain(|&j| j != i);
            }
        }
        if dropped.is_empty() {
            return;
        }
        if let Some(why) = Self::grouping_blocker(s) {
            self.decline(label, format!("GROUP BY left alone: {why}"));
            return;
        }
        let determinant: Vec<String> = kept.iter().filter_map(|&j| elems[j].clone()).collect();
        let comparison = match env.exact_comparison(&determinant) {
            Ok(p) => p,
            Err(why) => {
                self.decline(label, format!("GROUP BY left alone: {why}"));
                return;
            }
        };
        // a dropped column that another kept item names too needs no stand-in
        let kept_elements: BTreeSet<&String> =
            kept.iter().filter_map(|&j| elems[j].as_ref()).collect();
        let mut targets: Vec<(String, Expr, &'static str)> = Vec::new();
        for (i, _) in &dropped {
            let el = elems[*i].clone().unwrap_or_default();
            if kept_elements.contains(&el) || targets.iter().any(|(t, _, _)| *t == el) {
                continue;
            }
            match self.representative(env, &el) {
                Ok(agg) => targets.push((el, exprs[*i].clone(), agg)),
                Err(why) => {
                    self.decline(label, format!("GROUP BY left alone: {why}"));
                    return;
                }
            }
        }
        if let Err(why) = order_by_allows(order, s, &targets, env) {
            self.decline(label, format!("GROUP BY left alone: {why}"));
            return;
        }
        // Preserve positions: emitting a projected integer here would bind it again
        // as an ordinal. A retained position must not become an aggregate either.
        for &j in &kept {
            if matches!(&items[j], GroupByItem::Expr(e) if matches!(e.unnested(), Expr::Literal(Literal::Int(_))))
            {
                let mut affected = false;
                crate::util::visit_shallow(&exprs[j], &mut |e| {
                    if let Some(el) = env.element(e) {
                        affected |= targets.iter().any(|(target, _, _)| *target == el);
                    }
                });
                if affected {
                    self.decline(label, "GROUP BY ordinal would refer to an aggregate");
                    return;
                }
            }
        }
        let retained = kept.iter().map(|&j| items[j].clone()).collect();
        apply_targets(s, &targets, env);
        s.group_by = Some(GroupBy::Items(retained));
        let names: Vec<String> = dropped
            .iter()
            .filter_map(|(i, _)| elems[*i].clone())
            .collect();
        let premises =
            crate::util::dedup(dropped.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::GroupByDependentsRemoved,
            location: label.to_string(),
            detail: format!(
                "GROUP BY lost {} (determined by the other grouping columns)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn distinct(&mut self, s: &mut Select, order: &[OrderByExpr], env: &Env, label: &str) {
        if __slot_distinct_entry {
            return;
        }
        let mut exprs: Vec<Expr> = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. }
                    if env.element(expr).is_some() && !contains_aggregate(expr) =>
                {
                    exprs.push(expr.clone());
                }
                _ => return,
            }
        }
        let elems: Vec<String> = exprs.iter().filter_map(|e| env.element(e)).collect();
        if elems.is_empty() || elems.iter().collect::<BTreeSet<_>>().len() != elems.len() {
            return;
        }
        // a key: the projected columns determine every source through a unique key. DISTINCT
        // compares them under their collation or float classes, which neither a key nor a
        // dependency bounds (F-01). A column of an exact type may reach the key; one whose type
        // does not say may too, under a recorded premise that it compares by exact value; one
        // that groups distinct values together (FLOAT64, a non-binary collation) may not. The
        // exact columns are tried alone first, so a premise is recorded only when it is needed.
        let mut exact: Vec<(String, String)> = Vec::new();
        let mut assumed: Vec<(String, String)> = Vec::new();
        for e in &elems {
            __slot_classify
        }
        let determines = |columns: Vec<String>| {
            let closure = env.fds.closure(columns);
            let all = __slot_determines;
            all.then_some(closure)
        };
        let found = determines(exact.iter().map(|(e, _)| e.clone()).collect())
            .map(|c| (c, exact.clone()))
            .or_else(|| {
                let both: Vec<(String, String)> =
                    exact.iter().chain(assumed.iter()).cloned().collect();
                determines(both.iter().map(|(e, _)| e.clone()).collect()).map(|c| (c, both))
            });
        if let Some((closure, used)) = found {
            let goals: Vec<String> = env.aliases.iter().map(|a| format!("{a}.*")).collect();
            s.distinct = false;
            let mut premises = closure.explain(&goals);
            premises.extend(used.into_iter().map(|(_, p)| p));
            self.applied.push(AppliedRewrite {
                kind: RewriteKind::DistinctRemovedByKey,
                location: label.to_string(),
                detail: "DISTINCT removed: the selected columns determine a unique key of every source, so no two rows are equal".into(),
                premises,
            });
            return;
        }
        // dependent columns: DISTINCT k, dep == GROUP BY k with a representative of dep
        let mut kept: Vec<usize> = (0..elems.len()).collect();
        let mut dropped: Vec<(usize, Vec<String>)> = Vec::new();
        for i in (0..elems.len()).rev() {
            if __slot_distinct_stop {
                break;
            }
            let rest: Vec<String> = kept
                .iter()
                .filter(|&&j| j != i)
                .map(|&j| elems[j].clone())
                .collect();
            let c = env.fds.closure(rest);
            if __slot_distinct_drop {
                dropped.push((i, c.explain(std::slice::from_ref(&elems[i]))));
                kept.retain(|&j| j != i);
            }
        }
        if dropped.is_empty() {
            return;
        }
        if let Some(why) = Self::grouping_blocker(s) {
            self.decline(label, format!("DISTINCT left alone: {why}"));
            return;
        }
        let determinant: Vec<String> = kept.iter().map(|&j| elems[j].clone()).collect();
        let comparison = match env.exact_comparison(&determinant) {
            Ok(p) => p,
            Err(why) => {
                self.decline(label, format!("DISTINCT left alone: {why}"));
                return;
            }
        };
        let mut targets: Vec<(String, Expr, &'static str)> = Vec::new();
        for (i, _) in &dropped {
            match self.representative(env, &elems[*i]) {
                Ok(agg) => targets.push((elems[*i].clone(), exprs[*i].clone(), agg)),
                Err(why) => {
                    self.decline(label, format!("DISTINCT left alone: {why}"));
                    return;
                }
            }
        }
        if let Err(why) = order_by_allows(order, s, &targets, env) {
            self.decline(label, format!("DISTINCT left alone: {why}"));
            return;
        }
        if kept.iter().any(|&j| fd::shadows_input(&exprs[j], s)) {
            self.decline(label, "DISTINCT would group by a shadowing SELECT alias");
            return;
        }
        apply_targets(s, &targets, env);
        s.distinct = false;
        s.group_by = Some(GroupBy::Items(
            kept.iter()
                .map(|&j| GroupByItem::Expr(exprs[j].clone()))
                .collect(),
        ));
        let names: Vec<String> = dropped.iter().map(|(i, _)| elems[*i].clone()).collect();
        let premises =
            crate::util::dedup(dropped.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::DistinctToGroupBy,
            location: label.to_string(),
            detail: format!(
                "DISTINCT over a determinant and {} became a GROUP BY of the determinant (a dependency is not a key: duplicate rows collapse exactly as before)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn partition_by(&mut self, s: &mut Select, env: &Env, label: &str) {
        // windows see the grouped rows when the select aggregates: leave those alone
        if __slot_partition_entry {
            return;
        }
        let mut notes: Vec<(String, Vec<String>)> = Vec::new();
        let mut visit = |e: &mut Expr| {
            let Expr::Function(func) = e else { return };
            let Some(WindowType::Spec(spec)) = &mut func.over else {
                return;
            };
            if spec.partition_by.len() < 2
                && !spec.partition_by.iter().any(|p| env.element(p).is_some())
            {
                return;
            }
            let elems: Vec<Option<String>> =
                spec.partition_by.iter().map(|p| env.element(p)).collect();
            let mut kept: Vec<usize> = (0..elems.len()).collect();
            let mut removed: Vec<(usize, Vec<String>)> = Vec::new();
            for i in (0..elems.len()).rev() {
                let Some(el) = &elems[i] else { continue };
                let rest: Vec<String> = kept
                    .iter()
                    .filter(|&&j| j != i)
                    .filter_map(|&j| elems[j].clone())
                    .collect();
                let closure = env.fds.closure(rest);
                if __slot_partition_drop {
                    removed.push((i, closure.explain(std::slice::from_ref(el))));
                    kept.retain(|&j| j != i);
                }
            }
            if removed.is_empty() {
                return;
            }
            let determinant: Vec<String> = kept.iter().filter_map(|&j| elems[j].clone()).collect();
            let Ok(comparison) = env.exact_comparison(&determinant) else {
                return;
            };
            let new: Vec<Expr> = kept.iter().map(|&j| spec.partition_by[j].clone()).collect();
            spec.partition_by = new;
            for (i, mut p) in removed {
                p.extend(comparison.iter().cloned());
                notes.push((elems[i].clone().unwrap_or_default(), p));
            }
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut visit);
            }
        }
        if let Some(q) = &mut s.qualify {
            walk_expr_mut(q, false, &mut visit);
        }
        if notes.is_empty() {
            return;
        }
        let names: Vec<String> = notes.iter().map(|(n, _)| n.clone()).collect();
        let premises = crate::util::dedup(notes.into_iter().flat_map(|(_, p)| p));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::PartitionByDependentsRemoved,
            location: label.to_string(),
            detail: format!(
                "PARTITION BY lost {} (rows with equal remaining columns are in the same partition either way)",
                names.join(", ")
            ),
            premises,
        });
    }

    fn canonical_aggregates(&mut self, s: &mut Select, env: &Env, label: &str) {
        let group: Vec<String> = match &s.group_by {
            None => Vec::new(),
            Some(GroupBy::Items(items)) => {
                let mut out = Vec::new();
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => {
                            let Some(e) = fd::grouping_expr(e, s) else {
                                return;
                            };
                            if let Some(el) = env.element(e) {
                                out.push(el);
                            }
                        }
                        _ => return,
                    }
                }
                out
            }
            Some(GroupBy::All) => return,
        };
        if __slot_canonical_qualify {
            return;
        }
        // The rows of a group agree on a determined column only when the grouping compares by
        // value: under und:ci ('A', 1) and ('a', 2) are one group of k although k -> x (F-01).
        let Ok(comparison) = env.exact_comparison(&group) else {
            return;
        };
        let closure = env.fds.closure(group);
        let mut notes: Vec<(String, Vec<String>)> = Vec::new();
        let mut untyped = false;
        let mut visit = |e: &mut Expr| {
            let Expr::Function(func) = e else { return };
            if !is_aggregate_call(func) {
                return;
            }
            let name = func.upper_name();
            if __slot_canonical_name {
                return;
            }
            let Some(FunctionArg::Expr(arg)) = func.args.first() else {
                return;
            };
            let Some(el) = env.element(arg) else { return };
            if __slot_canonical_closed {
                return;
            }
            // as for a dependent leaving a GROUP BY: 0.0 and -0.0 ('A' and 'a' under und:ci)
            // compare equal but differ
            let assumed = match env.comparison(&el) {
                KeyComparison::Inexact => return,
                KeyComparison::Assumed(_) => true,
                KeyComparison::Exact(_) => false,
            };
            if name != "MAX" {
                untyped |= assumed;
                notes.push((el.clone(), closure.explain(std::slice::from_ref(&el))));
                func.name = ObjectName::new(["MAX"]);
            }
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut visit);
            }
        }
        if let Some(h) = &mut s.having {
            walk_expr_mut(h, false, &mut visit);
        }
        if notes.is_empty() {
            return;
        }
        if untyped {
            self.assumptions.push(UNKNOWN_DEPENDENT.to_string());
        }
        let names: Vec<String> = notes.iter().map(|(n, _)| n.clone()).collect();
        let premises = crate::util::dedup(notes.into_iter().flat_map(|(_, p)| p).chain(comparison));
        self.applied.push(AppliedRewrite {
            kind: RewriteKind::AggregateOverDetermined,
            location: label.to_string(),
            detail: format!(
                "ANY_VALUE/MIN/MAX of {} is the one value of the group, written as MAX",
                names.join(", ")
            ),
            premises,
        });
    }
}
"####;

const LEAN: &str = r####"import RustVerdict

/- Generated with --fd-rewrite from crates/kumosql-prover/src/fd_rewrite.rs. Do not edit. -/
namespace RustFdRewrite
open PredicateVerdict

/-- `KeyComparison` of a column: the premise to record, or none. -/
inductive Comparison
  | exact (premise : String)
  | assumed (premise : String)
  | inexact
  deriving DecidableEq

/-- `Env::exact_comparison`: the premises under which every element groups by
    value, or none. -/
def exactComparison (cmp : String → Comparison) : List String → Option (List String)
  | [] => some []
  | e :: es =>
    match cmp e with
{compare}

/-- `Representative`. -/
inductive Mode
  | auto
  | max
  | anyValue
  deriving DecidableEq

/-- `ORDERABLE`. -/
def orderable : List String :=
  [{orderable}]

/-- `Ctx::representative`: the aggregate that reads a dependent of
    comparison `c` and declared base type `ty` from its group, or none. -/
def representative (mode : Mode) (c : Comparison) (ty : Option String) : Option String :=
  if c = .inexact then none else
  let ordered := ty.any orderable.contains
{arms}
  none

/-- A drop loop: the kept item indices, the dropped ones with the premises
    explained for each, and whether it stopped. -/
structure Drop where
  kept : List Nat
  dropped : List (Nat × List String)
  stopped : Bool

def start (n : Nat) : Drop := ⟨List.range n, [], false⟩

/-- The loop body of `group_by`: `cl xs e` is `env.fds.closure(xs).contains(e)`,
    `explain xs goals` its `explain(goals)`. -/
def groupStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    if {group_stop} then { d with stopped := true } else
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if {group_drop} then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- The loop body of `distinct`, over elements that are all present. -/
def distinctStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    if {distinct_stop} then { d with stopped := true } else
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if {distinct_drop} then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- The loop body of `partition_by`, which has no stop. -/
def partitionStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if {partition_drop} then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- Indices from last to first, as `(0..n).rev()`. -/
def loop (step : Drop → Nat → Drop) (n : Nat) : Drop :=
  (List.range n).reverse.foldl step (start n)

/-- What the passes read of a select's shape. -/
structure Shape where
  distinct : Bool
  grouped : Bool
  having : Bool
  qualify : Bool
  aggregates : Bool
  windows : Bool

/-- A rewrite of a select's grouping: kept and dropped item indices, the
    dependents read through an aggregate, and the recorded premises. -/
structure Plan where
  kept : List Nat
  dropped : List Nat
  targets : List (String × String)
  premises : List String

/-- The stand-ins of `group_by` and `distinct`: each dropped element not named
    by a kept item (when `skip`), once, with its representative. -/
def collect (rep : String → Option String) (skip : Bool) (determinant : List String)
    (elems : List (Option String)) : List (String × String) → List (Nat × List String) →
    Option (List (String × String))
  | acc, [] => some acc
  | acc, (i, _) :: rest =>
    let el := (elems.getD i none).getD ""
    if skip && (determinant.contains el || acc.any (·.1 == el)) then
      collect rep skip determinant elems acc rest
    else
      match rep el with
      | some agg => collect rep skip determinant elems (acc ++ [(el, agg)]) rest
      | none => none

/-- `Ctx::group_by`. `elems` are the GROUP BY items as `fd::grouping_expr`
    resolves them, each a column element or none; `blocked` is
    `grouping_blocker`, `allows` the ORDER BY and ordinal checks. -/
def groupBy (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (rep : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (elems : List (Option String)) :
    Option Plan :=
  if {group_few} then none else
  let d := loop (groupStep cl explain elems) elems.length
  if d.dropped.isEmpty then none else
  if blocked then none else
  let determinant := d.kept.filterMap (elems.getD · none)
  match exactComparison cmp determinant with
  | none => none
  | some comparison =>
    match collect rep true determinant elems [] d.dropped with
    | none => none
    | some targets =>
      if allows d.kept targets then
        some ⟨d.kept, d.dropped.map (·.1), targets, dedup (d.dropped.flatMap (·.2) ++ comparison)⟩
      else none

/-- `KeyComparison` of each selected column: the exact and the assumed ones. -/
def classify (cmp : String → Comparison) : List String → List (String × String) × List (String × String)
  | [] => ([], [])
  | e :: es =>
    let (x, a) := classify cmp es
    match cmp e with
{classify}

/-- The `determines` closure of `distinct`: whether the closure of `columns`
    determines every source. `det xs a` is
    `env.fds.closure(xs).determines_source(a)`. -/
def determines (det : List String → String → Bool) (aliases : List String) (columns : List String) :
    Bool :=
  {determines}

/-- `found` in `distinct`: the exact columns alone, or with the assumed ones,
    when their closure determines every source. -/
def found (det : List String → String → Bool) (aliases : List String)
    (exact assumed : List (String × String)) : Option (List (String × String)) :=
  if determines det aliases (exact.map (·.1)) then some exact
  else if determines det aliases ((exact ++ assumed).map (·.1)) then some (exact ++ assumed)
  else none

/-- The result of `distinct`: DISTINCT removed with its premises, or turned
    into a GROUP BY. -/
inductive Distinct
  | removed (premises : List String)
  | grouped (plan : Plan)

/-- `Ctx::distinct`. `items` are the selected column elements, or none when
    an item is not a plain column. -/
def distinct (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (det : List String → String → Bool) (aliases : List String)
    (rep : String → Option String) (blocked : Bool) (allows : List Nat → List (String × String) → Bool)
    (sh : Shape) (items : Option (List String)) : Option Distinct :=
  if {distinct_entry} then none else
  match items with
  | none => none
  | some elems =>
    if elems.isEmpty || elems.eraseDups.length != elems.length then none else
    match found det aliases (classify cmp elems).1 (classify cmp elems).2 with
    | some used =>
      some (.removed (explain (used.map (·.1)) (aliases.map (· ++ ".*")) ++ used.map (·.2)))
    | none =>
      let opts := elems.map some
      let d := loop (distinctStep cl explain opts) elems.length
      if d.dropped.isEmpty then none else
      if blocked then none else
      let determinant := d.kept.filterMap (opts.getD · none)
      match exactComparison cmp determinant with
      | none => none
      | some comparison =>
        match collect rep false determinant opts [] d.dropped with
        | none => none
        | some targets =>
          if allows d.kept targets then
            some (.grouped ⟨d.kept, d.dropped.map (·.1), targets,
              dedup (d.dropped.flatMap (·.2) ++ comparison)⟩)
          else none

/-- `Ctx::partition_by`, for one window whose PARTITION BY items are `elems`:
    the kept items and the premises recorded, when it rewrites the window. -/
def partitionBy (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (elems : List (Option String)) :
    Option (List Nat × List String) :=
  if {partition_entry} then none else
  if elems.length < 2 && !elems.any (·.isSome) then none else
  let d := loop (partitionStep cl explain elems) elems.length
  if d.dropped.isEmpty then none else
  let determinant := d.kept.filterMap (elems.getD · none)
  match exactComparison cmp determinant with
  | none => none
  | some comparison => some (d.kept, d.dropped.flatMap (·.2 ++ comparison))

/-- What `canonical_aggregates` reads of one aggregate call: its name, whether
    it has one argument and no DISTINCT, null treatment, HAVING, ORDER BY or
    LIMIT, and its argument's column element. -/
structure Call where
  name : String
  plain : Bool
  arg : Option String

/-- `Ctx::canonical_aggregates` up to its visitor: the premises of the
    grouping's comparison when the pass runs. `group` is none for GROUP BY ALL,
    ROLLUP and the like or an unresolved item, and the elements of the
    GROUP BY otherwise (none with no GROUP BY). -/
def canonical (cmp : String → Comparison) (sh : Shape) (group : Option (List String)) :
    Option (List String) :=
  match group with
  | none => none
  | some g => if {canonical_qualify} then none else exactComparison cmp g

/-- The visitor of `canonical_aggregates`: the element and premises of a call
    it writes as MAX. -/
def canonicalCall (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (group : List String) (c : Call) : Option (String × List String) :=
  if {canonical_name} then none else
  match c.arg with
  | none => none
  | some el =>
    if {canonical_closed} then none else
    if cmp el = .inexact then none else
    if c.name != "MAX" then some (el, explain group [el]) else none

end RustFdRewrite
"####;
