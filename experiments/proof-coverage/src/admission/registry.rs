//! Extract Registry::new at the boundary of its schema-dependent writes.
//! Check the complete loop skeleton and helper formats. Preserve the literal
//! tails and kinds, allowing arbitrary text before the last placeholder.
use super::{check, function, text, Result};
use quote::quote;
use std::fs;
use syn::{visit::Visit, Block, Expr, ExprPath, File, Item, Lit};

pub mod schema;

const COLUMNS: &str = "{key} has exactly its declared columns (declared)";
const TYPED: &str = "{column} holds {ty} values (declared type)";
const DECIMAL: &str = "{key}.{c} holds exact NUMERIC values (declared type)";
const NONNULL: &str = "{key}.{c} is NOT NULL (declared)";
const NONNAN: &str = "{table}.{column} is not NaN (declared)";
const KEY: &str = "({}) is unique in {key} (declared key)";
const SCOPED: &str =
    "({}) is unique in {table} among the rows where {} (declared scoped key{matching})";
const EXEMPT: &str = ", rows with a NULL key column exempt";
const FOREIGN: &str = "{key}({}) references {parent}({}) (declared foreign key)";

fn tail(fmt: &str) -> &str {
    fmt.rsplit_once('}').expect("checked format placeholder").1
}

fn source(name: &str) -> Result<File> {
    Ok(syn::parse_file(&fs::read_to_string(format!(
        "crates/kumosql-prover/src/{name}.rs"
    ))?)?)
}

fn label(file: &File, name: &str) -> Result<String> {
    let mut defs = file.items.iter().filter_map(|i| match i {
        Item::Const(c) if c.ident == name => Some(c),
        _ => None,
    });
    let c = defs.next().ok_or("missing premise constant")?;
    check(
        defs.next().is_none()
            && c.attrs.iter().all(|a| a.path().is_ident("doc"))
            && text(&c.ty) == "& str",
        name,
    )?;
    if let Expr::Lit(l) = &*c.expr {
        if let Lit::Str(s) = &l.lit {
            let v = s.value();
            check(
                l.attrs.is_empty() && v.bytes().all(|b| matches!(b, b' '..=b'~')),
                name,
            )?;
            return Ok(format!("{v:?}"));
        }
    }
    Err(format!("expected literal {name}").into())
}

#[derive(Default)]
struct Kinds<'a>(Vec<&'a ExprPath>, Vec<&'a Expr>);
impl<'ast> Visit<'ast> for Kinds<'ast> {
    fn visit_expr_if(&mut self, e: &'ast syn::ExprIf) {
        if !matches!(&*e.cond, Expr::Let(_)) {
            self.1.push(&e.cond);
        }
        syn::visit::visit_expr_if(self, e);
    }

    fn visit_expr_path(&mut self, p: &'ast ExprPath) {
        if p.path.segments[0].ident == "PremiseKind" {
            self.0.push(p);
        }
        syn::visit::visit_expr_path(self, p);
    }
}

fn kinds(file: &File) -> Result<(Vec<String>, schema::Guards)> {
    let body = function(
        file,
        "Registry",
        "new",
        &text(quote!(fn new(schema: Option<&ProverSchema>) -> Self)),
    )?;
    let mut paths = Kinds::default();
    paths.visit_block(&body);
    let [errors, closed, nan, aggregation, ties, routine, arithmetic, operand, order, using, qualified, fixed_point, note, columns, typed, decimal, nonnull, nonnan, key, scoped, foreign] =
        paths.0.as_slice()
    else {
        return Err("unexpected number of registry labels".into());
    };
    let [has_columns, eligible, exact] = paths.1.as_slice() else {
        return Err("expected three schema guards".into());
    };
    let guards = schema::guards(has_columns, eligible, exact)?;
    let expected: Block = syn::parse_quote!({
        let mut texts: HashMap<String, PremiseKind> = HashMap::new();
        let fixed: [(&str, PremiseKind); 11] = [
            (ERRORS_ASSUMPTION, #errors),
            (CLOSED_EVALUATION_NOTE, #closed),
            (NAN_ASSUMPTION, #nan),
            (
                FLOAT_AGGREGATION_ASSUMPTION,
                #aggregation,
            ),
            (SAME_TIE_BREAKING_ASSUMPTION, #ties),
            (ROUTINE_ASSUMPTION, #routine),
            (
                crate::exact::EXACT_ARITHMETIC_ASSUMPTION,
                #arithmetic,
            ),
            (
                crate::exact::OPERAND_ASSUMPTION,
                #operand,
            ),
            (crate::exact::ORDER_ASSUMPTION, #order),
            (USING_ASSUMPTION, #using),
            (QUALIFIED_ASSUMPTION, #qualified),
        ];
        for (text, kind) in fixed {
            texts.insert(text.to_string(), kind);
        }
        texts.insert(
            crate::exact::FIXED_POINT_ASSUMPTION.to_string(),
            #fixed_point,
        );
        if let Some(schema) = schema {
            texts.insert(DECLARED_FACTS_NOTE.to_string(), #note);
            for (key, table) in &schema.tables {
                if #has_columns {
                    texts.insert(
                        format!(#COLUMNS),
                        #columns,
                    );
                }
                for (c, t) in &table.types {
                    let t = base_type(t);
                    use crate::comparison::Domain;
                    if #eligible {
                        texts.insert(
                            crate::schema::column_type_premise(&format!("{key}.{c}"), &t),
                            #typed,
                        );
                    }
                    if #exact {
                        texts.insert(
                            format!(#DECIMAL),
                            #decimal,
                        );
                    }
                }
                for c in &table.not_null {
                    texts.insert(
                        format!(#NONNULL),
                        #nonnull,
                    );
                }
                for c in &table.not_nan {
                    texts.insert(
                        crate::schema::not_nan_fact(key, c),
                        #nonnan,
                    );
                }
                for k in &table.unique_keys {
                    texts.insert(
                        format!(#KEY, k.join(", ")),
                        #key,
                    );
                }
                for k in &table.scoped_unique_keys {
                    texts.insert(k.text(key), #scoped);
                }
                for fk in &table.foreign_keys {
                    let parent = schema
                        .resolve_key(&fk.parent)
                        .unwrap_or_else(|| fk.parent.clone());
                    texts.insert(
                        format!(
                            #FOREIGN,
                            fk.columns.join(", "),
                            fk.parent_columns.join(", ")
                        ),
                        #foreign,
                    );
                }
            }
        }
        Registry { texts }
    });
    check(text(&body) == text(expected), "registry writes")?;
    let kinds = paths
        .0
        .into_iter()
        .map(|p| {
            let name = &p.path.segments.last().unwrap().ident;
            check(text(p) == text(quote!(PremiseKind::#name)), "registry kind")?;
            Ok(name.to_string())
        })
        .collect::<Result<_>>()?;
    Ok((kinds, guards))
}

fn helpers(schema: &File) -> Result<()> {
    let ty = function(
        schema,
        "",
        "column_type_premise",
        &text(quote!(fn column_type_premise(column: &str, ty: &str) -> String)),
    )?;
    let nan = function(
        schema,
        "",
        "not_nan_fact",
        &text(quote!(fn not_nan_fact(table: &str, column: &str) -> String)),
    )?;
    let scoped = function(
        schema,
        "ScopedUniqueKey",
        "text",
        &text(quote!(fn text(&self, table: &str) -> String)),
    )?;
    let expected: Block = syn::parse_quote!({
        let matching = match self.matching {
            DeterminantMatching::NullSafe => "",
            DeterminantMatching::Sql => #EXEMPT,
        };
        let condition = match self.scope.as_slice() {
            [one] => one.clone(),
            many => many.iter().map(|s| format!("({s})")).collect::<Vec<_>>().join(" AND "),
        };
        format!(
            #SCOPED,
            self.columns.join(", "),
            condition
        )
    });
    check(
        text(ty) == text(quote!({ format!(#TYPED) }))
            && text(nan) == text(quote!({ format!(#NONNAN) }))
            && text(scoped) == text(expected),
        "schema label formats",
    )
}

pub fn run() -> Result<()> {
    let admission = source("admission")?;
    let schema = source("schema")?;
    let canonical = source("canonical")?;
    let smt = source("smt")?;
    let exact = source("exact")?;
    helpers(&schema)?;
    let (kinds, _) = kinds(&admission)?;
    let fixed = [
        (&canonical, "ERRORS_ASSUMPTION"),
        (&admission, "CLOSED_EVALUATION_NOTE"),
        (&canonical, "NAN_ASSUMPTION"),
        (&canonical, "FLOAT_AGGREGATION_ASSUMPTION"),
        (&smt, "SAME_TIE_BREAKING_ASSUMPTION"),
        (&canonical, "ROUTINE_ASSUMPTION"),
        (&exact, "EXACT_ARITHMETIC_ASSUMPTION"),
        (&exact, "OPERAND_ASSUMPTION"),
        (&exact, "ORDER_ASSUMPTION"),
        (&canonical, "USING_ASSUMPTION"),
        (&canonical, "QUALIFIED_ASSUMPTION"),
        (&exact, "FIXED_POINT_ASSUMPTION"),
    ];
    let mut out = String::from("import RegistryInput\n\n/- Generated with --registry. -/\nnamespace PremiseRegistry\nopen RustAdmission\n\n");
    let mut pairs = Vec::new();
    for ((file, name), k) in fixed.into_iter().zip(&kinds) {
        out.push_str(&format!("def {name} := {}\n", label(file, name)?));
        pairs.push(format!("({name}, .{k})"));
    }
    out.push_str(&format!(
        "def note := {}\n\ndef fixed : List Row :=\n  [{}]\n\n",
        label(&schema, "DECLARED_FACTS_NOTE")?,
        pairs.join(",\n   ")
    ));
    out.push_str("def suffix : Tag → Row\n");
    // Everything through the final interpolated value is abstracted.
    // Scoped keys have two literal endings selected by determinant matching.
    let [note, columns, typed, decimal, nonnull, nonnan, key, scoped, foreign] =
        &kinds[fixed.len()..]
    else {
        return Err("registry schema slots".into());
    };
    let null_safe = SCOPED.replace("{matching}", "");
    let exempt = SCOPED.replace("{matching}", EXEMPT);
    for (tag, fmt, kind) in [
        ("columns", COLUMNS, columns),
        ("typed", TYPED, typed),
        ("decimal", DECIMAL, decimal),
        ("nonnull", NONNULL, nonnull),
        ("nonnan", NONNAN, nonnan),
        ("key", KEY, key),
        ("scoped", null_safe.as_str(), scoped),
        ("exempt", exempt.as_str(), scoped),
        ("foreignKey", FOREIGN, foreign),
    ] {
        out.push_str(&format!("  | .{tag} => ({:?}, .{kind})\n", tail(fmt)));
    }
    println!(
        "{out}
def row (e : Event) : Row := (e.2 ++ (suffix e.1).1, (suffix e.1).2)

def writes : Schema → List Row
  | none => fixed
  | some events => fixed ++ (note, .{}) :: events.map row

def build (schema : Schema) : Registry := (writes schema).foldl put (fun _ => none)

end PremiseRegistry",
        note
    );
    Ok(())
}
