import FilterAggregate
import Aggregates

/-!
Moving a grouping-key HAVING predicate to WHERE, with errors (#362).

This extends `FilterAggregate.transpose`, which has no errors, in two layers.

**Error-aware transpose.** An aggregate is a function from a group's rows to `Res ε β`: a
value, or an error with a payload. `groupE` evaluates it eagerly on every group, in the
first-occurrence order of `FilterAggregate.keys`, and the first error aborts the whole result.
`havingE` filters the grouped result by a total `Bool` test of the key. `whereE` filters the
input rows by the same test and then groups. Every result is stated with exact `=` on
`Res`, so payloads and list order are both preserved, and `Res` has decidable equality.

`blocker` scans the groups in evaluation order and returns the payload of the first failing
group when that group is one the predicate *discards* and no kept group failed before it. It
is the precise obstruction:

* `havingE_eq`: `havingE` is `whereE` when `blocker` is `none`, and `.error e` when it is
  `some e`. Everything below follows from this one equation.
* `transposeE`: `blocker = none` gives equality, payloads included. `transposeE_of_discarded`:
  this holds when every discarded group is defined.
* `transposeE_iff`: equality holds exactly when `blocker = none` or the rewrite fails with
  the same payload as the discarded group (`sameOverflow` shows the second case occurs).
* `blocker_some`: a blocking payload is the error of a discarded group: the original's eager
  error comes from a group the rewrite never evaluates.
* `havingE_defined_iff`: the original is defined exactly when the rewrite is defined and every
  discarded group is defined. `havingE_ok`: a defined original equals the rewrite.
  `whereE_error`: the rewrite fails only if the original fails, possibly with another payload
  (`payloadWitness`).
* `havingE_pure`: with an aggregate that never fails, this is `FilterAggregate.transpose`.

**A checked binding.** A tiny resolved query representation: rows of nullable integer cells,
one `GROUP BY` slot, `COUNT(*)` and `SUM(slot)` aggregates whose `SUM` is
`Aggregates.sum64` (INT64 overflow is an error), and a HAVING predicate over output columns.
`bind` accepts exactly `key = literal`, `literal = key` and `key IS NULL`, where the
predicate's key reference is resolved to the grouping slot itself (same index and the same
type) and that type is `INT64`, and the literal is an INT64. It returns the WHERE test on the
input slot. Everything else is refused. `bind_sound` connects an accepted binding to the
generic layer, giving `bound_eq`, `bound_transpose`, `bound_transpose_iff`,
`bound_defined_iff`, `bound_ok`, `bound_error` and `bound_blocked`.

Concrete controls, all by `decide`:

* `nullOverflow` (FA-1 of #315): `t[(NULL, MAX), (NULL, 1), (1, 5)]`, `HAVING k = 1`. The
  original overflows in the NULL group; the rewrite returns `[(1, 1, 5)]`.
* `zeroOverflow` (FA-2): `HAVING k IS NULL` with an overflowing discarded group of key 0.
* `equalityAgrees`, `keptOverflow`, `sameOverflow`: equality, NULL group kept, and both sides
  failing with the same payload.
* `payloadWitness`: both sides fail, with different payloads.
* `memberCounterexample`: grouping by a class while the predicate distinguishes two members.
* `rejections`, `uncheckedWrongSlot`: what `bind` refuses, and why the slot check matters.

Limitations, stated honestly:

* Errors are a single abort with a payload; the first failing group in key first-occurrence
  order wins. BigQuery does not promise which of several errors it reports, so payload
  equality is a property of this model. Definedness (`havingE_defined_iff`) does not depend on
  the order.
* `Aggregates.sum64` returns `unsupported` when a running sum leaves INT64 but the total fits.
  It is mapped to the payload `Err.unmodeled`, which the theorems carry like any payload; no
  claim about BigQuery is made for inputs that produce it. The witnesses do not.
* Grouping is Lean equality on `Option Int`. That is BigQuery's grouping equality for `INT64`
  (NULLs form one group), which is why `bind` requires the slot to be `INT64`. The slot type is
  a tag of the representation: rows are not checked against it, and missing cells read as NULL.
* The predicate AST has no functions, subqueries, parameters or volatile calls, so volatile and
  correlated predicates are excluded by construction rather than refused by a check. Grouping
  sets and global aggregation are outside the representation (see `FilterAggregate`).
* The predicate itself never fails. A fallible key predicate would need `GuardedErrors`-style
  reasoning and is not covered.
-/

namespace RuleResearch.HavingPush

open RuleResearch.FilterAggregate (keys keys_filter groupBy transpose)

/-- A result: a value, or an error with a payload. -/
inductive Res (ε β : Type) where
  | ok (value : β)
  | error (payload : ε)
  deriving DecidableEq

/-! ## Error-aware transpose for arbitrary finite inputs -/

section Generic

variable {α κ β ε : Type} [DecidableEq κ]

/-- Evaluate `f` on each key, left to right. The first error aborts. -/
def evalList (f : κ → Res ε β) : List κ → Res ε (List (κ × β))
  | [] => .ok []
  | k :: ks =>
    match f k with
    | .error e => .error e
    | .ok b =>
      match evalList f ks with
      | .error e => .error e
      | .ok out => .ok ((k, b) :: out)

/-- The rows of one group. -/
def group (key : α → κ) (rows : List α) (k : κ) : List α :=
  rows.filter fun r => key r == k

/-- Eager `GROUP BY`: the aggregate runs on every group, in first-occurrence order. -/
def groupE (key : α → κ) (agg : List α → Res ε β) (rows : List α) : Res ε (List (κ × β)) :=
  evalList (fun k => agg (group key rows k)) (keys key rows)

/-- Keep the grouped rows whose key passes `q`; an error passes through unchanged. -/
def keepIf (q : κ → Bool) : Res ε (List (κ × β)) → Res ε (List (κ × β))
  | .error e => .error e
  | .ok out => .ok (out.filter fun g => q g.1)

/-- `... GROUP BY key HAVING q(key)`. -/
def havingE (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    Res ε (List (κ × β)) :=
  keepIf q (groupE key agg rows)

/-- `... WHERE q(key) GROUP BY key`. -/
def whereE (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    Res ε (List (κ × β)) :=
  groupE key agg (rows.filter fun r => q (key r))

/-- The payload of the first failing group, if that group is discarded by `q` and no kept
group failed before it. -/
def blocker (f : κ → Res ε β) (q : κ → Bool) : List κ → Option ε
  | [] => none
  | k :: ks =>
    match f k with
    | .error e => if q k then none else some e
    | .ok _ => blocker f q ks

/-- Defined: evaluation returns a value. -/
def Defined (x : Res ε β) : Prop := ∃ b, x = .ok b

omit [DecidableEq κ] in
theorem evalList_congr {f g : κ → Res ε β} :
    ∀ {ks : List κ}, (∀ k ∈ ks, f k = g k) → evalList f ks = evalList g ks
  | [], _ => rfl
  | k :: ks, h => by
    have rest := evalList_congr (ks := ks) fun k' m => h k' (List.mem_cons_of_mem _ m)
    simp only [evalList, h k List.mem_cons_self, rest]

omit [DecidableEq κ] in
/-- Filtering the evaluated groups is evaluating the kept groups, unless a discarded group
fails first. -/
theorem keepIf_evalList (f : κ → Res ε β) (q : κ → Bool) (ks : List κ) :
    keepIf q (evalList f ks) =
      match blocker f q ks with
      | none => evalList f (ks.filter q)
      | some e => .error e := by
  induction ks with
  | nil => rfl
  | cons k ks ih =>
    cases hf : f k with
    | error e =>
      cases hq : q k
      · simp [evalList, blocker, keepIf, hf, hq]
      · simp [evalList, blocker, keepIf, hf, hq]
    | ok b =>
      have hb : blocker f q (k :: ks) = blocker f q ks := by simp [blocker, hf]
      rw [hb]
      cases hbl : blocker f q ks with
      | some e =>
        rw [hbl] at ih
        cases he : evalList f ks with
        | error e' =>
          rw [he] at ih
          simp only [keepIf] at ih
          simp [evalList, keepIf, hf, he, ih]
        | ok out =>
          rw [he] at ih
          simp [keepIf] at ih
      | none =>
        rw [hbl] at ih
        cases he : evalList f ks with
        | error e' =>
          rw [he] at ih
          simp only [keepIf] at ih
          cases hq : q k
          · simp [evalList, keepIf, hf, he, hq, ← ih]
          · simp [evalList, keepIf, hf, he, hq, ← ih]
        | ok out =>
          rw [he] at ih
          simp only [keepIf] at ih
          cases hq : q k
          · simp [evalList, keepIf, hf, he, hq, ← ih]
          · simp [evalList, keepIf, hf, he, hq, ← ih]

theorem group_filter (key : α → κ) (q : κ → Bool) (rows : List α) {k : κ} (hk : q k = true) :
    group key (rows.filter fun r => q (key r)) k = group key rows k := by
  unfold group
  rw [List.filter_filter]
  apply List.filter_congr
  intro r _
  by_cases same : key r = k
  · simp [same, hk]
  · simp [same]

/-- The rewrite evaluates exactly the kept groups of the original input. -/
theorem whereE_eq (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    whereE key agg q rows =
      evalList (fun k => agg (group key rows k)) ((keys key rows).filter q) := by
  unfold whereE groupE
  rw [keys_filter]
  apply evalList_congr
  intro k mem
  rw [group_filter key q rows (List.mem_filter.mp mem).2]

/-- The obstruction for one input: the first failing group, if it is discarded. -/
def discardBlocker (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    Option ε :=
  blocker (fun k => agg (group key rows k)) q (keys key rows)

/-- The main equation. -/
theorem havingE_eq (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    havingE key agg q rows =
      match discardBlocker key agg q rows with
      | none => whereE key agg q rows
      | some e => .error e := by
  rw [havingE, groupE, keepIf_evalList, whereE_eq]
  rfl

theorem transposeE {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool} {rows : List α}
    (h : discardBlocker key agg q rows = none) :
    havingE key agg q rows = whereE key agg q rows := by
  rw [havingE_eq, h]

theorem blocked {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool} {rows : List α} {e : ε}
    (h : discardBlocker key agg q rows = some e) :
    havingE key agg q rows = .error e := by
  rw [havingE_eq, h]

/-- Exact condition for equality, payloads included. -/
theorem transposeE_iff (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool) (rows : List α) :
    havingE key agg q rows = whereE key agg q rows ↔
      discardBlocker key agg q rows = none ∨
        ∃ e, discardBlocker key agg q rows = some e ∧ whereE key agg q rows = .error e := by
  rw [havingE_eq]
  cases discardBlocker key agg q rows with
  | none => simp
  | some e =>
    simp only [reduceCtorEq, false_or, Option.some.injEq, exists_eq_left']
    exact eq_comm

omit [DecidableEq κ] in
theorem blocker_none (f : κ → Res ε β) (q : κ → Bool) :
    ∀ {ks : List κ}, (∀ k ∈ ks, q k = false → Defined (f k)) → blocker f q ks = none
  | [], _ => rfl
  | k :: ks, h => by
    have rest := blocker_none f q (ks := ks) fun k' m => h k' (List.mem_cons_of_mem _ m)
    cases hf : f k with
    | ok b => simp [blocker, hf, rest]
    | error e =>
      cases hq : q k
      · obtain ⟨b, hb⟩ := h k List.mem_cons_self hq
        rw [hf] at hb
        cases hb
      · simp [blocker, hf, hq]

omit [DecidableEq κ] in
theorem blocker_some (f : κ → Res ε β) (q : κ → Bool) :
    ∀ {ks : List κ} {e : ε}, blocker f q ks = some e → ∃ k ∈ ks, q k = false ∧ f k = .error e
  | [], _, h => by cases h
  | k :: ks, e, h => by
    cases hf : f k with
    | ok b =>
      simp only [blocker, hf] at h
      obtain ⟨k', m, hq, he⟩ := blocker_some f q h
      exact ⟨k', List.mem_cons_of_mem _ m, hq, he⟩
    | error e' =>
      cases hq : q k
      · simp only [blocker, hf, hq] at h
        cases h
        exact ⟨k, List.mem_cons_self, hq, hf⟩
      · simp [blocker, hf, hq] at h

/-- Every discarded group defined: the original and the rewrite agree exactly. -/
theorem transposeE_of_discarded {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool}
    {rows : List α}
    (h : ∀ k ∈ keys key rows, q k = false → Defined (agg (group key rows k))) :
    havingE key agg q rows = whereE key agg q rows :=
  transposeE (blocker_none _ q h)

/-- A blocking payload comes from a group that the predicate discards. -/
theorem discardBlocker_some {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool}
    {rows : List α} {e : ε} (h : discardBlocker key agg q rows = some e) :
    ∃ k ∈ keys key rows, q k = false ∧ agg (group key rows k) = .error e :=
  blocker_some _ q h

omit [DecidableEq κ] in
theorem evalList_defined_iff (f : κ → Res ε β) :
    ∀ ks : List κ, Defined (evalList f ks) ↔ ∀ k ∈ ks, Defined (f k)
  | [] => by simp [Defined, evalList]
  | k :: ks => by
    have ih := evalList_defined_iff f ks
    cases hf : f k with
    | error e => simp [Defined, evalList, hf]
    | ok b =>
      cases he : evalList f ks with
      | error e =>
        rw [he] at ih
        simp only [Defined, evalList, hf, he, reduceCtorEq, exists_false, false_iff]
        intro all
        exact absurd (ih.mpr fun k' m => all k' (List.mem_cons_of_mem _ m)) (by simp [Defined])
      | ok out =>
        rw [he] at ih
        simp only [evalList, hf, he, List.forall_mem_cons]
        exact ⟨fun _ => ⟨⟨b, rfl⟩, ih.mp ⟨out, rfl⟩⟩, fun _ => ⟨_, rfl⟩⟩

omit [DecidableEq κ] in
theorem keepIf_defined (q : κ → Bool) (x : Res ε (List (κ × β))) :
    Defined (keepIf q x) ↔ Defined x := by
  cases x <;> simp [keepIf, Defined]

/-- Precise definedness: the original is defined exactly when the rewrite is defined and
every discarded group is defined. -/
theorem havingE_defined_iff (key : α → κ) (agg : List α → Res ε β) (q : κ → Bool)
    (rows : List α) :
    Defined (havingE key agg q rows) ↔
      Defined (whereE key agg q rows) ∧
        ∀ k ∈ keys key rows, q k = false → Defined (agg (group key rows k)) := by
  rw [havingE, keepIf_defined, groupE, whereE_eq, evalList_defined_iff, evalList_defined_iff]
  constructor
  · intro all
    exact ⟨fun k m => all k (List.mem_filter.mp m).1, fun k m _ => all k m⟩
  · rintro ⟨kept, dropped⟩ k m
    cases hq : q k
    · exact dropped k m hq
    · exact kept k (List.mem_filter.mpr ⟨m, hq⟩)

/-- A defined original returns exactly what the rewrite returns. -/
theorem havingE_ok {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool} {rows : List α}
    {v : List (κ × β)} (h : havingE key agg q rows = .ok v) :
    whereE key agg q rows = .ok v := by
  have d := (havingE_defined_iff key agg q rows).mp ⟨v, h⟩
  rw [← transposeE_of_discarded d.2, h]

/-- The rewrite fails only if the original fails, possibly with another payload. -/
theorem whereE_error {key : α → κ} {agg : List α → Res ε β} {q : κ → Bool} {rows : List α}
    {e : ε} (h : whereE key agg q rows = .error e) :
    ∃ e', havingE key agg q rows = .error e' := by
  cases hh : havingE key agg q rows with
  | error e' => exact ⟨e', rfl⟩
  | ok v => rw [havingE_ok hh] at h; cases h

omit [DecidableEq κ] in
theorem evalList_pure (f : κ → β) :
    ∀ ks : List κ, evalList (fun k => (.ok (f k) : Res ε β)) ks = .ok (ks.map fun k => (k, f k))
  | [] => rfl
  | k :: ks => by simp [evalList, evalList_pure f ks]

/-- With an aggregate that never fails, this is `FilterAggregate.transpose`. -/
theorem havingE_pure (key : α → κ) (agg : List α → β) (q : κ → Bool) (rows : List α) :
    havingE key (fun g => (.ok (agg g) : Res ε β)) q rows =
        .ok ((groupBy key agg rows).filter fun g => q g.1) ∧
      whereE key (fun g => (.ok (agg g) : Res ε β)) q rows =
        .ok (groupBy key agg (rows.filter fun r => q (key r))) := by
  constructor
  · simp only [havingE, groupE, evalList_pure, keepIf, groupBy, group]
  · simp only [whereE, groupE, evalList_pure, groupBy, group]

#print axioms keepIf_evalList
#print axioms whereE_eq
#print axioms havingE_eq
#print axioms transposeE
#print axioms blocked
#print axioms transposeE_iff
#print axioms transposeE_of_discarded
#print axioms discardBlocker_some
#print axioms havingE_defined_iff
#print axioms havingE_ok
#print axioms whereE_error
#print axioms havingE_pure

end Generic

/-- Two failing groups with distinct payloads: the discarded group (key 0) fails first, so the
original reports its payload, and the rewrite reports the kept group's payload. -/
theorem payloadWitness :
    let agg : List Nat → Res Nat Nat := fun g => .error (g.headD 0 + 10)
    havingE id agg (· == 1) [0, 1] = .error 10 ∧
      whereE id agg (· == 1) [0, 1] = .error 11 := by
  decide

#print axioms payloadWitness

/-! ## Grouping by a class that the predicate can split -/

/-- Group integers by absolute value, standing for a grouping equality coarser than the
predicate's (FLOAT64 `-0.0` and `0.0`, or a case-insensitive collation). The group reports
its first member and its row count. -/
def classGroup (rows : List Int) : List (Int × Nat) :=
  (keys Int.natAbs rows).map fun c =>
    let members := rows.filter fun r => r.natAbs == c
    (members.headD 0, members.length)

/-- `HAVING x > 0` on the reported member is not `WHERE x > 0`: rows `[-1, 1]`. -/
theorem memberCounterexample :
    (classGroup [-1, 1]).filter (fun g => decide (g.1 > 0)) = [] ∧
      classGroup ([-1, 1].filter fun r => decide (r > 0)) = [(1, 1)] := by
  decide

#print axioms memberCounterexample

/-! ## A checked binding from a resolved query -/

/-- A nullable INT64 value. -/
abbrev Value := Option Int

/-- An input row: one cell per resolved slot. -/
abbrev Row := List Value

/-- The cell at a slot; a missing cell reads as NULL. -/
def cell (r : Row) (i : Nat) : Value := (r[i]?).getD none

inductive SqlType where
  | int64 | float64 | string
  deriving DecidableEq

/-- A resolved input column. -/
structure Slot where
  index : Nat
  type : SqlType
  deriving DecidableEq

inductive Err where
  | overflow
  | unmodeled
  deriving DecidableEq

/-- An aggregate of the SELECT list. -/
inductive Agg where
  | countStar
  | sum (slot : Nat)
  deriving DecidableEq

def Agg.eval : Agg → List Row → Res Err Value
  | .countStar, g => .ok (some g.length)
  | .sum i, g =>
    match Aggregates.sum64 (g.map fun r => cell r i) with
    | .null => .ok none
    | .value n => .ok (some n)
    | .runtime => .error .overflow
    | .unsupported => .error .unmodeled

/-- The SELECT list's aggregates, left to right; the first error aborts. -/
def evalAggs : List Agg → List Row → Res Err (List Value)
  | [], _ => .ok []
  | a :: as, g =>
    match a.eval g with
    | .error e => .error e
    | .ok v =>
      match evalAggs as g with
      | .error e => .error e
      | .ok vs => .ok (v :: vs)

/-- `SELECT key, aggs... FROM t GROUP BY key`. -/
structure GroupQuery where
  key : Slot
  aggs : List Agg

def GroupQuery.keyOf (q : GroupQuery) (r : Row) : Value := cell r q.key.index

/-- An output row: the group key and the aggregate values. -/
abbrev Out := Value × List Value

/-- A resolved reference to an output column. `key s` is the output key column, which the
resolver says comes from input slot `s`. -/
inductive Ref where
  | key (s : Slot)
  | agg (j : Nat)
  deriving DecidableEq

inductive Operand where
  | col (r : Ref)
  | lit (v : Int)
  deriving DecidableEq

/-- HAVING predicates of the representation. -/
inductive Pred where
  | eq (a b : Operand)
  | isNull (a : Operand)
  | lt (a b : Operand)
  | and (p q : Pred)
  | not (p : Pred)
  deriving DecidableEq

def Operand.eval : Operand → Out → Value
  | .col (.key _), out => out.1
  | .col (.agg j), out => (out.2[j]?).getD none
  | .lit v, _ => some v

/-- Three-valued logic: `none` is UNKNOWN. -/
def and3 : Option Bool → Option Bool → Option Bool
  | some false, _ => some false
  | _, some false => some false
  | some true, some true => some true
  | _, _ => none

def Pred.eval : Pred → Out → Option Bool
  | .eq a b, out =>
    match a.eval out, b.eval out with
    | some x, some y => some (x == y)
    | _, _ => none
  | .isNull a, out => some (a.eval out).isNone
  | .lt a b, out =>
    match a.eval out, b.eval out with
    | some x, some y => some (decide (x < y))
    | _, _ => none
  | .and p q, out => and3 (p.eval out) (q.eval out)
  | .not p, out => (p.eval out).map (!·)

/-- HAVING and WHERE keep TRUE only. -/
def holds : Option Bool → Bool
  | some true => true
  | _ => false

/-- The two key tests the binding accepts. -/
inductive KeyTest where
  | eqLit (v : Int)
  | isNull
  deriving DecidableEq

def KeyTest.eval : KeyTest → Value → Bool
  | .eqLit v, k => k == some v
  | .isNull, k => k.isNone

/-- A WHERE test on one input slot. -/
structure Bound where
  slot : Nat
  test : KeyTest
  deriving DecidableEq

def Bound.keeps (w : Bound) (r : Row) : Bool := w.test.eval (cell r w.slot)

/-- The resolved reference is the grouping slot itself, and that slot is INT64. -/
def keySlot (q : GroupQuery) (s : Slot) : Bool :=
  s == q.key && q.key.type == .int64

/-- The checked binding. Anything not listed is refused. -/
def bind (q : GroupQuery) : Pred → Option Bound
  | .eq (.col (.key s)) (.lit v) | .eq (.lit v) (.col (.key s)) =>
    if keySlot q s && Aggregates.fits v then some ⟨s.index, .eqLit v⟩ else none
  | .isNull (.col (.key s)) =>
    if keySlot q s then some ⟨s.index, .isNull⟩ else none
  | _ => none

def havingQuery (q : GroupQuery) (p : Pred) (rows : List Row) : Res Err (List Out) :=
  match groupE q.keyOf (evalAggs q.aggs) rows with
  | .error e => .error e
  | .ok out => .ok (out.filter fun g => holds (p.eval g))

def whereQuery (q : GroupQuery) (w : Bound) (rows : List Row) : Res Err (List Out) :=
  groupE q.keyOf (evalAggs q.aggs) (rows.filter w.keeps)

theorem holds_beq (x v : Int) : holds (some (x == v)) = (some x == some v) := by
  show holds (some (x == v)) = (x == v)
  cases x == v <;> rfl

theorem int_beq_comm (x v : Int) : (v == x) = (x == v) := by
  cases Int.decEq x v with
  | isTrue e => subst e; rfl
  | isFalse e => rw [beq_eq_false_iff_ne.mpr fun h => e h.symm, beq_eq_false_iff_ne.mpr e]

theorem eqKey_eval (s : Slot) (v : Int) (out : Out) :
    holds ((Pred.eq (.col (.key s)) (.lit v)).eval out) = KeyTest.eval (.eqLit v) out.1 := by
  obtain ⟨k, _⟩ := out
  cases k with
  | none => rfl
  | some x => exact holds_beq x v

theorem keyEq_eval (s : Slot) (v : Int) (out : Out) :
    holds ((Pred.eq (.lit v) (.col (.key s))).eval out) = KeyTest.eval (.eqLit v) out.1 := by
  obtain ⟨k, _⟩ := out
  cases k with
  | none => rfl
  | some x =>
    show holds (some (v == x)) = (some x == some v)
    rw [int_beq_comm]
    exact holds_beq x v

theorem isNull_eval (s : Slot) (out : Out) :
    holds ((Pred.isNull (.col (.key s))).eval out) = KeyTest.eval .isNull out.1 := by
  obtain ⟨k, _⟩ := out
  cases k <;> rfl

/-- An accepted binding reads the grouping slot, and the HAVING predicate keeps an output row
exactly when the key test passes on its key. -/
theorem bind_sound {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w) :
    w.slot = q.key.index ∧ ∀ out : Out, holds (p.eval out) = w.test.eval out.1 := by
  unfold bind at h
  split at h
  · rename_i s v
    split at h
    · rename_i ok
      cases h
      simp only [keySlot, Bool.and_eq_true, beq_iff_eq] at ok
      obtain ⟨⟨rfl, _⟩, _⟩ := ok
      exact ⟨rfl, eqKey_eval _ v⟩
    · cases h
  · rename_i v s
    split at h
    · rename_i ok
      cases h
      simp only [keySlot, Bool.and_eq_true, beq_iff_eq] at ok
      obtain ⟨⟨rfl, _⟩, _⟩ := ok
      exact ⟨rfl, keyEq_eval _ v⟩
    · cases h
  · rename_i s
    split at h
    · rename_i ok
      cases h
      simp only [keySlot, Bool.and_eq_true, beq_iff_eq] at ok
      obtain ⟨rfl, _⟩ := ok
      exact ⟨rfl, isNull_eval _⟩
    · cases h
  · cases h

/-- The bound query is an instance of the generic layer. -/
theorem bound_generic {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    (rows : List Row) :
    havingQuery q p rows = havingE q.keyOf (evalAggs q.aggs) w.test.eval rows ∧
      whereQuery q w rows = whereE q.keyOf (evalAggs q.aggs) w.test.eval rows := by
  obtain ⟨slot, test⟩ := bind_sound h
  constructor
  · unfold havingQuery havingE keepIf
    cases groupE q.keyOf (evalAggs q.aggs) rows with
    | error e => rfl
    | ok out =>
      simp only [Res.ok.injEq]
      exact List.filter_congr fun g _ => test g
  · unfold whereQuery whereE Bound.keeps GroupQuery.keyOf
    rw [slot]

/-- The obstruction of the bound query: the first failing group, if HAVING discards it. -/
def boundBlocker (q : GroupQuery) (w : Bound) (rows : List Row) : Option Err :=
  discardBlocker q.keyOf (evalAggs q.aggs) w.test.eval rows

theorem bound_eq {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    (rows : List Row) :
    havingQuery q p rows =
      match boundBlocker q w rows with
      | none => whereQuery q w rows
      | some e => .error e := by
  obtain ⟨hh, hw⟩ := bound_generic h rows
  rw [hh, hw]
  cases hb : boundBlocker q w rows with
  | none => exact transposeE hb
  | some e => exact blocked hb

theorem bound_transpose {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    {rows : List Row} (safe : boundBlocker q w rows = none) :
    havingQuery q p rows = whereQuery q w rows := by
  rw [bound_eq h, safe]

theorem bound_transpose_iff {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    (rows : List Row) :
    havingQuery q p rows = whereQuery q w rows ↔
      boundBlocker q w rows = none ∨
        ∃ e, boundBlocker q w rows = some e ∧ whereQuery q w rows = .error e := by
  obtain ⟨hh, hw⟩ := bound_generic h rows
  rw [hh, hw]
  exact transposeE_iff _ _ _ rows

theorem bound_defined_iff {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    (rows : List Row) :
    Defined (havingQuery q p rows) ↔
      Defined (whereQuery q w rows) ∧
        ∀ k ∈ keys q.keyOf rows, w.test.eval k = false →
          Defined (evalAggs q.aggs (group q.keyOf rows k)) := by
  obtain ⟨hh, hw⟩ := bound_generic h rows
  rw [hh, hw]
  exact havingE_defined_iff _ _ _ rows

theorem bound_ok {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    {rows : List Row} {v : List Out} (ok : havingQuery q p rows = .ok v) :
    whereQuery q w rows = .ok v := by
  obtain ⟨hh, hw⟩ := bound_generic h rows
  rw [hh] at ok
  rw [hw]
  exact havingE_ok ok

theorem bound_error {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    {rows : List Row} {e : Err} (err : whereQuery q w rows = .error e) :
    ∃ e', havingQuery q p rows = .error e' := by
  obtain ⟨hh, hw⟩ := bound_generic h rows
  rw [hw] at err
  rw [hh]
  exact whereE_error err

theorem bound_blocked {q : GroupQuery} {p : Pred} {w : Bound} (h : bind q p = some w)
    {rows : List Row} {e : Err} (b : boundBlocker q w rows = some e) :
    havingQuery q p rows = .error e ∧
      ∃ k ∈ keys q.keyOf rows, w.test.eval k = false ∧
        evalAggs q.aggs (group q.keyOf rows k) = .error e := by
  rw [bound_eq h, b]
  exact ⟨rfl, discardBlocker_some b⟩

#print axioms bind_sound
#print axioms bound_generic
#print axioms bound_eq
#print axioms bound_transpose
#print axioms bound_transpose_iff
#print axioms bound_defined_iff
#print axioms bound_ok
#print axioms bound_error
#print axioms bound_blocked

/-! ## Concrete controls

`t(k, v)`, both nullable INT64, at slots 0 and 1:
`SELECT k, COUNT(*), SUM(v) FROM t GROUP BY k`. -/

def maxInt64 : Int := 9223372036854775807

def kSlot : Slot := ⟨0, .int64⟩

def countSum : GroupQuery := ⟨kSlot, [.countStar, .sum 1]⟩

/-- `HAVING k = 1`. -/
def havingK1 : Pred := .eq (.col (.key kSlot)) (.lit 1)

/-- `HAVING k IS NULL`. -/
def havingNull : Pred := .isNull (.col (.key kSlot))

theorem binds :
    bind countSum havingK1 = some ⟨0, .eqLit 1⟩ ∧
      bind countSum (.eq (.lit 1) (.col (.key kSlot))) = some ⟨0, .eqLit 1⟩ ∧
      bind countSum havingNull = some ⟨0, .isNull⟩ := by
  decide

/-- FA-1: the NULL group overflows in SUM and HAVING discards it. The original fails; the
rewrite never evaluates that group. -/
theorem nullOverflow :
    let rows : List Row := [[none, some maxInt64], [none, some 1], [some 1, some 5]]
    havingQuery countSum havingK1 rows = .error .overflow ∧
      whereQuery countSum ⟨0, .eqLit 1⟩ rows = .ok [(some 1, [some 1, some 5])] ∧
      boundBlocker countSum ⟨0, .eqLit 1⟩ rows = some .overflow := by
  decide

/-- FA-2: `HAVING k IS NULL` discards an overflowing group of key 0. -/
theorem zeroOverflow :
    let rows : List Row := [[some 0, some 1], [some 0, some maxInt64], [none, some 7]]
    havingQuery countSum havingNull rows = .error .overflow ∧
      whereQuery countSum ⟨0, .isNull⟩ rows = .ok [(none, [some 1, some 7])] ∧
      boundBlocker countSum ⟨0, .isNull⟩ rows = some .overflow := by
  decide

/-- Equality and the NULL group, no failing group: both sides agree, through the theorem. -/
theorem equalityAgrees :
    let rows : List Row := [[none, some 2], [some 1, some 5], [none, some 3], [some 1, some 6]]
    havingQuery countSum havingK1 rows = whereQuery countSum ⟨0, .eqLit 1⟩ rows ∧
      havingQuery countSum havingNull rows = whereQuery countSum ⟨0, .isNull⟩ rows ∧
      whereQuery countSum ⟨0, .eqLit 1⟩ rows = .ok [(some 1, [some 2, some 11])] ∧
      whereQuery countSum ⟨0, .isNull⟩ rows = .ok [(none, [some 2, some 5])] :=
  ⟨bound_transpose binds.1 (by decide), bound_transpose binds.2.2 (by decide),
    by decide, by decide⟩

/-- The kept group overflows: no blocker, and both sides fail with the same payload. -/
theorem keptOverflow :
    let rows : List Row := [[some 1, some maxInt64], [some 1, some 1], [none, some 4]]
    boundBlocker countSum ⟨0, .eqLit 1⟩ rows = none ∧
      havingQuery countSum havingK1 rows = .error .overflow ∧
      whereQuery countSum ⟨0, .eqLit 1⟩ rows = .error .overflow := by
  decide

/-- A blocker, yet equal results: both groups overflow and the payloads coincide. This is the
second disjunct of `bound_transpose_iff`. -/
theorem sameOverflow :
    let rows : List Row :=
      [[none, some maxInt64], [none, some 1], [some 1, some maxInt64], [some 1, some 1]]
    boundBlocker countSum ⟨0, .eqLit 1⟩ rows = some .overflow ∧
      havingQuery countSum havingK1 rows = whereQuery countSum ⟨0, .eqLit 1⟩ rows := by
  decide

/-- Forms the binding refuses. -/
theorem rejections :
    -- a test of an aggregate column (`HAVING COUNT(*) = 1`)
    bind countSum (.eq (.col (.agg 0)) (.lit 1)) = none ∧
      -- a key reference resolved to another slot index
      bind countSum (.eq (.col (.key ⟨1, .int64⟩)) (.lit 1)) = none ∧
      -- the same index with a different type
      bind countSum (.eq (.col (.key ⟨0, .float64⟩)) (.lit 1)) = none ∧
      bind countSum (.isNull (.col (.key ⟨1, .int64⟩))) = none ∧
      -- a grouping slot that is not INT64
      bind ⟨⟨0, .float64⟩, [.countStar]⟩ (.eq (.col (.key ⟨0, .float64⟩)) (.lit 0)) = none ∧
      bind ⟨⟨0, .string⟩, [.countStar]⟩ (.isNull (.col (.key ⟨0, .string⟩))) = none ∧
      -- unsupported forms
      bind countSum (.lt (.col (.key kSlot)) (.lit 1)) = none ∧
      bind countSum (.and havingK1 havingNull) = none ∧
      bind countSum (.not havingNull) = none ∧
      bind countSum (.eq (.col (.key kSlot)) (.col (.key kSlot))) = none ∧
      bind countSum (.isNull (.lit 1)) = none ∧
      -- a literal outside INT64
      bind countSum (.eq (.col (.key kSlot)) (.lit (maxInt64 + 1))) = none := by
  decide

/-- A binding without the slot check reads the slot named by the reference. -/
def uncheckedBind : Pred → Option Bound
  | .eq (.col (.key s)) (.lit v) => some ⟨s.index, .eqLit v⟩
  | _ => none

/-- The reference claims slot 1 (`v`) while the output key is `k`: HAVING keeps the group of
key 5, the unchecked WHERE tests `v = 5` and keeps nothing. Neither side fails. -/
theorem uncheckedWrongSlot :
    let p : Pred := .eq (.col (.key ⟨1, .int64⟩)) (.lit 5)
    let rows : List Row := [[some 5, some 1]]
    uncheckedBind p = some ⟨1, .eqLit 5⟩ ∧ bind countSum p = none ∧
      havingQuery countSum p rows = .ok [(some 5, [some 1, some 1])] ∧
      whereQuery countSum ⟨1, .eqLit 5⟩ rows = .ok [] := by
  decide

#print axioms binds
#print axioms nullOverflow
#print axioms zeroOverflow
#print axioms equalityAgrees
#print axioms keptOverflow
#print axioms sameOverflow
#print axioms rejections
#print axioms uncheckedWrongSlot

end RuleResearch.HavingPush
