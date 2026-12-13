/-!
# Partition disjointness in UNION reasoning (#409)

Bags are lists of rows of arbitrary length; a row is a list of nullable values by
position. `UNION ALL` is concatenation and `DISTINCT` removes repeated rows, comparing
`NULL` equal to `NULL` as SQL `DISTINCT` does.

Two premises make `UNION ALL` equal `UNION DISTINCT`, and neither implies the other:

* **within-branch uniqueness**: every branch is unique on a projected key under null-safe
  matching (`Unique .nullSafe`), and
* **cross-branch separation** on the *same* projected key under the same matching
  (`Disjoint .nullSafe`), which is what a `disjoint_keys` fact states.

`unique_append` is the exact statement: a union is unique on a key iff each branch is and the
branches are disjoint on it. Separation on fewer key columns suffices (`disjoint_widen`), but
only for columns the union keeps, in the same output positions on both sides
(`disjoint_select`). A SQL-matching separation lets `NULL` keys meet across branches; it
counts only with non-null keys (`disjoint_nullSafe_of_sql`). The examples at the end are the
negative fixtures: each drops one premise and exhibits the duplicate `DISTINCT` removes.
-/

namespace UnionPartition

/-- A column value; `none` is SQL `NULL`. -/
abbrev Value := Option Nat

/-- A row: column values by position. -/
abbrev Row := List Value

/-- How key tuples with `NULL` compare. -/
inductive Matching
  | sql
  | nullSafe
  deriving DecidableEq

/-- Column `i` of a row. -/
def cell (r : Row) (i : Nat) : Value := r.getD i none

/-- The key tuple at positions `ks`, in order. -/
def proj (ks : List Nat) (r : Row) : List Value := ks.map (cell r)

/-- Tuple agreement. SQL `=` is `TRUE` only for equal tuples free of `NULL`; null-safe
agreement (`IS NOT DISTINCT FROM`, the `DISTINCT` reading) is equality. -/
def agrees : Matching → List Value → List Value → Bool
  | .sql, a, b => a == b && a.all Option.isSome
  | .nullSafe, a, b => a == b

/-- `unique(ks)`: no two occurrences agree on the key. Duplicate rows are two occurrences. -/
def Unique (m : Matching) (ks : List Nat) (rows : List Row) : Prop :=
  rows.Pairwise fun r s => agrees m (proj ks r) (proj ks s) = false

/-- `disjoint_keys`: no left key agrees with a right key, matched by position. -/
def Disjoint (m : Matching) (kl kr : List Nat) (left right : List Row) : Prop :=
  ∀ a ∈ left, ∀ b ∈ right, agrees m (proj kl a) (proj kr b) = false

instance (m : Matching) (ks : List Nat) (rows : List Row) : Decidable (Unique m ks rows) :=
  inferInstanceAs (Decidable (List.Pairwise _ rows))

instance (m : Matching) (kl kr : List Nat) (left right : List Row) :
    Decidable (Disjoint m kl kr left right) :=
  inferInstanceAs (Decidable (∀ a ∈ left, ∀ b ∈ right, _))

/-- `SELECT` of branch columns `sel` (by position) into the union's output order. -/
def select (sel : List Nat) (rows : List Row) : List Row := rows.map (proj sel)

/-- `UNION ALL`: both bags, duplicates kept. -/
def unionAll (left right : List Row) : List Row := left ++ right

/-- `DISTINCT`: one occurrence of each row (the last). Rows compare null-safely. -/
def distinct : List Row → List Row
  | [] => []
  | r :: rs => if r ∈ rs then distinct rs else r :: distinct rs

/-- The branch columns behind output key positions `ks` when a branch selects `sel`. -/
def through (sel ks : List Nat) : List Nat := ks.map fun k => sel.getD k 0

/-! ## Matching -/

theorem eq_of_agrees {m : Matching} {a b : List Value} (h : agrees m a b = true) : a = b := by
  cases m <;> simp_all [agrees]

theorem agrees_nullSafe_of_sql {a b : List Value} (h : agrees .sql a b = true) :
    agrees .nullSafe a b = true := by
  simp [agrees, eq_of_agrees h]

/-- With no `NULL` in the left tuple, the two readings agree. -/
theorem agrees_sql_of_nullSafe {a b : List Value} (nonnull : ∀ v ∈ a, v.isSome)
    (h : agrees .nullSafe a b = true) : agrees .sql a b = true := by
  simp only [agrees, beq_iff_eq] at h
  simp only [agrees, h, beq_self_eq_true, List.all_eq_true, Bool.true_and]
  exact fun v hv => nonnull v (h ▸ hv)

/-- Null-safe separation implies SQL separation. -/
theorem disjoint_sql_of_nullSafe {kl kr : List Nat} {left right : List Row}
    (h : Disjoint .nullSafe kl kr left right) : Disjoint .sql kl kr left right := by
  intro a ha b hb
  cases e : agrees .sql (proj kl a) (proj kr b)
  · rfl
  · simpa [h a ha b hb] using agrees_nullSafe_of_sql e

/-- SQL separation implies null-safe separation when every left key is free of `NULL`. -/
theorem disjoint_nullSafe_of_sql {kl kr : List Nat} {left right : List Row}
    (h : Disjoint .sql kl kr left right)
    (nonnull : ∀ a ∈ left, ∀ v ∈ proj kl a, v.isSome) :
    Disjoint .nullSafe kl kr left right := by
  intro a ha b hb
  cases e : agrees .nullSafe (proj kl a) (proj kr b)
  · rfl
  · simpa [h a ha b hb] using agrees_sql_of_nullSafe (nonnull a ha) e

/-- SQL uniqueness is null-safe uniqueness on a key free of `NULL`. -/
theorem unique_nullSafe_of_sql {ks : List Nat} {rows : List Row} (h : Unique .sql ks rows)
    (nonnull : ∀ r ∈ rows, ∀ v ∈ proj ks r, v.isSome) : Unique .nullSafe ks rows := by
  unfold Unique at *
  refine List.Pairwise.imp_of_mem ?_ h
  intro r s hr _ hrs
  cases e : agrees .nullSafe (proj ks r) (proj ks s)
  · rfl
  · simpa [hrs] using agrees_sql_of_nullSafe (nonnull r hr) e

/-! ## The union -/

/-- Exact: a union is unique on a key iff each branch is and the branches are separated on
it. Neither premise can be dropped. -/
theorem unique_append {m : Matching} {ks : List Nat} {left right : List Row} :
    Unique m ks (unionAll left right) ↔
      Unique m ks left ∧ Unique m ks right ∧ Disjoint m ks ks left right := by
  simp [Unique, Disjoint, unionAll, List.pairwise_append]

/-- Agreement on a key implies agreement on any of its columns. -/
theorem agrees_sub {m : Matching} {ds ks : List Nat} {r s : Row} (sub : ∀ d ∈ ds, d ∈ ks)
    (h : agrees m (proj ks r) (proj ks s) = true) :
    agrees m (proj ds r) (proj ds s) = true := by
  have same : ∀ k ∈ ks, cell r k = cell s k :=
    List.map_inj_left.mp (eq_of_agrees h)
  have eq : proj ds r = proj ds s :=
    List.map_inj_left.mpr fun d hd => same d (sub d hd)
  cases m with
  | nullSafe => simp [agrees, eq]
  | sql =>
    simp only [agrees, Bool.and_eq_true, beq_iff_eq, List.all_eq_true] at h ⊢
    refine ⟨eq, fun v hv => ?_⟩
    obtain ⟨d, hd, rfl⟩ := List.mem_map.mp hv
    exact h.2 _ (List.mem_map.mpr ⟨d, sub d hd, rfl⟩)

/-- Separation on some key columns separates on the whole key. -/
theorem disjoint_widen {m : Matching} {ds ks : List Nat} {left right : List Row}
    (sub : ∀ d ∈ ds, d ∈ ks) (h : Disjoint m ds ds left right) :
    Disjoint m ks ks left right := by
  intro a ha b hb
  cases e : agrees m (proj ks a) (proj ks b)
  · rfl
  · simpa [h a ha b hb] using agrees_sub sub e

/-- A key of each branch inside a larger key keeps it unique. -/
theorem unique_widen {m : Matching} {ds ks : List Nat} {rows : List Row}
    (sub : ∀ d ∈ ds, d ∈ ks) (h : Unique m ds rows) : Unique m ks rows := by
  refine List.Pairwise.imp (fun {r s} hd => ?_) h
  cases e : agrees m (proj ks r) (proj ks s)
  · rfl
  · simpa [hd] using agrees_sub sub e

/-- Reading output position `k` of a selected row reads branch column `sel[k]`. -/
theorem proj_select {sel ks : List Nat} (arity : ∀ k ∈ ks, k < sel.length) (r : Row) :
    proj ks (proj sel r) = proj (through sel ks) r := by
  simp only [proj, through, List.map_map]
  refine List.map_congr_left fun k hk => ?_
  simp [cell, List.getD_eq_getElem?_getD, arity k hk]

/-- Branch facts about the columns a union selects are facts about its output positions. -/
theorem unique_select {m : Matching} {sel ks : List Nat} {rows : List Row}
    (arity : ∀ k ∈ ks, k < sel.length) (h : Unique m (through sel ks) rows) :
    Unique m ks (select sel rows) := by
  unfold Unique select
  rw [List.pairwise_map]
  exact h.imp fun {r s} hrs => by rw [proj_select arity, proj_select arity]; exact hrs

/-- Separation of the columns both branches select into the **same** output positions. -/
theorem disjoint_select {m : Matching} {selL selR ks : List Nat} {left right : List Row}
    (arityL : ∀ k ∈ ks, k < selL.length) (arityR : ∀ k ∈ ks, k < selR.length)
    (h : Disjoint m (through selL ks) (through selR ks) left right) :
    Disjoint m ks ks (select selL left) (select selR right) := by
  intro x hx y hy
  obtain ⟨a, ha, rfl⟩ := List.mem_map.mp hx
  obtain ⟨b, hb, rfl⟩ := List.mem_map.mp hy
  rw [proj_select arityL, proj_select arityR]
  exact h a ha b hb

/-! ## `UNION ALL` against `UNION DISTINCT` -/

theorem mem_distinct {x : Row} : ∀ {rows : List Row}, x ∈ distinct rows ↔ x ∈ rows
  | [] => by simp [distinct]
  | r :: rs => by
    by_cases h : r ∈ rs
    · simp only [distinct, h, if_true, mem_distinct, List.mem_cons]
      constructor
      · exact Or.inr
      · rintro (rfl | hx)
        · exact h
        · exact hx
    · simp [distinct, h, mem_distinct]

theorem distinct_nodup : ∀ rows : List Row, (distinct rows).Nodup
  | [] => List.nodup_nil
  | r :: rs => by
    by_cases h : r ∈ rs
    · simpa [distinct, h] using distinct_nodup rs
    · simp only [distinct, if_neg h]
      exact List.nodup_cons.mpr ⟨fun m => h (mem_distinct.mp m), distinct_nodup rs⟩

theorem distinct_eq_self : ∀ {rows : List Row}, rows.Nodup → distinct rows = rows
  | [], _ => rfl
  | r :: rs, h => by
    obtain ⟨fresh, rest⟩ := List.nodup_cons.mp h
    simp [distinct, fresh, distinct_eq_self rest]

/-- `DISTINCT` changes a bag exactly when it has a repeated row. -/
theorem distinct_eq_self_iff {rows : List Row} : distinct rows = rows ↔ rows.Nodup :=
  ⟨fun h => h ▸ distinct_nodup rows, distinct_eq_self⟩

/-- A null-safe key rules out repeated rows. A SQL key does not (see `sql_key_nullable`). -/
theorem nodup_of_unique {ks : List Nat} {rows : List Row} (h : Unique .nullSafe ks rows) :
    rows.Nodup :=
  h.imp fun {r s} hrs hEq => by simp [hEq, agrees] at hrs

/-- The rewrite premise: within-branch null-safe uniqueness and null-safe separation on the
same key make `UNION ALL` equal `UNION DISTINCT`, as lists (hence as bags). -/
theorem unionAll_eq_distinct {ks : List Nat} {left right : List Row}
    (uniqueL : Unique .nullSafe ks left) (uniqueR : Unique .nullSafe ks right)
    (separated : Disjoint .nullSafe ks ks left right) :
    distinct (unionAll left right) = unionAll left right :=
  distinct_eq_self (nodup_of_unique (unique_append.mpr ⟨uniqueL, uniqueR, separated⟩))

/-- The shape the Rust union rule checks. Branches select `selL`/`selR` into the output; each
branch is unique on its columns behind output key `ks`; a disjoint-keys fact separates the
columns behind output positions `ds ⊆ ks`, on **both** sides through the same positions. -/
theorem partitioned_union {selL selR ks ds : List Nat} {left right : List Row}
    (arityL : ∀ k ∈ ks, k < selL.length) (arityR : ∀ k ∈ ks, k < selR.length)
    (sub : ∀ d ∈ ds, d ∈ ks)
    (uniqueL : Unique .nullSafe (through selL ks) left)
    (uniqueR : Unique .nullSafe (through selR ks) right)
    (separated : Disjoint .nullSafe (through selL ds) (through selR ds) left right) :
    distinct (unionAll (select selL left) (select selR right)) =
      unionAll (select selL left) (select selR right) :=
  unionAll_eq_distinct (unique_select arityL uniqueL) (unique_select arityR uniqueR)
    (disjoint_widen sub
      (disjoint_select (fun d hd => arityL d (sub d hd)) (fun d hd => arityR d (sub d hd))
        separated))

/-- The SQL-matching route: SQL keys and a SQL disjoint-keys fact, with non-null key columns,
reach the same conclusion. Without the non-null premises it fails (`sql_*` examples). -/
theorem unionAll_eq_distinct_sql {ks : List Nat} {left right : List Row}
    (uniqueL : Unique .sql ks left) (uniqueR : Unique .sql ks right)
    (separated : Disjoint .sql ks ks left right)
    (nonnullL : ∀ r ∈ left, ∀ v ∈ proj ks r, v.isSome)
    (nonnullR : ∀ r ∈ right, ∀ v ∈ proj ks r, v.isSome) :
    distinct (unionAll left right) = unionAll left right :=
  unionAll_eq_distinct (unique_nullSafe_of_sql uniqueL nonnullL)
    (unique_nullSafe_of_sql uniqueR nonnullR) (disjoint_nullSafe_of_sql separated nonnullL)

/-! ## Negative fixtures

Each fixture satisfies every premise but one, and `DISTINCT` changes the bag. Rows are
`[id, region]`. -/

namespace Fixture

def one : List Row := [[some 1, some 0]]
def oneUs : List Row := [[some 1, some 1]]
def twoTwice : List Row := [[some 2, some 1], [some 2, some 1]]
def nullKey : List Row := [[none, some 0]]
def nullKeyTwice : List Row := [[none, some 0], [none, some 0]]
def oneRegionTwo : List Row := [[some 1, some 2]]
def twoRegionOne : List Row := [[some 2, some 1]]
def idOne : List Row := [[some 1]]
def idTwo : List Row := [[some 2]]
def activeShard : List Row := [[some 1, some 0], [some 2, some 0], [none, some 0]]
def archiveShard : List Row := [[some 1, some 1], [some 2, some 1]]

end Fixture

open Fixture

/-- Duplicates inside a branch: separated, unique only on one side. -/
theorem duplicate_in_branch :
    Disjoint .nullSafe [0] [0] one twoTwice ∧ Unique .nullSafe [0] one ∧
      ¬ Unique .nullSafe [0] twoTwice ∧
      distinct (unionAll one twoTwice) ≠ unionAll one twoTwice := by
  decide

/-- Unique branches that are not separated. -/
theorem unseparated :
    Unique .nullSafe [0] one ∧ ¬ Disjoint .nullSafe [0] [0] one one ∧
      distinct (unionAll one one) ≠ unionAll one one := by
  decide

/-- A dropped key column: separated on `(id, region)`, but the union keeps only `id`. -/
theorem dropped_key :
    Disjoint .nullSafe [0, 1] [0, 1] one oneUs ∧ Unique .nullSafe [0] one ∧
      Unique .nullSafe [0] oneUs ∧
      distinct (unionAll (select [0] one) (select [0] oneUs)) ≠
        unionAll (select [0] one) (select [0] oneUs) := by
  decide

/-- A crossed key: `id` is separated, but the second branch selects `region` into the `id`
position. -/
theorem crossed_key :
    Disjoint .nullSafe [0] [0] oneRegionTwo twoRegionOne ∧ Unique .nullSafe [0] oneRegionTwo ∧
      Unique .nullSafe [1] twoRegionOne ∧
      distinct (unionAll (select [0, 1] oneRegionTwo) (select [1, 0] twoRegionOne)) ≠
        unionAll (select [0, 1] oneRegionTwo) (select [1, 0] twoRegionOne) := by
  decide

/-- SQL separation with `NULL` keys on both sides: SQL `=` never matches `NULL`, `DISTINCT`
does. The union is still SQL-unique. -/
theorem sql_separation_nullable :
    Disjoint .sql [0] [0] nullKey nullKey ∧ ¬ Disjoint .nullSafe [0] [0] nullKey nullKey ∧
      Unique .nullSafe [0] nullKey ∧ Unique .sql [0] (unionAll nullKey nullKey) ∧
      distinct (unionAll nullKey nullKey) ≠ unionAll nullKey nullKey := by
  decide

/-- A SQL key with two `NULL` keys in one branch. -/
theorem sql_key_nullable :
    Unique .sql [0] nullKeyTwice ∧ ¬ Unique .nullSafe [0] nullKeyTwice ∧
      Disjoint .nullSafe [0] [0] nullKeyTwice one ∧
      distinct (unionAll nullKeyTwice one) ≠ unionAll nullKeyTwice one := by
  decide

/-- Separation is not transitive: `a`–`b` and `b`–`c` separated, `a`–`c` not. -/
theorem not_transitive :
    Disjoint .nullSafe [0] [0] idOne idTwo ∧ Disjoint .nullSafe [0] [0] idTwo idOne ∧
      distinct (unionAll idOne (unionAll idTwo idOne)) ≠
        unionAll idOne (unionAll idTwo idOne) := by
  decide

/-- A positive fixture: partitioned by `region`, each branch unique on `id`, ids repeating
across branches. `(id, region)` is a key of the union and `DISTINCT` changes nothing. -/
theorem partition_column :
    Unique .nullSafe [0] activeShard ∧ Unique .nullSafe [0] archiveShard ∧
      Disjoint .nullSafe [1] [1] activeShard archiveShard ∧
      ¬ Disjoint .nullSafe [0] [0] activeShard archiveShard ∧
      Unique .nullSafe [0, 1] (unionAll activeShard archiveShard) ∧
      distinct (unionAll activeShard archiveShard) = unionAll activeShard archiveShard := by
  decide

end UnionPartition
