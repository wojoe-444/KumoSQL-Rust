/-!
Lane R of #182: rewriting the first join of `(A LEFT B ON p) RIGHT/FULL C ON q`, filtered by
a final `WHERE g`, to an INNER join.

Model:
* Rows of `A`, `B` and `C` have arbitrary types. Each side's NULL-extension row is a fixed
  value `padA`, `padB` or `padC` of that same type, so a real row may equal the padding
  row, as an all-NULL row can in SQL. Nothing in the model can tell the two apart.
* `p`, `q` and `g` are arbitrary total `Bool` functions meaning "the predicate is TRUE".
  FALSE and UNKNOWN both map to `false`. The later `ON q` sees the whole `(a, b)` row
  of the left join.
* Bags are lists with duplicates, compared with `List.Perm`.

Results, universal over `A`, `B` and `C` for fixed `p`, `q`, `g` and padding rows:
* `right_iff`: the RIGHT query keeps its bag iff, whenever `q a padB c` holds, `g` rejects
  both `(a, padB, c)` and `(padA, padB, c)`.
* `full_iff`: the FULL query additionally needs `g` to reject `(a, padB, padC)` for every
  `a`, whatever `q` is.
Neither condition mentions `p`. Necessity uses `B = []`, where every `a` is padded. The
first RIGHT witness repeats `a` in `A`, so it still separates the queries when `a = padA`
and the two output rows coincide.

Scope: this is a model result. It proves nothing about SQL parsing, lowering, Rust
execution, a three-valued evaluation of a particular predicate language, or which
GoogleSQL expressions satisfy the guard. Self-contained; no imports.
-/

namespace JoinTrial.OuterGuard

variable {α β γ : Type}

/-! ### Joins over bags -/

/-- An outer side's output for one driving row: the matches, or the one padding row. -/
def orPad {δ : Type} (pad : δ) : List δ → List δ
  | [] => [pad]
  | x :: xs => x :: xs

theorem orPad_of_ne_nil {δ : Type} (pad : δ) {xs : List δ} (h : xs ≠ []) :
    orPad pad xs = xs := by
  cases xs with
  | nil => exact absurd rfl h
  | cons => rfl

def innerJoin (p : α → β → Bool) (A : List α) (B : List β) : List (α × β) :=
  A.flatMap fun a => (B.filter (p a)).map fun b => (a, b)

def leftJoin (padB : β) (p : α → β → Bool) (A : List α) (B : List β) : List (α × β) :=
  A.flatMap fun a => orPad (a, padB) ((B.filter (p a)).map fun b => (a, b))

/-- The rows that LEFT adds to INNER: one `(a, padB)` for each `a` occurrence with no match. -/
def padded (padB : β) (p : α → β → Bool) (A : List α) (B : List β) : List (α × β) :=
  A.flatMap fun a => if (B.filter (p a)).isEmpty then [(a, padB)] else []

/-- The rows of `L` that join one right row `c`. -/
def hits (q : α → β → γ → Bool) (L : List (α × β)) (c : γ) : List (α × β × γ) :=
  (L.filter fun r => q r.1 r.2 c).map fun r => (r.1, r.2, c)

def rightJoin (padA : α) (padB : β) (q : α → β → γ → Bool) (L : List (α × β))
    (C : List γ) : List (α × β × γ) :=
  C.flatMap fun c => orPad (padA, padB, c) (hits q L c)

/-- Rows of `L` that join no row of `C`. -/
def unmatched (q : α → β → γ → Bool) (L : List (α × β)) (C : List γ) : List (α × β) :=
  L.filter fun r => C.all fun c => !q r.1 r.2 c

def fullJoin (padA : α) (padB : β) (padC : γ) (q : α → β → γ → Bool) (L : List (α × β))
    (C : List γ) : List (α × β × γ) :=
  rightJoin padA padB q L C ++ (unmatched q L C).map fun r => (r.1, r.2, padC)

/-! ### The queries and the guards -/

section Queries

variable (padA : α) (padB : β) (padC : γ) (p : α → β → Bool) (q : α → β → γ → Bool)
  (g : α × β × γ → Bool)

/-- `SELECT * FROM (A LEFT JOIN B ON p) RIGHT JOIN C ON q WHERE g`. -/
def rightOriginal (A : List α) (B : List β) (C : List γ) : List (α × β × γ) :=
  (rightJoin padA padB q (leftJoin padB p A B) C).filter g

/-- The same with the first join made INNER. -/
def rightRewritten (A : List α) (B : List β) (C : List γ) : List (α × β × γ) :=
  (rightJoin padA padB q (innerJoin p A B) C).filter g

def fullOriginal (A : List α) (B : List β) (C : List γ) : List (α × β × γ) :=
  (fullJoin padA padB padC q (leftJoin padB p A B) C).filter g

def fullRewritten (A : List α) (B : List β) (C : List γ) : List (α × β × γ) :=
  (fullJoin padA padB padC q (innerJoin p A B) C).filter g

/-- Whenever a padded left row could join `c`, `g` rejects that row and the row that
replaces it when `c` loses its only matches. -/
def RightGuard : Prop :=
  ∀ a c, q a padB c = true → g (a, padB, c) = false ∧ g (padA, padB, c) = false

/-- FULL also emits a padded left row that joins no `c`, so `g` must reject it too. -/
def FullGuard : Prop :=
  RightGuard padA padB q g ∧ ∀ a, g (a, padB, padC) = false

end Queries

/-! ### Bag lemmas -/

theorem flatMap_append_perm {δ ε : Type} (f h : δ → List ε) :
    ∀ xs : List δ, (xs.flatMap fun x => f x ++ h x).Perm (xs.flatMap f ++ xs.flatMap h)
  | [] => List.Perm.refl _
  | x :: xs => by
    simp only [List.flatMap_cons, List.append_assoc]
    refine List.Perm.append_left (f x) ?_
    exact ((flatMap_append_perm f h xs).append_left (h x)).trans (List.perm_append_comm_assoc _ _ _)

theorem flatMap_perm {δ ε : Type} {f f' : δ → List ε} (h : ∀ x, (f x).Perm (f' x)) :
    ∀ xs : List δ, (xs.flatMap f).Perm (xs.flatMap f')
  | [] => List.Perm.refl _
  | x :: xs => by
    simp only [List.flatMap_cons]
    exact (h x).append (flatMap_perm h xs)

theorem orPad_perm {δ : Type} (pad : δ) {xs ys : List δ} (h : xs.Perm ys) :
    (orPad pad xs).Perm (orPad pad ys) := by
  cases xs with
  | nil => rw [List.nil_perm.mp h]
  | cons x xs =>
    cases ys with
    | nil => exact absurd h.length_eq (by simp)
    | cons y ys => exact h

/-- LEFT is INNER plus the padded rows, as bags. -/
theorem left_perm (padB : β) (p : α → β → Bool) (A : List α) (B : List β) :
    (leftJoin padB p A B).Perm (innerJoin p A B ++ padded padB p A B) := by
  have split : ∀ a, orPad (a, padB) ((B.filter (p a)).map fun b => (a, b)) =
      (B.filter (p a)).map (fun b => (a, b)) ++
        (if (B.filter (p a)).isEmpty then [(a, padB)] else []) := by
    intro a
    cases B.filter (p a) <;> simp [orPad]
  unfold leftJoin innerJoin padded
  simp only [split]
  exact flatMap_append_perm _ _ A

theorem rightJoin_perm (padA : α) (padB : β) (q : α → β → γ → Bool) {L L' : List (α × β)}
    (h : L.Perm L') (C : List γ) :
    (rightJoin padA padB q L C).Perm (rightJoin padA padB q L' C) :=
  flatMap_perm (fun _ => orPad_perm _ ((h.filter _).map _)) C

theorem fullJoin_perm (padA : α) (padB : β) (padC : γ) (q : α → β → γ → Bool)
    {L L' : List (α × β)} (h : L.Perm L') (C : List γ) :
    (fullJoin padA padB padC q L C).Perm (fullJoin padA padB padC q L' C) :=
  (rightJoin_perm padA padB q h C).append ((h.filter _).map _)

theorem snd_of_mem_padded {padB : β} {p : α → β → Bool} {A : List α} {B : List β}
    {r : α × β} (h : r ∈ padded padB p A B) : r.2 = padB := by
  simp only [padded, List.mem_flatMap] at h
  obtain ⟨a, -, mem⟩ := h
  split at mem
  · simp at mem; simp [mem]
  · simp at mem

theorem hits_append (q : α → β → γ → Bool) (L L' : List (α × β)) (c : γ) :
    hits q (L ++ L') c = hits q L c ++ hits q L' c := by
  simp [hits, List.filter_append]

/-! ### Sufficiency -/

section Sufficiency

variable {padA : α} {padB : β} {padC : γ} {p : α → β → Bool} {q : α → β → γ → Bool}
  {g : α × β × γ → Bool}

theorem padded_hits_rejected (guard : RightGuard padA padB q g) (A : List α) (B : List β)
    (c : γ) : ∀ x ∈ hits q (padded padB p A B) c, g x = false ∧ g (padA, padB, c) = false := by
  intro x hx
  simp only [hits, List.mem_map, List.mem_filter] at hx
  obtain ⟨r, ⟨mem, hq⟩, rfl⟩ := hx
  have hb := snd_of_mem_padded mem
  obtain ⟨a, b⟩ := r
  simp only at hb hq ⊢
  subst hb
  exact guard a c hq

/-- For one right row, the padded left rows change nothing that `g` keeps. -/
theorem right_row (guard : RightGuard padA padB q g) (A : List α) (B : List β) (c : γ) :
    (orPad (padA, padB, c) (hits q (innerJoin p A B ++ padded padB p A B) c)).filter g =
      (orPad (padA, padB, c) (hits q (innerJoin p A B) c)).filter g := by
  rw [hits_append]
  have rejected := padded_hits_rejected (p := p) guard A B c
  cases hP : hits q (padded padB p A B) c with
  | nil => simp
  | cons x xs =>
    rw [hP] at rejected
    have none : (x :: xs).filter g = [] :=
      List.filter_eq_nil_iff.mpr fun y hy => by simp [(rejected y hy).1]
    have padRow := (rejected x (List.mem_cons_self ..)).2
    cases hI : hits q (innerJoin p A B) c with
    | nil => simp [orPad, none, padRow]
    | cons y ys =>
      rw [orPad_of_ne_nil _ (by simp), orPad_of_ne_nil _ (by simp), List.filter_append, none,
        List.append_nil]

theorem right_eq (guard : RightGuard padA padB q g) (A : List α) (B : List β) (C : List γ) :
    (rightJoin padA padB q (innerJoin p A B ++ padded padB p A B) C).filter g =
      (rightJoin padA padB q (innerJoin p A B) C).filter g := by
  simp only [rightJoin, List.filter_flatMap]
  exact congrArg (fun f => C.flatMap f) (funext (right_row guard A B))

theorem right_sufficient (guard : RightGuard padA padB q g) (A : List α) (B : List β)
    (C : List γ) :
    (rightOriginal padA padB p q g A B C).Perm (rightRewritten padA padB p q g A B C) := by
  unfold rightOriginal rightRewritten
  rw [← right_eq guard A B C]
  exact (rightJoin_perm padA padB q (left_perm padB p A B) C).filter g

theorem full_sufficient (guard : FullGuard padA padB padC q g) (A : List α) (B : List β)
    (C : List γ) :
    (fullOriginal padA padB padC p q g A B C).Perm (fullRewritten padA padB padC p q g A B C) := by
  unfold fullOriginal fullRewritten
  refine ((fullJoin_perm padA padB padC q (left_perm padB p A B) C).filter g).trans ?_
  have none : ((unmatched q (padded padB p A B) C).map fun r => (r.1, r.2, padC)).filter g = [] := by
    refine List.filter_eq_nil_iff.mpr fun y hy => ?_
    simp only [unmatched, List.mem_map, List.mem_filter] at hy
    obtain ⟨⟨a, b⟩, ⟨mem, -⟩, rfl⟩ := hy
    have hb := snd_of_mem_padded mem
    simp only at hb
    subst hb
    simp [guard.2 a]
  simp only [fullJoin, List.filter_append, unmatched, List.map_append] at none ⊢
  rw [right_eq guard.1 A B C, none, List.append_nil]

end Sufficiency

/-! ### Necessity, with explicit witnesses -/

section Necessity

variable {padA : α} {padB : β} {padC : γ} {p : α → β → Bool} {q : α → β → γ → Bool}
  {g : α × β × γ → Bool}

/-- `A = [a, a]`, `B = []`, `C = [c]`: two copies of `(a, padB, c)` against at most one
`(padA, padB, c)`. The double `a` keeps this a witness when `a = padA`. -/
theorem right_witness_double {a : α} {c : γ} (hq : q a padB c = true)
    (hg : g (a, padB, c) = true) :
    ¬ (rightOriginal padA padB p q g [a, a] [] [c]).Perm
      (rightRewritten padA padB p q g [a, a] [] [c]) := by
  intro h
  have len := h.length_eq
  cases hpad : g (padA, padB, c) <;>
    simp [rightOriginal, rightRewritten, rightJoin, leftJoin, innerJoin, hits, orPad, hq, hg,
      hpad] at len

/-- `A = [a]`, `B = []`, `C = [c]`: `(a, padB, c)` is rejected but `(padA, padB, c)` is kept. -/
theorem right_witness_single {a : α} {c : γ} (hq : q a padB c = true)
    (hg : g (a, padB, c) = false) (hpad : g (padA, padB, c) = true) :
    ¬ (rightOriginal padA padB p q g [a] [] [c]).Perm
      (rightRewritten padA padB p q g [a] [] [c]) := by
  intro h
  have len := h.length_eq
  simp [rightOriginal, rightRewritten, rightJoin, leftJoin, innerJoin, hits, orPad, hq, hg,
    hpad] at len

/-- `A = [a]`, `B = []`, `C = []`: FULL keeps the padded `(a, padB, padC)`, INNER has nothing. -/
theorem full_witness_unmatched {a : α} (hg : g (a, padB, padC) = true) :
    ¬ (fullOriginal padA padB padC p q g [a] [] []).Perm
      (fullRewritten padA padB padC p q g [a] [] []) := by
  intro h
  have len := h.length_eq
  simp [fullOriginal, fullRewritten, fullJoin, rightJoin, unmatched, leftJoin, innerJoin, orPad,
    hg] at len

/-- With `C = [c]` and `q a padB c`, the padded row joins `c`, so FULL adds nothing to RIGHT. -/
theorem full_eq_right_of_hit {a : α} {c : γ} (hq : q a padB c = true) (A : List α)
    (hA : ∀ x ∈ A, x = a) :
    fullOriginal padA padB padC p q g A [] [c] = rightOriginal padA padB p q g A [] [c] ∧
      fullRewritten padA padB padC p q g A [] [c] = rightRewritten padA padB p q g A [] [c] := by
  have unm : unmatched q (leftJoin padB p A []) [c] = [] := by
    refine List.filter_eq_nil_iff.mpr fun r hr => ?_
    simp only [leftJoin, List.mem_flatMap, List.filter_nil, List.map_nil, orPad,
      List.mem_singleton] at hr
    obtain ⟨x, hx, rfl⟩ := hr
    simp [hA x hx, hq]
  constructor
  · simp [fullOriginal, rightOriginal, fullJoin, unm]
  · simp [fullRewritten, rightRewritten, fullJoin, unmatched, innerJoin]

theorem right_necessary
    (h : ∀ A B C, (rightOriginal padA padB p q g A B C).Perm (rightRewritten padA padB p q g A B C)) :
    RightGuard padA padB q g := by
  intro a c hq
  have hg : g (a, padB, c) = false := by
    cases e : g (a, padB, c)
    · rfl
    · exact absurd (h [a, a] [] [c]) (right_witness_double hq e)
  refine ⟨hg, ?_⟩
  cases e : g (padA, padB, c)
  · rfl
  · exact absurd (h [a] [] [c]) (right_witness_single hq hg e)

theorem full_necessary
    (h : ∀ A B C,
      (fullOriginal padA padB padC p q g A B C).Perm (fullRewritten padA padB padC p q g A B C)) :
    FullGuard padA padB padC q g := by
  refine ⟨?_, fun a => ?_⟩
  · intro a c hq
    have double := full_eq_right_of_hit (padA := padA) (padC := padC) (p := p) (g := g) hq [a, a] (by simp)
    have single := full_eq_right_of_hit (padA := padA) (padC := padC) (p := p) (g := g) hq [a] (by simp)
    have hg : g (a, padB, c) = false := by
      cases e : g (a, padB, c)
      · rfl
      · refine absurd (h [a, a] [] [c]) ?_
        rw [double.1, double.2]
        exact right_witness_double hq e
    refine ⟨hg, ?_⟩
    cases e : g (padA, padB, c)
    · rfl
    · refine absurd (h [a] [] [c]) ?_
      rw [single.1, single.2]
      exact right_witness_single hq hg e
  · cases e : g (a, padB, padC)
    · rfl
    · exact absurd (h [a] [] []) (full_witness_unmatched e)

end Necessity

/-! ### The characterizations -/

theorem right_iff (padA : α) (padB : β) (p : α → β → Bool) (q : α → β → γ → Bool)
    (g : α × β × γ → Bool) :
    (∀ A B C, (rightOriginal padA padB p q g A B C).Perm (rightRewritten padA padB p q g A B C)) ↔
      RightGuard padA padB q g :=
  ⟨right_necessary, fun guard => right_sufficient guard⟩

theorem full_iff (padA : α) (padB : β) (padC : γ) (p : α → β → Bool) (q : α → β → γ → Bool)
    (g : α × β × γ → Bool) :
    (∀ A B C,
      (fullOriginal padA padB padC p q g A B C).Perm (fullRewritten padA padB padC p q g A B C)) ↔
      FullGuard padA padB padC q g :=
  ⟨full_necessary, fun guard => full_sufficient guard⟩

#print axioms right_iff
#print axioms full_iff

/-! ### Instances over nullable rows

Rows are `Option Nat`, with `none` as the all-NULL row on each side. -/

section Instances

abbrev N := Option Nat

/-- `WHERE b IS NOT NULL` rejects every row with a NULL `b`, so both rewrites hold for any
`p` and `q`. -/
theorem notNullB_full (p : N → N → Bool) (q : N → N → N → Bool) (A B C : List N) :
    (fullOriginal none none none p q (fun r => r.2.1.isSome) A B C).Perm
      (fullRewritten none none none p q (fun r => r.2.1.isSome) A B C) :=
  (full_iff none none none p q _).mpr ⟨fun _ _ _ => ⟨rfl, rfl⟩, fun _ => rfl⟩ A B C

/-- Rejecting only `(a, padB, c)` is not enough. With `q := c IS NOT NULL` and
`g := a IS NOT NULL → b IS NOT NULL`, the row `(NULL, NULL, c)` that replaces it under
INNER is kept. -/
theorem padA_row_needed :
    ¬ ∀ A B C : List N,
      (rightOriginal none none (fun _ _ => true) (fun _ _ c => c.isSome)
        (fun r => !r.1.isSome || r.2.1.isSome) A B C).Perm
      (rightRewritten none none (fun _ _ => true) (fun _ _ c => c.isSome)
        (fun r => !r.1.isSome || r.2.1.isSome) A B C) := by
  rw [right_iff]
  intro guard
  have := (guard (some 0) (some 0) rfl).2
  cases this

/-- RIGHT can hold while FULL fails. With `q := FALSE` the RIGHT guard holds vacuously,
but `g := a IS NOT NULL` keeps the FULL-only row `(0, NULL, NULL)`. -/
theorem right_not_full :
    RightGuard (none : N) (none : N) (fun _ _ _ => false) (fun r : N × N × N => r.1.isSome) ∧
      ¬ FullGuard (none : N) (none : N) (none : N) (fun _ _ _ => false)
        (fun r : N × N × N => r.1.isSome) := by
  refine ⟨fun _ _ h => (by cases h), fun guard => ?_⟩
  have := guard.2 (some 0)
  cases this

/-- The double-`A` witness at `a = padA`: with all rows NULL, the two `(NULL, NULL, c)`
rows from LEFT outnumber the single replacement row from INNER. -/
theorem double_witness_at_pad (c : N) :
    ¬ (rightOriginal (none : N) (none : N) (fun _ _ => true) (fun _ _ _ => true)
        (fun _ => true) [none, none] [] [c]).Perm
      (rightRewritten (none : N) (none : N) (fun _ _ => true) (fun _ _ _ => true)
        (fun _ => true) [none, none] [] [c]) :=
  right_witness_double rfl rfl

/-- A single `a` cannot detect this: at `a = padA` both sides are `[(NULL, NULL, c)]`,
although `g` keeps the padded row. -/
theorem single_witness_blind_at_pad (c : N) :
    rightOriginal (none : N) (none : N) (fun _ _ => true) (fun _ _ _ => true)
        (fun _ => true) [none] [] [c] =
      rightRewritten (none : N) (none : N) (fun _ _ => true) (fun _ _ _ => true)
        (fun _ => true) [none] [] [c] := by
  simp [rightOriginal, rightRewritten, rightJoin, leftJoin, innerJoin, hits, orPad]

end Instances

end JoinTrial.OuterGuard
