//! `--kernel <path>`: a general, compositional translator from a documented pure subset of Rust
//! ("kernel Rust", see KERNEL.md) to Lean 4. Every construct is translated by a fixed rule and
//! anything outside the subset is refused with its location. Unlike the source projections in
//! `admission`, nothing here matches particular functions.
//!
//! A kernel module may import types and functions from other kernel modules of its crate
//! (`use crate::m::{..}`) and data types from another crate (`use some_crate::m::{..}`). The
//! latter are mirrored: the translator emits a Lean inductive for exactly the imported types,
//! with every field whose type is not imported replaced by `Rust.Opaque`.
mod body;
mod doc;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::{Fields, GenericArgument, Item, PathArguments, ReturnType, Type, UseTree};

pub type R<T> = Result<T, String>;

pub fn fail<T>(file: &str, node: &impl Spanned, what: impl Display) -> R<T> {
    let at = node.span().start();
    Err(format!(
        "unsupported Rust in kernel {file}:{}:{}: {what}",
        at.line,
        at.column + 1
    ))
}

/// Lean keywords and reserved words that cannot be used as plain identifiers.
const KEYWORDS: &[&str] = &[
    "abbrev",
    "at",
    "attribute",
    "axiom",
    "by",
    "calc",
    "class",
    "def",
    "deriving",
    "do",
    "else",
    "end",
    "example",
    "export",
    "for",
    "from",
    "fun",
    "have",
    "if",
    "import",
    "in",
    "inductive",
    "instance",
    "let",
    "local",
    "macro",
    "match",
    "mut",
    "mutual",
    "namespace",
    "nomatch",
    "noncomputable",
    "notation",
    "obtain",
    "opaque",
    "open",
    "partial",
    "private",
    "protected",
    "return",
    "section",
    "set_option",
    "show",
    "structure",
    "suffices",
    "syntax",
    "then",
    "theorem",
    "try",
    "unless",
    "universe",
    "unsafe",
    "variable",
    "where",
    "with",
    "Type",
    "Prop",
    "Sort",
    "break",
    "continue",
    "termination_by",
    "decreasing_by",
    "catch",
    "finally",
];

pub fn esc(name: &str) -> String {
    if KEYWORDS.contains(&name) {
        format!("«{name}»")
    } else {
        name.to_string()
    }
}

/// `closed_kernel` → `ClosedKernel`.
pub fn camel(snake: &str) -> String {
    snake
        .split('_')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

#[derive(Clone)]
pub enum Shape {
    Unit,
    Tuple(Vec<Type>),
    Named(Vec<(String, Type)>),
}

impl Shape {
    pub fn arity(&self) -> usize {
        match self {
            Shape::Unit => 0,
            Shape::Tuple(t) => t.len(),
            Shape::Named(f) => f.len(),
        }
    }

    fn types(&self) -> Vec<&Type> {
        match self {
            Shape::Unit => Vec::new(),
            Shape::Tuple(t) => t.iter().collect(),
            Shape::Named(f) => f.iter().map(|(_, t)| t).collect(),
        }
    }
}

#[derive(Clone)]
pub enum Kind {
    Struct(Vec<(String, Type)>),
    Enum(Vec<(String, Shape)>),
    Alias(Box<Type>),
}

#[derive(Clone)]
pub struct TypeDef {
    /// Fully qualified Lean name.
    pub lean: String,
    pub kind: Kind,
    pub derives: BTreeSet<String>,
    /// Defined in the module being translated (or its mirror), so it is emitted here.
    pub emit: bool,
    pub mirror: bool,
}

#[derive(Clone)]
pub struct FnDef {
    pub lean: String,
    pub params: Vec<(String, Type)>,
    pub ret: Type,
    pub item: Option<syn::ItemFn>,
}

pub struct Ctx {
    pub file: String,
    pub module: String,
    /// Types visible by their Rust name: local, imported from kernel modules and mirrored.
    pub types: BTreeMap<String, TypeDef>,
    /// Functions visible by their Rust name.
    pub fns: BTreeMap<String, FnDef>,
    /// Local functions in source order.
    pub order: Vec<String>,
    /// Local and mirrored types in source order.
    pub type_order: Vec<String>,
    pub ordering: bool,
    pub imports: Vec<String>,
    pub mirror_sources: Vec<String>,
}

fn derives(file: &str, attrs: &[syn::Attribute], mirror: bool) -> R<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for a in attrs {
        if a.path().is_ident("doc") {
            continue;
        }
        if a.path().is_ident("derive") {
            a.parse_nested_meta(|m| {
                out.insert(
                    m.path
                        .segments
                        .last()
                        .map(|s| s.ident.to_string())
                        .unwrap_or_default(),
                );
                Ok(())
            })
            .map_err(|e| format!("{file}: {e}"))?;
            continue;
        }
        if mirror {
            // Attributes of mirrored data types (serde and the like) do not change the data.
            continue;
        }
        return fail(file, a, "attribute");
    }
    for d in &out {
        let known = [
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "PartialOrd",
            "Ord",
            "Hash",
            "Serialize",
            "Deserialize",
            "Default",
        ];
        if !known.contains(&d.as_str()) {
            return Err(format!("unsupported Rust in kernel {file}: derive({d})"));
        }
    }
    Ok(out)
}

fn type_def(file: &str, item: &Item, lean: String, mirror: bool) -> R<Option<(String, TypeDef)>> {
    let (name, kind, attrs, generics) = match item {
        Item::Struct(s) => {
            let Fields::Named(named) = &s.fields else {
                return fail(file, s, "a tuple or unit struct");
            };
            let fields = named
                .named
                .iter()
                .map(|f| {
                    (
                        f.ident.as_ref().map(|i| i.to_string()).unwrap_or_default(),
                        f.ty.clone(),
                    )
                })
                .collect();
            (
                s.ident.to_string(),
                Kind::Struct(fields),
                &s.attrs,
                &s.generics,
            )
        }
        Item::Enum(e) => {
            let mut variants = Vec::new();
            for v in &e.variants {
                if v.discriminant.is_some() {
                    return fail(file, v, "an explicit discriminant");
                }
                if !mirror {
                    derives(file, &v.attrs, false)?;
                }
                let shape = match &v.fields {
                    Fields::Unit => Shape::Unit,
                    Fields::Unnamed(u) => {
                        Shape::Tuple(u.unnamed.iter().map(|f| f.ty.clone()).collect())
                    }
                    Fields::Named(n) => Shape::Named(
                        n.named
                            .iter()
                            .map(|f| {
                                (
                                    f.ident.as_ref().map(|i| i.to_string()).unwrap_or_default(),
                                    f.ty.clone(),
                                )
                            })
                            .collect(),
                    ),
                };
                variants.push((v.ident.to_string(), shape));
            }
            (
                e.ident.to_string(),
                Kind::Enum(variants),
                &e.attrs,
                &e.generics,
            )
        }
        Item::Type(t) => (
            t.ident.to_string(),
            Kind::Alias(t.ty.clone()),
            &t.attrs,
            &t.generics,
        ),
        _ => return Ok(None),
    };
    if !generics.params.is_empty() || generics.where_clause.is_some() {
        return fail(file, generics, "generic type parameters");
    }
    let derives = derives(file, attrs, mirror)?;
    Ok(Some((
        name,
        TypeDef {
            lean,
            kind,
            derives,
            emit: true,
            mirror,
        },
    )))
}

fn fn_def(file: &str, f: &syn::ItemFn, lean: String) -> R<FnDef> {
    let sig = &f.sig;
    if sig.constness.is_some()
        || sig.asyncness.is_some()
        || sig.unsafety.is_some()
        || sig.abi.is_some()
    {
        return fail(file, sig, "a const, async, unsafe or extern function");
    }
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return fail(file, &sig.generics, "generic function parameters");
    }
    if sig.variadic.is_some() {
        return fail(file, sig, "a variadic function");
    }
    let mut params = Vec::new();
    for input in &sig.inputs {
        let syn::FnArg::Typed(pt) = input else {
            return fail(
                file,
                input,
                "a method receiver (only free functions are kernel Rust)",
            );
        };
        let syn::Pat::Ident(pi) = &*pt.pat else {
            return fail(file, &pt.pat, "a parameter pattern other than a plain name");
        };
        if pi.by_ref.is_some() || pi.mutability.is_some() || pi.subpat.is_some() {
            return fail(file, pi, "a `ref`, `mut` or `@` parameter");
        }
        params.push((pi.ident.to_string(), (*pt.ty).clone()));
    }
    let ret = match &sig.output {
        ReturnType::Default => return fail(file, sig, "a function without a return value"),
        ReturnType::Type(_, t) => (**t).clone(),
    };
    for a in &f.attrs {
        if !(a.path().is_ident("doc")
            || a.path().is_ident("must_use")
            || a.path().is_ident("inline"))
        {
            return fail(file, a, "attribute");
        }
    }
    Ok(FnDef {
        lean,
        params,
        ret,
        item: Some(f.clone()),
    })
}

fn is_test_module(m: &syn::ItemMod) -> bool {
    m.attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.parse_args::<syn::Ident>()
                .map(|i| i == "test")
                .unwrap_or(false)
    })
}

/// Flatten `use a::b::{c, d}` into (path, name) pairs. Renames and globs are refused.
fn use_leaves(
    file: &str,
    prefix: Vec<String>,
    tree: &UseTree,
    out: &mut Vec<(Vec<String>, String)>,
) -> R<()> {
    match tree {
        UseTree::Path(p) => {
            let mut next = prefix;
            next.push(p.ident.to_string());
            use_leaves(file, next, &p.tree, out)
        }
        UseTree::Name(n) => {
            out.push((prefix, n.ident.to_string()));
            Ok(())
        }
        UseTree::Group(g) => {
            for t in &g.items {
                use_leaves(file, prefix.clone(), t, out)?;
            }
            Ok(())
        }
        UseTree::Rename(r) => fail(file, r, "a renamed import"),
        UseTree::Glob(g) => fail(file, g, "a glob import"),
    }
}

fn parse(path: &Path) -> R<syn::File> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    syn::parse_file(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn rel(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The source file of `crate_name::a::b` from the repository root: `crates/<crate>/src/a/b.rs`.
fn foreign_file(segments: &[String]) -> PathBuf {
    let mut p = PathBuf::from("crates")
        .join(segments[0].replace('_', "-"))
        .join("src");
    for s in &segments[1..] {
        p.push(s);
    }
    p.set_extension("rs");
    p
}

impl Ctx {
    pub fn load(path: &Path) -> R<(Ctx, syn::File)> {
        let file = rel(path);
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .ok_or_else(|| format!("{file}: no module name"))?;
        let module = camel(&stem);
        let ast = parse(path)?;
        let mut cx = Ctx {
            file: file.clone(),
            module: module.clone(),
            types: BTreeMap::new(),
            fns: BTreeMap::new(),
            order: Vec::new(),
            type_order: Vec::new(),
            ordering: false,
            imports: Vec::new(),
            mirror_sources: Vec::new(),
        };
        if let Some(attr) = ast.attrs.iter().find(|a| !a.path().is_ident("doc")) {
            return fail(&file, attr, "a module attribute");
        }
        let mut mirrors: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
        for item in &ast.items {
            let Item::Use(u) = item else { continue };
            let mut leaves = Vec::new();
            use_leaves(&file, Vec::new(), &u.tree, &mut leaves)?;
            for (path_segs, name) in leaves {
                let joined = path_segs.join("::");
                if joined == "std::cmp" && name == "Ordering" {
                    cx.ordering = true;
                } else if path_segs.len() == 2 && path_segs[0] == "crate" {
                    cx.import_kernel(path, item, &path_segs[1], &name)?;
                } else if path_segs.len() >= 2
                    && !["std", "core", "alloc", "crate", "self", "super"]
                        .contains(&path_segs[0].as_str())
                {
                    mirrors.entry(path_segs).or_default().push(name);
                } else {
                    return fail(&file, item, format!("import of {joined}::{name}"));
                }
            }
        }
        for (segs, names) in &mirrors {
            cx.mirror(&segs.clone(), names)?;
        }
        for item in &ast.items {
            match item {
                Item::Use(_) => {}
                Item::Struct(_) | Item::Enum(_) | Item::Type(_) => {
                    let name = match item {
                        Item::Struct(s) => s.ident.to_string(),
                        Item::Enum(e) => e.ident.to_string(),
                        Item::Type(t) => t.ident.to_string(),
                        _ => unreachable!(),
                    };
                    let lean = format!("{module}.{}", esc(&name));
                    let (name, def) = type_def(&file, item, lean, false)?.expect("type item");
                    if cx.types.insert(name.clone(), def).is_some() {
                        return fail(&file, item, format!("a second definition of {name}"));
                    }
                    cx.type_order.push(name);
                }
                Item::Fn(f) => {
                    let name = f.sig.ident.to_string();
                    let def = fn_def(&file, f, format!("{module}.{}", esc(&name)))?;
                    if cx.fns.insert(name.clone(), def).is_some() {
                        return fail(&file, f, format!("a second definition of {name}"));
                    }
                    cx.order.push(name);
                }
                Item::Mod(m) if is_test_module(m) => {}
                other => {
                    return fail(
                        &file,
                        other,
                        "an item other than use, struct, enum, type or fn",
                    )
                }
            }
        }
        Ok((cx, ast))
    }

    fn import_kernel(&mut self, path: &Path, at: &Item, module: &str, name: &str) -> R<()> {
        let source = path.with_file_name(format!("{module}.rs"));
        let ast = parse(&source)?;
        let lean_mod = camel(module);
        if !self.imports.contains(&lean_mod) {
            self.imports.push(lean_mod.clone());
        }
        let src = rel(&source);
        for item in &ast.items {
            let (ident, public) = match item {
                Item::Struct(s) => (
                    s.ident.to_string(),
                    matches!(s.vis, syn::Visibility::Public(_)),
                ),
                Item::Enum(e) => (
                    e.ident.to_string(),
                    matches!(e.vis, syn::Visibility::Public(_)),
                ),
                Item::Type(t) => (
                    t.ident.to_string(),
                    matches!(t.vis, syn::Visibility::Public(_)),
                ),
                Item::Fn(f) => (
                    f.sig.ident.to_string(),
                    matches!(f.vis, syn::Visibility::Public(_)),
                ),
                _ => continue,
            };
            if ident != name {
                continue;
            }
            if !public {
                return fail(
                    &self.file,
                    at,
                    format!("import of private {module}::{name}"),
                );
            }
            let lean = format!("{lean_mod}.{}", esc(name));
            if let Item::Fn(f) = item {
                let mut def = fn_def(&src, f, lean)?;
                def.item = None;
                self.fns.insert(name.to_string(), def);
            } else {
                let (_, mut def) = type_def(&src, item, lean, false)?.expect("type item");
                def.emit = false;
                self.types.insert(name.to_string(), def);
            }
            return Ok(());
        }
        fail(&self.file, at, format!("{module} has no item {name}"))
    }

    fn mirror(&mut self, segs: &[String], names: &[String]) -> R<()> {
        let source = foreign_file(segs);
        let ast = parse(&source)?;
        let src = rel(&source);
        self.mirror_sources.push(src.clone());
        let ns = format!(
            "{}.{}",
            self.module,
            segs.iter().map(|s| camel(s)).collect::<Vec<_>>().join(".")
        );
        for name in names {
            let item = ast.items.iter().find(|item| match item {
                Item::Struct(s) => s.ident == name,
                Item::Enum(e) => e.ident == name,
                _ => false,
            });
            let Some(item) = item else {
                return Err(format!(
                    "unsupported Rust in kernel {}: {src} defines no struct or enum {name} to mirror",
                    self.file
                ));
            };
            let (n, def) =
                type_def(&src, item, format!("{ns}.{}", esc(name)), true)?.expect("type item");
            self.types.insert(n, def);
        }
        // Mirror in the order the source declares them.
        for item in &ast.items {
            let n = match item {
                Item::Struct(s) => s.ident.to_string(),
                Item::Enum(e) => e.ident.to_string(),
                _ => continue,
            };
            if names.contains(&n) {
                self.type_order.push(n);
            }
        }
        Ok(())
    }

    /// The Lean type of a Rust type. In a mirrored type, a name that is not mirrored becomes
    /// `Rust.Opaque`.
    pub fn ty(&self, t: &Type, mirror: bool) -> R<String> {
        match t {
            Type::Reference(r) => {
                if r.mutability.is_some() {
                    return fail(&self.file, r, "a mutable reference");
                }
                self.ty(&r.elem, mirror)
            }
            Type::Paren(p) => self.ty(&p.elem, mirror),
            Type::Slice(s) => Ok(format!("(List {})", self.ty(&s.elem, mirror)?)),
            Type::Tuple(tt) if tt.elems.is_empty() => Ok("Unit".into()),
            Type::Tuple(tt) => {
                let parts: R<Vec<String>> = tt.elems.iter().map(|e| self.ty(e, mirror)).collect();
                Ok(format!("({})", parts?.join(" × ")))
            }
            Type::Path(p) if p.qself.is_none() => {
                let segs: Vec<String> = p
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                let last = p.path.segments.last().expect("path");
                let args: Vec<&Type> = match &last.arguments {
                    PathArguments::None => Vec::new(),
                    PathArguments::AngleBracketed(a) => {
                        let mut v = Vec::new();
                        for g in &a.args {
                            match g {
                                GenericArgument::Type(t) => v.push(t),
                                GenericArgument::Lifetime(_) => {}
                                other => return fail(&self.file, other, "a generic argument"),
                            }
                        }
                        v
                    }
                    PathArguments::Parenthesized(x) => {
                        return fail(&self.file, x, "a function type")
                    }
                };
                let name = segs.join("::");
                let one = |cx: &Ctx, f: &str| -> R<String> {
                    match args.as_slice() {
                        [a] => Ok(format!("({f} {})", cx.ty(a, mirror)?)),
                        _ => fail(&cx.file, t, format!("{name} with {} arguments", args.len())),
                    }
                };
                match (name.as_str(), args.len()) {
                    ("Option", _) => one(self, "Option"),
                    ("Vec", _) => one(self, "List"),
                    ("Box", _) => match args.as_slice() {
                        [a] => self.ty(a, mirror),
                        _ => fail(&self.file, t, "Box arguments"),
                    },
                    ("Result", 2) => Ok(format!(
                        "(Except {} {})",
                        self.ty(args[1], mirror)?,
                        self.ty(args[0], mirror)?
                    )),
                    ("String" | "str", 0) => Ok("String".into()),
                    ("bool", 0) => Ok("Bool".into()),
                    ("i64", 0) => Ok("Int64".into()),
                    ("i32", 0) => Ok("Int32".into()),
                    ("u8", 0) => Ok("UInt8".into()),
                    ("u32", 0) => Ok("UInt32".into()),
                    ("u64", 0) => Ok("UInt64".into()),
                    ("usize", 0) => Ok("Nat".into()),
                    ("char", 0) => Ok("Char".into()),
                    ("Ordering", 0) if self.ordering => Ok("Ordering".into()),
                    ("std::cmp::Ordering", 0) => Ok("Ordering".into()),
                    (n, 0) => match self.types.get(n) {
                        Some(d) if !mirror || d.mirror => Ok(d.lean.clone()),
                        _ if mirror => Ok("Rust.Opaque".into()),
                        _ => fail(&self.file, t, format!("type {n}")),
                    },
                    _ if mirror => Ok("Rust.Opaque".into()),
                    _ => fail(&self.file, t, format!("type {name}")),
                }
            }
            other => fail(&self.file, other, "this type"),
        }
    }

    /// Names of local or mirrored types a type mentions.
    fn mentions(&self, t: &Type, out: &mut BTreeSet<String>) {
        struct V<'a>(&'a Ctx, &'a mut BTreeSet<String>);
        impl<'ast> syn::visit::Visit<'ast> for V<'_> {
            fn visit_path_segment(&mut self, s: &'ast syn::PathSegment) {
                let n = s.ident.to_string();
                if self.0.types.get(&n).is_some_and(|d| d.emit) {
                    self.1.insert(n);
                }
                syn::visit::visit_path_segment(self, s);
            }
        }
        syn::visit::Visit::visit_type(&mut V(self, out), t);
    }

    fn field_types(def: &TypeDef) -> Vec<&Type> {
        match &def.kind {
            Kind::Struct(f) => f.iter().map(|(_, t)| t).collect(),
            Kind::Enum(vs) => vs.iter().flat_map(|(_, s)| s.types()).collect(),
            Kind::Alias(t) => vec![&**t],
        }
    }
}

/// Strongly connected components in dependency order (dependencies first), deterministic in the
/// order of `nodes`.
pub fn sccs(nodes: &[String], edges: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
    struct T<'a> {
        edges: &'a BTreeMap<String, BTreeSet<String>>,
        nodes: &'a [String],
        index: BTreeMap<String, usize>,
        low: BTreeMap<String, usize>,
        stack: Vec<String>,
        on: BTreeSet<String>,
        out: Vec<Vec<String>>,
        next: usize,
    }
    impl T<'_> {
        fn visit(&mut self, v: &str) {
            self.index.insert(v.to_string(), self.next);
            self.low.insert(v.to_string(), self.next);
            self.next += 1;
            self.stack.push(v.to_string());
            self.on.insert(v.to_string());
            let succ: Vec<String> = self
                .nodes
                .iter()
                .filter(|n| self.edges.get(v).is_some_and(|e| e.contains(*n)))
                .cloned()
                .collect();
            for w in succ {
                if !self.index.contains_key(&w) {
                    self.visit(&w);
                    let l = self.low[&w].min(self.low[v]);
                    self.low.insert(v.to_string(), l);
                } else if self.on.contains(&w) {
                    let l = self.index[&w].min(self.low[v]);
                    self.low.insert(v.to_string(), l);
                }
            }
            if self.low[v] == self.index[v] {
                let mut comp = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on.remove(&w);
                    comp.push(w.clone());
                    if w == v {
                        break;
                    }
                }
                let pos = |n: &String| self.nodes.iter().position(|m| m == n);
                comp.sort_by_key(pos);
                self.out.push(comp);
            }
        }
    }
    let mut t = T {
        edges,
        nodes,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on: BTreeSet::new(),
        out: Vec::new(),
        next: 0,
    };
    for n in nodes {
        if !t.index.contains_key(n) {
            t.visit(n);
        }
    }
    t.out
}

fn short(lean: &str) -> &str {
    lean.rsplit('.').next().unwrap_or(lean)
}

fn emit_types(cx: &Ctx, out: &mut String) -> R<()> {
    let nodes: Vec<String> = cx.type_order.clone();
    let mut edges = BTreeMap::new();
    for n in &nodes {
        let def = &cx.types[n];
        let mut m = BTreeSet::new();
        for t in Ctx::field_types(def) {
            cx.mentions(t, &mut m);
        }
        edges.insert(n.clone(), m);
    }
    for comp in sccs(&nodes, &edges) {
        let recursive = comp.len() > 1 || edges[&comp[0]].contains(&comp[0]);
        if recursive {
            out.push_str("mutual\n");
        }
        for n in &comp {
            let def = &cx.types[n];
            let m = def.mirror;
            match &def.kind {
                Kind::Alias(t) => {
                    if recursive {
                        return Err(format!(
                            "unsupported Rust in kernel {}: recursive type alias {n}",
                            cx.file
                        ));
                    }
                    out.push_str(&format!("abbrev {} := {}\n\n", def.lean, cx.ty(t, m)?));
                }
                Kind::Struct(fields) if !recursive => {
                    out.push_str(&format!("structure {} where\n", def.lean));
                    for (f, t) in fields {
                        out.push_str(&format!("  {} : {}\n", esc(f), cx.ty(t, m)?));
                    }
                    out.push_str(&deriving(def, false));
                    out.push('\n');
                }
                Kind::Struct(fields) => {
                    out.push_str(&format!("inductive {} where\n  | mk", def.lean));
                    for (f, t) in fields {
                        out.push_str(&format!(" ({} : {})", esc(f), cx.ty(t, m)?));
                    }
                    out.push_str(&format!(" : {}\n", def.lean));
                }
                Kind::Enum(variants) => {
                    out.push_str(&format!("inductive {} where\n", def.lean));
                    for (v, shape) in variants {
                        out.push_str(&format!("  | {}", esc(v)));
                        match shape {
                            Shape::Unit => out.push_str(&format!(" : {}", def.lean)),
                            Shape::Tuple(ts) => {
                                let parts: R<Vec<String>> =
                                    ts.iter().map(|t| cx.ty(t, m)).collect();
                                let mut sig = parts?;
                                sig.push(def.lean.clone());
                                out.push_str(&format!(" : {}", sig.join(" → ")));
                            }
                            Shape::Named(fs) => {
                                for (f, t) in fs {
                                    out.push_str(&format!(" ({} : {})", esc(f), cx.ty(t, m)?));
                                }
                                out.push_str(&format!(" : {}", def.lean));
                            }
                        }
                        out.push('\n');
                    }
                    if !recursive {
                        out.push_str(&deriving(def, false));
                    }
                    if !recursive {
                        out.push('\n');
                    }
                }
            }
        }
        if recursive {
            out.push_str("end\n\n");
            if comp.len() == 1 {
                out.push_str(&deriving(&cx.types[&comp[0]], true));
            } else if comp
                .iter()
                .any(|n| cx.types[n].derives.contains("PartialEq") && !cx.types[n].mirror)
            {
                out.push_str(&format!(
                    "-- No Lean equality for {}: Lean cannot derive it for mutual inductives, so `==` on them does not elaborate.\n\n",
                    comp.join(", ")
                ));
            }
            for n in &comp {
                let def = &cx.types[n];
                if let Kind::Struct(fields) = &def.kind {
                    for (i, (f, t)) in fields.iter().enumerate() {
                        let pats: Vec<&str> = (0..fields.len())
                            .map(|j| if j == i { "x" } else { "_" })
                            .collect();
                        out.push_str(&format!(
                            "def {}.{} : {} → {}\n  | {}.mk {} => x\n\n",
                            def.lean,
                            esc(f),
                            def.lean,
                            cx.ty(t, def.mirror)?,
                            def.lean,
                            pats.join(" ")
                        ));
                    }
                }
            }
        }
        for n in &comp {
            let def = &cx.types[n];
            if def.derives.contains("Ord") && !def.mirror {
                if recursive {
                    return Err(format!(
                        "unsupported Rust in kernel {}: derive(Ord) on recursive type {n}",
                        cx.file
                    ));
                }
                out.push_str(&ord_instance(cx, def)?);
            }
        }
    }
    Ok(())
}

/// `deriving DecidableEq` for a derived `PartialEq`. `standalone` uses the separate command form
/// needed after a `mutual` block.
fn deriving(def: &TypeDef, standalone: bool) -> String {
    if def.mirror || !def.derives.contains("PartialEq") {
        return String::new();
    }
    if standalone {
        format!("deriving instance DecidableEq for {}\n\n", def.lean)
    } else {
        "deriving DecidableEq\n".into()
    }
}

/// Rust's derived `Ord`: by variant in declaration order, then fields left to right.
fn ord_instance(cx: &Ctx, def: &TypeDef) -> R<String> {
    let name = &def.lean;
    let mut out = String::new();
    match &def.kind {
        Kind::Enum(variants) => {
            out.push_str(&format!("def {name}.rank : {name} → Nat\n"));
            for (i, (v, shape)) in variants.iter().enumerate() {
                let blanks = vec!["_"; shape.arity()].join(" ");
                out.push_str(
                    &format!("  | .{} {blanks} => {i}\n", esc(v)).replace("  => ", " => "),
                );
            }
            out.push_str(&format!(
                "\ndef {name}.rcmp (a b : {name}) : Ordering :=\n  match a, b with\n"
            ));
            for (v, shape) in variants {
                let n = shape.arity();
                if n == 0 {
                    continue;
                }
                let xs: Vec<String> = (0..n).map(|i| format!("x{i}")).collect();
                let ys: Vec<String> = (0..n).map(|i| format!("y{i}")).collect();
                let cmp: Vec<String> = (0..n).map(|i| format!("(Rust.cmp x{i} y{i})")).collect();
                out.push_str(&format!(
                    "  | .{v} {}, .{v} {} => {}\n",
                    xs.join(" "),
                    ys.join(" "),
                    cmp.join(".then "),
                    v = esc(v)
                ));
            }
            out.push_str(&format!(
                "  | _, _ => compare ({name}.rank a) ({name}.rank b)\n\n"
            ));
        }
        Kind::Struct(fields) => {
            let cmp: Vec<String> = fields
                .iter()
                .map(|(f, _)| format!("(Rust.cmp a.{f} b.{f})", f = esc(f)))
                .collect();
            let body = if cmp.is_empty() {
                ".eq".to_string()
            } else {
                cmp.join(".then ")
            };
            out.push_str(&format!(
                "def {name}.rcmp (a b : {name}) : Ordering :=\n  {body}\n\n"
            ));
        }
        Kind::Alias(_) => {
            return Err(format!(
                "unsupported Rust in kernel {}: derive on an alias",
                cx.file
            ))
        }
    }
    out.push_str(&format!("instance : Rust.Cmp {name} := ⟨{name}.rcmp⟩\n\n"));
    let _ = short(name);
    Ok(out)
}

pub fn translate(path: &Path) -> R<String> {
    let (cx, _ast) = Ctx::load(path)?;
    let mut out = format!(
        "/- Generated with --kernel {}. Do not edit: change the Rust and regenerate. -/\n",
        cx.file
    );
    if !cx.mirror_sources.is_empty() {
        out.push_str(&format!(
            "/- Mirrors the imported types of {}. Fields of types that are not imported are `Rust.Opaque`. -/\n",
            cx.mirror_sources.join(", ")
        ));
    }
    out.push_str("import KernelPrelude\n");
    for i in &cx.imports {
        out.push_str(&format!("import {i}\n"));
    }
    out.push_str("\nset_option linter.unusedVariables false\n\n");
    emit_types(&cx, &mut out)?;
    body::emit_fns(&cx, &mut out)?;
    Ok(out)
}

pub fn run(path: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
    let path = path.ok_or("usage: --kernel <path to a kernel Rust module>")?;
    let text = translate(Path::new(&path))?;
    print!("{text}");
    Ok(())
}
