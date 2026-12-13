import OperatorRoundTrip
namespace Climb
open SqlOps

/-- The part of the stream already read by each suspended context. -/
def fill : Stack → Input → Input
  | [], xs => xs
  | .paren :: s, xs => fill s (.left :: xs)
  | .unary u :: s, xs => fill s (.pre u :: xs)
  | .binary op l :: s, xs => fill s (emit l (.inf op :: xs))
  | .low n l :: s, xs => fill s (emit l (.rangeOp n :: xs))
  | .high n l lo :: s, xs => fill s (emit l (.rangeOp n :: emit lo (.inf .conj :: xs)))

def original : State → Input
  | .need s xs => fill s xs
  | .more s x xs => fill s (emit x xs)

theorem conservation {st st' : State} (h : step st = .next st') :
    original st = original st' := by
  cases st with
  | need s xs =>
    cases xs with
    | nil => contradiction
    | cons t ts => cases t <;> simp [step] at h <;> subst st' <;> rfl
  | more s t xs =>
    rw [step] at h
    split at h
    · unfold shift at h
      split at h <;> cases h <;> rfl
    · unfold resume at h
      split at h <;> cases h <;> rfl

theorem final_state {st : State} {e : Tree} (h : step st = .done e) :
    st = .more [] e [] := by
  cases st with
  | need s xs =>
    cases xs with
    | nil => contradiction
    | cons t ts => cases t <;> contradiction
  | more s t xs =>
    rw [step] at h
    split at h
    · unfold shift at h
      split at h <;> contradiction
    · unfold resume at h
      split at h <;> cases h <;> rfl

/-- Binding conditions on suspended left operands and completed lower bounds. -/
def bound : Stack → Prop
  | [] => True
  | .paren :: s | .unary _ :: s => bound s
  | .binary op l :: s => bound s ∧ threshold s < op.power ∧ fits (threshold s) op.power l
  | .low _ l :: s => bound s ∧ threshold s < 4 ∧ fits (threshold s) 4 l
  | .high _ l lo :: s => bound s ∧ threshold s < 4 ∧ fits (threshold s) 4 l ∧ fits 4 2 lo

def valid : State → Prop
  | .need s _ => bound s
  | .more s t xs => bound s ∧ fits (threshold s) (peek xs) t

theorem binding {st st' : State} (ok : valid st) (h : step st = .next st') : valid st' := by
  cases st with
  | need s xs =>
    cases xs with
    | nil => contradiction
    | cons t ts =>
      cases t <;> simp [step] at h <;> subst st' <;> simp_all [valid,bound,fits]
  | more s t xs =>
    rw [step] at h
    split at h
    · unfold shift at h
      split at h <;> cases h <;> simp_all [valid,bound,fits,peek]
    · unfold resume at h
      split at h <;> cases h <;>
        simp_all [valid,bound,fits,threshold,peek,Binary.power]

theorem run_sound (f : Nat) (st : State) (e : Tree) (ok : valid st)
    (h : run f st = some e) : original st = emit e [] ∧ fits 0 0 e := by
  induction f generalizing st with
  | zero => contradiction
  | succ f ih =>
    rw [run] at h
    cases eq : step st with
    | next t =>
      rw [conservation eq]
      exact ih t (binding ok eq) (by simpa [eq] using h)
    | done t =>
      rw [final_state eq] at ok ⊢
      have : t = e := by simpa [eq] using h
      subst t
      exact ⟨rfl,ok.2⟩
    | error => simp [eq] at h

theorem sound {xs : Input} {e : Tree} (ok : parse xs = some e) :
    emit e [] = xs := (run_sound _ (.need [] xs) _ (by trivial) ok).1.symm

/-- An exact grammar for the accepted streams, including expressions
    that acquire parentheses on printing. -/
theorem grammar {xs : Input} {e : Tree} :
    parse xs = some e ↔ emit e [] = xs ∧ fits 0 0 e := by
  constructor
  · intro ok
    exact ⟨sound ok,(run_sound _ (.need [] xs) _ (by trivial) ok).2⟩
  · rintro ⟨rfl,h⟩
    exact parse_fits h

theorem rejects {xs : Input} :
    parse xs = none ↔ ¬ ∃ e, emit e [] = xs ∧ fits 0 0 e := by
  simp only [← grammar]
  cases parse xs <;> simp

theorem canonical {xs : Input} {e : Tree} (ok : parse xs = some e) :
    printTokens e = xs ↔ ready e := by
  constructor
  · intro eq
    have parsed := round_trip e
    rw [eq,ok] at parsed
    exact (Option.some.inj parsed).symm ▸ layout_ready e
  · intro h
    rw [printTokens,unchanged h,sound ok]

/-- A prefix operator can start a right operand even if it binds less
    tightly than the pending binary operator. In this case printing
    adds a grouping node on the right. -/
example : parse [.atom 0, .inf .eq, .pre .logicalNot, .atom 1] =
    some (.binary .eq (.leaf 0) (.unary .logicalNot (.leaf 1))) := by decide +kernel

example : printTokens (.binary .eq (.leaf 0) (.unary .logicalNot (.leaf 1))) =
    [.atom 0,.inf .eq,.left,.pre .logicalNot,.atom 1,.right] := by decide +kernel

#print axioms conservation
#print axioms grammar
#print axioms rejects
#print axioms sound
#print axioms canonical
end Climb
