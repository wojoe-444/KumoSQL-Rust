import DistinctBridge

namespace Foundation.Search
open JoinTrial.GuardedErrors

structure Rule where
  mask : Bool
  defined : Bool
  rejected : Bool
  covered : Bool
  onlyFalse : Bool
  onlyUnknown : Bool

def cost (rule : Rule) :=
  rule.mask.toNat + rule.defined.toNat + rule.rejected.toNat + rule.covered.toNat +
    rule.onlyFalse.toNat + rule.onlyUnknown.toNat

abbrev Input := Bool × Eval

def predicts (rule : Rule) (rows : List Input) : Prop :=
  (rule.mask = true ∧ Fails Prod.snd (rows.filter Prod.fst)) ∨
    ∀ row ∈ rows, row.1 = false →
      (rule.defined = true → row.2 ≠ none) ∧
      (rule.rejected = true → keeps row.2 ≠ true) ∧
      (rule.covered = true → keeps row.2 = true →
        ∃ other ∈ rows, other.1 = true ∧ keeps other.2 = true) ∧
      (rule.onlyFalse = true → row.2 = some .isFalse) ∧
      (rule.onlyUnknown = true → row.2 = some .unknown)

def agrees (distinct : Bool) (rows : List Input) : Prop :=
  let first := whereBag Prod.snd (rows.filter Prod.fst)
  let second := whereBag Prod.snd rows
  if distinct then SameSupport (fun _ => ()) first second
  else SameBag (first.map (List.map (fun _ => ()))) (second.map (List.map (fun _ => ())))

theorem minimum (distinct : Bool) (rule : Rule)
    (correct : ∀ rows, agrees distinct rows ↔ predicts rule rows) :
    3 ≤ cost rule ∧ (cost rule = 3 →
      rule = ⟨true, true, !distinct, distinct, false, false⟩) := by
  have falsity := correct [(false, some .isFalse)]
  have unknown := correct [(false, some .unknown)]
  have failure := correct [(false, none)]
  have exposed := correct [(false, some .isTrue)]
  have masked := correct [(false, none), (true, none)]
  have collision := correct [(false, some .isTrue), (true, some .isTrue)]
  cases rule
  cases distinct <;>
    simp [agrees, predicts, whereBag, Fails, SameBag, SameSupport, keeps,
      JoinTrial.NullTruth.holds, cost] at * <;> grind

theorem attained (distinct : Bool) :
    let winner : Rule := ⟨true, true, !distinct, distinct, false, false⟩
    cost winner = 3 ∧ ∀ rows, agrees distinct rows ↔ predicts winner rows := by
  cases distinct
  · refine ⟨rfl, fun rows => ?_⟩
    simpa [agrees, predicts, drops] using
      (restrict_iff rows Prod.fst Prod.snd (fun _ => ()))
  · refine ⟨rfl, fun rows => ?_⟩
    simpa [agrees, predicts] using
      (support_restrict_iff (fun _ => ()) rows Prod.fst Prod.snd)

#print axioms attained
#print axioms minimum
end Foundation.Search
