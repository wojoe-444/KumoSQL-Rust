import BqEquiv

/-!
# Controls: the specification is not vacuous

Each control is a concrete pair of closed queries whose relation the spec settles, checked by
computing the outcome sets (`outQ`, proved equal to the relational semantics) and types.
-/

namespace BqClosed.Controls
open BqClosed

def int (i : Int) : Expr := .lit (.int i)
def tt : Expr := .lit (.bool true)
def ff : Expr := .lit (.bool false)
def null : Expr := .lit .null
def maxInt : Int := 2 ^ 63 - 1
def minInt : Int := -(2 ^ 63)

/-- `SELECT e [AS a]` -/
def sel (e : Expr) (a : Option String := none) : Query := .select [.expr e a] .nil none
/-- `SELECT 1` -/
def one : Query := sel (int 1)
/-- `SELECT 1 AS a FROM (SELECT 1) WHERE c` -/
def keepIf (c : Expr) : Query := .select [.expr (int 1) (some "a")] (.cons one none .nil) (some c)

/-! ### Positive controls: the relation is inhabited -/

/-- `SELECT 1 + 1 AS a` ≡ `SELECT 2 AS a`, names compared. -/
theorem add_folds : EquivOk .exact (sel (.binary .add (int 1) (int 1)) (some "a")) (sel (int 2) (some "a")) := by
  refine ⟨by decide, fun h => ?_, fun h => ?_⟩
  · exact absurd ((evalQ_iff _).2.1 h) (by decide)
  · exact absurd ((evalQ_iff _).2.1 h) (by decide)

/-- Bags ignore order: `SELECT 1 UNION ALL SELECT 2` ≡ `SELECT 2 UNION ALL SELECT 1`. -/
theorem union_commutes : Equiv .exact (.unionAll one (sel (int 2))) (.unionAll (sel (int 2)) one) := by
  decide

/-- `NULL AND FALSE` is `FALSE` (three-valued logic). -/
theorem null_and_false : Equiv .exact (sel (.binary .and null ff)) (sel ff) := by decide

/-- `WHERE NULL` and `WHERE FALSE` both discard the row. -/
theorem where_null_false : Equiv .exact (keepIf null) (keepIf ff) := by decide

/-! ### NULL is not FALSE -/

/-- `NULL AND TRUE` is `NULL`, not `FALSE`. -/
theorem null_and_true : ¬ Equiv .ignore (sel (.binary .and null tt)) (sel ff) := by decide

theorem null_and_true_value : ∀ o, Eval [] (.binary .and null tt) o ↔ o = .ok .null := by
  have : outE [] (.binary .and null tt) = (some .null, false) := by decide
  intro o
  cases o with
  | ok v => rw [(eval_iff [] _).1 v, this]; simp [eq_comm]
  | err => rw [(eval_iff [] _).2, this]; simp

/-- In a `WHERE`, `NOT NULL` discards the row but `NOT FALSE` keeps it. A two-valued reading
of `NULL` as `FALSE` would make these equivalent. -/
theorem where_not_null : ¬ Equiv .ignore (keepIf (.unary .not null)) (keepIf (.unary .not ff)) := by
  decide

theorem where_not_null_rows :
    outQ (keepIf (.unary .not null)) = (some [], false) ∧
    outQ (keepIf (.unary .not ff)) = (some [[.int 1]], false) := by
  decide

/-! ### Overflow is an error, not a wrapped value -/

def overflow : Query := sel (.binary .add (int maxInt) (int 1))

theorem overflow_only_error : ∀ o, EvalQ overflow o ↔ o = .err := by
  intro o
  rw [evalQ_iff_in]
  have : outQ overflow = (none, true) := by decide
  cases o <;> simp [InOut, this]

/-- Two's-complement wrapping would give `-9223372036854775808`. -/
theorem overflow_not_wrapped : ¬ Equiv .ignore overflow (sel (int minInt)) := by decide

/-- Unary minus overflows too: `-(-9223372036854775808)`. -/
theorem neg_min_overflows : outQ (sel (.unary .neg (int minInt))) = (none, true) := by decide

/-! ### Evaluation order: a set of outcomes, not a function -/

/-- `SELECT FALSE AND (9223372036854775807 + 1 = 0)`: BigQuery may skip the right operand
(`FALSE`) or evaluate it (an error). -/
def skipped : Query := sel (.binary .and ff (.binary .eq (.binary .add (int maxInt) (int 1)) (int 0)))

theorem skipped_both : EvalQ skipped (.ok [[.bool false]]) ∧ EvalQ skipped .err := by
  rw [evalQ_iff_in, evalQ_iff_in]
  have : outQ skipped = (some [[.bool false]], true) := by decide
  simp [InOut, this]

/-- A left-to-right short-circuit model would make `skipped` equivalent to `SELECT FALSE`. -/
theorem skipped_not_false : ¬ Equiv .ignore skipped (sel ff) ∧ ¬ Determinate skipped := by
  refine ⟨by decide, fun h => ?_⟩
  exact (determinate_iff.1 h) (by decide)

/-- An item may be evaluated on a row `WHERE` discards, or folded as a constant with no row at
all: `SELECT 9223372036854775807 + 1 FROM (SELECT 1) WHERE FALSE` may fail or return no row. -/
theorem discarded_row_may_fail :
    outQ (.select [.expr (.binary .add (int maxInt) (int 1)) none] (.cons one none .nil) (some ff)) =
      (some [], true) := by
  decide

/-! ### Types are observed -/

/-- `SELECT NULL` has an `INT64` column, whatever its (ASCII) alias. -/
theorem select_null_int64 (a : Option String) (h : a.all asciiName = true) :
    typeQuery (sel null a) = some [.int64] := by
  cases a with
  | none => rfl
  | some n =>
    simp only [Option.all_some] at h
    simp [typeQuery, Query.typeSet, sel, selectShape, From.isNil, From.aliases, From.scope,
      whereOk, typeItems, h, typeExpr, null, litTy, STy.finalize]

/-- `SELECT NULL UNION ALL SELECT 'x' FROM (SELECT 1) WHERE FALSE`: the same rows, a `STRING`
column. -/
def nullString : Query :=
  .unionAll (sel null) (.select [.expr (.lit (.string "x")) none] (.cons one none .nil) (some ff))

theorem same_rows_different_types :
    outQ (sel null) = (some [[.null]], false) ∧ outQ nullString = (some [[.null]], false) ∧
    typeQuery nullString = some [.string] ∧ ¬ Equiv .ignore (sel null) nullString := by
  decide

/-- A wrong rule, "an untyped `NULL` column is `STRING`". -/
def wrongFinalize : STy → Ty
  | .null => .string
  | .typed t => t

def wrongTypes (q : Query) : Option (List Ty) := q.typeSet.map (·.map wrongFinalize)

/-- The wrong rule contradicts `select_null_int64` and would merge the pair above. -/
theorem wrong_rule_refuted :
    wrongTypes (sel null) ≠ typeQuery (sel null) ∧ wrongTypes (sel null) = wrongTypes nullString := by
  decide

/-! ### Static rules that reject -/

/-- A column of a derived table is typed: `SELECT * FROM (SELECT NULL AS a) UNION ALL SELECT 'x'`
is rejected (`INT64` and `STRING` have no supertype), and so is `SELECT NOT a FROM (SELECT NULL AS a)`. -/
theorem derived_null_is_int64 :
    typeQuery (.unionAll (.select [.star] (.cons (sel null (some "a")) none .nil) none)
      (sel (.lit (.string "x")))) = none ∧
    typeQuery (.select [.expr (.unary .not (.ref (.col "a"))) none] (.cons (sel null (some "a")) none .nil) none) = none ∧
    typeQuery (.select [.expr (.ref (.col "a")) none] (.cons (sel null (some "a")) none .nil) none) = some [.int64] := by
  decide

/-- An ambiguous reference is rejected: `SELECT x FROM (SELECT 1 AS x), (SELECT 2 AS X)`. -/
theorem ambiguous_rejected :
    typeQuery (.select [.expr (.ref (.col "x")) none]
      (.cons (sel (int 1) (some "x")) none (.cons (sel (int 2) (some "X")) none .nil)) none) = none := by
  decide

/-- An integer literal outside `INT64` is rejected, and `STRING` does not compare with `INT64`. -/
theorem literal_and_comparison_rejected :
    typeQuery (sel (int (2 ^ 63))) = none ∧
    typeQuery (sel (.binary .eq (int 1) (.lit (.string "1")))) = none := by
  decide

/-! ### Names and multiplicities -/

theorem names_observed :
    Equiv .ignore (sel (int 1) (some "a")) (sel (int 1) (some "b")) ∧
    ¬ Equiv .caseless (sel (int 1) (some "a")) (sel (int 1) (some "b")) ∧
    Equiv .caseless (sel (int 1) (some "A")) (sel (int 1) (some "a")) ∧
    ¬ Equiv .exact (sel (int 1) (some "A")) (sel (int 1) (some "a")) := by
  decide

/-- `SELECT 1 UNION ALL SELECT 1` is not `SELECT 1`: multiplicity is observed. -/
theorem multiplicity_observed : ¬ Equiv .exact (.unionAll one one) one := by decide

end BqClosed.Controls

#print axioms BqClosed.eval_iff
#print axioms BqClosed.evalQ_iff
#print axioms BqClosed.orderFree_unique
#print axioms BqClosed.evalQ_ok_unique
#print axioms BqClosed.eval_progress
#print axioms BqClosed.eval_preservation
#print axioms BqClosed.evalQ_progress
#print axioms BqClosed.evalQ_preservation
#print axioms BqClosed.resEq_equivalence
#print axioms BqClosed.bag_iff_multiplicity
#print axioms BqClosed.Equiv.trans
#print axioms BqClosed.equivB_iff
#print axioms BqClosed.Controls.where_not_null
#print axioms BqClosed.Controls.overflow_not_wrapped
#print axioms BqClosed.Controls.skipped_not_false
#print axioms BqClosed.Controls.wrong_rule_refuted
