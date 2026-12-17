/- The canonical verdict of smt::static_proof_with.

   canonicalize_query runs a fixed sequence of steps. A step may refuse the
   query (CResult error) and may record premises (declared facts, USING,
   qualified names, routines, NaN, exact arithmetic). The verdict compares the
   two canonical forms and, on equality, reports the union of the recorded
   premises.

   The first part proves that this architecture is sound exactly when every
   step preserves the observation under the premises it records, and that a
   step merging distinguishable queries breaks it. The rest proves individual
   steps on list models of bags: constant propagation (pass 2), several
   relational rewrites, and why floating-point reductions must stay
   structural-only. Which concrete AST transformations Rust performs, and that
   each matches its model here, stays trusted. -/
namespace CanonicalForm

section Pipeline

variable {Q Db Out Prem : Type}

/-- One canonicalization step: a refusal or a new query with the premises it
    relies on. -/
abbrev Step (Q Prem : Type) := Q → Option (Q × List Prem)

/-- Run the steps in order, collecting premises; any refusal refuses all. -/
def run : List (Step Q Prem) → Q → Option (Q × List Prem)
  | [], q => some (q, [])
  | s :: rest, q => do
    let (q₁, p₁) ← s q
    let (q₂, p₂) ← run rest q₁
    return (q₂, p₁ ++ p₂)

/-- A step preserves the observation on every database meeting the premises
    it records. -/
def Preserves (sem : Q → Db → Out) (holds : Prem → Db → Prop) (s : Step Q Prem) : Prop :=
  ∀ q q' ps, s q = some (q', ps) → ∀ db, (∀ p ∈ ps, holds p db) → sem q' db = sem q db

theorem run_preserves {sem : Q → Db → Out} {holds : Prem → Db → Prop} :
    ∀ {steps : List (Step Q Prem)}, (∀ s ∈ steps, Preserves sem holds s) →
      ∀ {q c : Q} {ps : List Prem}, run steps q = some (c, ps) →
        ∀ db, (∀ p ∈ ps, holds p db) → sem c db = sem q db
  | [], _, q, c, ps, h, db, _ => by
    simp only [run, Option.some.injEq, Prod.mk.injEq] at h
    rw [h.1]
  | s :: rest, ok, q, c, ps, h, db, prem => by
    simp only [run, Option.bind_eq_bind, Option.bind_eq_some_iff, Option.pure_def,
      Option.some.injEq] at h
    obtain ⟨⟨q₁, p₁⟩, h₁, ⟨q₂, p₂⟩, h₂, e⟩ := h
    cases e
    rw [run_preserves (fun s' m => ok s' (List.mem_cons_of_mem _ m)) h₂ db
        (fun p m => prem p (List.mem_append_right _ m)),
      ok s (List.mem_cons_self ..) q q₁ p₁ h₁ db (fun p m => prem p (List.mem_append_left _ m))]

/-- VP-03.O11 and proof.canonical: equal canonical forms of two queries give
    equal observations on every database meeting the premises recorded on
    both sides. -/
theorem equal_forms {sem : Q → Db → Out} {holds : Prem → Db → Prop}
    {steps : List (Step Q Prem)} (ok : ∀ s ∈ steps, Preserves sem holds s)
    {l r c : Q} {pl pr : List Prem}
    (hl : run steps l = some (c, pl)) (hr : run steps r = some (c, pr))
    (db : Db) (prem : ∀ p ∈ pl ++ pr, holds p db) : sem l db = sem r db := by
  rw [← run_preserves ok hl db (fun p m => prem p (List.mem_append_left _ m)),
    run_preserves ok hr db (fun p m => prem p (List.mem_append_right _ m))]

end Pipeline

/-- ASCII case folding on character codes. -/
def lower (c : Nat) : Nat := if 65 ≤ c ∧ c ≤ 90 then c + 32 else c

/-- Negative control: a step that folds the case of string literals makes the
    forms of SELECT 'A' and SELECT 'a' equal although their results differ. -/
theorem case_fold_counterexample :
    let fold : Step (List Nat) Unit := fun q => some (q.map lower, [])
    let sem : List Nat → Unit → List Nat := fun q _ => q
    run [fold] [65] = run [fold] [97] ∧ sem [65] () ≠ sem [97] () ∧
      ¬Preserves sem (fun _ _ => True) fold := by
  refine ⟨by decide, by decide, fun h => ?_⟩
  have := h [65] [97] [] (by decide) () (by simp)
  exact absurd this (by decide)

/- Constant propagation (VP-03.O5, R-EXPR-11). Rust reads a column fixed by a
   WHERE conjunct `col = literal` or `col IS NULL` as that constant in the
   select list, only for declared INT64 columns and only without grouping,
   windows or aggregates. Rows are INT64 cells, NULL included. -/

abbrev Row := Nat → Option Int

/-- The row with column `c` read as `v`. -/
def fix (r : Row) (c : Nat) (v : Option Int) : Row := fun i => if i = c then v else r i

/-- The WHERE keeps a row only when every conjunct is TRUE. A conjunct
    `c = k` is TRUE exactly when the cell is the non-NULL integer `k`, and
    `c IS NULL` exactly when it is NULL. -/
def pins (r : Row) (c : Nat) (v : Option Int) : Bool := r c == v

theorem fix_pinned {r : Row} {c : Nat} {v : Option Int} (h : pins r c v = true) :
    fix r c v = r := by
  funext i
  unfold fix
  split
  · subst i; exact (beq_iff_eq.mp h).symm
  · rfl

/-- SELECT e FROM t WHERE c = v AND rest equals SELECT e[c := v] FROM ...
    for every projection e. -/
theorem propagate {β : Type} (rows : List Row) (c : Nat) (v : Option Int) (rest : Row → Bool)
    (e : Row → β) :
    (rows.filter fun r => pins r c v && rest r).map (fun r => e (fix r c v)) =
      (rows.filter fun r => pins r c v && rest r).map e := by
  apply List.map_congr_left
  intro r hr
  have := (List.mem_filter.mp hr).2
  simp only [Bool.and_eq_true] at this
  rw [fix_pinned this.1]

/-- Negative control: with an equality coarser than identity (a collation,
    or 0.0 = -0.0) the same substitution changes a projected value. Here
    values are character codes compared case-insensitively and the projection
    is the raw value: WHERE x = 'a' keeps 'A', which is not 'a'. -/
theorem coarse_equality_counterexample :
    let eq (x y : Nat) : Bool := lower x == lower y
    let rows : List Nat := [65]
    (rows.filter fun x => eq x 97) = [65] ∧
      (rows.filter fun x => eq x 97).map (fun _ => 97) ≠ (rows.filter fun x => eq x 97).map id := by
  decide

/- Relational rewrites (VP-03.O10). Bags are lists up to permutation. -/

section Rewrites

variable {α β : Type}

/-- R-REL-04: an inner join is the filtered product, so ON conjuncts can move
    to WHERE and inner joins flatten into one FROM list. -/
def innerJoin (on : α → β → Bool) (ls : List α) (rs : List β) : List (α × β) :=
  ls.flatMap fun l => (rs.filter (on l)).map fun r => (l, r)

def product (ls : List α) (rs : List β) : List (α × β) :=
  ls.flatMap fun l => rs.map fun r => (l, r)

theorem inner_flatten (on : α → β → Bool) (ls : List α) (rs : List β) :
    innerJoin on ls rs = (product ls rs).filter fun p => on p.1 p.2 := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [innerJoin, product, List.flatMap_cons, List.filter_append] at ih ⊢
    rw [ih, List.filter_map]
    rfl

/-- R-REL-16 (simplified): COUNT over a UNION ALL is the sum of the branch
    counts, and a filtered UNION ALL is the UNION ALL of filtered branches. -/
theorem union_count (a b : List α) (p : α → Bool) :
    ((a ++ b).filter p).length = (a.filter p).length + (b.filter p).length := by
  rw [List.filter_append, List.length_append]

/-- Sorting UNION ALL branches keeps the bag. -/
theorem union_comm (a b : List α) : (a ++ b).Perm (b ++ a) := List.perm_append_comm

/-- A stable sort by insertion, standing for any ORDER BY evaluation. -/
def insert (le : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if le x y then x :: y :: ys else y :: insert le x ys

def sort (le : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insert le x (sort le xs)

theorem insert_perm (le : α → α → Bool) (x : α) : ∀ l : List α, (insert le x l).Perm (x :: l)
  | [] => List.Perm.refl _
  | y :: ys => by
    unfold insert
    split
    · exact List.Perm.refl _
    · exact ((insert_perm le x ys).cons y).trans (List.Perm.swap x y ys)

/-- R-EXPR-13: ORDER BY without LIMIT keeps the bag. -/
theorem order_dropped (le : α → α → Bool) : ∀ l : List α, (sort le l).Perm l
  | [] => List.Perm.refl _
  | x :: xs => (insert_perm le x _).trans ((order_dropped le xs).cons x)

/-- Negative control: with a LIMIT the ORDER BY decides which rows survive. -/
theorem order_limit_counterexample :
    (sort (fun a b => decide (a ≤ b)) [2, 1]).take 1 ≠ [2, 1].take 1 := by decide

/-- DISTINCT as the first occurrence of each row. -/
def distinct [BEq α] : List α → List α
  | [] => []
  | x :: xs => x :: (distinct xs).filter (· != x)

theorem distinct_nodup [BEq α] [LawfulBEq α] :
    ∀ {l : List α}, l.Nodup → distinct l = l
  | [], _ => rfl
  | x :: xs, h => by
    simp only [distinct, List.nodup_cons] at h ⊢
    rw [distinct_nodup h.2, List.filter_eq_self.mpr]
    intro y hy
    simp only [bne_iff_ne, ne_eq]
    exact fun e => h.1 (e ▸ hy)

/-- R-REL-12 (redundant DISTINCT): when the output columns hold a key, the
    output rows are distinct and DISTINCT changes nothing. -/
theorem distinct_by_key [BEq β] [LawfulBEq β] (key : α → β) (out : α → β)
    (rows : List α) (unique : rows.Pairwise fun a b => key a ≠ key b)
    (holds : ∀ a b, out a = out b → key a = key b) :
    distinct (rows.map out) = rows.map out := by
  apply distinct_nodup
  rw [List.nodup_iff_pairwise_ne, List.pairwise_map]
  exact unique.imp fun h e => h (holds _ _ e)

/-- Negative control: without the key DISTINCT removes a duplicate. -/
theorem distinct_counterexample : distinct [1, 1] ≠ [1, 1] := by decide

/-- R-REL-11: GROUP BY without aggregates is DISTINCT over the keys. -/
def groupKeys [BEq β] (key : α → β) : List α → List β
  | [] => []
  | x :: xs => key x :: (groupKeys key xs).filter (· != key x)

theorem group_is_distinct [BEq β] (key : α → β) (rows : List α) :
    groupKeys key rows = distinct (rows.map key) := by
  induction rows with
  | nil => rfl
  | cons x xs ih => simp only [groupKeys, distinct, List.map_cons, ih]

/-- R-REL-10: a global aggregate over no rows returns one row: COUNT(*) is 0
    and SUM is NULL. -/
def sumOpt : List Int → Option Int
  | [] => none
  | x :: xs => some (x + (sumOpt xs).getD 0)

theorem aggregates_over_nothing (rows : List Int) :
    (rows.filter fun _ => false).length = 0 ∧ sumOpt (rows.filter fun _ => false) = none := by
  have e : rows.filter (fun _ => false) = [] := List.filter_eq_nil_iff.mpr (by simp)
  rw [e]
  exact ⟨rfl, rfl⟩

end Rewrites

/- Floating-point reductions (VP-03.O15). A model of rounded addition with
   spacing 4 above 8 shows that two reduction orders of the same bag can
   differ, while exact addition cannot. Rust therefore disables exact
   arithmetic and every fallback when a reduction may read FLOAT64. -/

def round (x : Int) : Int := if x < 8 then x else x / 4 * 4

def addRounded (acc x : Int) : Int := round (acc + x)

theorem reduction_order :
    [8, 1, 1, 1, 1].foldl addRounded 0 ≠ [1, 1, 1, 1, 8].foldl addRounded 0 ∧
      [8, 1, 1, 1, 1].foldl (· + ·) 0 = [1, 1, 1, 1, 8].foldl (· + ·) (0 : Int) ∧
      ([8, 1, 1, 1, 1] : List Int).Perm [1, 1, 1, 1, 8] := by
  refine ⟨by decide, by decide, by decide⟩

/-- The exact sum of a bag does not depend on the order of its rows. -/
theorem exact_sum_perm {a b : List Int} (h : a.Perm b) : a.sum = b.sum := by
  induction h with
  | nil => rfl
  | cons x _ ih => simp [ih]
  | swap x y l => simp only [List.sum_cons]; omega
  | trans _ _ ih₁ ih₂ => exact ih₁.trans ih₂

#print axioms run_preserves
#print axioms equal_forms
#print axioms case_fold_counterexample
#print axioms insert_perm
#print axioms fix_pinned
#print axioms propagate
#print axioms coarse_equality_counterexample
#print axioms inner_flatten
#print axioms union_count
#print axioms union_comm
#print axioms order_dropped
#print axioms order_limit_counterexample
#print axioms distinct_nodup
#print axioms distinct_by_key
#print axioms distinct_counterexample
#print axioms group_is_distinct
#print axioms aggregates_over_nothing
#print axioms reduction_order
#print axioms exact_sum_perm

end CanonicalForm
