import Climb

namespace Climb
open SqlOps

/-- Exact number of transitions from asking for an operand to holding
    its value with the original stack. -/
def cost : Tree → Nat
  | .leaf _ => 1
  | .nested x | .unary _ x => cost x + 2
  | .binary _ x y => cost x + cost y + 2
  | .test _ x => cost x + 1
  | .between _ x l r => cost x + cost l + cost r + 3

private theorem advance {a b : State} (n : Nat) (h : step a = .next b) :
    run (n+1) a = run n b := by rw [run,h]

private theorem infix_step {s : Stack} {t : Tree} {xs : Input} {b : State}
    (n : Nat) (above : threshold s < peek xs) (h : shift s t xs = .next b) :
    run (n+1) (.more s t xs) = run n b :=
  advance n (by rw [step,if_pos above]; exact h)

private theorem reduce_step {s : Stack} {t : Tree} {xs : Input} {b : State}
    (n : Nat) (below : peek xs ≤ threshold s) (h : resume s t xs = .next b) :
    run (n+1) (.more s t xs) = run n b :=
  advance n (by rw [step,if_neg (Nat.not_lt.mpr below)]; exact h)

/-- Local binding conditions for an unprinted expression. The incoming
    minimum p constrains infix operators. A prefix can start an operand
    at any minimum. The following token's power q must let unfinished
    operands return before the outer parser takes that token. -/
def fits (p q : Nat) : Tree → Prop
  | .leaf _ => True
  | .nested x => fits 0 0 x
  | .unary u x => fits u.power q x ∧ q ≤ u.power
  | .binary op x y => p < op.power ∧ fits p op.power x ∧
      fits op.power q y ∧ q ≤ op.power
  | .test _ x => p < 4 ∧ fits p 4 x
  | .between _ x l r => p < 4 ∧ fits p 4 x ∧ fits 4 2 l ∧ fits 4 q r ∧ q ≤ 4

def accepts (p : Nat) (x : Tree) : Prop :=
  p < power x ∨ (p = power x ∧ (power x = 3 ∨ power x = 11))

private theorem enters {p : Nat} {x : Tree} (ok : accepts p x)
    (ne : power x ≠ 3) (ne' : power x ≠ 11) : p < power x := by
  unfold accepts at ok
  omega

private theorem weaken {p : Nat} {x y : Tree} (ok : accepts p x) (le : power x ≤ power y) :
    accepts p y := by
  unfold accepts at *
  omega

theorem ready_fits (e : Tree) {p q : Nat} (ok : ready e)
    (enter : accepts p e) (stop : q ≤ power e) : fits p q e := by
  induction e generalizing p q with
  | leaf => trivial
  | nested x ih => exact ih ok (.inl (positive x)) (Nat.zero_le _)
  | unary u x ih =>
    have good : accepts u.power x := by
      unfold accepts
      have := unary_power u
      have := (show ready x ∧ u.power ≤ power x from ok).2
      omega
    exact ⟨ih ok.1 good (Nat.le_trans stop ok.2),stop⟩
  | binary op l r left right =>
    have start : p < op.power :=
      enters enter (binary_power op).2 (by change op.power ≠ 11; have := binary_power op; omega)
    exact ⟨start,left ok.1.1 (weaken enter ok.1.2) ok.1.2,
      right ok.2.1 (.inl ok.2.2) (Nat.le_trans stop (Nat.le_of_lt ok.2.2)),stop⟩
  | test op x ih =>
    exact ⟨enters enter (by simp [power]) (by simp [power]),ih ok.1 (weaken enter ok.2) ok.2⟩
  | between n x l r lhs lo hi =>
    exact ⟨enters enter (by simp [power]) (by simp [power]),
      lhs ok.1.1 (weaken enter ok.1.2) ok.1.2,
      lo ok.2.1.1 (.inl ok.2.1.2) (Nat.le_trans (by decide : 2 ≤ 4) (Nat.le_of_lt ok.2.1.2)),
      hi ok.2.2.1 (.inl ok.2.2.2) (Nat.le_trans stop (Nat.le_of_lt ok.2.2.2)),stop⟩

theorem read (e : Tree) (s : Stack) (tail : Input) (f : Nat)
    (ok : fits (threshold s) (peek tail) e) :
    run (cost e + f) (.need s (emit e tail)) = run f (.more s e tail) := by
  induction e generalizing s tail f with
  | leaf n =>
    rw [cost,emit,Nat.add_comm]
    exact advance f rfl
  | nested x ih =>
    rw [cost,emit,show cost x + 2 + f = (cost x + (f+1))+1 by omega]
    rw [advance _ (b := .need (.paren :: s) (emit x (.right :: tail))) rfl,
      ih _ _ _ ok]
    exact reduce_step f (Nat.zero_le _) rfl
  | unary u x ih =>
    rw [cost,emit,show cost x + 2 + f = (cost x + (f+1))+1 by omega,
      advance _ (b := .need (.unary u :: s) (emit x tail)) rfl, ih (.unary u :: s) tail _ ok.1]
    exact reduce_step f ok.2 rfl
  | binary op l r left right =>
    rw [cost,emit,show cost l + cost r + 2 + f = cost l + (cost r + (f+1) + 1) by omega,
      left s (.inf op :: emit r tail) _ ok.2.1,
      infix_step _ (xs := .inf op :: emit r tail) (s := s) (t := l)
        (b := .need (.binary op l :: s) (emit r tail)) ok.1 rfl,
      right (.binary op l :: s) tail _ ok.2.2.1]
    exact reduce_step f ok.2.2.2 rfl
  | test op x ih =>
    rw [cost,emit,show cost x + 1 + f = cost x + (f + 1) by omega,
      ih s (.post op :: tail) _ ok.2]
    exact infix_step f ok.1 rfl
  | between n x l r lhs lo hi =>
    rw [cost,emit,show cost x + cost l + cost r + 3 + f =
        cost x + (cost l + (cost r + (f+1) + 1) + 1) by omega,
      lhs s (.rangeOp n :: emit l (.inf .conj :: emit r tail)) _ ok.2.1,
      infix_step _ (xs := .rangeOp n :: emit l (.inf .conj :: emit r tail)) (s := s) (t := x)
        (b := .need (.low n x :: s) (emit l (.inf .conj :: emit r tail))) ok.1 rfl,
      lo (.low n x :: s) (.inf .conj :: emit r tail) _ ok.2.2.1,
      reduce_step _ (s := .low n x :: s) (t := l) (xs := .inf .conj :: emit r tail)
        (b := .need (.high n x l :: s) (emit r tail)) (show 2 ≤ 4 by decide) rfl,
      hi (.high n x l :: s) tail _ ok.2.2.2.1]
    exact reduce_step f ok.2.2.2.2 rfl

theorem parse_fits {e : Tree} (h : fits 0 0 e) : parse (emit e []) = some e := by
  let n := 2 * (emit e []).length
  have w : weight (.need [] (emit e [])) = n := by simp [weight,n]
  unfold parse
  rw [sufficient _ _ (cost e + (n+1)) (by simp [weight]) (by omega),
    read e [] [] (n+1) h]
  rfl

/-- Every expression with the required parentheses is recovered exactly. -/
theorem complete {e : Tree} (h : ready e) : parse (emit e []) = some e :=
  parse_fits (ready_fits e h (.inl (positive e)) (Nat.zero_le _))

theorem round_trip (e : Tree) : parse (printTokens e) = some (layout e) :=
  complete (layout_ready e)

theorem print_again (e : Tree) :
    (parse (printTokens e)).map printTokens = some (printTokens e) := by
  rw [round_trip, Option.map_some]
  simp [printTokens,stable]

theorem preserves {α : Type} (m : Meaning α) (e : Tree) :
    (parse (printTokens e)).map (eval m) = some (eval m e) := by
  rw [round_trip,Option.map_some,eval_layout]

theorem same_tokens {e t : Tree} :
    printTokens e = printTokens t ↔ layout e = layout t := by
  constructor
  · intro same
    have h := congrArg parse same
    rw [round_trip,round_trip] at h
    exact Option.some.inj h
  · intro same
    simp [printTokens,same]

/-- All unparenthesized pairs, including mixed operators on a tie. -/
theorem pair (a b c : Nat) (p q : Binary) :
    parse [.atom a,.inf p,.atom b,.inf q,.atom c] =
      some (if p.power < q.power then
        Tree.binary p (.leaf a) (.binary q (.leaf b) (.leaf c))
      else Tree.binary q (.binary p (.leaf a) (.leaf b)) (.leaf c)) := by
  have hp := binary_power p
  have hq := binary_power q
  split
  · exact complete (e := .binary p (.leaf a) (.binary q (.leaf b) (.leaf c)))
      (by simp [ready,power]; omega)
  · exact complete (e := .binary q (.binary p (.leaf a) (.leaf b)) (.leaf c))
      (by simp [ready,power]; omega)

theorem prefix_pair (a b : Nat) (u : Unary) (op : Binary) :
    parse [.pre u,.atom a,.inf op,.atom b] =
      some (if u.power < op.power then
        Tree.unary u (.binary op (.leaf a) (.leaf b))
      else Tree.binary op (.unary u (.leaf a)) (.leaf b)) := by
  have hu := unary_power u
  have ho := binary_power op
  split
  · exact complete (e := .unary u (.binary op (.leaf a) (.leaf b)))
      (by simp [ready,power]; omega)
  · exact complete (e := .binary op (.unary u (.leaf a)) (.leaf b))
      (by simp [ready,power]; omega)

#print axioms read
#print axioms pair
#print axioms prefix_pair
#print axioms round_trip
#print axioms print_again
#print axioms preserves
end Climb
