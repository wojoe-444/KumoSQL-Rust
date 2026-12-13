//! Project argument shape, target eligibility and the complete substitution
//! loop. ReadTree separately checks the final two statements of concrete.
//! Strict JS decoding, config extraction and sentinel allocation remain upstream.
use super::{check, function, slot, text, Result};
use quote::quote;
use std::fs;
use syn::Block;

pub fn run() -> Result<()> {
    let sql = syn::parse_file(&fs::read_to_string("crates/kumosql-sql/src/sqlx.rs")?)?;
    let prover = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/sqlx.rs")?)?;
    let eval = syn::parse_file(&fs::read_to_string("crates/kumosql-eval/src/sqlx.rs")?)?;
    let signature: syn::Signature = syn::parse_quote!(fn target(&self) -> Option<RefTarget>);
    let actual = function(&sql, "RefCall", "target", &text(signature))?;
    let (kinds_src, kinds) = slot(
        &actual,
        quote!(RefFunction::Ref | RefFunction::Resolve),
        quote!(RefFunction::Ref | RefFunction::When),
        ".ref | .resolve",
        ".ref | .when",
    );
    let expected: Block = syn::parse_quote!({
        if !matches!(self.function, #kinds_src) {
            return None;
        }
        RefTarget::from_args(&self.args)
    });
    check(text(&actual) == text(expected), "SQLX substitution target")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn from_args(args: &[JsValue]) -> Option<Self>);
    let actual = function(&sql, "RefTarget", "from_args", &text(signature))?;
    let (bad_field_src, bad_field) = slot(
        &actual,
        quote!(Some(_) => None),
        quote!(Some(_) => Some(None)),
        "none",
        "some none",
    );
    let (two_src, two) = slot(
        &actual,
        quote!(schema: Some(schema.clone()), name: name.clone(), ..RefTarget::default()),
        quote!(schema: Some(name.clone()), name: name.clone(), ..RefTarget::default()),
        "some _s",
        "some n",
    );
    let (three_src, three) = slot(
        &actual,
        quote!(database: Some(db.clone()), schema: Some(schema.clone())),
        quote!(database: Some(db.clone()), schema: Some(db.clone())),
        "some _s",
        "some d",
    );
    let (name_key_src, name_key) = slot(
        &actual,
        quote!(map.get("name")),
        quote!(map.get("schema")),
        "\"name\"",
        "\"schema\"",
    );
    let (db_choice_src, db_choice) = slot(
        &actual,
        quote!(field("database")?.or(field("project")?)),
        quote!(field("project")?.or(field("database")?)),
        "db.or project",
        "project.or db",
    );
    let (schema_choice_src, schema_choice) = slot(
        &actual,
        quote!(field("schema")?.or(field("dataset")?)),
        quote!(field("dataset")?.or(field("schema")?)),
        "schema.or dataset",
        "dataset.or schema",
    );
    let expected: Block = syn::parse_quote!({
        match args {
            [JsValue::String(name)] => Some(RefTarget {
                name: name.clone(),
                ..RefTarget::default()
            }),
            [JsValue::String(schema), JsValue::String(name)] => Some(RefTarget {
                #two_src
            }),
            [JsValue::String(db), JsValue::String(schema), JsValue::String(name)] => {
                Some(RefTarget {
                    #three_src,
                    name: name.clone(),
                })
            }
            [JsValue::Object(map)] => {
                let name = #name_key_src?.as_str()?.to_string();
                let field = |key: &str| -> Option<Option<String>> {
                    match map.get(key) {
                        None => Some(None),
                        Some(JsValue::String(s)) => Some(Some(s.clone())),
                        #bad_field_src,
                    }
                };
                Some(RefTarget {
                    database: #db_choice_src,
                    schema: #schema_choice_src,
                    name,
                })
            }
            _ => None,
        }
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution from_args",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn literal_table_reference(original: &str) -> Option<TableReference>);
    let actual = function(&sql, "", "literal_table_reference", &text(signature))?;
    let (keys_src, keys) = slot(
        &actual,
        quote!("database" | "project" | "schema" | "dataset" | "name"),
        quote!("database" | "project" | "schema" | "dataset" | "name" | "extra"),
        "[\"database\",\"project\",\"schema\",\"dataset\",\"name\"]",
        "[\"database\",\"project\",\"schema\",\"dataset\",\"name\",\"extra\"]",
    );
    let expected: Block = syn::parse_quote!({
        let (kind, args) = relation_call(original)?;
        if kind == RefFunction::SelfRef {
            return Some(TableReference::SelfRef);
        }
        let values = arguments(args)
            .into_iter()
            .map(|arg| {
                let (value, end) = parse_literal(arg, 0)?;
                (end == arg.len()).then_some(value)
            })
            .collect::<Option<Vec<_>>>()?;
        if let [JsValue::Object(map)] = values.as_slice() {
            if !map.keys().all(|key| {
                matches!(
                    key.as_str(),
                    #keys_src
                )
            }) {
                return None;
            }
        }
        RefTarget::from_args(&values).map(TableReference::Target)
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution literal_table_reference",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn is_table_reference(original: &str) -> bool);
    let actual = function(&sql, "", "is_table_reference", &text(signature))?;
    let expected: Block = syn::parse_quote!({ literal_table_reference(original).is_some() });
    check(
        text(&actual) == text(expected),
        "SQLX substitution is_table_reference",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn explicit_path(self) -> Option<String>);
    let actual = function(&sql, "RefTarget", "explicit_path", &text(signature))?;
    let (gap_src, gap) = slot(
        &actual,
        quote!(self.database.is_some() && self.schema.is_none()),
        quote!(self.database.is_some() && self.schema.is_some()),
        "t.db.isSome && t.schema.isNone",
        "t.db.isSome && t.schema.isSome",
    );
    let (parts_src, parts) = slot(
        &actual,
        quote!(self
            .database
            .into_iter()
            .chain(self.schema)
            .chain([self.name])),
        quote!(self
            .schema
            .into_iter()
            .chain(self.database)
            .chain([self.name])),
        "t.db.toList ++ t.schema.toList ++ [t.name]",
        "t.schema.toList ++ t.db.toList ++ [t.name]",
    );
    let (limit_src, limit) = slot(
        &actual,
        quote!(path.split('.').count() > 3),
        quote!(path.split('.').count() > 4),
        "3",
        "4",
    );
    let (tick_src, tick) = slot(
        &actual,
        quote!(part.contains('`')),
        quote!(part.contains('/')),
        "p.contains '`'",
        "p.contains '/'",
    );
    let expected: Block = syn::parse_quote!({
        if #gap_src {
            return None;
        }
        let path = #parts_src
            .collect::<Vec<_>>()
            .join(".");
        if #limit_src
            || path
                .split('.')
                .any(|part| part.is_empty() || part.trim() != part || #tick_src)
        {
            return None;
        }
        Some(path)
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution explicit_path",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn table_path(original: &str, config: Option<&str>) -> Option<String>);
    let actual = function(&eval, "", "table_path", &text(signature))?;
    let (external_path_src, external_path) = slot(
        &actual,
        quote!(TableReference::Target(target) => target),
        quote!(TableReference::Target(target) => return Some(target.name)),
        "path a",
        "(externalTarget a).map Resolution.Target.name",
    );
    let expected: Block = syn::parse_quote!({
        let target = match literal_table_reference(original)? {
            TableReference::SelfRef => {
                let config = parse_sqlx_config(config?).ok()?;
                if config.computed.iter().any(|key| {
                    matches!(
                        key.as_str(),
                        "name" | "schema" | "dataset" | "database" | "project"
                    )
                }) {
                    return None;
                }
                RefTarget {
                    database: config.database,
                    schema: config.schema,
                    name: config.name?,
                }
            }
            #external_path_src,
        };
        target.explicit_path()
    });
    check(
        text(&actual) == text(expected),
        "SQLX substitution table_path",
    )?;

    let signature: syn::Signature =
        syn::parse_quote!(fn new(original: &'a str) -> Result<Self, String>);
    let actual = function(&prover, "Input < 'a >", "new", &text(signature))?;
    let (refuse_src, refuse) = slot(
        &actual,
        quote!(input.dynamic = true),
        quote!(input.dynamic = false),
        "true",
        "false",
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
                if let Some(TableReference::Target(target)) =
                    literal_table_reference(&item.original)
                {
                    if let Some(path) = target.explicit_path() {
                        input.targets.insert(key.clone(), path);
                    } else {
                        #refuse_src;
                    }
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

/-- The input distinguishes an absent property from a non-string value.
    Decode a recognized field even when a higher-priority spelling is set. -/
def optional (fs : List (String × Option String)) (k : String) : Option (Option String) :=
  match fs.lookup k with
  | none => some none
  | some (some s) => some (some s)
  | some none => {bad_field}

def fromArgs : Arguments → Option Resolution.Target
  | .positional [some n] => some ⟨none, none, n⟩
  | .positional [some _s, some n] => some ⟨none, {two}, n⟩
  | .positional [some d, some _s, some n] => some ⟨some d, {three}, n⟩
  | .object fs => do
    let n ← (fs.lookup {name_key}).join
    let db ← optional fs "database"
    let project ← optional fs "project"
    let schema ← optional fs "schema"
    let dataset ← optional fs "dataset"
    return ⟨{db_choice}, {schema_choice}, n⟩
  | _ => none

inductive Kind where
  | ref | resolve | selfRef | when

/-- Discovery may have received leniently parsed arguments. This step
    alone does not authorize substituting the resulting name. -/
def discovered (kind : Kind) (a : Arguments) :=
  match kind with
  | {kinds} => fromArgs a
  | _ => none

def externalTarget (a : Arguments) : Option Resolution.Target :=
  match a with
  | .object fs =>
    if fs.all (fun p => {keys}.contains p.1) then fromArgs a else none
  | _ => fromArgs a

def literalCall (a : Arguments) : Bool :=
  match a with
  | .selfRef => true
  | _ => (externalTarget a).isSome

def explicitPath (t : Resolution.Target) : Option String :=
  if {gap} then none else
  let parts := {parts}
  let s := Qualified.join (parts.map String.toList)
  let ps := Qualified.split s
  if ps.length > {limit} || ps.any (fun p =>
      p.isEmpty || Qualified.trim Qualified.space p != p || {tick})
  then none else some (String.mk s)

def path (a : Arguments) := (externalTarget a).bind explicitPath

def malformed (a : Arguments) := (externalTarget a).isSome && (path a).isNone && {refuse}

def evalPath (a : Arguments) (config : Option Resolution.Target) :=
  match a with
  | .selfRef => config.bind explicitPath
  | _ => {external_path}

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
