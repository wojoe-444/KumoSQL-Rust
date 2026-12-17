import ResolveProof
import CanonicalProof

/- lift_subqueries moves a FROM subquery into a new top-level CTE: the
   statement `C[(d)]` becomes `WITH n AS (d) C[n]`. This module proves when
   that preserves the result, using the CTE semantics of NameScope.

   The lifted context `c` must give back the original by substituting the new
   CTE (the new name is fresh, so no existing reference to a table `n` is
   captured), no binding inside `c` may rebind `n`, and the subquery may not
   read a name bound inside `c` (Rust refuses nested CTE references and
   correlated or lateral subqueries). Rust then re-canonicalizes both
   statements and keeps the lift only when the canonical texts agree, or when
   either side cannot be canonicalized. Parsing, printing, splicing, SQLX
   masking and the freshness check itself stay trusted.

   The second part models the corrected correlation check. Names here stand
   for both CTE names and range variables (the aliases of enclosing selects):
   a read binds to the innermost enclosing binding of its name. Rust used to
   treat a qualifier as internal to the subquery whenever any scope inside
   the subquery bound an alias of that name, so a read of an enclosing alias
   that another inner scope also binds escaped the check. Rust now resolves
   each read against its own scopes (Lifter::read), which is `free` below;
   lift_free proves that suffices, and hidden_counterexample shows the old
   test admits a lift that changes the result while inlining the new CTE back
   still gives the original statement, so the re-canonicalization check cannot
   catch it (the canonicalizer inlines CTE names, never range variables). -/
namespace LiftScope
open NameScope

variable {Bag : Type}

/-- Every table name a query reads or binds, an over-approximation of its
    free names. -/
def names : Q Bag → List String
  | .table n => [n]
  | .derived q => names q
  | .combine _ a b => names a ++ names b
  | .filter _ q => names q
  | .bind m d b => m :: names d ++ names b

/-- The lifted context respects the new binding. -/
def Safe (n : String) (d : Q Bag) : Q Bag → Prop
  | .table _ => True
  | .derived q => Safe n d q
  | .combine _ a b => Safe n d a ∧ Safe n d b
  | .filter _ q => Safe n d q
  | .bind m d' b => Safe n d d' ∧ m ≠ n ∧ m ∉ names d ∧ Safe n d b

theorem set_comm (env : Env Bag) {m n : String} (ne : m ≠ n) (x y : Bag) :
    (env.set m x).set n y = (env.set n y).set m x := by
  funext s
  simp only [Env.set]
  by_cases h₁ : s = n <;> by_cases h₂ : s = m <;> simp_all

/-- A query reads only its names from the environment. -/
theorem eval_agree (db : String → Bag) : ∀ (q : Q Bag) {e₁ e₂ : Env Bag},
    (∀ s ∈ names q, e₁ s = e₂ s) → eval db e₁ q = eval db e₂ q
  | .table n, _, _, h => by simp [eval, h n (by simp [names])]
  | .derived q, _, _, h => eval_agree db q h
  | .combine f a b, _, _, h => by
    simp only [eval]
    rw [eval_agree db a fun s m => h s (by simp [names, m]),
      eval_agree db b fun s m => h s (by simp [names, m])]
  | .filter f q, _, _, h => by simp only [eval]; rw [eval_agree db q h]
  | .bind m d b, e₁, e₂, h => by
    simp only [eval]
    have hd := eval_agree db d fun s k => h s (by simp [names, k])
    rw [hd]
    apply eval_agree db b
    intro s k
    simp only [Env.set]
    split
    · rfl
    · exact h s (by simp [names, k])

theorem subst_safe (db : String → Bag) (n : String) (d : Q Bag) :
    ∀ (c : Q Bag) (env : Env Bag), Safe n d c →
      eval db env (subst n d c) = eval db (env.set n (eval db env d)) c
  | .table m, env, _ => by
    unfold subst
    by_cases h : m = n <;> simp [h, eval, Env.set]
  | .derived q, env, h => subst_safe db n d q env h
  | .combine f a b, env, h => by
    simp only [subst, eval, subst_safe db n d a env h.1, subst_safe db n d b env h.2]
  | .filter f q, env, h => by simp only [subst, eval, subst_safe db n d q env h]
  | .bind m d' b, env, ⟨hd, ne, fresh, hb⟩ => by
    simp only [subst, if_neg ne, eval]
    rw [subst_safe db n d d' env hd, subst_safe db n d b _ hb]
    congr 1
    rw [eval_agree db d (e₁ := Env.set env m _) (e₂ := env) fun s k => by
      simp only [Env.set]; split
      · subst s; exact absurd k fresh
      · rfl]
    exact set_comm env ne _ _

/-- proof.lift: a lift whose context gives back the original by substitution
    and respects the new binding returns the original result. -/
theorem lift_eval (db : String → Bag) (env : Env Bag) {n : String} {d c q : Q Bag}
    (back : subst n d c = q) (safe : Safe n d c) :
    eval db env (.bind n d c) = eval db env q := by
  rw [← back, subst_safe db n d c env safe]
  rfl

/-- Negative control: lifting a subquery that reads a CTE of a nested WITH
    makes it read the table of that name instead. -/
theorem nested_counterexample :
    let db : String → Nat := fun s => if s = "m" then 1 else 2
    let original : Q Nat := .bind "m" (.table "u") (.derived (.table "m"))
    let lifted : Q Nat := .bind "x" (.table "m") (.bind "m" (.table "u") (.table "x"))
    eval db (fun _ => none) original = 2 ∧ eval db (fun _ => none) lifted = 1 := by
  decide

/-- Negative control: a new name that collides with a table the statement
    reads captures that reference. -/
theorem collision_counterexample :
    let db : String → Nat := fun s => if s = "t" then 1 else 2
    let d : Q Nat := .table "u"
    let original : Q Nat := .combine (· * 10 + ·) (.derived d) (.table "t")
    let lifted : Q Nat := .bind "t" d (.combine (· * 10 + ·) (.table "t") (.table "t"))
    eval db (fun _ => none) original = 21 ∧ eval db (fun _ => none) lifted = 22 := by
  decide

/-- The re-canonicalization check: when both statements canonicalize to the
    same form with steps that preserve observations under their recorded
    premises, they agree wherever those premises hold. Rust also accepts a
    lift when either side cannot be canonicalized; that case rests on
    lift_eval alone. -/
theorem verified_eval {Q' Db Out Prem : Type} {sem : Q' → Db → Out} {holds : Prem → Db → Prop}
    {steps : List (CanonicalForm.Step Q' Prem)}
    (ok : ∀ s ∈ steps, CanonicalForm.Preserves sem holds s) {before after form : Q'}
    {pb pa : List Prem} (hb : CanonicalForm.run steps before = some (form, pb))
    (ha : CanonicalForm.run steps after = some (form, pa)) (db : Db)
    (prem : ∀ p ∈ pb ++ pa, holds p db) : sem after db = sem before db :=
  (CanonicalForm.equal_forms ok hb ha db prem).symm

/-- The names a query reads that no binding inside it supplies, scope by
    scope. -/
def free : Q Bag → List String
  | .table n => [n]
  | .derived q => free q
  | .combine _ a b => free a ++ free b
  | .filter _ q => free q
  | .bind m d b => free d ++ (free b).filter (· != m)

theorem free_names : ∀ (q : Q Bag) {s : String}, s ∈ free q → s ∈ names q
  | .table _, _, h => h
  | .derived q, _, h => free_names q h
  | .combine _ a b, _, h => by
    simp only [free, names, List.mem_append] at h ⊢
    exact h.imp (free_names a) (free_names b)
  | .filter _ q, _, h => free_names q h
  | .bind m d b, _, h => by
    simp only [free, names, List.mem_append, List.mem_filter, List.mem_cons] at h ⊢
    rcases h with h | ⟨h, _⟩
    · have := free_names d h
      simp [this]
    · have := free_names b h
      simp [this]

/-- A query reads only its free names from the environment. -/
theorem eval_free (db : String → Bag) : ∀ (q : Q Bag) {e₁ e₂ : Env Bag},
    (∀ s ∈ free q, e₁ s = e₂ s) → eval db e₁ q = eval db e₂ q
  | .table n, _, _, h => by simp [eval, h n (by simp [free])]
  | .derived q, _, _, h => eval_free db q h
  | .combine f a b, _, _, h => by
    simp only [eval]
    rw [eval_free db a fun s m => h s (by simp [free, m]),
      eval_free db b fun s m => h s (by simp [free, m])]
  | .filter f q, _, _, h => by simp only [eval]; rw [eval_free db q h]
  | .bind m d b, e₁, e₂, h => by
    simp only [eval]
    rw [eval_free db d fun s k => h s (by simp [free, k])]
    apply eval_free db b
    intro s k
    simp only [Env.set]
    split
    · rfl
    · rename_i ne
      exact h s (by simp [free, k, ne])

/-- The lifted context respects the new binding, judged by free names: no
    binding inside the context rebinds the new name, and none binds a name
    the subquery reads freely. -/
def SafeFree (n : String) (d : Q Bag) : Q Bag → Prop
  | .table _ => True
  | .derived q => SafeFree n d q
  | .combine _ a b => SafeFree n d a ∧ SafeFree n d b
  | .filter _ q => SafeFree n d q
  | .bind m d' b => SafeFree n d d' ∧ m ≠ n ∧ m ∉ free d ∧ SafeFree n d b

theorem subst_free (db : String → Bag) (n : String) (d : Q Bag) :
    ∀ (c : Q Bag) (env : Env Bag), SafeFree n d c →
      eval db env (subst n d c) = eval db (env.set n (eval db env d)) c
  | .table m, env, _ => by
    unfold subst
    by_cases h : m = n <;> simp [h, eval, Env.set]
  | .derived q, env, h => subst_free db n d q env h
  | .combine f a b, env, h => by
    simp only [subst, eval, subst_free db n d a env h.1, subst_free db n d b env h.2]
  | .filter f q, env, h => by simp only [subst, eval, subst_free db n d q env h]
  | .bind m d' b, env, ⟨hd, ne, fresh, hb⟩ => by
    simp only [subst, if_neg ne, eval]
    rw [subst_free db n d d' env hd, subst_free db n d b _ hb]
    congr 1
    rw [eval_free db d (e₁ := Env.set env m _) (e₂ := env) fun s k => by
      simp only [Env.set]; split
      · subst s; exact absurd k fresh
      · rfl]
    exact set_comm env ne _ _

/-- proof.lift with the corrected check: a lift whose context gives back the
    original and in which no enclosing binding supplies a free read of the
    subquery returns the original result. Safe implies SafeFree, since free
    names are names. -/
theorem lift_free (db : String → Bag) (env : Env Bag) {n : String} {d c q : Q Bag}
    (back : subst n d c = q) (safe : SafeFree n d c) :
    eval db env (.bind n d c) = eval db env q := by
  rw [← back, subst_free db n d c env safe]
  rfl

/-- Every table name read anywhere in a query. -/
def reads : Q Bag → List String
  | .table n => [n]
  | .derived q => reads q
  | .combine _ a b => reads a ++ reads b
  | .filter _ q => reads q
  | .bind _ d b => reads d ++ reads b

/-- Every name bound anywhere in a query. -/
def bound : Q Bag → List String
  | .table _ => []
  | .derived q => bound q
  | .combine _ a b => bound a ++ bound b
  | .filter _ q => bound q
  | .bind m d b => m :: bound d ++ bound b

/-- The old correlated() test for one enclosing name `m`: the subquery does
    not read `m`, or some scope inside it binds `m`. -/
def oldClear (m : String) (d : Q Bag) : Bool := !(reads d).contains m || (bound d).contains m

/-- Negative control: the subquery reads the enclosing `o` and also binds an
    inner `o` elsewhere. The old test clears it, substituting the new CTE back
    gives the original (so the re-canonicalization check passes), and the
    lift reads another `o`. The free-name check refuses it. -/
theorem hidden_counterexample :
    let db : String → Nat := fun s => if s = "t" then 1 else if s = "v" then 2 else 3
    let d : Q Nat := .combine (· * 10 + ·) (.table "o") (.bind "o" (.table "v") (.table "o"))
    let original : Q Nat := .bind "o" (.table "t") (.derived d)
    let context : Q Nat := .bind "o" (.table "t") (.table "x")
    oldClear "o" d = true ∧ "o" ∈ free d ∧ subst "x" d context = original ∧
      eval db (fun _ => none) original = 12 ∧ eval db (fun _ => none) (.bind "x" d context) = 32 := by
  refine ⟨by decide, by decide, by simp [subst], by decide, by decide⟩

#print axioms set_comm
#print axioms eval_agree
#print axioms subst_safe
#print axioms lift_eval
#print axioms nested_counterexample
#print axioms collision_counterexample
#print axioms verified_eval
#print axioms free_names
#print axioms eval_free
#print axioms subst_free
#print axioms lift_free
#print axioms hidden_counterexample

end LiftScope
