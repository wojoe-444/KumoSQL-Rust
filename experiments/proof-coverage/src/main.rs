//! Syntax inventory only. No production code is linked or evaluated.
mod admission;
use quote::ToTokens;
use std::{collections::BTreeSet, fs, io};
use syn::visit::{self, Visit};
use syn::{Attribute, Block, Ident, Item, Pat, Visibility};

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
        let ops = self.labels.iter().cloned().collect::<Vec<_>>().join(",");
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

    // Record syntactic dispatch candidates, without evaluating guards or
    // interpreting arbitrary diagnostic strings as SQL operations.
    fn pattern(&mut self, pat: &Pat) {
        match pat {
            Pat::Or(p) => p.cases.iter().for_each(|part| self.pattern(part)),
            Pat::Tuple(p) => p.elems.iter().for_each(|part| self.pattern(part)),
            Pat::Paren(p) => self.pattern(&p.pat),
            Pat::Reference(p) => self.pattern(&p.pat),
            Pat::Lit(p) => {
                if let syn::Lit::Str(s) = &p.lit {
                    let s = s.value();
                    if !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                    {
                        self.labels.insert(s);
                    }
                }
            }
            Pat::Path(p) => self.variant(&p.path),
            Pat::Struct(p) => self.variant(&p.path),
            Pat::TupleStruct(p) => self.variant(&p.path),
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

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        self.pattern(&arm.pat);
        visit::visit_arm(self, arm);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("--admission") => return admission::run(),
        Some("--verdict") => return admission::verdict::run(),
        Some("--filters") => return admission::containment::filter::run(),
        Some("--containment") => return admission::containment::run(),
        Some("--readonly") => return admission::readonly::run(),
        Some("--sqlx") => return admission::sqlx::run(),
        Some(_) => return Err("unsupported inventory command".into()),
        None => {}
    }
    for path in io::stdin().lines() {
        let path = path?;
        let ast =
            syn::parse_file(&fs::read_to_string(&path)?).map_err(|e| format!("{path}: {e}"))?;
        println!("file\t{path}");
        Index::default().visit_file(&ast);
    }
    Ok(())
}
