import IdentityInput

/- Projection of the dynamic candidate before deadline settlement. -/
namespace DynamicIdentity
open PremiseRegistry RustSqlx

def assumption := "a masked Dataform expression compiles to the same deterministic SQL on both sides"

open PredicateVerdict

def outputRefused (o : Options) (l r : Side) : Bool :=
  match l.columns, r.columns with
  | some a, some b =>
    (a.length != b.length) ||
      (((o.names && (a.all (fun n => n != ""))) && (b.all (fun n => n != ""))) && (a != b))
  | _, _ => false

def checks (o : Options) (l r : Side) : Option (List String) := do
  let ls ← l.validation
  let rs ← r.validation
  let structural := ls || rs
  let blocking := dedup (l.blockers ++ r.blockers)
  if (!blocking.isEmpty) then return ← none
  let assumptions := dedup (l.assumptions ++ r.assumptions)
  let assumptions := if structural then assumptions ++ [FLOAT_AGGREGATION_ASSUMPTION] else assumptions
  let assumptions := if (o.exact && (!structural)) then assumptions ++ [EXACT_ARITHMETIC_ASSUMPTION] else assumptions
  if outputRefused o l r then none else some assumptions

def dynamic {α : Type} [DecidableEq α] (q r : α) (o : Options) (a b : Side) :=
  if q ≠ r then none else
    (checks o a b).map fun xs => xs ++ [assumption]

def route {α : Type} [DecidableEq α] (l r : Prepared) (x y : Option α)
    (o : Options) (a b : Side) : Option (List String) := do
  guard (pair l r && l.dynamic)
  let q ← x
  let t ← y
  let labels ← dynamic q t o a b
  return if interpolated l then labels.map (restore l.names) else labels

/-- The candidate flag permits the parser and opener tests to fail. The
    restored registry is arbitrary since the dynamic case must bypass it. -/
def selectRegistry (candidate : Bool) (l r : Prepared) (schema : Schema)
    (restored : RustAdmission.Registry) :=
  if candidate && staticQuery l && staticQuery r then restored else build schema

end DynamicIdentity
