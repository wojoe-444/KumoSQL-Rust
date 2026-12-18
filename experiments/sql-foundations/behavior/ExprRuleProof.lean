/- Expression rules of canonical.rs, one theorem group per audited rule
   (docs/prover-rule-audit.md, section 2.3): R-EXPR-01 (IF, IFNULL and
   simple CASE), R-EXPR-02 (COALESCE), R-EXPR-03 (BETWEEN and IN lists),
   R-EXPR-04 (push_not), R-EXPR-05 (norm_logic), R-EXPR-06 (norm_binary
   orientation and NULL comparisons), R-EXPR-07 (checked constant folding),
   R-EXPR-09 (reassociate_offsets), R-EXPR-10 (drop_implied_not_null) and
   R-EXPR-12 (COUNT to COUNT(*)).

   Each rewrite is stated under the conditions Rust checks before applying
   it, and a negative control shows what a dropped condition changes. Values
   are integers, NULL is `none`, and a predicate has a three-valued truth
   value. An expression is evaluated once per row, so two equal expressions
   have equal values (R-GATE-04 blocks volatile calls). Evaluation errors are
   outside the model except where a rule checks `cannot_fail` or overflow
   (X-01 is the recorded errors premise). -/
namespace ExprRules

/-! ## Three-valued logic -/

inductive Truth where
  | tt | ff | unk
  deriving DecidableEq, Repr

open Truth

def and3 : Truth → Truth → Truth
  | ff, _ => ff
  | _, ff => ff
  | tt, tt => tt
  | _, _ => unk

def or3 : Truth → Truth → Truth
  | tt, _ => tt
  | _, tt => tt
  | ff, ff => ff
  | _, _ => unk

def not3 : Truth → Truth
  | tt => ff
  | ff => tt
  | unk => unk

def ofBool (b : Bool) : Truth := if b then tt else ff

/-- A WHERE, ON, HAVING or QUALIFY keeps a row only when its predicate is TRUE. -/
def holds (t : Truth) : Bool := t == tt

def andAll : List Truth → Truth
  | [] => tt
  | t :: ts => and3 t (andAll ts)

def orAll : List Truth → Truth
  | [] => ff
  | t :: ts => or3 t (orAll ts)

theorem andAll_eq (ts : List Truth) :
    andAll ts = if ff ∈ ts then ff else if unk ∈ ts then unk else tt := by
  induction ts with
  | nil => simp [andAll]
  | cons t ts ih =>
    rw [andAll, ih]
    by_cases h1 : ff ∈ ts <;> by_cases h2 : unk ∈ ts <;> cases t <;> simp [and3, h1, h2]

theorem orAll_eq (ts : List Truth) :
    orAll ts = if tt ∈ ts then tt else if unk ∈ ts then unk else ff := by
  induction ts with
  | nil => simp [orAll]
  | cons t ts ih =>
    rw [orAll, ih]
    by_cases h1 : tt ∈ ts <;> by_cases h2 : unk ∈ ts <;> cases t <;> simp [or3, h1, h2]

/-! ## R-EXPR-05: norm_logic

   Rust flattens nested AND (OR) operands, drops TRUE (FALSE) literals,
   returns a FALSE (TRUE) literal outright, removes repeated operands and
   sorts the rest. The value of a conjunction depends only on which values
   other than TRUE occur among its operands, so every one of these steps
   keeps it. -/

/-- Flattening: a nested conjunction is the conjunction of all operands. -/
theorem andAll_append (xs ys : List Truth) :
    andAll (xs ++ ys) = and3 (andAll xs) (andAll ys) := by
  induction xs with
  | nil => rw [List.nil_append, andAll]; cases andAll ys <;> rfl
  | cons x xs ih =>
    rw [List.cons_append, andAll, andAll, ih]
    generalize andAll xs = a
    generalize andAll ys = b
    cases x <;> cases a <;> cases b <;> rfl

theorem orAll_append (xs ys : List Truth) :
    orAll (xs ++ ys) = or3 (orAll xs) (orAll ys) := by
  induction xs with
  | nil => rw [List.nil_append, orAll]; cases orAll ys <;> rfl
  | cons x xs ih =>
    rw [List.cons_append, orAll, orAll, ih]
    generalize orAll xs = a
    generalize orAll ys = b
    cases x <;> cases a <;> cases b <;> rfl

/-- Sorting, deduplicating and dropping TRUE operands: any two operand lists
    with the same non-TRUE values give the same conjunction. -/
theorem andAll_congr {xs ys : List Truth} (h : ∀ t, t ≠ tt → (t ∈ xs ↔ t ∈ ys)) :
    andAll xs = andAll ys := by
  simp only [andAll_eq, h ff (by decide), h unk (by decide)]

theorem orAll_congr {xs ys : List Truth} (h : ∀ t, t ≠ ff → (t ∈ xs ↔ t ∈ ys)) :
    orAll xs = orAll ys := by
  simp only [orAll_eq, h tt (by decide), h unk (by decide)]

/-- A FALSE operand decides a conjunction, a TRUE one a disjunction. -/
theorem andAll_false {ts : List Truth} (h : ff ∈ ts) : andAll ts = ff := by
  simp [andAll_eq, h]

theorem orAll_true {ts : List Truth} (h : tt ∈ ts) : orAll ts = tt := by
  simp [orAll_eq, h]

/-- norm_logic on operand expressions: the kept list `out` has the operands'
    expressions up to order and repetition, without TRUE literals. -/
theorem norm_and {E : Type} (ev : E → Truth) {es out : List E}
    (same : ∀ e, ev e ≠ tt → (e ∈ out ↔ e ∈ es)) :
    andAll (out.map ev) = andAll (es.map ev) := by
  apply andAll_congr
  intro t ht
  simp only [List.mem_map]
  constructor
  · rintro ⟨e, he, rfl⟩
    exact ⟨e, (same e ht).mp he, rfl⟩
  · rintro ⟨e, he, rfl⟩
    exact ⟨e, (same e ht).mpr he, rfl⟩

theorem norm_or {E : Type} (ev : E → Truth) {es out : List E}
    (same : ∀ e, ev e ≠ ff → (e ∈ out ↔ e ∈ es)) :
    orAll (out.map ev) = orAll (es.map ev) := by
  apply orAll_congr
  intro t ht
  simp only [List.mem_map]
  constructor
  · rintro ⟨e, he, rfl⟩
    exact ⟨e, (same e ht).mp he, rfl⟩
  · rintro ⟨e, he, rfl⟩
    exact ⟨e, (same e ht).mpr he, rfl⟩

/-- Negative control for the errors premise (X-01): with left-to-right
    short-circuit evaluation (`none` is an error), the operand order Rust
    sorts away decides whether a conjunction fails. -/
def andSeq : List (Option Truth) → Option Truth
  | [] => some tt
  | none :: _ => none
  | some ff :: _ => some ff
  | some t :: ts => (andSeq ts).map (and3 t)

theorem error_order_counterexample :
    andSeq [none, some ff] = none ∧ andSeq [some ff, none] = some ff := by decide

/-! ## R-EXPR-04: push_not -/

theorem not3_not3 (p : Truth) : not3 (not3 p) = p := by cases p <;> rfl

/-- De Morgan in three-valued logic, over the flattened operand lists. -/
theorem not_andAll (ts : List Truth) : not3 (andAll ts) = orAll (ts.map not3) := by
  induction ts with
  | nil => rfl
  | cons t ts ih =>
    rw [andAll, List.map_cons, orAll, ← ih]
    generalize andAll ts = a
    cases t <;> cases a <;> rfl

theorem not_orAll (ts : List Truth) : not3 (orAll ts) = andAll (ts.map not3) := by
  induction ts with
  | nil => rfl
  | cons t ts ih =>
    rw [orAll, List.map_cons, andAll, ← ih]
    generalize orAll ts = a
    cases t <;> cases a <;> rfl

/-- Comparison operators and the two operand rewrites Rust applies to them. -/
inductive Op where
  | eq | ne | lt | le | gt | ge
  deriving DecidableEq, Repr

def rel : Op → Int → Int → Bool
  | .eq, x, y => decide (x = y)
  | .ne, x, y => decide (x ≠ y)
  | .lt, x, y => decide (x < y)
  | .le, x, y => decide (x ≤ y)
  | .gt, x, y => decide (x > y)
  | .ge, x, y => decide (x ≥ y)

/-- `mirror` in canonical.rs: the operator after swapping the operands. -/
def mirror : Op → Op
  | .lt => .gt
  | .le => .ge
  | .gt => .lt
  | .ge => .le
  | o => o

/-- The operator push_not puts under a removed NOT. -/
def negOp : Op → Op
  | .eq => .ne
  | .ne => .eq
  | .lt => .ge
  | .le => .gt
  | .gt => .le
  | .ge => .lt

/-- A FLOAT64-capable cell: NULL, NaN or a number. Every comparison with
    NaN is FALSE except `!=`, which is TRUE. -/
inductive Cell where
  | null | nan | num (x : Int)
  deriving DecidableEq, Repr

def fcmp (op : Op) : Cell → Cell → Truth
  | .null, _ => unk
  | _, .null => unk
  | .nan, _ => ofBool (op == .ne)
  | _, .nan => ofBool (op == .ne)
  | .num x, .num y => ofBool (rel op x y)

theorem ofBool_not (b : Bool) : not3 (ofBool b) = ofBool (!b) := by cases b <;> rfl

theorem rel_flip (op : Op) (x y : Int) : rel (negOp op) x y = !rel op x y := by
  cases op <;> simp only [rel, negOp] <;> rw [Bool.eq_iff_iff] <;> simp <;> omega

theorem rel_mirror (op : Op) (x y : Int) : rel (mirror op) y x = rel op x y := by
  cases op <;> simp only [rel, mirror] <;> rw [Bool.eq_iff_iff] <;> simp <;> omega

/-- push_not on `=` and `<>` needs no premise, NaN included. -/
theorem not_equality (op : Op) (h : op = .eq ∨ op = .ne) (a b : Cell) :
    not3 (fcmp op a b) = fcmp (negOp op) a b := by
  rcases h with rfl | rfl <;> cases a <;> cases b <;>
    first | rfl | (simp only [fcmp]; rw [ofBool_not, rel_flip])

/-- push_not on an ordered comparison when nan_free holds for both operands
    (a literal or a column whose declared type or fact excludes NaN, the
    fact being recorded as NAN_ASSUMPTION-style text). -/
theorem not_ordered (op : Op) {a b : Cell} (ha : a ≠ .nan) (hb : b ≠ .nan) :
    not3 (fcmp op a b) = fcmp (negOp op) a b := by
  cases a <;> cases b <;>
    first | exact absurd rfl ha | exact absurd rfl hb | rfl | (simp only [fcmp]; rw [ofBool_not, rel_flip])

/-- Negative control: without nan_free, NOT (x < 0) holds for a NaN while
    x >= 0 does not, so Rust keeps the NOT. -/
theorem nan_counterexample :
    not3 (fcmp .lt .nan (.num 0)) = tt ∧ fcmp (negOp .lt) .nan (.num 0) = ff := by decide

/-! ## R-EXPR-06: norm_binary -/

/-- Swapping the operands of a comparison and mirroring the operator keeps
    its value on every pair of cells, NULL and NaN included. -/
theorem orient (op : Op) (a b : Cell) : fcmp (mirror op) b a = fcmp op a b := by
  cases a <;> cases b <;> cases op <;> first | rfl | (simp only [fcmp]; rw [rel_mirror])

/-- An operand that may raise an error: `none` is the error. -/
def cmpE (op : Op) (a b : Option Cell) : Option Truth := do
  let x ← a
  let y ← b
  pure (fcmp op x y)

/-- A comparison with a NULL literal is NULL when the other operand cannot
    fail (`cannot_fail` in Rust). -/
theorem null_comparison (op : Op) (b : Cell) :
    cmpE op (some .null) (some b) = some unk ∧ cmpE op (some b) (some .null) = some unk := by
  cases b <;> simp [cmpE, fcmp]

/-- Negative control: a failing operand makes the comparison fail, not NULL. -/
theorem null_error_counterexample : cmpE .eq (some .null) none = none := rfl

/-- fold_comparison on two literals agrees with evaluating the comparison. -/
def foldOrd : Op → Ordering → Bool
  | .eq, .eq => true
  | .ne, .eq => false
  | .lt, .lt => true
  | .le, .gt => false
  | .gt, .gt => true
  | .ge, .lt => false
  | .eq, _ => false
  | .ne, _ => true
  | .lt, _ => false
  | .le, _ => true
  | .gt, _ => false
  | .ge, _ => true

theorem fold_comparison (op : Op) (x y : Int) : foldOrd op (compare x y) = rel op x y := by
  rcases Int.lt_trichotomy x y with h | h | h
  · rw [Int.compare_eq_lt.mpr h]
    cases op <;> simp only [foldOrd, rel] <;> rw [Bool.eq_iff_iff] <;> simp <;> omega
  · rw [Int.compare_eq_eq.mpr h]
    cases op <;> simp only [foldOrd, rel] <;> rw [Bool.eq_iff_iff] <;> simp <;> omega
  · rw [Int.compare_eq_gt.mpr h]
    cases op <;> simp only [foldOrd, rel] <;> rw [Bool.eq_iff_iff] <;> simp <;> omega

/-! ## R-EXPR-03: BETWEEN and IN lists -/

/-- Types of comparison operands. BETWEEN compares all three operands in
    their common supertype; two separate comparisons each use the supertype
    of their own pair. -/
inductive Ty where
  | int | float
  deriving DecidableEq, Repr

def sup : Ty → Ty → Ty
  | .int, .int => .int
  | _, _ => .float

/-- Coercion into a domain: FLOAT64 rounds integers beyond 2^53 to even. -/
def conv : Ty → Int → Int
  | .int, x => x
  | .float, x => if x.natAbs ≤ 2 ^ 53 then x else x / 2 * 2

def cmpIn (d : Ty) (op : Op) (x y : Option Int) : Truth :=
  match x, y with
  | some x, some y => ofBool (rel op (conv d x) (conv d y))
  | _, _ => unk

def between (tx tl th : Ty) (x lo hi : Option Int) : Truth :=
  let d := sup tx (sup tl th)
  and3 (cmpIn d .ge x lo) (cmpIn d .le x hi)

def range (tx tl th : Ty) (x lo hi : Option Int) : Truth :=
  and3 (cmpIn (sup tx tl) .ge x lo) (cmpIn (sup tx th) .le x hi)

/-- R-EXPR-03 under can_prune_results: both bounds have one type (the same
    expression, or INT64 literals and declared INT64 columns), so BETWEEN is
    the conjunction of the two comparisons. -/
theorem between_range (tx t : Ty) (x lo hi : Option Int) :
    between tx t t x lo hi = range tx t t x lo hi := by
  cases tx <;> cases t <;> rfl

/-- Negative control: with a FLOAT64 lower bound and an INT64 upper bound,
    BETWEEN compares 2^53 + 1 and 2^53 as FLOAT64 (equal), while the
    separate upper comparison stays exact. -/
theorem between_domain_counterexample :
    between .int .float .int (some (2 ^ 53 + 1)) (some 0) (some (2 ^ 53)) = tt ∧
      range .int .float .int (some (2 ^ 53 + 1)) (some 0) (some (2 ^ 53)) = ff := by
  decide

/-- `x IN (items)` in three-valued logic. -/
def in3 (x : Option Int) (items : List (Option Int)) : Truth :=
  orAll (items.map fun y => cmpIn .int .eq x y)

/-- Sorting and deduplicating the items keeps the value of IN. -/
theorem in_items {x : Option Int} {items out : List (Option Int)}
    (same : ∀ y, y ∈ out ↔ y ∈ items) : in3 x out = in3 x items :=
  norm_or (fun y => cmpIn .int .eq x y) fun y _ => same y

/-- `x IN (y)` is `x = y` and `x NOT IN (y)` is `x <> y`. -/
theorem in_one (x y : Option Int) :
    in3 x [y] = cmpIn .int .eq x y ∧ not3 (in3 x [y]) = cmpIn .int .ne x y := by
  cases x <;> cases y <;> simp [in3, orAll, cmpIn, or3, not3, ofBool, rel] <;> split <;> simp_all

/-! ## R-EXPR-01 and R-EXPR-02: IF, IFNULL, CASE and COALESCE -/

/-- Searched CASE: the result of the first branch whose condition is TRUE. -/
def caseS {V : Type} : List (Truth × V) → V → V
  | [], e => e
  | (c, r) :: bs, e => if c = tt then r else caseS bs e

/-- IF(c, t, e) returns t exactly when c is TRUE. -/
def ifF {V : Type} (c : Truth) (t e : V) : V := if c = tt then t else e

theorem if_case {V : Type} (c : Truth) (t e : V) : ifF c t e = caseS [(c, t)] e := rfl

/-- Simple CASE compares its operand with `=` in one domain `d`: a NULL
    operand matches no WHEN, not even WHEN NULL. -/
def caseIn {V : Type} (d : Ty) (o : Option Int) : List (Option Int × V) → V → V
  | [], e => e
  | (w, r) :: bs, e => if cmpIn d .eq o w = tt then r else caseIn d o bs e

/-- A simple CASE compares in the supertype of its operand type `to` and of
    every WHEN value type, like BETWEEN. -/
def caseSimple {V : Type} (to : Ty) (o : Option Int) (bs : List ((Ty × Option Int) × V))
    (e : V) : V :=
  caseIn ((bs.map (·.1.1)).foldl sup to) o (bs.map fun (w, r) => (w.2, r)) e

theorem fold_sup {t : Ty} : ∀ (d : Ty) (l : List Ty), (∀ x ∈ l, x = t) →
    l.foldl sup (sup d t) = sup d t
  | _, [], _ => rfl
  | d, x :: l, h => by
    have hx := h x (by simp)
    subst hx
    have : sup (sup d x) x = sup d x := by cases d <;> cases x <;> rfl
    simp only [List.foldl, this]
    exact fold_sup d l fun y hy => h y (by simp [hy])

/-- R-EXPR-01 under can_prune_results or same_literal_type on the WHEN
    values: when they all have one type `t` (the same expression, literals of
    one type, or INT64 literals and declared INT64 columns), the simple CASE is the searched CASE of `o = w`, each
    comparison in the supertype of its own pair. Rust converted every simple
    CASE and proved mixed-type WHEN lists equal to the searched form; norm_case
    now keeps the simple CASE otherwise
    (simple_case_keeps_its_common_comparison_domain). -/
theorem simple_case {V : Type} (to t : Ty) (o : Option Int)
    (bs : List ((Ty × Option Int) × V)) (e : V) (same : ∀ b ∈ bs, b.1.1 = t) :
    caseSimple to o bs e = caseS (bs.map fun (w, r) => (cmpIn (sup to w.1) .eq o w.2, r)) e := by
  have walk : ∀ cs : List ((Ty × Option Int) × V), (∀ b ∈ cs, b.1.1 = t) →
      caseIn (sup to t) o (cs.map fun (w, r) => (w.2, r)) e =
        caseS (cs.map fun (w, r) => (cmpIn (sup to w.1) .eq o w.2, r)) e := by
    intro cs h
    induction cs with
    | nil => rfl
    | cons b cs ih =>
      have hb : b.1.1 = t := h b (by simp)
      simp only [List.map, caseIn, caseS, hb]
      rw [ih fun c hc => h c (by simp [hc])]
  cases bs with
  | nil => rfl
  | cons b cs =>
    have hb : b.1.1 = t := same b (by simp)
    have dom : ((b :: cs).map (·.1.1)).foldl sup to = sup to t := by
      simp only [List.map, List.foldl, hb]
      exact fold_sup to _ fun x hx => by
        obtain ⟨c, hc, rfl⟩ := List.mem_map.mp hx
        exact same c (by simp [hc])
    simp only [caseSimple, dom]
    exact walk (b :: cs) same

/-- Negative control: reading the operand comparison null-safely would match
    WHEN NULL for a NULL operand. -/
theorem simple_case_null_counterexample :
    caseSimple (V := Nat) .int none [((.int, none), 1)] 0 = 0 := rfl

/-- Negative control for the type guard: with an INT64 operand and WHEN
    values 2^53 + 1 (INT64) and 2 (FLOAT64), the simple CASE compares in
    FLOAT64, where 2^53 matches 2^53 + 1, while the searched CASE compares
    the first pair exactly. -/
theorem simple_case_domain_counterexample :
    caseSimple (V := Nat) .int (some (2 ^ 53))
        [((.int, some (2 ^ 53 + 1)), 1), ((.float, some 2), 2)] 0 = 1 ∧
      caseS [(cmpIn (sup .int .int) .eq (some (2 ^ 53)) (some (2 ^ 53 + 1)), 1),
        (cmpIn (sup .int .float) .eq (some (2 ^ 53)) (some 2), 2)] (0 : Nat) = 0 := by
  decide

/-- COALESCE: the first non-NULL argument. -/
def coalesce {V : Type} : List (Option V) → Option V
  | [] => none
  | some v :: _ => some v
  | none :: xs => coalesce xs

def ifnull {V : Type} (a b : Option V) : Option V := a.or b

theorem ifnull_coalesce {V : Type} (a b : Option V) : ifnull a b = coalesce [a, b] := by
  cases a <;> cases b <;> rfl

/-- Removing an argument that repeats an earlier one, or a NULL argument,
    keeps COALESCE: a repeat is reached only when the earlier copy was NULL. -/
theorem coalesce_drop {V : Type} [DecidableEq V] :
    ∀ (xs : List (Option V)) (x : Option V), (x = none ∨ x ∈ xs) → ∀ ys,
      coalesce (xs ++ x :: ys) = coalesce (xs ++ ys)
  | [], x, h, ys => by
    rcases h with rfl | h
    · rfl
    · cases h
  | a :: xs, x, h, ys => by
    cases a with
    | some v => rfl
    | none =>
      simp only [List.cons_append, coalesce]
      refine coalesce_drop xs x ?_ ys
      rcases h with h | h
      · exact Or.inl h
      · rcases List.mem_cons.mp h with rfl | h
        · exact Or.inl rfl
        · exact Or.inr h

/-- Arguments after a non-NULL literal are never reached. -/
theorem coalesce_stop {V : Type} :
    ∀ (xs : List (Option V)) (v : V) (ys : List (Option V)),
      coalesce (xs ++ some v :: ys) = coalesce (xs ++ [some v])
  | [], _, _ => rfl
  | some _ :: _, _, _ => rfl
  | none :: xs, v, ys => coalesce_stop xs v ys

/-- What a caller observes of a conditional: its result type, the supertype
    of every argument (reachable or not), and its value in that type. -/
def supAll : List Ty → Ty
  | [] => .int
  | t :: ts => sup t (supAll ts)

def observe (args : List (Ty × Option Int)) : Ty × Option Int :=
  (supAll (args.map (·.1)), coalesce (args.map (·.2)))

/-- can_prune_results: when every argument is INT64, the result type does
    not depend on the dropped arguments, so stopping at a literal keeps the
    observation. -/
theorem prune_int (xs : List (Option Int)) (v : Int) (ys : List (Option Int)) :
    observe ((xs ++ some v :: ys).map (Ty.int, ·)) = observe ((xs ++ [some v]).map (Ty.int, ·)) := by
  have h : ∀ l : List (Option Int), supAll (l.map fun x => Ty.int) = .int := by
    intro l; induction l with
    | nil => rfl
    | cons _ _ ih => simp [supAll, ih, sup]
  have g : ∀ l : List (Option Int), (l.map fun x => (Ty.int, x)).map (·.2) = l := by
    intro l; induction l with
    | nil => rfl
    | cons _ _ ih => simp only [List.map_cons, ih]
  simp only [observe]
  refine Prod.ext ?_ ?_
  · simp only [List.map_map]; exact (h _).trans (h _).symm
  · simp only [g]; exact coalesce_stop xs v ys

/-- Negative control: COALESCE(1, 2.5) is FLOAT64 while COALESCE(1) is
    INT64, so pruning past a FLOAT64 argument changes the result type. The
    same holds for an unreachable CASE branch. -/
theorem prune_type_counterexample :
    observe [(.int, some 1), (.float, some 2)] ≠ observe [(.int, some 1)] := by decide

/-! ## R-EXPR-07: checked constant folding -/

def MIN : Int := -2 ^ 63
def MAX : Int := 2 ^ 63 - 1

/-- INT64 arithmetic in SQL: an error (`none`) when the result leaves INT64. -/
def sqlArith (f : Int → Int → Int) (a b : Int) : Option Int :=
  if MIN ≤ f a b ∧ f a b ≤ MAX then some (f a b) else none

/-- fold_arithmetic: Rust's checked_add, checked_sub and checked_mul fail
    exactly outside INT64, and a result equal to i64::MIN is not folded
    (its literal has no positive spelling). -/
def fold (f : Int → Int → Int) (a b : Int) : Option Int :=
  if MIN ≤ f a b ∧ f a b ≤ MAX ∧ f a b ≠ MIN then some (f a b) else none

theorem fold_sound {f : Int → Int → Int} {a b v : Int} (h : fold f a b = some v) :
    sqlArith f a b = some v := by
  unfold fold at h
  unfold sqlArith
  split at h
  · rename_i hr; cases h; simp [hr.1, hr.2.1]
  · cases h

/-- Negative control: wrapping arithmetic would fold MAX + 1 to MIN where
    SQL raises an overflow error. -/
def wrap (x : Int) : Int := (x - MIN) % 2 ^ 64 + MIN

theorem wrap_counterexample : sqlArith (· + ·) MAX 1 = none ∧ wrap (MAX + 1) = MIN := by decide

/-! ## R-EXPR-09: reassociate_offsets -/

/-- Addition in an exact type with bounds `lo ≤ 0 ≤ hi`, NULL propagating:
    `none` is an overflow error. -/
def addB (lo hi : Int) (x : Option Int) (k : Int) : Option (Option Int) :=
  match x with
  | none => some none
  | some x => if lo ≤ x + k ∧ x + k ≤ hi then some (some (x + k)) else none

/-- `(x + k₀) + k` as `x + (k₀ + k)` when the constants have one sign: the
    partial sum lies between x and the total, so both overflow alike. -/
theorem offsets {lo hi : Int} {x : Option Int} {k₀ k : Int}
    (hx : ∀ v, x = some v → lo ≤ v ∧ v ≤ hi) (sign : (0 ≤ k₀ ∧ 0 ≤ k) ∨ (k₀ ≤ 0 ∧ k ≤ 0)) :
    (addB lo hi x k₀).bind (addB lo hi · k) = addB lo hi x (k₀ + k) := by
  cases x with
  | none => rfl
  | some v =>
    obtain ⟨l, h⟩ := hx v rfl
    simp only [addB]
    by_cases a : lo ≤ v + k₀ ∧ v + k₀ ≤ hi <;> by_cases b : lo ≤ v + (k₀ + k) ∧ v + (k₀ + k) ≤ hi <;>
      simp only [a, b, and_self, if_true, if_false, Option.bind_some, Option.bind_none] <;>
      first
        | (rw [if_pos (by omega)]; congr 2; omega)
        | (rw [if_neg (by omega)])
        | omega

/-- Negative control: with opposite signs the intermediate sum can overflow
    where the total does not. -/
theorem offsets_sign_counterexample :
    (addB MIN MAX (some MAX) 1).bind (addB MIN MAX · (-1)) = none ∧
      addB MIN MAX (some MAX) (1 + -1) = some (some MAX) := by decide

/-! ## R-EXPR-10: drop_implied_not_null -/

def isNotNull (x : Option Int) : Truth := ofBool x.isSome

/-- In a filter position, `x IS NOT NULL` is implied by another conjunct
    that is never TRUE for a NULL `x` (a comparison, IN list or LIKE with
    `x` as an operand). -/
theorem drop_not_null (x : Option Int) (rest : List Truth) {q : Truth} (mem : q ∈ rest)
    (rejects : x = none → q ≠ tt) :
    holds (andAll (isNotNull x :: rest)) = holds (andAll rest) := by
  rw [andAll]
  cases x with
  | some v => simp [isNotNull, ofBool, and3]; cases andAll rest <;> rfl
  | none =>
    have hq := rejects rfl
    have : andAll rest ≠ tt := by
      rw [andAll_eq]
      split
      · decide
      · split
        · decide
        · cases q <;> simp_all
    simp [isNotNull, ofBool, and3, holds]
    revert this; cases andAll rest <;> decide

/-- A comparison with `x` as an operand rejects a NULL `x`. -/
theorem comparison_rejects (op : Op) (y : Option Int) : cmpIn .int op none y ≠ tt := by
  simp [cmpIn]

/-- Negative control: outside a filter the truth value is observed, and
    `x IS NOT NULL AND x = 1` is FALSE where `x = 1` is NULL. -/
theorem projection_counterexample :
    andAll [isNotNull none, cmpIn .int .eq none (some 1)] = ff ∧
      andAll [cmpIn .int .eq none (some 1)] = unk := by decide

/-! ## R-EXPR-12: COUNT(literal) and COUNT(column) to COUNT(*) -/

def count {V : Type} (xs : List (Option V)) : Nat := (xs.filter Option.isSome).length

/-- COUNT of a non-NULL literal counts every row. -/
theorem count_literal {ρ V : Type} (rows : List ρ) (c : V) :
    count (rows.map fun _ => some c) = rows.length := by
  induction rows with
  | nil => rfl
  | cons _ _ ih => simp [count] at ih ⊢; exact ih

/-- COUNT(t.c) is COUNT(*) when the rows read `t.c` from a declared NOT NULL
    column of a table that no outer join pads (null_supplied excludes it). -/
theorem count_not_null {ρ : Type} (rows : List ρ) (c : ρ → Option Int)
    (notNull : ∀ r ∈ rows, (c r).isSome) : count (rows.map c) = rows.length := by
  induction rows with
  | nil => rfl
  | cons r rs ih =>
    have := notNull r (List.mem_cons_self ..)
    simp only [count, List.map_cons, List.filter_cons, this, if_true, List.length_cons]
    simp only [count] at ih
    rw [ih fun r' h => notNull r' (List.mem_cons_of_mem _ h)]

/-- Negative control: the right side of a LEFT JOIN pads an unmatched row
    with NULL, so a NOT NULL column there no longer counts every row. -/
theorem count_padded_counterexample :
    count [some (1 : Int), none] ≠ [some (1 : Int), none].length := by decide

#print axioms andAll_eq
#print axioms orAll_eq
#print axioms andAll_append
#print axioms orAll_append
#print axioms andAll_congr
#print axioms orAll_congr
#print axioms andAll_false
#print axioms orAll_true
#print axioms norm_and
#print axioms norm_or
#print axioms error_order_counterexample
#print axioms not3_not3
#print axioms not_andAll
#print axioms not_orAll
#print axioms ofBool_not
#print axioms rel_flip
#print axioms rel_mirror
#print axioms not_equality
#print axioms not_ordered
#print axioms nan_counterexample
#print axioms orient
#print axioms null_comparison
#print axioms null_error_counterexample
#print axioms fold_comparison
#print axioms between_range
#print axioms between_domain_counterexample
#print axioms in_items
#print axioms in_one
#print axioms if_case
#print axioms simple_case
#print axioms simple_case_null_counterexample
#print axioms simple_case_domain_counterexample
#print axioms ifnull_coalesce
#print axioms coalesce_drop
#print axioms coalesce_stop
#print axioms prune_int
#print axioms prune_type_counterexample
#print axioms fold_sound
#print axioms wrap_counterexample
#print axioms offsets
#print axioms offsets_sign_counterexample
#print axioms drop_not_null
#print axioms comparison_rejects
#print axioms projection_counterexample
#print axioms count_literal
#print axioms count_not_null
#print axioms count_padded_counterexample

end ExprRules
