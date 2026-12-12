import NullTruth

/-!
# Correlated nullable composite `NOT IN` against bare and null-aware `NOT EXISTS` (#182, lane N)

A synthetic model only. An outer row `o` is compared with the inner rows in its
correlated slice, `slice corr inner o`: the inner rows whose correlation
predicate `corr o r` is TRUE. The comparison `cmp o r` is any three-valued
predicate; `rowEq3` instantiates it with ANSI-style composite row equality
(a Kleene AND of field equalities).

* `o NOT IN (SELECT r FROM inner WHERE corr)` is `NOT (OR over the slice)`,
  with the empty OR equal to FALSE.
* Bare `NOT EXISTS (SELECT 1 FROM inner WHERE corr AND cmp)` is two-valued.

The main result, `where_bag_iff`, is exact: the WHERE bags agree if and only
if, for every outer row, every UNKNOWN comparison in its slice is shadowed by
some TRUE comparison in that same slice. `(NOT IN) IS NOT FALSE` expresses
bare `NOT EXISTS`, not the original three-valued `NOT IN`.

To preserve the original `NOT IN` in WHERE without a premise, instead test
`corr AND (cmp IS NOT FALSE)` inside `NOT EXISTS`. This null-aware form has
the scalar value of `(NOT IN) IS TRUE`; a surrounding `NOT` can distinguish
it from `NOT IN`.
-/

namespace JoinTrial.NullableAnti

open JoinTrial JoinTrial.NullTruth

/-! ### Three-valued OR over a bag -/

/-- OR over a bag of truth values. The empty bag gives FALSE. -/
def any3 : List Truth → Truth
  | [] => .isFalse
  | t :: ts => or3 t (any3 ts)

theorem holds_iff (t : Truth) : holds t = true ↔ t = .isTrue := by
  cases t <;> simp [holds]

theorem any3_true_iff (ts : List Truth) : any3 ts = .isTrue ↔ .isTrue ∈ ts := by
  induction ts with
  | nil => simp [any3]
  | cons t ts ih =>
    cases t <;> cases h : any3 ts <;> simp [any3, or3, h, ← ih]

theorem any3_false_iff (ts : List Truth) : any3 ts = .isFalse ↔ ∀ t ∈ ts, t = .isFalse := by
  induction ts with
  | nil => simp [any3]
  | cons t ts ih =>
    cases t <;> cases h : any3 ts <;> simp [any3, or3, h, ← ih]

theorem any3_unknown_iff (ts : List Truth) :
    any3 ts = .unknown ↔ .isTrue ∉ ts ∧ .unknown ∈ ts := by
  induction ts with
  | nil => simp [any3]
  | cons t ts ih =>
    have hTrue := any3_true_iff ts
    cases t <;> cases h : any3 ts <;> simp_all [any3, or3]

/-- The order of the slice is irrelevant: OR over a bag. -/
theorem any3_perm {ts us : List Truth} (perm : ts.Perm us) : any3 ts = any3 us := by
  cases h : any3 us
  · exact (any3_true_iff ts).mpr (perm.mem_iff.mpr ((any3_true_iff us).mp h))
  · exact (any3_false_iff ts).mpr fun t mem => (any3_false_iff us).mp h t (perm.mem_iff.mp mem)
  · have ⟨notTrue, unknown⟩ := (any3_unknown_iff us).mp h
    exact (any3_unknown_iff ts).mpr ⟨fun mem => notTrue (perm.mem_iff.mp mem), perm.mem_iff.mpr unknown⟩

/-! ### Per-row semantics -/

section Row

variable {α β : Type} (cmp : α → β → Truth) (x : α) (slice : List β)

/-- `x IN slice`. -/
def in3 : Truth := any3 (slice.map (cmp x))

/-- `x NOT IN slice`: three-valued. -/
def notIn3 : Truth := not3 (in3 cmp x slice)

/-- Bare `EXISTS (... WHERE cmp)` over the slice: two-valued. -/
def exists2 : Bool := slice.any fun s => holds (cmp x s)

def notExists : Bool := !(exists2 cmp x slice)

/-- `p IS NOT FALSE`: two-valued. -/
def isNotFalse : Truth → Truth
  | .isFalse => .isFalse
  | _ => .isTrue

def ofBool : Bool → Truth
  | true => .isTrue
  | false => .isFalse

def HasTrue : Prop := ∃ s ∈ slice, cmp x s = .isTrue

def HasUnknown : Prop := ∃ s ∈ slice, cmp x s = .unknown

/-- Every UNKNOWN comparison in the slice is shadowed by some TRUE in the same slice. -/
def Shadowed : Prop := ∀ s ∈ slice, cmp x s = .unknown → ∃ t ∈ slice, cmp x t = .isTrue

instance [DecidableEq β] : Decidable (Shadowed cmp x slice) := by
  unfold Shadowed; infer_instance

theorem shadowed_iff : Shadowed cmp x slice ↔ (HasUnknown cmp x slice → HasTrue cmp x slice) := by
  constructor
  · intro shadowed ⟨s, mem, unknown⟩
    exact shadowed s mem unknown
  · intro imp s mem unknown
    exact imp ⟨s, mem, unknown⟩

theorem in3_true_iff : in3 cmp x slice = .isTrue ↔ HasTrue cmp x slice := by
  simp [in3, any3_true_iff, HasTrue]

theorem in3_false_iff : in3 cmp x slice = .isFalse ↔ ∀ s ∈ slice, cmp x s = .isFalse := by
  simp [in3, any3_false_iff]

theorem in3_unknown_iff :
    in3 cmp x slice = .unknown ↔ ¬ HasTrue cmp x slice ∧ HasUnknown cmp x slice := by
  simp [in3, any3_unknown_iff, HasTrue, HasUnknown]

theorem exists2_iff : exists2 cmp x slice = true ↔ HasTrue cmp x slice := by
  simp [exists2, List.any_eq_true, holds_iff, HasTrue]

theorem notExists_iff : notExists cmp x slice = true ↔ ¬ HasTrue cmp x slice := by
  simp [notExists, ← exists2_iff]

/-- `WHERE x NOT IN slice` keeps the row exactly when every comparison is FALSE. -/
theorem holds_notIn3_iff :
    holds (notIn3 cmp x slice) = true ↔ ∀ s ∈ slice, cmp x s = .isFalse := by
  rw [notIn3, holds_not3, in3_false_iff]

/-- Whatever `NOT IN` keeps, bare `NOT EXISTS` also keeps. -/
theorem notIn3_imp_notExists :
    holds (notIn3 cmp x slice) = true → notExists cmp x slice = true := by
  rw [holds_notIn3_iff, notExists_iff]
  intro allFalse ⟨s, mem, hT⟩
  rw [allFalse s mem] at hT
  cases hT

/-- The exact per-row criterion in WHERE. -/
theorem row_where_iff :
    holds (notIn3 cmp x slice) = notExists cmp x slice ↔ Shadowed cmp x slice := by
  rw [shadowed_iff]
  cases h : in3 cmp x slice
  · have hasTrue := (in3_true_iff cmp x slice).mp h
    have : notExists cmp x slice = false := by
      cases e : notExists cmp x slice
      · rfl
      · exact absurd hasTrue ((notExists_iff cmp x slice).mp e)
    simp [notIn3, h, not3, holds, this, hasTrue]
  · have allFalse := (in3_false_iff cmp x slice).mp h
    have noTrue : ¬ HasTrue cmp x slice := by
      intro ⟨s, mem, hT⟩
      rw [allFalse s mem] at hT
      cases hT
    have noUnknown : ¬ HasUnknown cmp x slice := by
      intro ⟨s, mem, unknown⟩
      rw [allFalse s mem] at unknown
      cases unknown
    simp [notIn3, h, not3, holds, (notExists_iff cmp x slice).mpr noTrue, noUnknown]
  · have ⟨noTrue, unknown⟩ := (in3_unknown_iff cmp x slice).mp h
    simp [notIn3, h, not3, holds, (notExists_iff cmp x slice).mpr noTrue, noTrue, unknown]

/-- The scalar values agree exactly under the same criterion. -/
theorem row_scalar_iff :
    notIn3 cmp x slice = ofBool (notExists cmp x slice) ↔ Shadowed cmp x slice := by
  rw [← row_where_iff]
  cases e : notExists cmp x slice
  · have hasTrue : HasTrue cmp x slice :=
      (exists2_iff cmp x slice).mp (by simpa [notExists] using e)
    have : notIn3 cmp x slice = .isFalse := by
      simp [notIn3, (in3_true_iff cmp x slice).mpr hasTrue, not3]
    simp [this, ofBool, holds]
  · cases h : notIn3 cmp x slice <;> simp [ofBool, holds]

/-- The repair: `(x NOT IN slice) IS NOT FALSE` has the scalar value of bare `NOT EXISTS`. -/
theorem repair_scalar :
    isNotFalse (notIn3 cmp x slice) = ofBool (notExists cmp x slice) := by
  cases h : in3 cmp x slice
  · have : notExists cmp x slice = false := by
      cases e : notExists cmp x slice
      · rfl
      · exact absurd ((in3_true_iff cmp x slice).mp h) ((notExists_iff cmp x slice).mp e)
    simp [notIn3, h, not3, isNotFalse, ofBool, this]
  · have : notExists cmp x slice = true := by
      rw [notExists_iff]
      intro ⟨s, mem, hT⟩
      rw [(in3_false_iff cmp x slice).mp h s mem] at hT
      cases hT
    simp [notIn3, h, not3, isNotFalse, ofBool, this]
  · have : notExists cmp x slice = true :=
      (notExists_iff cmp x slice).mpr ((in3_unknown_iff cmp x slice).mp h).1
    simp [notIn3, h, not3, isNotFalse, ofBool, this]

/-- Equal scalar values may replace each other under any surrounding expression. -/
theorem scalar_context_sound {a b : Truth} (same : a = b) (context : Truth → Truth) :
    holds (context a) = holds (context b) := by
  rw [same]

/-- Any context may replace bare `NOT EXISTS` with `(NOT IN) IS NOT FALSE`. -/
theorem repair_any_context (context : Truth → Truth) :
    holds (context (isNotFalse (notIn3 cmp x slice))) =
    holds (context (ofBool (notExists cmp x slice))) :=
  scalar_context_sound (repair_scalar cmp x slice) context

/-- Under a surrounding `NOT`, the WHERE results always agree: this is `IN` against `EXISTS`. -/
theorem negated_where_agree :
    holds (not3 (notIn3 cmp x slice)) = holds (not3 (ofBool (notExists cmp x slice))) := by
  cases h : in3 cmp x slice
  · have : notExists cmp x slice = false := by
      cases e : notExists cmp x slice
      · rfl
      · exact absurd ((in3_true_iff cmp x slice).mp h) ((notExists_iff cmp x slice).mp e)
    simp [notIn3, h, not3, ofBool, this, holds]
  · have : notExists cmp x slice = true := by
      rw [notExists_iff]
      intro ⟨s, mem, hT⟩
      rw [(in3_false_iff cmp x slice).mp h s mem] at hT
      cases hT
    simp [notIn3, h, not3, ofBool, this, holds]
  · have : notExists cmp x slice = true :=
      (notExists_iff cmp x slice).mpr ((in3_unknown_iff cmp x slice).mp h).1
    simp [notIn3, h, not3, ofBool, this, holds]

/-- An empty slice: `NOT IN` is TRUE for every `x`, including an all-NULL `x`. Both keep the row. -/
theorem empty_slice :
    notIn3 cmp x [] = .isTrue ∧ notExists cmp x [] = true ∧ Shadowed cmp x [] := by
  refine ⟨rfl, rfl, ?_⟩
  intro s mem
  cases mem

/-- A slice with no UNKNOWN comparison is trivially shadowed. -/
theorem no_unknown_shadowed (noUnknown : ∀ s ∈ slice, cmp x s ≠ .unknown) :
    Shadowed cmp x slice := fun s mem unknown => absurd unknown (noUnknown s mem)

/-- If no comparison can be TRUE, the criterion is that every comparison is FALSE. -/
theorem shadowed_without_true (noTrue : ∀ s ∈ slice, cmp x s ≠ .isTrue) :
    Shadowed cmp x slice ↔ ∀ s ∈ slice, cmp x s = .isFalse := by
  constructor
  · intro shadowed s mem
    cases h : cmp x s
    · exact absurd h (noTrue s mem)
    · rfl
    · have ⟨t, tMem, hT⟩ := shadowed s mem h
      exact absurd hT (noTrue t tMem)
  · intro allFalse s mem unknown
    rw [allFalse s mem] at unknown
    cases unknown

/-- The criterion depends only on the slice as a bag. -/
theorem shadowed_perm {slice' : List β} (perm : slice.Perm slice') :
    Shadowed cmp x slice ↔ Shadowed cmp x slice' := by
  constructor
  · intro shadowed s mem unknown
    have ⟨t, tMem, hT⟩ := shadowed s (perm.mem_iff.mpr mem) unknown
    exact ⟨t, perm.mem_iff.mp tMem, hT⟩
  · intro shadowed s mem unknown
    have ⟨t, tMem, hT⟩ := shadowed s (perm.mem_iff.mp mem) unknown
    exact ⟨t, perm.mem_iff.mpr tMem, hT⟩

end Row

/-! ### Preserving the original NOT IN in WHERE -/

section NullAware

variable {α β : Type} (cmp : α → β → Truth) (x : α) (slice : List β)

/-- Reject the outer row if a comparison in its slice is TRUE or UNKNOWN. -/
def naNotExists : Bool := notExists (fun o r => isNotFalse (cmp o r)) x slice

theorem where_null_aware : holds (notIn3 cmp x slice) = naNotExists cmp x slice := by
  have key : holds (notIn3 cmp x slice) = true ↔ naNotExists cmp x slice = true := by
    rw [holds_notIn3_iff]
    simp only [naNotExists, notExists, exists2, Bool.not_eq_true', List.any_eq_false]
    constructor
    · intro h s mem; rw [h s mem]; decide
    · intro h s mem
      have := h s mem
      cases e : cmp x s <;> simp_all [isNotFalse, holds]
  cases h1 : holds (notIn3 cmp x slice) <;> cases h2 : naNotExists cmp x slice <;> simp_all

/-- `(NOT IN) IS TRUE` and null-aware `NOT EXISTS` agree even as scalar values. -/
theorem is_true_null_aware :
    (if notIn3 cmp x slice = .isTrue then Truth.isTrue else .isFalse) =
      ofBool (naNotExists cmp x slice) := by
  rw [← where_null_aware]
  cases notIn3 cmp x slice <;> rfl

end NullAware

/-! ### Correlated slices and WHERE bags -/

section Correlated

variable {ο ι : Type} (corr : ο → ι → Truth) (cmp : ο → ι → Truth)

/-- The inner rows whose correlation predicate is TRUE for outer row `o`. -/
def slice (inner : List ι) (o : ο) : List ι := inner.filter fun r => holds (corr o r)

/-- `SELECT o FROM outer WHERE o NOT IN (SELECT r FROM inner WHERE corr)`. -/
def notInWhere (outer : List ο) (inner : List ι) : List ο :=
  outer.filter fun o => holds (notIn3 cmp o (slice corr inner o))

/-- `SELECT o FROM outer WHERE NOT EXISTS (SELECT 1 FROM inner WHERE corr AND cmp)`. -/
def notExistsWhere (outer : List ο) (inner : List ι) : List ο :=
  outer.filter fun o => !(inner.any fun r => holds (and3 (corr o r) (cmp o r)))

/-- `SELECT o FROM outer WHERE (o NOT IN (...)) IS NOT FALSE`. -/
def repairedWhere (outer : List ο) (inner : List ι) : List ο :=
  outer.filter fun o => holds (isNotFalse (notIn3 cmp o (slice corr inner o)))

/-- Bare `NOT EXISTS` over the whole inner table is `NOT EXISTS` over the correlated slice. -/
theorem notExists_slice (inner : List ι) (o : ο) :
    (!(inner.any fun r => holds (and3 (corr o r) (cmp o r)))) =
    notExists cmp o (slice corr inner o) := by
  unfold notExists exists2 slice
  induction inner with
  | nil => rfl
  | cons r rest ih =>
    rw [List.filter_cons, List.any_cons, holds_and3]
    cases hc : holds (corr o r) <;> simp [ih]

theorem filter_length_le {α : Type} {p q : α → Bool} (l : List α)
    (imp : ∀ a ∈ l, p a = true → q a = true) :
    (l.filter p).length ≤ (l.filter q).length := by
  induction l with
  | nil => simp
  | cons a rest ih =>
    have tail := ih fun b mem => imp b (List.mem_cons_of_mem a mem)
    have head := imp a List.mem_cons_self
    rw [List.filter_cons, List.filter_cons]
    cases hp : p a <;> cases hq : q a <;> simp_all <;> omega

/-- Filters of one list by `p → q` have equal length exactly when `p` and `q` agree on it. -/
theorem filter_length_eq_iff {α : Type} {p q : α → Bool} (l : List α)
    (imp : ∀ a ∈ l, p a = true → q a = true) :
    (l.filter p).length = (l.filter q).length ↔ ∀ a ∈ l, p a = q a := by
  constructor
  · induction l with
    | nil => simp
    | cons a rest ih =>
      intro lengths
      have tailImp := fun b mem => imp b (List.mem_cons_of_mem a mem)
      have le := filter_length_le rest tailImp
      have head := imp a List.mem_cons_self
      rw [List.filter_cons, List.filter_cons] at lengths
      cases hp : p a <;> cases hq : q a
      · have := ih tailImp (by simpa [hp, hq] using lengths)
        intro b mem
        rcases List.mem_cons.mp mem with rfl | mem
        · rw [hp, hq]
        · exact this b mem
      · simp [hp, hq] at lengths
        omega
      · simp_all
      · have := ih tailImp (by simpa [hp, hq] using lengths)
        intro b mem
        rcases List.mem_cons.mp mem with rfl | mem
        · rw [hp, hq]
        · exact this b mem
  · intro same
    rw [List.filter_congr same]

variable (outer : List ο) (inner : List ι)

/-- Exact pointwise form. -/
def Criterion : Prop := ∀ o ∈ outer, Shadowed cmp o (slice corr inner o)

instance [DecidableEq ι] : Decidable (Criterion corr cmp outer inner) := by
  unfold Criterion; infer_instance

theorem where_pointwise_iff :
    (∀ o ∈ outer, holds (notIn3 cmp o (slice corr inner o)) =
      !(inner.any fun r => holds (and3 (corr o r) (cmp o r)))) ↔
    Criterion corr cmp outer inner := by
  simp only [notExists_slice]
  exact ⟨fun h o mem => (row_where_iff cmp o _).mp (h o mem),
    fun h o mem => (row_where_iff cmp o _).mpr (h o mem)⟩

/-- `NOT IN` keeps a sub-bag of what bare `NOT EXISTS` keeps, in order. -/
theorem where_sublist : (notInWhere corr cmp outer inner).Sublist (notExistsWhere corr cmp outer inner) := by
  unfold notInWhere notExistsWhere
  induction outer with
  | nil => exact List.Sublist.slnil
  | cons o rest ih =>
    rw [List.filter_cons, List.filter_cons]
    have imp := notIn3_imp_notExists cmp o (slice corr inner o)
    rw [← notExists_slice] at imp
    cases hp : holds (notIn3 cmp o (slice corr inner o)) <;>
      cases hq : (!(inner.any fun r => holds (and3 (corr o r) (cmp o r))))
    · simpa using ih
    · simpa using ih.cons o
    · simp_all
    · simpa using ih.cons₂ o

/-- **Exact WHERE bag criterion** (list form): the two filters are equal iff every UNKNOWN
comparison in each outer row's slice is shadowed by a TRUE in that same slice. -/
theorem where_bag_iff :
    notInWhere corr cmp outer inner = notExistsWhere corr cmp outer inner ↔
    Criterion corr cmp outer inner := by
  have imp : ∀ o ∈ outer, holds (notIn3 cmp o (slice corr inner o)) = true →
      (!(inner.any fun r => holds (and3 (corr o r) (cmp o r)))) = true := by
    intro o _ keep
    rw [notExists_slice]
    exact notIn3_imp_notExists cmp o _ keep
  rw [← where_pointwise_iff, ← filter_length_eq_iff outer imp]
  constructor
  · intro same
    exact congrArg List.length same
  · intro lengths
    exact List.filter_congr ((filter_length_eq_iff outer imp).mp lengths)

/-- **Exact WHERE bag criterion** (bag form, with multiplicities and any order). -/
theorem where_perm_iff :
    (notInWhere corr cmp outer inner).Perm (notExistsWhere corr cmp outer inner) ↔
    Criterion corr cmp outer inner := by
  constructor
  · intro perm
    have imp : ∀ o ∈ outer, holds (notIn3 cmp o (slice corr inner o)) = true →
        (!(inner.any fun r => holds (and3 (corr o r) (cmp o r)))) = true := by
      intro o _ keep
      rw [notExists_slice]
      exact notIn3_imp_notExists cmp o _ keep
    rw [← where_pointwise_iff, ← filter_length_eq_iff outer imp]
    exact perm.length_eq
  · intro criterion
    rw [(where_bag_iff corr cmp outer inner).mpr criterion]

/-- Preserve the original WHERE bag by testing `corr AND (cmp IS NOT FALSE)` inside
`NOT EXISTS`. UNKNOWN correlation still excludes the inner row from the slice. -/
theorem where_null_aware_corr :
    notInWhere corr cmp outer inner =
      notExistsWhere corr (fun o r => isNotFalse (cmp o r)) outer inner := by
  unfold notInWhere notExistsWhere
  apply List.filter_congr
  intro o _
  rw [where_null_aware]
  exact (notExists_slice corr (fun o r => isNotFalse (cmp o r)) inner o).symm

/-- The `IS NOT FALSE` repair equals bare `NOT EXISTS` with no premise. -/
theorem repaired_where : repairedWhere corr cmp outer inner = notExistsWhere corr cmp outer inner := by
  unfold repairedWhere notExistsWhere
  apply List.filter_congr
  intro o _
  rw [repair_scalar, notExists_slice]
  cases notExists cmp o (slice corr inner o) <;> rfl

/-- An outer row whose correlation predicate is TRUE for no inner row has an empty slice:
both sides keep it, whatever its compared columns hold. -/
theorem empty_slice_keeps (o : ο) (none_corr : slice corr inner o = []) :
    holds (notIn3 cmp o (slice corr inner o)) = true ∧
    (!(inner.any fun r => holds (and3 (corr o r) (cmp o r)))) = true := by
  rw [notExists_slice, none_corr]
  exact ⟨rfl, rfl⟩

end Correlated

/-! ### Composite row comparison -/

/-- ANSI-style row equality: a Kleene AND of field equalities. Arity mismatch is
modelled as FALSE; SQL rejects it before evaluation, so theorems that need it
assume equal arity. -/
def rowEq3 : List Key → List Key → Truth
  | [], [] => .isTrue
  | a :: as, b :: bs => and3 (eq3 a b) (rowEq3 as bs)
  | _, _ => .isFalse

theorem and3_true_iff (p q : Truth) : and3 p q = .isTrue ↔ p = .isTrue ∧ q = .isTrue := by
  cases p <;> cases q <;> simp [and3]

theorem and3_false_iff (p q : Truth) : and3 p q = .isFalse ↔ p = .isFalse ∨ q = .isFalse := by
  cases p <;> cases q <;> simp [and3]

/-- A composite comparison is TRUE iff the rows are identical and contain no NULL field. -/
theorem rowEq3_true_iff (xs ys : List Key) : rowEq3 xs ys = .isTrue ↔ xs = ys ∧ none ∉ xs := by
  induction xs generalizing ys with
  | nil => cases ys <;> simp [rowEq3]
  | cons a as ih =>
    cases ys with
    | nil => simp [rowEq3]
    | cons b bs =>
      rw [rowEq3, and3_true_iff, ih, eq3_true_iff]
      cases a <;> cases b <;> simp [sqlEq, and_assoc]

/-- With equal arity, a composite comparison is FALSE iff some field pair is definitely unequal. -/
theorem rowEq3_false_iff (xs ys : List Key) (arity : xs.length = ys.length) :
    rowEq3 xs ys = .isFalse ↔ ∃ p ∈ xs.zip ys, eq3 p.1 p.2 = .isFalse := by
  induction xs generalizing ys with
  | nil => cases ys <;> simp_all [rowEq3]
  | cons a as ih =>
    cases ys with
    | nil => simp at arity
    | cons b bs =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at arity
      rw [rowEq3, and3_false_iff, ih bs arity]
      simp

/-- A NULL field on the outer side means the comparison is never TRUE. -/
theorem rowEq3_null_left_not_true (xs ys : List Key) (null : none ∈ xs) : rowEq3 xs ys ≠ .isTrue := by
  rw [Ne, rowEq3_true_iff]
  exact fun ⟨_, noNull⟩ => noNull null

/-- A NULL field on the inner side means the comparison is never TRUE. -/
theorem rowEq3_null_right_not_true (xs ys : List Key) (null : none ∈ ys) : rowEq3 xs ys ≠ .isTrue := by
  rw [Ne, rowEq3_true_iff]
  exact fun ⟨same, noNull⟩ => noNull (same ▸ null)

/-- An all-NULL outer composite of positive arity compares UNKNOWN with every same-arity row. -/
theorem rowEq3_all_null (n : Nat) (ys : List Key) (arity : ys.length = n + 1) :
    rowEq3 (List.replicate (n + 1) none) ys = .unknown := by
  induction n generalizing ys with
  | zero =>
    match ys, arity with
    | [b], _ => cases b <;> rfl
  | succ n ih =>
    match ys, arity with
    | b :: bs, arity =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at arity
      show and3 (eq3 none b) (rowEq3 (List.replicate (n + 1) none) bs) = .unknown
      rw [eq3_null_left, ih bs arity]
      rfl

/-- An outer composite with a NULL field is kept by `NOT IN` exactly when bare `NOT EXISTS`
keeps it and every slice row differs from it in some definite field. -/
theorem null_field_criterion (xs : List Key) (slice : List (List Key)) (null : none ∈ xs) :
    Shadowed rowEq3 xs slice ↔ ∀ ys ∈ slice, rowEq3 xs ys = .isFalse :=
  shadowed_without_true rowEq3 xs slice fun ys _ => rowEq3_null_left_not_true xs ys null

/-- An all-NULL outer composite agrees only when its slice is empty. -/
theorem all_null_criterion (n : Nat) (slice : List (List Key))
    (arity : ∀ ys ∈ slice, ys.length = n + 1) :
    Shadowed rowEq3 (List.replicate (n + 1) none) slice ↔ slice = [] := by
  rw [null_field_criterion _ _ (by simp)]
  constructor
  · intro allFalse
    cases slice with
    | nil => rfl
    | cons ys rest =>
      have := allFalse ys List.mem_cons_self
      rw [rowEq3_all_null n ys (arity ys List.mem_cons_self)] at this
      cases this
  · intro empty ys mem
    rw [empty] at mem
    cases mem

/-! ### Masking examples (two-field composites) -/

/-- UNKNOWN `(NULL,1)` is shadowed by TRUE `(1,1)` in the same slice: both drop the row. -/
theorem mask_shadowed : Shadowed rowEq3 [some 1, some 1] [[none, some 1], [some 1, some 1]] ∧
    holds (notIn3 rowEq3 [some 1, some 1] [[none, some 1], [some 1, some 1]]) = false ∧
    notExists rowEq3 [some 1, some 1] [[none, some 1], [some 1, some 1]] = false := by
  decide

/-- A NULL outer field is masked by a definite mismatch in another field: both keep the row. -/
theorem mask_false_field : rowEq3 [none, some 1] [some 2, some 2] = .isFalse ∧
    Shadowed rowEq3 [none, some 1] [[some 2, some 2]] ∧
    holds (notIn3 rowEq3 [none, some 1] [[some 2, some 2]]) = true := by
  decide

/-- Unmasked NULL outer field: `NOT IN` drops, bare `NOT EXISTS` keeps. -/
theorem unmasked_null_field : rowEq3 [none, some 1] [some 2, some 1] = .unknown ∧
    ¬ Shadowed rowEq3 [none, some 1] [[some 2, some 1]] ∧
    holds (notIn3 rowEq3 [none, some 1] [[some 2, some 1]]) = false ∧
    notExists rowEq3 [none, some 1] [[some 2, some 1]] = true := by
  decide

/-- Inner-side NULL: `(1,NULL)` alone disagrees; adding `(1,1)` shadows it. -/
theorem inner_null_field : ¬ Shadowed rowEq3 [some 1, some 1] [[some 1, none]] ∧
    Shadowed rowEq3 [some 1, some 1] [[some 1, none], [some 1, some 1]] := by
  decide

/-- Shadowing may come before or after the UNKNOWN: the slice is a bag. -/
theorem shadow_order_free : Shadowed rowEq3 [some 1, some 1] [[some 1, some 1], [none, none]] ∧
    Shadowed rowEq3 [some 1, some 1] [[none, none], [some 1, some 1]] := by
  decide

/-- All-NULL outer composite: empty slice agrees, any non-empty slice disagrees. -/
theorem all_null_examples : Shadowed rowEq3 [none, none] [] ∧
    ¬ Shadowed rowEq3 [none, none] [[some 1, some 2]] := by
  decide

/-! ### Correlated examples -/

/-- Outer and inner rows: a nullable correlation key and a two-field composite. -/
abbrev Row := Key × List Key

def corrOn (o : Row) (r : Row) : Truth := eq3 o.1 r.1

def cmpOn (o : Row) (r : Row) : Truth := rowEq3 o.2 r.2

/-- A TRUE match in a different slice does not shadow. Inner row `(1,(1,1))` would shadow
outer row `(2,(1,1))` if the subquery were uncorrelated, but it lies in slice 1, not slice 2. -/
theorem other_slice_does_not_shadow :
    let outer : List Row := [(some 1, [some 1, some 1]), (some 2, [some 1, some 1])]
    let inner : List Row := [(some 1, [some 1, some 1]), (some 2, [none, some 1])]
    (∀ o ∈ outer, Shadowed cmpOn o inner) ∧
    ¬ Criterion corrOn cmpOn outer inner ∧
    notInWhere corrOn cmpOn outer inner = [] ∧
    notExistsWhere corrOn cmpOn outer inner = [(some 2, [some 1, some 1])] ∧
    repairedWhere corrOn cmpOn outer inner = [(some 2, [some 1, some 1])] := by
  decide

/-- A NULL correlation key gives an empty slice, so even an all-NULL composite is kept by both. -/
theorem null_correlation_keeps :
    let outer : List Row := [(none, [none, none])]
    let inner : List Row := [(none, [none, none]), (some 1, [some 1, some 1])]
    Criterion corrOn cmpOn outer inner ∧
    notInWhere corrOn cmpOn outer inner = outer ∧
    notExistsWhere corrOn cmpOn outer inner = outer := by
  decide

/-- Duplicates count: the criterion is per outer row and keeps multiplicities. -/
theorem duplicate_outer_rows :
    let outer : List Row := [(some 1, [none, some 1]), (some 1, [none, some 1]), (some 1, [some 3, some 3])]
    let inner : List Row := [(some 1, [some 2, some 1])]
    notInWhere corrOn cmpOn outer inner = [(some 1, [some 3, some 3])] ∧
    notExistsWhere corrOn cmpOn outer inner = outer := by
  decide

/-! ### Scalar and WHERE boundary -/

/-- In a row where the criterion fails, the WHERE results under a surrounding `NOT` still
agree, but the scalar values differ (UNKNOWN against TRUE). A projection such as
`SELECT o NOT IN (...)`, or any context that distinguishes UNKNOWN from TRUE, sees the gap;
`(NOT IN) IS NOT FALSE` reproduces bare `NOT EXISTS` here. -/
theorem scalar_where_boundary :
    let x : List Key := [none, some 1]
    let slice : List (List Key) := [[some 2, some 1]]
    holds (not3 (notIn3 rowEq3 x slice)) = holds (not3 (ofBool (notExists rowEq3 x slice))) ∧
    notIn3 rowEq3 x slice = .unknown ∧
    ofBool (notExists rowEq3 x slice) = .isTrue ∧
    isNotFalse (notIn3 rowEq3 x slice) = .isTrue := by
  decide

/-- WHERE agreement under one context does not license substitution in another:
the two values agree under `NOT` in WHERE, but not in WHERE itself. -/
theorem where_context_not_transferable :
    ∃ a b : Truth, holds (not3 a) = holds (not3 b) ∧ holds a ≠ holds b :=
  ⟨.unknown, .isTrue, by decide⟩

/-- The null-aware replacement agrees in WHERE but not as a scalar or under NOT. -/
theorem null_aware_not_scalar :
    let x : List Key := [some 1, some 1]
    let slice : List (List Key) := [[none, none]]
    notIn3 rowEq3 x slice = .unknown ∧
    ofBool (naNotExists rowEq3 x slice) = .isFalse ∧
    holds (not3 (notIn3 rowEq3 x slice)) = false ∧
    holds (not3 (ofBool (naNotExists rowEq3 x slice))) = true := by
  decide

/-! ### Negative controls -/

/-- A two-valued (`sqlEq`-style) model of `NOT IN` is literally bare `NOT EXISTS`, so it
cannot see the gap. -/
theorem two_valued_model_collapses {α β : Type} (cmp : α → β → Truth) (x : α) (slice : List β) :
    (!(slice.any fun s => holds (cmp x s))) = notExists cmp x slice := rfl

/-- Requiring no UNKNOWN in the slice is sufficient but not necessary. -/
theorem no_unknown_not_necessary :
    Shadowed rowEq3 [some 1, some 1] [[none, some 1], [some 1, some 1]] ∧
    ¬ ∀ s ∈ [[none, some 1], [some 1, some 1]], rowEq3 [some 1, some 1] s ≠ .unknown := by
  decide

#print axioms any3_perm
#print axioms filter_length_eq_iff
#print axioms row_where_iff
#print axioms row_scalar_iff
#print axioms repair_scalar
#print axioms repair_any_context
#print axioms negated_where_agree
#print axioms empty_slice
#print axioms shadowed_without_true
#print axioms shadowed_perm
#print axioms notExists_slice
#print axioms where_sublist
#print axioms where_bag_iff
#print axioms where_perm_iff
#print axioms repaired_where
#print axioms where_null_aware
#print axioms where_null_aware_corr
#print axioms is_true_null_aware
#print axioms null_aware_not_scalar
#print axioms empty_slice_keeps
#print axioms rowEq3_true_iff
#print axioms rowEq3_false_iff
#print axioms rowEq3_all_null
#print axioms null_field_criterion
#print axioms all_null_criterion
#print axioms mask_shadowed
#print axioms mask_false_field
#print axioms unmasked_null_field
#print axioms inner_null_field
#print axioms shadow_order_free
#print axioms all_null_examples
#print axioms other_slice_does_not_shadow
#print axioms null_correlation_keeps
#print axioms duplicate_outer_rows
#print axioms scalar_where_boundary
#print axioms where_context_not_transferable
#print axioms no_unknown_not_necessary
#print axioms two_valued_model_collapses

end JoinTrial.NullableAnti
