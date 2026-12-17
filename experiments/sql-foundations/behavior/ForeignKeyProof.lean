import FactsProof
import RelRewriteProof

/- Foreign keys and the other declared fact kinds (proof.facts, VP-03.O2).

   FactScope covers facts that stay true on every sub-bag of their table. A
   foreign key relates two tables: it stays true when child rows are removed
   but not when parent rows are, so FactScope's restriction argument does not
   apply to it. schema::ForeignKey is MATCH SIMPLE inclusion into the whole
   parent table, and canonical::foreign_key_match uses one to turn
   `child LEFT JOIN parent ON ...` into an INNER JOIN only when

   * the ON clause is a conjunction of `=` between a column of one preserved
     child alias and a column of the parent alias (key_equalities: any other
     conjunct refuses the rewrite, so no residual predicate filters parent
     rows),
   * each declared (child column, parent column) pair is consumed by exactly
     one conjunct and no conjunct is left over,
   * the parent alias is a base table whose catalog key is the foreign key's
     resolved parent, and the child alias's key declares the foreign key,
   * every foreign key column is declared NOT NULL.

   This module proves that under these conditions every child row has a
   match, so the LEFT JOIN equals the INNER JOIN, and shows by negative
   controls that each condition is needed. It also writes NOT NULL, column
   types, functional dependencies (null-safe and SQL matching) and row
   conditions as FactScope facts, so FactScope.usable_sound covers them on the
   rows an alias reads. That admitted facts are true of the data, that the
   catalog key names the relation the query reads (F-02), the join_comparison
   type guard and the AST reading of ON stay outside. -/
namespace ForeignFacts
open FactScope

/-- `=` on two cells: TRUE only when both are non-NULL and equal. -/
def sqlEq (a b : Option Int) : Bool := a.isSome && a == b

/-- An ON clause of column equalities between a child row and a parent row. -/
def onPairs (pairs : List (Nat × Nat)) (c p : Row) : Bool :=
  pairs.all fun q => sqlEq (c q.1) (p q.2)

structure ForeignKey where
  child : String
  cols : List Nat
  parent : String
  pcols : List Nat
  admitted : Bool

def ForeignKey.pairs (fk : ForeignKey) : List (Nat × Nat) := fk.cols.zip fk.pcols

/-- MATCH SIMPLE: a child row whose key columns are all non-NULL has a parent
    row with equal key values. -/
def ForeignKey.Holds (fk : ForeignKey) (child parent : List Row) : Prop :=
  ∀ r ∈ child, (∀ c ∈ fk.cols, r c ≠ none) → ∃ p ∈ parent, onPairs fk.pairs r p = true

/-- Admitted foreign keys are true of the tables they name. -/
def Sound (db : Db) (fk : ForeignKey) : Prop :=
  fk.admitted = true → fk.Holds (db fk.child) (db fk.parent)

/-- Removing or repeating child rows keeps a foreign key. -/
theorem holds_child {fk : ForeignKey} {ys parent : List Row} (h : fk.Holds ys parent)
    {xs : List Row} (sub : ∀ r ∈ xs, r ∈ ys) : fk.Holds xs parent :=
  fun r m nn => h r (sub r m) nn

/-- The order of the ON conjuncts does not matter. -/
theorem onPairs_perm {ps qs : List (Nat × Nat)} (h : ps.Perm qs) (c p : Row) :
    onPairs ps c p = onPairs qs c p := by
  unfold onPairs
  apply Bool.eq_iff_iff.mpr
  simp only [List.all_eq_true]
  exact ⟨fun k q m => k q (h.mem_iff.mpr m), fun k q m => k q (h.mem_iff.mp m)⟩

/-- NOT NULL as a FactScope fact. -/
def notNullFact (key : String) (cols : List Nat) (admitted : Bool) : Fact where
  key := key
  scope := []
  holds rows := ∀ r ∈ rows, ∀ c ∈ cols, r c ≠ none
  hereditary := by intro xs ys sub h r m; exact h r (sub.subset m)
  admitted := admitted

/-- The conditions foreign_key_match checks, for a LEFT JOIN whose left rows
    carry a preserved child row (`childOf`) and whose right side reads the
    parent alias `parentName` as a base table. -/
structure Usable (keys : List String) (child : Read) (parentName : String) (fk : ForeignKey)
    (on : List (Nat × Nat)) : Prop where
  admitted : fk.admitted = true
  childKey : BoundSchema.resolve keys child.name = some fk.child
  parentKey : BoundSchema.resolve keys parentName = some fk.parent
  pairs : on.Perm fk.pairs
  notNull : FactScope.Usable keys child (notNullFact fk.child fk.cols true)

theorem restrict_nil (rows : List Row) : restrict [] rows = rows := by
  simp [restrict]

/-- An unfiltered base-table read of the parent alias is the whole table. -/
theorem parent_rows {db : Db} {keys : List String} {name key : String}
    (h : BoundSchema.resolve keys name = some key) : Read.rows db keys ⟨name, []⟩ = db key := by
  simp [Read.rows, h, restrict_nil]

theorem restrict_mem {conds : List (Row → Bool)} {rows : List Row} {r : Row}
    (m : r ∈ restrict conds rows) : r ∈ rows :=
  (List.mem_filter.mp m).1

/-- Every preserved child row finds a parent row. -/
theorem matched {db : Db} {keys : List String} {child : Read} {parentName : String}
    {fk : ForeignKey} {on : List (Nat × Nat)} (sound : Sound db fk)
    (nn : FactScope.Sound db (notNullFact fk.child fk.cols true))
    (use : Usable keys child parentName fk on) :
    ∀ r ∈ child.rows db keys, ∃ p ∈ Read.rows db keys ⟨parentName, []⟩, onPairs on r p = true := by
  intro r m
  have mem : r ∈ db fk.child := by
    unfold Read.rows at m
    rw [use.childKey] at m
    exact restrict_mem m
  have nonNull := usable_sound nn use.notNull r m
  obtain ⟨p, hp, ok⟩ := sound use.admitted r mem nonNull
  rw [parent_rows use.parentKey]
  exact ⟨p, hp, by rw [onPairs_perm use.pairs]; exact ok⟩

/-- A LEFT JOIN in which every left row has a match is the INNER JOIN. -/
theorem left_is_inner {L : Type} (on : L → Row → Bool) (ls : List L) (rs : List Row)
    (h : ∀ l ∈ ls, ∃ p ∈ rs, on l p = true) :
    RelRewrite.leftJoin on ls rs = (CanonicalForm.innerJoin on ls rs).map fun x => (x.1, some x.2) := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [RelRewrite.leftJoin, CanonicalForm.innerJoin, List.flatMap_cons,
      List.map_append] at ih ⊢
    rw [ih fun l' m => h l' (List.mem_cons_of_mem _ m)]
    congr 1
    obtain ⟨p, hp, ok⟩ := h l (List.mem_cons_self ..)
    cases e : rs.filter (on l) with
    | nil => exact absurd (List.filter_eq_nil_iff.mp e p hp) (by simp [ok])
    | cons q qs => simp

/-- proof.facts and VP-03.O2 for foreign keys: under the conditions Rust
    checks, LEFT JOIN to the parent equals INNER JOIN on every database where
    the admitted foreign key and NOT NULL declarations hold. The left rows
    may be any rows carrying a child row the alias reads (after earlier inner
    joins, for example). -/
theorem left_to_inner {L : Type} {db : Db} {keys : List String} {child : Read}
    {parentName : String} {fk : ForeignKey} {on : List (Nat × Nat)}
    (sound : Sound db fk) (nn : FactScope.Sound db (notNullFact fk.child fk.cols true))
    (use : Usable keys child parentName fk on) (childOf : L → Row) (ls : List L)
    (preserved : ∀ l ∈ ls, childOf l ∈ child.rows db keys) :
    RelRewrite.leftJoin (fun l p => onPairs on (childOf l) p) ls
        (Read.rows db keys ⟨parentName, []⟩) =
      (CanonicalForm.innerJoin (fun l p => onPairs on (childOf l) p) ls
        (Read.rows db keys ⟨parentName, []⟩)).map fun x => (x.1, some x.2) :=
  left_is_inner _ ls _ fun l m => matched sound nn use (childOf l) (preserved l m)

private def kid (k : Option Int) : Row := fun c => if c = 0 then k else none
private def par (k : Int) : Row := fun c => if c = 0 then some k else if c = 1 then some 1 else none

/-- Negative control: a NULL foreign key column is exempt from MATCH SIMPLE,
    so without NOT NULL the LEFT JOIN keeps a NULL-extended row that the INNER
    JOIN drops. -/
theorem nullable_counterexample :
    let fk : ForeignKey := ⟨"c", [0], "p", [0], true⟩
    fk.Holds [kid none] [par 1] ∧
      RelRewrite.leftJoin (onPairs fk.pairs) [kid none] [par 1] = [(kid none, none)] ∧
      CanonicalForm.innerJoin (onPairs fk.pairs) [kid none] [par 1] = [] := by
  refine ⟨fun r m nn => ?_, ?_, ?_⟩
  · simp only [List.mem_singleton] at m
    subst m
    exact absurd rfl (nn 0 (by simp))
  · simp [RelRewrite.leftJoin, onPairs, ForeignKey.pairs, sqlEq, kid]
  · simp [CanonicalForm.innerJoin, onPairs, ForeignKey.pairs, sqlEq, kid]

/-- Negative control: the key covers the whole parent table only. A residual
    ON conjunct (or a filter or scope on the parent read) can remove the
    matching parent row. -/
theorem filtered_parent_counterexample :
    let fk : ForeignKey := ⟨"c", [0], "p", [0], true⟩
    let residual : Row → Bool := fun p => p 1 == some 2
    fk.Holds [kid (some 1)] [par 1] ∧
      RelRewrite.leftJoin (fun c p => onPairs fk.pairs c p && residual p) [kid (some 1)] [par 1] =
        [(kid (some 1), none)] := by
  refine ⟨fun r m _ => ⟨par 1, by simp, ?_⟩, ?_⟩
  · simp only [List.mem_singleton] at m
    subst m
    simp [onPairs, ForeignKey.pairs, sqlEq, kid, par]
  · simp [RelRewrite.leftJoin, onPairs, ForeignKey.pairs, sqlEq, par]

private def kid2 (a b : Int) : Row := fun c => if c = 0 then some a else if c = 1 then some b else none

/-- Negative control: pairing the columns of a composite key differently
    from the declaration finds no parent row. -/
theorem mispaired_counterexample :
    let fk : ForeignKey := ⟨"c", [0, 1], "p", [0, 1], true⟩
    fk.Holds [kid2 1 2] [kid2 1 2] ∧
      (([kid2 1 2] : List Row).filter (onPairs [(0, 1), (1, 0)] (kid2 1 2))) = [] := by
  refine ⟨fun r m _ => ⟨kid2 1 2, by simp, ?_⟩, ?_⟩
  · simp only [List.mem_singleton] at m
    subst m
    decide
  · simp [onPairs, sqlEq, kid2]

/-- Negative control: a foreign key into one table says nothing about
    another table the parent alias might resolve to. -/
theorem other_parent_counterexample :
    let fk : ForeignKey := ⟨"c", [0], "p", [0], true⟩
    let db : Db := fun s => if s = "c" then [kid (some 1)] else if s = "p" then [par 1] else [par 2]
    Sound db fk ∧ (db "q").filter (onPairs fk.pairs (kid (some 1))) = [] := by
  refine ⟨fun _ r m _ => ⟨par 1, by simp, ?_⟩, ?_⟩
  · simp only [if_true, List.mem_singleton] at m
    subst m
    simp [onPairs, ForeignKey.pairs, sqlEq, kid, par]
  · simp [onPairs, ForeignKey.pairs, sqlEq, kid, par]

/- The other declared fact kinds as FactScope facts: each survives row
   removal, so FactScope.usable_sound applies to it. -/

/-- A declared column type: every cell satisfies the type's predicate. -/
def typeFact (key : String) (c : Nat) (ok : Option Int → Prop) (admitted : Bool) : Fact where
  key := key
  scope := []
  holds rows := ∀ r ∈ rows, ok (r c)
  hereditary := by intro xs ys sub h r m; exact h r (sub.subset m)
  admitted := admitted

/-- How determinant tuples compare: null-safe, or SQL equality, which exempts
    rows with a NULL determinant column. -/
def detAgree (nullSafe : Bool) (det : List Nat) (x y : Row) : Bool :=
  det.all fun c => x c == y c && (nullSafe || (x c).isSome)

/-- A functional dependency det → dep among the rows in scope. -/
def fdFact (key : String) (scope : List (Row → Bool)) (det : List Nat) (dep : Nat)
    (nullSafe admitted : Bool) : Fact where
  key := key
  scope := scope
  holds rows := ∀ x ∈ rows, ∀ y ∈ rows, detAgree nullSafe det x y = true → x dep = y dep
  hereditary := by intro xs ys sub h x mx y my; exact h x (sub.subset mx) y (sub.subset my)
  admitted := admitted

/-- A row condition: within scope the predicate is TRUE, or not FALSE when
    unknown_permitted. -/
def conditionFact (key : String) (scope : List (Row → Bool)) (pred : Row → Option Bool)
    (unknownPermitted admitted : Bool) : Fact where
  key := key
  scope := scope
  holds rows := ∀ r ∈ rows, pred r = some true ∨ (unknownPermitted = true ∧ pred r = none)
  hereditary := by intro xs ys sub h r m; exact h r (sub.subset m)
  admitted := admitted

/-- A usable dependency holds between any two rows the alias reads. -/
theorem fd_usable {db : Db} {keys : List String} {a : Read} {key : String}
    {scope : List (Row → Bool)} {det : List Nat} {dep : Nat} {nullSafe : Bool}
    (sound : FactScope.Sound db (fdFact key scope det dep nullSafe true))
    (use : FactScope.Usable keys a (fdFact key scope det dep nullSafe true)) :
    ∀ x ∈ a.rows db keys, ∀ y ∈ a.rows db keys, detAgree nullSafe det x y = true → x dep = y dep :=
  usable_sound sound use

/-- Negative control: with SQL matching, rows with a NULL determinant are
    exempt, so the same dependency read null-safely fails. -/
private def nx : Row := fun c => if c = 0 then none else some 1
private def ny : Row := fun c => if c = 0 then none else some 2

theorem fd_matching_counterexample :
    (fdFact "t" [] [0] 1 false true).holds [nx, ny] ∧
      ¬(fdFact "t" [] [0] 1 true true).holds [nx, ny] := by
  refine ⟨?_, fun h => ?_⟩
  · intro a ma b mb e
    simp only [List.mem_cons, List.not_mem_nil, or_false] at ma mb
    rcases ma with rfl | rfl <;> rcases mb with rfl | rfl <;> simp_all [detAgree, nx, ny]
  · have := h nx (by simp) ny (by simp) (by simp [detAgree, nx, ny])
    simp [nx, ny] at this

#print axioms holds_child
#print axioms onPairs_perm
#print axioms parent_rows
#print axioms matched
#print axioms left_is_inner
#print axioms left_to_inner
#print axioms nullable_counterexample
#print axioms filtered_parent_counterexample
#print axioms mispaired_counterexample
#print axioms other_parent_counterexample
#print axioms fd_usable
#print axioms fd_matching_counterexample

end ForeignFacts
