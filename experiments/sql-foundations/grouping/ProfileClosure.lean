import NullProfiles

namespace HiddenKeys.Dependency.Guarded.Profiles.Closure

variable {width : Nat} (left right : Fin width → Bool) (rules : Rules width)
  (visible : Slots width)

def Closed (same : Fin width → Prop) :=
  (∀ slot ∈ visible, same slot) ∧
  (∀ slot, left slot = false → right slot = false → same slot) ∧
  ∀ rule ∈ rules, (∀ slot ∈ rule.1, left slot = true) →
    (∀ slot ∈ rule.1, right slot = true) →
    (∀ slot ∈ rule.2.1, same slot) → ∀ slot ∈ rule.2.2, same slot

def forced (slot : Fin width) :=
  ∀ same, Closed left right rules visible same → same slot

theorem closed : Closed left right rules visible (forced left right rules visible) := by
  refine ⟨fun slot member _ valid => valid.1 slot member,
    fun slot offLeft offRight _ valid => valid.2.1 slot offLeft offRight, ?_⟩
  intro rule member activeLeft activeRight agree slot output same valid
  exact valid.2.2 rule member activeLeft activeRight
    (fun index input => agree index input same valid) slot output

def consistent := ∀ slot, forced left right rules visible slot → left slot = right slot

def first : Row width := fun slot => if left slot then some 0 else none

noncomputable def second : Row width := by
  classical
  exact fun slot => if right slot then
    if left slot = true ∧ ¬ forced left right rules visible slot then some 1 else some 0
    else none

theorem realizes (ok : consistent left right rules visible) (slot : Fin width) :
    first left slot = second left right rules visible slot ↔ forced left right rules visible slot := by
  have mixed := ok slot
  have absent := (closed left right rules visible).2.1 slot
  by_cases hit : forced left right rules visible slot <;>
    cases leftBit : left slot <;> cases rightBit : right slot <;>
    simp_all [first, second]

theorem profiles : profile (first left) = left ∧
    profile (second left right rules visible) = right := by
  constructor <;> funext slot <;> simp [profile, first, second] <;> split <;> simp_all
  split <;> rfl

theorem constraints (hidden : Slots width) (one two : Row width)
    (oneProfile : profile one = left) (twoProfile : profile two = right) :
    test (fun _ => true) rules visible hidden one two = true ↔
      Closed left right rules visible (fun slot => one slot = two slot) ∧
      ¬ (∀ slot ∈ hidden, one slot = two slot) := by
  subst left right
  rw [test_iff]
  simp only [Closed, List.map_inj_left, profile, Option.isSome_iff_ne_none, present,
    Option.isSome_eq_false_iff, Option.isNone_iff_eq_none, ne_eq, true_and]
  exact ⟨fun proof => ⟨⟨proof.1.2, fun _ lhs rhs => lhs.trans rhs.symm, proof.1.1⟩, proof.2⟩,
    fun proof => ⟨⟨proof.1.2.2, proof.1.1⟩, proof.2⟩⟩

theorem conflict_iff (hidden : Slots width) :
    (∃ one two, profile one = left ∧ profile two = right ∧
      test (fun _ => true) rules visible hidden one two = true) ↔
    consistent left right rules visible ∧ ¬ (∀ slot ∈ hidden, forced left right rules visible slot) := by
  constructor
  · rintro ⟨one, two, lhs, rhs, bad⟩
    obtain ⟨valid, different⟩ := (constraints left right rules visible hidden one two lhs rhs).mp bad
    constructor
    · intro slot must
      rw [← lhs, ← rhs]
      exact congrArg Option.isSome (must _ valid)
    · exact fun allForced => different fun slot member => allForced slot member _ valid
  · rintro ⟨ok, missing⟩
    obtain ⟨lhs, rhs⟩ := profiles left right rules visible
    refine ⟨_, _, lhs, rhs, (constraints left right rules visible hidden _ _ lhs rhs).mpr ?_⟩
    have same := funext fun slot => propext (realizes left right rules visible ok slot)
    exact ⟨same.symm ▸ closed left right rules visible,
      fun agree => missing fun slot member => (realizes left right rules visible ok slot).mp (agree slot member)⟩

#print axioms closed
#print axioms realizes
#print axioms conflict_iff

end HiddenKeys.Dependency.Guarded.Profiles.Closure
