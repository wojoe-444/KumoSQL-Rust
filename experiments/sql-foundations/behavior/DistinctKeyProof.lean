import SetRuleProof

/- Dropping DISTINCT over a declared unique key, by how the key compares
   (R-REL-12, F-01; VP-03.O10 and VP-03.O12).

   DISTINCT, GROUP BY and PARTITION BY group values under the column's
   grouping equality: a collation, or the float classes that put 0.0 and -0.0
   together. A declared key is about values. Rust classifies each key column
   (schema.rs `key_comparison`) and this file proves the classification sound:

   * a declared type whose grouping reflects value identity (INT64, DATE, ...,
     and STRING with no collation other than binary) proves unconditionally;
   * a column whose type does not say proves under the recorded premise that
     it compares by exact value (`EXACT_VALUE_PREMISE`), and needs it;
   * FLOAT64 and a non-binary collation are refused: each has a
     counterexample.

   The same grouping equality decides the functional-dependency rewrite of
   DISTINCT k, d into GROUP BY k (FdRewriteProof.drop_determined, which
   compares by identity). Value models are small: strings are code point
   lists, a float is a sign and a magnitude (NaN aside). The mapping of
   declared type names onto these classes stays trusted. -/
namespace DistinctKey
open SetRules

/-- A grouping equality reflects identity: values it groups together are
    equal. -/
def ReflectsIdentity {α : Type} (eq : α → α → Bool) : Prop :=
  ∀ a b, eq a b = true → a = b

/-- DISTINCT keeps every row when no earlier row (or row already seen) is
    grouped with a later one. -/
theorem distinctBy_keeps {α : Type} (eq : α → α → Bool) :
    ∀ (seen rows : List α), (∀ s ∈ seen, ∀ x ∈ rows, eq s x = false) →
      rows.Pairwise (fun a b => eq a b = false) → distinctBy eq seen rows = rows
  | _, [], _, _ => rfl
  | seen, x :: xs, apart, pw => by
    rw [List.pairwise_cons] at pw
    have fresh : seen.any (eq · x) = false := by
      rw [List.any_eq_false]
      intro s hs
      simp [apart s hs x (List.mem_cons_self ..)]
    simp only [distinctBy, fresh, Bool.false_eq_true, if_false]
    congr 1
    apply distinctBy_keeps eq (x :: seen) xs _ pw.2
    intro s hs y hy
    rcases List.mem_cons.mp hs with rfl | hs
    · exact pw.1 y hy
    · exact apart s hs y (List.mem_cons_of_mem _ hy)

/-- R-REL-12 under a grouping equality: the output rows hold a key that is
    unique by value, and two output rows grouped together have the same key
    value. Then DISTINCT changes nothing. -/
theorem distinct_by_key {α β κ : Type} (eq : β → β → Bool) (out : α → β) (key : α → κ)
    (rows : List α) (unique : rows.Pairwise fun a b => key a ≠ key b)
    (holds : ∀ a b, eq (out a) (out b) = true → key a = key b) :
    distinctBy eq [] (rows.map out) = rows.map out := by
  apply distinctBy_keeps
  · intro s hs; cases hs
  · rw [List.pairwise_map]
    refine unique.imp fun {a b} h => ?_
    cases e : eq (out a) (out b)
    · rfl
    · exact absurd (holds a b e) h

/-! ## The classification -/

/-- Declared key column types, by how they group. `exact` stands for every
    type whose grouping is value identity (INT64, NUMERIC, BIGNUMERIC, BOOL,
    BYTES, DATE, DATETIME, TIME, TIMESTAMP). Rust's key_comparison also
    refuses INTERVAL and the FLOAT and DOUBLE spellings; the model's inexact
    cases are FLOAT64 and a collated STRING. -/
inductive Declared
  | exact
  | binaryString
  | collatedString
  | float64
  deriving DecidableEq

/-- A key column: a declared type, or none (or one Rust does not classify). -/
inductive KeyType
  | declared (t : Declared)
  | undeclared
  deriving DecidableEq

/-- What Rust does with a key column (`KeyComparison`). -/
inductive Verdict
  /-- `Exact`: prove; the premise is the declared type. -/
  | prove
  /-- `Assumed`: prove, recording and disclosing that the column compares by
      exact value. -/
  | proveUnder
  /-- `Inexact`: keep DISTINCT. -/
  | refuse
  deriving DecidableEq

def classify : KeyType → Verdict
  | .declared .exact | .declared .binaryString => .prove
  | .undeclared => .proveUnder
  | .declared .collatedString | .declared .float64 => .refuse

/-- Values: an exact scalar as an integer, a string as code points, a float as
    (negative, magnitude). -/
abbrev Val : Declared → Type
  | .exact => Int
  | .binaryString => List Nat
  | .collatedString => List Nat
  | .float64 => Bool × Nat

/-- und:ci folds ASCII capitals to lower case. -/
def lower (c : Nat) : Nat := if 65 ≤ c ∧ c ≤ 90 then c + 32 else c

/-- How DISTINCT groups values of each declared type. -/
def grouping : (t : Declared) → Val t → Val t → Bool
  | .exact => fun a b => a == b
  | .binaryString => fun a b => a == b
  | .collatedString => fun a b => a.map lower == b.map lower
  | .float64 => fun a b => a.2 == b.2 && (a.2 == 0 || a.1 == b.1)

/-- Every type Rust proves over groups by value identity. -/
theorem exact_reflects : ∀ {t : Declared}, classify (.declared t) = .prove →
    ReflectsIdentity (grouping t)
  | .exact, _ => fun a b h => by simpa [grouping] using h
  | .binaryString, _ => fun a b h => by simpa [grouping] using h
  | .collatedString, h => by cases h
  | .float64, h => by cases h

/-- Exact keys are sound unconditionally: when grouping the output rows groups
    their key values, DISTINCT over a key unique by value changes nothing. -/
theorem exact_key_sound {α β : Type} {t : Declared}
    (exact : classify (.declared t) = .prove)
    (eq : β → β → Bool) (out : α → β) (key : α → Val t) (rows : List α)
    (unique : rows.Pairwise fun a b => key a ≠ key b)
    (refines : ∀ a b, eq (out a) (out b) = true → grouping t (key a) (key b) = true) :
    distinctBy eq [] (rows.map out) = rows.map out :=
  distinct_by_key eq out key rows unique fun a b h => exact_reflects exact _ _ (refines a b h)

/-- A key whose type does not say is sound under the recorded premise: if its
    grouping reflects identity (binary collation, no FLOAT64), DISTINCT over
    the key changes nothing. -/
theorem untyped_key_sound_under_premise {α β κ : Type}
    (_ : classify .undeclared = .proveUnder)
    (eqK : κ → κ → Bool) (premise : ReflectsIdentity eqK)
    (eq : β → β → Bool) (out : α → β) (key : α → κ) (rows : List α)
    (unique : rows.Pairwise fun a b => key a ≠ key b)
    (refines : ∀ a b, eq (out a) (out b) = true → eqK (key a) (key b) = true) :
    distinctBy eq [] (rows.map out) = rows.map out :=
  distinct_by_key eq out key rows unique fun a b h => premise _ _ (refines a b h)

/-- The premise is needed: a key whose type does not say may be a collated
    STRING, and then 'A' and 'a' (unique by value) are one DISTINCT row. -/
theorem untyped_key_needs_premise :
    ∃ eqK : List Nat → List Nat → Bool,
      ([[65], [97]] : List (List Nat)).Nodup ∧
        distinctBy eqK [] [[65], [97]] ≠ [[65], [97]] :=
  ⟨grouping .collatedString, by decide, by decide⟩

/-- Every type Rust refuses groups two values that differ: a key unique by
    value still loses a row under DISTINCT. -/
theorem inexact_counterexample : ∀ {t : Declared}, classify (.declared t) = .refuse →
    ∃ keys : List (Val t), keys.Nodup ∧ distinctBy (grouping t) [] keys ≠ keys
  | .exact, h => by cases h
  | .binaryString, h => by cases h
  | .collatedString, _ =>
    ⟨[[65], [97]], by decide, by decide⟩
  | .float64, _ =>
    ⟨[(false, 0), (true, 0)], by decide, by decide⟩

/-- The verdicts are exhaustive: each key column is proved over, proved over
    under the disclosed premise, or refused with a counterexample. -/
theorem classification_complete (k : KeyType) :
    classify k = .prove ∨ classify k = .proveUnder ∨ classify k = .refuse := by
  cases k with
  | declared t => cases t <;> simp [classify]
  | undeclared => simp [classify]

/-! ## DISTINCT k, d to GROUP BY k (fd_rewrite.rs)

   With `k → d` by value, DISTINCT over (k, d) and GROUP BY k form the same
   classes exactly when grouping k reflects identity. Rust applies the same
   classification to the determinant before the rewrite (and to GROUP BY and
   PARTITION BY dependents). -/

/-- With a determinant whose grouping reflects identity, grouping by (k, d)
    and by k agree on rows satisfying the dependency. -/
theorem determinant_classes {ρ κ δ : Type} [DecidableEq δ] (eqK : κ → κ → Bool)
    (premise : ReflectsIdentity eqK) (k : ρ → κ) (d : ρ → δ)
    (fd : ∀ a b, k a = k b → d a = d b) (a b : ρ) :
    (eqK (k a) (k b) && decide (d a = d b)) = eqK (k a) (k b) := by
  cases e : eqK (k a) (k b)
  · rfl
  · simp [fd a b (premise _ _ e)]

/-- Negative control: under und:ci the rows ('A', 1) and ('a', 2) satisfy
    k → d by value, yet DISTINCT k, d keeps two rows and GROUP BY k one. -/
theorem collated_determinant_counterexample :
    let rows : List (List Nat × Nat) := [([65], 1), ([97], 2)]
    let eqK := grouping .collatedString
    (distinctBy (fun x y => eqK x.1 y.1 && x.2 == y.2) [] rows).length = 2 ∧
      (distinctBy (fun x y => eqK x.1 y.1) [] rows).length = 1 := by
  decide

#print axioms distinctBy_keeps
#print axioms distinct_by_key
#print axioms exact_reflects
#print axioms exact_key_sound
#print axioms untyped_key_sound_under_premise
#print axioms untyped_key_needs_premise
#print axioms inexact_counterexample
#print axioms classification_complete
#print axioms determinant_classes
#print axioms collated_determinant_counterexample

end DistinctKey
