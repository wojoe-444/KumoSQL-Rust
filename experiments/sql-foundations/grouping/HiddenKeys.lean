import Std

namespace HiddenKeys

variable {Visible Hidden Output : Type} [DecidableEq Visible] [DecidableEq Hidden]

def dedup {Value : Type} [DecidableEq Value] : List Value → List Value
  | [] => []
  | row :: rest => if row ∈ rest then dedup rest else row :: dedup rest

def Determines (rows : List (Visible × Hidden)) : Prop :=
  ∀ first ∈ rows, ∀ second ∈ rows, first.1 = second.1 → first = second

omit [DecidableEq Visible] [DecidableEq Hidden] in
theorem extend (row : Visible × Hidden) (rest : List (Visible × Hidden)) :
    Determines (row :: rest) ↔ Determines rest ∧ (row.1 ∈ rest.map Prod.fst → row ∈ rest) := by
  constructor
  · intro valid
    refine ⟨fun first inside second next => valid first (by simp [inside]) second (by simp [next]), ?_⟩
    intro hit
    obtain ⟨other, inside, same⟩ := List.mem_map.mp hit
    exact valid other (by simp [inside]) row (by simp) same ▸ inside
  · rintro ⟨valid, covered⟩ first inside second next same
    rcases List.mem_cons.mp inside with rfl | left <;> rcases List.mem_cons.mp next with rfl | right
    · rfl
    · exact valid _ (covered (List.mem_map.mpr ⟨_, right, same.symm⟩)) _ right same
    · exact valid _ left _ (covered (List.mem_map.mpr ⟨_, left, same⟩)) same
    · exact valid _ left _ right same

theorem lengths (rows : List (Visible × Hidden)) :
    (dedup (rows.map Prod.fst)).length ≤ (dedup rows).length ∧
    ((dedup rows).length = (dedup (rows.map Prod.fst)).length ↔ Determines rows) := by
  induction rows with
  | nil => simp [dedup, Determines]
  | cons row rest ih =>
    rw [extend, List.map_cons]
    simp only [dedup]
    by_cases full : row ∈ rest
    · have hit := List.mem_map_of_mem (f := Prod.fst) full
      simpa [full, hit] using ih
    · by_cases hit : row.1 ∈ rest.map Prod.fst
      · simp [full, hit]
        omega
      · simpa [full, hit] using ih

theorem commute {rows : List (Visible × Hidden)} (valid : Determines rows) :
    (dedup rows).map Prod.fst = dedup (rows.map Prod.fst) := by
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    obtain ⟨tail, covered⟩ := (extend row rest).mp valid
    have hit : row.1 ∈ rest.map Prod.fst ↔ row ∈ rest :=
      ⟨covered, fun inside => List.mem_map_of_mem inside⟩
    simp only [List.map_cons, dedup]
    by_cases full : row ∈ rest <;> simp [hit, full, ih tail]

def Agree (project : Visible → Output) (rows : List (Visible × Hidden)) : Prop :=
  List.Perm (((dedup rows).map Prod.fst).map project) ((dedup (rows.map Prod.fst)).map project)

theorem exactLaw (project : Visible → Output) (rows : List (Visible × Hidden)) :
    Agree project rows ↔ Determines rows := by
  constructor
  · intro same
    exact (lengths rows).2.mp (by simpa using List.Perm.length_eq same)
  · intro valid
    unfold Agree
    rw [commute valid]

def witness : List (Visible × Hidden) → Option (List (Visible × Hidden))
  | [] => none
  | row :: rest => if row ∈ rest then witness rest else
    match rest.find? (fun other => decide (other.1 = row.1)) with
    | some other => some [row, other]
    | none => witness rest

theorem clean (rows : List (Visible × Hidden)) : witness rows = none ↔ Determines rows := by
  induction rows with
  | nil => simp [witness, Determines]
  | cons row rest ih =>
    rw [witness, extend]
    split
    · rename_i full
      simp [ih, full]
    · rename_i absent
      split
      · rename_i other found
        have same := List.find?_some found
        have hit : row.1 ∈ rest.map Prod.fst := List.mem_map.mpr
          ⟨other, List.mem_of_find?_eq_some found, of_decide_eq_true same⟩
        simp [absent, hit]
      · rename_i missing
        have miss : row.1 ∉ rest.map Prod.fst := by
          intro hit
          obtain ⟨other, inside, same⟩ := List.mem_map.mp hit
          exact List.find?_eq_none.mp missing other inside (decide_eq_true same)
        simp [ih, miss]

theorem shrink (project : Visible → Output) {rows pair : List (Visible × Hidden)}
    (found : witness rows = some pair) :
    pair.Sublist rows ∧ pair.length = 2 ∧ ¬ Agree project pair := by
  induction rows with
  | nil => simp [witness] at found
  | cons row rest ih =>
    have liftTail (tail : witness rest = some pair) :=
      And.intro ((ih tail).1.cons row) (ih tail).2
    rw [witness] at found
    split at found
    · exact liftTail found
    · rename_i absent
      split at found
      · rename_i other matched
        cases found
        have inside := List.mem_of_find?_eq_some matched
        have test := List.find?_some matched
        have same : other.1 = row.1 := of_decide_eq_true test
        refine ⟨(List.singleton_sublist.mpr inside).cons₂ row, rfl, ?_⟩
        intro agree
        have equal := (exactLaw project _).mp agree other (by simp) row (by simp) same
        exact absent (equal ▸ inside)
      · exact liftTail found

theorem minimum (project : Visible → Output) (rows : List (Visible × Hidden))
    (fails : ¬ Agree project rows) : 2 ≤ rows.length := by
  cases result : witness rows with
  | none => exact False.elim (fails ((exactLaw project rows).mpr ((clean rows).mp result)))
  | some pair =>
    obtain ⟨sub, size, _⟩ := shrink project result
    exact size ▸ sub.length_le

private abbrev Nullable := Option Int × Option Int

private def firstNull : Nullable := (none, some 0)
private def secondNull : Nullable := (none, none)

#guard witness ([] : List Nullable) == none
#guard witness [firstNull, firstNull] == none
#guard witness [firstNull, (some 1, none), secondNull] == some [firstNull, secondNull]
#guard witness [firstNull, secondNull, firstNull] == some [secondNull, firstNull]
#guard witness ([(some 0, none), (some 0, some 1)] : List Nullable) != none

#print axioms extend
#print axioms lengths
#print axioms commute
#print axioms exactLaw
#print axioms clean
#print axioms shrink
#print axioms minimum

end HiddenKeys
