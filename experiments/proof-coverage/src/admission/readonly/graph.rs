//! Project the transitive field graph of Query. Stop at Statement so a
//! newly reachable statement is a concrete edge for Lean to reject.
use super::{check, text, Result};
use std::collections::{BTreeMap, BTreeSet};
use syn::{File, GenericArgument, Item, PathArguments, Type};

fn edges(ty: &Type, out: &mut BTreeSet<String>) -> Result<()> {
    match ty {
        Type::Tuple(t) => {
            for elem in &t.elems {
                edges(elem, out)?;
            }
        }
        Type::Path(p)
            if p.qself.is_none()
                && p.path.leading_colon.is_none()
                && p.path.segments.len() == 1 =>
        {
            let seg = &p.path.segments[0];
            let name = seg.ident.to_string();
            match (&seg.arguments, name.as_str()) {
                (PathArguments::AngleBracketed(args), "Option" | "Box" | "Vec")
                    if args.args.len() == 1 =>
                {
                    let GenericArgument::Type(t) = &args.args[0] else {
                        return Err("expected container element".into());
                    };
                    edges(t, out)?;
                }
                (
                    PathArguments::None,
                    "String" | "bool" | "u8" | "u32" | "u64" | "usize" | "i64",
                ) => {}
                (PathArguments::None, _) => {
                    out.insert(name);
                }
                _ => return Err(format!("unknown AST field {}", text(ty)).into()),
            }
        }
        _ => return Err(format!("unknown AST field {}", text(ty)).into()),
    }
    Ok(())
}

pub(super) fn project(ast: &File, tokens: &File) -> Result<String> {
    check(
        ast.items.iter().any(|i| {
            matches!(i,Item::Enum(e) if e.ident=="Statement"
        && e.variants.iter().any(|v| text(v)=="Query (Box < Query >)"))
        }),
        "Statement::Query payload",
    )?;
    let mut fields = BTreeMap::new();
    for item in ast.items.iter().chain(
        tokens
            .items
            .iter()
            .filter(|item| matches!(item,Item::Enum(e) if e.ident=="QuoteStyle")),
    ) {
        let (id, children): (_, Vec<_>) = match item {
            Item::Struct(s) => (&s.ident, s.fields.iter().collect()),
            Item::Enum(e) => (
                &e.ident,
                e.variants.iter().flat_map(|v| v.fields.iter()).collect(),
            ),
            _ => continue,
        };
        check(
            fields.insert(id.to_string(), children).is_none(),
            "duplicate AST type",
        )?;
    }
    let mut graph = BTreeMap::new();
    let mut pending = vec!["Query".to_owned()];
    while let Some(name) = pending.pop() {
        if graph.contains_key(&name) || name == "Statement" {
            continue;
        }
        let mut children = BTreeSet::new();
        for f in fields
            .get(&name)
            .ok_or_else(|| format!("unknown AST type {name}"))?
        {
            edges(&f.ty, &mut children)?;
        }
        pending.extend(children.iter().cloned());
        graph.insert(name, children);
    }
    let mut nodes = String::from("inductive Node where\n  | Statement\n");
    let mut adjacent = String::from("def children : Node → List Node\n  | .Statement => []\n");
    for (name, children) in graph {
        nodes.push_str(&format!("  | {name}\n"));
        let list = children
            .iter()
            .map(|x| format!(".{x}"))
            .collect::<Vec<_>>()
            .join(", ");
        adjacent.push_str(&format!("  | .{name} => [{list}]\n"));
    }
    Ok(format!("{nodes}  deriving DecidableEq\n\n{adjacent}"))
}
