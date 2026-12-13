//! Project the FLOAT64 check over a supplied schema lookup and visitor trace.
//! The float_walk projection supplies events. Name binding remains upstream.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::{parse::ParseStream, Block, Expr, File, Pat, Stmt, Token};

fn words(expr: &Expr, input: &str) -> Result<String> {
    let Expr::Macro(m) = expr else {
        return Err("expected matches! whitelist".into());
    };
    check(
        text(&m.mac.path) == "matches" && m.attrs.is_empty(),
        "whitelist",
    )?;
    let (value, pattern) = m.mac.parse_body_with(|s: ParseStream| {
        let value: Expr = s.parse()?;
        s.parse::<Token![,]>()?;
        Ok((value, Pat::parse_multi(s)?))
    })?;
    check(text(value) == input, "whitelist input")?;
    let Pat::Or(p) = pattern else {
        return Err("expected whitelist alternatives".into());
    };
    let mut names = Vec::new();
    for pat in p.cases {
        let lit: syn::LitStr = syn::parse2(quote!(#pat))?;
        let word = lit.value();
        check(
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
            "whitelist name",
        )?;
        names.push(format!("\"{word}\""));
    }
    Ok(names.join(", "))
}

fn body(f: &Block) -> Result<&Expr> {
    let [Stmt::Expr(e, None)] = f.stmts.as_slice() else {
        return Err("expected single expression".into());
    };
    Ok(e)
}

fn types(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "may_hold_float",
        &text(quote!(fn may_hold_float(t: &DataType) -> bool)),
    )?;
    let Expr::Match(m) = body(&f)? else {
        return Err("missing type cases".into());
    };
    let [bad, recur, record, _] = m.arms.as_slice() else {
        return Err("unexpected type cases".into());
    };
    let (leaf, inner, fields) = (&bad.body, &recur.body, &record.body);
    let expected: Block = syn::parse_quote!({
        match t {
            DataType::Float64 | DataType::Other(_) => #leaf,
            DataType::Array(inner) | DataType::Range(inner) => #inner,
            DataType::Struct(fields) => #fields,
            DataType::Int64
            | DataType::Numeric(_)
            | DataType::BigNumeric(_)
            | DataType::Bool
            | DataType::String(_)
            | DataType::Bytes(_)
            | DataType::Date
            | DataType::Datetime
            | DataType::Time
            | DataType::Timestamp
            | DataType::Interval
            | DataType::Json
            | DataType::Geography => false,
        }
    });
    check(text(&f) == text(expected), "nested float type")?;
    let bad: syn::LitBool = syn::parse2(quote!(#leaf))?;
    let nested = match text(inner).as_str() {
        "may_hold_float (inner)" => ".array t | .range t => risk t",
        "false" => ".array _ | .range _ => false",
        _ => return Err("unsupported element check".into()),
    };
    let record = match text(fields).as_str() {
        "fields . iter () . any (| f | may_hold_float (& f . data_type))" => {
            ".record ts => fieldRisk ts"
        }
        "false" => ".record _ => false",
        _ => return Err("unsupported field check".into()),
    };
    Ok(format!(
        r#"mutual
  def risk : Ty → Bool
    | .floating | .unknown => {}
    | {nested}
    | {record}
    | .scalar => false
  def fieldRisk : List Ty → Bool
    | [] => false
    | t :: ts => risk t || fieldRisk ts
end"#,
        bad.value()
    ))
}

fn expression(file: &File) -> Result<String> {
    let f = function(
        file,
        "",
        "expression_excludes_float",
        &text(quote!(fn expression_excludes_float(e: &Expr) -> bool)),
    )?;
    let Expr::Match(m) = body(&f)? else {
        return Err("missing expression cases".into());
    };
    let [_, binary, cast, range, array, record, call, _] = m.arms.as_slice() else {
        return Err("unexpected expression cases".into());
    };
    let (op, c, r, a, s, names) = (
        &binary.body,
        &cast.body,
        &range.body,
        &array.body,
        &record.body,
        &call.body,
    );
    let expected: Block = syn::parse_quote!({
        match e {
            Expr::Literal(Literal::Float(_)) | Expr::Parameter(_) => false,
            Expr::BinaryOp { op, .. } => #op,
            Expr::Cast { data_type, .. } => #c,
            Expr::Literal(Literal::Range { element, .. }) => #r,
            Expr::Array {
                element_type: Some(t),
                ..
            } => #a,
            Expr::Struct {
                typed: Some(fields),
                ..
            } => #s,
            Expr::Function(f) => #names,
            _ => true,
        }
    });
    check(text(&f) == text(expected), "float expression")?;
    let mut lines = vec!["  | .floating | .parameter => false".to_owned()];
    match text(op).as_str() {
        "* op != BinaryOperator :: Divide" => {
            lines.push("  | .division => false\n  | .otherBinary => true".into())
        }
        "true" => lines.push("  | .division | .otherBinary => true".into()),
        _ => return Err("unsupported division check".into()),
    }
    for (kind, expr, source, lean) in [
        ("cast", c, "! may_hold_float (data_type)", "!risk t"),
        ("rangeLiteral", r, "! may_hold_float (element)", "!risk t"),
        ("array", a, "! may_hold_float (t)", "!risk t"),
        (
            "record",
            s,
            "! fields . iter () . any (| f | may_hold_float (& f . data_type))",
            "!fieldRisk t",
        ),
    ] {
        match text(expr).as_str() {
            "true" => lines.push(format!("  | .{kind} _ => true")),
            actual if actual == source => lines.push(format!("  | .{kind} t => {lean}")),
            _ => return Err(format!("unsupported {kind} type check").into()),
        }
    }
    let funcs = words(names, "f . upper_name () . as_str ()")?;
    lines.push(format!(
        "  | .call name => ([{funcs}] : List String).contains name"
    ));
    lines.push("  | .otherExpr => true".into());
    Ok(lines.join("\n"))
}

pub(super) fn visitor(file: &File) -> Result<(&'static str, &'static str)> {
    let f = function(
        file,
        "",
        "query_has_no_float",
        &text(quote!(fn query_has_no_float(query: &Query, schema: Option<&ProverSchema>) -> bool)),
    )?;
    let (block_src, block) = slot(
        &f,
        quote!(PipeOperator::Call { .. } => self.0 = false,),
        quote!(PipeOperator::Call { .. } => {},),
        "[Event.otherFactor]",
        "[]",
    );
    let (keys_src, keys) = slot(
        &f,
        quote!(walk_expr(key, self);),
        quote!(let _ = key;),
        "keys.flatMap walk",
        "(keys.flatMap walk).take 0",
    );
    let expected: Block = syn::parse_quote!({
        let Some(schema) = schema else {
            return false;
        };
        let tables = query.referenced_tables();
        let tables_ok = tables.iter().all(|t| {
            schema.table(&t.dotted()).is_some_and(|table| {
                !table.columns.is_empty()
                    && table.columns.iter().all(|c| {
                        table
                            .base_type_of(c)
                            .is_some_and(|ty| crate::schema::type_excludes_nan(&ty))
                    })
            })
        });
        if !tables_ok {
            return false;
        }
        struct Check(bool);
        impl Visitor for Check {
            fn visit_query(&mut self, query: &Query) {
                for pipe in &query.pipes {
                    match pipe {
                        // CALL has no Expr::Function callback and the result schema is unknown.
                        #block_src
                        // The general expression walk treats UNPIVOT aliases as keys.
                        PipeOperator::Unpivot { columns, .. } => {
                            for column in columns {
                                if let Some(key) = &column.alias {
                                    #keys_src
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            fn visit_table_factor(&mut self, factor: &TableFactor) {
                if !matches!(
                    factor,
                    TableFactor::Table { .. }
                        | TableFactor::Derived { .. }
                        | TableFactor::NestedJoin { .. }
                ) {
                    self.0 = false;
                }
            }
            fn visit_expr(&mut self, e: &Expr) {
                self.0 &= expression_excludes_float(e);
            }
        }
        let mut check = Check(true);
        walk_query(query, &mut check);
        check.0
    });
    check(text(f) == text(expected), "float visitor")?;
    Ok((block, keys))
}

fn pair(file: &File) -> Result<String> {
    let f = function(
        file,
        "Structure",
        "pair",
        &text(
            quote!(fn pair(l: &Query, r: &Query, schema: Option<&ProverSchema>, same_query: bool,) -> Self),
        ),
    )?;
    let Expr::Struct(init) = body(&f)? else {
        return Err("missing structure".into());
    };
    let guard = &init.fields.iter().nth(3).ok_or("missing pair signal")?.expr;
    let expected: Block = syn::parse_quote!({
        Self {
            same_query,
            order_changed: l.order_by != r.order_by,
            cannot_fail: query_cannot_fail(l) && query_cannot_fail(r),
            no_float: #guard,
            deterministic: same_query
                || (deterministic(l, schema, false) && deterministic(r, schema, false)),
            deterministic_given_facts: same_query
                || (deterministic(l, schema, true) && deterministic(r, schema, true)),
        }
    });
    check(text(&f) == text(expected), "pair classification")?;
    match text(guard).as_str() {
        "query_has_no_float (l , schema) && query_has_no_float (r , schema)" => Ok("&&".into()),
        "query_has_no_float (l , schema) || query_has_no_float (r , schema)" => Ok("||".into()),
        _ => Err("unsupported pair signal".into()),
    }
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/admission.rs",
    )?)?;
    let schema = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/schema.rs")?)?;
    let whitelist = function(
        &schema,
        "",
        "type_excludes_nan",
        &text(quote!(fn type_excludes_nan(base: &str) -> bool)),
    )?;
    let bases = words(body(&whitelist)?, "base")?;
    visitor(&file)?;
    let types = types(&file)?;
    let expr = expression(&file)?;
    let both = pair(&file)?;
    println!(
        r#"import FloatInput

/- Generated from admission.rs and schema.rs with --float. -/
namespace FloatGuard

{types}

def passes : Event → Bool
  | .table | .derived | .join => true
  | .otherFactor => false
{expr}

def baseOk (name : String) := ([{bases}] : List String).contains name

def tableOk (table : Option (List (Option String))) :=
  table.any fun cols => !cols.isEmpty && cols.all (fun c => c.any baseOk)

def clear (schema : Bool) (q : Trace) :=
  schema && q.tables.all tableOk && q.visits.all passes

def pairClear (schema : Bool) (l r : Trace) := clear schema l {both} clear schema r

end FloatGuard"#
    );
    Ok(())
}
