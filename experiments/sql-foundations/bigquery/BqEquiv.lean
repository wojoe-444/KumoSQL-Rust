import BqTyping
import BagObservation

/-!
# Observational equivalence of closed queries

Observed: the output column types, optionally the output column names, and the result as a bag
of rows (no order: "If an `ORDER BY` clause isn't present, the order of the results of a query
isn't defined" [doc: query-syntax, "ORDER BY clause"]).

Errors. An error outcome is observed only as "the query fails": two error outcomes are equal,
an error and a value are different. Two queries are equivalent when *every* allowed outcome of
the first equals *every* allowed outcome of the second. So a query that may either fail or
return a value (an `AND` with an overflowing operand next to a `FALSE` one) is equivalent to
nothing, not even itself; `EquivOk` additionally rules out error outcomes altogether.
-/

namespace BqClosed

def ResEq : Res (List Row) → Res (List Row) → Prop
  | .ok a, .ok b => a.Perm b
  | .err, .err => True
  | _, _ => False

theorem ResEq.refl : ∀ o : Res (List Row), ResEq o o
  | .ok _ => List.Perm.refl _
  | .err => trivial

theorem ResEq.symm : ∀ {o₁ o₂ : Res (List Row)}, ResEq o₁ o₂ → ResEq o₂ o₁
  | .ok _, .ok _, h => List.Perm.symm h
  | .err, .err, _ => trivial

theorem ResEq.trans : ∀ {o₁ o₂ o₃ : Res (List Row)}, ResEq o₁ o₂ → ResEq o₂ o₃ → ResEq o₁ o₃
  | .ok _, .ok _, .ok _, h₁, h₂ => List.Perm.trans h₁ h₂
  | .err, .err, .err, _, _ => trivial

/-- Outcome equality (bag equality of rows, all errors alike) is an equivalence relation. -/
theorem resEq_equivalence : Equivalence ResEq := ⟨ResEq.refl, ResEq.symm, ResEq.trans⟩

/-- Bag equality is equality of every row's multiplicity (reusing `BagObservation`). Rows are
compared by value identity: `NULL` equals `NULL` here, unlike SQL `=`. -/
theorem bag_iff_multiplicity {a b : List Row} : a.Perm b ↔ ∀ row, a.count row = b.count row :=
  JoinTrial.BagObservation.perm_iff_multiplicity

/-- `UNION ALL` multiplicities add: "row `R` appears exactly `m + n` times". -/
theorem union_multiplicity {l r : Query} {a b : List Row} (hl : EvalQ l (.ok a)) (hr : EvalQ r (.ok b))
    (row : Row) : ∃ c, EvalQ (.unionAll l r) (.ok c) ∧ c.count row = a.count row + b.count row :=
  ⟨a ++ b, .union hl hr, List.count_append ..⟩

/-! ### Names -/

/-- How output column names are compared. `exact` compares the spelled names; `caseless` compares
them with ASCII case folding, as BigQuery matches column names ("Column names | No" case
sensitive [doc: lexical#case_sensitivity]). Anonymous columns have no name: their displayed
generated labels "can't be used like an alias" [doc: query-syntax#implicit_aliases] and are not
compared; nor is the renaming of duplicate result names (`a`, `a_1`)
[doc: query-syntax, "Duplicate aliases"], which depends only on the compared names. -/
inductive NameMode where
  | ignore
  | exact
  | caseless
  deriving DecidableEq, Repr

def foldNames (ns : List (Option String)) : List (Option (List Char)) := ns.map (·.map nameKey)

def namesAgree : NameMode → List (Option String) → List (Option String) → Bool
  | .ignore, _, _ => true
  | .exact, a, b => a == b
  | .caseless, a, b => foldNames a == foldNames b

theorem namesAgree_refl (m : NameMode) (a : List (Option String)) : namesAgree m a a = true := by
  cases m <;> simp [namesAgree]

theorem namesAgree_symm {m : NameMode} {a b : List (Option String)} (h : namesAgree m a b = true) :
    namesAgree m b a = true := by
  cases m <;> simp_all [namesAgree]

theorem namesAgree_trans {m : NameMode} {a b c : List (Option String)} (h₁ : namesAgree m a b = true)
    (h₂ : namesAgree m b c = true) : namesAgree m a c = true := by
  cases m <;> simp_all [namesAgree]

/-! ### Equivalence -/

/-- Both queries are in the static semantics with the same output column types, their names
agree under `m`, and every pair of allowed outcomes is equal. -/
def Equiv (m : NameMode) (q₁ q₂ : Query) : Prop :=
  (∃ ts, typeQuery q₁ = some ts ∧ typeQuery q₂ = some ts) ∧
  namesAgree m q₁.names q₂.names = true ∧
  ∀ o₁ o₂, EvalQ q₁ o₁ → EvalQ q₂ o₂ → ResEq o₁ o₂

/-- Equivalence where neither query can fail. -/
def EquivOk (m : NameMode) (q₁ q₂ : Query) : Prop :=
  Equiv m q₁ q₂ ∧ ¬ EvalQ q₁ .err ∧ ¬ EvalQ q₂ .err

/-- All allowed outcomes of the query are equal. -/
def Determinate (q : Query) : Prop := ∀ o₁ o₂, EvalQ q o₁ → EvalQ q o₂ → ResEq o₁ o₂

theorem Equiv.symm {m : NameMode} {q₁ q₂ : Query} (h : Equiv m q₁ q₂) : Equiv m q₂ q₁ := by
  obtain ⟨⟨ts, h₁, h₂⟩, hn, ho⟩ := h
  exact ⟨⟨ts, h₂, h₁⟩, namesAgree_symm hn, fun o₂ o₁ e₂ e₁ => (ho o₁ o₂ e₁ e₂).symm⟩

/-- Transitivity needs an outcome of the middle query: typing soundness provides one. -/
theorem Equiv.trans {m : NameMode} {q₁ q₂ q₃ : Query} (h₁ : Equiv m q₁ q₂) (h₂ : Equiv m q₂ q₃) :
    Equiv m q₁ q₃ := by
  obtain ⟨⟨ts, a₁, a₂⟩, n₁, o₁₂⟩ := h₁
  obtain ⟨⟨us, b₂, b₃⟩, n₂, o₂₃⟩ := h₂
  rw [a₂] at b₂
  cases b₂
  obtain ⟨o, ho⟩ := evalQ_progress a₂
  exact ⟨⟨ts, a₁, b₃⟩, namesAgree_trans n₁ n₂,
    fun x z ex ez => (o₁₂ x o ex ho).trans (o₂₃ o z ho ez)⟩

/-- Equivalence is reflexive exactly on well-typed queries whose outcomes all agree. -/
theorem equiv_self_iff {m : NameMode} {q : Query} :
    Equiv m q q ↔ (∃ ts, typeQuery q = some ts) ∧ Determinate q := by
  constructor
  · rintro ⟨⟨ts, h, _⟩, _, ho⟩
    exact ⟨⟨ts, h⟩, ho⟩
  · rintro ⟨⟨ts, h⟩, ho⟩
    exact ⟨⟨ts, h, h⟩, namesAgree_refl m _, ho⟩

/-- Equivalent queries are each determinate. -/
theorem Equiv.determinate_left {m : NameMode} {q₁ q₂ : Query} (h : Equiv m q₁ q₂) : Determinate q₁ :=
  (equiv_self_iff.1 (h.trans h.symm)).2

theorem determinate_iff {q : Query} : Determinate q ↔ ¬ ((outQ q).1.isSome = true ∧ (outQ q).2 = true) := by
  have iff := evalQ_iff q
  constructor
  · rintro hd ⟨hv, he⟩
    obtain ⟨rows, hr⟩ := Option.isSome_iff_exists.1 hv
    exact hd _ _ ((iff.1 rows).2 hr) (iff.2.2 he)
  · intro hn o₁ o₂ e₁ e₂
    cases o₁ with
    | ok a =>
      cases o₂ with
      | ok b => rw [evalQ_ok_unique e₁ e₂]; exact List.Perm.refl _
      | err => exact hn ⟨by simp [(iff.1 a).1 e₁], iff.2.1 e₂⟩
    | err =>
      cases o₂ with
      | ok b => exact hn ⟨by simp [(iff.1 b).1 e₂], iff.2.1 e₁⟩
      | err => trivial

/-! ### A decision procedure -/

def InOut (p : Option (List Row) × Bool) : Res (List Row) → Prop
  | .ok rows => p.1 = some rows
  | .err => p.2 = true

theorem evalQ_iff_in (q : Query) (o : Res (List Row)) : EvalQ q o ↔ InOut (outQ q) o := by
  cases o with
  | ok rows => exact (evalQ_iff q).1 rows
  | err => exact (evalQ_iff q).2

def resultsAgree (p r : Option (List Row) × Bool) : Bool :=
  (match p.1, r.1 with
   | some a, some b => a.isPerm b
   | _, _ => true) &&
  !(p.1.isSome && r.2) && !(p.2 && r.1.isSome)

theorem resultsAgree_iff (p r : Option (List Row) × Bool) :
    (∀ o₁ o₂, InOut p o₁ → InOut r o₂ → ResEq o₁ o₂) ↔ resultsAgree p r = true := by
  obtain ⟨a, ea⟩ := p
  obtain ⟨b, eb⟩ := r
  constructor
  · intro h
    have okok : ∀ x y, a = some x → b = some y → x.Perm y := fun x y hx hy =>
      h (.ok x) (.ok y) hx hy
    have okerr : ∀ x, a = some x → eb = true → False := fun x hx he =>
      h (.ok x) .err hx he
    have errok : ∀ y, ea = true → b = some y → False := fun y he hy =>
      h .err (.ok y) he hy
    cases a <;> cases b <;> cases ea <;> cases eb <;>
      simp_all [resultsAgree, List.isPerm_iff]
  · intro h o₁ o₂ i₁ i₂
    cases a <;> cases b <;> cases ea <;> cases eb <;> cases o₁ <;> cases o₂ <;>
      simp_all [resultsAgree, InOut, ResEq, List.isPerm_iff]

def equivB (m : NameMode) (q₁ q₂ : Query) : Bool :=
  match typeQuery q₁, typeQuery q₂ with
  | some a, some b => a == b && namesAgree m q₁.names q₂.names && resultsAgree (outQ q₁) (outQ q₂)
  | _, _ => false

/-- The specification's equivalence is decidable by computation. -/
theorem equivB_iff (m : NameMode) (q₁ q₂ : Query) : equivB m q₁ q₂ = true ↔ Equiv m q₁ q₂ := by
  have outs : (∀ o₁ o₂, EvalQ q₁ o₁ → EvalQ q₂ o₂ → ResEq o₁ o₂) ↔
      resultsAgree (outQ q₁) (outQ q₂) = true := by
    rw [← resultsAgree_iff]
    simp only [evalQ_iff_in]
  unfold equivB Equiv
  rw [outs]
  cases h₁ : typeQuery q₁ <;> cases h₂ : typeQuery q₂ <;> simp only [reduceCtorEq, false_and,
    exists_false, Bool.false_eq_true, and_false, Option.some.injEq, Bool.and_eq_true, beq_iff_eq]
  rename_i a b
  constructor
  · rintro ⟨⟨rfl, hn⟩, ho⟩; exact ⟨⟨a, rfl, rfl⟩, hn, ho⟩
  · rintro ⟨⟨ts, rfl, rfl⟩, hn, ho⟩; exact ⟨⟨rfl, hn⟩, ho⟩

instance (m : NameMode) (q₁ q₂ : Query) : Decidable (Equiv m q₁ q₂) :=
  decidable_of_iff _ (equivB_iff m q₁ q₂)

end BqClosed
