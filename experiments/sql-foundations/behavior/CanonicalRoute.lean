import RustCanonical

/- VP-03.O11 over the generated projection of `prove_queries_within` and the
   canonical exit of `static_proof_with` (--canonical, RustCanonical.lean). -/
namespace RustCanonical
open PredicateVerdict

theorem dedup_mem (xs : List String) (t : String) : t ∈ dedup xs ↔ t ∈ xs := by
  have key : ∀ (ys acc : List String), t ∈ ys.foldl insertLabel acc ↔ t ∈ acc ∨ t ∈ ys := by
    intro ys
    induction ys with
    | nil => simp
    | cons y ys ih =>
      intro acc
      rw [List.foldl_cons, ih]
      simp only [insertLabel, List.mem_cons]
      split <;> grind
  simp [dedup, key]

/-- A verdict from the static proof reports every assumption the proof records. -/
theorem within_static {Q : Type} {errors note : String} {forms : List String}
    {structural : Bool} {fd : Option (Q × Q × List String)} {e : Exits}
    {xs out : List String} (static : e.proof = some xs)
    (open_ : (e.unordered && e.closed) = false)
    (ok : within errors note forms structural fd e = some out) : ∀ a ∈ xs, a ∈ out := by
  intro a m
  unfold within at ok
  rw [if_neg (by simp [open_]), static] at ok
  cases ok
  rw [dedup_mem]
  split <;> simp [m]

section
variable {Q Db O : Type} [BEq Q]

/-- The canonical exit, alone: equal canonical text and `==` canonical query
    give the same observation on every database meeting the assumptions
    recorded on both sides, when canonicalization preserves each query's
    observation under the assumptions it records and two canonical queries
    with equal text that Rust's `PartialEq` (which ignores identifier quoting)
    accepts are evaluated alike. In ordered mode the exit also requires an
    ORDER BY on both queries. -/
theorem canonical_sound
    (canon : Q → Option (String × Q × List String)) (sorted : Q → Bool) (unordered : Bool)
    (sem : Q → Db → O) (holds : String → Db → Prop)
    (preserves : ∀ q t c ps, canon q = some (t, c, ps) →
      ∀ db, (∀ p ∈ ps, holds p db) → sem c db = sem q db)
    (printed : ∀ q₁ q₂ t c₁ c₂ p₁ p₂, canon q₁ = some (t, c₁, p₁) → canon q₂ = some (t, c₂, p₂) →
      (c₁ == c₂) = true → ∀ db, sem c₁ db = sem c₂ db)
    (l r : Q) (out : List String) (db : Db) :
    canonicalExit canon sorted unordered l r = some out → (∀ p ∈ out, holds p db) →
      sem l db = sem r db ∧ (unordered = false → sorted l = true ∧ sorted r = true) := by
  intro ok hold
  unfold canonicalExit at ok
  split at ok
  · cases ok
  rename_i lt lq la hl
  split at ok
  · cases ok
  rename_i rt rq ra hr
  split at ok
  · cases ok
  rename_i ordered
  split at ok
  · rename_i same
    cases ok
    rw [Bool.and_eq_true] at same
    obtain ⟨text, query⟩ := same
    have ht : lt = rt := beq_iff_eq.mp text
    subst ht
    have hl' := preserves l lt lq la hl db fun p m => hold p ((dedup_mem _ _).mpr (by simp [m]))
    have hr' := preserves r lt rq ra hr db fun p m => hold p ((dedup_mem _ _).mpr (by simp [m]))
    refine ⟨hl'.symm.trans ((printed l r lt lq rq la ra hl hr query db).trans hr'), fun h => ?_⟩
    subst h
    simpa using ordered
  · cases ok

#print axioms canonical_sound

/-- VP-03.O11: a verdict of `prove_queries_within` whose static proof took the
    canonical exit (equal canonical text and equal canonical query) gives the
    two compared queries the same observation, the result bag or in ordered
    mode the sequences BigQuery may return, on every database on which the
    verdict's recorded assumptions hold. The hypothesis on canonicalization is
    the separate obligation that each step preserves meaning (VP-03.O3 to
    VP-03.O10); `printed` is what Rust's `==` on queries leaves to the text
    comparison (identifier quoting). -/
theorem canonical_verdict
    (canon : Q → Option (String × Q × List String)) (sorted : Q → Bool) (unordered : Bool)
    (sem : Q → Db → O) (holds : String → Db → Prop)
    (preserves : ∀ q t c ps, canon q = some (t, c, ps) →
      ∀ db, (∀ p ∈ ps, holds p db) → sem c db = sem q db)
    (printed : ∀ q₁ q₂ t c₁ c₂ p₁ p₂, canon q₁ = some (t, c₁, p₁) → canon q₂ = some (t, c₂, p₂) →
      (c₁ == c₂) = true → ∀ db, sem c₁ db = sem c₂ db)
    (errors note : String) (forms : List String) (structural : Bool)
    (fd : Option (Q × Q × List String)) (e : Exits) (l r : Q) (out : List String) (db : Db) :
    e.proof = canonicalExit canon sorted unordered l r → e.proof.isSome →
      (e.unordered && e.closed) = false →
      within errors note forms structural fd e = some out → (∀ p ∈ out, holds p db) →
      sem l db = sem r db ∧ (unordered = false → sorted l = true ∧ sorted r = true) := by
  intro exit fired open_ ok hold
  obtain ⟨xs, hx⟩ := Option.isSome_iff_exists.mp fired
  exact canonical_sound canon sorted unordered sem holds preserves printed l r xs db (exit ▸ hx)
    fun p m => hold p (within_static hx open_ ok p m)

#print axioms canonical_verdict

end

/-- Negative control: the text comparison alone does not suffice. Two queries
    with different meanings can share a canonical text when their canonical
    queries differ. -/
theorem text_only_counterexample :
    let canon : Nat → Option (String × Nat × List String) := fun q => some ("same", q, [])
    let sem : Nat → Unit → Nat := fun q _ => q
    (∀ q t c ps, canon q = some (t, c, ps) → ∀ db, (∀ p ∈ ps, True) → sem c db = sem q db) ∧
      (canon 0).map (·.1) = (canon 1).map (·.1) ∧ sem 0 () ≠ sem 1 () := by
  refine ⟨fun q t c ps h _ _ => ?_, rfl, by decide⟩
  simp only [Option.some.injEq, Prod.mk.injEq] at h
  rw [← h.2.1]

/-- Negative control: Rust's `==` on queries ignores identifier quoting, so the
    query comparison alone does not suffice either. Two canonical queries that
    `==` accepts but that print differently may differ in meaning while every
    other premise holds. -/
theorem query_only_counterexample :
    let _ : BEq Bool := ⟨fun _ _ => true⟩
    let canon : Bool → Option (String × Bool × List String) :=
      fun q => some (if q then "`x`" else "x", q, [])
    let sem : Bool → Unit → Bool := fun q _ => q
    (∀ q t c ps, canon q = some (t, c, ps) → ∀ db, (∀ p ∈ ps, True) → sem c db = sem q db) ∧
      (∀ q₁ q₂ t c₁ c₂ p₁ p₂, canon q₁ = some (t, c₁, p₁) → canon q₂ = some (t, c₂, p₂) →
        (c₁ == c₂) = true → ∀ db, sem c₁ db = sem c₂ db) ∧
      (true == false) = true ∧ sem true () ≠ sem false () := by
  refine ⟨fun q t c ps h _ _ => ?_, fun q₁ q₂ t c₁ c₂ p₁ p₂ h₁ h₂ _ _ => ?_, rfl, by decide⟩
  · simp only [Option.some.injEq, Prod.mk.injEq] at h
    rw [← h.2.1]
  · simp only [Option.some.injEq, Prod.mk.injEq] at h₁ h₂
    obtain ⟨t₁, rfl, -⟩ := h₁
    obtain ⟨t₂, rfl, -⟩ := h₂
    cases q₁ <;> cases q₂ <;> first | rfl | exact absurd (t₁.trans t₂.symm) (by decide)

#print axioms query_only_counterexample

end RustCanonical
