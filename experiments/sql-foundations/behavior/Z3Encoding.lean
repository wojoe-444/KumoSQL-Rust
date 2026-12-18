/-!
The external Z3 backend (crates/kumosql-prover/src/z3.rs).

Part 1 states the encoding of `Encoder` for a fragment of the accepted
expressions: INT64 columns and literals, `+ - *`, unary minus, comparisons,
`IS [NOT] NULL`, `NOT`, `AND`, `OR`, TRUE, FALSE and NULL. Every value is a pair
(is-null, value). Arithmetic is exact, with one overflow flag per operation
(`overflow`); flags under AND and OR are lazy, the others strict. The
theorems compare the decoded encoding with a checked three-valued evaluator
that raises an error on INT64 overflow.

Part 2 states why agreement on every row combination gives equal results,
and Part 3 models the verdict decision of `prove_equivalent_z3`, with the
correctness of Z3's answers as an explicit premise.
-/
namespace Z3Encoding

def lo : Int := -9223372036854775808
def hi : Int := 9223372036854775807

def inRange (n : Int) : Bool := decide (lo ≤ n) && decide (n ≤ hi)

/-- An encoded INT64 value: the null flag and an unbounded integer. -/
structure Enc where
  null : Bool
  val : Int

def Enc.decode (e : Enc) : Option Int := if e.null then none else some e.val

inductive Op
  | add
  | sub
  | mul

def Op.apply : Op → Int → Int → Int
  | .add, x, y => x + y
  | .sub, x, y => x - y
  | .mul, x, y => x * y

inductive IExpr
  | col (i : Nat)
  | lit (n : Int)
  | bin (op : Op) (a b : IExpr)
  | neg (a : IExpr)

/-- `arith` and unary minus. -/
def encI (env : Nat → Enc) : IExpr → Enc
  | .col i => env i
  | .lit n => ⟨false, n⟩
  | .bin op a b => ⟨(encI env a).null || (encI env b).null, op.apply (encI env a).val (encI env b).val⟩
  | .neg a => ⟨(encI env a).null, -(encI env a).val⟩

/-- `overflow`: a non-NULL result outside INT64. -/
def overflow (e : Enc) : Bool := !e.null && !inRange e.val

def flagsI (env : Nat → Enc) : IExpr → List Bool
  | .col _ => []
  | .lit _ => []
  | .bin op a b => flagsI env a ++ flagsI env b ++ [overflow (encI env (.bin op a b))]
  | .neg a => flagsI env a ++ [overflow (encI env (.neg a))]

/-- Literals are checked against INT64 before encoding. As in BigQuery, `-`
    written directly before an integer literal is the one literal `.lit (-n)`;
    before a parenthesized literal it is `.neg (.lit n)`. -/
def litsI : IExpr → Bool
  | .col _ => true
  | .lit n => inRange n
  | .bin _ a b => litsI a && litsI b
  | .neg a => litsI a

/-- `-9223372036854775808` is INT64_MIN, but `-(9223372036854775808)` negates
    a literal outside INT64 and is refused (BigQuery rejects it). -/
theorem int64_min_literal :
    litsI (.lit (-9223372036854775808)) = true ∧
    litsI (.neg (.lit 9223372036854775808)) = false := by decide

/-- BigQuery: NULL operands give NULL; a non-NULL result outside INT64 is an
    error (`none`). Both operands are evaluated. -/
def evalI (ρ : Nat → Option Int) : IExpr → Option (Option Int)
  | .col i => some (ρ i)
  | .lit n => some (some n)
  | .bin op a b => do
    let x ← evalI ρ a
    let y ← evalI ρ b
    match x, y with
    | some x, some y => if inRange (op.apply x y) then some (some (op.apply x y)) else none
    | _, _ => some none
  | .neg a => do
    let x ← evalI ρ a
    match x with
    | some x => if inRange (-x) then some (some (-x)) else none
    | none => some none

def dec (env : Nat → Enc) (i : Nat) : Option Int := (env i).decode

/-- The domain constraint asserted for every INT64 column. -/
def InDomain (env : Nat → Enc) : Prop := ∀ i, inRange (env i).val = true

section
variable {env : Nat → Enc}

theorem int_ok (dom : InDomain env) : ∀ e : IExpr, litsI e = true →
    (flagsI env e).any id = false →
      evalI (dec env) e = some (encI env e).decode ∧
      ((encI env e).null = false → inRange (encI env e).val = true)
  | .col i, _, _ => ⟨rfl, fun _ => dom i⟩
  | .lit n, l, _ => ⟨rfl, fun _ => l⟩
  | .bin op a b, l, f => by
    simp only [litsI, Bool.and_eq_true] at l
    simp only [flagsI, List.any_append, Bool.or_eq_false_iff] at f
    obtain ⟨⟨fa, fb⟩, ft⟩ := f
    obtain ⟨ha, ra⟩ := int_ok dom a l.1 fa
    obtain ⟨hb, rb⟩ := int_ok dom b l.2 fb
    simp only [List.any_cons, List.any_nil, Bool.or_false, id, overflow, encI] at ft
    simp only [evalI, ha, hb, encI, Enc.decode]
    cases na : (encI env a).null <;> cases nb : (encI env b).null <;>
      simp_all [Option.bind]
  | .neg a, l, f => by
    simp only [litsI] at l
    simp only [flagsI, List.any_append, Bool.or_eq_false_iff] at f
    obtain ⟨fa, ft⟩ := f
    obtain ⟨ha, ra⟩ := int_ok dom a l fa
    simp only [List.any_cons, List.any_nil, Bool.or_false, id, overflow, encI] at ft
    simp only [evalI, ha, encI, Enc.decode]
    cases na : (encI env a).null <;> simp_all [Option.bind]

theorem int_err (dom : InDomain env) : ∀ e : IExpr, litsI e = true →
    (flagsI env e).any id = true → evalI (dec env) e = none
  | .col _, _, f => by simp [flagsI] at f
  | .lit _, _, f => by simp [flagsI] at f
  | .bin op a b, l, f => by
    simp only [litsI, Bool.and_eq_true] at l
    by_cases fa : (flagsI env a).any id = true
    · simp [evalI, int_err dom a l.1 fa]
    · by_cases fb : (flagsI env b).any id = true
      · cases h : evalI (dec env) a <;> simp [evalI, h, int_err dom b l.2 fb]
      · simp only [Bool.not_eq_true] at fa fb
        simp only [flagsI, List.any_append, fa, fb, Bool.false_or, List.any_cons,
          List.any_nil, Bool.or_false, id, overflow, encI] at f
        simp only [evalI, (int_ok dom a l.1 fa).1, (int_ok dom b l.2 fb).1, Enc.decode]
        cases na : (encI env a).null <;> cases nb : (encI env b).null <;> simp_all [Option.bind]
  | .neg a, l, f => by
    simp only [litsI] at l
    by_cases fa : (flagsI env a).any id = true
    · simp [evalI, int_err dom a l fa]
    · simp only [Bool.not_eq_true] at fa
      simp only [flagsI, List.any_append, fa, Bool.false_or, List.any_cons,
        List.any_nil, Bool.or_false, id, overflow, encI] at f
      simp only [evalI, (int_ok dom a l fa).1, Enc.decode]
      cases na : (encI env a).null <;> simp_all [Option.bind]

/-- VP-09.O1, arithmetic: on rows in the INT64 domain, the checked value of
    an expression is an error exactly when one of its overflow flags is set,
    and otherwise it is the decoded encoding. -/
theorem int_faithful (dom : InDomain env) (e : IExpr) (l : litsI e = true) :
    evalI (dec env) e =
      if (flagsI env e).any id then none else some (encI env e).decode := by
  cases f : (flagsI env e).any id
  · simp [(int_ok dom e l f).1]
  · simp [int_err dom e l f]

end

inductive Cmp
  | eq
  | ne
  | lt
  | le
  | gt
  | ge

def Cmp.apply : Cmp → Int → Int → Bool
  | .eq, x, y => x == y
  | .ne, x, y => x != y
  | .lt, x, y => decide (x < y)
  | .le, x, y => decide (x ≤ y)
  | .gt, x, y => decide (x > y)
  | .ge, x, y => decide (x ≥ y)

inductive BExpr
  | cmp (op : Cmp) (a b : IExpr)
  | isNull (a : IExpr) (negated : Bool)
  | lit (b : Bool)
  | null
  | not (a : BExpr)
  | and (a b : BExpr)
  | or (a b : BExpr)

structure BEnc where
  null : Bool
  val : Bool

def BEnc.decode (e : BEnc) : Option Bool := if e.null then none else some e.val

def isTrue (e : BEnc) : Bool := !e.null && e.val
def isFalse (e : BEnc) : Bool := !e.null && !e.val

/-- `and3`. -/
def encAnd (a b : BEnc) : BEnc :=
  let v := isTrue a && isTrue b
  ⟨!v && !isFalse a && !isFalse b, v⟩

/-- `or3`. -/
def encOr (a b : BEnc) : BEnc :=
  let v := isTrue a || isTrue b
  ⟨!v && !(isFalse a && isFalse b), v⟩

def encB (env : Nat → Enc) : BExpr → BEnc
  | .cmp op a b => ⟨(encI env a).null || (encI env b).null, op.apply (encI env a).val (encI env b).val⟩
  | .isNull a n => ⟨false, if n then !(encI env a).null else (encI env a).null⟩
  | .lit b => ⟨false, b⟩
  | .null => ⟨true, false⟩
  | .not a => ⟨(encB env a).null, !(encB env a).val⟩
  | .and a b => encAnd (encB env a) (encB env b)
  | .or a b => encOr (encB env a) (encB env b)

/-- Every overflow flag of a condition. -/
def allB (env : Nat → Enc) : BExpr → List Bool
  | .cmp _ a b => flagsI env a ++ flagsI env b
  | .isNull a _ => flagsI env a
  | .lit _ => []
  | .null => []
  | .not a => allB env a
  | .and a b => allB env a ++ allB env b
  | .or a b => allB env a ++ allB env b

/-- Flags evaluated unconditionally: not under AND or OR. -/
def strictB (env : Nat → Enc) : BExpr → List Bool
  | .cmp _ a b => flagsI env a ++ flagsI env b
  | .isNull a _ => flagsI env a
  | .lit _ => []
  | .null => []
  | .not a => strictB env a
  | .and _ _ => []
  | .or _ _ => []

/-- Flags BigQuery may or may not evaluate. -/
def lazyB (env : Nat → Enc) : BExpr → List Bool
  | .cmp _ _ _ => []
  | .isNull _ _ => []
  | .lit _ => []
  | .null => []
  | .not a => lazyB env a
  | .and a b => allB env a ++ allB env b
  | .or a b => allB env a ++ allB env b

def litsB : BExpr → Bool
  | .cmp _ a b => litsI a && litsI b
  | .isNull a _ => litsI a
  | .lit _ => true
  | .null => true
  | .not a => litsB a
  | .and a b => litsB a && litsB b
  | .or a b => litsB a && litsB b

/-- Kleene conjunction and disjunction. -/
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

/-- Three-valued evaluation that evaluates every operand. -/
def evalB (ρ : Nat → Option Int) : BExpr → Option (Option Bool)
  | .cmp op a b => do
    let x ← evalI ρ a
    let y ← evalI ρ b
    pure (match x, y with
      | some x, some y => some (op.apply x y)
      | _, _ => none)
  | .isNull a n => do
    let x ← evalI ρ a
    pure (some (if n then x.isSome else x.isNone))
  | .lit b => some (some b)
  | .null => some none
  | .not a => do
    let x ← evalB ρ a
    pure (x.map not)
  | .and a b => do
    let x ← evalB ρ a
    let y ← evalB ρ b
    pure (and3 x y)
  | .or a b => do
    let x ← evalB ρ a
    let y ← evalB ρ b
    pure (or3 x y)

/-- Left-to-right short-circuit evaluation, another order BigQuery may use. -/
def evalL (ρ : Nat → Option Int) : BExpr → Option (Option Bool)
  | .not a => do
    let x ← evalL ρ a
    pure (x.map not)
  | .and a b => do
    let x ← evalL ρ a
    if x = some false then pure (some false) else do
      let y ← evalL ρ b
      pure (and3 x y)
  | .or a b => do
    let x ← evalL ρ a
    if x = some true then pure (some true) else do
      let y ← evalL ρ b
      pure (or3 x y)
  | e => evalB ρ e

theorem and_dec (a b : BEnc) : and3 a.decode b.decode = (encAnd a b).decode := by
  obtain ⟨an, av⟩ := a
  obtain ⟨bn, bv⟩ := b
  cases an <;> cases av <;> cases bn <;> cases bv <;> rfl

theorem or_dec (a b : BEnc) : or3 a.decode b.decode = (encOr a b).decode := by
  obtain ⟨an, av⟩ := a
  obtain ⟨bn, bv⟩ := b
  cases an <;> cases av <;> cases bn <;> cases bv <;> rfl

section
variable {env : Nat → Enc}

theorem bool_ok (dom : InDomain env) : ∀ e : BExpr, litsB e = true →
    (allB env e).any id = false →
      evalB (dec env) e = some (encB env e).decode ∧ evalL (dec env) e = some (encB env e).decode
  | .cmp op a b, l, f => by
    simp only [litsB, Bool.and_eq_true] at l
    simp only [allB, List.any_append, Bool.or_eq_false_iff] at f
    have h : evalB (dec env) (.cmp op a b) = some (encB env (.cmp op a b)).decode := by
      simp only [evalB, (int_ok dom a l.1 f.1).1, (int_ok dom b l.2 f.2).1, encB, Enc.decode,
        BEnc.decode]
      cases (encI env a).null <;> cases (encI env b).null <;> rfl
    exact ⟨h, h⟩
  | .isNull a n, l, f => by
    simp only [litsB] at l
    simp only [allB] at f
    have h : evalB (dec env) (.isNull a n) = some (encB env (.isNull a n)).decode := by
      simp only [evalB, (int_ok dom a l f).1, encB, Enc.decode, BEnc.decode]
      cases (encI env a).null <;> cases n <;> rfl
    exact ⟨h, h⟩
  | .lit b, _, _ => ⟨rfl, rfl⟩
  | .null, _, _ => ⟨rfl, rfl⟩
  | .not a, l, f => by
    simp only [litsB] at l
    simp only [allB] at f
    obtain ⟨h, k⟩ := bool_ok dom a l f
    have : (Option.map not (encB env a).decode) = (encB env (.not a)).decode := by
      simp only [encB, BEnc.decode]
      cases (encB env a).null <;> rfl
    exact ⟨by simp [evalB, h, this], by simp [evalL, k, this]⟩
  | .and a b, l, f => by
    simp only [litsB, Bool.and_eq_true] at l
    simp only [allB, List.any_append, Bool.or_eq_false_iff] at f
    obtain ⟨ha, ka⟩ := bool_ok dom a l.1 f.1
    obtain ⟨hb, kb⟩ := bool_ok dom b l.2 f.2
    refine ⟨by simp [evalB, ha, hb, encB, and_dec], ?_⟩
    simp only [evalL, ka, kb, encB, ← and_dec]
    generalize (encB env a).decode = x
    generalize (encB env b).decode = y
    cases x with
    | none => rfl
    | some v => cases v <;> cases y <;> simp [and3]
  | .or a b, l, f => by
    simp only [litsB, Bool.and_eq_true] at l
    simp only [allB, List.any_append, Bool.or_eq_false_iff] at f
    obtain ⟨ha, ka⟩ := bool_ok dom a l.1 f.1
    obtain ⟨hb, kb⟩ := bool_ok dom b l.2 f.2
    refine ⟨by simp [evalB, ha, hb, encB, or_dec], ?_⟩
    simp only [evalL, ka, kb, encB, ← or_dec]
    generalize (encB env a).decode = x
    generalize (encB env b).decode = y
    cases x with
    | none => rfl
    | some v => cases v <;> cases y <;> simp [or3]

/-- VP-09.O1, conditions: on rows in the domain where no lazy flag is set,
    the checked value of a condition is an error exactly when a strict flag
    is set, and otherwise it is the decoded encoding. Full evaluation and
    left-to-right short-circuit evaluation agree there. -/
theorem bool_faithful (dom : InDomain env) : ∀ e : BExpr, litsB e = true →
    (lazyB env e).any id = false →
      evalB (dec env) e = (if (strictB env e).any id then none else some (encB env e).decode) ∧
      evalL (dec env) e = evalB (dec env) e
  | .cmp op a b, l, _ => by
    simp only [litsB, Bool.and_eq_true] at l
    refine ⟨?_, rfl⟩
    by_cases f : (strictB env (.cmp op a b)).any id = true
    · simp only [f, if_true]
      simp only [strictB, List.any_append, Bool.or_eq_true] at f
      rcases f with fa | fb
      · simp [evalB, int_err dom a l.1 fa]
      · cases h : evalI (dec env) a <;> simp [evalB, h, int_err dom b l.2 fb]
    · simp only [Bool.not_eq_true] at f
      simp only [f]
      exact (bool_ok dom _ (by simp [litsB, l.1, l.2]) (by simpa [allB, strictB] using f)).1
  | .isNull a n, l, _ => by
    simp only [litsB] at l
    refine ⟨?_, rfl⟩
    by_cases f : (strictB env (.isNull a n)).any id = true
    · simp only [f, if_true]
      simp only [strictB] at f
      simp [evalB, int_err dom a l f]
    · simp only [Bool.not_eq_true] at f
      simp only [f]
      exact (bool_ok dom _ (by simp [litsB, l]) (by simpa [allB, strictB] using f)).1
  | .lit _, _, _ => ⟨rfl, rfl⟩
  | .null, _, _ => ⟨rfl, rfl⟩
  | .not a, l, z => by
    simp only [litsB] at l
    simp only [lazyB] at z
    obtain ⟨h, k⟩ := bool_faithful dom a l z
    refine ⟨?_, by simp [evalL, evalB, k]⟩
    simp only [evalB, h, strictB]
    split
    · rfl
    · simp only [encB, BEnc.decode]
      cases (encB env a).null <;> rfl
  | .and a b, l, z => by
    simp only [lazyB] at z
    have := bool_ok dom (.and a b) l (by simpa [allB] using z)
    simp only [strictB, List.any_nil, Bool.false_eq_true, if_false]
    exact ⟨this.1, this.2.trans this.1.symm⟩
  | .or a b, l, z => by
    simp only [lazyB] at z
    have := bool_ok dom (.or a b) l (by simpa [allB] using z)
    simp only [strictB, List.any_nil, Bool.false_eq_true, if_false]
    exact ⟨this.1, this.2.trans this.1.symm⟩

end

/-- The output comparison of `encode`:
    `(or (and an bn) (and (not an) (not bn) (= av bv)))`. -/
def sameOut (a b : Enc) : Bool := (a.null && b.null) || (!a.null && !b.null && a.val == b.val)

/-- VP-09.O1, outputs: two output values are the same exactly when they
    decode to the same SQL value (both NULL, or equal non-NULL values). -/
theorem sameOut_iff (a b : Enc) : sameOut a b = true ↔ a.decode = b.decode := by
  obtain ⟨an, av⟩ := a
  obtain ⟨bn, bv⟩ := b
  cases an <;> cases bn <;> simp [sameOut, Enc.decode]

/-- WHERE keeps a row only when its condition is TRUE. -/
theorem isTrue_iff (e : BEnc) : isTrue e = true ↔ e.decode = some true := by
  obtain ⟨n, v⟩ := e
  cases n <;> cases v <;> simp [isTrue, BEnc.decode]

#print axioms int_faithful
#print axioms bool_faithful
#print axioms sameOut_iff
#print axioms isTrue_iff

/-! Part 2: one SELECT over base tables. -/

structure Select where
  filter : BExpr
  proj : List IExpr

/-- One row combination: an error, a dropped row, or one output row.
    Projection is evaluated on kept rows only. -/
def rowSem (q : Select) (ρ : Nat → Option Int) : Option (Option (List (Option Int))) :=
  match evalB ρ q.filter with
  | none => none
  | some (some true) => (q.proj.mapM (evalI ρ)).map some
  | some _ => some none

def keepE (env : Nat → Enc) (q : Select) : Bool := isTrue (encB env q.filter)

/-- The strict error disjunction of `encode` (`err_l`): filter errors, and
    projection errors on kept rows. -/
def errE (env : Nat → Enc) (q : Select) : Bool :=
  (strictB env q.filter).any id || (keepE env q && (q.proj.flatMap (flagsI env)).any id)

def outE (env : Nat → Enc) (q : Select) : List (Option Int) := q.proj.map fun e => (encI env e).decode

def encRow (env : Nat → Enc) (q : Select) : Option (Option (List (Option Int))) :=
  if errE env q then none else if keepE env q then some (some (outE env q)) else some none

def litsQ (q : Select) : Bool := litsB q.filter && q.proj.all litsI

theorem proj_faithful {env : Nat → Enc} (dom : InDomain env) :
    ∀ ps : List IExpr, ps.all litsI = true →
      ps.mapM (evalI (dec env)) =
        if (ps.flatMap (flagsI env)).any id then none
        else some (ps.map fun e => (encI env e).decode)
  | [], _ => rfl
  | p :: ps, l => by
    simp only [List.all_cons, Bool.and_eq_true] at l
    rw [List.mapM_cons, int_faithful dom p l.1, proj_faithful dom ps l.2]
    simp only [List.flatMap_cons, List.any_append, List.map_cons]
    cases (flagsI env p).any id <;> cases (ps.flatMap (flagsI env)).any id <;> rfl

/-- VP-09.O1: on rows in the domain with no lazy flag set, the encoded row
    is the checked row semantics. -/
theorem row_faithful {env : Nat → Enc} (dom : InDomain env) (q : Select) (l : litsQ q = true)
    (z : (lazyB env q.filter).any id = false) : rowSem q (dec env) = encRow env q := by
  simp only [litsQ, Bool.and_eq_true] at l
  have f := (bool_faithful dom q.filter l.1 z).1
  unfold rowSem encRow errE keepE outE
  rw [f, proj_faithful dom q.proj l.2]
  cases s : (strictB env q.filter).any id
  · simp only [Bool.false_eq_true, if_false, Bool.false_or]
    cases n : (encB env q.filter).null <;> cases v : (encB env q.filter).val <;>
      simp [BEnc.decode, isTrue, n, v] <;> split <;> simp_all
  · simp

/-- The result of one SELECT: an error if any row combination errors,
    otherwise the bag of output rows. Combinations are listed in FROM order. -/
def run (q : Select) (envOf : C → Nat → Enc) (cs : List C) :
    Option (List (List (Option Int))) :=
  (cs.mapM fun c => rowSem q (dec (envOf c))).map (List.filterMap id)

theorem run_congr {ql qr : Select} {envOf : C → Nat → Enc} :
    ∀ cs : List C, (∀ c ∈ cs, rowSem ql (dec (envOf c)) = rowSem qr (dec (envOf c))) →
      run ql envOf cs = run qr envOf cs
  | [], _ => rfl
  | c :: cs, h => by
    have rest := run_congr cs (fun c m => h c (by simp [m]))
    simp only [run, List.mapM_cons] at rest ⊢
    rw [h c (by simp)]
    cases rowSem qr (dec (envOf c)) with
    | none => rfl
    | some x =>
      cases a : cs.mapM (fun c => rowSem ql (dec (envOf c))) <;>
        cases b : cs.mapM (fun c => rowSem qr (dec (envOf c))) <;> simp_all <;>
        cases x <;> simp [rest]

/-- The agreement asserted by the rows check (`agree`), decoded. -/
def agree (env : Nat → Enc) (l r : Select) : Bool :=
  keepE env l == keepE env r && (!keepE env l || outE env l == outE env r)

/-- VP-09.O2: if on every row combination the queries error alike and,
    where neither errors, keep the row alike and compute the same output,
    then over the same combinations in the same order they return the same
    rows (with multiplicity) or both raise an error. -/
theorem same_results {ql qr : Select} {envOf : C → Nat → Enc} (cs : List C)
    (dom : ∀ c ∈ cs, InDomain (envOf c)) (lits : litsQ ql = true ∧ litsQ qr = true)
    (noLazy : ∀ c ∈ cs, (lazyB (envOf c) ql.filter).any id = false ∧
      (lazyB (envOf c) qr.filter).any id = false)
    (errors : ∀ c ∈ cs, errE (envOf c) ql = errE (envOf c) qr)
    (rows : ∀ c ∈ cs, errE (envOf c) ql = false → errE (envOf c) qr = false →
      agree (envOf c) ql qr = true) :
    run ql envOf cs = run qr envOf cs := by
  apply run_congr
  intro c m
  rw [row_faithful (dom c m) ql lits.1 (noLazy c m).1, row_faithful (dom c m) qr lits.2 (noLazy c m).2]
  unfold encRow
  have e := errors c m
  cases h : errE (envOf c) ql
  · have a := rows c m h (e ▸ h)
    simp only [agree, Bool.and_eq_true, beq_iff_eq, Bool.or_eq_true, Bool.not_eq_true'] at a
    rw [← e, h, a.1]
    cases k : keepE (envOf c) qr
    · rfl
    · simp only [a.1, k, Bool.true_eq_false, false_or] at a
      simp [a.2]
  · rw [← e, h]
    simp

/-- VP-09.O2 negative control: the same per-row agreement says nothing when
    the queries read different row combinations. Rust compares FROM table
    names, so `same_results` needs equal names to mean equal combinations. A
    name whose first part is another range (`FROM t AS t, t.arr`) is a
    correlated path in BigQuery, not a table; such pairs were proven, and
    external_input_refusal now refuses them
    (external_backends_refuse_paths_through_a_range). -/
theorem tables_matter :
    ∃ (q : Select) (envOf : Nat → Nat → Enc), run q envOf [0] ≠ run q envOf [1] :=
  ⟨⟨.lit true, [.col 0]⟩, fun c _ => ⟨false, c⟩, by decide⟩

#print axioms row_faithful
#print axioms same_results
#print axioms tables_matter

/-! Part 3: the verdict of `prove_equivalent_z3`. -/

inductive Ans
  | sat
  | unsat
  | unknown
deriving DecidableEq

inductive Check
  | domain
  | control
  | lazy
  | errors
  | rows
deriving DecidableEq

/-- The checks `encode` emits, in order. -/
def checksFor (hasLazy hasStrict : Bool) : List Check :=
  [.domain, .control] ++ (if hasLazy then [.lazy] else []) ++
    (if hasStrict then [.errors] else []) ++ [.rows]

/-- The tail of `prove_equivalent_z3` after `read_verdicts` gave one answer
    per check. -/
def decide' (checks : List Check) (ans : Check → Ans) : Bool :=
  ans .domain == .sat && ans .control == .unsat &&
  checks.all (fun c => ans c != .unknown) &&
  !(checks.contains .lazy && ans .lazy == .sat) &&
  !(checks.contains .errors && ans .errors == .sat) &&
  ans .rows == .unsat

/-- What Z3's answers mean, as premises: an `unsat` answer refutes its
    formula and a `sat` answer has a model. The control formula is
    `kc > 3 ∧ kc < 2`. -/
structure Correct (checks : List Check) (ans : Check → Ans) (Dom : Env → Prop)
    (lazyF errL errR agreeF : Env → Bool) : Prop where
  domain : ans .domain = .sat → ∃ env, Dom env
  control : ans .control = .sat → ∃ k : Int, 3 < k ∧ k < 2
  lazy : .lazy ∈ checks → ans .lazy = .unsat → ∀ env, Dom env → lazyF env = false
  errors : .errors ∈ checks → ans .errors = .unsat → ∀ env, Dom env → errL env = errR env
  rows : ans .rows = .unsat → ∀ env, Dom env → errL env = false → errR env = false →
    agreeF env = true

theorem checks_mem (hl hs : Bool) :
    (.lazy ∈ checksFor hl hs ↔ hl = true) ∧ (.errors ∈ checksFor hl hs ↔ hs = true) := by
  cases hl <;> cases hs <;> decide

/-- VP-09.O3: a proven verdict with correct answers establishes the three
    facts the bag argument needs on every row in the domain. An absent check
    means its flags do not exist. -/
theorem decision_sound {ans : Check → Ans} {Dom : Env → Prop} {lazyF errL errR agreeF : Env → Bool}
    {hl hs : Bool} (ok : decide' (checksFor hl hs) ans = true)
    (correct : Correct (checksFor hl hs) ans Dom lazyF errL errR agreeF)
    (noLazy : hl = false → ∀ env, lazyF env = false)
    (noStrict : hs = false → ∀ env, errL env = false ∧ errR env = false) :
    ∀ env, Dom env → lazyF env = false ∧ errL env = errR env ∧
      (errL env = false → errR env = false → agreeF env = true) := by
  simp only [decide', Bool.and_eq_true, beq_iff_eq, List.all_eq_true, bne_iff_ne, ne_eq,
    Bool.not_eq_true', Bool.and_eq_false_iff] at ok
  obtain ⟨⟨⟨⟨⟨_, _⟩, known⟩, lz⟩, er⟩, rw⟩ := ok
  have mem := checks_mem hl hs
  intro env d
  refine ⟨?_, ?_, correct.rows rw env d⟩
  · cases hl
    · exact noLazy rfl env
    · have m : Check.lazy ∈ checksFor true hs := mem.1.mpr rfl
      have : ans .lazy = .unsat := by
        have k := known .lazy m
        rcases lz with h | h
        · exact absurd m (by simpa using h)
        · cases a : ans .lazy <;> simp_all
      exact correct.lazy m this env d
  · cases hs
    · exact ((noStrict rfl env).1).trans (noStrict rfl env).2.symm
    · have m : Check.errors ∈ checksFor hl true := mem.2.mpr rfl
      have : ans .errors = .unsat := by
        have k := known .errors m
        rcases er with h | h
        · exact absurd m (by simpa using h)
        · cases a : ans .errors <;> simp_all
      exact correct.errors m this env d

/-- VP-09.O3 control: Z3 answering the same word to every check never proves. -/
theorem constant_refused (hl hs : Bool) (a : Ans) : decide' (checksFor hl hs) (fun _ => a) = false := by
  cases a <;> cases hl <;> cases hs <;> decide

/-- VP-09.O3 control: if the row domain is unsatisfiable (for example a
    broken encoding of the schema), no correct run proves the pair, although
    every difference check would be vacuously unsat. -/
theorem vacuous_refused {checks : List Check} {ans : Check → Ans} {Dom : Env → Prop}
    {lazyF errL errR agreeF : Env → Bool} (empty : ∀ env, ¬ Dom env)
    (correct : Correct checks ans Dom lazyF errL errR agreeF) : decide' checks ans = false := by
  cases d : ans .domain
  · obtain ⟨env, h⟩ := correct.domain d
    exact absurd h (empty env)
  all_goals simp [decide', d]

/-- VP-09.O3 control: a run that claims the contradiction is satisfiable is
    refused, and so is any unknown answer. -/
theorem control_refused {checks : List Check} {ans : Check → Ans}
    (bad : ans .control ≠ .unsat ∨ ∃ c ∈ checks, ans c = .unknown) : decide' checks ans = false := by
  rcases bad with h | ⟨c, m, u⟩
  · simp [decide', h]
  · cases e : decide' checks ans
    · rfl
    · simp only [decide', Bool.and_eq_true, List.all_eq_true] at e
      have := e.1.1.1.2 c m
      simp [u] at this

/-- VP-09: the whole route. Correct answers, a proven verdict, rows in the
    INT64 domain and the same FROM combinations give equal results. -/
theorem z3_sound {ql qr : Select} {envOf : C → Nat → Enc} {cs : List C} {ans : Check → Ans}
    {hl hs : Bool} (lits : litsQ ql = true ∧ litsQ qr = true)
    (ok : decide' (checksFor hl hs) ans = true)
    (correct : Correct (checksFor hl hs) ans InDomain
      (fun env => (lazyB env ql.filter ++ lazyB env qr.filter).any id)
      (fun env => errE env ql) (fun env => errE env qr) (fun env => agree env ql qr))
    (noLazy : hl = false → ∀ env, (lazyB env ql.filter ++ lazyB env qr.filter).any id = false)
    (noStrict : hs = false → ∀ env, errE env ql = false ∧ errE env qr = false)
    (dom : ∀ c ∈ cs, InDomain (envOf c)) :
    run ql envOf cs = run qr envOf cs := by
  have facts := decision_sound ok correct noLazy noStrict
  refine same_results cs dom lits (fun c m => ?_) (fun c m => (facts _ (dom c m)).2.1)
    (fun c m => (facts _ (dom c m)).2.2)
  have := (facts _ (dom c m)).1
  simp only [List.any_append, Bool.or_eq_false_iff] at this
  exact this

#print axioms decision_sound
#print axioms constant_refused
#print axioms vacuous_refused
#print axioms control_refused
#print axioms z3_sound

end Z3Encoding
