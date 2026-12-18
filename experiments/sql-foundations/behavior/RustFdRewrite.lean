import RustVerdict

/- Generated with --fd-rewrite from crates/kumosql-prover/src/fd_rewrite.rs. Do not edit. -/
namespace RustFdRewrite
open PredicateVerdict

/-- `KeyComparison` of a column: the premise to record, or none. -/
inductive Comparison
  | exact (premise : String)
  | assumed (premise : String)
  | inexact
  deriving DecidableEq

/-- `Env::exact_comparison`: the premises under which every element groups by
    value, or none. -/
def exactComparison (cmp : String → Comparison) : List String → Option (List String)
  | [] => some []
  | e :: es =>
    match cmp e with
    | .exact p => (exactComparison cmp es).map (p :: ·)
    | .assumed p => (exactComparison cmp es).map (p :: ·)
    | .inexact => none

/-- `Representative`. -/
inductive Mode
  | auto
  | max
  | anyValue
  deriving DecidableEq

/-- `ORDERABLE`. -/
def orderable : List String :=
  ["INT64", "NUMERIC", "BIGNUMERIC", "STRING", "BOOL", "DATE", "TIMESTAMP", "DATETIME", "TIME", "BYTES"]

/-- `Ctx::representative`: the aggregate that reads a dependent of
    comparison `c` and declared base type `ty` from its group, or none. -/
def representative (mode : Mode) (c : Comparison) (ty : Option String) : Option String :=
  if c = .inexact then none else
  let ordered := ty.any orderable.contains
  if mode == .anyValue then some "ANY_VALUE" else
  if mode == .auto && ordered then some "MAX" else
  if mode == .auto then some "ANY_VALUE" else
  if mode == .max && ordered then some "MAX" else
  if mode == .max && ty.isSome then none else
  if mode == .max && ty.isNone then some "MAX" else
  none

/-- A drop loop: the kept item indices, the dropped ones with the premises
    explained for each, and whether it stopped. -/
structure Drop where
  kept : List Nat
  dropped : List (Nat × List String)
  stopped : Bool

def start (n : Nat) : Drop := ⟨List.range n, [], false⟩

/-- The loop body of `group_by`: `cl xs e` is `env.fds.closure(xs).contains(e)`,
    `explain xs goals` its `explain(goals)`. -/
def groupStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    if (d.kept.length == 1) then { d with stopped := true } else
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if (cl rest el) then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- The loop body of `distinct`, over elements that are all present. -/
def distinctStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    if (d.kept.length == 1) then { d with stopped := true } else
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if (cl rest el) then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- The loop body of `partition_by`, which has no stop. -/
def partitionStep (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (d : Drop) (i : Nat) : Drop :=
  if d.stopped then d else
  match elems.getD i none with
  | none => d
  | some el =>
    let rest := (d.kept.filter (· != i)).filterMap (elems.getD · none)
    if (cl rest el) then ⟨d.kept.filter (· != i), d.dropped ++ [(i, explain rest [el])], false⟩ else d

/-- Indices from last to first, as `(0..n).rev()`. -/
def loop (step : Drop → Nat → Drop) (n : Nat) : Drop :=
  (List.range n).reverse.foldl step (start n)

/-- What the passes read of a select's shape. -/
structure Shape where
  distinct : Bool
  grouped : Bool
  having : Bool
  qualify : Bool
  aggregates : Bool
  windows : Bool

/-- A rewrite of a select's grouping: kept and dropped item indices, the
    dependents read through an aggregate, and the recorded premises. -/
structure Plan where
  kept : List Nat
  dropped : List Nat
  targets : List (String × String)
  premises : List String

/-- The stand-ins of `group_by` and `distinct`: each dropped element not named
    by a kept item (when `skip`), once, with its representative. -/
def collect (rep : String → Option String) (skip : Bool) (determinant : List String)
    (elems : List (Option String)) : List (String × String) → List (Nat × List String) →
    Option (List (String × String))
  | acc, [] => some acc
  | acc, (i, _) :: rest =>
    let el := (elems.getD i none).getD ""
    if skip && (determinant.contains el || acc.any (·.1 == el)) then
      collect rep skip determinant elems acc rest
    else
      match rep el with
      | some agg => collect rep skip determinant elems (acc ++ [(el, agg)]) rest
      | none => none

/-- `Ctx::group_by`. `elems` are the GROUP BY items as `fd::grouping_expr`
    resolves them, each a column element or none; `blocked` is
    `grouping_blocker`, `allows` the ORDER BY and ordinal checks. -/
def groupBy (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (rep : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (elems : List (Option String)) :
    Option Plan :=
  if (elems.length < 2) then none else
  let d := loop (groupStep cl explain elems) elems.length
  if d.dropped.isEmpty then none else
  if blocked then none else
  let determinant := d.kept.filterMap (elems.getD · none)
  match exactComparison cmp determinant with
  | none => none
  | some comparison =>
    match collect rep true determinant elems [] d.dropped with
    | none => none
    | some targets =>
      if allows d.kept targets then
        some ⟨d.kept, d.dropped.map (·.1), targets, dedup (d.dropped.flatMap (·.2) ++ comparison)⟩
      else none

/-- `KeyComparison` of each selected column: the exact and the assumed ones. -/
def classify (cmp : String → Comparison) : List String → List (String × String) × List (String × String)
  | [] => ([], [])
  | e :: es =>
    let (x, a) := classify cmp es
    match cmp e with
    | .exact p => ((e, p) :: x, a)
    | .assumed p => (x, (e, p) :: a)
    | .inexact => (x, a)

/-- The `determines` closure of `distinct`: whether the closure of `columns`
    determines every source. `det xs a` is
    `env.fds.closure(xs).determines_source(a)`. -/
def determines (det : List String → String → Bool) (aliases : List String) (columns : List String) :
    Bool :=
  ((!aliases.isEmpty) && aliases.all (fun a => ((!a.isEmpty) && det columns a)))

/-- `found` in `distinct`: the exact columns alone, or with the assumed ones,
    when their closure determines every source. -/
def found (det : List String → String → Bool) (aliases : List String)
    (exact assumed : List (String × String)) : Option (List (String × String)) :=
  if determines det aliases (exact.map (·.1)) then some exact
  else if determines det aliases ((exact ++ assumed).map (·.1)) then some (exact ++ assumed)
  else none

/-- The result of `distinct`: DISTINCT removed with its premises, or turned
    into a GROUP BY. -/
inductive Distinct
  | removed (premises : List String)
  | grouped (plan : Plan)

/-- `Ctx::distinct`. `items` are the selected column elements, or none when
    an item is not a plain column. -/
def distinct (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (det : List String → String → Bool) (aliases : List String)
    (rep : String → Option String) (blocked : Bool) (allows : List Nat → List (String × String) → Bool)
    (sh : Shape) (items : Option (List String)) : Option Distinct :=
  if ((((!sh.distinct) || sh.grouped) || sh.having) || sh.qualify) then none else
  match items with
  | none => none
  | some elems =>
    if elems.isEmpty || elems.eraseDups.length != elems.length then none else
    match found det aliases (classify cmp elems).1 (classify cmp elems).2 with
    | some used =>
      some (.removed (explain (used.map (·.1)) (aliases.map (· ++ ".*")) ++ used.map (·.2)))
    | none =>
      let opts := elems.map some
      let d := loop (distinctStep cl explain opts) elems.length
      if d.dropped.isEmpty then none else
      if blocked then none else
      let determinant := d.kept.filterMap (opts.getD · none)
      match exactComparison cmp determinant with
      | none => none
      | some comparison =>
        match collect rep false determinant opts [] d.dropped with
        | none => none
        | some targets =>
          if allows d.kept targets then
            some (.grouped ⟨d.kept, d.dropped.map (·.1), targets,
              dedup (d.dropped.flatMap (·.2) ++ comparison)⟩)
          else none

/-- `Ctx::partition_by`, for one window whose PARTITION BY items are `elems`:
    the kept items and the premises recorded, when it rewrites the window. -/
def partitionBy (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (elems : List (Option String)) :
    Option (List Nat × List String) :=
  if ((sh.grouped || sh.aggregates) || sh.windows) then none else
  if elems.length < 2 && !elems.any (·.isSome) then none else
  let d := loop (partitionStep cl explain elems) elems.length
  if d.dropped.isEmpty then none else
  let determinant := d.kept.filterMap (elems.getD · none)
  match exactComparison cmp determinant with
  | none => none
  | some comparison => some (d.kept, d.dropped.flatMap (·.2 ++ comparison))

/-- What `canonical_aggregates` reads of one aggregate call: its name, whether
    it has one argument and no DISTINCT, null treatment, HAVING, ORDER BY or
    LIMIT, and its argument's column element. -/
structure Call where
  name : String
  plain : Bool
  arg : Option String

/-- `Ctx::canonical_aggregates` up to its visitor: the premises of the
    grouping's comparison when the pass runs. `group` is none for GROUP BY ALL,
    ROLLUP and the like or an unresolved item, and the elements of the
    GROUP BY otherwise (none with no GROUP BY). -/
def canonical (cmp : String → Comparison) (sh : Shape) (group : Option (List String)) :
    Option (List String) :=
  match group with
  | none => none
  | some g => if sh.qualify then none else exactComparison cmp g

/-- The visitor of `canonical_aggregates`: the element and premises of a call
    it writes as MAX. -/
def canonicalCall (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (group : List String) (c : Call) : Option (String × List String) :=
  if ((!["ANY_VALUE", "MIN", "MAX"].contains c.name) || !c.plain) then none else
  match c.arg with
  | none => none
  | some el =>
    if (!cl group el) then none else
    if cmp el = .inexact then none else
    if c.name != "MAX" then some (el, explain group [el]) else none

end RustFdRewrite
