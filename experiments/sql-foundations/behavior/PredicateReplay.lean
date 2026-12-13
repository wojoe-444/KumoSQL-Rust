import BoolCertificate
import NullTruth

/- SQL meanings are checked independently of the propositional search.
   The finite bridge covers three named nullable Boolean columns. -/
namespace PredicateReplay
open BoolCertificate JoinTrial.NullTruth

structure Row where
  p : Truth
  q : Truth
  r : Truth

def bit (t : Truth) : Nat :=
  match t with
  | .isTrue => 1
  | .isFalse => 0
  | .unknown => 2

def sqlBool (b : Bool) : Truth := if b then .isTrue else .isFalse

inductive Expr where
  | p | q | r | lit (t : Truth)
  | neg (x : Expr)
  | conj (x y : Expr)
  | disj (x y : Expr)
  | test (x : Expr) (expected : Truth) (negated : Bool)
  | branch (c x y : Expr)
  | coalesce (x y : Expr)

def Expr.eval (row : Row) : Expr → Truth
  | .p => row.p
  | .q => row.q
  | .r => row.r
  | .lit t => t
  | .neg x => not3 (eval row x)
  | .conj x y => and3 (eval row x) (eval row y)
  | .disj x y => or3 (eval row x) (eval row y)
  | .test x t n => sqlBool (decide (eval row x = t) != n)
  | .branch c x y => if holds (eval row c) then eval row x else eval row y
  | .coalesce x y => if eval row x = .unknown then eval row y else eval row x

def Expr.push : Expr → Expr
  | .neg x => x
  | .conj x y => .disj x.push y.push
  | .disj x y => .conj x.push y.push
  | .test x t n => .test x t (!n)
  | x => .neg x

theorem push_sound (row : Row) (e : Expr) : e.push.eval row = not3 (e.eval row) := by
  induction e with
  | test x t n _ =>
    simp only [Expr.push, Expr.eval]
    cases n <;> cases x.eval row <;> cases t <;> rfl
  | _ => simp_all [Expr.push, Expr.eval, not3_not3, deMorgan_and, deMorgan_or]

inductive Question where
  | filter | full | implies | disjoint | never

def Question.check (x y : Truth) : Question → Bool
  | .filter => holds x == holds y
  | .full => decide (x = y)
  | .implies => !holds x || holds y
  | .disjoint => !(holds x && holds y)
  | .never => !holds x

/-- Only real rows satisfying the scope must satisfy a row constraint.
    Dataform rowConditions permit UNKNOWN, unlike a required TRUE fact. -/
def premise (present scope value : Truth) (permitUnknown : Bool) : Bool :=
  !holds present || !holds scope ||
    if permitUnknown then !holds (not3 value) else holds value

theorem premise_violation (p s v : Truth) (unknown : Bool) :
    premise p s v unknown = false ↔
      p = .isTrue ∧ s = .isTrue ∧ (v = .isFalse ∨ (v = .unknown ∧ unknown = false)) := by
  cases p <;> cases s <;> cases v <;> cases unknown <;> decide

inductive Assumption where
  | free
  | scoped (permitUnknown : Bool)

def Assumption.allowed (row : Row) : Assumption → Bool
  | .free => true
  | .scoped u => premise row.r row.q row.p u

structure Claim where
  question : Question
  lhs : Expr
  rhs : Expr
  assumption : Assumption

def Claim.good (c : Claim) (row : Row) : Bool :=
  !c.assumption.allowed row || c.question.check (c.lhs.eval row) (c.rhs.eval row)

/-- The solver represents each predicate by two Boolean formulas for
    TRUE and FALSE. Neither formula holds for UNKNOWN. -/
abbrev Pair := Bool × Bool

def encode (v : Truth) : Pair := (holds v, holds (not3 v))

def Expr.pair (row : Row) : Expr → Pair
  | .p => encode row.p
  | .q => encode row.q
  | .r => encode row.r
  | .lit t => encode t
  | .neg x => (pair row x).swap
  | .conj x y =>
    let a := pair row x
    let b := pair row y
    (a.1 && b.1, a.2 || b.2)
  | .disj x y =>
    let a := pair row x
    let b := pair row y
    (a.1 || b.1, a.2 && b.2)
  | .test x t n =>
    let a := pair row x
    let hit := match t with
      | .isTrue => a.1
      | .isFalse => a.2
      | .unknown => !a.1 && !a.2
    if n then (!hit, hit) else (hit, !hit)
  | .branch c x y =>
    let cond := (pair row c).1
    let a := pair row x
    let b := pair row y
    ((cond && a.1) || (!cond && b.1), (cond && a.2) || (!cond && b.2))
  | .coalesce x y =>
    let a := pair row x
    let b := pair row y
    let absent := !a.1 && !a.2
    (a.1 || (absent && b.1), a.2 || (absent && b.2))

theorem pair_sound (row : Row) (e : Expr) : e.pair row = encode (e.eval row) := by
  induction e with
  | neg x ih => rw [Expr.pair, ih, Expr.eval]; cases x.eval row <;> rfl
  | conj x y l r | disj x y l r | coalesce x y l r =>
    rw [Expr.pair, l, r, Expr.eval]
    cases x.eval row <;> cases y.eval row <;> rfl
  | test x t n ih =>
    cases t <;> rw [Expr.pair, ih, Expr.eval] <;>
      cases x.eval row <;> cases n <;> rfl
  | branch c x y cond l r =>
    rw [Expr.pair, cond, l, r, Expr.eval]
    cases c.eval row <;> cases x.eval row <;> cases y.eval row <;> rfl
  | _ => rfl

def Question.goal (a b : Pair) : Question → Bool
  | .filter => a.1 == b.1
  | .full => (a.1 == b.1) && (a.2 == b.2)
  | .implies => !a.1 || b.1
  | .disjoint => !(a.1 && b.1)
  | .never => !a.1

def Claim.counter (c : Claim) (row : Row) :=
  c.assumption.allowed row && !c.question.goal (c.lhs.pair row) (c.rhs.pair row)

theorem counter_iff (c : Claim) (row : Row) : c.counter row = !c.good row := by
  unfold Claim.counter Claim.good
  rw [pair_sound, pair_sound]
  cases c.assumption.allowed row <;> cases c.question <;>
    cases c.lhs.eval row <;> cases c.rhs.eval row <;> rfl

def model (row : Row) : Model
  | 0 => decide (row.p = .unknown)
  | 1 => holds row.p
  | 2 => decide (row.q = .unknown)
  | 3 => holds row.q
  | 4 => decide (row.r = .unknown)
  | 5 => holds row.r
  | _ => false

def values : List Truth := [.isFalse, .isTrue, .unknown]
def rows : List Row := values.flatMap fun p =>
  values.flatMap fun q => values.map fun r => ⟨p, q, r⟩

theorem covers (row : Row) : row ∈ rows := by
  have mem (t : Truth) : t ∈ values := by cases t <;> simp [values]
  exact List.mem_flatMap.mpr ⟨row.p, mem _, List.mem_flatMap.mpr
    ⟨row.q, mem _, List.mem_map.mpr ⟨row.r, mem _, rfl⟩⟩⟩

/-- Left and right expression results from the evaluator are encoded
    in base three, so FALSE and UNKNOWN cannot be interchanged. -/
def observed (c : Claim) (row : Row) : Nat :=
  3 * bit (c.lhs.eval row) + bit (c.rhs.eval row)

def agrees (c : Claim) (f : Formula) (actual : List Nat) : Bool :=
  rows.map (observed c) == actual &&
    rows.all (fun row => f.value (model row) == c.counter row)

theorem certified (c : Claim) (f : Formula) (actual : List Nat) (tree : Tree)
    (bridge : agrees c f actual = true) (proof : verify f (fun _ => none) tree = true) :
    ∀ row, c.good row = true := by
  intro row
  simp only [agrees, Bool.and_eq_true] at bridge
  have h := List.all_eq_true.mp bridge.2 row (covers row)
  simpa [counter_iff, unsatisfiable f tree proof (model row)] using h

/-- A satisfiable relaxation is insufficient. A concrete SQL row must
    violate the claim and satisfy the very same emitted formula. -/
theorem separated (c : Claim) (f : Formula) (actual : List Nat)
    (bridge : agrees c f actual = true) (hit : rows.any (fun row => f.value (model row)) = true) :
    ∃ row, c.good row = false := by
  obtain ⟨row, mem, h⟩ := List.any_eq_true.mp hit
  simp only [agrees, Bool.and_eq_true] at bridge
  have eq := List.all_eq_true.mp bridge.2 row mem
  exact ⟨row, by simpa [counter_iff, h] using eq⟩

#print axioms push_sound
#print axioms pair_sound
#print axioms counter_iff
#print axioms premise_violation
#print axioms covers
#print axioms certified
#print axioms separated
end PredicateReplay
