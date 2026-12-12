import ProfileClosure

namespace HiddenKeys.Dependency.Guarded.Profiles.Closure

variable {width : Nat} (left right : Fin width → Bool) (rules : Rules width)
  (visible : Slots width)

def derive (pending : Slots width) (slot : Fin width) :=
  visible.contains slot || (!left slot && !right slot) || rules.any fun rule =>
    rule.1.all left && rule.1.all right &&
    (rule.2.1.all fun index => !pending.contains index) && rule.2.2.contains slot

def step (pending : Slots width) :=
  pending.filter fun slot => !derive left right rules visible pending slot

theorem remains (pending : Slots width) (slot : Fin width) :
    slot ∉ step left right rules visible pending ↔ slot ∉ pending ∨ slot ∈ visible ∨
      (left slot = false ∧ right slot = false) ∨ ∃ rule ∈ rules,
        (∀ index ∈ rule.1, left index = true) ∧ (∀ index ∈ rule.1, right index = true) ∧
        (∀ index ∈ rule.2.1, index ∉ pending) ∧ slot ∈ rule.2.2 := by
  simp [step, derive, List.all_eq_true, and_assoc]
  grind

def run : Nat → Slots width → Slots width
  | 0, pending => pending
  | fuel + 1, pending =>
    let next := step left right rules visible pending
    if next = pending then pending else run fuel next

theorem correct (fuel : Nat) (pending : Slots width) (bound : pending.length < fuel)
    (sound : ∀ slot, slot ∉ pending → forced left right rules visible slot) :
    ∀ slot, slot ∉ run left right rules visible fuel pending ↔ forced left right rules visible slot := by
  induction fuel generalizing pending with
  | zero => omega
  | succ fuel ih =>
    simp only [run]
    split
    next stable =>
      have valid : Closed left right rules visible (fun slot => slot ∉ pending) := by
        constructor
        · intro slot member
          rw [← stable, remains]
          exact .inr (.inl member)
        constructor
        · intro slot lhs rhs
          rw [← stable, remains]
          exact .inr (.inr (.inl ⟨lhs, rhs⟩))
        · intro rule member lhs rhs inputs slot output
          rw [← stable, remains]
          exact .inr (.inr (.inr ⟨rule, member, lhs, rhs, inputs, output⟩))
      exact fun slot => ⟨sound slot, fun must => must _ valid⟩
    next changed =>
      apply ih
      · have sub : (step left right rules visible pending).Sublist pending := List.filter_sublist
        have small := sub.length_le
        have strict := mt sub.eq_of_length changed
        omega
      · intro slot removed
        rw [remains] at removed
        have valid := closed left right rules visible
        rcases removed with old | member | ⟨lhs, rhs⟩ | ⟨rule, member, lhs, rhs, inputs, output⟩
        · exact sound slot old
        · exact valid.1 slot member
        · exact valid.2.1 slot lhs rhs
        · exact valid.2.2 rule member lhs rhs (fun index input => sound index (inputs index input)) slot output

def freeSlots := run left right rules visible (width + 1) (List.finRange width)

theorem free_iff (slot : Fin width) :
    slot ∉ freeSlots left right rules visible ↔ forced left right rules visible slot := by
  apply correct
  · simp
  · intro index missing
    simp [List.finRange] at missing

def conflict (hidden : Slots width) : Bool :=
  let pending := freeSlots left right rules visible
  decide ((∀ slot, slot ∉ pending → left slot = right slot) ∧
    ¬ (∀ slot ∈ hidden, slot ∉ pending))

theorem decision_iff (hidden : Slots width) :
    conflict left right rules visible hidden = true ↔
    ∃ one two, profile one = left ∧ profile two = right ∧
      test (fun _ => true) rules visible hidden one two = true := by
  rw [conflict_iff]
  simp only [conflict, decide_eq_true_eq, free_iff, consistent]

def buildSecond : Row width :=
  let pending := freeSlots left right rules visible
  fun slot => if right slot then
    if left slot = true ∧ slot ∈ pending then some 1 else some 0
    else none

theorem build_eq : buildSecond left right rules visible = second left right rules visible := by
  funext slot
  have available : slot ∈ freeSlots left right rules visible ↔ ¬ forced left right rules visible slot := by
    rw [← free_iff]
    simp
  by_cases must : forced left right rules visible slot <;>
    simp [buildSecond, second, available, must]

theorem direct (hidden : Slots width) :
    profile (first left) = left ∧ profile (buildSecond left right rules visible) = right ∧
    (conflict left right rules visible hidden = true ↔
      test (fun _ => true) rules visible hidden (first left) (buildSecond left right rules visible) = true) := by
  rw [build_eq]
  obtain ⟨lhs, rhs⟩ := profiles left right rules visible
  refine ⟨lhs, rhs, ?_, fun bad => (decision_iff ..).mpr ⟨_, _, lhs, rhs, bad⟩⟩
  intro bad
  obtain ⟨ok, missing⟩ := (conflict_iff ..).mp ((decision_iff ..).mp bad)
  apply (constraints left right rules visible hidden _ _ lhs rhs).mpr
  have same := funext fun slot => propext (realizes left right rules visible ok slot)
  exact ⟨same.symm ▸ closed left right rules visible,
    fun agree => missing fun slot member => (realizes left right rules visible ok slot).mp (agree slot member)⟩

example : conflict (width := 0) Fin.elim0 Fin.elim0 [] [] [] = false := by decide

example : conflict (width := 2) (fun slot => slot == 1) (fun slot => slot == 1)
    [([], [0], [1])] [] [1] = false := by decide

example : conflict (width := 2) (fun _ => true) (fun slot => slot == 1)
    [([0], [], [1])] [] [1] = true := by decide

example : conflict (width := 3) (fun _ => true) (fun slot => slot != 1)
    [([], [0], [1])] [0] [2] = false := by decide

example : conflict (width := 3) (fun _ => true) (fun _ => true)
    [([], [1], [2]), ([], [0], [1])] [0] [2] = false := by decide

#print axioms free_iff
#print axioms decision_iff
#print axioms build_eq
#print axioms direct

end HiddenKeys.Dependency.Guarded.Profiles.Closure
