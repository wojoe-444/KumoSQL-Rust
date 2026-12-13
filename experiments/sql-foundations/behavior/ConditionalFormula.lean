import ConditionalEval
import PredicateReplay

/- Truth and falsity formulas in logic.rs::bool_cases, given successful
   nullable Boolean subexpressions. The live bit tracks the still
   reachable alternative after each group of earlier arms. -/
namespace ConditionalFormula
open JoinTrial.NullTruth ConditionalEval PredicateReplay BoolCertificate

def gate (live : Bool) (p : Pair) : Pair := (live && p.1, live && p.2)
def union (a b : Pair) : Pair := (a.1 || b.1, a.2 || b.2)

def casesPair (live : Bool) (other : Truth) : List (Truth × Truth) → Pair
  | [] => gate live (encode other)
  | (c, v) :: bs =>
    union (gate (live && (encode c).1) (encode v))
      (casesPair (live && !(encode c).1) other bs)

def coalescePair (live : Bool) : List Truth → Pair
  | [] => (false, false)
  | x :: xs =>
    union (gate live (encode x))
      (coalescePair (live && !(encode x).1 && !(encode x).2) xs)

def firstCase (other : Truth) : List (Truth × Truth) → Truth
  | [] => other
  | (c, v) :: bs => if holds c then v else firstCase other bs

def firstValue : List Truth → Truth
  | [] => .unknown
  | .unknown :: xs => firstValue xs
  | t :: _ => t

theorem cases_sound (bs : List (Truth × Truth)) (other : Truth) (live : Bool) :
    casesPair live other bs = gate live (encode (firstCase other bs)) := by
  induction bs generalizing live with
  | nil => rfl
  | cons b bs ih =>
    obtain ⟨c, v⟩ := b
    rw [casesPair, ih, firstCase]
    cases live <;> cases c <;> cases v <;> rfl

theorem coalesce_sound (xs : List Truth) (live : Bool) :
    coalescePair live xs = gate live (encode (firstValue xs)) := by
  induction xs generalizing live with
  | nil => cases live <;> rfl
  | cons x xs ih =>
    rw [coalescePair, ih]
    cases live <;> cases x <;> rfl

theorem cases_eval (bs : List (Truth × Truth)) (other : Truth) :
    searched (bs.map fun b => (boolean b.1, boolean b.2)) (boolean other) =
      boolean (firstCase other bs) := by
  induction bs with
  | nil => rfl
  | cons b bs ih =>
    obtain ⟨c, v⟩ := b
    rw [List.map_cons, searched, ih, firstCase]
    cases c <;> rfl

theorem coalesce_eval (xs : List Truth) :
    coalesce (xs.map boolean) = boolean (firstValue xs) := by
  induction xs with
  | nil => rfl
  | cons x xs ih => cases x <;> first | rfl | exact ih

-- Each certificate checks the actual formulas and the evaluator's
-- observed values against an independently specified expression.
inductive Form where
  | branch | single | omitted | several | first | fallback | nested
  deriving DecidableEq

def meaning (k : Form) (row : Row) : Truth :=
  let p := row.p
  let q := row.q
  let r := row.r
  match k with
  | .branch | .single => firstCase r [(p, q)]
  | .omitted => firstCase .unknown [(p, q)]
  | .several => firstCase q [(p, r), (q, p), (r, .isTrue)]
  | .first => firstValue [p, q, r]
  | .fallback => firstValue [p, q]
  | .nested => firstValue [firstCase .unknown [(p, q)], firstCase q [(r, p)]]

def actual (t f : Formula) (row : Row) : Pair :=
  (t.value (model row), f.value (model row))

def Checked (k : Form) (t f : Formula) (outputs : List Nat) : Prop :=
  (∀ row, actual t f row = encode (meaning k row)) ∧
  rows.map (fun row => bit (meaning k row)) = outputs

theorem checked {k : Form} {t f : Formula} {outputs : List Nat}
    (h : (rows.all (fun row => actual t f row == encode (meaning k row)) &&
          (rows.map (fun row => bit (meaning k row)) == outputs)) = true) :
    Checked k t f outputs := by
  rw [Bool.and_eq_true, List.all_eq_true, beq_iff_eq] at h
  exact ⟨fun r => eq_of_beq (h.1 r (covers r)), h.2⟩

#print axioms cases_sound
#print axioms coalesce_sound
#print axioms cases_eval
#print axioms coalesce_eval
#print axioms checked
end ConditionalFormula
