/-!
Counterexample search, conditional proofs and the oracle
(crates/kumosql-prover/src/search.rs, `conditional_proof` in smt.rs and
`consult_oracle` in equivalence.rs).

Databases, the generator, candidate removal and the evaluation-based
difference test are parameters. The theorems state what the control flow
guarantees about them.
-/
namespace SearchProof

/-! Part 1: `search` and `shrink`. -/

section
variable {DB : Type} (cands : DB → List DB) (sat differs : DB → Bool)

/-- One pass of `shrink`: the first smaller candidate that still meets the
    declared facts and still differs. -/
def shrinkStep (db : DB) : Option DB := (cands db).find? fun c => sat c && differs c

/-- `shrink`, with fuel for the loop that stops when no removal applies. -/
def shrink : Nat → DB → DB
  | 0, db => db
  | n + 1, db =>
    match shrinkStep cands sat differs db with
    | some c => shrink n c
    | none => db

theorem shrink_keeps : ∀ n db, sat db = true → differs db = true →
    sat (shrink cands sat differs n db) = true ∧ differs (shrink cands sat differs n db) = true
  | 0, _, s, d => ⟨s, d⟩
  | n + 1, db, s, d => by
    simp only [shrink]
    cases h : shrinkStep cands sat differs db with
    | none => exact ⟨s, d⟩
    | some c =>
      have := List.find?_some h
      simp only [Bool.and_eq_true] at this
      exact shrink_keeps n c this.1 this.2

/-- `search`: trial databases in order. `hasDeps` says some declared fact
    is one the generator does not enforce by construction (a functional
    dependency, a scoped key or a row condition); then the trial must meet
    the declared facts. An unsupported evaluation stops the search. -/
def search (gen : Nat → DB) (hasDeps : Bool) (stop : DB → Bool) (fuel : Nat) :
    List Nat → Option DB
  | [] => none
  | i :: is =>
    let db := gen i
    if hasDeps && !sat db then search gen hasDeps stop fuel is
    else if stop db then none
    else if differs db then some (shrink cands sat differs fuel db)
    else search gen hasDeps stop fuel is

/-- proof.search: a counterexample meets the declared facts and differs,
    provided the generator meets every declared fact whenever `satisfies` is
    not consulted. Rust enforces NOT NULL, unique keys and foreign keys by
    construction; it once skipped `satisfies` for tables with row conditions
    alone, so `valid` failed and the search refuted with rows that broke them
    (the_search_respects_row_conditions). -/
theorem found_sound (gen : Nat → DB) (hasDeps : Bool) (stop : DB → Bool) (fuel : Nat)
    (valid : hasDeps = false → ∀ i, sat (gen i) = true) :
    ∀ trials db, search cands sat differs gen hasDeps stop fuel trials = some db →
      sat db = true ∧ differs db = true
  | [], _, h => by simp [search] at h
  | i :: is, db, h => by
    simp only [search] at h
    by_cases c : (hasDeps && !sat (gen i)) = true
    · simp only [c, if_true] at h
      exact found_sound gen hasDeps stop fuel valid is db h
    · simp only [c, Bool.false_eq_true, if_false] at h
      have s : sat (gen i) = true := by
        cases hd : hasDeps
        · exact valid hd i
        · simpa [hd] using c
      by_cases st : stop (gen i) = true
      · simp [st] at h
      · simp only [st, Bool.false_eq_true, if_false] at h
        by_cases d : differs (gen i) = true
        · simp only [d, if_true, Option.some.injEq] at h
          subst h
          exact shrink_keeps cands sat differs fuel _ s d
        · simp only [d, Bool.false_eq_true, if_false] at h
          exact found_sound gen hasDeps stop fuel valid is db h

/-- proof.search: such a database refutes equivalence under the declared
    facts, when `differs` means the evaluated results differ. -/
theorem refutes {Res : Type} (evalL evalR : DB → Res) (same : Res → Res → Prop)
    (meaning : ∀ db, differs db = true → ¬ same (evalL db) (evalR db))
    {gen : Nat → DB} {hasDeps : Bool} {stop : DB → Bool} {fuel : Nat} {trials : List Nat} {db : DB}
    (valid : hasDeps = false → ∀ i, sat (gen i) = true)
    (h : search cands sat differs gen hasDeps stop fuel trials = some db) :
    ¬ ∀ d, sat d = true → same (evalL d) (evalR d) := fun all =>
  have ⟨s, d⟩ := found_sound cands sat differs gen hasDeps stop fuel valid trials db h
  meaning db d (all db s)

end

/-- A parent table and a child table with a foreign key. -/
def fkSat (db : List Nat × List Nat) : Bool := db.2.all fun c => db.1.contains c

def dropOne : List Nat × List Nat → List (List Nat × List Nat)
  | (p, c) => (p.eraseIdx 0, c) :: (p, c.eraseIdx 0) :: []

/-- proof.search negative control: if a removal were accepted on the
    difference alone, shrinking a valid counterexample could delete the
    parent row and report a database that breaks the foreign key. -/
theorem shrink_needs_facts :
    fkSat ([1], [1]) = true ∧
    fkSat (shrink dropOne (fun _ => true) (fun _ => true) 1 ([1], [1])) = false ∧
    fkSat (shrink dropOne fkSat (fun _ => true) 1 ([1], [1])) = true := by
  decide

#print axioms shrink_keeps
#print axioms found_sound
#print axioms refutes
#print axioms shrink_needs_facts

/-! Part 2: `conditional_proof`. -/

section
variable {C : Type} (proves : List C → Bool)

/-- The minimization loop: `kept` is decided, `rest` is not. Removing the
    next condition is kept when the proof survives without it. -/
def greedy : List C → List C → List C
  | kept, [] => kept
  | kept, c :: rest => if proves (kept ++ rest) then greedy kept rest else greedy (kept ++ [c]) rest

theorem greedy_proves : ∀ kept rest, proves (kept ++ rest) = true →
    proves (greedy proves kept rest) = true
  | kept, [], h => by simpa [greedy] using h
  | kept, c :: rest, h => by
    simp only [greedy]
    split
    · exact greedy_proves kept rest ‹_›
    · exact greedy_proves (kept ++ [c]) rest (by simpa using h)

theorem greedy_sublist : ∀ kept rest, (greedy proves kept rest).Sublist (kept ++ rest)
  | kept, [] => by simp [greedy]
  | kept, c :: rest => by
    simp only [greedy]
    split
    · exact (greedy_sublist kept rest).trans (List.Sublist.append_left (List.sublist_cons_self c rest) kept)
    · simpa using greedy_sublist (kept ++ [c]) rest

/-- Removing the element at a position. -/
def drop : List C → Nat → List C
  | [], _ => []
  | _ :: xs, 0 => xs
  | x :: xs, n + 1 => x :: drop xs n

theorem drop_append_lt : ∀ (xs ys : List C) (j : Nat), j < xs.length →
    drop (xs ++ ys) j = drop xs j ++ ys
  | [], _, _, h => by simp at h
  | _ :: _, _, 0, _ => rfl
  | x :: xs, ys, j + 1, h => by
    simp only [List.cons_append, drop, drop_append_lt xs ys j (by simpa using h)]

theorem drop_append_len : ∀ (xs ys : List C), drop (xs ++ ys) xs.length = xs ++ ys.tail
  | [], [] => rfl
  | [], _ :: _ => rfl
  | x :: xs, ys => by simp [drop, drop_append_len xs ys]

/-- More conditions never break a proof. -/
def Monotone : Prop := ∀ a b : List C, a.Sublist b → proves a = true → proves b = true

theorem greedy_minimal (mono : Monotone proves) : ∀ kept rest,
    (∀ j < kept.length, proves (drop kept j ++ rest) = false) →
    ∀ j < (greedy proves kept rest).length, proves (drop (greedy proves kept rest) j) = false
  | kept, [], inv => by simpa [greedy] using inv
  | kept, c :: rest, inv => by
    simp only [greedy]
    split
    · apply greedy_minimal mono kept rest
      intro j lt
      cases h : proves (drop kept j ++ rest)
      · rfl
      · have big := mono _ _ (List.Sublist.append_left (List.sublist_cons_self c rest) _) h
        rw [inv j lt] at big
        cases big
    · rename_i no
      apply greedy_minimal mono (kept ++ [c]) rest
      intro j lt
      simp only [List.length_append, List.length_singleton] at lt
      rcases Nat.lt_succ_iff_lt_or_eq.mp lt with l | e
      · rw [drop_append_lt kept [c] j l]
        simpa using inv j l
      · subst e
        rw [drop_append_len]
        simpa using no

/-- proof.search: the reported conditions are a sublist of the candidates
    and still give a proof. If more conditions never break a proof, none of
    them can be dropped on its own. -/
theorem minimized (all : List C) (h : proves all = true) :
    proves (greedy proves [] all) = true ∧ (greedy proves [] all).Sublist all ∧
    (Monotone proves → ∀ j < (greedy proves [] all).length,
      proves (drop (greedy proves [] all) j) = false) :=
  ⟨greedy_proves proves [] all (by simpa using h), by simpa using greedy_sublist proves [] all,
   fun mono => greedy_minimal proves mono [] all (by simp)⟩

end

/-- proof.search negative control: without monotonicity the loop can keep
    a condition the proof does not need. -/
theorem minimal_needs_monotone :
    let proves : List Nat → Bool := fun s => s == [1, 2] || s == [1] || s == []
    greedy proves [] [1, 2] = [1] ∧ proves (drop [1] 0) = true := by
  decide

/-- `conditional_proof` after canonicalization: candidates, the
    minimization, then the soundness guard against a known counterexample
    and a fresh search under the kept conditions. -/
def conditional (proves : List C → Bool) (meets : List C → DB → Bool) (all : List C)
    (unconditional : Option DB) (refuted : List C → Bool) : Option (List C) :=
  if all.isEmpty || !proves all then none
  else
    let kept := greedy proves [] all
    if kept.isEmpty || !proves kept then none
    else if unconditional.any (meets kept) then none
    else if refuted kept then none
    else some kept

/-- proof.search: a conditional success names a nonempty sublist of the
    candidates under which the static proof succeeds; no known or freshly
    found counterexample meets them. With a sound static proof every database
    meeting the reported conditions gives equal results. -/
theorem conditional_sound {DB Res : Type} {proves : List C → Bool} {meets : List C → DB → Bool}
    {all : List C} {unconditional : Option DB} {refuted : List C → Bool} {kept : List C}
    (h : conditional proves meets all unconditional refuted = some kept)
    {evalL evalR : DB → Res}
    (sound : ∀ cs, proves cs = true → ∀ db, meets cs db = true → evalL db = evalR db) :
    kept ≠ [] ∧ kept.Sublist all ∧ proves kept = true ∧
    (∀ db, unconditional = some db → meets kept db = false) ∧ refuted kept = false ∧
    ∀ db, meets kept db = true → evalL db = evalR db := by
  unfold conditional at h
  split at h
  · cases h
  · rename_i a
    simp only [Bool.or_eq_true, List.isEmpty_iff, Bool.not_eq_true', not_or] at a
    dsimp only at h
    split at h
    · cases h
    · rename_i b
      simp only [Bool.or_eq_true, List.isEmpty_iff, Bool.not_eq_true', not_or,
        Bool.not_eq_false] at b
      split at h
      · cases h
      · rename_i c
        split at h
        · cases h
        · rename_i d
          simp only [Option.some.injEq] at h
          subst h
          refine ⟨b.1, by simpa using greedy_sublist proves [] all, b.2, fun db e => ?_,
            by simpa using d, sound _ b.2⟩
          subst e
          simpa using c

#print axioms greedy_proves
#print axioms minimized
#print axioms minimal_needs_monotone
#print axioms conditional_sound

/-! Part 3: `consult_oracle`. -/

inductive Status
  | proven
  | notEquivalent
  | unknown
deriving DecidableEq

inductive Oracle
  | different
  | equivalent
  | other

/-- The status after the oracle: a difference refutes; agreement on
    synthetic data is a diagnostic only. -/
def consult (s : Status) : Oracle → Status
  | .different => .notEquivalent
  | _ => s

/-- proof.search: the oracle never produces a proof, and agreement never
    changes the verdict. Whether a difference refutes under the declared
    facts rests on Rust skipping every synthetic dataset that breaks a
    scoped key, functional dependency or row condition (declared_facts_hold;
    the_oracle_respects_row_conditions_and_dependencies). -/
theorem oracle_no_proof (s : Status) (o : Oracle) :
    (consult s o = .proven → s = .proven) ∧ (consult s .equivalent = s) := by
  cases o <;> simp [consult]

#print axioms oracle_no_proof

end SearchProof
