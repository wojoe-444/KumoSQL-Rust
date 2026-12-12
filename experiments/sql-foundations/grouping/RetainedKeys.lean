import HiddenKeys

namespace HiddenKeys.Retained

variable {Key Tuple Cell Slot Result : Type}
  [DecidableEq Key] [DecidableEq Tuple] [DecidableEq Cell]

def reduced (read : Slot → Tuple → Cell) (slots : List Slot) (row : Key × Tuple) :=
  (row.1, slots.map fun slot => read slot row.2)

def augment (read : Slot → Tuple → Cell) (slots : List Slot) (row : Key × Tuple) :=
  (reduced read slots row, row)

theorem augmented (read : Slot → Tuple → Cell) (slots : List Slot) (rows : List (Key × Tuple)) :
    dedup (rows.map (augment read slots)) = (dedup rows).map (augment read slots) := by
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    have hit : augment read slots row ∈ rest.map (augment read slots) ↔ row ∈ rest := by
      constructor
      · intro found
        obtain ⟨other, inside, equal⟩ := List.mem_map.mp found
        have same : other = row := congrArg Prod.snd equal
        exact same ▸ inside
      · exact fun inside => List.mem_map_of_mem inside
    simp only [List.map_cons, dedup, hit, ih]
    split <;> rfl

def Preserves (read : Slot → Tuple → Cell) (rows : List (Key × Tuple))
    (project : Key → Result) (slots : List Slot) : Prop :=
  List.Perm ((dedup rows).map fun row => project row.1)
    ((dedup (rows.map (reduced read slots))).map fun row => project row.1)

def safe (read : Slot → Tuple → Cell) (rows : List (Key × Tuple)) (slots : List Slot) : Bool :=
  (witness (rows.map (augment read slots))).isNone

theorem safe_iff (read : Slot → Tuple → Cell) (rows : List (Key × Tuple))
    (project : Key → Result) (slots : List Slot) :
    safe read rows slots = true ↔ Preserves read rows project slots := by
  rw [safe, Option.isNone_iff_eq_none, clean, ← exactLaw (fun row => project row.1)]
  unfold Agree Preserves
  rw [augmented]
  simp only [List.map_map]
  rfl

def choices : List Slot → List (List Slot)
  | [] => [[]]
  | slot :: rest =>
    let smaller := choices rest
    smaller ++ smaller.map (slot :: ·)

theorem choices_iff (slots candidates : List Slot) :
    slots ∈ choices candidates ↔ slots.Sublist candidates := by
  constructor
  · induction candidates generalizing slots with
    | nil => simp [choices]
    | cons slot rest ih =>
      rw [choices, List.mem_append, List.mem_map]
      rintro (inside | ⟨tail, inside, rfl⟩)
      · exact (ih _ inside).cons slot
      · exact (ih _ inside).cons₂ slot
  · intro sub
    induction sub with
    | slnil => simp [choices]
    | cons _ _ ih => rw [choices]; exact List.mem_append_left _ ih
    | cons₂ _ _ ih => rw [choices]; exact List.mem_append_right _ (List.mem_map_of_mem ih)

def discover (read : Slot → Tuple → Cell) (rows : List (Key × Tuple)) (candidates : List Slot) :=
  (choices candidates).filter fun slots => safe read rows slots &&
    (choices slots).all fun smaller => decide (slots.length ≤ smaller.length) ||
      !safe read rows smaller

theorem discover_iff (read : Slot → Tuple → Cell) (rows : List (Key × Tuple))
    (project : Key → Result) (slots candidates : List Slot) :
    slots ∈ discover read rows candidates ↔ slots.Sublist candidates ∧
      Preserves read rows project slots ∧
      ∀ smaller : List Slot, smaller.Sublist slots → smaller.length < slots.length →
        ¬ Preserves read rows project smaller := by
  simp [discover, choices_iff, List.all_eq_true, ← safe_iff read rows project]
  grind

private abbrev Nullable := Option Int
private abbrev Triple := Nullable × Nullable × Nullable

private def column (slot : Fin 3) (tuple : Triple) : Nullable :=
  match slot with
  | 0 => tuple.1
  | 1 => tuple.2.1
  | 2 => tuple.2.2

private def mixed : List (Nullable × Triple) :=
  [(none, none, none, none), (none, some 1, none, some 1),
   (some 1, none, none, none), (some 1, some 1, some 1, none)]

#guard discover column mixed [0, 1, 2] == [[1, 2], [0]]
#guard discover column mixed [1] == []
#guard discover column mixed [0, 2] == [[0]]
#guard discover column (mixed ++ mixed) [0, 1, 2] == [[1, 2], [0]]
#guard discover column (mixed.take 1) [0, 1, 2] == [[]]
#guard discover column (mixed.take 0) [] == [[]]

#print axioms augmented
#print axioms safe_iff
#print axioms choices_iff
#print axioms discover_iff

end HiddenKeys.Retained
