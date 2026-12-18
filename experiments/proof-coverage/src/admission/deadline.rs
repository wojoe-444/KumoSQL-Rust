//! Project thread-local time observations and all native SMT settlement exits,
//! and the settling wrapper of every external backend (SQLSolver, Z3) in
//! sqlsolver.rs. Success candidates stand for the inner proof, never for the
//! clock decision.
use super::{check, domain, function, slot, text, Result};
use quote::{quote, ToTokens};
use std::{fs, path::Path};
use syn::visit::{self, Visit};
use syn::{Block, Expr, Item, Pat, Stmt};

pub fn run() -> Result<()> {
    let deadline = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/deadline.rs",
    )?)?;
    let smt = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/smt.rs")?)?;
    let backends = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/sqlsolver.rs",
    )?)?;
    confined(&deadline)?;
    producers(&smt, &["dynamic_identity_within", "prove_queries_within"])?;
    // SQLSolver's EQ is produced only by run_sqlsolver, reached only through backend_within
    producers(&backends, &["backend_within", "run_sqlsolver"])?;
    guards()?;
    domain(
        &smt,
        "SmtStatus",
        "Proven,ProvenConditionally,NotEquivalent,Unknown",
    )?;

    let mut constants = deadline.items.iter().filter_map(|item| match item {
        Item::Const(c) if c.ident == "CHECK_EVERY" => Some(c),
        _ => None,
    });
    let constant = constants.next().ok_or("missing CHECK_EVERY")?;
    check(
        constant.attrs.iter().all(|a| a.path().is_ident("doc")) && text(&constant.ty) == "u32",
        "tick constant",
    )?;
    let interval = match text(&constant.expr).as_str() {
        "32" => 32,
        "31" => 31,
        _ => return Err("unsupported CHECK_EVERY".into()),
    };
    check(constants.next().is_none(), "CHECK_EVERY")?;
    let storage = deadline
        .items
        .iter()
        .filter(|item| matches!(item, Item::Macro(m) if m.mac.path.is_ident("thread_local")))
        .map(text)
        .collect::<Vec<_>>();
    let expected: Item = syn::parse_quote! {
        thread_local! {
            static LIMIT: Cell<Option<Instant>> = const { Cell::new(None) };
            static HIT: Cell<bool> = const { Cell::new(false) };
            static TICKS: Cell<u32> = const { Cell::new(0) };
        }
    };
    check(storage == [text(expected)], "deadline storage")?;

    let signature: syn::Signature = syn::parse_quote!(fn scope(timeout: Option<Duration>) -> Scope);
    let actual = function(&deadline, "", "scope", &text(signature))?;
    let (minimum_src, minimum) = slot(&actual, quote!(a.min(b)), quote!(a.max(b)), "min", "max");
    let (install_src, install) = slot(
        &actual,
        quote!(Instant::now() >= limit),
        quote!(Instant::now() > limit),
        ">=",
        ">",
    );
    let expected: Block = syn::parse_quote!({
        let previous = LIMIT.get();
        let previous_hit = HIT.get();
        let Some(timeout) = timeout else {
            return Scope {
                installed: false,
                previous,
                previous_hit,
                _thread_bound: PhantomData,
            };
        };
        let own = Instant::now().checked_add(timeout);
        let merged = match (previous, own) {
            (Some(a), Some(b)) => Some(#minimum_src),
            (a, b) => a.or(b),
        };
        LIMIT.set(merged);
        if matches!(merged, Some(limit) if #install_src) {
            HIT.set(true);
        }
        Scope {
            installed: true,
            previous,
            previous_hit,
            _thread_bound: PhantomData,
        }
    });
    check(text(&actual) == text(expected), "deadline scope")?;

    let drops = deadline
        .items
        .iter()
        .filter(|item| {
            matches!(item, Item::Impl(i) if text(&i.self_ty) == "Scope" && i.trait_.is_some())
        })
        .collect::<Vec<_>>();
    let [actual] = drops.as_slice() else {
        return Err("missing or ambiguous Scope drop".into());
    };
    let actual: Block = syn::parse_quote!({#actual});
    let (restore_src, restore) = slot(
        &actual,
        quote!(HIT.set(self.previous_hit);),
        quote!(HIT.set(false);),
        "saved.hit",
        "false",
    );
    let expected: Block = syn::parse_quote!({
        impl Drop for Scope {
            fn drop(&mut self) {
                if !self.installed {
                    return;
                }
                LIMIT.set(self.previous);
                #restore_src
            }
        }
    });
    check(text(&actual) == text(expected), "deadline drop")?;

    let signature: syn::Signature = syn::parse_quote!(fn expired() -> bool);
    let actual = function(&deadline, "", "expired", &text(signature))?;
    let (boundary_src, boundary) = slot(
        &actual,
        quote!(Instant::now() >= limit),
        quote!(Instant::now() > limit),
        ">=",
        ">",
    );
    let expected: Block = syn::parse_quote!({
        if HIT.get() {
            return true;
        }
        match LIMIT.get() {
            Some(limit) if #boundary_src => {
                HIT.set(true);
                true
            }
            _ => false,
        }
    });
    check(text(&actual) == text(expected), "deadline expired")?;

    let signature: syn::Signature = syn::parse_quote!(fn tick() -> bool);
    let actual = function(&deadline, "", "tick", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        if LIMIT.get().is_none() {
            return false;
        }
        if HIT.get() {
            return true;
        }
        let n = TICKS.get().wrapping_add(1);
        TICKS.set(n);
        n.is_multiple_of(CHECK_EVERY) && expired()
    });
    check(text(&actual) == text(expected), "deadline tick")?;

    let signature: syn::Signature = syn::parse_quote!(fn hit() -> bool);
    let actual = function(&deadline, "", "hit", &text(signature))?;
    let expected: Block = syn::parse_quote!({ HIT.get() });
    check(text(&actual) == text(expected), "deadline hit")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn settle_deadline(
            mut result: SmtEquivalenceResult,
            opts: &SmtOptions,
        ) -> SmtEquivalenceResult
    );
    let actual = function(&smt, "", "settle_deadline", &text(signature))?;
    let (live_src, live) = slot(
        &actual,
        quote!(!crate::deadline::expired()),
        quote!(crate::deadline::expired() == true),
        "!expired s now",
        "expired s now",
    );
    let (except_status_src, except_status) = slot(
        &actual,
        quote!(result.status == SmtStatus::NotEquivalent),
        quote!(result.status == SmtStatus::Proven),
        ".different",
        ".proven",
    );
    let (assumptions_src, assumptions) = slot(
        &actual,
        quote!(result.assumptions.clear();),
        quote!(result.assumptions.shrink_to_fit();),
        "[]",
        "v.assumptions",
    );
    let (timeout_src, timeout) = slot(
        &actual,
        quote!(result.timed_out = true;),
        quote!(result.timed_out = false;),
        "true",
        "false",
    );
    let expected: Block = syn::parse_quote!({
        if #live_src {
            return result;
        }
        if #except_status_src {
            result.conditions.clear();
            return result;
        }
        let limit = match opts.timeout {
            Some(t) => format!("the {} ms time limit", t.as_millis()),
            None => "the time limit".to_string(),
        };
        if result.status != SmtStatus::Unknown {
            result.diagnostics.push(format!(
                "a {} result was reached after {limit} had passed in some step, and is not reported",
                match result.status {
                    SmtStatus::Proven => "proven",
                    SmtStatus::ProvenConditionally => "conditionally proven",
                    _ => "decided",
                }
            ));
        } else if !result.reason.is_empty() {
            let last = format!("last reason before the limit: {}", result.reason);
            result.diagnostics.push(last);
        }
        result.status = SmtStatus::Unknown;
        result.reason = format!(
            "{}{limit} was reached before the pair was proven or refuted",
            crate::deadline::TIMED_OUT_PREFIX
        );
        result.method = None;
        result.counterexample = None;
        #assumptions_src
        result.conditions.clear();
        #timeout_src
        result
    });
    check(text(&actual) == text(expected), "deadline settle_deadline")?;

    let signature: syn::Signature =
        syn::parse_quote!(fn unknown(reason: impl Into<String>) -> Self);
    let actual = function(&smt, "SmtEquivalenceResult", "unknown", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        SmtEquivalenceResult {
            status: SmtStatus::Unknown,
            reason: reason.into(),
            method: None,
            counterexample: None,
            assumptions: Vec::new(),
            conditions: Vec::new(),
            diagnostics: Vec::new(),
            normalized_left: None,
            normalized_right: None,
            timed_out: false,
            unsupported: false,
        }
    });
    check(text(&actual) == text(expected), "deadline unknown")?;

    let signature: syn::Signature = syn::parse_quote!(fn proven(&self) -> bool);
    let actual = function(&smt, "SmtEquivalenceResult", "proven", &text(signature))?;
    let expected: Block = syn::parse_quote!({ self.status == SmtStatus::Proven });
    check(text(&actual) == text(expected), "deadline proven")?;

    let signature: syn::Signature = syn::parse_quote!(fn dynamic_identity(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult);
    let actual = function(&smt, "", "dynamic_identity", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let _limit = crate::deadline::scope(opts.timeout);
        let result = if crate::deadline::expired() {
            SmtEquivalenceResult::unknown("")
        } else {
            dynamic_identity_within(l, r, opts)
        };
        settle_deadline(result, opts)
    });
    check(text(&actual) == text(expected), "deadline dynamic_identity")?;

    let signature: syn::Signature = syn::parse_quote!(
        fn prove_with_parser(
            left: &str,
            right: &str,
            opts: &SmtOptions,
            parse: fn(&str) -> kumosql_sql::Result<Query>,
        ) -> SmtEquivalenceResult
    );
    let actual = function(&smt, "", "prove_with_parser", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        let _limit = crate::deadline::scope(opts.timeout);
        let parse_side = |sql: &str, side| {
            if crate::deadline::expired() {
                return Err(String::new());
            }
            parse(sql).map_err(|e| format!("the {side} query does not parse: {e}"))
        };
        let result = match crate::sqlx::Input::pair(left, right) {
            Err(reason) => SmtEquivalenceResult::unknown(reason),
            Ok((left, right)) => {
                let bound = opts.schema.and_then(|s| left.schema(s));
                let opts = &SmtOptions {
                    schema: bound.as_ref().or(opts.schema),
                    ..*opts
                };
                match parse_side(&left.sql, "left")
                    .and_then(|l| parse_side(&right.sql, "right").map(|r| (l, r)))
                {
                    Ok((l, r)) if left.dynamic => dynamic_identity(&l, &r, opts),
                    Ok((l, r)) => {
                        let (mut result, _) =
                            prove_queries_with_keys(&l, &r, opts, &left.output_keys());
                        left.restore_smt(&mut result);
                        result
                    }
                    Err(reason) => SmtEquivalenceResult::unknown(reason),
                }
            }
        };
        settle_deadline(result, opts)
    });
    check(
        text(&actual) == text(expected),
        "deadline prove_with_parser",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn prove_equivalent_smt(left: &str, right: &str, opts: &SmtOptions) -> SmtEquivalenceResult);
    let actual = function(&smt, "", "prove_equivalent_smt", &text(signature))?;
    let expected: Block =
        syn::parse_quote!({ prove_with_parser(left, right, opts, kumosql_sql::parse_query) });
    check(
        text(&actual) == text(expected),
        "deadline prove_equivalent_smt",
    )?;

    let signature: syn::Signature = syn::parse_quote!(
        fn prove_equivalent_smt_extended(
            left: &str,
            right: &str,
            opts: &SmtOptions,
        ) -> SmtEquivalenceResult
    );
    let actual = function(&smt, "", "prove_equivalent_smt_extended", &text(signature))?;
    let expected: Block = syn::parse_quote!({
        prove_with_parser(left, right, opts, kumosql_sql::parse_query_extended)
    });
    check(
        text(&actual) == text(expected),
        "deadline prove_equivalent_smt_extended",
    )?;

    let signature: syn::Signature = syn::parse_quote!(
        fn prove_queries_with_keys(
            l: &Query,
            r: &Query,
            opts: &SmtOptions,
            keys: &[crate::tie_determinism::SqlxKey],
        ) -> (SmtEquivalenceResult, bool)
    );
    let actual = function(&smt, "", "prove_queries_with_keys", &text(signature))?;
    let (fallback_timeout_src, fallback_timeout) = slot(
        &actual,
        quote!(!result.timed_out),
        quote!(result.timed_out == true),
        "!v.timedOut",
        "v.timedOut",
    );
    let expected: Block = syn::parse_quote!({
        let _limit = crate::deadline::scope(opts.timeout);
        if crate::deadline::expired() {
            return (
                settle_deadline(SmtEquivalenceResult::unknown(""), opts),
                false,
            );
        }
        let forms = match checked_forms(l, r, opts, true, keys) {
            Ok(forms) => forms,
            Err(result) => return (settle_deadline(*result, opts), false),
        };
        let relies_on_output = keys
            .iter()
            .any(|k| forms.assumptions.contains(&k.premise()));
        let opts = &SmtOptions {
            counterexamples: opts.counterexamples && !relies_on_output,
            ..*opts
        };
        let structural_only = forms.structural_only;
        let rewritten = forms.fd.is_some();
        let result = settle_deadline(prove_queries_within(l, r, opts, forms), opts);
        let allow_fallback = !structural_only
            && !relies_on_output
            && #fallback_timeout_src
            && matches!(
                result.status,
                SmtStatus::Unknown | SmtStatus::ProvenConditionally
            );
        (
            result,
            allow_fallback && (!rewritten || check_inputs(l, r, opts).is_ok()),
        )
    });
    check(
        text(&actual) == text(expected),
        "deadline prove_queries_with_keys",
    )?;

    let signature: syn::Signature = syn::parse_quote!(
        fn prove_queries_for_fallback(
            l: &Query,
            r: &Query,
            opts: &SmtOptions,
        ) -> (SmtEquivalenceResult, bool)
    );
    let actual = function(&smt, "", "prove_queries_for_fallback", &text(signature))?;
    let expected: Block = syn::parse_quote!({ prove_queries_with_keys(l, r, opts, &[]) });
    check(
        text(&actual) == text(expected),
        "deadline prove_queries_for_fallback",
    )?;

    let signature: syn::Signature = syn::parse_quote!(fn prove_queries(l: &Query, r: &Query, opts: &SmtOptions) -> SmtEquivalenceResult);
    let actual = function(&smt, "", "prove_queries", &text(signature))?;
    let expected: Block = syn::parse_quote!({ prove_queries_for_fallback(l, r, opts).0 });
    check(text(&actual) == text(expected), "deadline prove_queries")?;

    // The external backends settle as dynamic_identity does: ProverTime.identity.
    let signature: syn::Signature = syn::parse_quote!(
        fn prove_equivalent_with_backend(
            left_sql: &str,
            right_sql: &str,
            schema: Option<&SqlSolverSchema>,
            backend: Backend,
            timeout: Duration,
            runner: &dyn SqlSolverRunner,
            runtime: Option<&SqlSolverRuntime>,
        ) -> SmtEquivalenceResult
    );
    let actual = function(
        &backends,
        "",
        "prove_equivalent_with_backend",
        &text(signature),
    )?;
    let expected: Block = syn::parse_quote!({
        let opts = SmtOptions {
            timeout: Some(timeout),
            ..SmtOptions::default()
        };
        let _limit = crate::deadline::scope(opts.timeout);
        let result = if crate::deadline::expired() {
            SmtEquivalenceResult::unknown("")
        } else {
            backend_within(
                left_sql, right_sql, schema, backend, timeout, runner, runtime,
            )
        };
        crate::smt::settle_deadline(result, &opts)
    });
    check(
        text(&actual) == text(expected),
        "deadline prove_equivalent_with_backend",
    )?;
    let signature: syn::Signature = syn::parse_quote!(
        fn prove_equivalent_sqlsolver(
            left_sql: &str,
            right_sql: &str,
            schema: &SqlSolverSchema,
            runtime: Option<&SqlSolverRuntime>,
            timeout: Duration,
            runner: &dyn SqlSolverRunner,
        ) -> SmtEquivalenceResult
    );
    let actual = function(
        &backends,
        "",
        "prove_equivalent_sqlsolver",
        &text(signature),
    )?;
    let expected: Block = syn::parse_quote!({
        prove_equivalent_with_backend(
            left_sql,
            right_sql,
            Some(schema),
            Backend::Sqlsolver,
            timeout,
            runner,
            runtime,
        )
    });
    check(
        text(&actual) == text(expected),
        "deadline prove_equivalent_sqlsolver",
    )?;

    println!(
        r#"import DeadlineInput

/- Generated with --deadline. The trace abstracts work between checks
   by direct and amortized clock polls and nested scopes on one thread. -/
namespace ProverTime

def earlier (x y : Option Nat) :=
  match x, y with
  | some a, some b => some ({minimum} a b)
  | _, _ => x.orElse fun _ => y

def own (q : Request) : Option Nat := do
  let d ← q.duration
  if q.start + d ≤ q.maximum then some (q.start + d) else none

def enter (s : Clock) (q : Request) : Clock :=
  if q.duration.isNone then s else
  let limit := earlier s.limit (own q)
  let late := limit.any (fun d => decide (q.installedAt {install} d))
  ⟨limit,s.hit || late,s.ticks⟩

def leave (saved current : Clock) (q : Request) : Clock :=
  if q.duration.isNone then current else
  ⟨saved.limit,{restore},current.ticks⟩

def expired (s : Clock) (now : Nat) :=
  if s.hit then true else
  match s.limit with
  | some d => decide (now {boundary} d)
  | none => false

def readClock (s : Clock) (now : Nat) : Clock := ⟨s.limit,expired s now,s.ticks⟩

def tick (s : Clock) (now : Nat) : Clock × Bool :=
  if s.limit.isNone then (s,false)
  else if s.hit then (s,true)
  else
    let n := (s.ticks + 1) % (2^32)
    let next : Clock := ⟨s.limit,s.hit,n⟩
    if n % {interval} == 0 then (readClock next now,expired next now) else (next,false)

mutual
def poll (s : Clock) : Poll → Clock
  | .direct now => readClock s now
  | .step now => (tick s now).1
  | .nested q inner => leave s (polls (enter s q) inner) q

def polls (s : Clock) : List Poll → Clock
  | [] => s
  | p :: ps => polls (poll s p) ps
end

def settle (s : Clock) (now : Nat) (v : Verdict) : Verdict :=
  if {live} then v
  else if v.status == {except_status} then ⟨v.status,v.method,v.witness,v.assumptions,[],v.timedOut⟩
  else ⟨.unknown,none,none,{assumptions},[],{timeout}⟩

def proven (v : Verdict) : Bool := v.status == .proven

def fallback (g : Gates) (v : Verdict) : Bool :=
  !g.structuralOnly && !g.reliesOnOutput && {fallback_timeout} &&
  (v.status == .unknown || v.status == .conditional) &&
  (!g.rewritten || g.originalsAccepted)

/-- candidate is the outcome of the selected parse, dynamic, or
    restored parsed path before the outer settlement. -/
def parser (s : Clock) (q : Request) (work : List Poll) (now : Nat) (candidate : Verdict) :=
  settle (polls (enter s q) work) now candidate

/-- Dynamic identity and parsed attempts both read the clock before
    starting. The early return settles an unknown result. -/
def identity (s : Clock) (q : Request) (first : Nat) (work : List Poll)
    (now : Nat) (candidate : Verdict) :=
  let start := readClock (enter s q) first
  let result := if start.hit then ({{}} : Verdict) else candidate
  let finish := if start.hit then start else polls start work
  settle finish now result

def parsed (s : Clock) (q : Request) (first : Nat) (work : List Poll) (now : Nat)
    (candidate : Verdict) (forms : Option Gates) : Verdict × Bool :=
  let start := readClock (enter s q) first
  if start.hit then (settle start now {{}},false)
  else
    let finish := polls start work
    match forms with
    | none => (settle finish now candidate,false)
    | some g =>
      let v := settle finish now candidate
      (v,fallback g v)

end ProverTime"#
    );
    Ok(())
}

fn is_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test") || (a.path().is_ident("cfg") && text(&a.meta).contains("test"))
    })
}

fn mentions(item: impl ToTokens, names: &[&str]) -> bool {
    fn walk(tokens: proc_macro2::TokenStream, names: &[&str]) -> bool {
        tokens.into_iter().any(|t| match t {
            proc_macro2::TokenTree::Ident(i) => names.contains(&i.to_string().as_str()),
            proc_macro2::TokenTree::Group(g) => walk(g.stream(), names),
            _ => false,
        })
    }
    walk(item.into_token_stream(), names)
}

/// The three thread-local cells change only in the translated items, so a
/// trace of direct reads, amortized reads and nested scopes is complete.
fn confined(deadline: &syn::File) -> Result<()> {
    const CELLS: [&str; 3] = ["LIMIT", "HIT", "TICKS"];
    let mut functions = vec![];
    for item in &deadline.items {
        let translated = match item {
            Item::Fn(f) if !is_test(&f.attrs) => {
                functions.push(f.sig.ident.to_string());
                ["scope", "expired", "tick", "hit"].contains(&f.sig.ident.to_string().as_str())
            }
            Item::Impl(i) if text(&i.self_ty) == "Scope" && i.trait_.is_some() => true,
            Item::Macro(m) if m.mac.path.is_ident("thread_local") => true,
            Item::Mod(m) if is_test(&m.attrs) => continue,
            _ => false,
        };
        check(
            translated || !mentions(item, &CELLS),
            "deadline storage access",
        )?;
        // a guard built elsewhere would restore an arbitrary bound on drop
        let guard = match item {
            Item::Fn(f) => f.sig.ident == "scope",
            Item::Impl(i) => text(&i.self_ty) == "Scope" && i.trait_.is_some(),
            Item::Struct(s) => s.ident == "Scope",
            _ => false,
        };
        check(
            guard || !mentions(item, &["Scope"]),
            "deadline guard constructor",
        )?;
    }
    let expected: syn::Fields = syn::Fields::Named(syn::parse_quote!({
        installed: bool,
        previous: Option<Instant>,
        previous_hit: bool,
        _thread_bound: PhantomData<*const ()>,
    }));
    let structs = deadline
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) if s.ident == "Scope" => Some(s),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [guard] = structs.as_slice() else {
        return Err("missing or ambiguous Scope".into());
    };
    check(
        guard
            .attrs
            .iter()
            .all(|a| a.path().is_ident("doc") || a.path().is_ident("must_use"))
            && guard.generics.params.is_empty()
            && text(&guard.fields) == text(&expected),
        "deadline guard type",
    )?;
    functions.sort();
    check(
        functions
            == [
                "expired",
                "hit",
                "is_timeout_reason",
                "parse_timeout_ms",
                "scope",
                "tick",
            ],
        "deadline functions",
    )
}

/// Each private success producer has exactly one use, inside its settling wrapper.
fn producers(smt: &syn::File, names: &[&str]) -> Result<()> {
    struct Uses<'a>(&'a str, usize);
    impl<'ast> Visit<'ast> for Uses<'_> {
        fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
            if !is_test(&m.attrs) {
                visit::visit_item_mod(self, m);
            }
        }
        fn visit_ident(&mut self, i: &'ast proc_macro2::Ident) {
            self.1 += usize::from(i == self.0);
        }
    }
    fn count(tokens: proc_macro2::TokenStream, name: &str) -> usize {
        tokens
            .into_iter()
            .map(|t| match t {
                proc_macro2::TokenTree::Ident(i) => usize::from(i == name),
                proc_macro2::TokenTree::Group(g) => count(g.stream(), name),
                _ => 0,
            })
            .sum()
    }
    // a child module in another file could call a private producer unseen
    check(
        smt.items
            .iter()
            .all(|item| !matches!(item, Item::Mod(m) if m.content.is_none() && !is_test(&m.attrs))),
        "deadline producer modules",
    )?;
    for &name in names {
        let private = smt.items.iter().filter(|item| {
            matches!(item, Item::Fn(f) if f.sig.ident == name
                && matches!(f.vis, syn::Visibility::Inherited))
        });
        check(private.count() == 1, "deadline producer visibility")?;
        let mut uses = Uses(name, 0);
        uses.visit_file(smt);
        // macro bodies are token streams that the visitor does not enter
        let tokens: usize = smt
            .items
            .iter()
            .filter(|item| !matches!(item, Item::Mod(m) if is_test(&m.attrs)))
            .map(|item| count(item.to_token_stream(), name))
            .sum();
        // the definition and one call
        check(uses.1 == 2 && tokens == 2, "deadline producer calls")?;
    }
    Ok(())
}

/// Every production guard is a named local of a synchronous block that is
/// never mentioned again, so Rust drops guards in reverse order of creation.
fn guards() -> Result<()> {
    #[derive(Default)]
    struct Guards {
        paths: usize,
        locals: usize,
        asynchronous: usize,
        error: Option<String>,
    }
    fn is_scope(path: &syn::Path) -> bool {
        let names: Vec<_> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        names.ends_with(&["deadline".into(), "scope".into()])
    }
    impl<'ast> Visit<'ast> for Guards {
        fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
            if !is_test(&m.attrs) && m.attrs.iter().any(|a| a.path().is_ident("path")) {
                // a module file outside the scanned source trees
                self.error = Some("deadline module path".into());
            }
            if !is_test(&m.attrs) {
                visit::visit_item_mod(self, m);
            }
        }
        fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
            if is_test(&f.attrs) {
                return;
            }
            let a = usize::from(f.sig.asyncness.is_some());
            self.asynchronous += a;
            visit::visit_item_fn(self, f);
            self.asynchronous -= a;
        }
        fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
            let a = usize::from(f.sig.asyncness.is_some());
            self.asynchronous += a;
            visit::visit_impl_item_fn(self, f);
            self.asynchronous -= a;
        }
        fn visit_expr_async(&mut self, e: &'ast syn::ExprAsync) {
            self.asynchronous += 1;
            visit::visit_expr_async(self, e);
            self.asynchronous -= 1;
        }
        fn visit_expr_closure(&mut self, e: &'ast syn::ExprClosure) {
            let a = usize::from(e.asyncness.is_some());
            self.asynchronous += a;
            visit::visit_expr_closure(self, e);
            self.asynchronous -= a;
        }
        fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
            let t = text(u);
            if t.contains("deadline")
                && (t.contains("scope") || t.contains('*') || t.contains(" as "))
            {
                self.error = Some("deadline scope import".into());
            }
        }
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            if m.path.is_ident("include")
                || (mentions(&m.tokens, &["deadline"]) && mentions(&m.tokens, &["scope"]))
            {
                self.error = Some("deadline guard in macro".into());
            }
            visit::visit_macro(self, m);
        }
        fn visit_path(&mut self, p: &'ast syn::Path) {
            self.paths += usize::from(is_scope(p));
            visit::visit_path(self, p);
        }
        fn visit_block(&mut self, b: &'ast Block) {
            for (i, stmt) in b.stmts.iter().enumerate() {
                let Stmt::Local(local) = stmt else { continue };
                let Some(init) = &local.init else { continue };
                let Expr::Call(call) = &*init.expr else {
                    continue;
                };
                let Expr::Path(func) = &*call.func else {
                    continue;
                };
                if !is_scope(&func.path) {
                    continue;
                }
                let named = match &local.pat {
                    Pat::Ident(p) => (p.by_ref.is_none()
                        && p.mutability.is_none()
                        && p.subpat.is_none()
                        && p.ident.to_string().len() > 1)
                        .then(|| p.ident.to_string()),
                    _ => None,
                };
                let Some(name) = named else {
                    self.error = Some("deadline guard pattern".into());
                    continue;
                };
                if init.diverge.is_some()
                    || self.asynchronous > 0
                    || b.stmts[i + 1..].iter().any(|s| mentions(s, &[&name]))
                {
                    self.error = Some("deadline guard use".into());
                }
                self.locals += 1;
            }
            visit::visit_block(self, b);
        }
    }
    let mut found = Guards::default();
    let mut files = vec![];
    for root in ["crates", "bindings"] {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries {
            collect(&entry?.path().join("src"), &mut files)?;
        }
    }
    for file in &files {
        found.visit_file(&syn::parse_file(&fs::read_to_string(file)?)?);
    }
    check(found.error.is_none(), found.error.as_deref().unwrap_or(""))?;
    // the three settling wrappers in smt.rs and the backend wrapper at least
    check(
        found.locals >= 4 && found.paths == found.locals,
        "deadline guards",
    )
}

fn collect(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            collect(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}
