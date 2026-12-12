import Darwin
import Rows

namespace Foundation

open JoinTrial.NullTruth (holds)

abbrev Table (Payload : Type) := List (Key × Payload)

variable {Probe First Second Third : Type}

def keys (rows : Table First) : RightBag := projectRows Prod.fst rows

def supported (rows : Table First) (key : Int) : Prop :=
  ∃ row ∈ rows, row.1 = some key

def Supports (lhs : Table First) (rhs : Table Second) : Prop :=
  ∀ key, supported lhs key → supported rhs key

theorem darwin_eq (lhs rhs : Key) : holds (eq3 lhs rhs) = sqlEq lhs rhs := by
  cases lhs <;> cases rhs <;> simp [eq3, sqlEq, holds]
  split <;> simp_all

theorem match_count (key : Key) (rows : Table First) :
    (matchesFor Prod.fst key rows).length = hits key (keys rows) := by
  simp only [matchesFor, select, darwin_eq, hits, keys, projectRows, List.filter_map,
    Function.comp_def, List.length_map]

theorem hit_support (rows : Table First) (key : Int) :
    hits (some key) (keys rows) > 0 ↔ supported rows key := by
  rw [← match_count, GT.gt, List.length_pos_iff_exists_mem]
  simp [matchesFor, select, List.mem_filter, eq3_true, supported]

theorem inclusion (lhs : Table First) (rhs : Table Second) :
    Supports lhs rhs ↔ Included (keys lhs) (keys rhs) := by
  constructor
  · intro guard key present
    cases key with
    | none => simp [hits, sqlEq] at present
    | some key => exact (hit_support rhs key).mpr (guard key ((hit_support lhs key).mp present))
  · intro guard key present
    exact (hit_support rhs key).mp (guard _ ((hit_support lhs key).mpr present))

def sumRows (lhs : Table First) (rhs : Table Second) : Table (Sum First Second) :=
  unionAll (projectRows (fun row => (row.1, .inl row.2)) lhs)
    (projectRows (fun row => (row.1, .inr row.2)) rhs)

def productRows (lhs : Table First) (rhs : Table Second) :
    Table (First × Option (Key × Second)) :=
  projectRows (fun row => (row.1.1, row.1.2, row.2)) (innerJoin Prod.fst Prod.fst lhs rhs)

theorem keys_sum (lhs : Table First) (rhs : Table Second) :
    keys (sumRows lhs rhs) = keys lhs ++ keys rhs := by
  simp only [sumRows, keys, projectRows, unionAll, List.map_append, List.map_map,
    Function.comp_def]

theorem keys_product (lhs : Table First) (rhs : Table Second) :
    keys (productRows lhs rhs) = pairs (keys lhs) (keys rhs) := by
  unfold keys productRows projectRows innerJoin pairs
  rw [List.map_map, List.map_flatMap, List.flatMap_map]
  congr 1
  funext probe
  exact (inner_project Prod.fst Prod.fst Prod.fst probe rhs).trans
    (congrArg (fun count => List.replicate count probe.1) (match_count probe.1 rhs))

theorem sum_support (lhs : Table First) (rhs : Table Second) (key : Int) :
    supported (sumRows lhs rhs) key ↔ supported lhs key ∨ supported rhs key := by
  simp only [← hit_support, keys_sum, hits_append]
  omega

theorem product_support (lhs : Table First) (rhs : Table Second) (key : Int) :
    supported (productRows lhs rhs) key ↔ supported lhs key ∧ supported rhs key := by
  simp only [← hit_support, keys_product, hits_pairs, positive_product]

theorem child_support (first : Table First) (second : Table Second) (third : Table Third)
    (firstThird : Supports first third) (secondFirst : Supports second first) :
    Supports (sumRows first second) (productRows first third) ∧
    Supports (productRows first third) (sumRows first second) := by
  simp only [Supports, sum_support, product_support]
  constructor
  · intro key present
    have inFirst := present.elim id (secondFirst key)
    exact ⟨inFirst, firstThird key inFirst⟩
  · exact fun _ present => .inl present.1

variable (probes : Table Probe)

def innerPayloads (parents : Table First) : List Probe :=
  projectRows (fun row => row.1.2) (innerJoin Prod.fst Prod.fst probes parents)

def leftPayloads (parents : Table First) : List Probe :=
  projectRows (fun row => row.1.2) (leftJoin Prod.fst Prod.fst probes parents)

theorem darwin_inner (parents : Table First) :
    innerPayloads probes parents = project probes (fun key => inner (hits key (keys parents))) := by
  unfold innerPayloads projectRows innerJoin project inner
  rw [List.map_flatMap]
  congr 1
  funext probe
  simp only [← match_count]
  exact inner_project Prod.fst Prod.fst Prod.snd probe parents

theorem darwin_left (parents : Table First) :
    leftPayloads probes parents = project probes (fun key => outer (hits key (keys parents))) := by
  unfold leftPayloads projectRows leftJoin project outer
  rw [List.map_flatMap]
  congr 1
  funext probe
  simp only [← match_count]
  exact left_project Prod.fst Prod.fst Prod.snd probe parents

def branches (lhs : Table First) (rhs : Table Second) : List Probe :=
  unionAll (innerPayloads probes lhs) (leftPayloads probes rhs)

theorem branch_perm (lhs : Table First) (rhs : Table Second) :
    (branches probes lhs rhs).Perm (project probes fun key =>
      inner (hits key (keys lhs)) + outer (hits key (keys rhs))) := by
  rw [branches, darwin_inner, darwin_left]
  unfold project
  simp only [← List.replicate_append_replicate]
  exact interleave probes _ _

theorem seed_rows (first : Table First) (second : Table Second)
    (forward : Supports first second) (backward : Supports second first) :
    (branches probes first second).Perm (branches probes second first) := by
  apply (branch_perm probes first second).trans
  rw [seedBag probes _ _ ((inclusion _ _).mp forward) ((inclusion _ _).mp backward)]
  exact (branch_perm probes second first).symm

theorem child_rows (first : Table First) (second : Table Second) (third : Table Third)
    (firstThird : Supports first third) (secondFirst : Supports second first) :
    (branches probes (sumRows first second) (productRows first third)).Perm
      (branches probes (productRows first third) (sumRows first second)) := by
  apply (branch_perm probes _ _).trans
  apply List.Perm.trans _ (branch_perm probes _ _).symm
  simp only [keys_sum, keys_product]
  rw [childBag probes _ _ _ ((inclusion _ _).mp firstThird) ((inclusion _ _).mp secondFirst)]

end Foundation
