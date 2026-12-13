//! Readers for the few GoogleSQL C++ sources the table comes from.
//!
//! These are narrow pattern readers, not a C++ parser. They accept only the shapes found at the pins
//! and fail on anything else: an unknown token, an option they cannot interpret, a constraint whose
//! body no longer matches its fingerprint, or a registration that appears twice without a rule in
//! `pin.json`. A failure means a person must look at the upstream change.

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;

use crate::model::{
    Arg, ArgType, Cardinality, Cast, CastKind, Constraint, Function, Signature, TypeKind,
    TypeSupport,
};

/// Removes `//` and `/* */` comments, keeping string literals and line breaks.
pub fn strip_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' || c == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(bytes.len());
            out.push_str(&text[start..i]);
        } else if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i += 2;
        } else {
            let ch = text[i..].chars().next().expect("in bounds");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// The index just past the bracket matching the one at `open`.
pub fn matching(text: &str, open: usize) -> Result<usize, String> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err(format!(
        "unbalanced bracket at byte {open}: {}",
        snippet(&text[open..])
    ))
}

/// Splits on commas outside brackets and string literals; trims each part and drops empty ones.
pub fn split_top(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(text[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(text[start..].trim().to_string());
    parts.retain(|p| !p.is_empty());
    parts
}

/// Collapses runs of whitespace to one space.
pub fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn snippet(text: &str) -> String {
    let s = squash(text);
    s.chars().take(100).collect()
}

/// The inside of a `{...}` (without the braces), or `None` when `text` is not one brace group.
fn braced(text: &str) -> Option<&str> {
    let t = text.trim();
    if !t.starts_with('{') {
        return None;
    }
    let end = matching(t, 0).ok()?;
    (end == t.len()).then(|| &t[1..end - 1])
}

/// The body of the first function whose header matches `header` (a regex ending before `{`).
fn function_body<'a>(text: &'a str, header: &str) -> Result<&'a str, String> {
    let re = Regex::new(header).expect("valid header regex");
    for m in re.find_iter(text) {
        let Some(offset) = text[m.end()..].find(['{', ';']) else {
            break;
        };
        let open = m.end() + offset;
        if text.as_bytes()[open] == b';' {
            continue; // a declaration
        }
        let end = matching(text, open)?;
        return Ok(&text[open + 1..end - 1]);
    }
    Err(format!("no function body matching `{header}`"))
}

// ------------------------------------------------------------------------------------- type.cc

pub fn type_kinds(type_cc: &str) -> Result<Vec<TypeKind>, String> {
    let text = strip_comments(type_cc);
    let body = function_body(
        &text,
        r"constexpr TypeKindInfoList MakeTypeKindInfoList\(\)",
    )?;
    let entry = Regex::new(r"kinds\[TYPE_(\w+)\]\s*=\s*\{").expect("regex");
    let field = Regex::new(r"\.(\w+)\s*=\s*([^,]+),").expect("regex");
    let mut out = Vec::new();
    for m in entry.captures_iter(body) {
        let kind = m[1].to_string();
        let open = m.get(0).expect("match").end() - 1;
        let end = matching(body, open)?;
        let inner = &body[open + 1..end - 1];
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        for f in field.captures_iter(inner) {
            fields.insert(f[1].to_string(), f[2].trim().to_string());
        }
        let keys: BTreeSet<&str> = fields.keys().map(String::as_str).collect();
        if keys != BTreeSet::from(["cost", "name", "simple", "specificity"]) {
            return Err(format!("TypeKindInfo for {kind} has fields {keys:?}"));
        }
        if fields["name"] != format!("\"{kind}\"") {
            return Err(format!(
                "TypeKindInfo for {kind} is named {}",
                fields["name"]
            ));
        }
        let int = |k: &str| -> Result<i32, String> {
            fields[k]
                .parse()
                .map_err(|_| format!("{kind}.{k} is not an integer: {}", fields[k]))
        };
        let simple = match fields["simple"].as_str() {
            "true" => true,
            "false" => false,
            other => return Err(format!("{kind}.simple is {other}")),
        };
        out.push(TypeKind {
            cost: int("cost")?,
            specificity: int("specificity")?,
            simple,
            kind,
        });
    }
    if out.len() < 20 {
        return Err(format!("only {} type kinds found", out.len()));
    }
    Ok(out)
}

// ------------------------------------------------------------------------------ simple_type.cc

pub fn type_support(simple_type_cc: &str) -> Result<Vec<TypeSupport>, String> {
    let text = strip_comments(simple_type_cc);
    let body = function_body(&text, r"GetSimpleTypeKindInfo\(TypeKind kind\)")?;
    let call = Regex::new(r"create_and_assign\(").expect("regex");
    let mut out: Vec<TypeSupport> = Vec::new();
    for m in call.find_iter(body) {
        let open = m.end() - 1;
        let end = matching(body, open)?;
        let args = split_top(&body[open + 1..end - 1]);
        let Some(kind) = args.first().and_then(|a| a.strip_prefix("TYPE_")) else {
            continue;
        };
        let internal_only = match args.get(1).map(String::as_str) {
            Some("true") => true,
            Some("false") => false,
            other => return Err(format!("create_and_assign({kind}) internal flag {other:?}")),
        };
        let feature = |i: usize| -> Result<Option<String>, String> {
            match args.get(i).map(String::as_str) {
                None | Some("std::nullopt") => Ok(None),
                Some(f)
                    if f.starts_with("FEATURE_")
                        && f.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) =>
                {
                    Ok(Some(f.to_string()))
                }
                Some(other) => Err(format!("create_and_assign({kind}) feature {other}")),
            }
        };
        if args.len() > 4 {
            return Err(format!(
                "create_and_assign({kind}) has {} arguments",
                args.len()
            ));
        }
        if out.iter().any(|s| s.kind == kind) {
            return Err(format!("create_and_assign({kind}) appears twice"));
        }
        out.push(TypeSupport {
            kind: kind.to_string(),
            internal_only,
            requires_feature: feature(2)?,
            disabled_by_feature: feature(3)?,
        });
    }
    if out.len() < 15 {
        return Err(format!("only {} simple type entries found", out.len()));
    }
    Ok(out)
}

// ------------------------------------------------------------------------------------- cast.cc

pub fn casts(
    cast_cc: &str,
    kinds: &[TypeKind],
    notes: &mut Vec<String>,
) -> Result<Vec<Cast>, String> {
    let text = strip_comments(cast_cc);
    let body = function_body(&text, r"const CastHashMap\* InitializeGoogleSQLCasts\(\)")?;
    let cost: BTreeMap<&str, i32> = kinds.iter().map(|k| (k.kind.as_str(), k.cost)).collect();
    let add = Regex::new(r"ADD_TO_MAP\(\s*(\w+)\s*,\s*(\w+)\s*,\s*(\w+)\s*\)\s*;").expect("regex");
    let mut out: Vec<Cast> = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        if t.contains("ADD_TO_MAP") && !add.is_match(t) {
            return Err(format!("unreadable cast line: {t}"));
        }
        for c in add.captures_iter(t) {
            let (from, to) = (c[1].to_string(), c[2].to_string());
            let kind = CastKind::parse(&c[3]).ok_or_else(|| format!("unknown cast type in {t}"))?;
            let (Some(cf), Some(ct)) = (cost.get(from.as_str()), cost.get(to.as_str())) else {
                return Err(format!("cast between unknown kinds: {t}"));
            };
            if out.iter().any(|x| x.from == from && x.to == to) {
                // InsertIfNotPresent keeps the first entry.
                notes.push(format!("cast.cc: duplicate ADD_TO_MAP({from}, {to}) ignored, as InsertIfNotPresent does"));
                continue;
            }
            out.push(Cast {
                cost: (ct - cf).abs(),
                from,
                to,
                cast: kind,
            });
        }
    }
    let variant_loop = body.contains("AddToCastMap(kind, TYPE_VARIANT");
    let variant_gate = text.contains("FEATURE_VARIANT_TYPE");
    match (variant_loop, variant_gate) {
        (true, true) => {
            notes.push(
                "cast.cc: the universal VARIANT casts are added by a loop over every TypeKind; not represented (VARIANT needs FEATURE_VARIANT_TYPE, off in both profiles)"
                    .to_string(),
            );
            notes.push(
                "cast.cc: GetCastProperty gates non-identity VARIANT casts on FEATURE_VARIANT_TYPE in code".to_string(),
            );
        }
        // Without the loop, the only VARIANT casts are table rows, and the type
        // itself needs FEATURE_VARIANT_TYPE (simple_type.cc).
        (false, false) => notes.push(
            "cast.cc: no VARIANT cast loop and no VARIANT gate in GetCastProperty; VARIANT casts are table rows only".to_string(),
        ),
        (true, false) => {
            return Err("cast.cc: a VARIANT cast loop without the FEATURE_VARIANT_TYPE gate".to_string());
        }
        (false, true) => {
            return Err("cast.cc: a FEATURE_VARIANT_TYPE gate without the VARIANT cast loop".to_string());
        }
    }
    if out.len() < 100 {
        return Err(format!("only {} casts found", out.len()));
    }
    Ok(out)
}

// ------------------------------------------------------------------------- function signatures

/// One upstream source file, comment-free.
pub struct Source {
    pub path: String,
    pub text: String,
}

/// What the generator knows about option variables and helpers across the signature files.
pub struct Vocabulary {
    /// Type variable name to type text, per file.
    types: BTreeMap<String, BTreeMap<String, String>>,
    /// Option variable or helper call to its meaning.
    options: BTreeMap<String, OptionMeaning>,
    /// `CheckHas...Argument` function to the kinds it accepts.
    constraints: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OptionMeaning {
    Constraint(String),
    Feature(String),
}

fn type_from_factory(getter: &str) -> Option<String> {
    let t = match getter {
        "int32" => "INT32",
        "int64" => "INT64",
        "uint32" => "UINT32",
        "uint64" => "UINT64",
        "bool" => "BOOL",
        "float" => "FLOAT",
        "double" => "DOUBLE",
        "string" => "STRING",
        "bytes" => "BYTES",
        "date" => "DATE",
        "timestamp" => "TIMESTAMP",
        "time" => "TIME",
        "datetime" => "DATETIME",
        "interval" => "INTERVAL",
        "geography" => "GEOGRAPHY",
        "numeric" => "NUMERIC",
        "bignumeric" => "BIGNUMERIC",
        "json" => "JSON",
        "uuid" => "UUID",
        _ => return None,
    };
    Some(t.to_string())
}

fn type_from_helper(helper: &str) -> String {
    // types::Int64ArrayType() and friends; anything else is kept as opaque text.
    let arrays = [
        ("Int64ArrayType", "INT64"),
        ("Uint64ArrayType", "UINT64"),
        ("DoubleArrayType", "DOUBLE"),
        ("NumericArrayType", "NUMERIC"),
        ("BigNumericArrayType", "BIGNUMERIC"),
        ("StringArrayType", "STRING"),
        ("BytesArrayType", "BYTES"),
        ("DateArrayType", "DATE"),
        ("TimestampArrayType", "TIMESTAMP"),
    ];
    for (name, elem) in arrays {
        if helper == name {
            return format!("ARRAY<{elem}>");
        }
    }
    // types::Int64Type(), types::BoolType(), ...: the same kinds as the type_factory getters.
    if let Some(stem) = helper.strip_suffix("Type") {
        if let Some(t) = type_from_factory(&stem.to_ascii_lowercase()) {
            return t;
        }
    }
    format!("OPAQUE<{helper}>")
}

/// Reads the constraint functions in `builtin_function_internal_1.cc` and checks each body against
/// the shape the resolver implements: "some argument has one of these kinds".
fn constraint_functions(internal_1: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let header = Regex::new(r"std::string (CheckHas\w+Argument)\(").expect("regex");
    let mut out = BTreeMap::new();
    for c in header.captures_iter(internal_1) {
        let name = c[1].to_string();
        let start = c.get(0).expect("match").start();
        let open = internal_1[start..]
            .find('{')
            .map(|o| start + o)
            .ok_or("constraint without a body")?;
        let end = matching(internal_1, open)?;
        let body = squash(&internal_1[open + 1..end - 1]);
        let any = "for (const InputArgumentType& argument : arguments) { if (";
        let Some(cond) = body
            .strip_prefix(any)
            .and_then(|rest| rest.split_once(") { return \"\"; } }"))
            .map(|(cond, _)| cond)
        else {
            return Err(format!(
                "{name}: body is not an 'any argument' check: {}",
                snippet(&body)
            ));
        };
        let kinds = match cond {
            "argument.type()->IsFloatingPoint()" => vec!["FLOAT".to_string(), "DOUBLE".to_string()],
            other => {
                let Some(kind) = other
                    .strip_prefix("argument.type()->kind() == TYPE_")
                    .filter(|k| k.chars().all(|c| c == '_' || c.is_ascii_uppercase()))
                else {
                    return Err(format!("{name}: unrecognised condition `{other}`"));
                };
                vec![kind.to_string()]
            }
        };
        out.insert(name, kinds);
    }
    Ok(out)
}

impl Vocabulary {
    pub fn read(sources: &[Source], internal_1: &str) -> Result<Vocabulary, String> {
        let constraints = constraint_functions(internal_1)?;
        let factory = Regex::new(
            r"const\s+Type\s*\*\s*(?:const\s+)?(\w+)\s*=\s*(?:type_factory->get_(\w+)\(\)|types::(\w+)\(\))\s*;",
        )
        .expect("regex");
        let declared = Regex::new(r"FunctionSignatureOptions\s+(\w+)\s*;").expect("regex");
        let set_constraint =
            Regex::new(r"(\w+)\.set_constraints\(\s*&(\w+)\s*\)\s*;").expect("regex");
        let with_feature = Regex::new(
            r"FunctionSignatureOptions\s+(\w+)\s*=\s*FunctionSignatureOptions\(\)\s*\.AddRequiredLanguageFeature\(\s*(FEATURE_\w+)\s*\)\s*;",
        )
        .expect("regex");
        let helper =
            Regex::new(r"const FunctionSignatureOptions&\s+(\w+)\(\)\s*\{").expect("regex");

        let mut types = BTreeMap::new();
        let mut options: BTreeMap<String, OptionMeaning> = BTreeMap::new();
        let mut add_option = |name: String, meaning: OptionMeaning| -> Result<(), String> {
            if let Some(old) = options.get(&name) {
                if *old != meaning {
                    return Err(format!(
                        "option `{name}` means both {old:?} and {meaning:?}"
                    ));
                }
            }
            options.insert(name, meaning);
            Ok(())
        };
        for source in sources {
            let mut vars: BTreeMap<String, String> = BTreeMap::new();
            for c in factory.captures_iter(&source.text) {
                let ty = match (c.get(2), c.get(3)) {
                    // A getter the table does not know stays opaque: a signature using it is dropped.
                    (Some(g), _) => type_from_factory(g.as_str())
                        .unwrap_or_else(|| format!("OPAQUE<get_{}>", g.as_str())),
                    (_, Some(h)) => type_from_helper(h.as_str()),
                    _ => unreachable!("one alternative matches"),
                };
                if let Some(old) = vars.insert(c[1].to_string(), ty.clone()) {
                    if old != ty {
                        return Err(format!(
                            "{}: `{}` is both {old} and {ty}",
                            source.path, &c[1]
                        ));
                    }
                }
            }
            types.insert(source.path.clone(), vars);

            let names: BTreeSet<String> = declared
                .captures_iter(&source.text)
                .map(|c| c[1].to_string())
                .collect();
            for c in set_constraint.captures_iter(&source.text) {
                if names.contains(&c[1]) {
                    add_option(
                        c[1].to_string(),
                        OptionMeaning::Constraint(c[2].to_string()),
                    )?;
                }
            }
            for c in with_feature.captures_iter(&source.text) {
                add_option(c[1].to_string(), OptionMeaning::Feature(c[2].to_string()))?;
            }
            for c in helper.captures_iter(&source.text) {
                let open = c.get(0).expect("match").end() - 1;
                let end = matching(&source.text, open)?;
                let body = squash(&source.text[open..end]);
                let found: Vec<String> = set_constraint_any(&body);
                if found.len() != 1 {
                    return Err(format!(
                        "{}: helper {}() sets {found:?}",
                        source.path, &c[1]
                    ));
                }
                add_option(
                    format!("{}()", &c[1]),
                    OptionMeaning::Constraint(found[0].clone()),
                )?;
            }
        }
        Ok(Vocabulary {
            types,
            options,
            constraints,
        })
    }

    fn arg_type(&self, file: &str, token: &str) -> Result<Result<ArgType, String>, String> {
        let token = token.trim();
        Ok(Ok(match token {
            "ARG_KIND_EXPR_ANY_1" | "ARG_TYPE_ANY_1" => ArgType::Any1,
            "ARG_KIND_EXPR_ARRAY_ANY_1" | "ARG_ARRAY_TYPE_ANY_1" => ArgType::ArrayAny1,
            t if t.chars().all(|c| c == '_' || c.is_ascii_alphanumeric()) => {
                let Some(ty) = self.types.get(file).and_then(|m| m.get(t)) else {
                    return Err(format!("{file}: unknown type token `{t}`"));
                };
                if ty.starts_with("OPAQUE<") {
                    return Ok(Err(format!("argument type {ty} is not modelled")));
                }
                ArgType::Fixed(ty.clone())
            }
            other => return Err(format!("{file}: unreadable type `{}`", snippet(other))),
        }))
    }

    fn signature_option(&self, text: &str) -> Result<(Option<Constraint>, Vec<String>), String> {
        let t = squash(text);
        let mut features = Vec::new();
        let meaning = if let Some(m) = self.options.get(&t) {
            m.clone()
        } else if let Some(chain) = t.strip_prefix("FunctionSignatureOptions()") {
            for call in chain_calls(chain)? {
                match call.0.as_str() {
                    "set_uses_operation_collation" | "set_rejects_collation" => {}
                    "AddRequiredLanguageFeature" if call.1.starts_with("FEATURE_") => {
                        features.push(call.1.clone())
                    }
                    other => return Err(format!("unknown signature option .{other}({})", call.1)),
                }
            }
            return Ok((None, features));
        } else {
            return Err(format!("unknown signature option `{t}`"));
        };
        Ok(match meaning {
            OptionMeaning::Feature(f) => (None, vec![f]),
            OptionMeaning::Constraint(check) => {
                let kinds = self
                    .constraints
                    .get(&check)
                    .ok_or_else(|| format!("constraint {check} has no recognised definition"))?;
                (
                    Some(Constraint {
                        check,
                        any_argument_of_kind: kinds.clone(),
                    }),
                    Vec::new(),
                )
            }
        })
    }
}

fn set_constraint_any(text: &str) -> Vec<String> {
    let re = Regex::new(r"set_constraints\(\s*&(\w+)\s*\)").expect("regex");
    re.captures_iter(text).map(|c| c[1].to_string()).collect()
}

/// `.a(x).b().c(y)` to `[(a, x), (b, ""), (c, y)]`.
fn chain_calls(chain: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut rest = chain.trim();
    while !rest.is_empty() {
        let Some(after_dot) = rest.strip_prefix('.') else {
            return Err(format!("unreadable option chain `{}`", snippet(chain)));
        };
        let name_end = after_dot
            .find('(')
            .ok_or_else(|| format!("unreadable option chain `{}`", snippet(chain)))?;
        let name = after_dot[..name_end].trim().to_string();
        let end = matching(after_dot, name_end)?;
        out.push((name, squash(&after_dot[name_end + 1..end - 1])));
        rest = after_dot[end..].trim();
    }
    Ok(out)
}

/// One `Insert*Function(...)` call.
struct Registration {
    file: String,
    name: String,
    mode: String,
    signatures: String,
    rest: Vec<String>,
}

fn registrations(source: &Source) -> Result<Vec<Registration>, String> {
    let call = Regex::new(r"\b(InsertFunction|InsertSimpleFunction|InsertFunctionAndTypes)\s*\(")
        .expect("regex");
    let mut out = Vec::new();
    for m in call.find_iter(&source.text) {
        let open = m.end() - 1;
        let end = matching(&source.text, open)?;
        let args = split_top(&source.text[open + 1..end - 1]);
        let Some(pos) = args.iter().position(|a| a.starts_with('"')) else {
            continue; // a declaration or a call with a computed name
        };
        if args.len() < pos + 3 {
            continue;
        }
        out.push(Registration {
            file: source.path.clone(),
            name: args[pos].trim_matches('"').to_string(),
            mode: args[pos + 1].clone(),
            signatures: args[pos + 2].clone(),
            rest: args[pos + 3..].to_vec(),
        });
    }
    Ok(out)
}

/// Reads the registrations of the requested functions.
pub fn functions(
    sources: &[Source],
    vocabulary: &Vocabulary,
    wanted: &[crate::pin::WantedFunction],
    notes: &mut Vec<String>,
) -> Result<Vec<Function>, String> {
    let mut all: BTreeMap<String, Vec<Registration>> = BTreeMap::new();
    for source in sources {
        for r in registrations(source)? {
            all.entry(r.name.clone()).or_default().push(r);
        }
    }
    let mut out = Vec::new();
    for w in wanted {
        let found = all
            .remove(&w.name)
            .ok_or_else(|| format!("no registration of `{}`", w.name))?;
        let reg = match (found.len(), w.occurrence) {
            (1, None) => &found[0],
            (n, Some(k)) if k < n => {
                notes.push(format!(
                    "{}: registered {n} times under code conditions; occurrence {k} taken ({})",
                    w.name,
                    w.condition.as_deref().unwrap_or("no condition given")
                ));
                &found[k]
            }
            (n, occurrence) => {
                return Err(format!(
                    "`{}` is registered {n} times (occurrence rule {occurrence:?}); add or fix a rule in pin.json",
                    w.name
                ))
            }
        };
        out.push(function(reg, vocabulary)?);
    }
    Ok(out)
}

fn function(reg: &Registration, vocabulary: &Vocabulary) -> Result<Function, String> {
    let ctx = |e: String| format!("{} in {}: {e}", reg.name, reg.file);
    let mode = match reg.mode.as_str() {
        "SCALAR" | "Function::SCALAR" => "SCALAR",
        "AGGREGATE" | "Function::AGGREGATE" => "AGGREGATE",
        other => return Err(ctx(format!("unknown mode {other}"))),
    };
    let list =
        braced(&reg.signatures).ok_or_else(|| ctx("signature list is not a brace list".into()))?;
    let mut signatures = Vec::new();
    let mut dropped = Vec::new();
    for sig_text in split_top(list) {
        let inner = braced(&sig_text)
            .ok_or_else(|| ctx(format!("unreadable signature {}", snippet(&sig_text))))?;
        let parts = split_top(inner);
        if !(3..=4).contains(&parts.len()) {
            return Err(ctx(format!(
                "signature with {} parts: {}",
                parts.len(),
                snippet(inner)
            )));
        }
        let id = parts[2].clone();
        if !id.starts_with("FN_") {
            return Err(ctx(format!("signature id `{id}`")));
        }
        let (result, result_ok) = match one_type(&parts[0], &reg.file, vocabulary).map_err(ctx)? {
            Ok((t, Cardinality::Required)) => (Some(t), Ok(())),
            Ok((_, c)) => return Err(ctx(format!("{id}: result cardinality {c:?}"))),
            Err(why) => (None, Err(why)),
        };
        let args_text = braced(&parts[1]).ok_or_else(|| ctx(format!("{id}: argument list")))?;
        let mut args = Vec::new();
        let mut why_dropped = result_ok.err();
        for a in split_top(args_text) {
            match one_type(&a, &reg.file, vocabulary).map_err(ctx)? {
                Ok((ty, cardinality)) => args.push(Arg { ty, cardinality }),
                Err(why) => why_dropped = why_dropped.or(Some(why)),
            }
        }
        let (constraint, required_features) = match parts.get(3) {
            Some(o) => vocabulary.signature_option(o).map_err(ctx)?,
            None => (None, Vec::new()),
        };
        if let Some(why) = why_dropped {
            dropped.push(format!("{id}: {why}"));
            continue;
        }
        signatures.push(Signature {
            id,
            result: result.expect("kept only when readable"),
            args,
            constraint,
            required_features,
        });
    }

    let mut alias = None;
    let mut coercible = true;
    let mut code_hooks = Vec::new();
    for extra in &reg.rest {
        let e = squash(extra);
        if e == "{}" || e == "DefaultAggregateFunctionOptions()" || e.starts_with('{') {
            continue; // no options, or InsertFunctionAndTypes' list of types to register
        }
        let Some(chain) = e.strip_prefix("FunctionOptions()") else {
            return Err(ctx(format!(
                "unreadable function options `{}`",
                snippet(&e)
            )));
        };
        for (setter, value) in chain_calls(chain).map_err(ctx)? {
            match setter.as_str() {
                "set_arguments_are_coercible" => coercible = value != "false",
                "set_alias_name" => alias = Some(value.trim_matches('"').to_string()),
                "set_pre_resolution_argument_constraint"
                | "set_post_resolution_argument_constraint"
                | "set_compute_result_type_callback" => {
                    code_hooks.push(format!("{setter}({value})"))
                }
                "set_supports_safe_error_mode"
                | "set_sql_name"
                | "set_get_sql_callback"
                | "set_may_suppress_side_effects" => {}
                other => return Err(ctx(format!("unknown function option .{other}"))),
            }
        }
    }
    Ok(Function {
        name: reg.name.clone(),
        mode: mode.to_string(),
        file: reg.file.clone(),
        alias,
        arguments_are_coercible: coercible,
        signatures,
        code_hooks,
        dropped,
    })
}

/// A type with an optional cardinality: `int64_type`, `{ARG_KIND_EXPR_ANY_1, REPEATED}`,
/// `{ARG_KIND_EXPR_ARRAY_ANY_1, FunctionArgumentTypeOptions()...}`. The inner `Err` is a type the
/// table does not model (the signature is then dropped with that reason).
fn one_type(
    text: &str,
    file: &str,
    vocabulary: &Vocabulary,
) -> Result<Result<(ArgType, Cardinality), String>, String> {
    let Some(inner) = braced(text) else {
        return Ok(vocabulary
            .arg_type(file, text)?
            .map(|t| (t, Cardinality::Required)));
    };
    let parts = split_top(inner);
    if parts.is_empty() || parts.len() > 2 {
        return Err(format!("{file}: unreadable argument {}", snippet(text)));
    }
    let ty = vocabulary.arg_type(file, &parts[0])?;
    let mut cardinality = Cardinality::Required;
    if let Some(card) = parts.get(1) {
        let c = squash(card);
        match c.as_str() {
            "REPEATED" | "FunctionArgumentType::REPEATED" => cardinality = Cardinality::Repeated,
            "OPTIONAL" | "FunctionArgumentType::OPTIONAL" => cardinality = Cardinality::Optional,
            _ => {
                let Some(chain) = c.strip_prefix("FunctionArgumentTypeOptions()") else {
                    return Err(format!(
                        "{file}: unreadable argument options {}",
                        snippet(&c)
                    ));
                };
                for (setter, _) in chain_calls(chain)? {
                    if setter != "set_uses_array_element_for_collation" {
                        return Err(format!("{file}: unknown argument option .{setter}"));
                    }
                }
            }
        }
    }
    Ok(ty.map(|t| (t, cardinality)))
}
