/-!
# As-of joins over non-overlapping periods

Model of `kumosql_checks::asof`. A period row carries an entity key and two bounds; `none` is
SQL `NULL`. The overlap check (`kumosql_checks::periods::PeriodOverlap`) reads a `NULL` start as
before every value and a `NULL` end as after every value, and two rows of one entity overlap when
each starts before the other ends (`before`, the Rust `PeriodOverlap::before`). A passing check
means no two rows of one entity overlap (`NonOverlapping`). Under the `invalid` convention a
pass also means there are no `NULL` bounds, which is the special case of the same statement.

A probe row matches a period row when its key is SQL-equal to the row's entity and its time lies
in the period as the join reads it: each edge inclusive or exclusive, and a `NULL` bound either
unbounded or never matching. Values are integers: DATE, DATETIME and TIMESTAMP order like their
integer ranks. SQL `=` on keys is a partial equivalence (`NULL` and `NaN` equal nothing), which is
all the proof needs.

Results:

* `overlap_of_within`: two periods that contain one probe time overlap, unless both edges are
  inclusive. Validity of the periods is not needed.
* `atMostOne`: a passing overlap check bounds every probe row's matches by one.
* `leftRows_preserved`: so a LEFT as-of join returns exactly one row per probe row.
* `exactlyOne_of_covered`: exactly one needs a coverage premise as well, which non-overlap does
  not give (`gap`, `beforeFirst`, `noMatchDropsOpenEnd` and `nullProbe` are counterexamples).
* `closedDoubleMatch`: with both edges inclusive, adjacent periods double-match the boundary.
-/

namespace AsOf

/-- A period `[lo, hi)` as stored; `none` is `NULL`. -/
structure Period where
  lo : Option Int
  hi : Option Int
  deriving DecidableEq, Repr

/-- `x` starts before `y` ends, with `NULL` bounds unbounded (Rust `PeriodOverlap::before`). -/
def before (x y : Period) : Bool :=
  match x.lo, y.hi with
  | none, _ => true
  | _, none => true
  | some l, some h => decide (l < h)

/-- The half-open overlap test the check applies in both directions. -/
def overlap (x y : Period) : Bool := before x y && before y x

/-- How a join compares one edge. -/
inductive Edge where
  | inclusive
  | exclusive
  deriving DecidableEq, Repr

/-- How a join reads a `NULL` bound. -/
inductive NullBounds where
  /-- `start <= t`: a `NULL` bound makes the comparison UNKNOWN, so the row never matches. -/
  | noMatch
  /-- `(start IS NULL OR start <= t)`: a `NULL` bound is open. -/
  | unbounded
  deriving DecidableEq, Repr

def below : Edge → Int → Int → Bool
  | .inclusive, a, b => decide (a ≤ b)
  | .exclusive, a, b => decide (a < b)

/-- The lower edge `lo ⋈ t`; a `NULL` probe time compares UNKNOWN. -/
def lowerOk (n : NullBounds) (e : Edge) : Option Int → Option Int → Bool
  | none, _ => n == .unbounded
  | some l, some v => below e l v
  | some _, none => false

/-- The upper edge `t ⋈ hi`. -/
def upperOk (n : NullBounds) (e : Edge) : Option Int → Option Int → Bool
  | none, _ => n == .unbounded
  | some h, some v => below e v h
  | some _, none => false

/-- The probe time lies in the period as the join reads it. -/
def within (n : NullBounds) (lower upper : Edge) (p : Period) (t : Option Int) : Bool :=
  lowerOk n lower p.lo t && upperOk n upper p.hi t

/-- The join shapes the Rust diagnosis admits: at least one edge exclusive. -/
def admissible (lower upper : Edge) : Prop := ¬(lower = .inclusive ∧ upper = .inclusive)

theorem lt_of_edges {lower upper : Edge} (adm : admissible lower upper) {l v h : Int}
    (hl : below lower l v = true) (hu : below upper v h = true) : l < h := by
  cases lower <;> cases upper <;> simp [below] at hl hu
  · exact absurd ⟨rfl, rfl⟩ adm
  · omega
  · omega
  · omega

theorem before_of_within {n : NullBounds} {lower upper : Edge} (adm : admissible lower upper)
    {a b : Period} {t : Option Int}
    (ha : within n lower upper a t = true) (hb : within n lower upper b t = true) :
    before a b = true := by
  obtain ⟨alo, ahi⟩ := a
  obtain ⟨blo, bhi⟩ := b
  simp only [within, Bool.and_eq_true] at ha hb
  obtain ⟨al, _⟩ := ha
  obtain ⟨_, bu⟩ := hb
  cases alo with
  | none => simp [before]
  | some l =>
    cases bhi with
    | none => simp [before]
    | some h =>
      cases t with
      | none => simp [lowerOk] at al
      | some v =>
        simp only [lowerOk] at al
        simp only [upperOk] at bu
        simpa [before] using lt_of_edges adm al bu

/-- Two periods that contain the same probe time overlap. Bound validity is not needed. -/
theorem overlap_of_within {n : NullBounds} {lower upper : Edge} (adm : admissible lower upper)
    {a b : Period} {t : Option Int}
    (ha : within n lower upper a t = true) (hb : within n lower upper b t = true) :
    overlap a b = true := by
  simp [overlap, before_of_within adm ha hb, before_of_within adm hb ha]

/-- One row of the period table. -/
structure Row (K : Type) where
  key : K
  period : Period

/-- What a passing overlap check states about the rows it read: SQL-equal entities never
overlap. Every pair of positions counts, so duplicates are covered. -/
def NonOverlapping {K : Type} (keq : K → K → Bool) (rows : List (Row K)) : Prop :=
  rows.Pairwise fun a b => keq a.key b.key = true → overlap a.period b.period = false

/-- A probe row with key `k` and time `t` matches `r`. -/
def hits {K : Type} (keq : K → K → Bool) (n : NullBounds) (lower upper : Edge)
    (k : K) (t : Option Int) (r : Row K) : Bool :=
  keq k r.key && within n lower upper r.period t

/-- How many period rows one probe row joins with. -/
def matchCount {K : Type} (keq : K → K → Bool) (n : NullBounds) (lower upper : Edge)
    (rows : List (Row K)) (k : K) (t : Option Int) : Nat :=
  (rows.filter (hits keq n lower upper k t)).length

theorem filter_length_le_one {α : Type} {p : α → Bool} :
    ∀ {l : List α}, l.Pairwise (fun a b => p a = true → p b = true → False) →
      (l.filter p).length ≤ 1
  | [], _ => by simp
  | x :: xs, h => by
    rw [List.pairwise_cons] at h
    obtain ⟨head, tail⟩ := h
    by_cases px : p x = true
    · have none : xs.filter p = [] := by
        rw [List.filter_eq_nil_iff]
        intro y hy py
        exact head y hy px py
      simp [px, none]
    · simpa [List.filter_cons, px] using filter_length_le_one tail

/-- A passing overlap check bounds every probe row's matches by one, for any admissible join
shape, either reading of `NULL` bounds and any key equality that is symmetric and transitive. -/
theorem atMostOne {K : Type} {keq : K → K → Bool}
    (symm : ∀ x y, keq x y = true → keq y x = true)
    (trans : ∀ x y z, keq x y = true → keq y z = true → keq x z = true)
    {n : NullBounds} {lower upper : Edge} (adm : admissible lower upper)
    {rows : List (Row K)} (pass : NonOverlapping keq rows) (k : K) (t : Option Int) :
    matchCount keq n lower upper rows k t ≤ 1 := by
  apply filter_length_le_one
  apply List.Pairwise.imp _ pass
  intro a b disjoint ma mb
  simp only [hits, Bool.and_eq_true] at ma mb
  have same : keq a.key b.key = true := trans _ _ _ (symm _ _ ma.1) mb.1
  have both := overlap_of_within adm ma.2 mb.2
  rw [disjoint same] at both
  exact Bool.false_ne_true both

/-- LEFT as-of join output size: each probe row yields its matches, or one padded row. -/
def leftRows {K : Type} (keq : K → K → Bool) (n : NullBounds) (lower upper : Edge)
    (rows : List (Row K)) (probes : List (K × Option Int)) : Nat :=
  (probes.map fun p => max (matchCount keq n lower upper rows p.1 p.2) 1).sum

/-- Under a passing check a LEFT as-of join returns exactly one row per probe row. -/
theorem leftRows_preserved {K : Type} {keq : K → K → Bool}
    (symm : ∀ x y, keq x y = true → keq y x = true)
    (trans : ∀ x y z, keq x y = true → keq y z = true → keq x z = true)
    {n : NullBounds} {lower upper : Edge} (adm : admissible lower upper)
    {rows : List (Row K)} (pass : NonOverlapping keq rows) :
    ∀ probes : List (K × Option Int), leftRows keq n lower upper rows probes = probes.length
  | [] => rfl
  | p :: ps => by
    have one := atMostOne symm trans (n := n) adm pass p.1 p.2
    have rest := leftRows_preserved symm trans (n := n) adm pass ps
    simp only [leftRows, List.map_cons, List.sum_cons, List.length_cons] at rest ⊢
    rw [rest]
    omega

/-- Exactly one match needs coverage, a separate premise: some row contains the probe. -/
theorem exactlyOne_of_covered {K : Type} {keq : K → K → Bool}
    (symm : ∀ x y, keq x y = true → keq y x = true)
    (trans : ∀ x y z, keq x y = true → keq y z = true → keq x z = true)
    {n : NullBounds} {lower upper : Edge} (adm : admissible lower upper)
    {rows : List (Row K)} (pass : NonOverlapping keq rows) {k : K} {t : Option Int}
    (covered : ∃ r ∈ rows, hits keq n lower upper k t r = true) :
    matchCount keq n lower upper rows k t = 1 := by
  have le := atMostOne symm trans (n := n) adm pass k t
  obtain ⟨r, mem, m⟩ := covered
  have pos : 0 < matchCount keq n lower upper rows k t := by
    unfold matchCount
    exact List.length_pos_of_mem (List.mem_filter.mpr ⟨mem, m⟩)
  omega

/-! ## Counterexamples and boundary cases, on one entity (`Unit` keys). -/

def unitEq : Unit → Unit → Bool := fun _ _ => true

def row (lo hi : Option Int) : Row Unit := ⟨(), ⟨lo, hi⟩⟩

def count (n : NullBounds) (lower upper : Edge) (rows : List (Row Unit)) (t : Option Int) : Nat :=
  matchCount unitEq n lower upper rows () t

/-- Adjacent periods `[0, 10)` and `[10, 20)` do not overlap. -/
def adjacent : List (Row Unit) := [row (some 0) (some 10), row (some 10) (some 20)]

theorem adjacent_pass : NonOverlapping unitEq adjacent := by unfold NonOverlapping; decide

/-- The half-open join matches the boundary timestamp `10` once, in the later period. -/
example : count .noMatch .inclusive .exclusive adjacent (some 10) = 1 := by decide
example : count .noMatch .inclusive .exclusive adjacent (some 9) = 1 := by decide

/-- A closed join `start <= t AND t <= end` matches the boundary twice: the check's pass does
not bound it, which is why the Rust diagnosis withholds closed intervals. -/
theorem closedDoubleMatch : count .noMatch .inclusive .inclusive adjacent (some 10) = 2 := by decide

/-- The other shapes are admissible: `(start, end]` and `(start, end)` match the boundary once
or not at all. -/
example : count .noMatch .exclusive .inclusive adjacent (some 10) = 1 := by decide
example : count .noMatch .exclusive .exclusive adjacent (some 10) = 0 := by decide

/-- A gap between `[0, 10)` and `[20, 30)`: a pass, and a probe in the gap matches nothing. -/
def gapped : List (Row Unit) := [row (some 0) (some 10), row (some 20) (some 30)]

theorem gap_pass : NonOverlapping unitEq gapped := by unfold NonOverlapping; decide
theorem gap : count .unbounded .inclusive .exclusive gapped (some 15) = 0 := by decide
theorem beforeFirst : count .unbounded .inclusive .exclusive gapped (some (-1)) = 0 := by decide
/-- The exclusive end is not in the period. -/
theorem atLastEnd : count .unbounded .inclusive .exclusive gapped (some 30) = 0 := by decide

/-- Open ends: `[NULL, 0)` and `[0, NULL)` do not overlap. -/
def openEnded : List (Row Unit) := [row none (some 0), row (some 0) none]

theorem openEnded_pass : NonOverlapping unitEq openEnded := by unfold NonOverlapping; decide
example : count .unbounded .inclusive .exclusive openEnded (some 0) = 1 := by decide
example : count .unbounded .inclusive .exclusive openEnded (some 1000) = 1 := by decide
/-- A join that compares `NULL` bounds plainly never matches the open rows. -/
theorem noMatchDropsOpenEnd :
    count .noMatch .inclusive .exclusive openEnded (some 1000) = 0 := by decide

/-- Two current (open-ended) rows of one entity overlap, so the check fails on them. -/
example : overlap ⟨some 0, none⟩ ⟨some 5, none⟩ = true := by decide

/-- A `NULL` probe time matches only a row open at both ends, and nothing here. -/
theorem nullProbe : count .unbounded .inclusive .exclusive openEnded none = 0 := by decide
example : count .unbounded .inclusive .exclusive [row none none] none = 1 := by decide

end AsOf
