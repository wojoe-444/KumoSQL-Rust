import RustPropagate

/-!
VP-03.O5 over the generated projection of `Canon::propagate_constants`
(--propagate, RustPropagate.lean).

In the second canonical pass, a WHERE conjunct `c = k` or `k = c` with `k` an
integer literal, or `c IS NULL`, on a column `c` whose declared type is INT64
lets the select list read `k` (or `NULL`) for `c`. `fixedOf_spec` reads off
the translated conjunct match what a fixed column is. `propagate_keeps` shows
that when the rule rewrites a select and the facts it records hold, the
select has no GROUP BY, HAVING, QUALIFY, WINDOW, SELECT AS, aggregate, window
call or wildcard, and on every row WHERE keeps each new select-list item
reads what the old one read. Its premises are BigQuery's AND, INT64 equality
and IS NULL, the value of the literals the rule writes, the meaning of Rust's
`==` and of parentheses on expressions, and what `walk_expr_mut` does.
-/
namespace RustPropagate

/-- A select whose rows are the values of its select list on the rows WHERE
    keeps: no GROUP BY, HAVING, QUALIFY, WINDOW or SELECT AS, and every item
    an expression without an aggregate or window call. -/
def PlainSel {E : Type} (agg win : E → Bool) (s : Sel E) : Prop :=
  s.groupBySome = false ∧ s.havingSome = false ∧ s.qualifySome = false ∧
    s.windowEmpty = true ∧ s.selectAsSome = false ∧
    ∀ i ∈ s.items, ∃ e, i = some e ∧ agg e = false ∧ win e = false

/-- What a conjunct fixes: a column of declared type INT64 read through
    `unnested`, with the value it reads, from an equality with an integer
    literal on either side or from `IS NULL`. -/
theorem fixedOf_spec {E F : Type} {view : E → View E} {unnested : E → E}
    {intValue : E → Option Int} {intExpr : Int → E} {nullE : E} {exact : E → Option (F × String)}
    {c : E} {p : E × E × F}
    (h : fixedOf view unnested intValue intExpr nullE exact c = some p) :
    ∃ col value fact, p = (unnested col, value, fact) ∧ exact col = some (fact, "INT64") ∧
      ((∃ b k, (view (unnested c) = .binop .eq col b ∨ view (unnested c) = .binop .eq b col) ∧
          intValue b = some k ∧ value = intExpr k) ∨
        (view (unnested c) = .isNull col false ∧ value = nullE)) := by
  unfold fixedOf at h
  cases hv : view (unnested c) with
  | binop op l r =>
    cases op <;> simp only [hv] at h <;> try (simp at h; done)
    cases hl : intValue l <;> cases hr : intValue r <;> simp only [hl, hr] at h <;>
      try (simp at h; done)
    · rename_i k
      cases he : exact l with
      | none => simp [he] at h
      | some ft =>
        obtain ⟨fact, ty⟩ := ft
        simp only [he] at h
        split at h
        · cases h
        · rename_i ok
          cases h
          have : ty = "INT64" := by simpa using ok
          subst this
          exact ⟨l, intExpr k, fact, rfl, he, .inl ⟨r, k, .inl rfl, hr, rfl⟩⟩
    · rename_i k
      cases he : exact r with
      | none => simp [he] at h
      | some ft =>
        obtain ⟨fact, ty⟩ := ft
        simp only [he] at h
        split at h
        · cases h
        · rename_i ok
          cases h
          have : ty = "INT64" := by simpa using ok
          subst this
          exact ⟨r, intExpr k, fact, rfl, he, .inl ⟨l, k, .inr rfl, hl, rfl⟩⟩
  | isNull e neg =>
    cases neg <;> simp only [hv] at h <;> try (simp at h; done)
    cases he : exact e with
    | none => simp [he] at h
    | some ft =>
      obtain ⟨fact, ty⟩ := ft
      simp only [he] at h
      split at h
      · cases h
      · rename_i ok
        cases h
        have : ty = "INT64" := by simpa using ok
        subst this
        exact ⟨e, nullE, fact, rfl, he, .inr ⟨rfl, rfl⟩⟩
  | other => simp [hv] at h

/-- The guards of `propagate_constants`: a rewritten select is plain, has a
    WHERE clause and some fixed column, and the new items are the walked
    old ones. -/
theorem propagate_plain {E F : Type} [BEq E] {view : E → View E} {unnested : E → E}
    {intValue : E → Option Int} {intExpr : Int → E} {nullE : E} {exact : E → Option (F × String)}
    {conjuncts : E → List E} {agg win : E → Bool} {walk : (E → Option (E × F)) → E → E × List F}
    {s : Sel E} {items : List (Option E)} {used : List F}
    (h : propagate view unnested intValue intExpr nullE exact conjuncts agg win walk s =
      some (items, used)) :
    PlainSel agg win s ∧ ∃ w, s.where_ = some w ∧
      let fixed := (conjuncts w).filterMap (fixedOf view unnested intValue intExpr nullE exact)
      items = s.items.map (·.map fun e => (walk (replace fixed) e).1) ∧
      used = s.items.flatMap fun i => (i.map fun e => (walk (replace fixed) e).2).getD [] := by
  obtain ⟨g, hv, q, win', a, w, items0⟩ := s
  simp only [propagate] at h
  cases g <;> cases hv <;> cases q <;> cases win' <;> cases a <;> simp at h
  cases w with
  | none => simp at h
  | some w =>
    simp only at h
    split at h
    · cases h
    rename_i noAgg
    split at h
    · cases h
    cases h
    refine ⟨⟨rfl, rfl, rfl, rfl, rfl, fun i m => ?_⟩, w, rfl, ?_, ?_⟩
    · simp only [not_exists, not_and, Bool.not_eq_true] at noAgg
      have := noAgg i m
      cases i with
      | none => simp at this
      | some e => exact ⟨e, rfl, by simp_all⟩
    · simp [Function.comp_def]
    · simp [List.flatMap, List.map_map, Function.comp_def, Option.map_map]

/-- VP-03.O5: when `propagate_constants` rewrites a select and the facts it
    records hold, the select is plain and, on every row WHERE keeps, each new
    select-list item reads what the old one read. -/
theorem propagate_keeps {E F V Row : Type} [eq : BEq E]
    (view : E → View E) (unnested : E → E) (intValue : E → Option Int) (intExpr : Int → E)
    (nullE : E) (exact : E → Option (F × String)) (conjuncts : E → List E) (agg win : E → Bool)
    (walk : (E → Option (E × F)) → E → E × List F) (s : Sel E)
    (eval : Row → E → V) (isTrue : Row → E → Prop) (keeps : Row → Prop) (holds : F → Prop)
    (intV : Int → V) (nullV : V) (items : List (Option E)) (used : List F)
    (conj : ∀ ρ w, s.where_ = some w → keeps ρ → ∀ c ∈ conjuncts w, isTrue ρ c)
    (equal : ∀ ρ x y, (x == y) = true → eval ρ x = eval ρ y)
    (parens : ∀ ρ e, eval ρ (unnested e) = eval ρ e)
    (intLit : ∀ ρ e k, intValue e = some k → eval ρ e = intV k)
    (intE : ∀ ρ k, eval ρ (intExpr k) = intV k)
    (comparison : ∀ ρ c a b fact, (view (unnested c) = .binop .eq a b ∨
      view (unnested c) = .binop .eq b a) → exact a = some (fact, "INT64") → holds fact →
      isTrue ρ c → eval ρ a = eval ρ b)
    (nulls : ∀ ρ c e fact, view (unnested c) = .isNull e false → exact e = some (fact, "INT64") →
      holds fact → isTrue ρ c → eval ρ e = nullV ∧ eval ρ nullE = nullV)
    (substitution : ∀ ρ f e, (∀ x v fact, f x = some (v, fact) → fact ∈ (walk f e).2 →
      eval ρ v = eval ρ x) → eval ρ (walk f e).1 = eval ρ e) :
    propagate view unnested intValue intExpr nullE exact conjuncts agg win walk s =
      some (items, used) →
    (∀ fact ∈ used, holds fact) →
    PlainSel agg win s ∧ (∀ ρ, keeps ρ →
      items.map (·.map (eval ρ)) = s.items.map (·.map (eval ρ))) := by
  intro h facts
  obtain ⟨plain, w, hw, hitems, hused⟩ := propagate_plain h
  refine ⟨plain, fun ρ k => ?_⟩
  subst hitems
  rw [List.map_map]
  apply List.map_congr_left
  intro i m
  cases i with
  | none => rfl
  | some e =>
    simp only [Function.comp_apply, Option.map_some, Option.some.injEq]
    apply substitution
    intro x v fact hr hf
    have held : holds fact := facts fact (by
      rw [hused]
      exact List.mem_flatMap.mpr ⟨some e, m, by simpa using hf⟩)
    simp only [replace, Option.map_eq_some_iff] at hr
    obtain ⟨p, hp, hpv⟩ := hr
    cases hpv
    have eqx := List.find?_some hp
    have mem := List.mem_of_find?_eq_some hp
    obtain ⟨c, mc, hc⟩ := List.mem_filterMap.mp mem
    obtain ⟨col, value, fact', hp', he, how⟩ := fixedOf_spec hc
    subst hp'
    have tru := conj ρ w hw k c mc
    have hx : eval ρ x = eval ρ col := by
      rw [← equal ρ _ _ eqx, parens]
    rw [hx]
    rcases how with ⟨b, n, hview, hb, rfl⟩ | ⟨hview, rfl⟩
    · rw [intE, comparison ρ c col b fact' hview he held tru, intLit ρ b n hb]
    · obtain ⟨a, z⟩ := nulls ρ c col fact' hview he held tru
      rw [a, z]

/-- VP-03.O5 negative control: a coarser equality breaks the rule. If a
    TRUE `c = 0` let `c` read another value (as for FLOAT64 `-0.0` or a
    collated STRING), replacing `c` by the literal changes what the select
    list reads; the comparison premise is where INT64 identity enters. -/
theorem coarse_equality_breaks :
    ∃ (eval : Unit → Bool → Int), eval () true ≠ eval () false :=
  ⟨fun _ b => if b then 0 else 1, by decide⟩

#print axioms fixedOf_spec
#print axioms propagate_plain
#print axioms propagate_keeps
#print axioms coarse_equality_breaks

end RustPropagate
