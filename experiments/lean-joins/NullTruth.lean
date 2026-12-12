import Join

namespace JoinTrial.NullTruth

open JoinTrial

/-- SQL three-valued truth. -/
inductive Truth where
  | isTrue
  | isFalse
  | unknown
  deriving DecidableEq, Repr

def and3 : Truth → Truth → Truth
  | .isFalse, _ => .isFalse
  | _, .isFalse => .isFalse
  | .isTrue, q => q
  | p, .isTrue => p
  | .unknown, .unknown => .unknown

def or3 : Truth → Truth → Truth
  | .isTrue, _ => .isTrue
  | _, .isTrue => .isTrue
  | .isFalse, q => q
  | p, .isFalse => p
  | .unknown, .unknown => .unknown

def not3 : Truth → Truth
  | .isTrue => .isFalse
  | .isFalse => .isTrue
  | .unknown => .unknown

/-- WHERE (and ON) keep a row exactly when the predicate is TRUE; FALSE and UNKNOWN both drop it. -/
def holds : Truth → Bool
  | .isTrue => true
  | _ => false

/-- Three-valued equality over nullable keys: any NULL operand gives UNKNOWN. -/
def eq3 : Key → Key → Truth
  | some a, some b => if a = b then .isTrue else .isFalse
  | _, _ => .unknown

/-! ### Equality: TRUE is exactly `sqlEq` -/

theorem eq3_true_iff (a b : Key) : eq3 a b = .isTrue ↔ sqlEq a b = true := by
  cases a <;> cases b <;> simp [eq3, sqlEq]

theorem holds_eq3 (a b : Key) : holds (eq3 a b) = sqlEq a b := by
  cases a with
  | none => rfl
  | some x =>
    cases b with
    | none => rfl
    | some y =>
      show holds (if x = y then Truth.isTrue else Truth.isFalse) = (x == y)
      cases h : decide (x = y) with
      | true => simp [decide_eq_true_eq.mp h, holds]
      | false => simp [decide_eq_false_iff_not.mp h, holds]

theorem eq3_unknown_iff (a b : Key) : eq3 a b = .unknown ↔ a = none ∨ b = none := by
  cases a with
  | none => simp [eq3]
  | some x =>
    cases b with
    | none => simp [eq3]
    | some y => by_cases h : x = y <;> simp [eq3, h]

theorem eq3_false_iff (a b : Key) :
    eq3 a b = .isFalse ↔ ∃ x y : Nat, a = some x ∧ b = some y ∧ x ≠ y := by
  cases a <;> cases b <;> simp [eq3]

/-- `sqlEq` false splits into FALSE and UNKNOWN: it forgets which. -/
theorem sqlEq_false_iff (a b : Key) :
    sqlEq a b = false ↔ eq3 a b = .isFalse ∨ eq3 a b = .unknown := by
  rw [← holds_eq3]
  cases h : eq3 a b <;> simp [holds]

/-- NULL never equals anything, including NULL. -/
theorem eq3_null_left (b : Key) : eq3 none b = .unknown := by
  cases b <;> rfl

theorem eq3_null_right (a : Key) : eq3 a none = .unknown := by
  cases a <;> rfl

/-- `hits` is the parents whose equality with the child is TRUE. -/
theorem hits_eq_filter (child : Key) (parents : List Parent) :
    hits child parents = parents.filter fun parent => holds (eq3 child parent.key) := by
  unfold hits
  congr
  funext parent
  exact (holds_eq3 child parent.key).symm

/-! ### Connectives: Kleene logic -/

theorem and3_comm (p q : Truth) : and3 p q = and3 q p := by
  cases p <;> cases q <;> rfl

theorem or3_comm (p q : Truth) : or3 p q = or3 q p := by
  cases p <;> cases q <;> rfl

theorem and3_assoc (p q r : Truth) : and3 (and3 p q) r = and3 p (and3 q r) := by
  cases p <;> cases q <;> cases r <;> rfl

theorem or3_assoc (p q r : Truth) : or3 (or3 p q) r = or3 p (or3 q r) := by
  cases p <;> cases q <;> cases r <;> rfl

theorem not3_not3 (p : Truth) : not3 (not3 p) = p := by
  cases p <;> rfl

theorem deMorgan_and (p q : Truth) : not3 (and3 p q) = or3 (not3 p) (not3 q) := by
  cases p <;> cases q <;> rfl

theorem deMorgan_or (p q : Truth) : not3 (or3 p q) = and3 (not3 p) (not3 q) := by
  cases p <;> cases q <;> rfl

/-! ### WHERE conjunction -/

/-- A conjunction keeps a row exactly when both conjuncts are TRUE. -/
theorem holds_and3 (p q : Truth) : holds (and3 p q) = (holds p && holds q) := by
  cases p <;> cases q <;> rfl

theorem holds_or3 (p q : Truth) : holds (or3 p q) = (holds p || holds q) := by
  cases p <;> cases q <;> rfl

/-- A negation keeps a row exactly when the argument is FALSE, not merely "not TRUE". -/
theorem holds_not3 (p : Truth) : holds (not3 p) = true ↔ p = .isFalse := by
  cases p <;> simp [holds, not3]

/-- `WHERE p AND q` filters the same bag as `WHERE p` followed by `WHERE q`. -/
theorem where_and {α : Type} (p q : α → Truth) (rows : List α) :
    rows.filter (fun row => holds (and3 (p row) (q row))) =
    (rows.filter fun row => holds (p row)).filter fun row => holds (q row) := by
  rw [List.filter_filter]
  apply List.filter_congr
  intro row _
  rw [holds_and3, Bool.and_comm]

/-- The order of WHERE conjuncts is irrelevant. -/
theorem where_and_comm {α : Type} (p q : α → Truth) (rows : List α) :
    rows.filter (fun row => holds (and3 (p row) (q row))) =
    rows.filter fun row => holds (and3 (q row) (p row)) := by
  apply List.filter_congr
  intro row _
  rw [and3_comm]

/-- An UNKNOWN conjunct drops the row even if the other conjunct is TRUE. -/
theorem and3_unknown_drops (p : Truth) : holds (and3 .unknown p) = false := by
  cases p <;> rfl

/-- FALSE absorbs in a conjunction; UNKNOWN does not. -/
theorem and3_false_absorbs (p : Truth) :
    and3 .isFalse p = .isFalse ∧ and3 p .isFalse = .isFalse := by
  cases p <;> exact ⟨rfl, rfl⟩

/-- A join condition `child.key = parent.key AND q` keeps exactly the `hits` that satisfy `q`. -/
theorem hits_and (child : Key) (parents : List Parent) (q : Parent → Truth) :
    parents.filter (fun parent => holds (and3 (eq3 child parent.key) (q parent))) =
    (hits child parents).filter fun parent => holds (q parent) := by
  rw [hits_eq_filter]
  exact where_and (fun parent => eq3 child parent.key) q parents

/-! ### Excluded middle fails -/

theorem unknown_witness :
    or3 (eq3 none (some 0)) (not3 (eq3 none (some 0))) = .unknown := rfl

theorem no_excluded_middle : ¬ ∀ a b : Key, or3 (eq3 a b) (not3 (eq3 a b)) = .isTrue := by
  intro h
  have := h none (some 0)
  cases this

theorem no_noncontradiction : ¬ ∀ a b : Key, and3 (eq3 a b) (not3 (eq3 a b)) = .isFalse := by
  intro h
  have := h none (some 0)
  cases this

theorem no_excluded_middle_pred : ¬ ∀ p : Truth, or3 p (not3 p) = .isTrue := by
  intro h
  have := h .unknown
  cases this

/-- Excluded middle for key equality holds exactly when neither key is NULL. -/
theorem excluded_middle_iff (a b : Key) :
    or3 (eq3 a b) (not3 (eq3 a b)) = .isTrue ↔ a ≠ none ∧ b ≠ none := by
  cases a with
  | none => simp [eq3_null_left, or3, not3]
  | some x =>
    cases b with
    | none => simp [eq3_null_right, or3, not3]
    | some y => by_cases h : x = y <;> simp [eq3, or3, not3, h]

/-- `WHERE x = y` and `WHERE NOT (x = y)` do not partition rows: a NULL-keyed row is in neither. -/
theorem where_not_partition :
    ¬ ∀ rows : List (Key × Key),
      (rows.filter fun row => holds (eq3 row.1 row.2)).length +
      (rows.filter fun row => holds (not3 (eq3 row.1 row.2))).length = rows.length := by
  intro h
  have := h [(none, some 0)]
  simp [eq3, holds, not3] at this

/-- A parent with a NULL key is matched by neither `=` nor `<>` against any child. -/
theorem null_parent_in_neither (child : Key) (parent : Parent) (isNull : parent.key = none) :
    holds (eq3 child parent.key) = false ∧ holds (not3 (eq3 child parent.key)) = false := by
  rw [isNull, eq3_null_right]
  exact ⟨rfl, rfl⟩

theorem null_child_in_neither (child : Key) (parent : Parent) (isNull : child = none) :
    holds (eq3 child parent.key) = false ∧ holds (not3 (eq3 child parent.key)) = false := by
  rw [isNull, eq3_null_left]
  exact ⟨rfl, rfl⟩

/-- The `=` hits and the `NOT (=)` rows need not cover `parents`: NULL-keyed parents fall in the gap. -/
theorem not_hits_complement_gap :
    ∃ (child : Key) (parents : List Parent),
      (hits child parents).length +
      (parents.filter fun parent => holds (not3 (eq3 child parent.key))).length < parents.length := by
  refine ⟨some 0, [⟨none, true⟩], ?_⟩
  decide

#print axioms eq3_true_iff
#print axioms holds_eq3
#print axioms eq3_unknown_iff
#print axioms eq3_false_iff
#print axioms sqlEq_false_iff
#print axioms hits_eq_filter
#print axioms holds_and3
#print axioms where_and
#print axioms where_and_comm
#print axioms hits_and
#print axioms no_excluded_middle
#print axioms no_noncontradiction
#print axioms no_excluded_middle_pred
#print axioms excluded_middle_iff
#print axioms where_not_partition
#print axioms not_hits_complement_gap

end JoinTrial.NullTruth
