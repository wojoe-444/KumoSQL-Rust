import SchemaProof

/- Which rows a declared fact may speak about.

   The prover reads facts from a ProverSchema: admitted contract facts written
   by contracts::bridge (to_schema applies only converted, admitted facts),
   caller declarations and SQLX-restored copies. Each fact names a catalog key,
   and schema::resolve_key binds a table reference to a key by exact match or
   by the one key with that suffix (BoundSchema.resolution). A scoped key or
   dependency applies only when the query repeats its scope conjuncts. In
   WHERE, the predicate solver takes facts only from aliases that are not
   NULL-supplied.

   This module proves that those three restrictions are what make a fact true
   of the rows a query reads, for facts that survive row removal (unique keys,
   NOT NULL, types, dependencies and row conditions). It takes as premises that
   each admitted fact is true of the table its key names, and that the catalog
   key names the relation the query reads. Foreign keys, which do not survive
   removal of parent rows, and the AST reading of scopes stay outside. -/
namespace FactScope

abbrev Row := Nat → Option Int

/-- A fact about a relation that stays true on every sub-bag: per-row
    conditions, keys and dependencies. -/
structure Fact where
  key : String
  /-- Scope conjuncts: the fact holds among the rows satisfying all of them. -/
  scope : List (Row → Bool)
  holds : List Row → Prop
  hereditary : ∀ {xs ys : List Row}, xs.Sublist ys → holds ys → holds xs
  admitted : Bool

abbrev Db := String → List Row

def restrict (conds : List (Row → Bool)) (rows : List Row) : List Row :=
  rows.filter fun r => conds.all (· r)

/-- Admitted facts are true of the table they name, within their scope. -/
def Sound (db : Db) (f : Fact) : Prop := f.admitted = true → f.holds (restrict f.scope (db f.key))

/-- One base-table alias in a SELECT: the name it spells and the WHERE
    conjuncts that filter it. -/
structure Read where
  name : String
  filters : List (Row → Bool)

/-- The rows the alias ranges over after the WHERE conjuncts on it. -/
def Read.rows (db : Db) (keys : List String) (a : Read) : List Row :=
  match BoundSchema.resolve keys a.name with
  | some k => restrict a.filters (db k)
  | none => []

/-- The prover may use `f` for alias `a` when the fact is admitted, its key is
    the one the alias resolves to, and every scope conjunct is among the
    alias's filters. Filters are compared by identity, as Rust compares
    canonical conjunct text. -/
def Usable (keys : List String) (a : Read) (f : Fact) : Prop :=
  f.admitted = true ∧ BoundSchema.resolve keys a.name = some f.key ∧ ∀ c ∈ f.scope, c ∈ a.filters

theorem restrict_sublist {more fewer : List (Row → Bool)} (sub : ∀ c ∈ fewer, c ∈ more)
    (rows : List Row) : (restrict more rows).Sublist (restrict fewer rows) := by
  induction rows with
  | nil => exact List.Sublist.slnil
  | cons r rs ih =>
    simp only [restrict, List.filter_cons] at ih ⊢
    by_cases hm : (more.all fun c => c r) = true
    · have hf : (fewer.all fun c => c r) = true := by
        simp only [List.all_eq_true] at hm ⊢
        exact fun c hc => hm c (sub c hc)
      simp only [hm, hf, if_true]
      exact ih.cons₂ r
    · have hm' : (more.all fun c => c r) = false := by simpa using hm
      simp only [hm', Bool.false_eq_true, if_false]
      split
      · exact ih.cons r
      · exact ih

/-- proof.facts and VP-03.O2: a usable fact holds on the rows the alias
    actually reads. -/
theorem usable_sound {db : Db} {keys : List String} {a : Read} {f : Fact}
    (sound : Sound db f) (use : Usable keys a f) : f.holds (a.rows db keys) := by
  obtain ⟨adm, res, inScope⟩ := use
  unfold Read.rows
  rw [res]
  exact f.hereditary (restrict_sublist inScope _) (sound adm)

/-- A unique key among the rows in scope, with SQL key matching. -/
def uniqueFact (key : String) (scope : List (Row → Bool)) (c : Nat) (admitted : Bool) : Fact where
  key := key
  scope := scope
  holds rows := rows.Pairwise fun x y => x c ≠ y c
  hereditary := by intro xs ys sub h; exact h.sublist sub
  admitted := admitted

private def active : Row → Bool := fun r => r 1 == some 1
private def r₁ : Row := fun c => if c = 1 then some 1 else some 7
private def r₂ : Row := fun c => if c = 1 then some 0 else some 7

/-- Negative control: a scoped key used without its scope conjunct. The fact
    is true and admitted, but the alias reads both rows and they share the key. -/
theorem unscoped_counterexample :
    let db : Db := fun _ => [r₁, r₂]
    let f := uniqueFact "d.t" [active] 0 true
    Sound db f ∧ BoundSchema.resolve ["d.t"] "d.t" = some "d.t" ∧
      ¬f.holds (Read.rows db ["d.t"] ⟨"d.t", []⟩) := by
  refine ⟨fun _ => ?_, by decide, ?_⟩
  · simp [uniqueFact, restrict, active, r₁, r₂]
  · simp [uniqueFact, Read.rows, BoundSchema.resolve, restrict, r₁, r₂]

/-- With the scope conjunct among the filters the same fact is usable. -/
theorem scoped_usable :
    Usable ["d.t"] ⟨"d.t", [active]⟩ (uniqueFact "d.t" [active] 0 true) := by
  refine ⟨rfl, by decide, by simp [uniqueFact]⟩

/-- Negative control: an abbreviation that two catalog keys end with binds to
    no key, so neither table's facts can reach the alias. -/
theorem ambiguous_unbound {keys : List String} {wanted k₁ k₂ : String} (absent : wanted ∉ keys)
    (h₁ : k₁ ∈ keys) (h₂ : k₂ ∈ keys) (ne : k₁ ≠ k₂)
    (e₁ : k₁.endsWith ("." ++ wanted) = true) (e₂ : k₂.endsWith ("." ++ wanted) = true) :
    BoundSchema.resolve keys wanted = none ∧ ∀ (filters : List (Row → Bool)) (f : Fact),
      ¬Usable keys ⟨wanted, filters⟩ f := by
  have none : BoundSchema.resolve keys wanted = none := by
    cases h : BoundSchema.resolve keys wanted with
    | none => rfl
    | some found =>
      rcases (BoundSchema.resolution keys wanted found).mp h with ⟨m, _⟩ | ⟨_, single⟩
      · exact absurd m absent
      · have m₁ : k₁ ∈ [found] := single ▸ List.mem_filter.mpr ⟨h₁, e₁⟩
        have m₂ : k₂ ∈ [found] := single ▸ List.mem_filter.mpr ⟨h₂, e₂⟩
        simp only [List.mem_singleton] at m₁ m₂
        exact absurd (m₁.trans m₂.symm) ne
  exact ⟨none, fun _ _ ⟨_, h, _⟩ => by simp only [none] at h; cases h⟩

/- NULL-supplied aliases (VP-04.O3). -/

/-- LEFT JOIN as Rust's evaluator and BigQuery read it: matching right rows,
    or one NULL-extended row when none match. -/
def leftJoin (on : Row → Row → Bool) (ls rs : List Row) : List (Row × Option Row) :=
  ls.flatMap fun l =>
    match rs.filter (on l) with
    | [] => [(l, none)]
    | ms => ms.map fun r => (l, some r)

/-- A column read through the right alias: NULL on an extended row. -/
def right (o : Option Row) : Row := fun c => o.bind (· c)

theorem left_mem {on : Row → Row → Bool} {ls rs : List Row} {p : Row × Option Row}
    (h : p ∈ leftJoin on ls rs) : p.1 ∈ ls ∧ ∀ y, p.2 = some y → y ∈ rs ∧ on p.1 y = true := by
  simp only [leftJoin, List.mem_flatMap] at h
  obtain ⟨l, hl, hp⟩ := h
  split at hp
  · simp only [List.mem_singleton] at hp
    subst hp
    exact ⟨hl, fun _ h => by cases h⟩
  · simp only [List.mem_map] at hp
    obtain ⟨r, hr, rfl⟩ := hp
    obtain ⟨mem, on⟩ := List.mem_filter.mp hr
    exact ⟨hl, fun y h => by cases h; exact ⟨mem, on⟩⟩

/-- A per-row fact (NOT NULL, integer, exact type) of the preserved alias's
    rows holds in every WHERE row of the join. -/
theorem preserved_fact {on : Row → Row → Bool} {ls rs : List Row} {P : Row → Prop}
    (facts : ∀ x ∈ ls, P x) : ∀ p ∈ leftJoin on ls rs, P p.1 :=
  fun _ h => facts _ (left_mem h).1

/-- The right alias's facts hold wherever it supplies a real row, which is
    every row an ON slot is evaluated on. -/
theorem supplied_fact {on : Row → Row → Bool} {ls rs : List Row} {P : Row → Prop}
    (facts : ∀ y ∈ rs, P y) : ∀ p ∈ leftJoin on ls rs, ∀ y, p.2 = some y → P y :=
  fun _ h y e => facts y ((left_mem h).2 y e).1

/-- Negative control: a declared NOT NULL right column is NULL in a WHERE row
    once the right alias is NULL-supplied. -/
theorem null_supplied :
    let ls : List Row := [fun _ => some 1]
    let rs : List Row := [fun _ => some 2]
    let on : Row → Row → Bool := fun x y => x 0 == y 0
    (∀ y ∈ rs, y 0 ≠ none) ∧ ∃ p ∈ leftJoin on ls rs, right p.2 0 = none := by
  refine ⟨by simp, (fun _ => some 1, none), ?_, rfl⟩
  simp [leftJoin]

#print axioms restrict_sublist
#print axioms usable_sound
#print axioms unscoped_counterexample
#print axioms scoped_usable
#print axioms ambiguous_unbound
#print axioms left_mem
#print axioms preserved_fact
#print axioms supplied_fact
#print axioms null_supplied

end FactScope
