import NullTruth

namespace Foundation

open JoinTrial.NullTruth (Truth holds)

variable {K L R S : Type}

def select (predicate : R → Truth) (rows : List R) : List R :=
  rows.filter fun row => holds (predicate row)

def projectRows (observe : R → S) (rows : List R) : List S := rows.map observe

def unionAll (lhs rhs : List R) : List R := lhs ++ rhs

abbrev Joined (L R : Type) := L × Option R

variable [DecidableEq K]

def eq3 : Option K → Option K → Truth
  | some lhs, some rhs => if lhs = rhs then .isTrue else .isFalse
  | _, _ => .unknown

theorem eq3_unknown (lhs rhs : Option K) :
    eq3 lhs rhs = .unknown ↔ lhs = none ∨ rhs = none := by
  cases lhs <;> cases rhs <;> simp [eq3]
  split <;> simp

theorem eq3_true (lhs rhs : Option K) :
    holds (eq3 lhs rhs) = true ↔ ∃ key, lhs = some key ∧ rhs = some key := by
  cases lhs <;> cases rhs <;> simp [eq3, holds]
  split <;> simp_all [eq_comm]

variable (probeKey : L → Option K) (parentKey : R → Option K)

def matchesFor (key : Option K) (rows : List R) : List R :=
  select (fun row => eq3 key (parentKey row)) rows

def innerRows (probe : L) (parents : List R) : List (Joined L R) :=
  (matchesFor parentKey (probeKey probe) parents).map fun parent => (probe, some parent)

def leftRows (probe : L) (parents : List R) : List (Joined L R) :=
  match innerRows probeKey parentKey probe parents with
  | [] => [(probe, none)]
  | rows => rows

def innerJoin (probes : List L) (parents : List R) : List (Joined L R) :=
  probes.flatMap fun probe => innerRows probeKey parentKey probe parents

def leftJoin (probes : List L) (parents : List R) : List (Joined L R) :=
  probes.flatMap fun probe => leftRows probeKey parentKey probe parents

theorem padded_iff (probe : L) (parents : List R) :
    (probe, none) ∈ leftRows probeKey parentKey probe parents ↔
      matchesFor parentKey (probeKey probe) parents = [] := by
  unfold leftRows innerRows
  cases matchesFor parentKey (probeKey probe) parents <;> simp

theorem inner_project (observe : L → S) (probe : L) (parents : List R) :
    (innerRows probeKey parentKey probe parents).map (fun row => observe row.1) =
      List.replicate (matchesFor parentKey (probeKey probe) parents).length (observe probe) := by
  simp only [innerRows, List.map_map, Function.comp_def, List.map_const']

theorem left_project (observe : L → S) (probe : L) (parents : List R) :
    (leftRows probeKey parentKey probe parents).map (fun row => observe row.1) =
      List.replicate (max 1 (matchesFor parentKey (probeKey probe) parents).length)
        (observe probe) := by
  unfold leftRows innerRows
  cases matchesFor parentKey (probeKey probe) parents with
  | nil => rfl
  | cons parent rest =>
    rw [List.length_cons, Nat.max_eq_right (Nat.succ_pos _)]
    simp only [List.map_cons, List.map_map, Function.comp_def, List.map_const',
      List.replicate_succ]

theorem interleave (rows : List L) (first second : L → List R) :
    (unionAll (rows.flatMap first) (rows.flatMap second)).Perm
      (rows.flatMap fun row => first row ++ second row) := by
  unfold unionAll
  induction rows with
  | nil => exact .nil
  | cons row rest ih =>
    simp only [List.flatMap_cons, List.append_assoc]
    apply List.Perm.append_left
    rw [← List.append_assoc]
    exact (List.perm_append_comm.append_right _).trans (by
      rw [List.append_assoc]
      exact ih.append_left _)

end Foundation
