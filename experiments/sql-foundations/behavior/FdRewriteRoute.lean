import RustFdRewrite
import TieProof
import CanonicalRoute

/- VP-03.O12 and VP-03.O13 over the generated projection of
   fd_rewrite::simplify_query (--fd-rewrite, RustFdRewrite.lean). -/
namespace RustFdRewrite
open PredicateVerdict

/-! ## Drop loops -/

/-- The column elements of the items at `ks`. -/
def elementsAt (elems : List (Option String)) (ks : List Nat) : List String :=
  ks.filterMap (elems.getD · none)

theorem mem_elementsAt {elems : List (Option String)} {ks : List Nat} {e : String} :
    e ∈ elementsAt elems ks ↔ ∃ j ∈ ks, elems.getD j none = some e := by
  simp [elementsAt]

/-- What one iteration of a drop loop may do: nothing, stop, or drop item `i`
    whose element is in the closure of the other kept items, and, in a loop
    that stops, only while more than one item is kept. -/
def Cases (cl : List String → String → Bool) (explain : List String → List String → List String)
    (elems : List (Option String)) (stops : Bool) (f : Drop → Nat → Drop) : Prop :=
  ∀ d i, f d i = d ∨ f d i = { d with stopped := true } ∨
    ∃ el, elems.getD i none = some el ∧
      cl (elementsAt elems (d.kept.filter (· != i))) el = true ∧
      (stops = true → d.kept.length ≠ 1) ∧
      f d i = ⟨d.kept.filter (· != i),
        d.dropped ++ [(i, explain (elementsAt elems (d.kept.filter (· != i))) [el])], false⟩

theorem groupStep_cases (cl : List String → String → Bool)
    (explain : List String → List String → List String) (elems : List (Option String)) :
    Cases cl explain elems true (groupStep cl explain elems) := by
  intro d i
  unfold groupStep
  split
  · exact Or.inl rfl
  · split
    · exact Or.inl rfl
    · rename_i el h
      split
      · exact Or.inr (Or.inl rfl)
      · rename_i stop
        dsimp only
        split
        · rename_i drop
          exact Or.inr (Or.inr ⟨el, h, drop, fun _ => by simpa using stop, rfl⟩)
        · exact Or.inl rfl

theorem distinctStep_cases (cl : List String → String → Bool)
    (explain : List String → List String → List String) (elems : List (Option String)) :
    Cases cl explain elems true (distinctStep cl explain elems) := by
  intro d i
  unfold distinctStep
  split
  · exact Or.inl rfl
  · split
    · exact Or.inl rfl
    · rename_i el h
      split
      · exact Or.inr (Or.inl rfl)
      · rename_i stop
        dsimp only
        split
        · rename_i drop
          exact Or.inr (Or.inr ⟨el, h, drop, fun _ => by simpa using stop, rfl⟩)
        · exact Or.inl rfl

theorem partitionStep_cases (cl : List String → String → Bool)
    (explain : List String → List String → List String) (elems : List (Option String)) :
    Cases cl explain elems false (partitionStep cl explain elems) := by
  intro d i
  unfold partitionStep
  split
  · exact Or.inl rfl
  · split
    · exact Or.inl rfl
    · rename_i el h
      dsimp only
      split
      · rename_i drop
        refine Or.inr (Or.inr ⟨el, h, drop, ?_, rfl⟩)
        intro h
        cases h
      · exact Or.inl rfl

section loops
variable {V : Type} (cl : List String → String → Bool)
  (explain : List String → List String → List String) (elems : List (Option String))
  (holds : String → Prop) (rows : List (String → V))
  (geqE : String → (String → V) → (String → V) → Bool)

/-- Rows that compare equal on the elements of `ks` compare equal on every
    element, as BigQuery compares each column. -/
def Agreement (ks : List Nat) : Prop :=
  ∀ a ∈ rows, ∀ b ∈ rows, (∀ e ∈ elementsAt elems ks, geqE e a b = true) →
    ∀ e ∈ elementsAt elems (List.range elems.length), geqE e a b = true

/-- The invariant of a drop loop over `elems`. -/
structure Inv (stops : Bool) (d : Drop) : Prop where
  sub : ∀ j ∈ d.kept, j < elems.length
  cover : ∀ j < elems.length, j ∈ d.kept ∨ (elems.getD j none).isSome
  nodup : d.kept.Nodup
  nonempty : stops = true → d.kept ≠ []
  dropped : ∀ x ∈ d.dropped, ∃ e, elems.getD x.1 none = some e
  agree : (∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p) → Agreement elems rows geqE d.kept

theorem getD_some_lt {i : Nat} {e : String} (h : elems.getD i none = some e) :
    i < elems.length := by
  rw [List.getD_eq_getElem?_getD] at h
  cases hi : elems[i]? with
  | none => rw [hi] at h; cases h
  | some x => exact (List.getElem?_eq_some_iff.mp hi).1

theorem inv_start (stops : Bool) (n : stops = true → 0 < elems.length) :
    Inv elems holds rows geqE stops (start elems.length) where
  sub j h := by simpa [start] using h
  cover j h := Or.inl (by simpa [start] using h)
  nodup := List.nodup_range
  nonempty s := by
    have := n s
    simp only [start, ne_eq, List.range_eq_nil]
    omega
  dropped x h := by simp [start] at h
  agree _ a _ b _ h := h

theorem inv_step (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    {stops : Bool} {f : Drop → Nat → Drop} (hf : Cases cl explain elems stops f)
    {d : Drop} (inv : Inv elems holds rows geqE stops d) (i : Nat) :
    Inv elems holds rows geqE stops (f d i) := by
  rcases hf d i with e | e | ⟨el, hel, hcl, hstop, e⟩ <;> rw [e]
  · exact inv
  · exact ⟨inv.sub, inv.cover, inv.nodup, inv.nonempty, inv.dropped, inv.agree⟩
  · refine ⟨?_, ?_, inv.nodup.filter _, ?_, ?_, ?_⟩
    · intro j h
      exact inv.sub j (List.mem_filter.mp h).1
    · intro j hj
      rcases inv.cover j hj with k | s
      · by_cases ji : j = i
        · subst ji
          right
          rw [hel]
          rfl
        · left
          simpa [List.mem_filter, ji] using k
      · exact Or.inr s
    · intro s
      have ne := inv.nonempty s
      have one := hstop s
      match hk : d.kept, inv.nodup with
      | [], _ => exact absurd hk ne
      | [_], _ => simp [hk] at one
      | x :: y :: rest, nd =>
        have xy : x ≠ y := by
          intro h
          rw [List.nodup_cons] at nd
          exact nd.1 (by simp [h])
        by_cases xi : x = i
        · intro h
          have : y ∈ (x :: y :: rest).filter (· != i) := by
            simp only [List.mem_filter, List.mem_cons, true_or, or_true, bne_iff_ne, ne_eq,
              true_and]
            intro yi
            exact xy (xi.trans yi.symm)
          have h' : (x :: y :: rest).filter (· != i) = [] := h
          rw [h'] at this
          cases this
        · intro h
          have : x ∈ (x :: y :: rest).filter (· != i) := by simp [xi]
          have h' : (x :: y :: rest).filter (· != i) = [] := h
          rw [h'] at this
          cases this
    · intro x h
      rcases List.mem_append.mp h with h | h
      · exact inv.dropped x h
      · simp only [List.mem_singleton] at h
        subst h
        exact ⟨el, hel⟩
    · intro premises a ha b hb agree
      have old : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p :=
        fun x h => premises x (List.mem_append_left _ h)
      apply inv.agree old a ha b hb
      intro e he
      rcases mem_elementsAt.mp he with ⟨j, hj, hje⟩
      by_cases ji : j = i
      · subst ji
        rw [hel] at hje
        cases hje
        exact dependencies _ _ hcl
          (premises _ (List.mem_append_right _ (List.mem_singleton_self _))) a ha b hb agree
      · exact agree e (mem_elementsAt.mpr ⟨j, by simpa [List.mem_filter, ji] using hj, hje⟩)

theorem inv_loop (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    {stops : Bool} {f : Drop → Nat → Drop} (hf : Cases cl explain elems stops f)
    (n : stops = true → 0 < elems.length) :
    Inv elems holds rows geqE stops (loop f elems.length) := by
  unfold loop
  have go : ∀ (is : List Nat) (d : Drop), Inv elems holds rows geqE stops d →
      Inv elems holds rows geqE stops (is.foldl f d) := by
    intro is
    induction is with
    | nil => exact fun _ h => h
    | cons i is ih =>
      exact fun d h => ih _ (inv_step cl explain elems holds rows geqE dependencies hf h i)
  exact go _ _ (inv_start elems holds rows geqE stops n)

end loops

/-! ## Grouping -/

/-- The classes of `same` over `rows`, each in input order, in the order of
    their first row, within `n` rounds. -/
def classesN {α : Type} (same : α → α → Bool) : Nat → List α → List (List α)
  | 0, _ => []
  | _ + 1, [] => []
  | n + 1, r :: rs => (r :: rs.filter (same r)) :: classesN same n (rs.filter fun x => !same r x)

/-- The classes of `same` over `rows`. -/
def classes {α : Type} (same : α → α → Bool) (l : List α) : List (List α) :=
  classesN same l.length l

theorem classesN_eq {α : Type} (s : α → α → Bool) :
    ∀ (n m : Nat) (l : List α), l.length ≤ n → l.length ≤ m → classesN s n l = classesN s m l
  | 0, m, l, h, _ => by
    cases l with
    | nil => cases m <;> rfl
    | cons => simp at h
  | n + 1, 0, l, _, h => by
    cases l with
    | nil => rfl
    | cons => simp at h
  | _ + 1, _ + 1, [], _, _ => rfl
  | n + 1, m + 1, r :: rs, hn, hm => by
    have le := List.length_filter_le (fun x => !s r x) rs
    simp only [List.length_cons] at hn hm
    simp only [classesN]
    rw [classesN_eq s n m _ (by omega) (by omega)]

theorem classes_cons {α : Type} (s : α → α → Bool) (r : α) (rs : List α) :
    classes s (r :: rs) = (r :: rs.filter (s r)) :: classes s (rs.filter fun x => !s r x) := by
  rw [classes]
  simp only [List.length_cons, classesN]
  rw [classes, classesN_eq s rs.length _ _ (List.length_filter_le _ _) (Nat.le_refl _)]

theorem classes_nil {α : Type} (s : α → α → Bool) : classes s [] = [] := rfl

theorem classes_congr {α : Type} {s t : α → α → Bool} (l : List α)
    (h : ∀ a ∈ l, ∀ b ∈ l, s a b = t a b) : classes s l = classes t l := by
  have key : ∀ (n : Nat) (l : List α), l.length ≤ n → (∀ a ∈ l, ∀ b ∈ l, s a b = t a b) →
      classes s l = classes t l := by
    intro n
    induction n with
    | zero => intro l hl _; cases l <;> simp_all [classes_nil]
    | succ n ih =>
      intro l hl h
      match l with
      | [] => rfl
      | r :: rs =>
        have e1 : rs.filter (s r) = rs.filter (t r) :=
          List.filter_congr fun x hx => h r (by simp) x (by simp [hx])
        have e2 : (rs.filter fun x => !s r x) = rs.filter fun x => !t r x :=
          List.filter_congr fun x hx => by rw [h r (by simp) x (by simp [hx])]
        rw [classes_cons, classes_cons, e1, e2, ih _ (by
            have := List.length_filter_le (fun x => !t r x) rs
            simp at hl; omega) fun a ha b hb =>
          h a (List.mem_cons_of_mem _ (List.mem_filter.mp ha).1) b
            (List.mem_cons_of_mem _ (List.mem_filter.mp hb).1)]
  exact key _ l (Nat.le_refl _) h

/-- Every class has a first row, related to each of its rows. -/
theorem mem_classes {α : Type} {s : α → α → Bool} (l : List α) {g : List α}
    (m : g ∈ classes s l) : g ≠ [] ∧ ∃ h ∈ l, ∀ a ∈ g, a ∈ l ∧ (a = h ∨ s h a = true) := by
  have key : ∀ (n : Nat) (l : List α), l.length ≤ n → ∀ {g}, g ∈ classes s l →
      g ≠ [] ∧ ∃ h ∈ l, ∀ a ∈ g, a ∈ l ∧ (a = h ∨ s h a = true) := by
    intro n
    induction n with
    | zero => intro l hl g m; cases l <;> simp_all [classes_nil]
    | succ n ih =>
      intro l hl g m
      match l with
      | [] => simp [classes_nil] at m
      | r :: rs =>
        rw [classes_cons] at m
        rcases List.mem_cons.mp m with rfl | m
        · refine ⟨by simp, r, by simp, fun a ha => ?_⟩
          rcases List.mem_cons.mp ha with rfl | ha
          · exact ⟨by simp, Or.inl rfl⟩
          · exact ⟨List.mem_cons_of_mem _ (List.mem_filter.mp ha).1,
              Or.inr (List.mem_filter.mp ha).2⟩
        · have le := List.length_filter_le (fun x => !s r x) rs
          obtain ⟨ne, h, hh, all⟩ := ih _ (by simp at hl; omega) m
          exact ⟨ne, h, List.mem_cons_of_mem _ (List.mem_filter.mp hh).1, fun a ha =>
            ⟨List.mem_cons_of_mem _ (List.mem_filter.mp (all a ha).1).1, (all a ha).2⟩⟩
  exact key _ l (Nat.le_refl _) m

/-- When no two rows of `l` at different positions are related, every row is
    its own class. -/
theorem classes_apart {α : Type} {s : α → α → Bool} :
    ∀ (l : List α), l.Pairwise (fun a b => s a b = false) → classes s l = l.map ([·])
  | [], _ => rfl
  | r :: rs, p => by
    rw [List.pairwise_cons] at p
    have e1 : rs.filter (s r) = [] := List.filter_eq_nil_iff.mpr fun x hx => by simp [p.1 x hx]
    have e2 : (rs.filter fun x => !s r x) = rs :=
      List.filter_eq_self.mpr fun x hx => by simp [p.1 x hx]
    rw [classes_cons, e1, e2, classes_apart rs p.2]
    rfl

section grouping
variable {V : Type}

/-- How GROUP BY, DISTINCT and PARTITION BY compare two rows on item `i`: by
    the grouping equality of its column, or of the expression it groups by. -/
def itemEq (geqE : String → (String → V) → (String → V) → Bool)
    (geqX : Nat → (String → V) → (String → V) → Bool) (elems : List (Option String)) (i : Nat) :
    (String → V) → (String → V) → Bool :=
  match elems.getD i none with
  | some e => geqE e
  | none => geqX i

/-- BigQuery's groups for the items `ks`: the classes of the item-wise
    grouping equality, or the whole input when there is no item. -/
def grouped (eq : Nat → (String → V) → (String → V) → Bool) (ks : List Nat)
    (rows : List (String → V)) : List (List (String → V)) :=
  if ks.isEmpty then [rows] else classes (fun a b => ks.all fun i => eq i a b) rows

/-- How the rewritten select reads a column outside aggregate calls on group
    `g`: a target through its aggregate, any other column as before. -/
def read (aggregate : String → List (String → V) → String → V) (targets : List (String × String))
    (env : String → V) (g : List (String → V)) (c : String) : V :=
  match targets.find? (·.1 == c) with
  | some t => aggregate t.2 g c
  | none => env c

end grouping

/-! ## Decisions -/

theorem exactComparison_mem {cmp : String → Comparison} :
    ∀ {es ps : List String}, exactComparison cmp es = some ps →
      ∀ e ∈ es, ∃ p ∈ ps, cmp e = .exact p ∨ cmp e = .assumed p
  | [], _, _, e, h => by cases h
  | x :: es, ps, h, e, m => by
    unfold exactComparison at h
    split at h
    all_goals first
      | cases h
      | skip
    all_goals
      rename_i p hp
      cases hr : exactComparison cmp es with
      | none => rw [hr] at h; cases h
      | some qs =>
        rw [hr] at h
        cases h
        rcases List.mem_cons.mp m with rfl | m
        · exact ⟨p, by simp, by simp [hp]⟩
        · obtain ⟨q, hq, c⟩ := exactComparison_mem hr e m
          exact ⟨q, List.mem_cons_of_mem _ hq, c⟩

theorem collect_mem {rep : String → Option String} {skip : Bool} {det : List String}
    {elems : List (Option String)} :
    ∀ {acc targets : List (String × String)} {ds : List (Nat × List String)},
      collect rep skip det elems acc ds = some targets →
      ∀ t ∈ targets, t ∈ acc ∨ ∃ x ∈ ds, (elems.getD x.1 none).getD "" = t.1 ∧ rep t.1 = some t.2
  | acc, targets, [], h, t, m => by
    cases h
    exact Or.inl m
  | acc, targets, (i, ps) :: ds, h, t, m => by
    unfold collect at h
    dsimp only at h
    split at h
    · rcases collect_mem h t m with a | ⟨x, hx, e⟩
      · exact Or.inl a
      · exact Or.inr ⟨x, List.mem_cons_of_mem _ hx, e⟩
    · split at h
      · rename_i agg hagg
        rcases collect_mem h t m with a | ⟨x, hx, e⟩
        · rcases List.mem_append.mp a with a | a
          · exact Or.inl a
          · simp only [List.mem_singleton] at a
            subst a
            exact Or.inr ⟨(i, ps), by simp, rfl, hagg⟩
        · exact Or.inr ⟨x, List.mem_cons_of_mem _ hx, e⟩
      · cases h

/-- The aggregate `representative` names reads a value from the group. -/
theorem representative_names {mode : Mode} {c : Comparison} {ty : Option String} {f : String} :
    representative mode c ty = some f → f = "MAX" ∨ f = "ANY_VALUE" := by
  unfold representative
  intro h
  dsimp only at h
  repeat' split at h
  all_goals simp_all

/-- A comparison other than `inexact` records a premise. -/
theorem comparable_cases {c : Comparison} (h : c ≠ .inexact) :
    ∃ p, c = .exact p ∨ c = .assumed p := by
  cases c with
  | exact p => exact ⟨p, Or.inl rfl⟩
  | assumed p => exact ⟨p, Or.inr rfl⟩
  | inexact => exact absurd rfl h

/-- `representative` reads only a dependent that compares by value, or does
    under a premise: never a FLOAT64, INTERVAL or collated one. -/
theorem representative_compares {mode : Mode} {c : Comparison} {ty : Option String} {f : String}
    (h : representative mode c ty = some f) : ∃ p, c = .exact p ∨ c = .assumed p := by
  apply comparable_cases
  intro e
  subst e
  simp [representative] at h

/-! ## The rewrites keep the bag (VP-03.O12) -/

section core
variable {V : Type} {cl : List String → String → Bool}
  {explain : List String → List String → List String} {cmp : String → Comparison}
  {elems : List (Option String)} {holds : String → Prop} {rows : List (String → V)}
  {geqE : String → (String → V) → (String → V) → Bool}
  {geqX : Nat → (String → V) → (String → V) → Bool}

/-- Rows grouped together by the kept items compare equal on every element. -/
theorem agree_of_kept {stops : Bool} {d : Drop} (inv : Inv elems holds rows geqE stops d)
    (dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p)
    {a b : String → V} (ha : a ∈ rows) (hb : b ∈ rows)
    (same : (d.kept.all fun i => itemEq geqE geqX elems i a b) = true) :
    ∀ e ∈ elementsAt elems (List.range elems.length), geqE e a b = true := by
  apply inv.agree dropped a ha b hb
  intro e he
  obtain ⟨j, hj, hje⟩ := mem_elementsAt.mp he
  have g : itemEq geqE geqX elems j a b = true := List.all_eq_true.mp same j hj
  unfold itemEq at g
  rw [hje] at g
  exact g

/-- Grouping by the kept items relates the same rows as grouping by all. -/
theorem same_kept {stops : Bool} {d : Drop} (inv : Inv elems holds rows geqE stops d)
    (dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p)
    {a b : String → V} (ha : a ∈ rows) (hb : b ∈ rows) :
    ((List.range elems.length).all fun i => itemEq geqE geqX elems i a b) =
      (d.kept.all fun i => itemEq geqE geqX elems i a b) := by
  apply Bool.eq_iff_iff.mpr
  simp only [List.all_eq_true]
  constructor
  · exact fun all j hj => all j (List.mem_range.mpr (inv.sub j hj))
  · intro kept j hj
    have hj := List.mem_range.mp hj
    rcases inv.cover j hj with k | some
    · exact kept j k
    · obtain ⟨e, he⟩ := Option.isSome_iff_exists.mp some
      have agree := agree_of_kept inv dropped ha hb
        (List.all_eq_true.mpr kept) e (mem_elementsAt.mpr ⟨j, List.mem_range.mpr hj, he⟩)
      unfold itemEq
      rw [he]
      exact agree

/-- The groups of all items and of the kept items are the same. -/
theorem grouped_kept {stops : Bool} {d : Drop} (inv : Inv elems holds rows geqE stops d)
    (dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p) (n : elems ≠ []) (k : d.kept ≠ []) :
    grouped (itemEq geqE geqX elems) (List.range elems.length) rows =
      grouped (itemEq geqE geqX elems) d.kept rows := by
  have range : (List.range elems.length).isEmpty = false := by
    cases elems with
    | nil => exact absurd rfl n
    | cons => simp [List.range_succ_eq_map]
  have kept : d.kept.isEmpty = false := by
    cases h : d.kept with
    | nil => exact absurd h k
    | cons => rfl
  unfold grouped
  rw [range, kept]
  exact classes_congr rows fun a ha b hb =>
    same_kept inv dropped ha hb

/-- On a group of the kept items, a target read through a representative
    aggregate has the value the original select read: the rows of the group
    compare equal on it, and its comparison is by value. -/
theorem read_kept {stops : Bool} {d : Drop} (inv : Inv elems holds rows geqE stops d)
    (dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    {rep : String → Option String} (names : ∀ e f, rep e = some f → f = "MAX" ∨ f = "ANY_VALUE")
    (comparable : ∀ e f, rep e = some f → ∃ p, cmp e = .exact p ∨ cmp e = .assumed p)
    {skip : Bool} {targets : List (String × String)}
    (htargets : collect rep skip (elementsAt elems d.kept) elems [] d.dropped = some targets)
    (typed : ∀ t ∈ targets, ∀ p, (cmp t.1 = .exact p ∨ cmp t.1 = .assumed p) → holds p)
    (aggregate : String → List (String → V) → String → V) (pick : List (String → V) → String → V)
    (aggregates : ∀ f ∈ ["ANY_VALUE", "MIN", "MAX"], ∀ (g : List (String → V)) c, g ≠ [] →
      ∃ r ∈ g, aggregate f g c = r c)
    (picks : ∀ (g : List (String → V)) c, g ≠ [] → ∃ r ∈ g, pick g c = r c)
    {g : List (String → V)}
    (hg : g ∈ classes (fun a b => d.kept.all fun i => itemEq geqE geqX elems i a b) rows) :
    read aggregate targets (pick g) g = pick g := by
  obtain ⟨ne, h, hh, all⟩ := mem_classes rows hg
  -- every row of the group holds its first row's value of an element that compares by value
  have toHead : ∀ a ∈ g, ∀ e ∈ elementsAt elems (List.range elems.length), ∀ p,
      (cmp e = .exact p ∨ cmp e = .assumed p) → holds p → h e = a e := by
    intro a ha e he p hc hp
    rcases (all a ha).2 with rfl | rel
    · rfl
    · exact compares e p hc hp h a (agree_of_kept inv dropped hh (all a ha).1 rel e he)
  funext c
  unfold read
  split
  · rename_i t ht
    have tm := List.mem_of_find?_eq_some ht
    have tc : t.1 = c := by simpa using List.find?_some ht
    rcases collect_mem htargets t tm with a | ⟨x, hx, hxe, hrep⟩
    · cases a
    obtain ⟨e, he⟩ := inv.dropped x hx
    rw [he] at hxe
    simp only [Option.getD_some] at hxe
    subst hxe
    subst tc
    have mem : x.1 < elems.length := getD_some_lt elems he
    have el : t.1 ∈ elementsAt elems (List.range elems.length) :=
      mem_elementsAt.mpr ⟨x.1, List.mem_range.mpr mem, he⟩
    have f : t.2 ∈ ["ANY_VALUE", "MIN", "MAX"] := by
      rcases names _ _ hrep with e | e <;> simp [e]
    obtain ⟨p, hc⟩ := comparable _ _ hrep
    have hp := typed t tm p hc
    obtain ⟨r, hr, hv⟩ := aggregates t.2 f g t.1 ne
    obtain ⟨r', hr', hv'⟩ := picks g t.1 ne
    rw [hv, hv', ← toHead r hr t.1 el p hc hp, ← toHead r' hr' t.1 el p hc hp]
  · rfl

end core

theorem filterMap_congr {α β : Type} {f g : α → Option β} :
    ∀ {l : List α}, (∀ x ∈ l, f x = g x) → l.filterMap f = l.filterMap g
  | [], _ => rfl
  | x :: l, h => by
    rw [List.filterMap_cons, List.filterMap_cons, h x (by simp),
      filterMap_congr fun y hy => h y (List.mem_cons_of_mem _ hy)]

theorem dedup_all {xs : List String} {P : String → Prop} (h : ∀ p ∈ dedup xs, P p) :
    ∀ p ∈ xs, P p :=
  fun p m => h p ((RustCanonical.dedup_mem xs p).mpr m)

/-- VP-03.O12, GROUP BY: when `group_by` drops determined items, the rewritten
    select returns the same rows as the original for every choice BigQuery
    makes when it reads a column from a group, on every database on which the
    recorded premises hold. Grouping by the kept items forms the same groups,
    and each dependent read through MAX or ANY_VALUE has the group's value. -/
theorem group_by_keeps {V O : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (mode : Mode) (ty : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (elems : List (Option String))
    (plan : Plan) (holds : String → Prop) (rows : List (String → V))
    (geqE : String → (String → V) → (String → V) → Bool)
    (geqX : Nat → (String → V) → (String → V) → Bool)
    (aggregate : String → List (String → V) → String → V)
    (pick : List (String → V) → String → V) (ev : (String → V) → List (String → V) → Option O)
    (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    (aggregates : ∀ f ∈ ["ANY_VALUE", "MIN", "MAX"], ∀ (g : List (String → V)) c, g ≠ [] →
      ∃ r ∈ g, aggregate f g c = r c)
    (picks : ∀ (g : List (String → V)) c, g ≠ [] → ∃ r ∈ g, pick g c = r c)
    (typed : ∀ t ∈ plan.targets, ∀ p, (cmp t.1 = .exact p ∨ cmp t.1 = .assumed p) → holds p) :
    groupBy cl explain cmp (fun e => representative mode (cmp e) (ty e)) blocked allows elems =
      some plan →
    (∀ p ∈ plan.premises, holds p) →
    blocked = false ∧
      (grouped (itemEq geqE geqX elems) (List.range elems.length) rows).filterMap
          (fun g => ev (pick g) g) =
        (grouped (itemEq geqE geqX elems) plan.kept rows).filterMap
          (fun g => ev (read aggregate plan.targets (pick g) g) g) := by
  intro h hp
  unfold groupBy at h
  split at h
  · cases h
  rename_i few
  dsimp only at h
  generalize hd : loop (groupStep cl explain elems) elems.length = d at h
  split at h
  · cases h
  rename_i some_dropped
  split at h
  · cases h
  rename_i unblocked
  split at h
  · cases h
  rename_i comparison hcmp
  split at h
  · cases h
  rename_i targets htargets
  split at h
  · cases h
    have premises := dedup_all hp
    have dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p := fun x hx p m =>
      premises p (List.mem_append_left _ (List.mem_flatMap.mpr ⟨x, hx, m⟩))
    have inv : Inv elems holds rows geqE true d :=
      hd ▸ inv_loop cl explain elems holds rows geqE dependencies (groupStep_cases cl explain elems)
        fun _ => by omega
    have n : elems ≠ [] := by
      intro e
      simp [e] at few
    refine ⟨by simpa using unblocked, ?_⟩
    rw [grouped_kept inv dropped n (inv.nonempty rfl)]
    have k : d.kept.isEmpty = false := by
      cases e : d.kept with
      | nil => exact absurd e (inv.nonempty rfl)
      | cons => rfl
    unfold grouped
    rw [k]
    apply filterMap_congr
    intro g hg
    dsimp only
    rw [read_kept inv dropped compares (fun _ _ => representative_names)
      (fun _ _ => representative_compares) htargets typed aggregate pick aggregates picks hg]
  · cases h

theorem classify_mem {cmp : String → Comparison} :
    ∀ {es : List String} {e p : String},
      ((e, p) ∈ (classify cmp es).1 → e ∈ es ∧ cmp e = .exact p) ∧
        ((e, p) ∈ (classify cmp es).2 → e ∈ es ∧ cmp e = .assumed p)
  | [], _, _ => by simp [classify]
  | x :: es, e, p => by
    have ih := @classify_mem cmp es e p
    unfold classify
    cases h : cmp x with
    | exact q =>
      refine ⟨fun m => ?_, fun m => ?_⟩
      · rcases List.mem_cons.mp m with e' | m
        · cases e'; exact ⟨by simp, h⟩
        · exact ⟨List.mem_cons_of_mem _ (ih.1 m).1, (ih.1 m).2⟩
      · exact ⟨List.mem_cons_of_mem _ (ih.2 m).1, (ih.2 m).2⟩
    | assumed q =>
      refine ⟨fun m => ?_, fun m => ?_⟩
      · exact ⟨List.mem_cons_of_mem _ (ih.1 m).1, (ih.1 m).2⟩
      · rcases List.mem_cons.mp m with e' | m
        · cases e'; exact ⟨by simp, h⟩
        · exact ⟨List.mem_cons_of_mem _ (ih.2 m).1, (ih.2 m).2⟩
    | inexact =>
      exact ⟨fun m => ⟨List.mem_cons_of_mem _ (ih.1 m).1, (ih.1 m).2⟩,
        fun m => ⟨List.mem_cons_of_mem _ (ih.2 m).1, (ih.2 m).2⟩⟩

theorem getD_map_some {elems : List String} {e : String} (m : e ∈ elems) :
    ∃ i < elems.length, (elems.map some).getD i none = some e := by
  obtain ⟨i, hi, he⟩ := List.mem_iff_getElem.mp m
  refine ⟨i, hi, ?_⟩
  simp [List.getD_eq_getElem?_getD, hi, he]

/-- VP-03.O12, DISTINCT to GROUP BY: when `distinct` groups by a determinant
    instead, the rewritten select returns the same rows as SELECT DISTINCT, for
    every choice of the row a column is read from. -/
theorem distinct_to_group_by_keeps {V : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (det : List String → String → Bool) (aliases : List String)
    (mode : Mode) (ty : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (sh : Shape) (elems : List String)
    (plan : Plan) (holds : String → Prop) (rows : List (String → V))
    (geqE : String → (String → V) → (String → V) → Bool)
    (geqX : Nat → (String → V) → (String → V) → Bool)
    (aggregate : String → List (String → V) → String → V)
    (pick : List (String → V) → String → V)
    (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    (aggregates : ∀ f ∈ ["ANY_VALUE", "MIN", "MAX"], ∀ (g : List (String → V)) c, g ≠ [] →
      ∃ r ∈ g, aggregate f g c = r c)
    (picks : ∀ (g : List (String → V)) c, g ≠ [] → ∃ r ∈ g, pick g c = r c)
    (typed : ∀ t ∈ plan.targets, ∀ p, (cmp t.1 = .exact p ∨ cmp t.1 = .assumed p) → holds p) :
    distinct cl explain cmp det aliases (fun e => representative mode (cmp e) (ty e)) blocked
      allows sh (some elems) = some (.grouped plan) →
    (∀ p ∈ plan.premises, holds p) →
    (sh.distinct = true ∧ sh.grouped = false ∧ sh.having = false ∧ sh.qualify = false ∧
        blocked = false) ∧
      (grouped (itemEq geqE geqX (elems.map some)) (List.range elems.length) rows).map
          (fun g => elems.map (pick g)) =
        (grouped (itemEq geqE geqX (elems.map some)) plan.kept rows).map
          (fun g => elems.map (read aggregate plan.targets (pick g) g)) := by
  intro h hp
  unfold distinct at h
  split at h
  · cases h
  rename_i entry
  dsimp only at h
  split at h
  · cases h
  rename_i few
  split at h
  · cases h
  rename_i none_found
  generalize hd : loop (distinctStep cl explain (elems.map some)) elems.length = d at h
  split at h
  · cases h
  rename_i some_dropped
  split at h
  · cases h
  rename_i unblocked
  split at h
  · cases h
  rename_i comparison hcmp
  split at h
  · cases h
  rename_i targets htargets
  split at h
  · cases h
    have premises := dedup_all hp
    have dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p := fun x hx p m =>
      premises p (List.mem_append_left _ (List.mem_flatMap.mpr ⟨x, hx, m⟩))
    have ne : elems ≠ [] := by
      intro e
      simp [e] at few
    have inv : Inv (elems.map some) holds rows geqE true d := by
      have := inv_loop cl explain (elems.map some) holds rows geqE dependencies
        (distinctStep_cases cl explain (elems.map some)) fun _ => by
          cases elems with
          | nil => exact absurd rfl ne
          | cons => simp
      rw [List.length_map, hd] at this
      exact this
    have flags : sh.distinct = true ∧ sh.grouped = false ∧ sh.having = false ∧
        sh.qualify = false := by
      simpa [and_assoc] using entry
    refine ⟨⟨flags.1, flags.2.1, flags.2.2.1, flags.2.2.2, by simpa using unblocked⟩, ?_⟩
    have n : elems.map some ≠ [] := by simpa using ne
    have eq := grouped_kept (geqX := geqX) inv dropped n (inv.nonempty rfl)
    rw [List.length_map] at eq
    rw [eq]
    have k : d.kept.isEmpty = false := by
      cases e : d.kept with
      | nil => exact absurd e (inv.nonempty rfl)
      | cons => rfl
    unfold grouped
    rw [k]
    apply List.map_congr_left
    intro g hg
    rw [read_kept inv dropped compares (fun _ _ => representative_names)
      (fun _ _ => representative_compares) htargets typed aggregate pick aggregates picks hg]
  · cases h

/-- VP-03.O12, DISTINCT removed: when the closure of the selected columns that
    compare by value determines every source through a unique key, SELECT
    DISTINCT returns each input row once, as the select without DISTINCT. -/
theorem distinct_removed_keeps {V : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (det : List String → String → Bool) (aliases : List String)
    (rep : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (sh : Shape) (elems : List String)
    (premises : List String) (holds : String → Prop) (rows : List (String → V))
    (geqE : String → (String → V) → (String → V) → Bool)
    (geqX : Nat → (String → V) → (String → V) → Bool) (pick : List (String → V) → String → V)
    (keys : ∀ xs, aliases ≠ [] → (∀ a ∈ aliases, det xs a = true) →
      (∀ p ∈ explain xs (aliases.map (· ++ ".*")), holds p) →
      rows.Pairwise fun a b => ¬∀ x ∈ xs, a x = b x)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    (picks : ∀ (g : List (String → V)) c, g ≠ [] → ∃ r ∈ g, pick g c = r c) :
    distinct cl explain cmp det aliases rep blocked allows sh (some elems) =
      some (.removed premises) →
    (∀ p ∈ premises, holds p) →
    (sh.distinct = true ∧ sh.grouped = false ∧ sh.having = false ∧ sh.qualify = false) ∧
      (grouped (itemEq geqE geqX (elems.map some)) (List.range elems.length) rows).map
          (fun g => elems.map (pick g)) =
        rows.map fun r => elems.map r := by
  intro h hp
  unfold distinct at h
  split at h
  · cases h
  rename_i entry
  dsimp only at h
  split at h
  · cases h
  rename_i few
  split at h
  · rename_i used hfound
    cases h
    refine ⟨by simpa [and_assoc] using entry, ?_⟩
    -- the used columns, their closure and their comparisons
    have hused : determines det aliases (used.map (·.1)) = true ∧
        ∀ u ∈ used, ∃ p, u = (u.1, p) ∧ (u.1, p) ∈ used ∧
          (cmp u.1 = .exact p ∨ cmp u.1 = .assumed p) ∧ u.1 ∈ elems := by
      unfold found at hfound
      split at hfound
      · rename_i d1
        cases hfound
        refine ⟨d1, fun u hu => ⟨u.2, rfl, hu, ?_⟩⟩
        have := (classify_mem (cmp := cmp) (es := elems) (e := u.1) (p := u.2)).1 hu
        exact ⟨Or.inl this.2, this.1⟩
      · split at hfound
        · rename_i _ d2
          cases hfound
          refine ⟨d2, fun u hu => ⟨u.2, rfl, hu, ?_⟩⟩
          rcases List.mem_append.mp hu with hu | hu
          · have := (classify_mem (cmp := cmp) (es := elems) (e := u.1) (p := u.2)).1 hu
            exact ⟨Or.inl this.2, this.1⟩
          · have := (classify_mem (cmp := cmp) (es := elems) (e := u.1) (p := u.2)).2 hu
            exact ⟨Or.inr this.2, this.1⟩
        · cases hfound
    obtain ⟨hdet, hcols⟩ := hused
    simp only [determines, Bool.and_eq_true, Bool.not_eq_true', List.isEmpty_eq_false_iff,
      List.all_eq_true] at hdet
    have apart := keys (used.map (·.1)) hdet.1 (fun a ha => (hdet.2 a ha).2)
      fun p m => hp p (List.mem_append_left _ m)
    have ne : elems ≠ [] := by
      intro e
      simp [e] at few
    have range : (List.range elems.length).isEmpty = false := by
      cases elems with
      | nil => exact absurd rfl ne
      | cons => simp [List.range_succ_eq_map]
    unfold grouped
    rw [range, if_neg Bool.false_ne_true, classes_apart]
    · rw [List.map_map]
      apply List.map_congr_left
      intro r _
      apply List.map_congr_left
      intro c _
      obtain ⟨r', hr', e⟩ := picks [r] c (by simp)
      rw [e, List.mem_singleton.mp hr']
    · refine apart.imp fun {a b} notAgree => ?_
      cases same : ((List.range elems.length).all fun i => itemEq geqE geqX (elems.map some) i a b)
      · rfl
      · refine absurd (fun x hx => ?_) notAgree
        obtain ⟨u, hu, rfl⟩ := List.mem_map.mp hx
        obtain ⟨p, _, pu, hc, el⟩ := hcols u hu
        obtain ⟨i, hi, he⟩ := getD_map_some el
        have g := List.all_eq_true.mp same i (List.mem_range.mpr (by simpa using hi))
        unfold itemEq at g
        rw [he] at g
        exact compares u.1 p hc (hp p (List.mem_append_right _ (List.mem_map.mpr ⟨_, pu, rfl⟩)))
          a b g
  · split at h <;> first | cases h | skip
    all_goals
      repeat' (split at h <;> first | cases h | skip)

/-- VP-03.O12, PARTITION BY: when `partition_by` drops determined items from a
    window, every row has the same partition, so the select returns the same
    rows whatever it computes from a row and its partition. -/
theorem partition_keeps {V O : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (elems : List (Option String)) (kept : List Nat)
    (premises : List String) (holds : String → Prop) (rows : List (String → V))
    (geqE : String → (String → V) → (String → V) → Bool)
    (geqX : Nat → (String → V) → (String → V) → Bool)
    (ev : (String → V) → List (String → V) → Option O)
    (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true) :
    partitionBy cl explain cmp sh elems = some (kept, premises) →
    (∀ p ∈ premises, holds p) →
    (sh.grouped = false ∧ sh.aggregates = false ∧ sh.windows = false) ∧
      rows.filterMap (fun r => ev r (rows.filter fun x =>
          (List.range elems.length).all fun i => itemEq geqE geqX elems i r x)) =
        rows.filterMap (fun r => ev r (rows.filter fun x =>
          kept.all fun i => itemEq geqE geqX elems i r x)) := by
  intro h hp
  unfold partitionBy at h
  split at h
  · cases h
  rename_i entry
  split at h
  · cases h
  dsimp only at h
  generalize hd : loop (partitionStep cl explain elems) elems.length = d at h
  split at h
  · cases h
  rename_i some_dropped
  split at h
  · cases h
  cases h
  have dropped : ∀ x ∈ d.dropped, ∀ p ∈ x.2, holds p := fun x hx p m =>
    hp p (List.mem_flatMap.mpr ⟨x, hx, List.mem_append_left _ m⟩)
  have inv : Inv elems holds rows geqE false d :=
    hd ▸ inv_loop cl explain elems holds rows geqE dependencies
      (partitionStep_cases cl explain elems) fun h => by cases h
  refine ⟨by simpa [and_assoc] using entry, filterMap_congr fun r hr => ?_⟩
  congr 1
  exact List.filter_congr fun x hx =>
    same_kept inv dropped hr hx

/-- What a call `canonical_aggregates` writes as MAX is. -/
theorem canonicalCall_some {cl : List String → String → Bool}
    {explain : List String → List String → List String} {cmp : String → Comparison}
    {group : List String} {c : Call} {el : String} {ps : List String}
    (h : canonicalCall cl explain cmp group c = some (el, ps)) :
    c.name ∈ ["ANY_VALUE", "MIN", "MAX"] ∧ c.name ≠ "MAX" ∧ c.arg = some el ∧
      cl group el = true ∧ cmp el ≠ .inexact ∧ ps = explain group [el] := by
  unfold canonicalCall at h
  split at h
  · cases h
  rename_i named
  cases harg : c.arg with
  | none => simp [harg] at h
  | some x =>
    simp only [harg] at h
    split at h
    · cases h
    rename_i closed
    split at h
    · cases h
    rename_i comparable
    split at h
    · rename_i notmax
      cases h
      simp only [Bool.or_eq_true, Bool.not_eq_true', not_or, Bool.not_eq_false] at named
      exact ⟨by simpa using named.1, by simpa using notmax, rfl, by simpa using closed, comparable,
        rfl⟩
    · cases h

/-- `canonical_aggregates` leaves a select with QUALIFY alone. QUALIFY reads
    window values over the select's groups, which the pass does not model, so
    the guard is part of the route rather than a decision a theorem may leave
    open (FD-6). -/
theorem canonical_qualify (cmp : String → Comparison) (sh : Shape) (group : Option (List String))
    (h : sh.qualify = true) : canonical cmp sh group = none := by
  unfold canonical
  split
  · rfl
  · simp [h]

/-- VP-03.O12, aggregates for comparison: `canonical_aggregates` writes
    ANY_VALUE(x) and MIN(x) as MAX(x) when every row of a group holds the same
    value of x, so every group gives each call the same value. -/
theorem canonical_keeps {V O : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (group : List String)
    (comparison : List String) (calls : List Call) (holds : String → Prop)
    (rows : List (String → V)) (geqE : String → (String → V) → (String → V) → Bool)
    (groups : List (List (String → V))) (value : String → List (String → V) → String → V)
    (null : V) (ev : List V → List (String → V) → Option O)
    (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    (members : ∀ g ∈ groups, ∀ a ∈ g, a ∈ rows ∧ ∀ b ∈ g, ∀ e ∈ group, geqE e a b = true)
    (aggregates : ∀ f ∈ ["ANY_VALUE", "MIN", "MAX"], ∀ (g : List (String → V)) c,
      (∃ r ∈ g, value f g c = r c) ∨ (g = [] ∧ value f g c = null))
    (typed : ∀ c ∈ calls, ∀ el ps, canonicalCall cl explain cmp group c = some (el, ps) →
      ∀ p, (cmp el = .exact p ∨ cmp el = .assumed p) → holds p) :
    canonical cmp sh (some group) = some comparison →
    (∀ p ∈ comparison, holds p) →
    (∀ c ∈ calls, ∀ el ps, canonicalCall cl explain cmp group c = some (el, ps) → ∀ p ∈ ps, holds p) →
    groups.filterMap (fun g => ev (calls.map fun c => value c.name g (c.arg.getD "")) g) =
      groups.filterMap (fun g => ev (calls.map fun c =>
        value (if (canonicalCall cl explain cmp group c).isSome then "MAX" else c.name) g
          (c.arg.getD "")) g) := by
  intro _ _ hps
  apply filterMap_congr
  intro g hg
  congr 1
  apply List.map_congr_left
  intro c hcall
  cases hcc : canonicalCall cl explain cmp group c with
  | none => rfl
  | some r =>
    rcases r with ⟨el, ps⟩
    simp only [Option.isSome_some, if_true]
    obtain ⟨name, -, harg, closed, comparable, rfl⟩ := canonicalCall_some hcc
    rw [harg]
    simp only [Option.getD_some]
    -- the rows of the group compare equal on the argument, which compares by value
    have same : ∀ a ∈ g, ∀ b ∈ g, a el = b el := by
      intro a ha b hb
      obtain ⟨p, hc⟩ := comparable_cases comparable
      apply compares el p hc (typed c hcall el _ hcc p hc) a b
      exact dependencies group el closed (hps c hcall el _ hcc) a (members g hg a ha).1 b
        (members g hg b hb).1 fun e he => (members g hg a ha).2 b hb e he
    rcases aggregates _ name g el with ⟨r, hr, hv⟩ | ⟨e, hv⟩ <;>
      rcases aggregates "MAX" (by simp) g el with ⟨r', hr', hv'⟩ | ⟨e', hv'⟩
    · rw [hv, hv', same r hr r' hr']
    · subst e'; cases hr
    · subst e; cases hr'
    · rw [hv, hv']

/-! ## Determinism transfers to the original (VP-03.O13) -/

/-- An ANY_VALUE (or MIN) that `canonical_aggregates` writes as MAX reads a
    column every row of its group holds the same value of: whichever row
    BigQuery takes, the original query observes the same value. -/
theorem any_value_determined {V : Type}
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (group : List String)
    (comparison : List String) (c : Call) (el : String) (ps : List String)
    (holds : String → Prop) (rows : List (String → V))
    (geqE : String → (String → V) → (String → V) → Bool) (g : List (String → V))
    (dependencies : ∀ xs e, cl xs e = true → (∀ p ∈ explain xs [e], holds p) →
      ∀ a ∈ rows, ∀ b ∈ rows, (∀ x ∈ xs, geqE x a b = true) → geqE e a b = true)
    (compares : ∀ e p, (cmp e = .exact p ∨ cmp e = .assumed p) → holds p →
      ∀ a b, geqE e a b = true → a e = b e)
    (members : ∀ a ∈ g, a ∈ rows ∧ ∀ b ∈ g, ∀ e ∈ group, geqE e a b = true)
    (typed : ∀ p, (cmp el = .exact p ∨ cmp el = .assumed p) → holds p) :
    canonical cmp sh (some group) = some comparison →
    canonicalCall cl explain cmp group c = some (el, ps) →
    (∀ p ∈ comparison ++ ps, holds p) →
    c.name ≠ "MAX" ∧ c.arg = some el ∧ ∀ a ∈ g, ∀ b ∈ g, a el = b el := by
  intro _ call hp
  obtain ⟨-, notmax, harg, closed, comparable, rfl⟩ := canonicalCall_some call
  refine ⟨notmax, harg, fun a ha b hb => ?_⟩
  obtain ⟨p, hc⟩ := comparable_cases comparable
  apply compares el p hc (typed p hc) a b
  exact dependencies group el closed (fun p m => hp p (List.mem_append_right _ m)) a
    (members a ha).1 b (members b hb).1 fun e he => (members a ha).2 b hb e he

section transfer
open TieGate

theorem step_ext (fds : List Fd) (xs : List Nat) : ∀ c ∈ xs, c ∈ step fds xs :=
  fun _ h => List.mem_append_left _ h

theorem closure_ext (fds : List Fd) (n : Nat) :
    ∀ {xs : List Nat}, ∀ c ∈ xs, c ∈ closure fds xs n := by
  induction n with
  | zero => exact fun _ h => h
  | succ n ih => exact fun c h => ih c (step_ext fds _ c h)

/-- A site whose cover only grew, and whose reads are the rewritten site's or
    columns of the cover, is judged as the rewritten one. -/
theorem judge_widen {n : Nat} {s : Site} {cover reads : List Nat}
    (hc : ∀ c ∈ s.cover, c ∈ cover) (hr : ∀ c ∈ reads, c ∈ s.reads ∨ c ∈ cover)
    (ok : judge n s = true) : judge n { s with cover := cover, reads := reads } = true := by
  simp only [judge, Bool.or_eq_true, List.any_eq_true, List.all_eq_true,
    List.contains_iff_mem] at ok ⊢
  rcases ok with ⟨k, hk, h⟩ | h
  · exact Or.inl ⟨k, hk, fun c m => closure_mono _ _ hc c (h c m)⟩
  · refine Or.inr fun c m => ?_
    rcases hr c m with r | r
    · exact closure_mono _ _ hc c (h c r)
    · exact closure_ext _ _ c r

theorem valid_perm {s : Site} {l₁ l₂ : List Row} (perm : l₁.Perm l₂) (v : Valid s l₂) :
    Valid s l₁ := by
  refine ⟨fun f hf a ha b hb => v.1 f hf a (perm.subset ha) b (perm.subset hb),
    fun k hk => ?_⟩
  exact (perm.pairwise_iff fun h agree => h fun c hc => (agree c hc).symm).mpr (v.2 k hk)

/-- The gate's judgement of a rewritten site transfers to the original site:
    same input rows up to order, a cover that only grew, and reads that are
    the rewritten site's or covered. -/
theorem site_transfer {le : Row → Row → Prop} {n : Nat} {s : Site} {cover reads : List Nat}
    {rowsQ rowsR : List Row} (hc : ∀ c ∈ s.cover, c ∈ cover)
    (hr : ∀ c ∈ reads, c ∈ s.reads ∨ c ∈ cover)
    (tie : ∀ a b, le a b → le b a → Agree cover a b) (perm : rowsQ.Perm rowsR)
    (valid : Valid s rowsR) (ok : judge n s = true) :
    Deterministic le { s with cover := cover, reads := reads } rowsQ :=
  judge_sound tie (valid_perm perm valid) (judge_widen hc hr ok)

end transfer

theorem kept_sub {cl : List String → String → Bool} {explain : List String → List String → List String}
    {elems : List (Option String)} {stops : Bool} {f : Drop → Nat → Drop}
    (hf : Cases cl explain elems stops f) (n : stops = true → 0 < elems.length) :
    ∀ j ∈ (loop f elems.length).kept, j < elems.length :=
  (inv_loop (V := Unit) cl explain elems (fun _ => True) [] (fun _ _ _ => true)
    (fun _ _ _ _ a ha => by cases ha) hf n).sub

theorem elements_sub {elems : List (Option String)} {ks : List Nat}
    (h : ∀ j ∈ ks, j < elems.length) :
    ∀ e ∈ elementsAt elems ks, e ∈ elementsAt elems (List.range elems.length) := by
  intro e m
  obtain ⟨j, hj, he⟩ := mem_elementsAt.mp m
  exact mem_elementsAt.mpr ⟨j, List.mem_range.mpr (h j hj), he⟩

/-- VP-03.O13, windows: a window whose PARTITION BY `partition_by` shortened,
    judged deterministic by the gate on the rewritten query, is deterministic
    in the original query. Its cover there adds the dropped items. -/
theorem window_transfer
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (sh : Shape) (elems : List (Option String)) (kept : List Nat)
    (premises : List String) (col : String → Nat) (order : List Nat) (s : TieGate.Site)
    (reads : List Nat) (n : Nat) (le : TieGate.Row → TieGate.Row → Prop)
    (rowsQ rowsR : List TieGate.Row)
    (cover : s.cover = (elementsAt elems kept).map col ++ order)
    (hr : ∀ c ∈ reads, c ∈ s.reads ∨ c ∈ (elementsAt elems (List.range elems.length)).map col)
    (tie : ∀ a b, le a b → le b a →
      TieGate.Agree ((elementsAt elems (List.range elems.length)).map col ++ order) a b)
    (perm : rowsQ.Perm rowsR) (valid : TieGate.Valid s rowsR) :
    partitionBy cl explain cmp sh elems = some (kept, premises) → TieGate.judge n s = true →
    TieGate.Deterministic le
      { s with cover := (elementsAt elems (List.range elems.length)).map col ++ order,
               reads := reads } rowsQ := by
  intro h ok
  unfold partitionBy at h
  split at h
  · cases h
  split at h
  · cases h
  dsimp only at h
  split at h
  · cases h
  split at h
  · cases h
  cases h
  have sub := elements_sub (kept_sub (partitionStep_cases cl explain elems) fun h => by cases h)
  refine site_transfer (fun c m => ?_) (fun c m => ?_) tie perm valid ok
  · rw [cover] at m
    rcases List.mem_append.mp m with m | m
    · obtain ⟨e, he, rfl⟩ := List.mem_map.mp m
      exact List.mem_append_left _ (List.mem_map_of_mem (sub e he))
    · exact List.mem_append_right _ m
  · rcases hr c m with r | r
    · exact Or.inl r
    · exact Or.inr (List.mem_append_left _ r)

/-- VP-03.O13, GROUP BY: a site whose cover is the GROUP BY (ANY_VALUE and the
    like), judged on the rewritten query, is deterministic in the original,
    where the GROUP BY also has the dropped items. -/
theorem group_site_transfer
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (rep : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (elems : List (Option String))
    (plan : Plan) (col : String → Nat) (s : TieGate.Site) (reads : List Nat) (n : Nat)
    (le : TieGate.Row → TieGate.Row → Prop) (rowsQ rowsR : List TieGate.Row)
    (cover : s.cover = (elementsAt elems plan.kept).map col)
    (hr : ∀ c ∈ reads, c ∈ s.reads ∨ c ∈ (elementsAt elems (List.range elems.length)).map col)
    (tie : ∀ a b, le a b → le b a →
      TieGate.Agree ((elementsAt elems (List.range elems.length)).map col) a b)
    (perm : rowsQ.Perm rowsR) (valid : TieGate.Valid s rowsR) :
    groupBy cl explain cmp rep blocked allows elems = some plan → TieGate.judge n s = true →
    TieGate.Deterministic le
      { s with cover := (elementsAt elems (List.range elems.length)).map col, reads := reads }
      rowsQ := by
  intro h ok
  unfold groupBy at h
  split at h
  · cases h
  rename_i few
  dsimp only at h
  generalize hd : loop (groupStep cl explain elems) elems.length = d at h
  repeat' (split at h <;> first | (cases h; done) | skip)
  cases h
  have sub := elements_sub (hd ▸ kept_sub (groupStep_cases cl explain elems) fun _ => by omega)
  refine site_transfer (fun c m => ?_) hr tie perm valid ok
  rw [cover] at m
  obtain ⟨e, he, rfl⟩ := List.mem_map.mp m
  exact List.mem_map_of_mem (sub e he)

/-- Non-vacuity: with `t.a -> t.b` and an INT64 `t.b`, GROUP BY t.a, t.b
    drops t.b, reads it as MAX and records the dependency and the comparison. -/
example : groupBy (fun xs e => xs == ["t.a"] && e == "t.b") (fun _ _ => ["t.a -> t.b"])
    (fun _ => .exact "t.a holds INT64 values (declared type)")
    (fun _ => representative .auto (.exact "t.b holds INT64 values (declared type)") (some "INT64"))
    false (fun _ _ => true) [some "t.a", some "t.b"] =
    some ⟨[0], [1], [("t.b", "MAX")], ["t.a -> t.b", "t.a holds INT64 values (declared type)"]⟩ := by
  rfl


/-- The BigQuery types MAX is defined for (trusted: BigQuery's aggregate
    reference; MAX takes any orderable type except ARRAY). GEOGRAPHY, JSON,
    STRUCT and ARRAY are not among them. -/
def maxTypes : List String :=
  ["INT64", "NUMERIC", "BIGNUMERIC", "FLOAT64", "STRING", "BOOL", "DATE", "TIMESTAMP",
    "DATETIME", "TIME", "BYTES"]

/-- A stand-in `representative` reads through MAX has a type MAX is defined
    for, or an unknown type (which Rust records as an assumption). -/
theorem representative_max_defined {mode : Mode} {c : Comparison} {ty : Option String} :
    representative mode c ty = some "MAX" → (ty = none ∧ mode = .max) ∨ ∃ t, ty = some t ∧ t ∈ maxTypes := by
  have sub : ∀ t ∈ orderable, t ∈ maxTypes := by decide
  unfold representative
  intro h
  cases ty with
  | none =>
    left
    refine ⟨rfl, ?_⟩
    dsimp only at h
    repeat' (split at h <;> first | (cases h; done) | skip)
    all_goals simp_all
  | some t =>
    right
    refine ⟨t, rfl, sub t ?_⟩
    dsimp only at h
    repeat' (split at h <;> first | (cases h; done) | skip)
    all_goals simp_all

/-- VP-03.O13, GROUP BY with an aggregate ORDER BY: a site whose cover is the
    kept GROUP BY and the aggregate's ORDER BY (ARRAY_AGG ... ORDER BY), judged
    on the rewritten query, is deterministic in the original. -/
theorem group_order_site_transfer
    (cl : List String → String → Bool) (explain : List String → List String → List String)
    (cmp : String → Comparison) (rep : String → Option String) (blocked : Bool)
    (allows : List Nat → List (String × String) → Bool) (elems : List (Option String))
    (plan : Plan) (col : String → Nat) (order : List Nat) (s : TieGate.Site) (reads : List Nat)
    (n : Nat) (le : TieGate.Row → TieGate.Row → Prop) (rowsQ rowsR : List TieGate.Row)
    (cover : s.cover = (elementsAt elems plan.kept).map col ++ order)
    (hr : ∀ c ∈ reads, c ∈ s.reads ∨ c ∈ (elementsAt elems (List.range elems.length)).map col)
    (tie : ∀ a b, le a b → le b a →
      TieGate.Agree ((elementsAt elems (List.range elems.length)).map col ++ order) a b)
    (perm : rowsQ.Perm rowsR) (valid : TieGate.Valid s rowsR) :
    groupBy cl explain cmp rep blocked allows elems = some plan → TieGate.judge n s = true →
    TieGate.Deterministic le
      { s with cover := (elementsAt elems (List.range elems.length)).map col ++ order,
               reads := reads } rowsQ := by
  intro h ok
  unfold groupBy at h
  split at h
  · cases h
  dsimp only at h
  generalize hd : loop (groupStep cl explain elems) elems.length = d at h
  repeat' (split at h <;> first | (cases h; done) | skip)
  cases h
  have sub := elements_sub (hd ▸ kept_sub (groupStep_cases cl explain elems) fun _ => by omega)
  refine site_transfer (fun c m => ?_) (fun c m => ?_) tie perm valid ok
  · rw [cover] at m
    rcases List.mem_append.mp m with m | m
    · obtain ⟨e, he, rfl⟩ := List.mem_map.mp m
      exact List.mem_append_left _ (List.mem_map_of_mem (sub e he))
    · exact List.mem_append_right _ m
  · rcases hr c m with r | r
    · exact Or.inl r
    · exact Or.inr (List.mem_append_left _ r)

#print axioms groupStep_cases
#print axioms distinctStep_cases
#print axioms partitionStep_cases
#print axioms inv_step
#print axioms inv_loop
#print axioms group_by_keeps
#print axioms distinct_to_group_by_keeps
#print axioms distinct_removed_keeps
#print axioms partition_keeps
#print axioms canonicalCall_some
#print axioms canonical_qualify
#print axioms representative_compares
#print axioms canonical_keeps
#print axioms any_value_determined
#print axioms site_transfer
#print axioms window_transfer
#print axioms group_site_transfer
#print axioms representative_max_defined
#print axioms group_order_site_transfer

end RustFdRewrite
