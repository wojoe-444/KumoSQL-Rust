import Replay

namespace Prometheus.GroupRows

def representatives : List Order → List Order
  | [] => []
  | row :: rest =>
    if rest.any (fun other => other.customer == row.customer) then representatives rest
    else row :: representatives rest

def keys (rows : List Order) : List Cell :=
  (representatives rows).map Order.customer

theorem group_count (rows : List Order) (key : Cell) :
    (keys rows).count key = project rows .groupKey (.single key) := by
  simp only [project, keys]
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    by_cases same : row.customer = key
    · subst key
      cases hit : rest.any (fun other => other.customer == row.customer) <;>
        simp [representatives, hit, ih]
    · cases hit : rest.any (fun other => other.customer == row.customer) <;>
        simp [representatives, hit, ih, same]

theorem distinct_count (rows : List Order) (key : Cell) :
    (keys rows).count key = project rows .distinctKey (.single key) := by
  rw [group_count]
  exact groupLaw rows (fun row => row.customer == key)

theorem unique_bag (rows : List Order) (output : List Cell) :
    output.Perm (keys rows) ↔
      ∀ key, output.count key = project rows .distinctKey (.single key) := by
  simp only [List.perm_iff_count, distinct_count]

abbrev ScanRow := Nat → Cell

def bindColumns (groupCol outputCol : Nat) (row : ScanRow) : Order :=
  ⟨none, row groupCol, row outputCol, ""⟩

def grouped (groupCol outputCol : Nat) (input : List ScanRow) : List Cell :=
  (representatives (input.map (bindColumns groupCol outputCol))).map Order.amount

def distinctAt (column : Nat) (input : List ScanRow) (key : Cell) : Nat :=
  project (input.map (bindColumns column column)) .distinctKey (.single key)

theorem aligned (column : Nat) (input : List ScanRow) (key : Cell) :
    (grouped column column input).count key = distinctAt column input key := by
  unfold distinctAt grouped
  rw [← distinct_count, keys]
  suffices (representatives (input.map (bindColumns column column))).map Order.amount =
      (representatives (input.map (bindColumns column column))).map Order.customer by rw [this]
  induction input with
  | nil => rfl
  | cons row rest ih =>
    simp only [List.map_cons, representatives]
    split
    · exact ih
    · simp only [List.map_cons, ih, bindColumns]

theorem columns_iff (groupCol outputCol distinctCol : Nat) :
    (∀ input key, (grouped groupCol outputCol input).count key = distinctAt distinctCol input key) ↔
      groupCol = outputCol ∧ outputCol = distinctCol := by
  constructor
  · intro agrees
    let mark : ScanRow := fun index => if index = outputCol then some 0 else none
    have same : outputCol = distinctCol := by
      apply Classical.byContradiction
      intro different
      have witness := agrees [mark] none
      simp [grouped, distinctAt, representatives, bindColumns, project, mark, Ne.symm different] at witness
    subst distinctCol
    refine ⟨?_, rfl⟩
    apply Classical.byContradiction
    intro different
    have witness := agrees [fun _ => none, mark] none
    simp [grouped, distinctAt, representatives, bindColumns, project, mark, different] at witness
  · rintro ⟨rfl, rfl⟩
    exact aligned _

#print axioms aligned
#print axioms columns_iff

private def sample (key : Cell) : Order := ⟨none, key, none, ""⟩

#guard keys [] == []
#guard keys [sample none, sample none] == [none]
#guard keys [sample (some 0), sample none, sample (some 0)] == [none, some 0]
#guard keys [sample (some (-1)), sample (some 1)] == [some (-1), some 1]

#print axioms group_count
#print axioms distinct_count
#print axioms unique_bag

end Prometheus.GroupRows
