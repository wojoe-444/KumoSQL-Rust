//! Syntax inventory only. No production code is linked or evaluated.
mod admission;
mod kernel;
use quote::ToTokens;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
};
use syn::visit::{self, Visit};
use syn::{parse::ParseStream, Attribute, Block, Expr, Ident, Item, Pat, Token, Visibility};

// syn treats macro bodies as opaque token streams. Parse the specific
// matches! grammar so guards and nested patterns are visited normally.
struct Matches {
    input: Expr,
    pat: Pat,
    guard: Option<Expr>,
}

impl syn::parse::Parse for Matches {
    fn parse(tokens: ParseStream<'_>) -> syn::Result<Self> {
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

fn tests(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg") && a.parse_args::<Ident>().is_ok_and(|arg| arg == "test"))
    })
}

fn visibility(v: &Visibility) -> &'static str {
    match v {
        Visibility::Public(_) => "pub",
        Visibility::Restricted(_) => "restricted",
        Visibility::Inherited => "local",
    }
}

#[derive(Default)]
struct Index {
    scope: Vec<String>,
    labels: BTreeSet<String>,
    lists: BTreeMap<String, BTreeSet<String>>,
    errors: Vec<String>,
}

impl Index {
    fn emit(&self, name: &Ident, kind: &str, vis: &str) {
        let symbol = self
            .scope
            .iter()
            .cloned()
            .chain([name.to_string()])
            .collect::<Vec<_>>()
            .join("::");
        let ops = if kind == "fn" {
            self.labels.iter().cloned().collect::<Vec<_>>().join(",")
        } else {
            String::new()
        };
        println!(
            "{}\t{kind}\t{vis}\t{symbol}\t{ops}",
            name.span().start().line
        );
    }

    fn function(&mut self, name: &Ident, vis: &str, block: Option<&Block>) {
        let saved = std::mem::take(&mut self.labels);
        self.scope.push(name.to_string());
        if let Some(b) = block {
            self.visit_block(b);
        }
        self.scope.pop();
        self.emit(name, "fn", vis);
        self.labels = saved;
    }

    fn literal(&mut self, lit: &syn::Lit) {
        if let syn::Lit::Str(s) = lit {
            let s = s.value();
            if !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-+*/%<>=!|&^~();".contains(&b))
            {
                self.labels.insert(s);
            }
        }
    }

    // Only inspect comparison operands and selected token/keyword APIs.
    // Strings in ordinary function calls are not dispatch labels.
    fn operand(&mut self, e: &Expr) {
        match e {
            Expr::Lit(l) => self.literal(&l.lit),
            Expr::Path(p) => self.variant(&p.path),
            Expr::Reference(r) => self.operand(&r.expr),
            Expr::Paren(p) => self.operand(&p.expr),
            Expr::Array(a) => a.elems.iter().for_each(|part| self.operand(part)),
            _ => {}
        }
    }

    // Resolve only literal arrays and bare references to file-level const
    // arrays by spelling. This is a candidate index, without name resolution.
    fn list(&mut self, e: &Expr) {
        match e {
            Expr::Array(_) => self.operand(e),
            Expr::Reference(r) => self.list(&r.expr),
            Expr::Path(p) => {
                if let Some(id) = p.path.get_ident() {
                    if let Some(labels) = self.lists.get(&id.to_string()) {
                        self.labels.extend(labels.iter().cloned());
                    }
                }
            }
            _ => {}
        }
    }

    fn variant(&mut self, path: &syn::Path) {
        if path.segments.len() > 1 {
            self.labels.insert(
                path.segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect::<Vec<_>>()
                    .join("::"),
            );
        }
    }
}

impl<'ast> Visit<'ast> for Index {
    fn visit_file(&mut self, file: &'ast syn::File) {
        for item in &file.items {
            if let Item::Const(c) = item {
                if tests(&c.attrs) {
                    continue;
                }
                let mut values = Index::default();
                values.list(&c.expr);
                if !values.labels.is_empty() {
                    self.lists
                        .entry(c.ident.to_string())
                        .or_default()
                        .extend(values.labels);
                }
            }
        }
        visit::visit_file(self, file);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Fn(f) if !tests(&f.attrs) => {
                self.function(&f.sig.ident, visibility(&f.vis), Some(&f.block))
            }
            Item::Mod(m) if !tests(&m.attrs) => {
                self.scope.push(m.ident.to_string());
                visit::visit_item_mod(self, m);
                self.scope.pop();
            }
            Item::Impl(i) if !tests(&i.attrs) => {
                let ty = i.self_ty.to_token_stream().to_string();
                let owner = match &i.trait_ {
                    Some((_, tr, _)) => format!("<{ty} as {}>", tr.to_token_stream()),
                    None => ty,
                };
                self.scope.push(owner);
                visit::visit_item_impl(self, i);
                self.scope.pop();
            }
            Item::Trait(t) if !tests(&t.attrs) => {
                self.scope.push(t.ident.to_string());
                visit::visit_item_trait(self, t);
                self.scope.pop();
            }
            Item::Enum(e) if !tests(&e.attrs) => {
                self.scope.push(e.ident.to_string());
                for v in &e.variants {
                    if !tests(&v.attrs) {
                        self.emit(&v.ident, "variant", visibility(&e.vis));
                    }
                }
                self.scope.pop();
            }
            Item::Macro(m) if !tests(&m.attrs) => {
                let name = m
                    .ident
                    .as_ref()
                    .unwrap_or(&m.mac.path.segments.last().unwrap().ident);
                self.emit(name, "macro", "opaque");
            }
            Item::Use(u) if matches!(u.vis, Visibility::Public(_)) && !tests(&u.attrs) => {
                let name = Ident::new("exports", u.use_token.span);
                self.scope.push(u.tree.to_token_stream().to_string());
                self.emit(&name, "use", "pub");
                self.scope.pop();
            }
            _ => {}
        }
    }

    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if !tests(&f.attrs) {
            self.function(&f.sig.ident, visibility(&f.vis), Some(&f.block));
        }
    }

    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        if !tests(&f.attrs) {
            self.function(&f.sig.ident, "trait", f.default.as_ref());
        }
    }

    fn visit_pat(&mut self, pat: &'ast Pat) {
        match pat {
            Pat::Lit(p) => self.literal(&p.lit),
            Pat::Path(p) => self.variant(&p.path),
            Pat::Struct(p) => self.variant(&p.path),
            Pat::TupleStruct(p) => self.variant(&p.path),
            _ => {}
        }
        visit::visit_pat(self, pat);
    }

    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        if matches!(expr.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_)) {
            self.operand(&expr.left);
            self.operand(&expr.right);
        }
        visit::visit_expr_binary(self, expr);
    }

    fn visit_expr_method_call(&mut self, expr: &'ast syn::ExprMethodCall) {
        match expr.method.to_string().as_str() {
            "contains" => self.list(&expr.receiver),
            "eq_ignore_ascii_case"
            | "is_word"
            | "is_symbol"
            | "is_keyword"
            | "peek_keyword"
            | "peek_nth_keyword"
            | "parse_keyword"
            | "expect_keyword"
            | "is_punct"
            | "peek_punct"
            | "peek_nth_punct"
            | "consume_punct"
            | "expect_punct" => {
                if expr.method == "eq_ignore_ascii_case" {
                    self.operand(&expr.receiver);
                }
                if let Some(arg) = expr.args.last() {
                    self.operand(arg);
                }
            }
            "parse_keywords" | "expect_keywords" | "peek_any_keyword" => {
                if let Some(arg) = expr.args.last() {
                    self.list(arg);
                }
            }
            _ => {}
        }
        visit::visit_expr_method_call(self, expr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if !mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "matches")
        {
            return;
        }
        match mac.parse_body::<Matches>() {
            Ok(m) => {
                self.visit_expr(&m.input);
                self.visit_pat(&m.pat);
                if let Some(guard) = &m.guard {
                    self.visit_expr(guard);
                }
            }
            Err(e) => self.errors.push(format!(
                "matches! at line {}: {e}",
                mac.bang_token.span.start().line
            )),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("--admission") => return admission::run(),
        Some("--verdict") => return admission::verdict::run(),
        Some("--float") => return admission::float::run(),
        Some("--float-walk") => return admission::float_walk::run(),
        Some("--registry") => return admission::registry::run(),
        Some("--schema") => return admission::registry::schema::run(),
        Some("--filters") => return admission::containment::filter::run(),
        Some("--containment") => return admission::containment::run(),
        Some("--closed-types") => return admission::closed_types::run(),
        Some("--closed-union") => return admission::closed_union::run(),
        Some("--closed-sources") => return admission::closed_sources::run(false),
        Some("--closed-layout") => return admission::closed_sources::run(true),
        Some("--closed-syntax") => return admission::closed_syntax::run(),
        Some("--deadline") => return admission::deadline::run(),
        Some("--closed") => return admission::closed::run(),
        Some("--bounded") => return admission::readonly::bounded::run(false),
        Some("--pages") => return admission::readonly::bounded::run(true),
        Some("--warehouse") => return admission::readonly::warehouse::run(),
        Some("--readonly") => return admission::readonly::run(),
        Some("--sqlx") => return admission::sqlx::run(),
        Some("--schema-binding") => return admission::sqlx::schema_binding(),
        Some("--physical-reads") => return admission::sqlx::reads::run(),
        Some("--read-tree") => return admission::read_tree::run(),
        Some("--substitution") => return admission::substitution::run(),
        Some("--volatility") => return admission::volatility::run(),
        Some("--identity") => return admission::identity::run(),
        Some("--script") => return admission::script::run(),
        Some("--canonical") => return admission::canonical::run(),
        Some("--fd-rewrite") => return admission::fd_rewrite::run(),
        Some("--writes") => return admission::writes::run(),
        Some("--facts") => return admission::facts::run(),
        Some("--external") => return admission::external::run(),
        Some("--propagate") => return admission::propagate::run(),
        Some("--kernel") => return kernel::run(std::env::args().nth(2)),
        Some(_) => return Err("unsupported inventory command".into()),
        None => {}
    }
    for path in io::stdin().lines() {
        let path = path?;
        let ast =
            syn::parse_file(&fs::read_to_string(&path)?).map_err(|e| format!("{path}: {e}"))?;
        println!("file\t{path}");
        let mut index = Index::default();
        index.visit_file(&ast);
        if !index.errors.is_empty() {
            return Err(format!("{path}: {}", index.errors.join(", ")).into());
        }
    }
    Ok(())
}
