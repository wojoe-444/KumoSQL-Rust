import BoolCertificate
import NullTruth

/- Total, deterministic Boolean expressions over nullable inputs. The two
   bits for a column are its truth and falsity tests. Both false means NULL. -/
namespace PredicateVerdict
open BoolCertificate JoinTrial.NullTruth

abbrev Row := Nat → Truth

inductive Expr where
  | col (i : Nat)
  | lit (x : Truth)
  | neg (a : Expr)
  | conj (a b : Expr)
  | disj (a b : Expr)
  | isTrue (a : Expr)
  deriving DecidableEq

def Expr.eval (r : Row) : Expr → Truth
  | .col i => r i
  | .lit v => v
  | .neg a => not3 (eval r a)
  | .conj a b => and3 (eval r a) (eval r b)
  | .disj a b => or3 (eval r a) (eval r b)
  | .isTrue a => if holds (eval r a) then .isTrue else .isFalse

def invert : Formula → Formula
  | .const b => .const (!b)
  | .lit i s => .lit i (!s)
  | .both a b => .either (invert a) (invert b)
  | .either a b => .both (invert a) (invert b)

theorem inverted (m : Model) (f : Formula) : (invert f).value m = !(f.value m) := by
  induction f with
  | const => rfl
  | lit i s => cases h : m i <;> cases s <;> simp [invert, Formula.value, h]
  | both a b ha hb | either a b ha hb => simp [invert, Formula.value, ha, hb]

abbrev Bits := Formula × Formula

def Expr.lower : Expr → Bits
  | .col i => (.lit (2*i) true, .both (.lit (2*i) false) (.lit (2*i+1) true))
  | .lit x => (.const (holds x), .const (holds (not3 x)))
  | .neg a => (a.lower.2, a.lower.1)
  | .conj a b => (.both a.lower.1 b.lower.1, .either a.lower.2 b.lower.2)
  | .disj a b => (.either a.lower.1 b.lower.1, .both a.lower.2 b.lower.2)
  | .isTrue a => (a.lower.1, invert a.lower.1)

def model (r : Row) : Model := fun i =>
  if i % 2 = 0 then holds (r (i/2)) else holds (not3 (r (i/2)))

theorem lowers (r : Row) (e : Expr) :
    e.lower.1.value (model r) = holds (e.eval r) ∧
    e.lower.2.value (model r) = holds (not3 (e.eval r)) := by
  induction e with
  | col i =>
    have ht : model r (2*i) = holds (r i) := by simp [model]
    have hf : model r (2*i+1) = holds (not3 (r i)) := by
      simp [model, show (2*i+1)/2 = i by omega]
    simp only [Expr.lower, Formula.value, ht, hf, Expr.eval]
    cases r i <;> decide
  | lit => exact ⟨rfl,rfl⟩
  | neg a h | isTrue a h =>
    simp only [Expr.lower, inverted, h.1, h.2, Expr.eval]
    cases a.eval r <;> decide
  | conj a b ha hb | disj a b ha hb =>
    simp only [Expr.lower, Formula.value, ha.1, ha.2, hb.1, hb.2, Expr.eval]
    cases a.eval r <;> cases b.eval r <;> decide

def differs (x y : Formula) : Formula :=
  .either (.both x (invert y)) (.both (invert x) y)

def mismatch (guard a b : Expr) (full : Bool) : Formula :=
  let yes := differs a.lower.1 b.lower.1
  .both guard.lower.1 (if full then .either yes (differs a.lower.2 b.lower.2) else yes)

def check (guard a b : Expr) (full : Bool) (tree : Tree) :=
  verify (mismatch guard a b full) (fun _ => none) tree

theorem checked {guard a b : Expr} {full : Bool} {tree : Tree}
    (ok : check guard a b full tree = true) (r : Row) (kept : holds (guard.eval r) = true) :
    holds (a.eval r) = holds (b.eval r) ∧ (full = true → a.eval r = b.eval r) := by
  have sound := unsatisfiable (mismatch guard a b full) tree ok (model r)
  cases full <;> simp only [mismatch, differs, Formula.value, inverted, (lowers r guard).1,
    kept, (lowers r a).1, (lowers r a).2, (lowers r b).1, (lowers r b).2,
    Bool.false_eq_true, if_false, if_true] at sound <;>
    revert sound <;> cases a.eval r <;> cases b.eval r <;> decide

#print axioms inverted
#print axioms lowers
#print axioms checked
end PredicateVerdict
