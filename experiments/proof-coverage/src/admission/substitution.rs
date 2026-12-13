//! Project argument shape, target eligibility and the complete substitution
//! loop. ReadTree separately checks the final two statements of concrete.
//! The strict and lenient parsers and sentinel allocation remain upstream.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let sql = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/sqlx.rs")?)?;
    let prover = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    let signature: syn::Signature =
        syn::parse_quote!(fn is_table_reference(original: &str) -> bool);
    let actual = function(&sql, "", "is_table_reference", &text(signature))?;
    let (arity_src, arity) = slot(
        &actual,
        quote!((1..=3).contains(&names.len())),
        quote!((1..=4).contains(&names.len())),
        "3",
        "4",
    );
    let (has_name_src, has_name) = slot(
        &actual,
        quote!(map.contains_key("name")),
        quote!(map.contains_key("schema")),
        "(fields.map Prod.fst).contains \"name\"",
        "(fields.map Prod.fst).contains \"schema\"",
    );
    let (all_strings_src, all_strings) = slot(
        &actual,
        quote!(value.as_str().is_some()),
        quote!(value.as_str().is_none()),
        "v.isSome",
        "v.isNone",
    );
    let expected: Block = syn::parse_quote!({
        let Some((kind, args)) = relation_call(original) else {
            return false;
        };
        if kind == RefFunction::SelfRef {
            return true;
        }
        let Some(values) = arguments(args)
            .into_iter()
            .map(|arg| {
                let (value, end) = parse_literal(arg, 0)?;
                (end == arg.len()).then_some(value)
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        match values.as_slice() {
            [JsValue::Object(map)] => {
                #has_name_src
                    && map.iter().all(|(key, value)| {
                        matches!(
                            key.as_str(),
                            "database" | "project" | "schema" | "dataset" | "name"
                        ) && #all_strings_src
                    })
            }
            names => #arity_src && names.iter().all(|v| v.as_str().is_some()),
        }
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution is_table_reference",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn new(original: &'a str) -> Result<Self, String>);
    let actual = function(&prover, "Input < 'a >", "new", &text(signature))?;
    let (strict_src, strict) = slot(
        &actual,
        quote!(kumosql_sql::sqlx::is_table_reference(&item.original)),
        quote!(!kumosql_sql::sqlx::is_table_reference(&item.original)),
        "literalCall a",
        "!(literalCall a)",
    );
    let expected: Block = syn::parse_quote!({
        let mut body = original;
        let mut body_start = 0;
        let mut blocks = Vec::new();
        if kumosql_sql::looks_like_sqlx(original) {
            let sections = split_sqlx_sections(original).map_err(|e| format!("SQLX: {e}"))?;
            // Keep the exact surrounding text for source-producing operations. Never silently
            // discard a second SQL section, including one separated by a block inside a literal.
            let mut found = false;
            for section in sections {
                if section.is_block() {
                    blocks.push((section.kind, section.text.trim().to_owned()));
                } else if !section.text.trim().is_empty()
                    && !kumosql_sql::tokenize(&section.text).is_ok_and(|t| t.is_empty())
                {
                    if found {
                        return Err("SQLX: multiple SQL sections around a block".into());
                    }
                    body_start = section.span.start;
                    body = &original[body_start..section.span.end];
                    found = true;
                }
            }
            if !found {
                return Err("SQLX: no SQL body".into());
            }
        }
        let mut input = Self {
            sql: Cow::Borrowed(body),
            dynamic: false,
            original,
            body_start,
            body,
            blocks,
            names: BTreeMap::new(),
            targets: BTreeMap::new(),
        };
        if body.contains("${") {
            let masked = mask_sqlx(body).map_err(|e| format!("SQLX: {e}"))?;
            let mut sql = masked.masked;
            let lower = body.to_ascii_lowercase();
            for item in masked.restorations {
                let key = content_sentinel(&item.original);
                input.dynamic |= !is_relation_reference(&item.original);
                if let Some(target) = masked
                    .refs
                    .iter()
                    .find(|r| r.token == item.token && !r.nested)
                    // Discovery parses arguments leniently and can ignore computed
                    // object properties. Bind only a complete literal reference.
                    .filter(|_| #strict_src)
                    .and_then(|r| r.target())
                {
                    let path = [target.database, target.schema, Some(target.name)]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(".");
                    input.targets.insert(key.clone(), path);
                }
                sql = sql.replace(&item.token, &key);
                if input
                    .names
                    .get(&key)
                    .is_some_and(|prev| prev != &item.original)
                    || lower.contains(&key)
                {
                    return Err("SQLX: ambiguous interpolation placeholder".into());
                }
                input.names.insert(key, item.original);
            }
            input.sql = Cow::Owned(sql);
        }
        if let Some(problem) = masked_template_problem(&[&input.sql]) {
            return Err(problem.into());
        }
        if input.interpolated() && !input.dynamic {
            // A reference embedded in an identifier or expression is not a table factor.
            // Computed arguments can also evaluate differently at each occurrence.
            let tables = physical_reads(&input.sql);
            input.dynamic = input.names.iter().any(|(key, original)| {
                (!input.targets.contains_key(key)
                    && !kumosql_sql::sqlx::is_table_reference(original))
                    || tables.get(key).copied().unwrap_or_default()
                        != input.sql.matches(key).count()
            });
        }
        Ok(input)
    });
    check(text(&actual) == text(expected), "SQLX substitution new")?;

    let signature: syn::Signature = syn::parse_quote!(fn concrete(&self, known: impl Fn(&str) -> bool) -> Result<Cow<'_, str>, String>);
    let actual = function(&prover, "Input < 'a >", "concrete", &text(signature))?;
    let [_, _, _, _, guard, result] = actual.stmts.as_slice() else {
        return Err("unsupported concrete loop".into());
    };
    let (nonempty_src, nonempty) = slot(
        &actual,
        quote!(!part.is_empty()),
        quote!(part.len() == 0),
        "!part.toList.isEmpty",
        "part.toList.isEmpty",
    );
    let (dash_src, dash) = slot(
        &actual,
        quote!(b == b'-'),
        quote!(b == b'/'),
        "b == '-'",
        "b == '/'",
    );
    let (bare_src, bare) = slot(
        &actual,
        quote!(sql.replace(&format!("`{key}`"), key)),
        quote!(sql.replace(&format!("`{key}`"), &format!("`{key}`"))),
        "(units k)",
        "(units (quoted k))",
    );
    let (quote_target_src, quote_target) = slot(
        &actual,
        quote!(.replace(key, &format!("`{target}`"))),
        quote!(.replace(key, target)),
        "(units (quoted t))",
        "(units t)",
    );
    let (count_src, count) = slot(
        &actual,
        quote!(self.sql.matches(key).count()),
        quote!(self.sql.matches(key).count() + 1),
        "occurrences source k",
        "occurrences source k + 1",
    );
    let (caller_src, caller) = slot(
        &actual,
        quote!(known(key)),
        quote!(!known(key)),
        "known k",
        "!known k",
    );
    let (available_src, available) = slot(
        &actual,
        quote!(known(t)),
        quote!(!known(t)),
        "known t",
        "!known t",
    );
    let (duplicate_src, duplicate) = slot(
        &actual,
        quote!(is_some()),
        quote!(is_none()),
        "(st.bound.map Prod.fst).contains t",
        "!(st.bound.map Prod.fst).contains t",
    );
    let (dynamic_src, dynamic) = slot(
        &actual,
        quote!(self.dynamic),
        quote!(!self.dynamic),
        "p.dynamic",
        "!p.dynamic",
    );
    let expected: Block = syn::parse_quote!({
        if #dynamic_src {
            return Err(DYNAMIC.into());
        }
        let mut sql = Cow::Borrowed(self.sql.as_ref());
        let mut bound = BTreeMap::new();
        for key in self.names.keys() {
            if #caller_src {
                continue;
            }
            let target = self
                .targets
                .get(key)
                .filter(|t| {
                    #available_src
                        && t.split('.').all(|part| {
                            #nonempty_src
                                && part
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || #dash_src)
                        })
                })
                .ok_or("SQLX: a relation has no exact binding in the supplied tables")?;
            if bound
                .insert(target, #count_src)
                .#duplicate_src
            {
                return Err("SQLX: distinct references would share one binding".into());
            }
            // The mask preserves existing backticks. Normalize a whole quoted
            // key before quoting its concrete replacement exactly once.
            sql = Cow::Owned(
                #bare_src
                    #quote_target_src,
            );
        }
        #guard
        #result
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution concrete",
    )?;

    println!(
        r#"import SubstitutionInput

/- Generated with --substitution. The final read test is generated by
   --read-tree. The binding map is kept in reverse insertion order
   since its only observations are membership and a universal test. -/
namespace Substitution
open RustSqlx PhysicalRead ReadTree

def literalCall : Arguments → Bool
  | .invalid => false
  | .selfRef => true
  | .positional args =>
    decide (1 ≤ args.length ∧ args.length ≤ {arity}) && args.all Option.isSome
  | .object fields =>
    {has_name} && fields.all fun (key,v) =>
      ["database","project","schema","dataset","name"].contains key && {all_strings}

def candidate (a : Arguments) (discovered : Option String) :=
  discovered.filter (fun _ => {strict})

def simple (t : String) :=
  (t.splitOn ".").all fun part =>
    {nonempty} && part.toList.all fun b =>
      b.isAlphanum || b == '_' || {dash}

def write (source : String) (st : State) (k t : String) : State :=
  let normalized := TextSplit.replace st.sql (units (quoted k)) {bare}
  ⟨TextSplit.replace normalized (units k) {quote_target},
    (t, {count}) :: st.bound⟩

def loop (source : String) (known : String → Bool) (targets : Entries) :
    List String → State → Option State
  | [], st => some st
  | k :: ks, st =>
    if {caller} then loop source known targets ks st else
    match targets.lookup k with
    | none => none
    | some t =>
      if {available} && simple t then
        if {duplicate} then none
        else loop source known targets ks (write source st k t)
      else none

def run (parse : Parser) (known : String → Bool) (p : Prepared) (sql : String) :
    Option Text :=
  if {dynamic} then none else do
    let st ← loop sql known p.targets (p.names.map Prod.fst) ⟨units sql, []⟩
    if bindOk (callbacks (parse (units sql))) (callbacks (parse st.sql)) st.bound
    then some st.sql else none

end Substitution"#
    );
    Ok(())
}
