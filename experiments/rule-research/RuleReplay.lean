import HavingPush
import Int64Cast
import DateAdd

/-! Interfaces for the synthetic observations in lean_rule_boundaries.rs. -/
namespace RuleReplay

/-- Runtime error, SQL NULL and integer result are three different observations. -/
def cast (safe : Bool) (bits : Option UInt64) : Option (Option Int) :=
  let out := if safe then RuleResearch.Int64Cast.safeCast bits else RuleResearch.Int64Cast.cast bits
  out.observe

/-- A separate observation of the current bounded evaluator, including #368. -/
def boundedCast (safe : Bool) (bits : Option UInt64) : Option (Option Int) :=
  let out := if safe then RuleResearch.Int64Cast.proverSafeCast bits
             else RuleResearch.Int64Cast.proverCast bits
  out.observe

section Calendar
open RuleResearch.DateAdd

abbrev Civil := Nat × Nat × Nat

def observeDate : Out Date → Option (Option Civil)
  | .null => some none
  | .error => none
  | .ok c => some (some (c.y, c.m, c.d))

/-- Pass civil dates across the boundary so neither implementation supplies
the other's day number, leap-year decision or month length. -/
def dates (twice : Bool) (part : Part) (input : Option Civil) (a b : Int) :
    Option (Option Civil) :=
  let date := input.map fun (y, m, d) => Date.mk y m d
  let result := if twice then nested part date (some a) (some b)
                else fused part date (some a) (some b)
  observeDate result

/-- The count is a column value. SAFE catches an error inside the call. -/
def extreme (safe : Bool) (part : Part) (n : Int) : Option (Option Civil) :=
  let result := dateAdd part (some ⟨2024, 1, 1⟩) (some n)
  observeDate (if safe then result.safe else result)

end Calendar

open RuleResearch.HavingPush
open RuleResearch.FilterAggregate (keys)

/-- Only errors in selected groups are observed. The predicate is evaluated on
the key alone. An accepted binding justifies leaving the payload empty here. -/
def deferred (q : GroupQuery) (p : Pred) (rows : List Row) : Res Err (List Out) :=
  evalList (fun k => evalAggs q.aggs (group q.keyOf rows k))
    ((keys q.keyOf rows).filter fun k => holds (p.eval (k, [])))

/-- With deferred aggregate errors, moving a checked test preserves the entire
result, even when a discarded group would fail under eager evaluation. -/
theorem deferred_eq {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    (rows : List Row) : deferred q p rows = whereQuery q w rows := by
  rw [(bound_generic h rows).2, whereE_eq]
  unfold deferred
  congr 1
  exact List.filter_congr fun k _ => (bind_sound h).2 (k, [])

#print axioms deferred_eq

/-- In the fixed schema t(k, v), the Rust fixture projects both resolved slot
indices and the integer literal (none denotes IS NULL). A refused binding is
distinct from every execution outcome, including overflow. -/
def groups (pushed : Bool) (key arg : Nat) (lit : Option Int) (input : List (Option Int × Int)) :
    Option (Res Err (List Out)) := do
  let q : GroupQuery := ⟨⟨key, .int64⟩, [.countStar, .sum 1]⟩
  let col : Operand := .col (.key ⟨arg, .int64⟩)
  let p : Pred := match lit with
    | some n => .eq col (.lit n)
    | none => .isNull col
  let w ← bind q p
  let rows := input.map fun (k, v) => [k, some v]
  return if pushed then whereQuery q w rows else deferred q p rows

example : groups false 0 1 (some 1) [(some 1, 1)] = none := by decide
example : groups false 0 0 (some 1) [(none, maxInt64), (none, 1), (some 1, 5)] =
    some (.ok [(some 1, [some 1, some 5])]) := by decide

end RuleReplay
