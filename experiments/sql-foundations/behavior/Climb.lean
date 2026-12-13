import SqlOps

/- A stack version of parse_subexpr. A frame remembers the context
   that receives the operand when no tighter infix remains. -/
namespace Climb
open SqlOps

inductive Tok where
  | atom (id : Nat)
  | pre (op : Unary)
  | inf (op : Binary)
  | post (op : Test)
  | rangeOp (negated : Bool)
  | left | right
  deriving DecidableEq

abbrev Input := List Tok

inductive Frame where
  | paren
  | unary (op : Unary)
  | binary (op : Binary) (lhs : Tree)
  | low (negated : Bool) (lhs : Tree)
  | high (negated : Bool) (lhs lower : Tree)

abbrev Stack := List Frame

def threshold : Stack → Nat
  | [] | .paren :: _ => 0
  | .unary u :: _ => u.power
  | .binary op _ :: _ => op.power
  | .low .. :: _ | .high .. :: _ => 4

def peek : Input → Nat
  | .inf op :: _ => op.power
  | .post _ :: _ | .rangeOp _ :: _ => 4
  | _ => 0

inductive State where
  | need (s : Stack) (xs : Input)
  | more (s : Stack) (t : Tree) (xs : Input)

inductive Action where
  | next (state : State)
  | done (tree : Tree)
  | error

def resume (s : Stack) (t : Tree) (xs : Input) : Action :=
  match s, xs with
  | [], [] => .done t
  | .paren :: rest, .right :: ys => .next (.more rest (.nested t) ys)
  | .unary op :: rest, _ => .next (.more rest (.unary op t) xs)
  | .binary op l :: rest, _ => .next (.more rest (.binary op l t) xs)
  | .low neg l :: rest, .inf .conj :: ys => .next (.need (.high neg l t :: rest) ys)
  | .high neg l low :: rest, _ => .next (.more rest (.between neg l low t) xs)
  | _, _ => .error

def shift (s : Stack) (t : Tree) : Input → Action
  | .inf op :: xs => .next (.need (.binary op t :: s) xs)
  | .post op :: xs => .next (.more s (.test op t) xs)
  | .rangeOp neg :: xs => .next (.need (.low neg t :: s) xs)
  | _ => .error

def step : State → Action
  | .need s (.atom x :: xs) => .next (.more s (.leaf x) xs)
  | .need s (.pre op :: xs) => .next (.need (.unary op :: s) xs)
  | .need s (.left :: xs) => .next (.need (.paren :: s) xs)
  | .need _ _ => .error
  | .more s t xs =>
    if threshold s < peek xs then shift s t xs else resume s t xs

def run : Nat → State → Option Tree
  | 0, _ => none
  | n+1, state =>
    match step state with
    | .next st => run n st
    | .done t => some t
    | .error => none

def weight : State → Nat
  | .need s xs | .more s _ xs => 2 * xs.length + s.length

theorem decrease {a b : State} (h : step a = .next b) : weight b < weight a := by
  cases a with
  | need s xs =>
    cases xs with
    | nil => contradiction
    | cons token ts =>
      cases token <;> simp [step] at h <;> subst b <;> simp [weight] <;> omega
  | more s t xs =>
    rw [step] at h
    split at h
    · unfold shift at h
      split at h <;> cases h <;> simp [weight] <;> omega
    · unfold resume at h
      split at h <;> cases h <;> simp [weight] <;> omega

/-- Enough steps for every input, including malformed input. -/
theorem sufficient (st : State) (a b : Nat) (ha : weight st < a) (hb : weight st < b) :
    run a st = run b st := by
  induction a generalizing b st with
  | zero => omega
  | succ a ih =>
    cases b with
    | zero => omega
    | succ b =>
      rw [run,run]
      cases h : step st with
      | error | done => rfl
      | next s =>
        have := decrease h
        exact ih s b (by omega) (by omega)

def parse (xs : Input) := run (2 * xs.length + 1) (.need [] xs)

/-- Emit tokens onto a suffix, retaining every explicit parenthesis. -/
def emit : Tree → Input → Input
  | .leaf i, xs => .atom i :: xs
  | .unary u e, xs => .pre u :: emit e xs
  | .binary op x y, xs => emit x (.inf op :: emit y xs)
  | .test op x, xs => emit x (.post op :: xs)
  | .between neg x lo hi, xs =>
    emit x (.rangeOp neg :: emit lo (.inf .conj :: emit hi xs))
  | .nested x, xs => .left :: emit x (.right :: xs)

def printTokens (t : Tree) := emit (layout t) []

theorem emit_suffix (x : Tree) (xs : Input) : emit x xs = emit x [] ++ xs := by
  induction x generalizing xs with
  | leaf => rfl
  | unary _ _ ih => simp only [emit,List.cons_append,← ih]
  | binary op l r ih jh =>
    rw [emit,emit,ih,ih (.inf op :: emit r []),List.append_assoc,List.cons_append,← jh]
  | test op x ih =>
    rw [emit,emit,ih,ih [.post op],List.append_assoc,List.singleton_append]
  | between n x l r i j k =>
    rw [emit,emit,i,i (.rangeOp n :: emit l (.inf .conj :: emit r [])),List.append_assoc,
      List.cons_append,j,j (.inf .conj :: emit r []),List.append_assoc,List.cons_append,← k]
  | nested x ih =>
    rw [emit,emit,List.cons_append,ih,ih [.right],List.append_assoc,List.singleton_append]

#print axioms decrease
#print axioms sufficient
end Climb
