/- Admission rules of the prover (docs/prover-rule-audit.md, section 2.1):
   R-GATE-02 (`equivalence.rs:single_query`), R-GATE-03 (`canonical.rs:precheck`)
   and R-GATE-11 (`smt.rs:static_proof_with` in ordered mode).

   R-GATE-02: a side is proved only when it parses to exactly one query.
   R-GATE-03: canonical forms sort and merge conjuncts and rename aliases to
   reserved names, so the precheck refuses more than one positional `?` and
   any use of a reserved name. The theorems show that, under those checks,
   sorting conjuncts keeps every parameter binding and the alias renaming
   keeps every name lookup. The negative controls show what goes wrong when a
   check is dropped. The other constructs the precheck refuses (pipe syntax,
   recursive `WITH` and the rest) are outside every model, so refusing them
   is the rule.
   R-GATE-11: ordered mode needs `ORDER BY` on both sides. Two outputs that
   are the same bag and both sorted on a key with no ties are the same list.
   With ties, or with no `ORDER BY`, they need not be, which is why Rust
   attaches the tie diagnostic. -/
namespace GateRules

/-! ## R-GATE-02: one query per side -/

inductive Stmt (Q : Type) where
  | query (q : Q)
  | other (n : Nat)

/-- `single_query`: exactly one statement, and it is a query. -/
def single {Q : Type} : List (Stmt Q) → Option Q
  | [.query q] => some q
  | _ => none

theorem single_iff {Q : Type} (ss : List (Stmt Q)) (q : Q) :
    single ss = some q ↔ ss = [.query q] := by
  constructor
  · intro h
    match ss, h with
    | [.query _], h => cases h; rfl
  · intro h
    subst h
    rfl

/-- Negative control: reading only the first statement would equate a
    script that also runs a later statement with the bare query. -/
theorem script_counterexample :
    ([.query 1, .other 0] : List (Stmt Nat)).head? = ([.query 1] : List (Stmt Nat)).head? ∧
      single ([.query 1, .other 0] : List (Stmt Nat)) = none := ⟨rfl, rfl⟩

/-! ## R-GATE-03: positional parameters -/

inductive Param where
  | pos
  | named (n : String)

/-- A conjunct `col = param`. -/
structure Conj where
  col : Nat
  p : Param

def isPos (c : Conj) : Bool :=
  match c.p with
  | .pos => true
  | .named _ => false

def posCount (cs : List Conj) : Nat := (cs.filter isPos).length

/-- Binding: the i-th `?` in text order takes the i-th supplied value, a named
    parameter takes its own value. -/
def bindL (env : String → Int) : List Int → List Conj → List (Nat × Int)
  | _, [] => []
  | vals, ⟨c, .pos⟩ :: cs => (c, vals.headD 0) :: bindL env vals.tail cs
  | vals, ⟨c, .named n⟩ :: cs => (c, env n) :: bindL env vals cs

def holdsAll (row : Nat → Int) (bs : List (Nat × Int)) : Bool :=
  bs.all fun b => row b.1 == b.2

def valueOf (x : Int) (env : String → Int) (c : Conj) : Int :=
  match c.p with
  | .pos => x
  | .named n => env n

theorem bind_none (env : String → Int) (x : Int) :
    ∀ (vals : List Int) (cs : List Conj), posCount cs = 0 →
      bindL env vals cs = cs.map fun c => (c.col, valueOf x env c)
  | _, [] => fun _ => rfl
  | vals, ⟨c, .pos⟩ :: cs => fun h => by
    simp [posCount, isPos] at h
  | vals, ⟨c, .named n⟩ :: cs => fun h => by
    have h' : posCount cs = 0 := by simpa [posCount, isPos] using h
    simp [bindL, valueOf, bind_none env x vals cs h']

theorem bind_one (env : String → Int) :
    ∀ (vals : List Int) (cs : List Conj), posCount cs ≤ 1 →
      bindL env vals cs = cs.map fun c => (c.col, valueOf (vals.headD 0) env c)
  | _, [] => fun _ => rfl
  | vals, ⟨c, .pos⟩ :: cs => fun h => by
    have h' : posCount cs = 0 := by
      simp [posCount, isPos] at h
      simpa [posCount] using h
    simp [bindL, valueOf, bind_none env (vals.headD 0) vals.tail cs h']
  | vals, ⟨c, .named n⟩ :: cs => fun h => by
    have h' : posCount cs ≤ 1 := by simpa [posCount, isPos] using h
    simp [bindL, valueOf, bind_one env vals cs h']

/-- With at most one positional `?`, reordering the conjuncts (as canonical
    forms do) keeps the meaning of the filter. -/
theorem reorder_one (env : String → Int) (vals : List Int) (row : Nat → Int)
    (cs ds : List Conj) (hp : cs.Perm ds) (h : posCount cs ≤ 1) :
    holdsAll row (bindL env vals cs) = holdsAll row (bindL env vals ds) := by
  have h' : posCount ds ≤ 1 := by
    have := (hp.filter isPos).length_eq
    simp only [posCount] at h ⊢
    omega
  rw [bind_one env vals cs h, bind_one env vals ds h']
  simp only [holdsAll]
  apply Bool.eq_iff_iff.mpr
  simp only [List.all_eq_true, List.mem_map]
  constructor
  · intro H b ⟨c, hc, e⟩
    exact H b ⟨c, hp.mem_iff.mpr hc, e⟩
  · intro H b ⟨c, hc, e⟩
    exact H b ⟨c, hp.mem_iff.mp hc, e⟩

/-- Negative control: two `?` swap their values when the conjuncts are
    reordered. -/
theorem positional_counterexample :
    holdsAll (fun i => if i = 0 then 5 else 6)
        (bindL (fun _ => 0) [5, 6] [⟨0, .pos⟩, ⟨1, .pos⟩]) = true ∧
      holdsAll (fun i => if i = 0 then 5 else 6)
        (bindL (fun _ => 0) [5, 6] [⟨1, .pos⟩, ⟨0, .pos⟩]) = false ∧
      ([⟨0, .pos⟩, ⟨1, .pos⟩] : List Conj).Perm [⟨1, .pos⟩, ⟨0, .pos⟩] :=
  ⟨by decide, by decide, List.Perm.swap _ _ _⟩

/-! ## R-GATE-03: reserved alias names -/

def look (a : String) : List (String × Int) → Option Int
  | [] => none
  | (n, v) :: e => if n = a then some v else look a e

/-- The canonical renaming of the user alias `u` to the reserved `__t0`. -/
def canon (u n : String) : String := if n = u then "__t0" else n

def renameEnv (u : String) (env : List (String × Int)) : List (String × Int) :=
  env.map fun p => (canon u p.1, p.2)

theorem canon_inj (u n a : String) (hn : n ≠ "__t0") (ha : a ≠ "__t0") :
    canon u n = canon u a ↔ n = a := by
  unfold canon
  split <;> split <;> grind

/-- When no name in scope is the reserved one, renaming keeps every lookup. -/
theorem rename_lookup (u a : String) (ha : a ≠ "__t0") :
    ∀ env : List (String × Int), (∀ p ∈ env, p.1 ≠ "__t0") →
      look (canon u a) (renameEnv u env) = look a env
  | [] => fun _ => rfl
  | (n, v) :: e => fun h => by
    have hn : n ≠ "__t0" := h (n, v) (List.mem_cons_self ..)
    have ih := rename_lookup u a ha e fun p hp => h p (List.mem_cons_of_mem _ hp)
    simp only [renameEnv, List.map, look] at ih ⊢
    rw [ih]
    by_cases e1 : n = a
    · simp [e1]
    · have : ¬ canon u n = canon u a := fun x => e1 ((canon_inj u n a hn ha).mp x)
      simp [this, e1]

/-- Negative control: a query that already names `__t0` loses a binding when
    its alias `x` is renamed to `__t0`. -/
theorem reserved_counterexample :
    look "__t0" [("x", 1), ("__t0", 2)] = some 2 ∧
      look (canon "x" "__t0") (renameEnv "x" [("x", 1), ("__t0", 2)]) = some 1 := by
  decide

/-! ## R-GATE-11: ordered mode -/

/-- Two permutations of each other that are sorted by a relation that is
    antisymmetric on their elements are equal. -/
theorem sorted_perm_eq {α : Type} (R : α → α → Prop) :
    ∀ {l₁ l₂ : List α}, (∀ a ∈ l₁, ∀ b ∈ l₁, R a b → R b a → a = b) →
      l₁.Pairwise R → l₂.Pairwise R → l₁.Perm l₂ → l₁ = l₂
  | [], [], _, _, _, _ => rfl
  | [], _ :: _, _, _, _, p => absurd p.length_eq (by simp)
  | _ :: _, [], _, _, _, p => absurd p.length_eq (by simp)
  | a :: l₁, b :: l₂, anti, h₁, h₂, p => by
    rw [List.pairwise_cons] at h₁ h₂
    have hab : a = b := by
      by_cases e : a = b
      · exact e
      · have ha : a ∈ l₂ := by
          rcases List.mem_cons.mp (p.mem_iff.mp (List.mem_cons_self ..)) with h | h
          · exact absurd h e
          · exact h
        have hb : b ∈ l₁ := by
          rcases List.mem_cons.mp (p.mem_iff.mpr (List.mem_cons_self ..)) with h | h
          · exact absurd h.symm e
          · exact h
        exact anti a (List.mem_cons_self ..) b (List.mem_cons_of_mem _ hb)
          (h₁.1 b hb) (h₂.1 a ha)
    subst hab
    rw [sorted_perm_eq R (fun x hx y hy => anti x (List.mem_cons_of_mem _ hx) y
      (List.mem_cons_of_mem _ hy)) h₁.2 h₂.2 ((List.perm_cons a).mp p)]

/-- Ordered mode: both sides return the same bag sorted on `key`, and no two
    different rows share a key value (a total order on the rows), so the
    sequences are equal. -/
theorem ordered_equal {α : Type} (key : α → Int) (o₁ o₂ : List α)
    (total : ∀ x ∈ o₁, ∀ y ∈ o₁, key x = key y → x = y)
    (s₁ : o₁.Pairwise fun x y => key x ≤ key y) (s₂ : o₂.Pairwise fun x y => key x ≤ key y)
    (bag : o₁.Perm o₂) : o₁ = o₂ :=
  sorted_perm_eq _ (fun a ha b hb h h' => total a ha b hb (by omega)) s₁ s₂ bag

/-- Negative control: rows tied on the `ORDER BY` key may come back in either
    order (the diagnostic Rust attaches). -/
theorem tie_counterexample :
    ([(1, 0), (1, 1)] : List (Int × Int)).Pairwise (fun x y => x.1 ≤ y.1) ∧
      ([(1, 1), (1, 0)] : List (Int × Int)).Pairwise (fun x y => x.1 ≤ y.1) ∧
      ([(1, 0), (1, 1)] : List (Int × Int)).Perm [(1, 1), (1, 0)] ∧
      ([(1, 0), (1, 1)] : List (Int × Int)) ≠ [(1, 1), (1, 0)] :=
  ⟨by decide, by decide, List.Perm.swap _ _ _, by decide⟩

/-- Negative control: without `ORDER BY` the same bag may come back in any
    order, so ordered mode refuses. -/
theorem unordered_counterexample :
    ([1, 2] : List Int).Perm [2, 1] ∧ ([1, 2] : List Int) ≠ [2, 1] :=
  ⟨List.Perm.swap _ _ _, by decide⟩

#print axioms single_iff
#print axioms script_counterexample
#print axioms bind_none
#print axioms bind_one
#print axioms reorder_one
#print axioms positional_counterexample
#print axioms canon_inj
#print axioms rename_lookup
#print axioms reserved_counterexample
#print axioms sorted_perm_eq
#print axioms ordered_equal
#print axioms tie_counterexample
#print axioms unordered_counterexample

end GateRules
