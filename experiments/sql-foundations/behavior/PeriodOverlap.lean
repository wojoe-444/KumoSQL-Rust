/- The period-overlap check in kumosql-checks/src/periods.rs.

   `PeriodOverlap::violation_sql` classifies each row with a CASE whose arms
   run in a fixed order, self-joins the well-formed rows of one entity on
   `same entity AND before(a, b) AND before(b, a)`, and reports
   `DIV(pairs - versions, 2)` overlapping pairs per entity next to grouped
   malformed rows. This model evaluates that query shape over a bag (a list)
   of rows: `none` is SQL NULL, comparisons and connectives use Kleene
   three-valued logic and a join keeps a pair only when its condition is
   TRUE. Bounds are integers, so every pair of present bounds is comparable.
   The generated text, BigQuery's evaluation of it and incomparable values
   such as NaN are outside the model. -/
namespace PeriodOverlap

set_option linter.unusedSectionVars false

/-! ### Kleene logic -/

def and3 : Option Bool → Option Bool → Option Bool
  | some false, _ => some false
  | _, some false => some false
  | some true, some true => some true
  | _, _ => none

def or3 : Option Bool → Option Bool → Option Bool
  | some true, _ => some true
  | _, some true => some true
  | some false, some false => some false
  | _, _ => none

def lt3 : Option Int → Option Int → Option Bool
  | some a, some b => some (decide (a < b))
  | _, _ => none

def eq3 {K : Type} [DecidableEq K] : Option K → Option K → Option Bool
  | some a, some b => some (decide (a = b))
  | _, _ => none

def isNull {α : Type} (x : Option α) : Option Bool := some x.isNone

/-- `t1 AND t2 AND ...`; the empty conjunction is TRUE. -/
def all3 : List (Option Bool) → Option Bool
  | [] => some true
  | t :: ts => and3 t (all3 ts)

theorem and3_true {x y : Option Bool} : and3 x y = some true ↔ x = some true ∧ y = some true := by
  cases x with
  | none => cases y with
    | none => simp [and3]
    | some b => cases b <;> simp [and3]
  | some a => cases a <;> cases y with
    | none => simp [and3]
    | some b => cases b <;> simp [and3]

theorem all3_true {ts : List (Option Bool)} : all3 ts = some true ↔ ∀ t ∈ ts, t = some true := by
  induction ts with
  | nil => simp [all3]
  | cons t ts ih => simp [all3, and3_true, ih]

/-! ### Rows, policy and the CASE classification -/

/-- What a NULL bound means (`NullBound`). -/
inductive Bound where
  | invalid | unbounded
  deriving DecidableEq

structure Policy where
  nullStart : Bound
  nullEnd : Bound

/-- One version: entity key columns, inclusive start, exclusive end. -/
structure Row (K : Type) where
  entity : List (Option K)
  start : Option Int
  stop : Option Int
  deriving DecidableEq

inductive Status where
  | nullEntity | nullStart | nullEnd | invalidBounds | valid
  deriving DecidableEq

section Model

variable {K : Type} [DecidableEq K]

/-- The generated CASE: `null_entity`, then `null_start` and `null_end` when
    the policy makes a NULL bound invalid, then `invalid_bounds`, else valid. -/
def classify (p : Policy) (r : Row K) : Status :=
  if r.entity.any Option.isNone then .nullEntity
  else if p.nullStart = .invalid ∧ r.start = none then .nullStart
  else if p.nullEnd = .invalid ∧ r.stop = none then .nullEnd
  else match r.start, r.stop with
    | some a, some b => if a < b then .valid else .invalidBounds
    | _, _ => .valid

/-- `PeriodOverlap::before x y`: the optional `IS NULL` terms, then
    `x.period_start < y.period_end`, joined by OR. -/
def before (p : Policy) (x y : Row K) : Option Bool :=
  let cmp := lt3 x.start y.stop
  let withEnd := if p.nullEnd = .unbounded then or3 (isNull y.stop) cmp else cmp
  if p.nullStart = .unbounded then or3 (isNull x.start) withEnd else withEnd

/-- `a.k0 = b.k0 AND ...` over the entity columns. -/
def sameEntity (a b : Row K) : Option Bool := all3 (List.zipWith eq3 a.entity b.entity)

/-- The self-join condition of the `pairs` CTE is TRUE. -/
def joined (p : Policy) (a b : Row K) : Bool :=
  and3 (sameEntity a b) (and3 (before p a b) (before p b a)) == some true

/-- The overlap half of the join condition is TRUE. -/
def overlaps (p : Policy) (a b : Row K) : Bool :=
  and3 (before p a b) (before p b a) == some true

/-- The half-open period of a valid row contains `t`: a NULL start is
    before every value and a NULL end after every value. -/
def covers (r : Row K) (t : Int) : Prop :=
  (∀ a, r.start = some a → a ≤ t) ∧ (∀ b, r.stop = some b → t < b)

theorem valid_facts {p : Policy} {r : Row K} (v : classify p r = .valid) :
    (∀ k ∈ r.entity, k.isSome) ∧ (r.start = none → p.nullStart = .unbounded) ∧
    (r.stop = none → p.nullEnd = .unbounded) ∧
    (∀ a b, r.start = some a → r.stop = some b → a < b) := by
  unfold classify at v
  by_cases e : r.entity.any Option.isNone = true
  · simp [e] at v
  · simp only [e] at v
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro k mem
      cases k with
      | some _ => rfl
      | none => exact absurd (List.any_eq_true.mpr ⟨none, mem, rfl⟩) e
    · intro h
      cases q : p.nullStart
      · simp [q, h] at v
      · rfl
    · intro h
      cases q : p.nullEnd
      · by_cases s : p.nullStart = .invalid ∧ r.start = none
        · simp [s] at v
        · simp [s, q, h] at v
      · rfl
    · intro a b ha hb
      by_cases s : p.nullStart = .invalid ∧ r.start = none
      · simp [s] at v
      · by_cases t : p.nullEnd = .invalid ∧ r.stop = none
        · simp [s, t] at v
        · simp only [ha, hb] at v
          by_cases lt : a < b
          · exact lt
          · simp [lt] at v

/-- On valid rows, `before x y` is TRUE exactly when no present start of `x`
    reaches a present end of `y`. It is never UNKNOWN there. -/
theorem before_true {p : Policy} {x y : Row K}
    (vx : classify p x = .valid) (vy : classify p y = .valid) :
    before p x y = some true ↔ ∀ a b, x.start = some a → y.stop = some b → a < b := by
  obtain ⟨_, sx, _, _⟩ := valid_facts vx
  obtain ⟨_, _, ey, _⟩ := valid_facts vy
  unfold before
  cases hs : x.start with
  | none =>
    have u := sx hs
    simp [u, isNull, or3]
  | some a =>
    cases he : y.stop with
    | none =>
      have u := ey he
      cases p.nullStart <;> simp [u, isNull, or3, lt3]
    | some b =>
      cases q : p.nullStart <;> cases q' : p.nullEnd <;>
        by_cases lt : a < b <;> simp [isNull, or3, lt3, lt]

/-- Two optional bounds are ordered when both are present. -/
def LtOpt : Option Int → Option Int → Prop
  | some a, some b => a < b
  | _, _ => True

theorem ltOpt_iff (s e : Option Int) :
    (∀ a b, s = some a → e = some b → a < b) ↔ LtOpt s e := by
  cases s <;> cases e <;> simp [LtOpt]

theorem common {s1 s2 e1 e2 : Option Int}
    (h1 : LtOpt s1 e2) (h2 : LtOpt s2 e1) (o1 : LtOpt s1 e1) (o2 : LtOpt s2 e2) :
    ∃ t, ((∀ a, s1 = some a → a ≤ t) ∧ (∀ b, e1 = some b → t < b)) ∧
      ((∀ a, s2 = some a → a ≤ t) ∧ (∀ b, e2 = some b → t < b)) := by
  cases s1 with
  | some a =>
    cases s2 with
    | some c =>
      refine ⟨max a c, ?_⟩
      cases e1 <;> cases e2 <;> simp only [LtOpt] at h1 h2 o1 o2 <;>
        simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
          and_true] <;> omega
    | none =>
      refine ⟨a, ?_⟩
      cases e1 <;> cases e2 <;> simp only [LtOpt] at h1 h2 o1 o2 <;>
        simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
          and_true, true_and] <;> omega
  | none =>
    cases s2 with
    | some c =>
      refine ⟨c, ?_⟩
      cases e1 <;> cases e2 <;> simp only [LtOpt] at h1 h2 o1 o2 <;>
        simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
          and_true, true_and] <;> omega
    | none =>
      cases e1 with
      | some b =>
        cases e2 with
        | some d =>
          refine ⟨min b d - 1, ?_⟩
          simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
            true_and]
          omega
        | none =>
          refine ⟨b - 1, ?_⟩
          simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
            true_and, and_true]
          omega
      | none =>
        cases e2 with
        | some d =>
          refine ⟨d - 1, ?_⟩
          simp only [Option.some.injEq, forall_eq', reduceCtorEq, false_implies, implies_true,
            true_and]
          omega
        | none => exact ⟨0, by simp⟩

/-- The emitted overlap test is exactly half-open interval intersection:
    TRUE iff the two periods share a point. Adjacent periods do not. -/
theorem overlap_iff {p : Policy} {x y : Row K}
    (vx : classify p x = .valid) (vy : classify p y = .valid) :
    overlaps p x y = true ↔ ∃ t, covers x t ∧ covers y t := by
  have bxy := before_true (p := p) vx vy
  have byx := before_true (p := p) vy vx
  obtain ⟨_, _, _, ox⟩ := valid_facts vx
  obtain ⟨_, _, _, oy⟩ := valid_facts vy
  unfold overlaps covers
  simp only [beq_iff_eq, and3_true, bxy, byx]
  constructor
  · intro ⟨h1, h2⟩
    exact common ((ltOpt_iff _ _).mp h1) ((ltOpt_iff _ _).mp h2) ((ltOpt_iff _ _).mp ox)
      ((ltOpt_iff _ _).mp oy)
  · intro ⟨t, ⟨xs, xe⟩, ⟨ys, ye⟩⟩
    refine ⟨fun a b ha hb => ?_, fun a b ha hb => ?_⟩
    · have := xs a ha; have := ye b hb; omega
    · have := ys a ha; have := xe b hb; omega

/-- Every well-formed row overlaps itself, which the query relies on to
    count self-pairs; duplicate versions therefore overlap each other. -/
theorem self_overlap {p : Policy} {x : Row K} (v : classify p x = .valid) :
    overlaps p x x = true := by
  obtain ⟨_, _, _, o⟩ := valid_facts v
  refine (overlap_iff v v).mpr ?_
  cases hs : x.start with
  | some a => exact ⟨a, ⟨by simp [hs], fun b hb => o a b hs hb⟩, ⟨by simp [hs], fun b hb => o a b hs hb⟩⟩
  | none =>
    cases he : x.stop with
    | some b => exact ⟨b - 1, ⟨by simp [hs], by simp [he] <;> omega⟩, ⟨by simp [hs], by simp [he] <;> omega⟩⟩
    | none => exact ⟨0, ⟨by simp [hs], by simp [he]⟩, ⟨by simp [hs], by simp [he]⟩⟩

theorem overlaps_comm (p : Policy) (x y : Row K) : overlaps p x y = overlaps p y x := by
  unfold overlaps
  cases before p x y with
  | none => cases h : before p y x with
    | none => rfl
    | some b => cases b <;> rfl
  | some a => cases a <;> cases h : before p y x with
    | none => rfl
    | some b => cases b <;> rfl

/-- Without the classification, an empty or reversed period does not overlap
    itself, so counting it in `versions` would break the self-pair subtraction. -/
theorem empty_not_self (p : Policy) (e : List (Option K)) (a : Int) :
    overlaps p ⟨e, some a, some a⟩ ⟨e, some a, some a⟩ = false := by
  cases q : p.nullStart <;> cases q' : p.nullEnd <;>
    simp [overlaps, before, q, q', isNull, or3, lt3, and3]

/-- Valid rows have no NULL entity column, so SQL `=` on every column is
    TRUE exactly when the key tuples are equal (same arity). -/
theorem same_entity_iff {p : Policy} {a b : Row K}
    (va : classify p a = .valid) (vb : classify p b = .valid)
    (arity : a.entity.length = b.entity.length) :
    sameEntity a b = some true ↔ a.entity = b.entity := by
  obtain ⟨na, _⟩ := valid_facts va
  obtain ⟨nb, _⟩ := valid_facts vb
  unfold sameEntity
  rw [all3_true]
  clear va vb
  generalize a.entity = xs at *
  generalize b.entity = ys at *
  induction xs generalizing ys with
  | nil => cases ys <;> simp_all
  | cons x xs ih =>
    cases ys with
    | nil => simp at arity
    | cons y ys =>
      have hx := na x (.head _)
      have hy := nb y (.head _)
      cases x with
      | none => simp at hx
      | some x =>
        cases y with
        | none => simp at hy
        | some y =>
          simp only [List.zipWith_cons_cons, List.mem_cons, forall_eq_or_imp, eq3,
            Option.some.injEq, decide_eq_true_eq, List.cons.injEq]
          rw [ih (fun k m => na k (.tail _ m)) ys (fun k m => nb k (.tail _ m))
            (by simpa using arity)]

/-! ### Counting pairs -/

section Pairs

variable {R : Type} (ov : R → R → Bool)

/-- Ordered pairs `(a, b)` of row occurrences with `ov a b`, self-pairs included:
    the `COUNT(*)` of the `pairs` CTE. -/
def pairs (xs ys : List R) : Nat := (xs.map fun a => (ys.filter (ov a)).length).sum

/-- Unordered pairs of distinct occurrences: the reported `violation_count`. -/
def unordered : List R → Nat
  | [] => 0
  | a :: rest => (rest.filter (ov a)).length + unordered rest

theorem pairs_cons_right (xs : List R) (y : R) (ys : List R) :
    pairs ov xs (y :: ys) = (xs.filter fun a => ov a y).length + pairs ov xs ys := by
  induction xs with
  | nil => simp [pairs]
  | cons x xs ih =>
    simp only [pairs, List.map_cons, List.sum_cons, List.filter_cons] at *
    rw [ih]
    cases ov x y <;> simp <;> omega

theorem filter_symm (xs : List R) (a : R) (symm : ∀ b ∈ xs, ov b a = ov a b) :
    (xs.filter fun b => ov b a).length = (xs.filter (ov a)).length := by
  rw [List.filter_congr (fun b m => symm b m)]

/-- With a reflexive, symmetric relation every unordered pair is counted twice
    and every occurrence once with itself. -/
theorem pairs_eq (xs : List R) (refl : ∀ a ∈ xs, ov a a = true)
    (symm : ∀ a ∈ xs, ∀ b ∈ xs, ov a b = ov b a) :
    pairs ov xs xs = xs.length + 2 * unordered ov xs := by
  induction xs with
  | nil => simp [pairs, unordered]
  | cons a rest ih =>
    have r' : ∀ b ∈ rest, ov b b = true := fun b m => refl b (.tail _ m)
    have s' : ∀ b ∈ rest, ∀ c ∈ rest, ov b c = ov c b :=
      fun b m c n => symm b (.tail _ m) c (.tail _ n)
    have head : pairs ov (a :: rest) (a :: rest) =
        ((a :: rest).filter (ov a)).length + pairs ov rest (a :: rest) := by
      simp [pairs]
    rw [head, pairs_cons_right, ih r' s', List.filter_cons, refl a (.head _),
      filter_symm ov rest a (fun b m => symm b (.tail _ m) a (.head _))]
    simp [unordered]
    omega

theorem unordered_zero_iff (xs : List R) :
    unordered ov xs = 0 ↔ xs.Pairwise (fun a b => ov a b = false) := by
  induction xs with
  | nil => simp [unordered]
  | cons a rest ih =>
    simp only [unordered, Nat.add_eq_zero_iff, List.length_eq_zero_iff, List.filter_eq_nil_iff,
      ih, List.pairwise_cons, Bool.not_eq_true]

end Pairs

/-! ### Grouping -/

section Group

variable {α : Type} [DecidableEq α]

/-- Distinct values, each once: the groups of a GROUP BY (SQL leaves their order open). -/
def dedup : List α → List α
  | [] => []
  | x :: xs => if x ∈ dedup xs then dedup xs else x :: dedup xs

theorem mem_dedup {x : α} {xs : List α} : x ∈ dedup xs ↔ x ∈ xs := by
  induction xs with
  | nil => simp [dedup]
  | cons y ys ih =>
    unfold dedup
    by_cases h : y ∈ dedup ys
    · simp only [h, if_true, ih, List.mem_cons]
      constructor
      · exact Or.inr
      · rintro (rfl | m)
        · exact ih.mp h
        · exact m
    · simp [h, ih]

theorem dedup_nodup (xs : List α) : (dedup xs).Nodup := by
  induction xs with
  | nil => simp [dedup]
  | cons y ys ih =>
    unfold dedup
    split
    · exact ih
    · exact List.nodup_cons.mpr ⟨by assumption, ih⟩

/-- `COUNT(*)` of one group. -/
def countEq (g : α) (xs : List α) : Nat := (xs.filter fun y => decide (y = g)).length

theorem countEq_pos {g : α} {xs : List α} : 0 < countEq g xs ↔ g ∈ xs := by
  unfold countEq
  rw [List.length_pos_iff]
  constructor
  · intro h
    obtain ⟨y, m⟩ := List.exists_mem_of_ne_nil _ h
    obtain ⟨m, e⟩ := List.mem_filter.mp m
    simp only [decide_eq_true_eq] at e
    exact e ▸ m
  · intro m h
    exact (List.filter_eq_nil_iff.mp h) g m (by simp)

/-- `GROUP BY` with `COUNT(*)`: each distinct value once, with its multiplicity. -/
def groupCount (xs : List α) : List (α × Nat) := (dedup xs).map fun g => (g, countEq g xs)

theorem mem_groupCount {g : α} {n : Nat} {xs : List α} :
    (g, n) ∈ groupCount xs ↔ 0 < n ∧ n = countEq g xs := by
  unfold groupCount
  simp only [List.mem_map, Prod.mk.injEq, mem_dedup]
  constructor
  · rintro ⟨h, m, rfl, rfl⟩
    exact ⟨countEq_pos.mpr m, rfl⟩
  · rintro ⟨pos, rfl⟩
    exact ⟨g, countEq_pos.mp pos, rfl, rfl⟩

end Group

/-! ### The query result -/

inductive Violation where
  | malformed (s : Status)
  | overlap
  deriving DecidableEq

/-- The `valid` CTE. -/
def valid (p : Policy) (rows : List (Row K)) : List (Row K) :=
  rows.filter fun r => decide (classify p r = .valid)

/-- The valid versions of one entity. -/
def versions (p : Policy) (rows : List (Row K)) (e : List (Option K)) : List (Row K) :=
  (valid p rows).filter fun r => decide (r.entity = e)

/-- `pairs.n` for entity `e`: join rows whose left side belongs to `e`. -/
def pairCount (p : Policy) (rows : List (Row K)) (e : List (Option K)) : Nat :=
  (((valid p rows).filter fun a => decide (a.entity = e)).map
    fun a => ((valid p rows).filter (joined p a)).length).sum

/-- `(entity, status)` of each malformed row. -/
def malformed (p : Policy) (rows : List (Row K)) : List (List (Option K) × Status) :=
  (rows.filter fun r => decide (classify p r ≠ .valid)).map fun r => (r.entity, classify p r)

/-- One `overlap` row from `pairs JOIN versions WHERE p.n > c.n`, `DIV(p.n - c.n, 2)`. -/
def overlapRow (p : Policy) (rows : List (Row K)) (e : List (Option K)) :
    Option (List (Option K) × Violation × Nat) :=
  if (versions p rows e).length < pairCount p rows e then
    some (e, .overlap, (pairCount p rows e - (versions p rows e).length) / 2)
  else none

/-- The whole result: grouped malformed rows, then the overlap rows. -/
def report (p : Policy) (rows : List (Row K)) : List (List (Option K) × Violation × Nat) :=
  ((groupCount (malformed p rows)).map fun g => (g.1.1, .malformed g.1.2, g.2)) ++
  (dedup ((valid p rows).map Row.entity)).filterMap (overlapRow p rows)

/-- All rows of the table have the same number of entity columns. -/
def Arity (rows : List (Row K)) : Prop := ∀ a ∈ rows, ∀ b ∈ rows, a.entity.length = b.entity.length

theorem mem_valid {p : Policy} {rows : List (Row K)} {r : Row K} :
    r ∈ valid p rows ↔ r ∈ rows ∧ classify p r = .valid := by
  simp [valid]

/-- Between valid rows of one table the join condition is entity equality
    and the overlap test. -/
theorem joined_eq {p : Policy} {a b : Row K}
    (va : classify p a = .valid) (vb : classify p b = .valid)
    (arity : a.entity.length = b.entity.length) :
    joined p a b = (decide (a.entity = b.entity) && overlaps p a b) := by
  have same := same_entity_iff va vb arity
  unfold joined overlaps
  apply Bool.eq_iff_iff.mpr
  simp only [beq_iff_eq, and3_true, Bool.and_eq_true, decide_eq_true_eq, same]

/-- The join counts exactly the ordered overlapping pairs within one entity. -/
theorem pair_count (p : Policy) (rows : List (Row K)) (ar : Arity rows) (e : List (Option K)) :
    pairCount p rows e = pairs (overlaps p) (versions p rows e) (versions p rows e) := by
  unfold pairCount pairs versions
  congr 1
  apply List.map_congr_left
  intro a ma
  obtain ⟨mv, ae⟩ := List.mem_filter.mp ma
  obtain ⟨mr, va⟩ := mem_valid.mp mv
  simp only [decide_eq_true_eq] at ae
  rw [List.filter_filter]
  congr 1
  apply List.filter_congr
  intro b mb
  obtain ⟨mrb, vb⟩ := mem_valid.mp mb
  rw [joined_eq va vb (ar a mr b mrb), ae]
  cases overlaps p a b <;> simp [eq_comm]

theorem overlap_mem (p : Policy) (rows : List (Row K)) (e : List (Option K)) (n : Nat) :
    (e, Violation.overlap, n) ∈ report p rows ↔ overlapRow p rows e = some (e, .overlap, n) := by
  unfold report
  rw [List.mem_append, List.mem_filterMap]
  constructor
  · rintro (h | ⟨e', m, h⟩)
    · obtain ⟨_, _, eq⟩ := List.mem_map.mp h
      simp at eq
    · unfold overlapRow at h ⊢
      split at h
      · simp only [Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, _, rfl⟩ := h
        rw [if_pos (by assumption)]
      · simp at h
  · intro h
    right
    refine ⟨e, ?_, h⟩
    unfold overlapRow at h
    split at h
    · rename_i lt
      have : versions p rows e ≠ [] := by
        intro z
        unfold pairCount at lt
        unfold versions at z
        rw [z] at lt
        simp at lt
      obtain ⟨r, mr⟩ := List.exists_mem_of_ne_nil _ this
      obtain ⟨mv, re⟩ := List.mem_filter.mp mr
      simp only [decide_eq_true_eq] at re
      exact mem_dedup.mpr (List.mem_map.mpr ⟨r, mv, re⟩)
    · simp at h

/-- The reported overlap count of an entity is the number of unordered pairs of
    distinct valid versions that share a point, and an entity is reported
    exactly when that number is positive. -/
theorem overlap_reported (p : Policy) (rows : List (Row K)) (ar : Arity rows)
    (e : List (Option K)) (n : Nat) :
    (e, Violation.overlap, n) ∈ report p rows ↔
      n = unordered (overlaps p) (versions p rows e) ∧ 0 < n := by
  have refl : ∀ a ∈ versions p rows e, overlaps p a a = true := by
    intro a m
    exact self_overlap (mem_valid.mp (List.mem_filter.mp m).1).2
  have symm : ∀ a ∈ versions p rows e, ∀ b ∈ versions p rows e,
      overlaps p a b = overlaps p b a := fun a _ b _ => overlaps_comm p a b
  have count := pairs_eq (overlaps p) _ refl symm
  rw [← pair_count p rows ar e] at count
  rw [overlap_mem]
  unfold overlapRow
  constructor
  · intro h
    split at h
    · simp only [Option.some.injEq, Prod.mk.injEq, true_and] at h
      omega
    · simp at h
  · rintro ⟨rfl, pos⟩
    rw [if_pos (by omega)]
    simp only [Option.some.injEq, Prod.mk.injEq, true_and]
    omega

/-- Each malformed row is reported in exactly one group, keyed by its entity
    columns (NULLs grouped together) and its first failing CASE arm. -/
theorem malformed_reported (p : Policy) (rows : List (Row K))
    (e : List (Option K)) (s : Status) (n : Nat) :
    (e, Violation.malformed s, n) ∈ report p rows ↔
      s ≠ .valid ∧ 0 < n ∧
      n = (rows.filter fun r => decide (r.entity = e ∧ classify p r = s)).length := by
  have mem : (e, Violation.malformed s, n) ∈ report p rows ↔
      ((e, s), n) ∈ groupCount (malformed p rows) := by
    unfold report
    rw [List.mem_append, List.mem_filterMap]
    constructor
    · rintro (h | ⟨e', _, h⟩)
      · obtain ⟨⟨⟨e', s'⟩, n'⟩, m, eq⟩ := List.mem_map.mp h
        simp only [Prod.mk.injEq, Violation.malformed.injEq] at eq
        obtain ⟨rfl, rfl, rfl⟩ := eq
        exact m
      · unfold overlapRow at h
        split at h <;> simp at h
    · intro m
      left
      exact List.mem_map.mpr ⟨_, m, rfl⟩
  have cnt (hv : s ≠ .valid) : countEq (e, s) (malformed p rows) =
      (rows.filter fun r => decide (r.entity = e ∧ classify p r = s)).length := by
    unfold countEq malformed
    rw [List.filter_map, List.length_map, List.filter_filter]
    congr 1
    apply List.filter_congr
    intro r _
    by_cases h1 : r.entity = e <;> by_cases h2 : classify p r = s <;>
      simp [Function.comp, h1, h2, hv]
  rw [mem, mem_groupCount]
  constructor
  · rintro ⟨pos, rfl⟩
    have m := countEq_pos.mp pos
    obtain ⟨r, mr, eq⟩ := List.mem_map.mp m
    obtain ⟨_, nv⟩ := List.mem_filter.mp mr
    have hs : classify p r = s := (Prod.mk.inj eq).2
    have hv : s ≠ .valid := by rw [← hs]; simpa using nv
    exact ⟨hv, pos, cnt hv⟩
  · rintro ⟨hv, pos, rfl⟩
    rw [cnt hv]
    exact ⟨pos, rfl⟩

/-- Zero rows exactly when every row is well-formed and, within every entity,
    no two distinct valid versions (duplicates included) share a point. -/
theorem empty_iff (p : Policy) (rows : List (Row K)) (ar : Arity rows) :
    report p rows = [] ↔
      (∀ r ∈ rows, classify p r = .valid) ∧
      ∀ e, (versions p rows e).Pairwise fun a b => ¬ ∃ t, covers a t ∧ covers b t := by
  have sem : ∀ e, (versions p rows e).Pairwise (fun a b => ¬ ∃ t, covers a t ∧ covers b t) ↔
      unordered (overlaps p) (versions p rows e) = 0 := by
    intro e
    rw [unordered_zero_iff]
    have conv : ∀ a ∈ versions p rows e, ∀ b ∈ versions p rows e,
        (overlaps p a b = false ↔ ¬ ∃ t, covers a t ∧ covers b t) := by
      intro a ma b mb
      have va := (mem_valid.mp (List.mem_filter.mp ma).1).2
      have vb := (mem_valid.mp (List.mem_filter.mp mb).1).2
      rw [← overlap_iff va vb]
      simp
    constructor
    · exact List.Pairwise.imp_of_mem (fun ma mb h => (conv _ ma _ mb).mpr h)
    · exact List.Pairwise.imp_of_mem (fun ma mb h => (conv _ ma _ mb).mp h)
  simp only [sem]
  constructor
  · intro h
    refine ⟨fun r mr => ?_, fun e => ?_⟩
    · apply Classical.byContradiction
      intro nv
      have := (malformed_reported p rows r.entity (classify p r) _).mpr
        ⟨nv, List.length_pos_iff.mpr (List.ne_nil_of_mem (List.mem_filter.mpr ⟨mr, by simp⟩)), rfl⟩
      rw [h] at this
      simp at this
    · apply Classical.byContradiction
      intro pos
      have := (overlap_reported p rows ar e _).mpr ⟨rfl, Nat.pos_of_ne_zero pos⟩
      rw [h] at this
      simp at this
  · rintro ⟨allValid, none⟩
    apply List.eq_nil_iff_forall_not_mem.mpr
    rintro ⟨e, v, n⟩ mem
    cases v with
    | malformed s =>
      obtain ⟨hv, pos, rfl⟩ := (malformed_reported p rows e s n).mp mem
      obtain ⟨r, mr⟩ := List.exists_mem_of_ne_nil _ (List.ne_nil_of_length_pos pos)
      obtain ⟨m, hr⟩ := List.mem_filter.mp mr
      simp only [decide_eq_true_eq] at hr
      exact hv (hr.2 ▸ allValid r m)
    | overlap =>
      obtain ⟨rfl, pos⟩ := (overlap_reported p rows ar e n).mp mem
      rw [none e] at pos
      exact absurd pos (by decide)

/-! ### Finite controls -/

def scd : Policy := ⟨.invalid, .unbounded⟩

/-- Adjacent periods do not overlap; a nested period overlaps once; three
    identical versions are three pairs; an open current version overlaps a
    later one; reversed and NULL-start rows are reported, not compared. -/
example : report scd [⟨[some (1 : Nat)], some 0, some 5⟩, ⟨[some 1], some 5, some 9⟩] = [] := by rfl
example : report scd [⟨[some (1 : Nat)], some 0, some 9⟩, ⟨[some 1], some 3, some 4⟩] =
    [([some 1], .overlap, 1)] := by rfl
example : report scd [⟨[some (2 : Nat)], some 0, some 1⟩, ⟨[some 2], some 0, some 1⟩,
    ⟨[some 2], some 0, some 1⟩] = [([some 2], .overlap, 3)] := by rfl
example : report scd [⟨[some (1 : Nat)], some 0, none⟩, ⟨[some 1], some 7, some 8⟩] =
    [([some 1], .overlap, 1)] := by rfl
example : report scd [⟨[some (1 : Nat)], some 5, some 2⟩, ⟨[none], some 0, some 1⟩,
    ⟨[some 1], none, some 3⟩] =
    [([some 1], .malformed .invalidBounds, 1), ([none], .malformed .nullEntity, 1),
     ([some 1], .malformed .nullStart, 1)] := by rfl

end Model

#print axioms overlap_iff
#print axioms empty_iff
#print axioms overlap_reported
#print axioms malformed_reported
end PeriodOverlap
