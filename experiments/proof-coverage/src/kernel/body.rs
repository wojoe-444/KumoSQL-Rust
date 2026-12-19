//! Function bodies. Expressions translate to Lean terms by fixed per-construct rules (KERNEL.md).
//!
//! Control flow is translated in continuation-passing style: a statement that can leave the
//! function (`return`, `?`) or rebind a mutable local is translated together with the rest of
//! its block, which is copied into every branch that continues. `?` is hoisted out of strict
//! operand positions in evaluation order, never out of a branch, a closure or the right side of
//! `&&`/`||`. Since kernel expressions cannot panic, hoisting preserves meaning.
use super::doc::{render, L};
use super::{esc, fail, sccs, Ctx, FnDef, Kind, Shape, R};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{BinOp, Block, Expr, Lit, Member, Pat, Stmt, Token, Type, UnOp};

#[derive(Clone, Copy, PartialEq)]
enum Ret {
    Option,
    Result,
    Other,
}

/// What follows a translated expression.
enum K<'k> {
    /// The value is the result of the function (or of the closure or branch being translated
    /// as a value).
    Ret,
    /// Bind the value to a pattern (or drop a unit value) and continue with the rest of a block.
    Then {
        pat: Option<&'k Pat>,
        rest: &'k [Stmt],
        depth: usize,
        outer: &'k K<'k>,
    },
    /// The end of a loop body: produce the accumulators.
    State(Vec<String>),
}

/// Methods with a prelude model, by name and argument count (excluding the receiver).
const METHODS: &[(&str, usize)] = &[
    // value-preserving conversions
    ("clone", 0),
    ("iter", 0),
    ("into_iter", 0),
    ("as_slice", 0),
    ("as_ref", 0),
    ("as_str", 0),
    ("as_deref", 0),
    ("to_vec", 0),
    ("to_owned", 0),
    ("to_string", 0),
    ("cloned", 0),
    ("copied", 0),
    ("collect", 0),
    // slices, vectors and iterators
    ("len", 0),
    ("is_empty", 0),
    ("map", 1),
    ("filter", 1),
    ("all", 1),
    ("any", 1),
    ("zip", 1),
    ("enumerate", 0),
    ("flat_map", 1),
    ("count", 0),
    ("rev", 0),
    ("find", 1),
    ("position", 1),
    ("chain", 1),
    ("concat", 0),
    ("first", 0),
    ("last", 0),
    ("get", 1),
    ("contains", 1),
    ("fold", 2),
    // Option and bool
    ("is_some", 0),
    ("is_none", 0),
    ("and_then", 1),
    ("unwrap_or", 1),
    ("unwrap_or_default", 0),
    ("ok_or", 1),
    ("or", 1),
    ("or_else", 1),
    ("then_some", 1),
    // strings
    ("chars", 0),
    ("to_lowercase", 0),
    ("to_ascii_lowercase", 0),
    ("is_ascii", 0),
    ("strip_prefix", 1),
    ("starts_with", 1),
    // integers and ordering
    ("checked_add", 1),
    ("checked_sub", 1),
    ("checked_mul", 1),
    ("checked_neg", 0),
    ("cmp", 1),
    ("is_eq", 0),
    ("is_ne", 0),
    ("is_lt", 0),
    ("is_le", 0),
    ("is_gt", 0),
    ("is_ge", 0),
    ("reverse", 0),
];

/// In-place updates of a `let mut` local, as statements.
const MUTATORS: &[(&str, usize)] = &[("push", 1), ("extend", 1), ("sort", 0)];

fn prelude(name: &str) -> String {
    format!("Rust.{}", esc(name))
}

fn strip(e: &Expr) -> &Expr {
    match e {
        Expr::Paren(p) => strip(&p.expr),
        Expr::Group(g) => strip(&g.expr),
        Expr::Reference(r) if r.mutability.is_none() => strip(&r.expr),
        Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => strip(&u.expr),
        _ => e,
    }
}

fn ident_of(e: &Expr) -> Option<String> {
    match strip(e) {
        Expr::Path(p) if p.qself.is_none() && p.path.segments.len() == 1 => {
            let s = &p.path.segments[0];
            matches!(s.arguments, syn::PathArguments::None).then(|| s.ident.to_string())
        }
        Expr::MethodCall(m) if m.method == "as_slice" && m.args.is_empty() => ident_of(&m.receiver),
        _ => None,
    }
}

/// Identifiers a stretch of code mentions (an over-approximation of its free variables).
#[derive(Default)]
struct Mentions(HashSet<String>);

impl<'ast> Visit<'ast> for Mentions {
    fn visit_ident(&mut self, i: &'ast syn::Ident) {
        self.0.insert(i.to_string());
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        for t in m.tokens.clone() {
            collect_tokens(t, &mut self.0);
        }
        syn::visit::visit_macro(self, m);
    }
}

fn collect_tokens(t: proc_macro2::TokenTree, out: &mut HashSet<String>) {
    match t {
        proc_macro2::TokenTree::Ident(i) => {
            out.insert(i.to_string());
        }
        proc_macro2::TokenTree::Group(g) => {
            for t in g.stream() {
                collect_tokens(t, out);
            }
        }
        _ => {}
    }
}

/// Whether an expression has control effects outside closures: `return`, `?`, a loop, a
/// mutation statement or a `let ... else`.
fn effects(e: &Expr) -> bool {
    struct V(bool);
    impl<'ast> Visit<'ast> for V {
        fn visit_expr(&mut self, e: &'ast Expr) {
            match e {
                Expr::Closure(_) => {}
                Expr::Return(_) | Expr::Try(_) | Expr::ForLoop(_) | Expr::Assign(_) => {
                    self.0 = true
                }
                Expr::MethodCall(m) if MUTATORS.iter().any(|(n, _)| m.method == n) => self.0 = true,
                _ => syn::visit::visit_expr(self, e),
            }
        }
        fn visit_local(&mut self, l: &'ast syn::Local) {
            if l.init.as_ref().is_some_and(|i| i.diverge.is_some()) {
                self.0 = true;
            }
            syn::visit::visit_local(self, l);
        }
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            if m.tokens.to_string().contains('?') {
                self.0 = true;
            }
        }
    }
    let mut v = V(false);
    v.visit_expr(e);
    v.0
}

struct Matches {
    input: Expr,
    pat: Pat,
    guard: Option<Expr>,
}

impl syn::parse::Parse for Matches {
    fn parse(tokens: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let input = tokens.parse()?;
        tokens.parse::<Token![,]>()?;
        let pat = Pat::parse_multi_with_leading_vert(tokens)?;
        let guard = if tokens.parse::<Option<Token![if]>>()?.is_some() {
            Some(tokens.parse()?)
        } else {
            None
        };
        tokens.parse::<Option<Token![,]>>()?;
        Ok(Self { input, pat, guard })
    }
}

/// How an arm's body is produced.
enum Body<'b> {
    /// Translate the expression in control position with this continuation.
    Ctl(&'b Expr, &'b K<'b>),
    /// Translate the expression as a value.
    Val(&'b Expr),
    /// A fixed term.
    Fixed(L),
}

struct Arm<'b> {
    pat: &'b Pat,
    guard: Option<&'b Expr>,
    body: Body<'b>,
}

pub struct Fx<'a> {
    cx: &'a Ctx,
    ret: Ret,
    scc: BTreeSet<String>,
    /// Root parameter of every variable bound from a parameter by a pattern.
    roots: HashMap<String, usize>,
    /// Variables bound by a pattern from a parameter: structurally smaller.
    strict: HashSet<String>,
    /// For each recursive call: callee and, per argument, the root of a smaller argument.
    pub calls: Vec<(String, Vec<Option<usize>>)>,
    fresh: usize,
    hoist: Option<Vec<(String, L)>>,
    depth: usize,
    /// Pattern and `let` bindings with the block depth they were made at.
    bound: Vec<(String, usize)>,
    /// Mutable locals with their declaration depth.
    mutable: Vec<(String, usize)>,
    closure: usize,
    in_loop: usize,
}

impl<'a> Fx<'a> {
    fn err<T>(&self, node: &impl Spanned, what: impl std::fmt::Display) -> R<T> {
        fail(&self.cx.file, node, what)
    }

    fn bind(&mut self, name: &str, root: Option<usize>) {
        self.bound.push((name.to_string(), self.depth));
        self.mutable.retain(|(m, _)| m != name);
        match root {
            Some(r) => {
                self.roots.insert(name.to_string(), r);
                self.strict.insert(name.to_string());
            }
            None => {
                self.roots.remove(name);
                self.strict.remove(name);
            }
        }
    }

    fn root(&self, e: &Expr) -> Option<usize> {
        ident_of(e).and_then(|n| self.roots.get(&n).copied())
    }

    fn is_mutable(&self, name: &str) -> bool {
        self.closure == 0 && self.mutable.iter().any(|(m, _)| m == name)
    }

    fn enter(&mut self) -> (usize, usize, usize) {
        self.depth += 1;
        (self.bound.len(), self.mutable.len(), self.depth - 1)
    }

    fn leave(&mut self, saved: (usize, usize, usize)) {
        self.bound.truncate(saved.0);
        self.mutable.truncate(saved.1);
        self.depth = saved.2;
    }

    // ------------------------------------------------------------ patterns

    /// The Lean alternatives of a pattern (or-patterns are expanded), binding its names.
    fn pat(&mut self, p: &Pat, root: Option<usize>, nested: bool) -> R<Vec<String>> {
        let wrap = |s: String, args: usize| {
            if nested && args > 0 {
                format!("({s})")
            } else {
                s
            }
        };
        Ok(match p {
            Pat::Wild(_) => vec!["_".into()],
            Pat::Paren(x) => self.pat(&x.pat, root, nested)?,
            Pat::Reference(r) => {
                if r.mutability.is_some() {
                    return self.err(r, "a `&mut` pattern");
                }
                self.pat(&r.pat, root, nested)?
            }
            Pat::Type(t) => self.pat(&t.pat, root, nested)?,
            Pat::Ident(i) => {
                if i.mutability.is_some() {
                    return self.err(i, "a `mut` binding inside a pattern");
                }
                let name = i.ident.to_string();
                if name == "None" {
                    return Ok(vec!["none".into()]);
                }
                self.bind(&name, root);
                match &i.subpat {
                    None => vec![esc(&name)],
                    Some((_, sub)) => self
                        .pat(sub, root, true)?
                        .into_iter()
                        .map(|s| format!("{}@{s}", esc(&name)))
                        .collect(),
                }
            }
            Pat::Lit(l) => vec![self.lit(&l.lit, l)?],
            Pat::Tuple(t) => {
                let mut alts = vec![Vec::<String>::new()];
                for e in &t.elems {
                    let opts = self.pat(e, root, false)?;
                    alts = alts
                        .into_iter()
                        .flat_map(|prefix| {
                            opts.iter().map(move |o| {
                                let mut v = prefix.clone();
                                v.push(o.clone());
                                v
                            })
                        })
                        .collect();
                }
                if t.elems.is_empty() {
                    return Ok(vec!["()".into()]);
                }
                alts.into_iter()
                    .map(|v| format!("({})", v.join(", ")))
                    .collect()
            }
            Pat::Or(o) => {
                let mut out = Vec::new();
                for case in &o.cases {
                    out.extend(self.pat(case, root, nested)?);
                }
                out
            }
            Pat::Path(pp) => vec![self.ctor_path(&pp.path, pp, 0)?.0],
            Pat::TupleStruct(ts) => {
                let (head, arity) = self.ctor_path(&ts.path, ts, ts.elems.len())?;
                if arity != ts.elems.len() {
                    return self.err(ts, "a constructor pattern with the wrong number of fields");
                }
                let mut parts = Vec::new();
                for e in &ts.elems {
                    if matches!(e, Pat::Rest(_)) {
                        return self.err(e, "`..` in a tuple-variant pattern");
                    }
                    parts.push(self.pat(e, root, true)?);
                }
                product(&head, &parts)
                    .into_iter()
                    .map(|s| wrap(s, parts.len()))
                    .collect()
            }
            Pat::Struct(sp) => {
                let fields = self.struct_fields(&sp.path, sp)?;
                let head = self.ctor_path(&sp.path, sp, fields.len())?.0;
                let mut parts = Vec::new();
                for (f, _) in &fields {
                    let given = sp
                        .fields
                        .iter()
                        .find(|fp| matches!(&fp.member, Member::Named(n) if n == f));
                    parts.push(match given {
                        Some(fp) => self.pat(&fp.pat, root, true)?,
                        None if sp.rest.is_some() => vec!["_".into()],
                        None => return self.err(sp, format!("field {f} missing from the pattern")),
                    });
                }
                for fp in &sp.fields {
                    if !matches!(&fp.member, Member::Named(n) if fields.iter().any(|(f, _)| n == f))
                    {
                        return self.err(fp, "an unknown field");
                    }
                }
                product(&head, &parts)
                    .into_iter()
                    .map(|s| wrap(s, parts.len()))
                    .collect()
            }
            Pat::Slice(s) => {
                let rest = s.elems.iter().position(is_rest);
                match rest {
                    None => {
                        let mut alts = vec![Vec::<String>::new()];
                        for e in &s.elems {
                            let opts = self.pat(e, root, false)?;
                            alts = cross(alts, &opts);
                        }
                        alts.into_iter()
                            .map(|v| format!("[{}]", v.join(", ")))
                            .collect()
                    }
                    Some(i) if i + 1 == s.elems.len() => {
                        let mut alts = vec![Vec::<String>::new()];
                        for e in s.elems.iter().take(i) {
                            let opts = self.pat(e, root, true)?;
                            alts = cross(alts, &opts);
                        }
                        let tail = match s.elems.iter().nth(i).expect("rest") {
                            Pat::Ident(id) => {
                                let n = id.ident.to_string();
                                self.bind(&n, root);
                                esc(&n)
                            }
                            _ => "_".into(),
                        };
                        let body: Vec<String> = alts
                            .into_iter()
                            .map(|v| {
                                let mut parts = v;
                                parts.push(tail.clone());
                                parts.join(" :: ")
                            })
                            .collect();
                        if nested {
                            body.into_iter().map(|b| format!("({b})")).collect()
                        } else {
                            body
                        }
                    }
                    Some(_) => return self.err(s, "a slice pattern with `..` before the end"),
                }
            }
            Pat::Rest(r) => return self.err(r, "`..` outside a slice pattern"),
            other => return self.err(other, "this pattern"),
        })
    }

    /// The constructor a path names and its field count.
    fn ctor_path(&self, path: &syn::Path, at: &impl Spanned, args: usize) -> R<(String, usize)> {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        match segs.as_slice() {
            ["None"] => return Ok(("none".into(), 0)),
            ["Some"] => return Ok(("some".into(), 1)),
            ["Ok"] => return Ok(("Except.ok".into(), 1)),
            ["Err"] => return Ok(("Except.error".into(), 1)),
            [.., "Ordering", v] if self.cx.ordering || segs.len() == 4 => {
                let lean = match *v {
                    "Less" => "Ordering.lt",
                    "Equal" => "Ordering.eq",
                    "Greater" => "Ordering.gt",
                    _ => return self.err(at, "an unknown Ordering variant"),
                };
                return Ok((lean.into(), 0));
            }
            _ => {}
        }
        match segs.as_slice() {
            [ty, v] => {
                let Some(def) = self.cx.types.get(*ty) else {
                    return self.err(at, format!("unknown enum {ty}"));
                };
                let Kind::Enum(variants) = &def.kind else {
                    return self.err(at, format!("{ty} is not an enum"));
                };
                let Some((_, shape)) = variants.iter().find(|(n, _)| n == v) else {
                    return self.err(at, format!("{ty} has no variant {v}"));
                };
                Ok((format!("{}.{}", def.lean, esc(v)), shape.arity()))
            }
            [ty] => match self.cx.types.get(*ty) {
                Some(def) if matches!(def.kind, Kind::Struct(_)) => {
                    let n = if let Kind::Struct(f) = &def.kind {
                        f.len()
                    } else {
                        0
                    };
                    Ok((format!("{}.mk", def.lean), n))
                }
                _ => self.err(at, format!("unknown constructor {ty} with {args} fields")),
            },
            _ => self.err(at, "a constructor path"),
        }
    }

    /// The declared fields, in order, of a struct or a struct variant.
    fn struct_fields(&self, path: &syn::Path, at: &impl Spanned) -> R<Vec<(String, Type)>> {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        match segs.as_slice() {
            [ty] => match self.cx.types.get(ty).map(|d| &d.kind) {
                Some(Kind::Struct(f)) => Ok(f.clone()),
                _ => self.err(at, format!("unknown struct {ty}")),
            },
            [ty, v] => match self.cx.types.get(ty).map(|d| &d.kind) {
                Some(Kind::Enum(vs)) => match vs.iter().find(|(n, _)| n == v) {
                    Some((_, Shape::Named(f))) => Ok(f.clone()),
                    _ => self.err(at, format!("{ty}::{v} is not a struct variant")),
                },
                _ => self.err(at, format!("unknown enum {ty}")),
            },
            _ => self.err(at, "a struct path"),
        }
    }

    fn irrefutable(&self, p: &Pat) -> bool {
        match p {
            Pat::Wild(_) => true,
            Pat::Ident(i) => i.subpat.is_none() && i.ident != "None",
            Pat::Paren(x) => self.irrefutable(&x.pat),
            Pat::Reference(r) => self.irrefutable(&r.pat),
            Pat::Type(t) => self.irrefutable(&t.pat),
            Pat::Tuple(t) => t.elems.iter().all(|e| self.irrefutable(e)),
            Pat::Struct(s) => {
                s.path.segments.len() == 1 && s.fields.iter().all(|f| self.irrefutable(&f.pat))
            }
            _ => false,
        }
    }

    // ------------------------------------------------------------ literals

    fn lit(&self, l: &Lit, at: &impl Spanned) -> R<String> {
        Ok(match l {
            Lit::Int(i) => {
                let digits = i.base10_digits();
                match i.suffix() {
                    "" => digits.to_string(),
                    "i64" => format!("({digits} : Int64)"),
                    "usize" => format!("({digits} : Nat)"),
                    s => return self.err(at, format!("an integer literal with suffix {s}")),
                }
            }
            Lit::Bool(b) => b.value.to_string(),
            Lit::Str(s) => lean_string(&s.value()),
            Lit::Char(c) => format!("'{}'", escape_char(c.value(), '\'')),
            _ => return self.err(at, "this literal"),
        })
    }

    // ------------------------------------------------------------ expressions

    /// An expression as a value. `?` is hoisted when hoisting is active.
    fn expr(&mut self, e: &Expr) -> R<L> {
        Ok(match e {
            Expr::Paren(p) => self.expr(&p.expr)?,
            Expr::Group(g) => self.expr(&g.expr)?,
            Expr::Lit(l) => L::a(self.lit(&l.lit, l)?),
            Expr::Path(p) => self.path_value(p)?,
            Expr::Reference(r) => {
                if r.mutability.is_some() {
                    return self.err(r, "a mutable borrow");
                }
                self.expr(&r.expr)?
            }
            Expr::Unary(u) => match u.op {
                UnOp::Deref(_) => self.expr(&u.expr)?,
                UnOp::Not(_) => L::Not(Box::new(self.expr(&u.expr)?)),
                UnOp::Neg(_) => match &*u.expr {
                    Expr::Lit(syn::ExprLit {
                        lit: Lit::Int(i), ..
                    }) => L::a(format!("(-{})", self.lit(&Lit::Int(i.clone()), i)?)),
                    _ => return self.err(u, "negation (use checked_neg)"),
                },
                _ => return self.err(u, "this unary operator"),
            },
            Expr::Binary(b) => self.binary(b)?,
            Expr::Call(c) => self.call(c)?,
            Expr::MethodCall(m) => self.method(m)?,
            Expr::Field(f) => {
                let base = self.expr(&f.base)?;
                let Member::Named(n) = &f.member else {
                    return self.err(f, "a tuple field (destructure with a pattern)");
                };
                let b = render(&base, 0);
                if matches!(base, L::A(_)) && !b.contains(' ') {
                    L::a(format!("{b}.{}", esc(&n.to_string())))
                } else {
                    L::a(format!("({b}).{}", esc(&n.to_string())))
                }
            }
            Expr::Struct(s) => {
                if s.rest.is_some() {
                    return self.err(s, "struct update syntax");
                }
                let fields = self.struct_fields(&s.path, s)?;
                let head = self.ctor_path(&s.path, s, fields.len())?.0;
                let mut args = Vec::new();
                for (f, _) in &fields {
                    let Some(fv) = s
                        .fields
                        .iter()
                        .find(|fv| matches!(&fv.member, Member::Named(n) if n == f))
                    else {
                        return self.err(s, format!("field {f} missing"));
                    };
                    args.push(self.expr(&fv.expr)?);
                }
                if s.fields.len() != fields.len() {
                    return self.err(s, "an unknown or repeated field");
                }
                L::app(head, args)
            }
            Expr::Tuple(t) => {
                let parts: R<Vec<L>> = t.elems.iter().map(|x| self.expr(x)).collect();
                L::Tuple(parts?)
            }
            Expr::Macro(m) => self.mac(&m.mac)?,
            Expr::Closure(c) => self.closure(c)?,
            Expr::Try(t) => {
                if self.closure > 0 {
                    return self.err(t, "`?` inside a closure");
                }
                if self.hoist.is_none() {
                    return self.err(
                        t,
                        "`?` in a branch, loop or short-circuit operand (bind it with let first)",
                    );
                }
                let inner = self.expr(&t.expr)?;
                self.fresh += 1;
                let name = format!("«?{}»", self.fresh);
                self.hoist
                    .as_mut()
                    .expect("hoisting")
                    .push((name.clone(), inner));
                L::a(name)
            }
            Expr::If(_) | Expr::Match(_) | Expr::Block(_) => {
                if effects(e) {
                    return self.err(
                        e,
                        "control flow inside an expression (bind it with let first)",
                    );
                }
                let saved = self.hoist.take();
                let v = match e {
                    Expr::Block(b) if b.label.is_none() => self.block_val(&b.block),
                    Expr::Block(b) => self.err(b, "a labeled block"),
                    _ => self.branch_value(e),
                };
                self.hoist = saved;
                v?
            }
            Expr::Return(r) => return self.err(r, "`return` inside an expression"),
            other => return self.err(other, "this expression"),
        })
    }

    fn path_value(&mut self, p: &syn::ExprPath) -> R<L> {
        if p.qself.is_some() {
            return self.err(p, "a qualified path");
        }
        let segs: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        if segs.len() == 1 {
            let n = &segs[0];
            if n == "None" {
                return Ok(L::a("none"));
            }
            if matches!(n.as_str(), "Some" | "Ok" | "Err") {
                return Ok(L::a(self.ctor_path(&p.path, p, 1)?.0));
            }
            if let Some(f) = self.cx.fns.get(n) {
                if self.scc.contains(n) {
                    return self.err(p, "a recursive function used as a value");
                }
                return Ok(L::a(f.lean.clone()));
            }
            return Ok(L::a(esc(n)));
        }
        Ok(L::a(self.ctor_path(&p.path, p, 0)?.0))
    }

    fn binary(&mut self, b: &syn::ExprBinary) -> R<L> {
        let l = self.expr(&b.left)?;
        let short = matches!(b.op, BinOp::And(_) | BinOp::Or(_));
        let r = if short {
            let saved = self.hoist.take();
            let r = self.expr(&b.right);
            self.hoist = saved;
            r?
        } else {
            self.expr(&b.right)?
        };
        let cmp = |f: &str| {
            Ok(L::App(
                Box::new(L::a(prelude(f))),
                vec![l.clone(), r.clone()],
            ))
        };
        match b.op {
            BinOp::And(_) => Ok(L::Op(Box::new(l), "&&", Box::new(r))),
            BinOp::Or(_) => Ok(L::Op(Box::new(l), "||", Box::new(r))),
            BinOp::Eq(_) => Ok(L::Op(Box::new(l), "==", Box::new(r))),
            BinOp::Ne(_) => Ok(L::Op(Box::new(l), "!=", Box::new(r))),
            BinOp::Lt(_) => cmp("lt"),
            BinOp::Le(_) => cmp("le"),
            BinOp::Gt(_) => cmp("gt"),
            BinOp::Ge(_) => cmp("ge"),
            _ => self.err(b, "this operator (use checked arithmetic)"),
        }
    }

    fn args(&mut self, args: &Punctuated<Expr, Token![,]>) -> R<Vec<L>> {
        args.iter().map(|a| self.expr(a)).collect()
    }

    fn call(&mut self, c: &syn::ExprCall) -> R<L> {
        let Expr::Path(p) = &*c.func else {
            return self.err(c, "a call of a computed function");
        };
        let segs: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        match (segs.as_slice(), c.args.len()) {
            (["Box", "new"], 1) => return self.expr(&c.args[0]),
            (["Vec", "new"] | ["String", "new"], 0) => {
                return Ok(L::a(if segs[0] == "Vec" { "[]" } else { "\"\"" }))
            }
            _ => {}
        }
        if let [name] = segs.as_slice() {
            if let Some(f) = self.cx.fns.get(*name) {
                if f.params.len() != c.args.len() {
                    return self.err(c, format!("{name} called with {} arguments", c.args.len()));
                }
                let lean = f.lean.clone();
                if self.scc.contains(*name) {
                    if self.closure > 0 {
                        return self.err(c, "a recursive call inside a closure");
                    }
                    let roots = c
                        .args
                        .iter()
                        .map(|a| {
                            ident_of(a)
                                .filter(|n| self.strict.contains(n))
                                .and_then(|n| self.roots.get(&n).copied())
                        })
                        .collect();
                    self.calls.push((name.to_string(), roots));
                }
                let args = self.args(&c.args)?;
                return Ok(L::App(Box::new(L::a(lean)), args));
            }
        }
        let (head, arity) = self.ctor_path(&p.path, p, c.args.len())?;
        if arity != c.args.len() {
            return self.err(c, "a constructor applied to the wrong number of fields");
        }
        let args = self.args(&c.args)?;
        Ok(L::App(Box::new(L::a(head)), args))
    }

    fn method(&mut self, m: &syn::ExprMethodCall) -> R<L> {
        let name = m.method.to_string();
        if let Some(tf) = &m.turbofish {
            let ok = name == "collect"
                && tf.args.len() == 1
                && matches!(&tf.args[0], syn::GenericArgument::Type(Type::Path(t))
                    if t.path.segments.len() == 1 && t.path.segments[0].ident == "Vec");
            if !ok {
                return self.err(tf, "a turbofish other than collect::<Vec<_>>");
            }
        }
        if MUTATORS.iter().any(|(n, _)| *n == name) {
            return self.err(
                m,
                format!("`{name}` outside a statement that updates a `let mut` local"),
            );
        }
        let Some((_, arity)) = METHODS.iter().find(|(n, _)| *n == name) else {
            return self.err(&m.method, format!("method `{name}` (not in the prelude)"));
        };
        if *arity != m.args.len() {
            return self.err(m, format!("`{name}` with {} arguments", m.args.len()));
        }
        let recv = self.expr(&m.receiver)?;
        let mut args = vec![recv];
        for a in &m.args {
            // A closure argument may not hoist `?` out of itself; the closure rule refuses it.
            args.push(self.expr(a)?);
        }
        Ok(L::App(Box::new(L::a(prelude(&name))), args))
    }

    fn mac(&mut self, m: &syn::Macro) -> R<L> {
        let name = m
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();
        match name.as_str() {
            "vec" if m.path.segments.len() == 1 => {
                let items = m
                    .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                    .or_else(|_| self.err(m, "vec![x; n]"))?;
                let parts: R<Vec<L>> = items.iter().map(|x| self.expr(x)).collect();
                Ok(L::List(parts?))
            }
            "matches" if m.path.segments.len() == 1 => {
                let mm: Matches = m
                    .parse_body()
                    .map_err(|e| format!("{}: matches!: {e}", self.cx.file))?;
                let wild: Pat = syn::parse_quote!(_);
                let arms = vec![
                    Arm {
                        pat: &mm.pat,
                        guard: mm.guard.as_ref(),
                        body: Body::Fixed(L::a("true")),
                    },
                    Arm {
                        pat: &wild,
                        guard: None,
                        body: Body::Fixed(L::a("false")),
                    },
                ];
                let saved = self.hoist.take();
                let r = self.arms(&mm.input, arms, true);
                self.hoist = saved;
                r
            }
            _ => self.err(m, format!("macro {name}!")),
        }
    }

    fn closure(&mut self, c: &syn::ExprClosure) -> R<L> {
        if c.asyncness.is_some() || c.constness.is_some() {
            return self.err(c, "an async or const closure");
        }
        let saved_hoist = self.hoist.take();
        let saved = self.enter();
        self.closure += 1;
        let mut params = Vec::new();
        for p in &c.inputs {
            let alts = self.pat(p, None, true)?;
            let [one] = alts.as_slice() else {
                return self.err(p, "an or-pattern closure parameter");
            };
            let typed = match p {
                Pat::Type(t) => format!("({one} : {})", self.cx.ty(&t.ty, false)?),
                _ if one.starts_with('(') || !one.contains(' ') => one.clone(),
                _ => format!("({one})"),
            };
            params.push(typed);
        }
        if params.is_empty() {
            params.push("()".into());
        }
        let body = self.ctl(&c.body, &K::Ret);
        self.closure -= 1;
        self.leave(saved);
        self.hoist = saved_hoist;
        Ok(L::Fun(params, Box::new(body?)))
    }

    /// Translate with `?` hoisting active, then wrap the hoisted matches around `f`'s result.
    fn hoisted(&mut self, e: &Expr, f: impl FnOnce(&mut Self, L) -> R<L>) -> R<L> {
        let saved = self.hoist.replace(Vec::new());
        let v = self.expr(e);
        let hs = std::mem::replace(&mut self.hoist, saved).unwrap_or_default();
        let v = v?;
        if !hs.is_empty() && (self.in_loop > 0 || self.closure > 0) {
            return self.err(e, "`?` inside a loop or closure");
        }
        if !hs.is_empty() && self.ret == Ret::Other {
            return self.err(
                e,
                "`?` in a function that returns neither Option nor Result",
            );
        }
        let mut body = f(self, v)?;
        for (name, val) in hs.into_iter().rev() {
            let arms = match self.ret {
                Ret::Result => vec![
                    (format!("Except.ok {name}"), body),
                    ("Except.error e".to_string(), L::a("(Except.error e)")),
                ],
                _ => vec![
                    (format!("some {name}"), body),
                    ("none".to_string(), L::a("none")),
                ],
            };
            body = L::Match(vec![val], arms);
        }
        Ok(body)
    }

    // ------------------------------------------------------------ control

    /// An expression in control position, followed by `k`.
    fn ctl(&mut self, e: &Expr, k: &K) -> R<L> {
        match e {
            Expr::Paren(p) => self.ctl(&p.expr, k),
            Expr::Return(r) => {
                if self.closure > 0 || self.in_loop > 0 {
                    return self.err(r, "`return` inside a closure or loop");
                }
                match &r.expr {
                    Some(v) => self.hoisted(v, |_, v| Ok(v)),
                    None => self.err(r, "`return` without a value"),
                }
            }
            Expr::Block(b) if b.label.is_none() => {
                let saved = self.enter();
                let v = self.stmts(&b.block.stmts, k);
                self.leave(saved);
                v
            }
            Expr::If(_) | Expr::Match(_) if !effects(e) => {
                let saved = self.hoist.take();
                let v = self.branch_value(e);
                self.hoist = saved;
                let v = v?;
                self.apply(k, v, None)
            }
            Expr::If(i) => self.if_ctl(i, k),
            Expr::Match(m) => {
                let arms: Vec<Arm> = m
                    .arms
                    .iter()
                    .map(|a| Arm {
                        pat: &a.pat,
                        guard: a.guard.as_ref().map(|(_, g)| &**g),
                        body: Body::Ctl(&a.body, k),
                    })
                    .collect();
                self.hoisted_arms(&m.expr, arms)
            }
            _ => {
                let root = self.root(e);
                self.hoisted(e, |s, v| s.apply(k, v, root))
            }
        }
    }

    /// An `if`, `if let` or `match` without control effects, as a value.
    fn branch_value(&mut self, e: &Expr) -> R<L> {
        match e {
            Expr::If(i) => {
                let Some((_, els)) = &i.else_branch else {
                    return self.err(i, "`if` without `else` used as a value");
                };
                if let Expr::Let(l) = &*i.cond {
                    let then = Expr::Block(syn::ExprBlock {
                        attrs: Vec::new(),
                        label: None,
                        block: i.then_branch.clone(),
                    });
                    let wild: Pat = syn::parse_quote!(_);
                    let arms = vec![
                        Arm {
                            pat: &l.pat,
                            guard: None,
                            body: Body::Val(&then),
                        },
                        Arm {
                            pat: &wild,
                            guard: None,
                            body: Body::Val(els),
                        },
                    ];
                    return self.arms(&l.expr, arms, false);
                }
                let c = self.expr(&i.cond)?;
                let t = self.block_val(&i.then_branch)?;
                let e2 = self.ctl(els, &K::Ret)?;
                Ok(L::If(Box::new(c), Box::new(t), Box::new(e2)))
            }
            Expr::Match(m) => {
                let arms: Vec<Arm> = m
                    .arms
                    .iter()
                    .map(|a| Arm {
                        pat: &a.pat,
                        guard: a.guard.as_ref().map(|(_, g)| &**g),
                        body: Body::Val(&a.body),
                    })
                    .collect();
                self.arms(&m.expr, arms, false)
            }
            other => self.err(other, "this expression"),
        }
    }

    fn block_val(&mut self, b: &Block) -> R<L> {
        let saved = self.enter();
        let v = self.stmts(&b.stmts, &K::Ret);
        self.leave(saved);
        v
    }

    fn if_ctl(&mut self, i: &syn::ExprIf, k: &K) -> R<L> {
        let empty: Expr = syn::parse_quote!({});
        let els: &Expr = match &i.else_branch {
            Some((_, e)) => e,
            None => &empty,
        };
        let then: Expr = Expr::Block(syn::ExprBlock {
            attrs: Vec::new(),
            label: None,
            block: i.then_branch.clone(),
        });
        if let Expr::Let(l) = &*i.cond {
            let wild: Pat = syn::parse_quote!(_);
            let arms = vec![
                Arm {
                    pat: &l.pat,
                    guard: None,
                    body: Body::Ctl(&then, k),
                },
                Arm {
                    pat: &wild,
                    guard: None,
                    body: Body::Ctl(els, k),
                },
            ];
            return self.hoisted_arms(&l.expr, arms);
        }
        let cond = i.cond.clone();
        self.hoisted(&cond, |s, c| {
            let t = s.ctl(&then, k)?;
            let e = s.ctl(els, k)?;
            Ok(L::If(Box::new(c), Box::new(t), Box::new(e)))
        })
    }

    fn hoisted_arms(&mut self, scrutinee: &Expr, arms: Vec<Arm>) -> R<L> {
        // Hoist `?` out of the scrutinee only; arms are branches.
        let saved = self.hoist.replace(Vec::new());
        let r = self.arms(scrutinee, arms, false);
        let hs = std::mem::replace(&mut self.hoist, saved).unwrap_or_default();
        let mut body = r?;
        if !hs.is_empty() && (self.in_loop > 0 || self.closure > 0 || self.ret == Ret::Other) {
            return self.err(scrutinee, "`?` here");
        }
        for (name, val) in hs.into_iter().rev() {
            let arms = match self.ret {
                Ret::Result => vec![
                    (format!("Except.ok {name}"), body),
                    ("Except.error e".to_string(), L::a("(Except.error e)")),
                ],
                _ => vec![
                    (format!("some {name}"), body),
                    ("none".to_string(), L::a("none")),
                ],
            };
            body = L::Match(vec![val], arms);
        }
        Ok(body)
    }

    /// A `match` with Rust semantics: arms in order, a failing guard falls through to the later
    /// arms. `hoist_off` translates the scrutinee without hoisting.
    fn arms(&mut self, scrutinee: &Expr, arms: Vec<Arm>, hoist_off: bool) -> R<L> {
        let saved = if hoist_off { self.hoist.take() } else { None };
        // A tuple scrutinee matched only by tuple patterns becomes a multi-way match.
        let multi = match strip(scrutinee) {
            Expr::Tuple(t) if t.elems.len() > 1 => {
                let n = t.elems.len();
                arms.iter()
                    .all(|a| match strip_pat(a.pat) {
                        Pat::Tuple(pt) => pt.elems.len() == n,
                        Pat::Wild(_) => true,
                        Pat::Or(o) => o
                            .cases
                            .iter()
                            .all(|c| matches!(strip_pat(c), Pat::Tuple(pt) if pt.elems.len() == n)),
                        _ => false,
                    })
                    .then(|| t.elems.iter().collect::<Vec<_>>())
            }
            _ => None,
        };
        let (scrs, roots): (Vec<L>, Vec<Option<usize>>) = match &multi {
            Some(es) => {
                let mut v = Vec::new();
                let mut r = Vec::new();
                for x in es {
                    v.push(self.expr(x)?);
                    r.push(self.root(x));
                }
                (v, r)
            }
            None => (vec![self.expr(scrutinee)?], vec![self.root(scrutinee)]),
        };
        if hoist_off {
            self.hoist = saved;
        }
        let guarded = arms.iter().any(|a| a.guard.is_some());
        let (prefix, scrs) = if guarded
            && scrs
                .iter()
                .any(|s| !matches!(s, L::A(x) if !x.contains(' ')))
        {
            self.fresh += 1;
            let names: Vec<String> = (0..scrs.len())
                .map(|i| format!("«m{}_{i}»", self.fresh))
                .collect();
            (
                Some((names.clone(), scrs)),
                names.into_iter().map(L::A).collect(),
            )
        } else {
            (None, scrs)
        };
        let mut body = self.arms_from(&scrs, &roots, multi.is_some(), &arms)?;
        if let Some((names, values)) = prefix {
            for (n, v) in names.into_iter().zip(values).rev() {
                body = L::Let(n, Box::new(v), Box::new(body));
            }
        }
        Ok(body)
    }

    fn arm_pat(&mut self, p: &Pat, roots: &[Option<usize>], multi: bool) -> R<Vec<String>> {
        if !multi {
            return self.pat(p, roots[0], false);
        }
        let cases: Vec<&Pat> = match strip_pat(p) {
            Pat::Or(o) => o.cases.iter().collect(),
            other => vec![other],
        };
        let mut out = Vec::new();
        for c in cases {
            match strip_pat(c) {
                Pat::Wild(_) => out.push(vec!["_"; roots.len()].join(", ")),
                Pat::Tuple(t) => {
                    let mut alts = vec![Vec::<String>::new()];
                    for (e, r) in t.elems.iter().zip(roots) {
                        let opts = self.pat(e, *r, false)?;
                        alts = cross(alts, &opts);
                    }
                    out.extend(alts.into_iter().map(|v| v.join(", ")));
                }
                other => return self.err(other, "a pattern in a multi-way match"),
            }
        }
        Ok(out)
    }

    fn arms_from(
        &mut self,
        scrs: &[L],
        roots: &[Option<usize>],
        multi: bool,
        arms: &[Arm],
    ) -> R<L> {
        let mut out = Vec::new();
        for (i, arm) in arms.iter().enumerate() {
            let saved = self.enter();
            let alts = self.arm_pat(arm.pat, roots, multi)?;
            let pats = alts.join(" | ");
            let result = match arm.guard {
                None => self.arm_body(&arm.body),
                Some(g) => {
                    let saved_h = self.hoist.take();
                    let guard = self.expr(g);
                    self.hoist = saved_h;
                    let guard = guard?;
                    let then = self.arm_body(&arm.body)?;
                    let rest_arms = &arms[i + 1..];
                    if rest_arms.is_empty() {
                        self.leave(saved);
                        return self.err(g, "a guarded last arm");
                    }
                    let fallthrough = self.arms_from(scrs, roots, multi, rest_arms)?;
                    let whole = L::If(Box::new(guard), Box::new(then), Box::new(fallthrough));
                    self.leave(saved);
                    out.push((pats, whole));
                    let irrefutable = if multi {
                        match strip_pat(arm.pat) {
                            Pat::Tuple(t) => t.elems.iter().all(|e| self.irrefutable(e)),
                            p => self.irrefutable(p),
                        }
                    } else {
                        self.irrefutable(arm.pat)
                    };
                    if !irrefutable {
                        let saved2 = self.enter();
                        let rest = self.arms_from(scrs, roots, multi, rest_arms);
                        self.leave(saved2);
                        out.push((vec!["_"; scrs.len()].join(", "), rest?));
                    }
                    return Ok(L::Match(scrs.to_vec(), out));
                }
            };
            self.leave(saved);
            out.push((pats, result?));
        }
        Ok(L::Match(scrs.to_vec(), out))
    }

    fn arm_body(&mut self, b: &Body) -> R<L> {
        match b {
            Body::Ctl(e, k) => self.ctl(e, k),
            Body::Val(e) => {
                let saved = self.hoist.take();
                let v = self.ctl(e, &K::Ret);
                self.hoist = saved;
                v
            }
            Body::Fixed(l) => Ok(l.clone()),
        }
    }

    /// Continue with `k` after a value.
    fn apply(&mut self, k: &K, v: L, root: Option<usize>) -> R<L> {
        match k {
            K::Ret => Ok(v),
            K::State(vars) => Ok(state(vars)),
            K::Then {
                pat,
                rest,
                depth,
                outer,
            } => {
                // The continuation is copied into this scope: names bound since it was created
                // must not capture names it mentions.
                let mut m = Mentions::default();
                for s in rest.iter() {
                    m.visit_stmt(s);
                }
                let mut o: &K = outer;
                while let K::Then { rest, outer, .. } = o {
                    for s in rest.iter() {
                        m.visit_stmt(s);
                    }
                    o = outer;
                }
                if let K::State(vars) = o {
                    m.0.extend(vars.iter().cloned());
                }
                for (name, d) in &self.bound {
                    if *d > *depth && m.0.contains(name) {
                        return Err(format!(
                            "unsupported Rust in kernel {}: `{name}` is bound in an inner block and also used after it (rename one)",
                            self.cx.file
                        ));
                    }
                }
                let saved_depth = self.depth;
                self.depth = *depth;
                let r = match pat {
                    None => self.stmts(rest, outer),
                    Some(p) => self.bind_pat(p, v, root, |s| s.stmts(rest, outer)),
                };
                self.depth = saved_depth;
                r
            }
        }
    }

    /// `let p := v; body`.
    fn bind_pat(
        &mut self,
        p: &Pat,
        v: L,
        root: Option<usize>,
        body: impl FnOnce(&mut Self) -> R<L>,
    ) -> R<L> {
        let (inner, ty) = match p {
            Pat::Type(t) => (&*t.pat, Some(self.cx.ty(&t.ty, false)?)),
            _ => (p, None),
        };
        if let Pat::Ident(i) = inner {
            if i.subpat.is_none() && i.by_ref.is_none() {
                let name = i.ident.to_string();
                self.bind(&name, root);
                if i.mutability.is_some() {
                    if self.closure > 0 {
                        return self.err(i, "`let mut` inside a closure");
                    }
                    self.mutable.push((name.clone(), self.depth));
                }
                let lhs = match ty {
                    Some(t) => format!("{} : {t}", esc(&name)),
                    None => esc(&name),
                };
                let b = body(self)?;
                return Ok(L::Let(lhs, Box::new(v), Box::new(b)));
            }
        }
        if !self.irrefutable(inner) {
            return self.err(p, "a refutable `let` pattern without `else`");
        }
        let alts = self.pat(inner, root, false)?;
        let [one] = alts.as_slice() else {
            return self.err(p, "an or-pattern in `let`");
        };
        let one = one.clone();
        let b = body(self)?;
        if matches!(inner, Pat::Tuple(_) | Pat::Wild(_)) {
            Ok(L::Let(one, Box::new(v), Box::new(b)))
        } else {
            Ok(L::Match(vec![v], vec![(one, b)]))
        }
    }

    /// The statements of a block, then `k`.
    fn stmts(&mut self, ss: &[Stmt], k: &K) -> R<L> {
        let Some((first, rest)) = ss.split_first() else {
            return self.apply(k, L::Tuple(Vec::new()), None);
        };
        match first {
            Stmt::Expr(e, None) if rest.is_empty() => self.ctl(e, k),
            Stmt::Local(l) => {
                if !l.attrs.is_empty() {
                    return self.err(l, "an attribute on `let`");
                }
                let Some(init) = &l.init else {
                    return self.err(l, "`let` without a value");
                };
                match &init.diverge {
                    Some((_, els)) => {
                        let root = self.root(&init.expr);
                        let pat = &l.pat;
                        let saved = self.hoist.replace(Vec::new());
                        let v = self.expr(&init.expr);
                        let hs = std::mem::replace(&mut self.hoist, saved).unwrap_or_default();
                        let v = v?;
                        let alts = self.pat(pat, root, false)?;
                        let cont = self.stmts(rest, k)?;
                        let other = self.ctl(els, &K::Ret)?;
                        let mut body =
                            L::Match(vec![v], vec![(alts.join(" | "), cont), ("_".into(), other)]);
                        if !hs.is_empty() && (self.in_loop > 0 || self.ret == Ret::Other) {
                            return self.err(l, "`?` here");
                        }
                        for (name, val) in hs.into_iter().rev() {
                            body = L::Match(
                                vec![val],
                                vec![
                                    (format!("some {name}"), body),
                                    ("none".into(), L::a("none")),
                                ],
                            );
                        }
                        Ok(body)
                    }
                    None => {
                        let next = K::Then {
                            pat: Some(&l.pat),
                            rest,
                            depth: self.depth,
                            outer: k,
                        };
                        self.ctl(&init.expr, &next)
                    }
                }
            }
            Stmt::Expr(e, _) => self.statement(e, rest, k),
            Stmt::Item(i) => self.err(i, "an item inside a function"),
            Stmt::Macro(m) => self.err(m, "a macro statement"),
        }
    }

    fn statement(&mut self, e: &Expr, rest: &[Stmt], k: &K) -> R<L> {
        match e {
            Expr::Return(_) => {
                if !rest.is_empty() {
                    return self.err(e, "statements after `return`");
                }
                self.ctl(e, k)
            }
            Expr::ForLoop(f) => self.for_loop(f, rest, k),
            Expr::Assign(a) => {
                let Some(name) = ident_of(&a.left).filter(|n| self.is_mutable(n)) else {
                    return self.err(a, "assignment to something other than a `let mut` local");
                };
                let rhs = (*a.right).clone();
                self.hoisted(&rhs, |s, v| {
                    let body = s.stmts(rest, k)?;
                    Ok(L::Let(esc(&name), Box::new(v), Box::new(body)))
                })
            }
            Expr::MethodCall(m) if MUTATORS.iter().any(|(n, _)| m.method == n) => {
                let name = m.method.to_string();
                let Some(var) = ident_of(&m.receiver).filter(|n| self.is_mutable(n)) else {
                    return self.err(
                        m,
                        format!("`{name}` on something other than a `let mut` local"),
                    );
                };
                let arity = MUTATORS
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, a)| *a)
                    .unwrap_or(0);
                if m.args.len() != arity {
                    return self.err(m, format!("`{name}` with {} arguments", m.args.len()));
                }
                let call: Expr = if arity == 0 {
                    let r = &m.receiver;
                    syn::parse_quote!(#r)
                } else {
                    m.args[0].clone()
                };
                let var2 = var.clone();
                self.hoisted(&call, |s, v| {
                    let mut args = vec![L::a(esc(&var2))];
                    if arity == 1 {
                        args.push(v);
                    }
                    let update = L::App(Box::new(L::a(prelude(&name))), args);
                    let body = s.stmts(rest, k)?;
                    Ok(L::Let(esc(&var2), Box::new(update), Box::new(body)))
                })
            }
            Expr::MethodCall(m) => self.err(
                &m.method,
                format!(
                    "method `{}` as a statement (not a prelude mutator)",
                    m.method
                ),
            ),
            Expr::If(_) | Expr::Match(_) | Expr::Block(_) => {
                let next = K::Then {
                    pat: None,
                    rest,
                    depth: self.depth,
                    outer: k,
                };
                if !effects(e) {
                    return self.err(e, "a statement without effect");
                }
                self.ctl(e, &next)
            }
            Expr::Try(_) => self.hoisted(e, |s, _| s.stmts(rest, k)),
            other => self.err(other, "a statement without effect"),
        }
    }

    fn for_loop(&mut self, f: &syn::ExprForLoop, rest: &[Stmt], k: &K) -> R<L> {
        if f.label.is_some() {
            return self.err(f, "a labeled loop");
        }
        // Accumulators: `let mut` locals the body updates.
        struct V<'b, 'c>(&'b Fx<'c>, Vec<String>);
        impl<'ast> Visit<'ast> for V<'_, '_> {
            fn visit_expr(&mut self, e: &'ast Expr) {
                let target = match e {
                    Expr::Assign(a) => ident_of(&a.left),
                    Expr::MethodCall(m) if MUTATORS.iter().any(|(n, _)| m.method == n) => {
                        ident_of(&m.receiver)
                    }
                    Expr::Closure(_) => return,
                    _ => None,
                };
                if let Some(t) = target {
                    if self.0.is_mutable(&t) && !self.1.contains(&t) {
                        self.1.push(t);
                    }
                }
                syn::visit::visit_expr(self, e);
            }
        }
        let mut v = V(self, Vec::new());
        v.visit_block(&f.body);
        let vars = v.1;
        if vars.is_empty() {
            return self.err(f, "a loop that updates no `let mut` local");
        }
        let iter = (*f.expr).clone();
        let pat = (*f.pat).clone();
        let body_block = f.body.clone();
        self.hoisted(&iter, |s, it| {
            let saved = s.enter();
            s.in_loop += 1;
            let alts = s.pat(&pat, None, true);
            let body = alts.and_then(|alts| {
                let [one] = alts.as_slice() else {
                    return s.err(&pat, "an or-pattern in `for`");
                };
                let one = one.clone();
                let b = s.stmts(&body_block.stmts, &K::State(vars.clone()))?;
                Ok((one, b))
            });
            s.in_loop -= 1;
            s.leave(saved);
            let (one, b) = body?;
            let acc = state(&vars);
            let acc_pat = render(&acc, 0);
            let fold = L::App(
                Box::new(L::a("List.foldl")),
                vec![L::Fun(vec![acc_pat.clone(), one], Box::new(b)), acc, it],
            );
            let cont = s.stmts(rest, k)?;
            Ok(L::Let(acc_pat, Box::new(fold), Box::new(cont)))
        })
    }
}

fn state(vars: &[String]) -> L {
    match vars {
        [one] => L::a(esc(one)),
        _ => L::Tuple(vars.iter().map(|v| L::a(esc(v))).collect()),
    }
}

fn strip_pat(p: &Pat) -> &Pat {
    match p {
        Pat::Paren(x) => strip_pat(&x.pat),
        Pat::Reference(r) => strip_pat(&r.pat),
        _ => p,
    }
}

fn is_rest(p: &Pat) -> bool {
    matches!(p, Pat::Rest(_))
        || matches!(p, Pat::Ident(i) if matches!(i.subpat.as_ref().map(|(_, s)| &**s), Some(Pat::Rest(_))))
}

fn cross(alts: Vec<Vec<String>>, opts: &[String]) -> Vec<Vec<String>> {
    alts.into_iter()
        .flat_map(|prefix| {
            opts.iter().map(move |o| {
                let mut v = prefix.clone();
                v.push(o.clone());
                v
            })
        })
        .collect()
}

fn product(head: &str, parts: &[Vec<String>]) -> Vec<String> {
    let mut alts = vec![Vec::<String>::new()];
    for p in parts {
        alts = cross(alts, p);
    }
    alts.into_iter()
        .map(|v| {
            if v.is_empty() {
                head.to_string()
            } else {
                format!("{head} {}", v.join(" "))
            }
        })
        .collect()
}

fn escape_char(c: char, quote: char) -> String {
    match c {
        '\\' => "\\\\".into(),
        '\n' => "\\n".into(),
        '\t' => "\\t".into(),
        '\r' => "\\r".into(),
        c if c == quote => format!("\\{c}"),
        c if (c as u32) < 0x20 || c as u32 == 0x7f => format!("\\x{:02x}", c as u32),
        c => c.to_string(),
    }
}

pub fn lean_string(s: &str) -> String {
    format!(
        "\"{}\"",
        s.chars().map(|c| escape_char(c, '"')).collect::<String>()
    )
}

fn ret_kind(t: &Type) -> Ret {
    if let Type::Path(p) = t {
        if let Some(s) = p.path.segments.last() {
            if s.ident == "Option" {
                return Ret::Option;
            }
            if s.ident == "Result" {
                return Ret::Result;
            }
        }
    }
    Ret::Other
}

/// Local functions each function calls or names.
fn call_graph(cx: &Ctx) -> BTreeMap<String, BTreeSet<String>> {
    struct V<'a>(&'a Ctx, BTreeSet<String>);
    impl<'ast> Visit<'ast> for V<'_> {
        fn visit_path(&mut self, p: &'ast syn::Path) {
            if p.segments.len() == 1 {
                let n = p.segments[0].ident.to_string();
                if self.0.fns.get(&n).is_some_and(|f| f.item.is_some()) {
                    self.1.insert(n);
                }
            }
            syn::visit::visit_path(self, p);
        }
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            let mut ids = HashSet::new();
            for t in m.tokens.clone() {
                collect_tokens(t, &mut ids);
            }
            for n in ids {
                if self.0.fns.get(&n).is_some_and(|f| f.item.is_some()) {
                    self.1.insert(n);
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    for name in &cx.order {
        let f = cx.fns[name].item.as_ref().expect("local");
        let mut v = V(cx, BTreeSet::new());
        v.visit_block(&f.block);
        out.insert(name.clone(), v.1);
    }
    out
}

fn signature(cx: &Ctx, f: &FnDef) -> R<String> {
    let mut s = String::new();
    for (p, t) in &f.params {
        s.push_str(&format!(" ({} : {})", esc(p), cx.ty(t, false)?));
    }
    Ok(format!("{}{s} : {}", f.lean, cx.ty(&f.ret, false)?))
}

pub fn emit_fns(cx: &Ctx, out: &mut String) -> R<()> {
    let graph = call_graph(cx);
    for comp in sccs(&cx.order, &graph) {
        let recursive = comp.len() > 1 || graph[&comp[0]].contains(&comp[0]);
        let members: BTreeSet<String> = if recursive {
            comp.iter().cloned().collect()
        } else {
            BTreeSet::new()
        };
        let mut bodies = Vec::new();
        let mut calls = Vec::new();
        for name in &comp {
            let f = &cx.fns[name];
            let item = f.item.as_ref().expect("local");
            let mut fx = Fx {
                cx,
                ret: ret_kind(&f.ret),
                scc: members.clone(),
                roots: f
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, (p, _))| (p.clone(), i))
                    .collect(),
                strict: HashSet::new(),
                calls: Vec::new(),
                fresh: 0,
                hoist: None,
                depth: 0,
                bound: f.params.iter().map(|(p, _)| (p.clone(), 0)).collect(),
                mutable: Vec::new(),
                closure: 0,
                in_loop: 0,
            };
            let body = fx.stmts(&item.block.stmts, &K::Ret)?;
            calls.extend(fx.calls);
            bodies.push((name.clone(), body));
        }
        if recursive {
            out.push_str("mutual\n");
        }
        for (name, body) in &bodies {
            let f = &cx.fns[name];
            out.push_str(&format!(
                "def {} :=\n  {}\n",
                signature(cx, f)?,
                render(body, 2)
            ));
            if recursive {
                // The parameter every incoming recursive call passes a pattern-bound part of.
                let incoming: Vec<&Vec<Option<usize>>> = calls
                    .iter()
                    .filter(|(c, _)| c == name)
                    .map(|(_, r)| r)
                    .collect();
                let decreasing = (0..f.params.len()).find(|i| {
                    !incoming.is_empty()
                        && incoming
                            .iter()
                            .all(|r| r.get(*i).copied().flatten().is_some())
                });
                let Some(i) = decreasing else {
                    let item = f.item.as_ref().expect("local");
                    return fail(
                        &cx.file,
                        &item.sig,
                        format!("recursion of {name} that is not structural on a parameter"),
                    );
                };
                out.push_str(&format!(
                    "termination_by structural {}\n",
                    esc(&f.params[i].0)
                ));
            }
            out.push('\n');
        }
        if recursive {
            out.push_str("end\n\n");
        }
    }
    Ok(())
}
