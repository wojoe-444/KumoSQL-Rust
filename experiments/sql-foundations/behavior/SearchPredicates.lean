import OrderedComparison

/- Membership and range predicates after type unification, for successful
   evaluations unless a runtime failure is modeled explicitly. The nonempty
   IN list, one-column subquery and UNNEST all
   produce lists of equality outcomes. The latter two may be empty. -/
namespace SearchPredicates
open OrderedSQL JoinTrial.NullTruth

def any3 (xs : List Truth) : Truth := xs.foldr or3 .isFalse
def all3 (xs : List Truth) : Truth := xs.foldr and3 .isTrue

def search (unknown : Bool) : List Truth → Truth
  | [] => if unknown then .unknown else .isFalse
  | .isTrue :: _ => .isTrue
  | .isFalse :: xs => search unknown xs
  | .unknown :: xs => search true xs

theorem search_fold (xs : List Truth) (u : Bool) :
    search u xs = or3 (if u then .unknown else .isFalse) (any3 xs) := by
  induction xs generalizing u with
  | nil => cases u <;> rfl
  | cons x xs ih =>
    change search u (x :: xs) = or3 _ (or3 x (any3 xs))
    cases x <;> simp only [search, ih] <;> cases u <;> cases any3 xs <;> rfl

theorem hit (xs : List Truth) : any3 xs = .isTrue ↔ .isTrue ∈ xs := by
  induction xs with
  | nil => simp [any3]
  | cons x xs ih =>
    change or3 x (any3 xs) = .isTrue ↔ _
    rw [List.mem_cons, ← ih]
    cases x <;> cases any3 xs <;> simp [or3]

theorem miss (xs : List Truth) :
    any3 xs = .isFalse ↔ ∀ p ∈ xs, p = .isFalse := by
  induction xs with
  | nil => simp [any3]
  | cons x xs ih =>
    change or3 x (any3 xs) = .isFalse ↔ _
    rw [List.forall_mem_cons, ← ih]
    cases x <;> cases any3 xs <;> simp [or3]

def eq (x y : Cell) := sql .eq (classify x y)

def memberOf (x : Cell) (ys : List Cell) : Truth :=
  if ys.isEmpty then .isFalse else if x == .null then .unknown
  else search false (ys.map (eq x))

theorem member_fold (x : Cell) (ys : List Cell) :
    memberOf x ys = any3 (ys.map (eq x)) := by
  cases ys with
  | nil => rfl
  | cons y ys =>
    cases x with
    | null =>
      induction ys generalizing y with
      | nil => cases y <;> rfl
      | cons z zs ih =>
        change Truth.unknown = or3 (eq .null y) (any3 ((z :: zs).map (eq .null)))
        have h := ih z
        change Truth.unknown = any3 ((z :: zs).map (eq .null)) at h
        rw [← h]
        cases y <;> rfl
    | _ =>
      simp only [memberOf, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte, search_fold]
      have h (p : Truth) : or3 .isFalse p = p := by cases p <;> rfl
      simp [h]

theorem keep_in (x : Cell) (ys : List Cell) :
    holds (memberOf x ys) = true ↔ ∃ y ∈ ys, eq x y = .isTrue := by
  have h (p : Truth) : holds p = true ↔ p = .isTrue := by cases p <;> decide
  rw [h, member_fold, hit, List.mem_map]

theorem keep_not_in (x : Cell) (ys : List Cell) :
    holds (not3 (memberOf x ys)) = true ↔ ∀ y ∈ ys, eq x y = .isFalse := by
  have h (p : Truth) : holds (not3 p) = true ↔ p = .isFalse := by cases p <;> decide
  rw [h, member_fold, miss]
  simp

theorem null_blocks (x : Cell) {ys : List Cell} (h : Cell.null ∈ ys) :
    holds (not3 (memberOf x ys)) = false := by
  rw [← Bool.not_eq_true, keep_not_in]
  intro hk
  have := hk .null h
  cases x <;> contradiction

theorem de_morgan (xs : List Truth) :
    not3 (any3 xs) = all3 (xs.map not3) := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    change not3 (or3 x (any3 xs)) = and3 (not3 x) (all3 (xs.map not3))
    rw [← ih]
    cases x <;> cases any3 xs <;> rfl

def fields (unknown : Bool) : List Truth → Truth
  | [] => if unknown then .unknown else .isTrue
  | .isFalse :: _ => .isFalse
  | .isTrue :: xs => fields unknown xs
  | .unknown :: xs => fields true xs

theorem struct_equality (xs : List Truth) (u : Bool) :
    fields u xs = and3 (if u then .unknown else .isTrue) (all3 xs) := by
  induction xs generalizing u with
  | nil => cases u <;> rfl
  | cons x xs ih =>
    change fields u (x :: xs) = and3 _ (and3 x (all3 xs))
    cases x <;> simp only [fields, ih] <;> cases u <;> cases all3 xs <;> rfl

def between (x lo hi : Cell) :=
  and3 (sql .ge (classify x lo)) (sql .le (classify x hi))

theorem le_iff (a b : Cell) :
    sql .le (classify a b) = .isTrue ↔
      ∃ x y, a = .rank x ∧ b = .rank y ∧ x ≤ y := by
  cases a <;> cases b <;> simp [classify, sql, missing, truth]
  rename_i x y
  by_cases lt : x < y
  · simp [lt]; omega
  by_cases e : x = y <;> simp [lt, e] <;> omega

theorem bounds (x lo hi : Cell) :
    holds (between x lo hi) = true ↔
      ∃ a b c, x = .rank a ∧ lo = .rank b ∧ hi = .rank c ∧ b ≤ a ∧ a ≤ c := by
  have both (a b : Truth) : holds (and3 a b) = true ↔ a = .isTrue ∧ b = .isTrue := by
    cases a <;> cases b <;> decide
  have ge : sql .ge (classify x lo) = sql .le (classify lo x) := orient .le lo x
  rw [between, both, ge, le_iff, le_iff]
  cases x <;> cases lo <;> cases hi <;> simp

-- NOT BETWEEN is not in general a strict comparison on either side.
-- For a non-null NaN comparison the tested bound is false but its
-- strict opposite is also false. An independently true opposite can
-- still make the disjunction true.
def outside (a b : Pair) := or3 (sql .lt a) (sql .gt b)

theorem range_exception (a b : Pair) :
    not3 (and3 (sql .ge a) (sql .le b)) ≠ outside a b ↔
    (unordered a || unordered b) = true ∧ outside a b ≠ .isTrue := by
  cases a <;> cases b <;> decide

-- A nonempty literal list stops evaluating at a match. An array or
-- subquery materializes every item first. Here none is a runtime failure,
-- distinct from a successful SQL NULL. The left operand has succeeded.
def scanList (u : Bool) : List (Option Truth) → Option Truth
  | [] => some (if u then .unknown else .isFalse)
  | none :: _ => none
  | some .isTrue :: _ => some .isTrue
  | some .unknown :: rest => scanList true rest
  | some .isFalse :: rest => scanList u rest

theorem skip_tail (pre : List (Option Truth)) (u : Bool)
    (ok : none ∉ pre) (tail : List (Option Truth)) :
    scanList u (pre ++ some .isTrue :: tail) = some .isTrue := by
  induction pre generalizing u with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.mem_cons, not_or] at ok
    cases x with
    | none => exact False.elim (ok.1 rfl)
    | some p => cases p <;> simp [scanList, ih _ ok.2]

theorem fails_on_first (pre : List (Option Truth)) (u : Bool)
    (noHit : some .isTrue ∉ pre) (tail : List (Option Truth)) :
    scanList u (pre ++ none :: tail) = none := by
  induction pre generalizing u with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.mem_cons, not_or] at noHit
    cases x with
    | none => rfl
    | some p => cases p <;> cases u <;> simp_all [scanList]

theorem scan_success (xs : List Truth) (u : Bool) :
    scanList u (xs.map some) = some (search u xs) := by
  induction xs generalizing u with
  | nil => rfl
  | cons x xs ih => cases x <;> simp [scanList, search, ih]

def run (eager nullLeft : Bool) (xs : List (Option Truth)) : Option Truth :=
  if eager && xs.contains none then none
  else if xs.isEmpty then some .isFalse
  else if nullLeft then some .unknown else scanList false xs

theorem eager_failure (nullLeft : Bool) {xs : List (Option Truth)} (h : none ∈ xs) :
    run true nullLeft xs = none := by simp [run, h]

theorem null_shortcut (x : Option Truth) (xs : List (Option Truth)) :
    run false true (x :: xs) = some .unknown := rfl

def bit : Truth → Nat
  | .isTrue => 1
  | .isFalse => 0
  | .unknown => 2

def observed (x y z : Cell) : List Nat :=
  let m := memberOf x [y,z]
  let e := memberOf x []
  let b := between x y z
  let s := fields false [eq x y, eq y z]
  let t := fields false [eq x x, eq y x]
  let o := outside (classify x y) (classify x z)
  [m, not3 m, m, not3 m, m, not3 m, e, not3 e, e, not3 e,
   b, not3 b, o, s, not3 s, search false [s,t]].map bit

#print axioms skip_tail
#print axioms fails_on_first
#print axioms scan_success
#print axioms eager_failure
#print axioms null_shortcut
#print axioms range_exception
#print axioms search_fold
#print axioms hit
#print axioms miss
#print axioms member_fold
#print axioms keep_in
#print axioms keep_not_in
#print axioms null_blocks
#print axioms de_morgan
#print axioms struct_equality
#print axioms bounds
end SearchPredicates
