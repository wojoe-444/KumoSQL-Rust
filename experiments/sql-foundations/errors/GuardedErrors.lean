import NullTruth

/-!
Lane E of #201. Pure, deterministic predicates; one undifferentiated error aborts
the bag. Branch arguments denote possible outcomes, not an execution trace.
`guarded` models an explicit conditional, `eagerAnd` a both-operands plan.
Neither definition prescribes an engine's evaluation order for ordinary AND.
-/

namespace JoinTrial.GuardedErrors

open JoinTrial.NullTruth

abbrev Eval := Option Truth

def selectBranch (test yes no : Eval) : Eval :=
  match test with
  | none => none
  | some .isTrue => yes
  | some .isFalse | some .unknown => no

theorem select_some (test : Truth) (yes no : Eval) :
    selectBranch (some test) yes no = if holds test then yes else no := by
  cases test <;> rfl

theorem select_error_iff (test yes no : Eval) :
    selectBranch test yes no = none ↔
      test = none ∨ (test = some .isTrue ∧ yes = none) ∨
        ((test = some .isFalse ∨ test = some .unknown) ∧ no = none) := by
  cases test with
  | none => simp [selectBranch]
  | some truth => cases truth <;> simp [selectBranch]

variable {Row : Type}

def guarded (gate body : Row → Eval) (row : Row) : Eval :=
  selectBranch (gate row) (body row) (some .isFalse)

def eagerAnd (gate body : Row → Eval) (row : Row) : Eval :=
  match gate row, body row with
  | some left, some right => some (and3 left right)
  | _, _ => none

def keeps (value : Eval) : Bool := value.any holds

abbrev Fails (pred : Row → Eval) (rows : List Row) : Prop :=
  (rows.any fun row => (pred row).isNone) = true

def whereBag (pred : Row → Eval) (rows : List Row) : Option (List Row) :=
  if Fails pred rows then none else some (rows.filter fun row => keeps (pred row))

def SameBag : Option (List Row) → Option (List Row) → Prop
  | none, none => True
  | some left, some right => left.Perm right
  | _, _ => False

theorem fails_iff (pred : Row → Eval) (rows : List Row) :
    Fails pred rows ↔ ∃ row ∈ rows, pred row = none := by
  simp only [Fails, List.any_eq_true, Option.isNone_iff_eq_none]

theorem whereBag_perm (pred : Row → Eval) {left right : List Row} (perm : left.Perm right) :
    SameBag (whereBag pred left) (whereBag pred right) := by
  have same : Fails pred left ↔ Fails pred right := by simp only [fails_iff, perm.mem_iff]
  unfold whereBag
  by_cases bad : Fails pred left
  · rw [if_pos bad, if_pos (same.mp bad)]
    trivial
  · rw [if_neg bad, if_neg (mt same.mpr bad)]
    exact perm.filter _

theorem whereBag_total (pred : Row → Truth) (rows : List Row) :
    whereBag (fun row => some (pred row)) rows =
      some (rows.filter fun row => holds (pred row)) := by
  simp [whereBag, keeps]

theorem whereBag_hits (child : Key) (parents : List Parent) :
    whereBag (fun parent => some (eq3 child parent.key)) parents = some (hits child parents) := by
  rw [whereBag_total, hits_eq_filter]

theorem eagerAnd_total (gate body : Row → Truth) (rows : List Row) :
    whereBag (eagerAnd (fun row => some (gate row)) (fun row => some (body row))) rows =
      some ((rows.filter fun row => holds (gate row)).filter fun row => holds (body row)) := by
  exact (whereBag_total (fun row => and3 (gate row) (body row)) rows).trans
    (congrArg some (where_and gate body rows))

theorem guarded_error_iff (gate body : Row → Eval) (row : Row) :
    guarded gate body row = none ↔
      gate row = none ∨ (gate row = some .isTrue ∧ body row = none) := by
  simp [guarded, select_error_iff]

theorem keeps_true_iff (value : Eval) : keeps value = true ↔ value = some .isTrue := by
  cases value with
  | none => simp [keeps]
  | some truth => cases truth <;> simp [keeps, holds]

theorem keeps_guarded (gate body : Row → Eval) (row : Row) :
    keeps (guarded gate body row) = (keeps (gate row) && keeps (body row)) := by
  unfold guarded
  cases gate row with
  | none => rfl
  | some truth => cases truth <;> rfl

theorem keeps_eagerAnd (gate body : Row → Eval) (row : Row) :
    keeps (eagerAnd gate body row) = (keeps (gate row) && keeps (body row)) := by
  unfold eagerAnd
  cases gate row <;> cases body row <;> simp [keeps, holds_and3]

theorem guarded_sequential (gate body : Row → Eval) (rows : List Row) :
    whereBag (guarded gate body) rows = (whereBag gate rows).bind (whereBag body) := by
  have errors : Fails (guarded gate body) rows ↔
      Fails gate rows ∨ Fails body (rows.filter fun row => keeps (gate row)) := by
    simp only [fails_iff, guarded_error_iff, List.mem_filter, keeps_true_iff,
      and_or_left, exists_or, and_assoc]
  unfold whereBag
  by_cases first : Fails gate rows
  · rw [if_pos (errors.mpr (.inl first)), if_pos first]; rfl
  · rw [if_neg first, Option.bind_some]
    simp only [first, false_or] at errors
    simp only [errors, List.filter_filter, keeps_guarded, Bool.and_comm]

theorem sameBag_iff_of_keeps {left right : Row → Eval}
    (same : ∀ row, keeps (left row) = keeps (right row)) (rows : List Row) :
    SameBag (whereBag left rows) (whereBag right rows) ↔ (Fails left rows ↔ Fails right rows) := by
  unfold whereBag
  have equal := List.filter_congr (l := rows) (p := fun row => keeps (left row))
    (q := fun row => keeps (right row)) (fun row _ => same row)
  rw [equal]
  split <;> split <;> rename_i first second
  · exact ⟨fun _ => iff_of_true first second, fun _ => trivial⟩
  · exact ⟨False.elim, fun equiv => second (equiv.mp first)⟩
  · exact ⟨False.elim, fun equiv => first (equiv.mpr second)⟩
  · exact ⟨fun _ => iff_of_false first second, fun _ => List.Perm.refl _⟩

theorem sameBag_all_iff_of_keeps {left right : Row → Eval}
    (same : ∀ row, keeps (left row) = keeps (right row)) :
    (∀ rows, SameBag (whereBag left rows) (whereBag right rows)) ↔
      ∀ row, left row = none ↔ right row = none := by
  simp only [sameBag_iff_of_keeps same, fails_iff]
  constructor
  · intro equiv row
    simpa using equiv [row]
  · intro pointwise rows
    simp only [pointwise]

def Exposed (gate body : Row → Eval) (row : Row) : Prop :=
  (gate row = some .isFalse ∨ gate row = some .unknown) ∧ body row = none

theorem eager_error_iff (gate body : Row → Eval) (row : Row) :
    eagerAnd gate body row = none ↔ guarded gate body row = none ∨ Exposed gate body row := by
  rw [guarded_error_iff]
  unfold eagerAnd Exposed
  cases gate row with
  | none => simp
  | some truth => cases truth <;> cases body row <;> simp

theorem hoist_iff (gate body : Row → Eval) (rows : List Row) :
    SameBag (whereBag (guarded gate body) rows) (whereBag (eagerAnd gate body) rows) ↔
      Fails (guarded gate body) rows ∨ (∀ row ∈ rows, ¬ Exposed gate body row) := by
  rw [sameBag_iff_of_keeps (fun row =>
    (keeps_guarded gate body row).trans (keeps_eagerAnd gate body row).symm)]
  have moved : Fails (eagerAnd gate body) rows ↔
      Fails (guarded gate body) rows ∨ ∃ row ∈ rows, Exposed gate body row := by
    simp only [fails_iff, eager_error_iff, and_or_left, exists_or]
  rw [moved]
  constructor
  · intro same
    by_cases bad : Fails (guarded gate body) rows
    · exact .inl bad
    · exact .inr fun row mem exposed => bad (same.mpr (.inr ⟨row, mem, exposed⟩))
  · intro safe
    refine ⟨Or.inl, ?_⟩
    rintro (bad | ⟨row, mem, exposed⟩)
    · exact bad
    · exact safe.resolve_right fun clean => clean row mem exposed

theorem hoist_all_iff (gate body : Row → Eval) :
    (∀ rows, SameBag (whereBag (guarded gate body) rows) (whereBag (eagerAnd gate body) rows)) ↔
      ∀ row, ¬ Exposed gate body row := by
  simp only [hoist_iff]
  constructor
  · intro safe row exposed
    rcases safe [row] with failed | clean
    · simp only [fails_iff, List.mem_singleton, exists_eq_left, guarded_error_iff] at failed
      rcases exposed.1 with rejected | rejected <;> simp [rejected] at failed
    · exact clean row (by simp) exposed
  · exact fun clean _ => .inr (fun row _ => clean row)

theorem swap_iff (gate body : Row → Eval) (rows : List Row) :
    SameBag ((whereBag gate rows).bind (whereBag body))
      ((whereBag body rows).bind (whereBag gate)) ↔
    ((∃ row ∈ rows, gate row = none ∨ (gate row = some .isTrue ∧ body row = none)) ↔
     (∃ row ∈ rows, body row = none ∨ (body row = some .isTrue ∧ gate row = none))) := by
  rw [← guarded_sequential, ← guarded_sequential,
    sameBag_iff_of_keeps (fun row => by simp only [keeps_guarded, Bool.and_comm])]
  simp only [fails_iff, guarded_error_iff]

theorem swap_all_iff (gate body : Row → Eval) :
    (∀ rows, SameBag ((whereBag gate rows).bind (whereBag body))
      ((whereBag body rows).bind (whereBag gate))) ↔
    ∀ row, ¬ Exposed gate body row ∧ ¬ Exposed body gate row := by
  simp only [← guarded_sequential]
  rw [sameBag_all_iff_of_keeps (fun row => by simp only [keeps_guarded, Bool.and_comm])]
  apply forall_congr'
  intro row
  simp only [guarded_error_iff, Exposed]
  cases gate row with
  | none =>
    cases body row with
    | none => simp
    | some truth => cases truth <;> simp
  | some truth => cases truth <;> cases body row <;> simp

namespace Controls

theorem unknown_not_error :
    whereBag (fun _ : Unit => some .unknown) [()] = some [] ∧
    whereBag (fun _ : Unit => none) [()] = none := ⟨rfl, rfl⟩

theorem branch_selection :
    selectBranch (some (eq3 none none)) none (some .isTrue) = some .isTrue ∧
    selectBranch (some .isTrue) (some .unknown) none = some .unknown ∧
    selectBranch none (some .isTrue) (some .isTrue) = none := ⟨rfl, rfl, rfl⟩

def matchesZero (key : Key) : Eval := some (eq3 key (some 0))

def partialTest : Key → Eval
  | some 0 => some .isTrue
  | _ => none

theorem protected_duplicates :
    whereBag (guarded matchesZero partialTest) [some 0, none, some 1, some 0] =
      some [some 0, some 0] := rfl

theorem false_not_protection_for_eager :
    ¬ SameBag (whereBag (guarded matchesZero partialTest) [some 1])
      (whereBag (eagerAnd matchesZero partialTest) [some 1]) := fun impossible => impossible

theorem unknown_not_protection_for_eager :
    ¬ SameBag (whereBag (guarded matchesZero partialTest) [none])
      (whereBag (eagerAnd matchesZero partialTest) [none]) := fun impossible => impossible

theorem scalar_not_where :
    guarded matchesZero (fun _ => some .isTrue) none = some .isFalse ∧
    eagerAnd matchesZero (fun _ => some .isTrue) none = some .unknown := ⟨rfl, rfl⟩

theorem selected_error_masks_exposure :
    Exposed matchesZero (fun _ => none) none ∧
    SameBag (whereBag (guarded matchesZero (fun _ => none)) [none, some 0])
      (whereBag (eagerAnd matchesZero (fun _ => none)) [none, some 0]) :=
  ⟨⟨.inr rfl, rfl⟩, trivial⟩

theorem reverse_swap_hazard :
    ¬ SameBag ((whereBag partialTest [none]).bind (whereBag matchesZero))
      ((whereBag matchesZero [none]).bind (whereBag partialTest)) := fun impossible => impossible

def failOn (target row : Bool) : Eval := if row == target then none else some .isFalse

theorem disjoint_errors_mask_swap :
    SameBag (whereBag (guarded (failOn true) (failOn false)) [true, false])
      (whereBag (guarded (failOn false) (failOn true)) [true, false]) ∧
    ¬ SameBag (whereBag (guarded (failOn true) (failOn false)) [true])
      (whereBag (guarded (failOn false) (failOn true)) [true]) :=
  ⟨trivial, fun impossible => impossible⟩

end Controls

#print axioms select_some
#print axioms select_error_iff
#print axioms fails_iff
#print axioms whereBag_perm
#print axioms whereBag_total
#print axioms whereBag_hits
#print axioms eagerAnd_total
#print axioms guarded_error_iff
#print axioms keeps_true_iff
#print axioms keeps_guarded
#print axioms keeps_eagerAnd
#print axioms guarded_sequential
#print axioms sameBag_iff_of_keeps
#print axioms sameBag_all_iff_of_keeps
#print axioms eager_error_iff
#print axioms hoist_iff
#print axioms hoist_all_iff
#print axioms swap_iff
#print axioms swap_all_iff
#print axioms Controls.unknown_not_error
#print axioms Controls.branch_selection
#print axioms Controls.protected_duplicates
#print axioms Controls.false_not_protection_for_eager
#print axioms Controls.unknown_not_protection_for_eager
#print axioms Controls.scalar_not_where
#print axioms Controls.selected_error_masks_exposure
#print axioms Controls.reverse_swap_hazard
#print axioms Controls.disjoint_errors_mask_swap

end JoinTrial.GuardedErrors
