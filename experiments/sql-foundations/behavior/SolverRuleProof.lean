/- Predicate solver entry points and search conditions (docs/prover-rule-audit.md,
   sections 2.5 and 2.6): R-LOGIC-02 (`logic.rs`: `implies`, `never_true`,
   `disjoint` and `equivalent_3vl`), R-LOGIC-04 (`logic.rs`: `Konst`,
   `const_value` and `compare_consts`) and R-SEARCH-02 (`smt.rs`: the
   `Condition` constructors and their `check_sql`).

   R-LOGIC-02: the solver encodes a predicate `a` as two Boolean formulas,
   T(a) (a is TRUE) and F(a) (a is FALSE), and answers `valid(goal)`: the
   goal holds on every assignment that satisfies the row facts. Given an
   encoding that is faithful on every row satisfying the facts (R-LOGIC-01
   is the evaluation side, VerdictProof), each entry point's goal states
   exactly its claim. `filter_equivalent` compares only T and is not
   three-valued equality.
   R-LOGIC-04: literal comparison per sort. Numbers compare by value,
   booleans as FALSE < TRUE, dates by day number, strings in code point
   order (Rust compares UTF-8 bytes, which orders as code points). Values of
   different sorts do not compare. Only numbers, booleans and dates enter
   the difference constraints, through an order embedding; strings do not,
   because no integer ranking of the literals seen is order-faithful.
   Collations are outside the rule ([collation]); floating-point literals
   are outside the model (Rust refuses non-finite ones).
   R-SEARCH-02: each `check_sql` counts violations, and the count is zero
   exactly when the condition the prover assumes holds. -/
namespace SolverRules

inductive Truth where
  | tt | ff | unk
  deriving DecidableEq, Repr

open Truth

def and3 : Truth → Truth → Truth
  | ff, _ => ff
  | _, ff => ff
  | tt, tt => tt
  | _, _ => unk

def not3 : Truth → Truth
  | tt => ff
  | ff => tt
  | unk => unk

/-! ## R-LOGIC-02 -/

section Goals
variable {ρ σ : Type}

/-- `valid(goal)`: the goal holds on every assignment satisfying the facts. -/
def valid (ax : σ → Prop) (goal : σ → Prop) : Prop := ∀ s, ax s → goal s

/-- An encoding (T, F) of a predicate `a` is faithful when every row has an
    assignment satisfying the facts on which T and F read `a`. -/
structure Faithful (ax : σ → Prop) (asg : ρ → σ) (a : ρ → Truth) (T F : σ → Prop) : Prop where
  facts : ∀ r, ax (asg r)
  true_iff : ∀ r, T (asg r) ↔ a r = tt
  false_iff : ∀ r, F (asg r) ↔ a r = ff

variable {ax : σ → Prop} {asg : ρ → σ}

/-- `implies`: `valid(NOT T(a) OR T(b))`. -/
theorem implies_sound {a b : ρ → Truth} {Ta Fa Tb Fb : σ → Prop}
    (ha : Faithful ax asg a Ta Fa) (hb : Faithful ax asg b Tb Fb)
    (v : valid ax fun s => ¬ Ta s ∨ Tb s) : ∀ r, a r = tt → b r = tt := by
  intro r h
  rcases v (asg r) (ha.facts r) with n | t
  · exact absurd ((ha.true_iff r).mpr h) n
  · exact (hb.true_iff r).mp t

/-- `never_true`: `valid(NOT T(a))`. -/
theorem never_true_sound {a : ρ → Truth} {Ta Fa : σ → Prop} (ha : Faithful ax asg a Ta Fa)
    (v : valid ax fun s => ¬ Ta s) : ∀ r, a r ≠ tt :=
  fun r h => v (asg r) (ha.facts r) ((ha.true_iff r).mpr h)

theorem and3_true (x y : Truth) : and3 x y = tt ↔ x = tt ∧ y = tt := by
  cases x <;> cases y <;> decide

/-- `disjoint`: `never_true(a AND b)`, whose TRUE set is both TRUE sets. -/
theorem disjoint_sound {a b : ρ → Truth} {T F : σ → Prop}
    (hab : Faithful ax asg (fun r => and3 (a r) (b r)) T F) (v : valid ax fun s => ¬ T s) :
    ∀ r, ¬ (a r = tt ∧ b r = tt) := by
  intro r h
  exact never_true_sound hab v r ((and3_true _ _).mpr h)

theorem truth_ext (x y : Truth) (ht : x = tt ↔ y = tt) (hf : x = ff ↔ y = ff) : x = y := by
  cases x <;> cases y <;> simp_all

/-- `equivalent_3vl`: `valid((T(a) <=> T(b)) AND (F(a) <=> F(b)))`. -/
theorem equivalent_3vl_sound {a b : ρ → Truth} {Ta Fa Tb Fb : σ → Prop}
    (ha : Faithful ax asg a Ta Fa) (hb : Faithful ax asg b Tb Fb)
    (v : valid ax fun s => (Ta s ↔ Tb s) ∧ (Fa s ↔ Fb s)) : ∀ r, a r = b r := by
  intro r
  obtain ⟨t, f⟩ := v (asg r) (ha.facts r)
  apply truth_ext
  · rw [← ha.true_iff, ← hb.true_iff]; exact t
  · rw [← ha.false_iff, ← hb.false_iff]; exact f

end Goals

/-- Negative control: equal TRUE sets (`filter_equivalent`) do not give
    three-valued equality: NULL and FALSE differ under NOT. -/
theorem filter_not_3vl :
    (unk = tt ↔ ff = tt) ∧ unk ≠ ff ∧ not3 unk ≠ not3 ff := by decide

/-- Negative control: a proof that reads a predicate on rows the facts do not
    cover says nothing there. With no facts required, `valid(NOT T(a))`
    fails for a TRUE row; with a fact that excludes the row, it holds while
    the row is TRUE, which is why every fact must hold on the real rows. -/
theorem facts_counterexample :
    valid (fun s : Bool => s = false) (fun s => ¬ s = true) ∧
      ¬ valid (fun _ : Bool => True) (fun s => ¬ s = true) :=
  ⟨fun s h => by simp [h], fun h => h true trivial rfl⟩

/-! ## R-LOGIC-04 -/

inductive Konst where
  | num (d : Int)
  | str (s : List Nat)
  | bool (b : Bool)
  | date (d : Int)
  deriving DecidableEq

inductive Op where
  | lt | le | eq

/-- Code point order. -/
def lexCmp : List Nat → List Nat → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | a :: as, b :: bs => if a < b then .lt else if b < a then .gt else lexCmp as bs

def ordBool (o : Op) (c : Ordering) : Bool :=
  match o with
  | .lt => c == .lt
  | .le => c != .gt
  | .eq => c == .eq

def cmpInt (x y : Int) : Ordering := if x < y then .lt else if y < x then .gt else .eq

/-- `compare_consts`. -/
def compareConsts : Konst → Op → Konst → Option Bool
  | .num x, o, .num y => some (ordBool o (cmpInt x y))
  | .str x, o, .str y => some (ordBool o (lexCmp x y))
  | .bool x, o, .bool y => some (ordBool o (cmpInt x.toNat y.toNat))
  | .date x, o, .date y => some (ordBool o (cmpInt x y))
  | _, _, _ => none

/-- Code point order as a relation. -/
def LexLt : List Nat → List Nat → Prop
  | [], [] => False
  | [], _ :: _ => True
  | _ :: _, [] => False
  | a :: as, b :: bs => a < b ∨ (a = b ∧ LexLt as bs)

/-- SQL's comparison of two literals of one sort (default collation). -/
def sqlCmp : Konst → Op → Konst → Option Prop
  | .num x, .lt, .num y => some (x < y)
  | .num x, .le, .num y => some (x ≤ y)
  | .num x, .eq, .num y => some (x = y)
  | .str x, .lt, .str y => some (LexLt x y)
  | .str x, .le, .str y => some (LexLt x y ∨ x = y)
  | .str x, .eq, .str y => some (x = y)
  | .bool x, .lt, .bool y => some (x = false ∧ y = true)
  | .bool x, .le, .bool y => some (x = false ∨ y = true)
  | .bool x, .eq, .bool y => some (x = y)
  | .date x, .lt, .date y => some (x < y)
  | .date x, .le, .date y => some (x ≤ y)
  | .date x, .eq, .date y => some (x = y)
  | _, _, _ => none

theorem cmpInt_spec (x y : Int) (o : Op) :
    (ordBool o (cmpInt x y) = true) ↔
      match o with
      | .lt => x < y
      | .le => x ≤ y
      | .eq => x = y := by
  unfold cmpInt
  cases o <;> by_cases h1 : x < y <;> by_cases h2 : y < x <;>
    simp [h1, h2, ordBool] <;> omega

theorem lex_eq : ∀ x y : List Nat, lexCmp x y = .eq ↔ x = y
  | [], [] => by simp [lexCmp]
  | [], _ :: _ => by simp [lexCmp]
  | _ :: _, [] => by simp [lexCmp]
  | a :: as, b :: bs => by
    have ih := lex_eq as bs
    unfold lexCmp
    by_cases h1 : a < b
    · simp only [h1, if_true, reduceCtorEq, false_iff, List.cons.injEq, not_and]
      intro e; exact absurd e (by omega)
    · by_cases h2 : b < a
      · simp only [h1, h2, if_true, if_false, reduceCtorEq, false_iff, List.cons.injEq, not_and]
        intro e; exact absurd e (by omega)
      · have e : a = b := by omega
        rw [if_neg h1, if_neg h2, ih, List.cons.injEq]
        simp [e]

theorem lex_lt : ∀ x y : List Nat, lexCmp x y = .lt ↔ LexLt x y
  | [], [] => by simp [lexCmp, LexLt]
  | [], _ :: _ => by simp [lexCmp, LexLt]
  | _ :: _, [] => by simp [lexCmp, LexLt]
  | a :: as, b :: bs => by
    have ih := lex_lt as bs
    unfold lexCmp
    simp only [LexLt]
    by_cases h1 : a < b
    · simp only [h1, if_true, true_or]
    · by_cases h2 : b < a
      · simp only [h1, h2, if_true, if_false, reduceCtorEq, false_or, false_iff, not_and]
        intro e; exact absurd e (by omega)
      · simp only [h1, h2, if_false, ih, false_or]
        constructor
        · intro h; exact ⟨by omega, h⟩
        · intro h; exact h.2

/-- R-LOGIC-04: when Rust compares two literals, it returns SQL's answer. -/
theorem compare_sound (a b : Konst) (o : Op) (v : Bool) (h : compareConsts a o b = some v) :
    ∃ p, sqlCmp a o b = some p ∧ (v = true ↔ p) := by
  cases a <;> cases b <;> simp only [compareConsts, reduceCtorEq] at h <;>
    simp only [Option.some.injEq] at h <;> subst h
  · rename_i x y
    have := cmpInt_spec x y o
    cases o <;> exact ⟨_, rfl, this⟩
  · rename_i x y
    cases o
    · exact ⟨_, rfl, by simp only [ordBool, beq_iff_eq, lex_lt]⟩
    · refine ⟨_, rfl, ?_⟩
      simp only [ordBool, bne_iff_ne, ne_eq]
      cases hc : lexCmp x y
      · simp [(lex_lt x y).mp hc]
      · simp [(lex_eq x y).mp hc]
      · simp only [not_true_eq_false, false_iff, not_or]
        constructor
        · intro hl; rw [(lex_lt x y).mpr hl] at hc; cases hc
        · intro he; rw [(lex_eq x y).mpr he] at hc; cases hc
    · exact ⟨_, rfl, by simp only [ordBool, beq_iff_eq, lex_eq]⟩
  · rename_i x y
    have := cmpInt_spec x.toNat y.toNat o
    cases o <;> refine ⟨_, rfl, ?_⟩ <;> rw [this] <;> cases x <;> cases y <;> decide
  · rename_i x y
    have := cmpInt_spec x y o
    cases o <;> exact ⟨_, rfl, this⟩

/-- `const_value`: the numeric constant a literal contributes to the
    difference constraints (none for strings). -/
def constValue : Konst → Option Int
  | .num d => some d
  | .str _ => none
  | .bool b => some b.toNat
  | .date d => some d

/-- `const_value` is an order embedding within each sort it covers: the
    difference constraints read the SQL order. -/
theorem const_value_order (a b : Konst) (o : Op) (x y : Int)
    (ha : constValue a = some x) (hb : constValue b = some y) (p : Prop)
    (hp : sqlCmp a o b = some p) :
    p ↔ match o with
      | .lt => x < y
      | .le => x ≤ y
      | .eq => x = y := by
  cases a <;> cases b <;> simp only [constValue, reduceCtorEq, Option.some.injEq] at ha hb <;>
    subst ha <;> subst hb <;> cases o <;> simp only [sqlCmp, reduceCtorEq, Option.some.injEq] at hp <;>
    subst hp <;> (try rename_i u w; cases u <;> cases w) <;> simp

/-- Negative control: a literal of another sort is not compared, though the
    numeric values agree (`TRUE = 1` is a type error in SQL). -/
theorem sort_counterexample :
    compareConsts (.bool true) .eq (.num 1) = none ∧
      constValue (.bool true) = constValue (.num 1) := ⟨rfl, rfl⟩

/-- Negative control: ranking strings by integers breaks the order. With
    'a' and 'b' ranked 0 and 1 no integer lies between them, yet 'aa' does
    (so `x > 'a' AND x < 'b'` is satisfiable). Rust gives strings no value. -/
theorem rank_counterexample :
    LexLt [97] [97, 97] ∧ LexLt [97, 97] [98] ∧ ¬ ∃ n : Int, 0 < n ∧ n < 1 := by
  refine ⟨(lex_lt _ _).mp rfl, (lex_lt _ _).mp rfl, ?_⟩
  intro ⟨n, h1, h2⟩
  omega

/-- Negative control: under a case-insensitive collation 'A' and 'a' are
    equal while code point order says they differ ([collation]). -/
theorem collation_counterexample :
    compareConsts (.str [65]) .eq (.str [97]) = some false ∧
      ([65].map fun c => if 65 ≤ c ∧ c ≤ 90 then c + 32 else c) = [97] := by decide

/-! ## R-SEARCH-02 -/

section Conditions
variable {ρ π : Type}

/-- `SELECT COUNT(*) FROM t WHERE c IS NULL`. -/
def notNullViolations (col : ρ → Option Int) (t : List ρ) : Nat :=
  (t.filter fun r => (col r).isNone).length

theorem not_null_check (col : ρ → Option Int) (t : List ρ) :
    notNullViolations col t = 0 ↔ ∀ r ∈ t, (col r).isSome := by
  simp only [notNullViolations, List.length_eq_zero_iff, List.filter_eq_nil_iff]
  constructor
  · intro h r hr
    have := h r hr
    cases e : col r <;> simp_all
  · intro h r hr
    have := h r hr
    cases e : col r <;> simp_all

/-- `SELECT COUNT(*) FROM (SELECT k FROM t GROUP BY k HAVING COUNT(*) > 1)`:
    `groups` lists each key present once, and GROUP BY treats NULL as equal
    to NULL. -/
def uniqueViolations (key : ρ → List (Option Int)) (t : List ρ)
    (groups : List (List (Option Int))) : Nat :=
  (groups.filter fun g => decide ((t.map key).count g > 1)).length

theorem unique_check (key : ρ → List (Option Int)) (t : List ρ)
    (groups : List (List (Option Int))) (hg : ∀ g, g ∈ groups ↔ g ∈ t.map key) :
    uniqueViolations key t groups = 0 ↔ (t.map key).Nodup := by
  simp only [uniqueViolations, List.length_eq_zero_iff, List.filter_eq_nil_iff,
    decide_eq_true_eq, List.nodup_iff_count]
  constructor
  · intro h g
    by_cases hm : g ∈ t.map key
    · have := h g ((hg g).mpr hm); omega
    · rw [List.count_eq_zero_of_not_mem hm]; omega
  · intro h g _
    have := h g; omega

/-- Null-safe key equality is what the check and the prover use. SQL `=`
    never matches NULL keys, so uniqueness under `=` allows two NULL keys. -/
def eqKey : List (Option Int) → List (Option Int) → Bool
  | [], [] => true
  | some a :: as, some b :: bs => a == b && eqKey as bs
  | _, _ => false

/-- Negative control: two NULL keys are unique under `=` but not null-safe
    unique, so a check by self-join on `=` would miss them. -/
theorem null_key_counterexample :
    eqKey [none] [none] = false ∧ ¬ ([[none], [none]] : List (List (Option Int))).Nodup := by
  decide

/-- `... AS c WHERE <all c.k present> AND NOT EXISTS (SELECT 1 FROM parent
    AS p WHERE p.k = c.k)`: the MATCH SIMPLE foreign key. -/
def fkViolations (ck : ρ → List (Option Int)) (pk : π → List (Option Int))
    (child : List ρ) (parent : List π) : Nat :=
  (child.filter fun c => (ck c).all Option.isSome && !parent.any fun p => eqKey (pk p) (ck c)).length

theorem eqKey_iff : ∀ x y : List (Option Int), y.all Option.isSome = true →
    (eqKey x y = true ↔ x = y)
  | [], [], _ => by simp [eqKey]
  | [], _ :: _, _ => by simp [eqKey]
  | _ :: _, [], _ => by simp [eqKey]
  | a :: as, b :: bs, h => by
    simp only [List.all_cons, Bool.and_eq_true] at h
    have ih := eqKey_iff as bs h.2
    cases b with
    | none => simp at h
    | some b =>
      cases a with
      | none => simp [eqKey]
      | some a => simp [eqKey, ih]

/-- R-SEARCH-02: the foreign key check counts zero exactly when every child
    row whose key is fully present has a parent row with that key. -/
theorem fk_check (ck : ρ → List (Option Int)) (pk : π → List (Option Int))
    (child : List ρ) (parent : List π) :
    fkViolations ck pk child parent = 0 ↔
      ∀ c ∈ child, (ck c).all Option.isSome = true → ∃ p ∈ parent, pk p = ck c := by
  unfold fkViolations
  rw [List.length_eq_zero_iff, List.filter_eq_nil_iff]
  constructor
  · intro h c hc hs
    have h1 := h c hc
    rw [hs, Bool.true_and, Bool.not_eq_true', Bool.not_eq_false] at h1
    obtain ⟨p, hp, e⟩ := List.any_eq_true.mp h1
    exact ⟨p, hp, (eqKey_iff _ _ hs).mp e⟩
  · intro h c hc
    cases hs : (ck c).all Option.isSome
    · simp
    · obtain ⟨p, hp, e⟩ := h c hc hs
      have : parent.any (fun p => eqKey (pk p) (ck c)) = true :=
        List.any_eq_true.mpr ⟨p, hp, (eqKey_iff _ _ hs).mpr e⟩
      simp [this]

end Conditions

/-- Negative control: MATCH SIMPLE exempts a child row with a NULL key, so the
    foreign key alone does not give every child a parent; a rewrite that
    needs one also needs NOT NULL. -/
theorem fk_null_counterexample :
    fkViolations (fun c : Option Int => [c]) (fun p : Int => [some p]) [none] [] = 0 := by decide

#print axioms implies_sound
#print axioms never_true_sound
#print axioms and3_true
#print axioms disjoint_sound
#print axioms truth_ext
#print axioms equivalent_3vl_sound
#print axioms filter_not_3vl
#print axioms facts_counterexample
#print axioms cmpInt_spec
#print axioms lex_eq
#print axioms lex_lt
#print axioms compare_sound
#print axioms const_value_order
#print axioms sort_counterexample
#print axioms rank_counterexample
#print axioms collation_counterexample
#print axioms not_null_check
#print axioms unique_check
#print axioms null_key_counterexample
#print axioms eqKey_iff
#print axioms fk_check
#print axioms fk_null_counterexample

end SolverRules
