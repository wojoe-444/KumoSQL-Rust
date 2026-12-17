/- Join rules of canonical.rs and canonical/join_rules.rs
   (docs/prover-rule-audit.md, section 2.4): R-REL-01
   (left_to_inner_by_rejection with rejects_null_row, truth and nullness),
   R-REL-03 (eliminate_joins and removable_join), R-REL-14 (the semi join of
   semi_or_anti) and R-REL-15 (the anti join).

   Joined rows pair a left row with the right row, or with nothing when a
   LEFT JOIN pads an unmatched left row with NULL. The ON condition is a
   Boolean "is TRUE" test. Rust's type guard `join_comparison` is modeled by
   its consequence: two keys that are SQL-equal to the same probe are the
   same key (equal exact types). Each rule is stated under the conditions
   Rust checks, with a negative control per dropped condition. -/
namespace JoinRules

/-! ## Joins -/

variable {α β : Type}

def hits (on : α → β → Bool) (rs : List β) (l : α) : List β := rs.filter (on l)

def innerJoin (on : α → β → Bool) (ls : List α) (rs : List β) : List (α × Option β) :=
  ls.flatMap fun l => (hits on rs l).map fun r => (l, some r)

def leftJoin (on : α → β → Bool) (ls : List α) (rs : List β) : List (α × Option β) :=
  ls.flatMap fun l =>
    match hits on rs l with
    | [] => [(l, none)]
    | ms => ms.map fun r => (l, some r)

/-! ## R-REL-01: LEFT JOIN to INNER JOIN when WHERE rejects the NULL row -/

/-- A WHERE that is never TRUE on a padded row cannot tell the two joins apart. -/
theorem left_to_inner (on : α → β → Bool) (w : α × Option β → Bool) (ls : List α) (rs : List β)
    (rejects : ∀ l, w (l, none) = false) :
    (leftJoin on ls rs).filter w = (innerJoin on ls rs).filter w := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [leftJoin, innerJoin, List.flatMap_cons, List.filter_append] at ih ⊢
    rw [ih]
    congr 1
    split
    · rename_i h
      rw [h]; simp [rejects l]
    · rfl

/-! The abstract interpretation of `nullness` and `truth`, on a row where
    every column of the padded alias is NULL. -/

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

/-- A joined row: the padded alias's columns and every other column. -/
structure Row where
  own : Nat → Option Int
  rest : Nat → Option Int

/-- Value expressions. `strict` calls are the binary operators other than AND
    and OR, unary minus and casts, and the fixed list of strict functions
    (ABS, UPPER, CONCAT, ...): each returns NULL when an argument is NULL. -/
inductive VE where
  | col (own : Bool) (c : Nat)
  | lit (v : Option Int)
  | strict1 (f : Int → Option Int) (a : VE)
  | strict2 (f : Int → Int → Option Int) (a b : VE)
  | other (f : Row → Option Int)

def VE.eval (r : Row) : VE → Option Int
  | .col true c => r.own c
  | .col false c => r.rest c
  | .lit v => v
  | .strict1 f a => (a.eval r).bind f
  | .strict2 f a b => (a.eval r).bind fun x => (b.eval r).bind (f x)
  | .other f => f r

/-- `nullness`: `some true` always NULL on the padded row, `some false`
    never NULL, `none` unknown. -/
def nullness : VE → Option Bool
  | .col true _ => some true
  | .col false _ => none
  | .lit none => some true
  | .lit (some _) => some false
  | .strict1 _ a => if nullness a = some true then some true else none
  | .strict2 _ a b => if nullness a = some true ∨ nullness b = some true then some true else none
  | .other _ => none

def Row.padded (r : Row) : Prop := ∀ c, r.own c = none

theorem nullness_sound {r : Row} (pad : r.padded) :
    ∀ e : VE, (nullness e = some true → e.eval r = none) ∧ (nullness e = some false → e.eval r ≠ none)
  | .col true c => ⟨fun _ => pad c, fun h => by simp [nullness] at h⟩
  | .col false _ => ⟨fun h => by simp [nullness] at h, fun h => by simp [nullness] at h⟩
  | .lit none => ⟨fun _ => rfl, fun h => by simp [nullness] at h⟩
  | .lit (some _) => ⟨fun h => by simp [nullness] at h, fun _ => by simp [VE.eval]⟩
  | .strict1 f a => by
    have ha := nullness_sound pad a
    refine ⟨fun h => ?_, fun h => ?_⟩
    · simp only [nullness] at h
      split at h
      · simp [VE.eval, ha.1 (by assumption)]
      · cases h
    · simp only [nullness] at h; split at h <;> cases h
  | .strict2 f a b => by
    have ha := nullness_sound pad a
    have hb := nullness_sound pad b
    refine ⟨fun h => ?_, fun h => ?_⟩
    · simp only [nullness] at h
      split at h
      · rename_i c
        rcases c with c | c
        · simp [VE.eval, ha.1 c]
        · simp only [VE.eval, hb.1 c]; cases a.eval r <;> rfl
      · cases h
    · simp only [nullness] at h; split at h <;> cases h
  | .other _ => ⟨fun h => by simp [nullness] at h, fun h => by simp [nullness] at h⟩

/-- The truth values a predicate may take on a padded row (Rust's T, F, N bits). -/
structure Poss where
  t : Bool
  f : Bool
  n : Bool

def Poss.has (p : Poss) : Truth → Bool
  | tt => p.t
  | ff => p.f
  | unk => p.n

def ANY : Poss := ⟨true, true, true⟩

def combine (and : Bool) (a b : Poss) : Poss :=
  let vals (p : Poss) : List Truth := [tt, ff, unk].filter p.has
  let outs := (vals a).flatMap fun x => (vals b).map fun y => if and then and3 x y else or3 x y
  ⟨outs.contains tt, outs.contains ff, outs.contains unk⟩

/-- Predicates. A comparison, LIKE or non-empty IN list is NULL when the
    probed operand is NULL (`strictCmp` compares two operands, `probe` tests
    one); both stand for any such operator. -/
inductive PE where
  | lit (t : Truth)
  | and (a b : PE)
  | or (a b : PE)
  | not (a : PE)
  | strictCmp (rel : Int → Int → Bool) (a b : VE)
  | probe (test : Int → Bool) (a : VE)
  | isNull (negated : Bool) (a : VE)
  | isBool (value : Option Bool) (negated : Bool) (p : PE)
  | boolCol (c : Nat)
  | other (f : Row → Truth)

def ofBool (b : Bool) : Truth := if b then tt else ff

/-- `p IS TRUE`, `p IS FALSE` and `p IS NULL` (`value = none`). -/
def isBoolMatch : Option Bool → Truth → Bool
  | some true, tt => true
  | some false, ff => true
  | none, unk => true
  | _, _ => false

def PE.eval (r : Row) : PE → Truth
  | .lit t => t
  | .and a b => and3 (a.eval r) (b.eval r)
  | .or a b => or3 (a.eval r) (b.eval r)
  | .not a => not3 (a.eval r)
  | .strictCmp rel a b =>
    match a.eval r, b.eval r with
    | some x, some y => ofBool (rel x y)
    | _, _ => unk
  | .probe test a =>
    match a.eval r with
    | some x => ofBool (test x)
    | none => unk
  | .isNull neg a => ofBool ((a.eval r).isNone != neg)
  | .isBool v neg p => ofBool (isBoolMatch v (p.eval r) != neg)
  | .boolCol c =>
    match r.own c with
    | some x => ofBool (x != 0)
    | none => unk
  | .other f => f r

/-- `truth` in canonical.rs. -/
def truth : PE → Poss
  | .lit tt => ⟨true, false, false⟩
  | .lit ff => ⟨false, true, false⟩
  | .lit unk => ⟨false, false, true⟩
  | .and a b => combine true (truth a) (truth b)
  | .or a b => combine false (truth a) (truth b)
  | .not a => let t := truth a; ⟨t.f, t.t, t.n⟩
  | .strictCmp _ a b =>
    if nullness a = some true ∨ nullness b = some true then ⟨false, false, true⟩ else ANY
  | .probe _ a => if nullness a = some true then ⟨false, false, true⟩ else ANY
  | .isNull neg a =>
    match nullness a with
    | some true => if neg then ⟨false, true, false⟩ else ⟨true, false, false⟩
    | some false => if neg then ⟨true, false, false⟩ else ⟨false, true, false⟩
    | none => ⟨true, true, false⟩
  | .isBool v neg p =>
    let t := truth p
    let m := match v with
      | some true => t.t
      | some false => t.f
      | none => t.n
    let o := match v with
      | some true => t.f || t.n
      | some false => t.t || t.n
      | none => t.t || t.f
    let (yes, no) := if neg then (o, m) else (m, o)
    ⟨yes, no, false⟩
  | .boolCol _ => ⟨false, false, true⟩
  | .other _ => ANY

theorem combine_sound (and : Bool) {a b : Poss} {x y : Truth} (hx : a.has x) (hy : b.has y) :
    (combine and a b).has (if and then and3 x y else or3 x y) := by
  have mx : x ∈ [tt, ff, unk].filter a.has := by
    cases x <;> simp [Poss.has] at hx ⊢ <;> simp [hx]
  have my : y ∈ [tt, ff, unk].filter b.has := by
    cases y <;> simp [Poss.has] at hy ⊢ <;> simp [hy]
  have mem : (if and then and3 x y else or3 x y) ∈
      ([tt, ff, unk].filter a.has).flatMap fun x =>
        ([tt, ff, unk].filter b.has).map fun y => if and then and3 x y else or3 x y :=
    List.mem_flatMap.mpr ⟨x, mx, List.mem_map.mpr ⟨y, my, rfl⟩⟩
  generalize (if and then and3 x y else or3 x y) = z at mem
  cases z <;> simp only [combine, Poss.has, List.contains_iff_mem] <;> exact mem

/-- Soundness of `truth`: on a padded row, the predicate's value is one Rust
    allows. -/
theorem truth_sound {r : Row} (pad : r.padded) : ∀ p : PE, (truth p).has (p.eval r)
  | .lit tt => rfl
  | .lit ff => rfl
  | .lit unk => rfl
  | .and a b => combine_sound true (truth_sound pad a) (truth_sound pad b)
  | .or a b => combine_sound false (truth_sound pad a) (truth_sound pad b)
  | .not a => by
    have h := truth_sound pad a
    simp only [truth, PE.eval]
    revert h; cases a.eval r <;> simp [Poss.has, not3]
  | .strictCmp rel a b => by
    simp only [truth, PE.eval]
    split
    · rename_i c
      rcases c with c | c
      · rw [(nullness_sound pad a).1 c]; rfl
      · rw [(nullness_sound pad b).1 c]; cases a.eval r <;> rfl
    · cases a.eval r <;> cases b.eval r <;> simp [ANY, Poss.has] <;> split <;> rfl
  | .probe test a => by
    simp only [truth, PE.eval]
    split
    · rw [(nullness_sound pad a).1 (by assumption)]; rfl
    · cases a.eval r <;> simp [ANY, Poss.has] <;> split <;> rfl
  | .isNull neg a => by
    have s := nullness_sound pad a
    simp only [truth, PE.eval]
    cases h : nullness a with
    | none => cases neg <;> cases (a.eval r).isNone <;> rfl
    | some b =>
      cases b
      · have := s.2 h
        cases e : a.eval r with
        | none => exact absurd e this
        | some _ => cases neg <;> rfl
      · rw [s.1 h]; cases neg <;> rfl
  | .isBool v neg p => by
    have h := truth_sound pad p
    simp only [truth, PE.eval]
    revert h
    generalize truth p = t
    generalize p.eval r = x
    obtain ⟨a, b, c⟩ := t
    cases x <;> cases v <;> (try rename_i w; cases w) <;> cases neg <;>
      cases a <;> cases b <;> cases c <;> decide
  | .boolCol c => by simp [truth, PE.eval, pad c, Poss.has]
  | .other _ => by simp only [truth, ANY]; cases PE.eval r _ <;> rfl

/-- `rejects_null_row`: when `truth` rules out TRUE, the WHERE drops every
    padded row, so R-REL-01 applies. -/
theorem rejects_null_row {p : PE} (h : (truth p).t = false) {r : Row} (pad : r.padded) :
    p.eval r ≠ tt := by
  intro e
  have := truth_sound pad p
  rw [e] at this
  simp [Poss.has, h] at this

/-- Negative control: `b.x IS NULL` is TRUE on the padded row, so the
    LEFT JOIN keeps a row the INNER JOIN loses. -/
theorem is_null_counterexample :
    (leftJoin (fun (_ : Nat) (_ : Nat) => false) [0] [1]).filter (fun p => p.2.isNone) ≠
      (innerJoin (fun (_ : Nat) (_ : Nat) => false) [0] [1]).filter (fun p => p.2.isNone) := by
  decide

/-- Negative control: COALESCE is not strict. `COALESCE(b.x, 0) = 0` is TRUE
    on the padded row, so treating COALESCE like the strict functions would
    convert this join. -/
def coalesce0 (x : Option Int) : Option Int := x.or (some 0)

theorem nonstrict_counterexample :
    PE.eval ⟨fun _ => none, fun _ => none⟩
      (.strictCmp (fun a b => a == b) (.other fun r => coalesce0 (r.own 0)) (.lit (some 0))) = tt :=
  rfl

/-! ## At most one match: unique keys and the type guard -/

/-- Unique keys with Rust's guard: two right rows that match the same left
    row have equal keys, and keys are unique, so they are the same row. -/
theorem at_most_one {on : α → β → Bool} {key : β → γ} {rs : List β}
    (unique : rs.Pairwise fun a b => key a ≠ key b)
    (guard : ∀ l a b, on l a = true → on l b = true → key a = key b) (l : α) :
    (hits on rs l).length ≤ 1 := by
  induction rs with
  | nil => simp [hits]
  | cons r rs ih =>
    rw [List.pairwise_cons] at unique
    simp only [hits, List.filter_cons] at ih ⊢
    split
    · rename_i hr
      have : rs.filter (on l) = [] := List.filter_eq_nil_iff.mpr fun b hb hb' =>
        unique.1 b hb (guard l r b hr hb')
      simp [this]
    · exact ih unique.2

/-! ## R-REL-03: removing a join on a declared key -/

/-- LEFT JOIN removal: with at most one match per row, the joined rows read
    only through the left side are the left rows. -/
theorem remove_left (on : α → β → Bool) (ls : List α) (rs : List β)
    (one : ∀ l, (hits on rs l).length ≤ 1) :
    (leftJoin on ls rs).map Prod.fst = ls := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [leftJoin, List.flatMap_cons, List.map_append] at ih ⊢
    rw [ih]
    have h := one l
    generalize hits on rs l = ms at h ⊢
    match ms, h with
    | [], _ => rfl
    | [_], _ => rfl
    | _ :: _ :: _, h => exact absurd h (by simp)

/-- INNER JOIN removal: the declared foreign key with NOT NULL child columns
    gives every row a match (ForeignKeyProof.matched), and the unique parent
    key at most one. -/
theorem remove_inner (on : α → β → Bool) (ls : List α) (rs : List β)
    (one : ∀ l, (hits on rs l).length ≤ 1) (some : ∀ l ∈ ls, hits on rs l ≠ []) :
    (innerJoin on ls rs).map Prod.fst = ls := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [innerJoin, List.flatMap_cons, List.map_append] at ih ⊢
    rw [ih fun l' h => some l' (List.mem_cons_of_mem _ h)]
    have h := one l
    have ne := some l (List.mem_cons_self ..)
    generalize hits on rs l = ms at h ne
    match ms, h with
    | [_], _ => rfl
    | [], _ => exact absurd rfl ne
    | _ :: _ :: _, h => exact absurd h (by simp)

/-- SQL `=` after coercing both keys to FLOAT64: integers beyond 2^53 round. -/
def toFloat (x : Int) : Int := if x.natAbs ≤ 2 ^ 53 then x else x / 2 * 2

def floatEq (probe : Int) (key : Int) : Bool := toFloat probe == toFloat key

/-- Negative control for the type guard: an INT64 key unique as written
    still hits a FLOAT64 probe twice, so the LEFT JOIN repeats the row. -/
theorem coercion_counterexample :
    ([2 ^ 53, 2 ^ 53 + 1] : List Int).Pairwise (· ≠ ·) ∧
      (leftJoin floatEq [2 ^ 53] [2 ^ 53, 2 ^ 53 + 1]).map Prod.fst ≠ [2 ^ 53] := by
  decide

/-- Negative control for uniqueness: a repeated key repeats the row. -/
theorem duplicate_key_counterexample :
    (leftJoin (fun (a b : Nat) => a == b) [1] [1, 1]).map Prod.fst ≠ [1] := by decide

/-- Negative control for the foreign key: a row without a parent is lost by
    the INNER JOIN. -/
theorem missing_parent_counterexample :
    (innerJoin (fun (a b : Nat) => a == b) [1, 2] [1]).map Prod.fst ≠ [1, 2] := by decide

/-! ## R-REL-14: a join with a derived table unique on the compared columns -/

theorem any_hits (on : α → β → Bool) (l : α) :
    ∀ rs : List β, rs.any (on l) = !(hits on rs l).isEmpty
  | [] => rfl
  | r :: rs => by
    cases h : on l r
    · simpa [hits, h] using any_hits on l rs
    · simp [hits, h]

/-- Read through the left side only, an INNER JOIN with at most one match
    per row is the EXISTS filter. -/
theorem semi_join (on : α → β → Bool) (ls : List α) (rs : List β)
    (one : ∀ l, (hits on rs l).length ≤ 1) :
    (innerJoin on ls rs).map Prod.fst = ls.filter fun l => rs.any (on l) := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [innerJoin, List.flatMap_cons, List.map_append, List.filter_cons] at ih ⊢
    rw [ih, any_hits on l rs]
    have h := one l
    generalize hits on rs l = ms at h ⊢
    match ms, h with
    | [], _ => rfl
    | [_], _ => rfl
    | _ :: _ :: _, h => exact absurd h (by simp)

/-- Dropping the derived table's GROUP BY or DISTINCT inside EXISTS: the
    groups are the images of the rows, and the match decision depends only
    on the grouped columns. -/
theorem exists_groups {ρ : Type} (on : α → β → Bool) (gkey : ρ → β) (src : List ρ) (groups : List β)
    (image : ∀ g, g ∈ groups ↔ ∃ r ∈ src, gkey r = g) (l : α) :
    groups.any (on l) = src.any fun r => on l (gkey r) := by
  rw [Bool.eq_iff_iff, List.any_eq_true, List.any_eq_true]
  constructor
  · rintro ⟨g, hg, h⟩
    obtain ⟨r, hr, rfl⟩ := (image g).mp hg
    exact ⟨r, hr, h⟩
  · rintro ⟨r, hr, h⟩
    exact ⟨gkey r, (image _).mpr ⟨r, hr, rfl⟩, h⟩

/-- Negative control: a derived table that is not unique on the compared
    columns repeats rows that EXISTS keeps once. -/
theorem semi_duplicate_counterexample :
    (innerJoin (fun (a b : Nat) => a == b) [1] [1, 1]).map Prod.fst ≠
      [1].filter fun l => [1, 1].any (fun b => l == b) := by decide

/-! ## R-REL-15: `LEFT JOIN d ... WHERE d.m IS NULL` as NOT EXISTS -/

/-- When `d.m` is never NULL in a matched row (the ON compares it, or it is
    a non-NULL constant), the rows with `d.m IS NULL` are exactly the padded
    ones. -/
theorem anti_join (on : α → β → Bool) (m : β → Option Int) (ls : List α) (rs : List β)
    (present : ∀ l r, on l r = true → (m r).isSome) :
    ((leftJoin on ls rs).filter fun p => (p.2.bind m).isNone).map Prod.fst =
      ls.filter fun l => !rs.any (on l) := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [leftJoin, List.flatMap_cons, List.filter_append, List.map_append,
      List.filter_cons] at ih ⊢
    rw [ih, any_hits on l rs]
    have hm : ∀ r ∈ hits on rs l, (m r).isSome := fun r hr => present l r (List.mem_filter.mp hr).2
    generalize hits on rs l = ms at hm ⊢
    match ms with
    | [] => simp
    | r :: rs' =>
      have hz : ((r :: rs').map fun x => (l, some x)).filter (fun p => (p.2.bind m).isNone) = [] :=
        List.filter_eq_nil_iff.mpr fun p hp => by
          obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hp
          have hx' := hm x hx
          cases h : m x
          · simp [h] at hx'
          · simp [h]
      simp only [hz]
      simp

/-- Negative control: a tested column that the ON does not compare can be
    NULL in a matched row, which the IS NULL test then keeps. -/
theorem anti_nullable_counterexample :
    ((leftJoin (fun (_ : Nat) (_ : Option Int) => true) [1] [none]).filter
        fun p => (p.2.bind id).isNone).map Prod.fst ≠
      [1].filter fun _ => !([none] : List (Option Int)).any (fun _ => true) := by decide

/-- Negative control for dropping the derived table's grouping inside NOT
    EXISTS: if a residual of the ON reads more than the grouped value (here
    which member represents the group), matching depends on the chosen row. -/
theorem representative_counterexample :
    ([(1, 0), (1, 5)] : List (Nat × Nat)).any (fun r => r.2 == 5) ≠
      ([(1, 0)] : List (Nat × Nat)).any (fun r => r.2 == 5) := by decide

#print axioms left_to_inner
#print axioms nullness_sound
#print axioms combine_sound
#print axioms truth_sound
#print axioms rejects_null_row
#print axioms is_null_counterexample
#print axioms nonstrict_counterexample
#print axioms at_most_one
#print axioms remove_left
#print axioms remove_inner
#print axioms coercion_counterexample
#print axioms duplicate_key_counterexample
#print axioms missing_parent_counterexample
#print axioms any_hits
#print axioms semi_join
#print axioms exists_groups
#print axioms semi_duplicate_counterexample
#print axioms anti_join
#print axioms anti_nullable_counterexample
#print axioms representative_counterexample

end JoinRules
