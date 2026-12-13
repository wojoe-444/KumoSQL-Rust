//! Project nonemptiness of the blocker list. A call trace and tie
//! reports are inputs. An empty projected list does not imply determinism.
use super::{check, domain, function, text, Result};
use quote::quote;
use std::fs;
use syn::{Expr, File, Item, Stmt};

fn names(file: &File, id: &str) -> Result<String> {
    let mut found = file.items.iter().filter_map(|item| match item {
        Item::Const(c) if c.ident == id => Some(c),
        _ => None,
    });
    let c = found.next().ok_or("missing volatility list")?;
    let Expr::Reference(slice) = &*c.expr else {
        return Err("expected name slice".into());
    };
    let Expr::Array(list) = &*slice.expr else {
        return Err("expected name array".into());
    };
    check(
        found.next().is_none()
            && c.attrs.iter().all(|a| a.path().is_ident("doc"))
            && slice.attrs.is_empty()
            && list.attrs.is_empty()
            && slice.mutability.is_none()
            && text(&c.ty) == text(quote!(&[&str])),
        id,
    )?;
    let mut words = Vec::new();
    for e in &list.elems {
        let word: syn::LitStr = syn::parse2(quote!(#e))?;
        let name = word.value();
        check(
            name.bytes()
                .all(|b| b.is_ascii_uppercase() || matches!(b, b'_' | b'.')),
            id,
        )?;
        words.push(format!("{name:?}"));
    }
    Ok(format!("[{}]", words.join(", ")))
}

fn guard(block: &syn::Block, pos: usize) -> Result<&Expr> {
    match block.stmts.get(pos) {
        Some(Stmt::Expr(Expr::If(i), _)) => Ok(&i.cond),
        _ => Err("missing volatility guard".into()),
    }
}

fn choice(expr: &Expr, expected: Expr, lean: &str) -> Result<String> {
    if text(expr) == text(&expected) {
        return Ok(lean.into());
    }
    if matches!(expected, Expr::Path(_) | Expr::Field(_)) && text(expr) == text(quote!(!#expected))
    {
        return Ok(format!("(!{lean})"));
    }
    match text(expr).as_str() {
        "true" | "false" => Ok(text(expr)),
        _ => Err("unsupported volatility test".into()),
    }
}

pub fn run() -> Result<()> {
    let file = syn::parse_file(&fs::read_to_string(
        "crates/kumosql-prover/src/volatile.rs",
    )?)?;
    let smt = syn::parse_file(&fs::read_to_string("crates/kumosql-prover/src/smt.rs")?)?;
    domain(
        &file,
        "Volatility",
        "Deterministic,StablePerQuery,PerRow,OrderDependent,Approximate,Routine",
    )?;
    let base = function(
        &file,
        "",
        "base_name",
        &text(quote!(fn base_name(upper: &str) -> &str)),
    )?;

    let expected: syn::Block = syn::parse_quote!({ upper.strip_prefix("SAFE.").unwrap_or(upper) });
    check(text(&base) == text(expected), "base")?;
    let classify = function(
        &file,
        "",
        "classify",
        &text(quote!(fn classify(upper: &str) -> Volatility)),
    )?;

    let expected: syn::Block = syn::parse_quote!({
        let name = base_name(upper);
        if PER_ROW.contains(&name) {
            Volatility::PerRow
        } else if STABLE.contains(&name) {
            Volatility::StablePerQuery
        } else if ORDER_DEPENDENT.contains(&name) {
            Volatility::OrderDependent
        } else if APPROXIMATE.contains(&name)
            || name.starts_with("APPROX_")
            || name.starts_with("HLL_COUNT.")
        {
            Volatility::Approximate
        } else if AGGREGATES.contains(&name) || DETERMINISTIC_BUILTINS.contains(&name) {
            Volatility::Deterministic
        } else {
            Volatility::Routine
        }
    });
    check(text(&classify) == text(expected), "classify")?;
    let hard = function(
        &file,
        "Nondeterminism",
        "hard_blocking",
        &text(quote!(fn hard_blocking(&self) -> Vec<String>)),
    )?;
    let samples = guard(&hard, 3)?;
    let expected: syn::Block = syn::parse_quote!({
        let mut out = Vec::new();
        out.extend(self.per_row.iter().map(|s| format!("volatile call {s}")));
        out.extend(
            self.approximate
                .iter()
                .map(|s| format!("approximate aggregate {s}")),
        );
        if #samples {
            out.push("TABLESAMPLE picks random rows".to_string());
        }
        out
    });
    check(text(&hard) == text(expected), "hard")?;
    let ties = function(
        &file,
        "Nondeterminism",
        "tie_dependent",
        &text(quote!(fn tie_dependent(&self) -> Vec<String>)),
    )?;

    let expected: syn::Block = syn::parse_quote!({
        self.order_dependent
            .iter()
            .map(|s| format!("order-dependent aggregate {s}"))
            .collect()
    });
    check(text(&ties) == text(expected), "ties")?;
    let scan = function(
        &file,
        "",
        "scan_query",
        &text(quote!(fn scan_query(query: &Query) -> Nondeterminism)),
    )?;

    let expected: syn::Block = syn::parse_quote!({
        let mut found = Nondeterminism::default();
        walk_query(query, &mut Scanner { found: &mut found });
        found.inner_limits = count_inner_limits(query, true);
        found
    });
    check(text(&scan) == text(expected), "scan")?;

    let mut visitors = file.items.iter().filter_map(|item| match item {
        Item::Impl(i) if text(&i.self_ty) == text(quote!(Scanner<'_>)) => Some(i),
        _ => None,
    });
    let visitor = visitors.next().ok_or("missing Scanner")?;
    let expected: syn::ItemImpl = syn::parse_quote!(impl Visitor for Scanner<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            let Expr::Function(f) = expr else { return };
            let name = f.upper_name();
            let text = kumosql_sql::expr_to_sql(expr);
            if f.over.is_some() {
                let base = base_name(&name);
                if POSITIONAL_WINDOWS.contains(&base) {
                    self.found.positional_windows.push(text);
                    return;
                }
                if let Some(WindowType::Spec(spec)) = &f.over {
                    if spec
                        .frame
                        .as_ref()
                        .is_some_and(|frame| frame.units == FrameUnits::Rows)
                        && !spec.order_by.is_empty()
                    {
                        self.found.row_frames.push(text);
                        return;
                    }
                }
                if matches!(f.over, Some(WindowType::Named(_))) {
                    self.found.positional_windows.push(text);
                    return;
                }
            }
            match classify(&name) {
                Volatility::PerRow => self.found.per_row.push(text),
                Volatility::StablePerQuery => self.found.stable.push(text),
                Volatility::OrderDependent => {
                    if !order_decides(f) {
                        self.found.order_dependent.push(text)
                    }
                }
                Volatility::Approximate => self.found.approximate.push(text),
                Volatility::Routine => self.found.routines.push(name),
                Volatility::Deterministic => {}
            }
        }
        fn visit_table_factor(&mut self, factor: &TableFactor) {
            if let TableFactor::Table {
                sample: Some(_), ..
            }
            | TableFactor::Derived {
                sample: Some(_), ..
            } = factor
            {
                self.found.sampling = true;
            }
        }
        fn visit_query(&mut self, query: &Query) {
            for pipe in &query.pipes {
                if matches!(pipe, PipeOperator::TableSample(_)) {
                    self.found.sampling = true;
                }
            }
        }
    });
    check(
        visitors.next().is_none() && text(visitor) == text(expected),
        "volatility visitor",
    )?;
    let gate = function(
        &smt,
        "",
        "nondeterminism_with_keys",
        &text(quote!(fn nondeterminism_with_keys(
            q: &Query,
            schema: Option<&ProverSchema>,
            same_tie_breaking: bool,
            keys: &[crate::tie_determinism::SqlxKey],
        ) -> (Vec<String>, Vec<String>))),
    )?;
    let arrays = guard(&gate, 6)?;
    let limits = guard(&gate, 9)?;
    let windows = guard(&gate, 10)?;
    let unordered = guard(&gate, 11)?;
    let same = guard(&gate, 12)?;
    let expected: syn::Block = syn::parse_quote!({
        let scan = crate::volatile::scan_query(q);
        let mut blocking = scan.hard_blocking();
        let mut ties = scan.tie_dependent();
        let mut assumptions = Vec::new();
        let mut arrays = ArrayUse::default();
        walk_query(q, &mut arrays);
        if #arrays {
            let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
            let report = crate::tie_determinism::check_query_ties_with(q, &facts);
            if report.unsupported.is_some() {
                blocking.push("UNNEST over an array whose ordering could not be checked".into());
            }
            for finding in report.findings {
                if finding.kind == crate::tie_determinism::TieKind::Array {
                    ties.push(format!("tie-dependent array order: {}", finding.detail));
                }
            }
            assumptions.extend(report.judged_assuming);
        }
        if !scan.stable.is_empty() {
            assumptions.push(
                "CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries (evaluated at the same time)"
                    .to_string(),
            );
        }
        if !scan.routines.is_empty() {
            assumptions.push(ROUTINE_ASSUMPTION.to_string());
        }
        if #limits {
            let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
            let report = crate::tie_determinism::check_query_ties_with(q, &facts);
            let tied = report
                .findings
                .iter()
                .any(|f| f.kind == crate::tie_determinism::TieKind::Limit);
            if report.unsupported.is_some() {
                blocking
                    .push("LIMIT inside a subquery can select different rows on each run".to_string());
            } else if tied {
                ties.push("LIMIT inside a subquery can select different rows on each run".to_string());
            } else {
                assumptions.extend(report.judged_assuming);
            }
        }
        if #windows {
            let facts = schema.map(ProverSchema::tie_facts).unwrap_or_default();
            let report = crate::tie_determinism::check_query_ties_with_keys(q, &facts, keys);
            for f in report
                .findings
                .iter()
                .filter(|f| f.kind == crate::tie_determinism::TieKind::Window)
            {
                ties.push(format!("tie-dependent window: {}", f.detail));
            }
            if report.unsupported.is_some() {
                blocking.push("window calls the tie analysis could not read".to_string());
            }
            for j in report.judged_assuming {
                assumptions.push(j);
            }
        }
        if #unordered {
            blocking.push("LIMIT without ORDER BY can return different rows on each run".to_string());
        }
        if #same {
            assumptions.extend(
                ties.iter()
                    .map(|site| format!("{SAME_TIE_BREAKING_ASSUMPTION}: {site}")),
            );
        } else {
            blocking.extend(ties);
        }
        (blocking, assumptions)
    });
    check(text(&gate) == text(expected), "gate")?;

    println!(
        r#"import VolatilityInput

/- Projected from volatile.rs and smt.rs by --volatility. -/
namespace VolatilityGate

def perRow : List String := {per}
def stable : List String := {stable}
def ordered : List String := {ordered}
def approximate : List String := {approx}
def positional : List String := {pos}

def base (name : String) := if "SAFE.".toList.isPrefixOf name.toList then String.mk (name.toList.drop 5) else name

def byWindow (c : Call) :=
  c.over && (positional.contains (base c.name) || c.orderedRows || c.named)

def hardCall (c : Call) :=
  let n := base c.name
  if byWindow c then false
  else if perRow.contains n then true
  else if stable.contains n || ordered.contains n then false
  else approximate.contains n || "APPROX_".toList.isPrefixOf n.toList || "HLL_COUNT.".toList.isPrefixOf n.toList

def tieCall (c : Call) :=
  let n := base c.name
  !byWindow c && !perRow.contains n && !stable.contains n && ordered.contains n && !c.decided

def hard (e : Trace) :=
  let sampling := e.samples.any (fun s => s != .absent)
  e.calls.any hardCall || {samples}

def blocked (e : Trace) (same : Bool) :=
  let arrays := {arrays}
  let limits := {limits}
  let windows := {windows}
  let ties := e.calls.any tieCall || (arrays && e.arrayTie) ||
    (limits && !e.unsupported && e.limitTie) || (windows && e.windowTie)
  hard e || (arrays && e.unsupported) || (limits && e.unsupported) ||
    (windows && e.windowUnsupported) || {unordered} || (!{same} && ties)

end VolatilityGate"#,
        per = names(&file, "PER_ROW")?,
        stable = names(&file, "STABLE")?,
        ordered = names(&file, "ORDER_DEPENDENT")?,
        approx = names(&file, "APPROXIMATE")?,
        pos = names(&file, "POSITIONAL_WINDOWS")?,
        samples = choice(samples, syn::parse_quote!(self.sampling), "sampling")?,
        arrays = choice(
            arrays,
            syn::parse_quote!(arrays.expansion && arrays.constructed),
            "(e.expansion && e.constructed)"
        )?,
        limits = choice(
            limits,
            syn::parse_quote!(scan.inner_limits > 0),
            "(e.innerLimits > 0)"
        )?,
        windows = choice(
            windows,
            syn::parse_quote!(!scan.positional_windows.is_empty() || !scan.row_frames.is_empty()),
            "(e.calls.any byWindow)"
        )?,
        unordered = choice(
            unordered,
            syn::parse_quote!(q.limit.is_some() && q.order_by.is_empty()),
            "(e.limit && !e.ordered)"
        )?,
        same = choice(same, syn::parse_quote!(same_tie_breaking), "same")?
    );
    Ok(())
}
