import Join

/-!
Lane 8 of #169: nullable signed `x > t` filters.

A scalar is `Option Int`, with `none` for SQL NULL. `WHERE` keeps a row only when
the predicate is TRUE, so NULL and FALSE both drop it. Bags are arbitrary finite
lists with duplicates. The scalar is deliberately not the `Nat` join key of
`Join.lean`; the join part reads it from the (possibly absent) parent.

For #106, removeWeakerConjunct preserves whole rows. Rust v1 requires
a > b strictly, the same direct INT64 column and INT64 literals. Here Int
is unbounded; this theorem does not establish binding or replay.

Related examples outside that certificate rule:
* a comparison rejects a NULL operand, so `x IS NOT NULL` beside `x > t` is
  redundant (`notNull_redundant`) but the reverse guard is not (`notNull_not_enough`);
* a `WHERE` that rejects the NULL-extended row turns LEFT into INNER
  (`where_left_eq_inner`); a defaulting wrapper such as COALESCE does not
  (`coalesce_counterexample`);
* two-valued `NOT` would keep NULL rows that SQL drops (`naiveNot_differs`).
-/

namespace JoinTrial.GuardedFilter

open JoinTrial

abbrev Scalar := Option Int

/-- Three-valued `x > t`: NULL when `x` is NULL. -/
def gt (t : Int) : Scalar → Option Bool
  | some x => some (decide (t < x))
  | none => none

/-- Three-valued NOT. -/
def notT : Option Bool → Option Bool
  | some b => some (!b)
  | none => none

/-- `WHERE` keeps a row exactly when the predicate is TRUE. -/
def passes (t : Int) (x : Scalar) : Bool := gt t x == some true

theorem passes_iff {t : Int} {x : Scalar} : passes t x = true ↔ ∃ v : Int, x = some v ∧ t < v := by
  cases x <;> simp [passes, gt]

theorem passes_none (t : Int) : passes t none = false := rfl

/-- `x > a` subsumes `x > b` for `WHERE`: every kept scalar is also kept. -/
def Subsumes (a b : Int) : Prop := ∀ x : Scalar, passes a x = true → passes b x = true

theorem subsumes_of_le {a b : Int} (h : b ≤ a) : Subsumes a b := by
  intro x hx
  obtain ⟨v, rfl, lt⟩ := passes_iff.mp hx
  exact passes_iff.mpr ⟨v, rfl, by omega⟩

/-- Explicit witness for a weaker premise: `some b` passes `> a` and fails `> b`. -/
theorem witness {a b : Int} (h : a < b) : passes a (some b) = true ∧ passes b (some b) = false := by
  refine ⟨passes_iff.mpr ⟨b, rfl, h⟩, ?_⟩
  cases e : passes b (some b)
  · rfl
  · obtain ⟨v, same, lt⟩ := passes_iff.mp e
    cases same
    omega

/-- The converse holds for every input: subsumption forces `b ≤ a`. -/
theorem le_of_subsumes {a b : Int} (sub : Subsumes a b) : b ≤ a := by
  refine Int.not_lt.mp fun h => ?_
  have w := witness h
  have := sub (some b) w.1
  rw [w.2] at this
  cases this

theorem subsumes_iff {a b : Int} : Subsumes a b ↔ b ≤ a :=
  ⟨le_of_subsumes, subsumes_of_le⟩

theorem removeWeakerConjunct {Row : Type} (column : Row → Scalar) (rows : List Row)
    {a b : Int} (thresholds : b ≤ a) :
    rows.filter (fun row => passes a (column row) && passes b (column row)) =
      rows.filter (fun row => passes a (column row)) := by
  apply congrArg (fun predicate => rows.filter predicate)
  funext row
  cases kept : passes a (column row) with
  | false => rfl
  | true => simp [subsumes_of_le thresholds _ kept]

#print axioms removeWeakerConjunct

/-- Reflexive and transitive, as a threshold order should be. -/
theorem subsumes_refl (a : Int) : Subsumes a a := subsumes_of_le (Int.le_refl a)

theorem subsumes_trans {a b c : Int} (ab : Subsumes a b) (bc : Subsumes b c) : Subsumes a c :=
  subsumes_iff.mpr (Int.le_trans (subsumes_iff.mp bc) (subsumes_iff.mp ab))

/-- Equal thresholds are the only mutual subsumption. -/
theorem subsumes_antisymm {a b : Int} (ab : Subsumes a b) (ba : Subsumes b a) : a = b :=
  Int.le_antisymm (subsumes_iff.mp ba) (subsumes_iff.mp ab)

/-! ### Bag-level `WHERE` -/

/-- A weaker predicate keeps a super-bag, preserving order and duplicates. -/
theorem filter_sublist_mono {α : Type} {p q : α → Bool} (h : ∀ x, p x = true → q x = true) :
    ∀ xs : List α, (xs.filter p).Sublist (xs.filter q)
  | [] => List.Sublist.slnil
  | x :: rest => by
    have ih := filter_sublist_mono h rest
    cases hp : p x <;> cases hq : q x
    · simpa [List.filter_cons, hp, hq] using ih
    · simpa [List.filter_cons, hp, hq] using ih.cons x
    · simp [h x hp] at hq
    · simpa [List.filter_cons, hp, hq] using ih.cons₂ x

def whereBag (t : Int) (xs : List Scalar) : List Scalar := xs.filter (passes t)

/-- A stronger filter keeps a sub-bag, preserving duplicate occurrences and order. -/
theorem whereBag_sublist {a b : Int} (h : b ≤ a) (xs : List Scalar) :
    (whereBag a xs).Sublist (whereBag b xs) :=
  filter_sublist_mono (fun x hx => subsumes_of_le h x hx) xs

/-- Occurrence counts, duplicates included, never grow under a stronger threshold. -/
theorem whereBag_count_le {a b : Int} (h : b ≤ a) (xs : List Scalar) (x : Scalar) :
    (whereBag a xs).count x ≤ (whereBag b xs).count x :=
  (whereBag_sublist h xs).count_le x

/-- If `a < b`, an explicit bag shows `WHERE x > a` is not a sub-bag of `WHERE x > b`. -/
theorem whereBag_converse {a b : Int} (h : a < b) :
    ∃ xs : List Scalar, ¬ (whereBag a xs).Sublist (whereBag b xs) := by
  have w := witness h
  refine ⟨[some b], fun sub => ?_⟩
  have keep : whereBag a [some b] = [some b] := by simp [whereBag, w.1]
  have drop : whereBag b [some b] = [] := by simp [whereBag, w.2]
  rw [keep, drop] at sub
  cases sub

/-- Duplicates survive: three copies of a witness give three kept rows. -/
theorem whereBag_duplicates {a b : Int} (h : a < b) :
    (whereBag a [some b, none, some b, some b]).length = 3 ∧
    (whereBag b [some b, none, some b, some b]).length = 0 := by
  have w := witness h
  have keep : whereBag a [some b, none, some b, some b] = [some b, some b, some b] := by
    simp [whereBag, w.1, passes_none]
  have drop : whereBag b [some b, none, some b, some b] = [] := by
    simp [whereBag, w.2, passes_none]
  rw [keep, drop]
  exact ⟨rfl, rfl⟩

/-! ### NULL boundaries -/

/-- `x IS NOT NULL` next to `x > t` changes nothing: the comparison already rejects NULL. -/
theorem notNull_redundant (t : Int) (x : Scalar) :
    (x.isSome && passes t x) = passes t x := by
  cases x <;> simp [passes, gt]

/-- The reverse is false: a non-NULL scalar need not pass. -/
theorem notNull_not_enough (t : Int) : (some t).isSome = true ∧ passes t (some t) = false := by
  refine ⟨rfl, ?_⟩
  cases e : passes t (some t)
  · rfl
  · obtain ⟨v, same, lt⟩ := passes_iff.mp e
    cases same
    omega

/-- Every kept scalar is non-NULL. -/
theorem passes_isSome {t : Int} {x : Scalar} (h : passes t x = true) : x.isSome = true := by
  obtain ⟨v, rfl, _⟩ := passes_iff.mp h
  rfl

/-- SQL `WHERE NOT (x > t)` drops NULL. -/
def passesNot (t : Int) (x : Scalar) : Bool := notT (gt t x) == some true

theorem passesNot_none (t : Int) : passesNot t none = false := rfl

/-- Reading NULL as FALSE before `NOT` keeps the NULL row, which SQL does not. -/
def naiveNot (t : Int) (x : Scalar) : Bool := !passes t x

theorem naiveNot_differs (t : Int) : naiveNot t none = true ∧ passesNot t none = false :=
  ⟨rfl, rfl⟩

/-! ### Connection to joins: a rejecting `WHERE` removes LEFT padding -/

variable {children : List Key} {parents : List Parent}

/-- Value read from a joined row; an absent parent yields NULL. -/
def rowValue (val : Parent → Scalar) (row : Joined) : Scalar := row.2.bind val

def whereJoined (t : Int) (val : Parent → Scalar) (rows : List Joined) : List Joined :=
  rows.filter fun row => passes t (rowValue val row)

theorem where_left_eq_inner (t : Int) (val : Parent → Scalar) :
    whereJoined t val (leftJoin children parents) = whereJoined t val (innerJoin children parents) := by
  induction children with
  | nil => rfl
  | cons child rest ih =>
    have head : whereJoined t val (leftRows child parents) =
        whereJoined t val (innerRows child parents) := by
      unfold leftRows
      cases innerRows child parents with
      | nil => simp [whereJoined, rowValue, passes_none]
      | cons _ _ => rfl
    have step : ∀ rows : List Joined, whereJoined t val (rows ++ leftJoin rest parents) =
        whereJoined t val rows ++ whereJoined t val (leftJoin rest parents) := fun rows => by simp [whereJoined, List.filter_append]
    have stepI : ∀ rows : List Joined, whereJoined t val (rows ++ innerJoin rest parents) =
        whereJoined t val rows ++ whereJoined t val (innerJoin rest parents) := fun rows => by simp [whereJoined, List.filter_append]
    change whereJoined t val (leftRows child parents ++ leftJoin rest parents) =
      whereJoined t val (innerRows child parents ++ innerJoin rest parents)
    rw [step, stepI, head, ih]

/-- Subsumption lifts to joined rows: a stronger filter keeps a sub-bag of rows, in either join. -/
theorem whereJoined_sublist {a b : Int} (h : b ≤ a) (val : Parent → Scalar) (rows : List Joined) :
    (whereJoined a val rows).Sublist (whereJoined b val rows) :=
  filter_sublist_mono (fun _ hx => subsumes_of_le h _ hx) rows

/-- A defaulting wrapper (COALESCE-like) does not reject the padded row. -/
def passesDefault (d : Int) (t : Int) (val : Parent → Scalar) (row : Joined) : Bool :=
  passes t (some ((rowValue val row).getD d))

/-- With default `d > t`, LEFT padding survives the filter but INNER has no row at all. -/
theorem coalesce_counterexample :
    ∃ (children : List Key) (parents : List Parent) (val : Parent → Scalar) (d t : Int),
      (leftJoin children parents).filter (passesDefault d t val) ≠
        (innerJoin children parents).filter (passesDefault d t val) := by
  refine ⟨[some 0], [], fun _ => none, 1, 0, ?_⟩
  intro same
  have : [((some 0 : Key), (none : Option Parent))] = [] := by
    simp [leftJoin, innerJoin, leftRows, innerRows, hits, passesDefault, rowValue, passes, gt] at same
  cases this

#print axioms passes_iff
#print axioms subsumes_of_le
#print axioms witness
#print axioms le_of_subsumes
#print axioms subsumes_iff
#print axioms whereBag_sublist
#print axioms whereBag_converse
#print axioms whereBag_duplicates
#print axioms notNull_redundant
#print axioms notNull_not_enough
#print axioms naiveNot_differs
#print axioms where_left_eq_inner
#print axioms whereJoined_sublist
#print axioms coalesce_counterexample

end JoinTrial.GuardedFilter
