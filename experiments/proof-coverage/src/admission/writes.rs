//! Projection of `written` and `restrict` in
//! `crates/kumosql-prover/src/statement_premises.rs`: what a statement may
//! write and which declared facts survive those writes.
//!
//! The `Statement` enum, `ObjectType`, `ConditionalBlock`, the name helpers,
//! `Writes` and the fields of `TableSchema` and `ForeignKey` are pinned token
//! for token. `written` is translated arm by arm: the variants an arm matches,
//! the written field it names (`Writes::rows`, `Writes::schema`), `Writes::all`
//! and `Writes::default`, the arms of the `DROP` object-type match and the
//! variant list of `ObjectType::is_relation`. The compound arms (`ALTER TABLE`,
//! `SET`, blocks, branches and loops) are pinned and emitted as fixed Lean.
//! `restrict` is pinned with its guards as slots, and only the guards are
//! translated. Every other change fails closed.
use super::{check, function, text, Result};
use quote::quote;
use std::collections::BTreeMap;
use std::fs;
use syn::{Arm, Expr, File, Item, Pat};

fn source(path: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(path)?)?)
}

/// Rust variant, Lean constructor and the Lean binders of its fields.
const STATEMENTS: &[(&str, &str, &str)] = &[
    ("Query (Box < Query >)", "query", ""),
    ("CreateTable (Box < CreateTable >)", "createTable", "name"),
    ("CreateView (Box < CreateView >)", "createView", "name"),
    ("CreateFunction (Box < CreateFunction >)", "createFunction", ""),
    (
        "CreateTableFunction (Box < CreateTableFunction >)",
        "createTableFunction",
        "",
    ),
    ("CreateProcedure (Box < CreateProcedure >)", "createProcedure", ""),
    ("CreateSchema (Box < CreateSchema >)", "createSchema", ""),
    ("Insert (Box < Insert >)", "insert", "name"),
    ("Update (Box < Update >)", "update", "name"),
    ("Delete (Box < Delete >)", "delete", "name"),
    ("Merge (Box < Merge >)", "merge", "name"),
    ("Drop (Box < Drop >)", "drop", "objectType name"),
    ("AlterTable (Box < AlterTable >)", "alterTable", "name actions"),
    ("Truncate { name : ObjectName , }", "truncate", "name"),
    (
        "Declare { names : Vec < Ident > , data_type : Option < DataType > , default : Option < Expr > , }",
        "declare",
        "",
    ),
    ("Set { targets : Vec < Expr > , value : Expr , }", "set", "targets"),
    (
        "BeginEnd { label : Option < Ident > , body : Vec < Statement > , exception : Option < Vec < Statement > > , }",
        "beginEnd",
        "body exception",
    ),
    (
        "If { branches : Vec < ConditionalBlock > , else_branch : Option < Vec < Statement > > , }",
        "ifThen",
        "branches elseBranch",
    ),
    (
        "Case { operand : Option < Expr > , branches : Vec < ConditionalBlock > , else_branch : Option < Vec < Statement > > , }",
        "caseWhen",
        "branches elseBranch",
    ),
    (
        "Loop { label : Option < Ident > , body : Vec < Statement > , }",
        "loop",
        "body",
    ),
    (
        "While { label : Option < Ident > , condition : Expr , body : Vec < Statement > , }",
        "whileDo",
        "body",
    ),
    (
        "ForIn { label : Option < Ident > , variable : Ident , query : Box < Query > , body : Vec < Statement > , }",
        "forIn",
        "body",
    ),
    (
        "Repeat { label : Option < Ident > , body : Vec < Statement > , until : Expr , }",
        "repeatUntil",
        "body",
    ),
    (
        "Control { kind : ControlKind , label : Option < Ident > , }",
        "control",
        "",
    ),
    ("Return", "returns", ""),
    ("Raise { message : Option < Expr > , }", "raise", ""),
    (
        "Call { procedure : ObjectName , args : Vec < Expr > , }",
        "call",
        "",
    ),
    (
        "ExecuteImmediate { sql : Expr , into : Vec < Ident > , using : Vec < ExprWithAlias > , }",
        "executeImmediate",
        "",
    ),
    (
        "Assert { condition : Expr , description : Option < Expr > , }",
        "assert",
        "",
    ),
    ("Transaction (TransactionKind)", "transaction", ""),
    ("ExportData (Box < ExportData >)", "exportData", ""),
    ("LoadData (Box < LoadData >)", "loadData", "name"),
    ("Raw (String)", "raw", ""),
];

/// The field each written-object arm may name, by variant.
const TARGETS: &[(&str, &str)] = &[
    ("CreateTable", "name"),
    ("CreateView", "name"),
    ("Insert", "table"),
    ("Update", "table"),
    ("Delete", "table"),
    ("Merge", "target"),
    ("Truncate", "name"),
    ("LoadData", "table"),
];

const OBJECTS: &[(&str, &str)] = &[
    ("Table", "table"),
    ("ExternalTable", "externalTable"),
    ("SnapshotTable", "snapshotTable"),
    ("View", "view"),
    ("MaterializedView", "materializedView"),
    ("Schema", "schema"),
    ("Function", "function"),
    ("TableFunction", "tableFunction"),
    ("Procedure", "procedure"),
    ("Model", "model"),
];

/// The variants of an enum, each as its tokens, after checking that only
/// doc comments are attached.
pub(super) fn variants(file: &File, name: &str) -> Result<Vec<String>> {
    let mut found = file.items.iter().filter_map(|item| match item {
        Item::Enum(e) if e.ident == name => Some(e),
        _ => None,
    });
    let e = found.next().ok_or_else(|| format!("missing {name}"))?;
    check(found.next().is_none() && e.generics.params.is_empty(), name)?;
    e.variants
        .iter()
        .map(|v| {
            check(
                v.discriminant.is_none() && v.attrs.iter().all(|a| a.path().is_ident("doc")),
                name,
            )?;
            let (id, fields) = (&v.ident, &v.fields);
            Ok(text(quote!(#id #fields)))
        })
        .collect()
}

/// The named fields of a struct, each as `name : type`.
pub(super) fn fields(file: &File, name: &str) -> Result<Vec<String>> {
    let mut found = file.items.iter().filter_map(|item| match item {
        Item::Struct(s) if s.ident == name => Some(s),
        _ => None,
    });
    let s = found.next().ok_or_else(|| format!("missing {name}"))?;
    check(found.next().is_none() && s.generics.params.is_empty(), name)?;
    let syn::Fields::Named(named) = &s.fields else {
        return Err(format!("unsupported Rust in {name}").into());
    };
    Ok(named
        .named
        .iter()
        .map(|f| {
            let (id, ty) = (&f.ident, &f.ty);
            text(quote!(#id : #ty))
        })
        .collect())
}

fn derives_default(file: &File, name: &str) -> Result<()> {
    let s = file
        .items
        .iter()
        .find_map(|item| match item {
            Item::Struct(s) if s.ident == name => Some(s),
            _ => None,
        })
        .ok_or_else(|| format!("missing {name}"))?;
    let derived = s
        .attrs
        .iter()
        .any(|a| a.path().is_ident("derive") && text(a).contains("Default"));
    let manual = file.items.iter().any(|item| {
        matches!(item, Item::Impl(i) if i.trait_.as_ref().is_some_and(|t| text(&t.1) == "Default")
            && text(&i.self_ty) == name)
    });
    check(derived && !manual, name)
}

/// Pin a function: its body must equal `expected`.
fn pin(file: &File, owner: &str, expected: syn::ItemFn) -> Result<()> {
    let name = expected.sig.ident.to_string();
    let body = function(file, owner, &name, &text(&expected.sig))?;
    check(text(body) == text(expected.block), &name)
}

/// The effect of a `written` arm body, with `binder` the tuple binder or
/// field shorthand of the variant.
fn effect(variant: &str, binder: &str, e: &Expr) -> Result<String> {
    let t = text(unblock(e));
    if t == "Writes :: default ()" {
        return Ok("{}".into());
    }
    if t == "Writes :: all ()" {
        return Ok("WSet.every".into());
    }
    for (kind, lean) in [("rows", "WSet.ofRows"), ("schema", "WSet.ofSchema")] {
        for &(v, field) in TARGETS {
            let tuple = format!("Writes :: {kind} (& {binder} . {field})");
            let short = format!("Writes :: {kind} ({field})");
            if v == variant && (t == tuple || (t == short && binder == field)) {
                return Ok(format!("{lean} lower name"));
            }
        }
    }
    Err(format!("unsupported Rust in written arm {variant}: {t}").into())
}

/// The expression of a block holding only that expression.
pub(super) fn unblock(e: &Expr) -> &Expr {
    match e {
        Expr::Block(b) if b.attrs.is_empty() && b.label.is_none() => match b.block.stmts.as_slice()
        {
            [syn::Stmt::Expr(inner, None)] => unblock(inner),
            _ => e,
        },
        _ => e,
    }
}

/// The `DROP` arm: a match on the object type.
fn drop_arm(binder: &str, e: &Expr) -> Result<String> {
    let Expr::Match(m) = unblock(e) else {
        return Err("unsupported Rust in written arm Drop".into());
    };
    check(
        text(&m.expr) == format!("{binder} . object_type") && m.attrs.is_empty(),
        "written arm Drop",
    )?;
    let mut out = String::new();
    let mut closed = false;
    for arm in &m.arms {
        check(!closed && arm.attrs.is_empty(), "written arm Drop")?;
        let body = drop_effect(binder, &arm.body)?;
        let guard = arm.guard.as_ref().map(|(_, g)| text(g));
        match (&arm.pat, guard.as_deref()) {
            (Pat::Wild(_), None) => {
                out.push_str(&body);
                closed = true;
            }
            (Pat::Ident(p), Some(g))
                if p.by_ref.is_none()
                    && p.mutability.is_none()
                    && p.subpat.is_none()
                    && g == format!("{} . is_relation ()", p.ident) =>
            {
                out.push_str(&format!("if isRelation objectType then {body} else "));
            }
            (pat, None) => {
                let objects = object_patterns(pat)?;
                out.push_str(&format!("if ({}) then {body} else ", objects.join(" || ")));
            }
            _ => return Err("unsupported Rust in written arm Drop".into()),
        }
    }
    check(closed, "written arm Drop")?;
    Ok(out)
}

fn drop_effect(binder: &str, e: &Expr) -> Result<String> {
    let t = text(unblock(e));
    if t == "Writes :: default ()" {
        Ok("{}".into())
    } else if t == "Writes :: all ()" {
        Ok("WSet.every".into())
    } else if t == format!("Writes :: schema (& {binder} . name)") {
        Ok("WSet.ofSchema lower name".into())
    } else if t == format!("Writes :: rows (& {binder} . name)") {
        Ok("WSet.ofRows lower name".into())
    } else {
        Err(format!("unsupported Rust in written arm Drop: {t}").into())
    }
}

fn object_patterns(pat: &Pat) -> Result<Vec<String>> {
    let cases: Vec<&Pat> = match pat {
        Pat::Or(o) => o.cases.iter().collect(),
        p => vec![p],
    };
    cases
        .into_iter()
        .map(|p| {
            let t = text(p);
            OBJECTS
                .iter()
                .find(|(rust, _)| t == format!("ObjectType :: {rust}"))
                .map(|(_, lean)| format!("objectType == .{lean}"))
                .ok_or_else(|| format!("unsupported Rust in object pattern {t}").into())
        })
        .collect()
}

/// The variants of a `Statement` pattern, with the binder of each.
fn statement_patterns(pat: &Pat) -> Result<Vec<(String, String)>> {
    let cases: Vec<&Pat> = match pat {
        Pat::Or(o) if o.leading_vert.is_none() => o.cases.iter().collect(),
        p => vec![p],
    };
    let mut out = Vec::new();
    for p in cases {
        let (path, binder) = match p {
            Pat::TupleStruct(t) if t.qself.is_none() => {
                let binder = match t.elems.iter().collect::<Vec<_>>().as_slice() {
                    [Pat::Wild(_)] => "_".to_string(),
                    [Pat::Ident(i)]
                        if i.by_ref.is_none() && i.mutability.is_none() && i.subpat.is_none() =>
                    {
                        i.ident.to_string()
                    }
                    _ => {
                        return Err(
                            format!("unsupported Rust in written pattern {}", text(p)).into()
                        )
                    }
                };
                (&t.path, binder)
            }
            Pat::Struct(s) if s.qself.is_none() => {
                let names: Vec<String> = s
                    .fields
                    .iter()
                    .map(|f| match (&f.member, &*f.pat, f.colon_token) {
                        (syn::Member::Named(n), Pat::Ident(i), None)
                            if i.ident == *n
                                && i.by_ref.is_none()
                                && i.mutability.is_none()
                                && i.subpat.is_none() =>
                        {
                            Ok(n.to_string())
                        }
                        _ => Err(format!("unsupported Rust in written pattern {}", text(p))),
                    })
                    .collect::<std::result::Result<_, _>>()?;
                (&s.path, names.join(" "))
            }
            Pat::Path(x) if x.qself.is_none() => (&x.path, String::new()),
            _ => return Err(format!("unsupported Rust in written pattern {}", text(p)).into()),
        };
        let segments: Vec<String> = path.segments.iter().map(text).collect();
        let [owner, variant] = segments.as_slice() else {
            return Err(format!("unsupported Rust in written pattern {}", text(p)).into());
        };
        check(owner == "Statement", "written pattern")?;
        out.push((variant.clone(), binder));
    }
    Ok(out)
}

/// The fixed arms: their full text and their Lean right-hand side.
fn fixed(variants: &[(String, String)], arm: &Arm) -> Option<String> {
    let names: Vec<&str> = variants.iter().map(|(v, _)| v.as_str()).collect();
    let expected: Arm = match names.as_slice() {
        ["AlterTable"] => syn::parse_quote!(
            Statement::AlterTable(a) => {
                let mut out = Writes::schema(&a.name);
                for action in &a.actions {
                    if let AlterAction::RenameTo(to) = action {
                        out.extend(Writes::schema(to));
                    }
                }
                out
            }
        ),
        ["Set"] => syn::parse_quote!(
            Statement::Set { targets, .. } => {
                if targets
                    .iter()
                    .all(|t| matches!(t, Expr::Identifier(i) if !i.value.starts_with('@')))
                {
                    Writes::default()
                } else {
                    Writes::all()
                }
            }
        ),
        ["BeginEnd"] => syn::parse_quote!(
            Statement::BeginEnd {
                body, exception, ..
            } => {
                let mut out = written_in(body);
                out.extend(written_in(exception.as_deref().unwrap_or_default()));
                out
            }
        ),
        ["If", "Case"] => syn::parse_quote!(
            Statement::If {
                branches,
                else_branch,
            }
            | Statement::Case {
                branches,
                else_branch,
                ..
            } => {
                let mut out = written_in(else_branch.as_deref().unwrap_or_default());
                for b in branches {
                    out.extend(written_in(&b.body));
                }
                out
            }
        ),
        ["Loop", "While", "ForIn", "Repeat"] => syn::parse_quote!(
            Statement::Loop { body, .. }
            | Statement::While { body, .. }
            | Statement::ForIn { body, .. }
            | Statement::Repeat { body, .. } => written_in(body)
        ),
        _ => return None,
    };
    if expected.guard.is_some()
        || text(&arm.pat) != text(&expected.pat)
        || text(&arm.body) != text(&expected.body)
    {
        return None;
    }
    Some(
        match names.as_slice() {
            ["AlterTable"] => "(WSet.ofSchema lower name).extend (renames lower actions)",
            ["Set"] => "if targets.all plainVariable then {} else WSet.every",
            ["BeginEnd"] => "(writtenIn body).extend (writtenOpt exception)",
            ["If", "Case"] => "(writtenOpt elseBranch).extend (writtenBranches branches)",
            _ => "writtenIn body",
        }
        .into(),
    )
}

/// One Lean equation per `Statement` variant.
fn written(file: &File) -> Result<BTreeMap<String, String>> {
    let body = function(
        file,
        "",
        "written",
        &text(quote!(fn written(statement: &Statement) -> Writes)),
    )?;
    let [syn::Stmt::Expr(Expr::Match(m), None)] = body.stmts.as_slice() else {
        return Err("unsupported Rust in written".into());
    };
    check(
        text(&m.expr) == "statement" && m.attrs.is_empty(),
        "written",
    )?;
    let mut out = BTreeMap::new();
    for arm in &m.arms {
        check(arm.attrs.is_empty() && arm.guard.is_none(), "written arm")?;
        let variants = statement_patterns(&arm.pat)?;
        let rhs = if let Some(rhs) = fixed(&variants, arm) {
            rhs
        } else if let [(v, binder)] = variants.as_slice() {
            if v == "Drop" {
                drop_arm(binder, &arm.body)?
            } else {
                effect(v, binder, &arm.body)?
            }
        } else {
            let mut shared = None;
            for (v, binder) in &variants {
                let e = effect(v, binder, &arm.body)?;
                check(shared.as_ref().is_none_or(|s| *s == e), "written arm")?;
                shared = Some(e);
            }
            shared.ok_or("unsupported Rust in written arm")?
        };
        for (v, _) in &variants {
            check(out.insert(v.clone(), rhs.clone()).is_none(), "written arm")?;
        }
    }
    check(out.len() == STATEMENTS.len(), "written arms")?;
    Ok(out)
}

fn guard(e: &Expr) -> Result<String> {
    match e {
        Expr::Paren(p) if p.attrs.is_empty() => guard(&p.expr),
        Expr::Unary(u) if u.attrs.is_empty() && matches!(u.op, syn::UnOp::Not(_)) => {
            Ok(format!("(!{})", guard(&u.expr)?))
        }
        Expr::Binary(b)
            if b.attrs.is_empty() && matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) =>
        {
            Ok(format!(
                "({} {} {})",
                guard(&b.left)?,
                text(b.op),
                guard(&b.right)?
            ))
        }
        _ => Ok(match text(e).as_str() {
            "writes . all" => "writes.all",
            "writes . is_empty ()" => "writes.isEmpty",
            "writes . rows . contains (& b)" => "(writes.rows.contains b)",
            "writes . schema . contains (& b)" => "(writes.schema.contains b)",
            "touched (& crate :: schema :: normalize_table_key (& fk . parent))" => {
                "(touched (normalize fk.parent))"
            }
            "touched (& fk . parent)" => "(touched fk.parent)",
            "true" => "true",
            "false" => "false",
            _ => return Err(format!("unsupported Rust in restrict guard {}", text(e)).into()),
        }
        .into()),
    }
}

pub fn run() -> Result<()> {
    let ast = source("crates/kumosql-sql/src/ast.rs")?;
    let premises = source("crates/kumosql-prover/src/statement_premises.rs")?;
    let schema = source("crates/kumosql-prover/src/schema.rs")?;

    // The statement shapes the projection reads.
    let shapes: Vec<&str> = STATEMENTS.iter().map(|(rust, _, _)| *rust).collect();
    check(variants(&ast, "Statement")? == shapes, "Statement")?;
    let objects: Vec<&str> = OBJECTS.iter().map(|(rust, _)| *rust).collect();
    check(variants(&ast, "ObjectType")? == objects, "ObjectType")?;
    check(
        fields(&ast, "ConditionalBlock")? == ["condition : Expr", "body : Vec < Statement >"],
        "ConditionalBlock",
    )?;
    check(
        variants(&ast, "AlterAction")?
            .iter()
            .any(|v| v == "RenameTo (ObjectName)"),
        "AlterAction",
    )?;
    pin(
        &ast,
        "ObjectName",
        syn::parse_quote!(
            pub fn base_name(&self) -> String {
                self.parts().pop().unwrap_or_default()
            }
        ),
    )?;
    // `is_relation`: its variant list is translated.
    let relation = function(
        &ast,
        "ObjectType",
        "is_relation",
        &text(quote!(fn is_relation(self) -> bool)),
    )?;
    let mac = match relation.stmts.as_slice() {
        [syn::Stmt::Expr(Expr::Macro(m), None)] if m.attrs.is_empty() => &m.mac,
        [syn::Stmt::Macro(m)] if m.attrs.is_empty() && m.semi_token.is_none() => &m.mac,
        _ => return Err(format!("unsupported Rust in is_relation {}", text(&relation)).into()),
    };
    check(mac.path.is_ident("matches"), "is_relation")?;
    let body = text(&mac.tokens);
    let listed = body
        .strip_prefix("self , ")
        .ok_or("unsupported Rust in is_relation")?;
    let relations: Vec<String> = listed
        .split(" | ")
        .map(|p| {
            OBJECTS
                .iter()
                .find(|(rust, _)| p.trim() == format!("ObjectType :: {rust}"))
                .map(|(_, lean)| format!(".{lean}"))
                .ok_or_else(|| format!("unsupported Rust in is_relation {p}"))
        })
        .collect::<std::result::Result<_, _>>()?;

    // `Writes` and its helpers.
    check(
        fields(&premises, "Writes")?
            == [
                "rows : BTreeSet < String >",
                "schema : BTreeSet < String >",
                "all : bool",
            ],
        "Writes",
    )?;
    derives_default(&premises, "Writes")?;
    pin(
        &premises,
        "Writes",
        syn::parse_quote!(
            pub fn is_empty(&self) -> bool {
                !self.all && self.rows.is_empty() && self.schema.is_empty()
            }
        ),
    )?;
    pin(
        &premises,
        "Writes",
        syn::parse_quote!(
            pub fn extend(&mut self, other: Writes) {
                self.all |= other.all;
                self.rows.extend(other.rows);
                self.schema.extend(other.schema);
            }
        ),
    )?;
    for (name, field) in [("rows", "rows"), ("schema", "schema")] {
        let name = syn::Ident::new(name, proc_macro2::Span::call_site());
        let field = syn::Ident::new(field, proc_macro2::Span::call_site());
        pin(
            &premises,
            "Writes",
            syn::parse_quote!(
                fn #name(name: &ObjectName) -> Self {
                    Writes {
                        #field: BTreeSet::from([base(name)]),
                        ..Writes::default()
                    }
                }
            ),
        )?;
    }
    pin(
        &premises,
        "Writes",
        syn::parse_quote!(
            fn all() -> Self {
                Writes {
                    all: true,
                    ..Writes::default()
                }
            }
        ),
    )?;
    pin(
        &premises,
        "",
        syn::parse_quote!(
            fn base(name: &ObjectName) -> String {
                name.base_name().to_lowercase()
            }
        ),
    )?;
    pin(
        &premises,
        "",
        syn::parse_quote!(
            fn base_of_key(key: &str) -> String {
                key.rsplit('.').next().unwrap_or(key).to_lowercase()
            }
        ),
    )?;
    pin(
        &premises,
        "",
        syn::parse_quote!(
            fn written_in(statements: &[Statement]) -> Writes {
                let mut out = Writes::default();
                for s in statements {
                    out.extend(written(s));
                }
                out
            }
        ),
    )?;
    let arms = written(&premises)?;

    // The declared facts `restrict` keeps.
    check(
        fields(&schema, "ProverSchema")? == ["tables : IndexMap < String , TableSchema >"],
        "ProverSchema",
    )?;
    check(
        fields(&schema, "TableSchema")?
            == [
                "columns : Vec < String >",
                "types : IndexMap < String , String >",
                "not_null : Vec < String >",
                "unique_keys : Vec < Vec < String > >",
                "scoped_unique_keys : Vec < ScopedUniqueKey >",
                "foreign_keys : Vec < ForeignKey >",
                "functional_dependencies : Vec < FunctionalDependency >",
                "row_conditions : Vec < RowCondition >",
                "not_nan : Vec < String >",
                "defaults : Option < IndexMap < String , String > >",
                "kind : Option < RelationKind >",
            ],
        "TableSchema",
    )?;
    derives_default(&schema, "TableSchema")?;
    check(
        fields(&schema, "ForeignKey")?
            == [
                "columns : Vec < String >",
                "parent : String",
                "parent_columns : Vec < String >",
            ],
        "ForeignKey",
    )?;
    let f = function(
        &premises,
        "",
        "restrict",
        &text(quote!(
            fn restrict(schema: &ProverSchema, writes: &Writes) -> ProverSchema
        )),
    )?;
    let slots = {
        let mut g = Guards::default();
        syn::visit::Visit::visit_block(&mut g, &f);
        g.0
    };
    let [all, empty, skip, rows] = slots.as_slice() else {
        return Err("unsupported Rust in restrict control flow".into());
    };
    let touched = closure(&f, "touched")?;
    let retained = retain(&f)?;
    let expected: syn::Block = syn::parse_quote!({
        if #all {
            return ProverSchema::new();
        }
        if #empty {
            return schema.clone();
        }
        let touched = |key: &str| {
            let b = base_of_key(key);
            #touched
        };
        let mut out = ProverSchema::new();
        for (key, table) in &schema.tables {
            let b = base_of_key(key);
            if #skip {
                continue;
            }
            let mut kept = if #rows {
                TableSchema {
                    columns: table.columns.clone(),
                    types: table.types.clone(),
                    ..TableSchema::default()
                }
            } else {
                table.clone()
            };
            kept.foreign_keys.retain(|fk| #retained);
            out.tables.insert(key.clone(), kept);
        }
        out
    });
    check(text(&f) == text(&expected), "restrict")?;
    let (all, empty, skip, rows) = (guard(all)?, guard(empty)?, guard(skip)?, guard(rows)?);
    let (touched, retained) = (guard(&touched)?, guard(&retained)?);

    let ctors = STATEMENTS
        .iter()
        .map(|(_, lean, binders)| {
            let typed: Vec<String> = binders
                .split_whitespace()
                .map(|b| {
                    let ty = match b {
                        "name" => "Name",
                        "objectType" => "Obj",
                        "actions" => "List Action",
                        "targets" => "List Target",
                        "body" => "List Stmt",
                        "exception" | "elseBranch" => "Option (List Stmt)",
                        "branches" => "List (List Stmt)",
                        _ => unreachable!(),
                    };
                    format!(" ({b} : {ty})")
                })
                .collect();
            format!("  | {lean}{}", typed.concat())
        })
        .collect::<Vec<_>>()
        .join("\n");
    let equations = STATEMENTS
        .iter()
        .map(|(rust, lean, binders)| {
            let variant = rust.split([' ', '(']).next().unwrap_or_default();
            let rhs = &arms[variant];
            let words: Vec<&str> = rhs
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .collect();
            let pattern: String = binders
                .split_whitespace()
                .map(|b| format!(" {}", if words.contains(&b) { b } else { "_" }))
                .collect();
            format!("  | .{lean}{pattern} => {rhs}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let objects = OBJECTS
        .iter()
        .map(|(_, lean)| *lean)
        .collect::<Vec<_>>()
        .join(" | ");
    println!(
        r#"/- Generated with --writes from crates/kumosql-prover/src/statement_premises.rs. Do not edit. -/
namespace RustWrites

/-- An object name, as the list of its `ObjectName::parts()`. -/
abbrev Name := List String

/-- `ObjectType`. -/
inductive Obj where
  | {objects}
  deriving DecidableEq

/-- An `ALTER TABLE` action: `RenameTo` and its new name, or another action. -/
inductive Action where
  | renameTo (to : Name)
  | other

/-- A `SET` target: an identifier and its text, or another expression. -/
inductive Target where
  | identifier (value : String)
  | other

/-- `Statement`, with the fields `written` reads: the written object's name,
    the object type of a `DROP`, the actions of an `ALTER TABLE`, the targets
    of a `SET` and nested statements (a `ConditionalBlock` as its body). -/
inductive Stmt where
{ctors}

/-- `Writes`: base names (lower-cased) whose rows may change, base names that
    may be created, replaced, altered or dropped, and whether anything may be
    written. A `BTreeSet` is read through membership. -/
structure WSet where
  rows : List String := []
  schema : List String := []
  all : Bool := false

/-- `Writes::extend`. -/
def WSet.extend (w v : WSet) : WSet := ⟨w.rows ++ v.rows, w.schema ++ v.schema, w.all || v.all⟩

/-- `Writes::is_empty`. -/
def WSet.isEmpty (w : WSet) : Bool := !w.all && w.rows.isEmpty && w.schema.isEmpty

/-- `Writes::all`. -/
def WSet.every : WSet := {{ all := true }}

section
-- `lower` is `str::to_lowercase`.
variable (lower : String → String)

/-- `ObjectName::base_name`. -/
def baseName (n : Name) : String := n.getLast?.getD ""

/-- `base`. -/
def base (n : Name) : String := lower (baseName n)

/-- `base_of_key`: the last `.`-separated segment, lower-cased. -/
def baseOfKey (key : String) : String := lower ((key.splitOn ".").getLast?.getD key)

/-- `Writes::rows`. -/
def WSet.ofRows (n : Name) : WSet := {{ rows := [base lower n] }}

/-- `Writes::schema`. -/
def WSet.ofSchema (n : Name) : WSet := {{ schema := [base lower n] }}

/-- `ObjectType::is_relation`. -/
def isRelation (o : Obj) : Bool := [{relations}].contains o

/-- The `SET` guard: every target is an identifier not starting with `@`. -/
def plainVariable : Target → Bool
  | .identifier v => !v.startsWith "@"
  | .other => false

/-- The `RenameTo` loop of the `ALTER TABLE` arm. -/
def renames : List Action → WSet
  | [] => {{}}
  | .renameTo t :: as => (WSet.ofSchema lower t).extend (renames as)
  | .other :: as => renames as

mutual
/-- `written`. -/
def written : Stmt → WSet
{equations}
/-- `written_in`: the union of the statements' writes. -/
def writtenIn : List Stmt → WSet
  | [] => {{}}
  | s :: ss => (written s).extend (writtenIn ss)
/-- `written_in(x.as_deref().unwrap_or_default())`. -/
def writtenOpt : Option (List Stmt) → WSet
  | none => {{}}
  | some ss => writtenIn ss
/-- The branch loop of the `IF` and `CASE` arm. -/
def writtenBranches : List (List Stmt) → WSet
  | [] => {{}}
  | b :: bs => (writtenIn b).extend (writtenBranches bs)
end

/-- `ForeignKey`. -/
structure FK where
  columns : List String
  parent : String
  parentColumns : List String

/-- `TableSchema`. `facts` holds `not_null`, `unique_keys`,
    `scoped_unique_keys`, `functional_dependencies`, `row_conditions`,
    `not_nan`, `defaults` and `kind`, which `restrict` keeps or clears
    together. -/
structure Table (Φ : Type) where
  columns : List String := []
  types : List (String × String) := []
  facts : List Φ := []
  foreignKeys : List FK := []

/-- `ProverSchema`: its tables in order, by key. -/
abbrev Schema (Φ : Type) := List (String × Table Φ)

-- A source that drops the call to `normalize_table_key` still translates.
set_option linter.unusedVariables false in
/-- `restrict`. `normalize` is `normalize_table_key`. -/
def restrict {{Φ : Type}} (normalize : String → String) (schema : Schema Φ) (writes : WSet) :
    Schema Φ :=
  if {all} then [] else
  if {empty} then schema else
  let touched := fun (key : String) => let b := baseOfKey lower key; {touched}
  schema.filterMap fun (key, table) =>
    let b := baseOfKey lower key
    if {skip} then none else
    let kept : Table Φ := if {rows} then {{ columns := table.columns, types := table.types }} else table
    some (key, {{ kept with foreignKeys := kept.foreignKeys.filter fun fk => {retained} }})

end

end RustWrites"#,
        relations = relations.join(", "),
    );
    Ok(())
}

/// The `if` conditions of a block, in source order.
#[derive(Default)]
struct Guards<'a>(Vec<&'a Expr>);

impl<'a> syn::visit::Visit<'a> for Guards<'a> {
    fn visit_expr_if(&mut self, node: &'a syn::ExprIf) {
        self.0.push(&node.cond);
        syn::visit::visit_expr_if(self, node);
    }
}

/// The final expression of the closure bound to `name` in `restrict`.
fn closure(f: &syn::Block, name: &str) -> Result<Expr> {
    for s in &f.stmts {
        if let syn::Stmt::Local(l) = s {
            if text(&l.pat) == name {
                if let Some(init) = &l.init {
                    if let Expr::Closure(c) = &*init.expr {
                        if let Expr::Block(b) = &*c.body {
                            if let Some(syn::Stmt::Expr(e, None)) = b.block.stmts.last() {
                                return Ok(e.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    Err(format!("unsupported Rust in restrict closure {name}").into())
}

/// The predicate of `kept.foreign_keys.retain`.
fn retain(f: &syn::Block) -> Result<Expr> {
    #[derive(Default)]
    struct Find(Vec<Expr>);
    impl<'a> syn::visit::Visit<'a> for Find {
        fn visit_expr_method_call(&mut self, node: &'a syn::ExprMethodCall) {
            if node.method == "retain" && text(&node.receiver) == "kept . foreign_keys" {
                if let [Expr::Closure(c)] = node.args.iter().collect::<Vec<_>>().as_slice() {
                    self.0.push((*c.body).clone());
                }
            }
            syn::visit::visit_expr_method_call(self, node);
        }
    }
    let mut found = Find::default();
    syn::visit::Visit::visit_block(&mut found, f);
    let [e] = found.0.as_slice() else {
        return Err("unsupported Rust in restrict retain".into());
    };
    Ok(e.clone())
}
