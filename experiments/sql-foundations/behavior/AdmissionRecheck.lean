import AdmissionPipeline
import ContainmentRules

/- Development-only strengthening of the modeled gate. The production
   verifier does not run this check. Lowering must preserve the source,
   projection and predicate and refuse unsupported observations. -/
namespace RustAdmission
open ProofAdmission RewriteGate

/-- The first argument identifies the masked section and its original
    source. The second identifies a query within that section. -/
abbrev Lower := Nat → Nat → Option Containment.Query

/-- INTERSECT ALL keeps the smaller multiplicity at each key. A checked
    inclusion suffices to remove one operand before comparing the results. -/
def reduce (fuel : Nat) (x : Containment.Query) : Containment.Query :=
  match x with
  | .combine .interAll l r =>
    if Containment.check fuel .bag l r then l
    else if Containment.check fuel .bag r l then r
    else x
  | _ => x

theorem reduce_sound (fuel : Nat) (x : Containment.Query)
    (R K : Type) [DecidableEq K] (db : Nat → List R) (value : R → Option Int)
    (key : R → K) (k : K) :
    Containment.count db value key k x = Containment.count db value key k (reduce fuel x) := by
  unfold reduce
  split
  · split
    · next l r h =>
      exact Nat.min_eq_left (Containment.sound fuel .bag l r h R K db value key k)
    · split
      · next l r _ h =>
        exact Nat.min_eq_right (Containment.sound fuel .bag r l h R K db value key k)
      · rfl
  · rfl

def sameBag (fuel : Nat) (x y : Option Containment.Query) : Bool :=
  match x, y with
  | some l, some r =>
    Containment.check fuel .bag (reduce fuel l) (reduce fuel r) &&
    Containment.check fuel .bag (reduce fuel r) (reduce fuel l)
  | _, _ => false

def checkedContext (fuel : Nat) (lower : Lower) (ctx : Context) : Context :=
  {ctx with evidence := fun a b q t =>
    let result := ctx.evidence a b q t
    {result with proven := result.proven && sameBag fuel (lower a q) (lower b t)}}

def BagEqual (l r : Containment.Query) : Prop :=
  ∀ (R K : Type) [DecidableEq K] (db : Nat → List R) (value : R → Option Int)
    (key : R → K) (k : K),
    Containment.count db value key k l = Containment.count db value key k r

theorem sameBag_sound {fuel : Nat} {x y : Option Containment.Query}
    (h : sameBag fuel x y = true) :
    ∃ l r, x = some l ∧ y = some r ∧ BagEqual l r := by
  cases x with
  | none => contradiction
  | some l =>
    cases y with
    | none => contradiction
    | some r =>
      have checks := Bool.and_eq_true_iff.mp h
      refine ⟨l,r,rfl,rfl,?_⟩
      intro R K _ db value key k
      rw [reduce_sound fuel l, reduce_sound fuel r]
      exact Nat.le_antisymm
        (Containment.sound fuel .bag _ _ checks.1 R K db value key k)
        (Containment.sound fuel .bag _ _ checks.2 R K db value key k)

/-- The modeled SQLX route with a second, independent check. For every
    changed aligned query pair on a non-layout path, a false positive
    supplied by the original prover cannot establish unequal result bags. -/
theorem rechecked_sqlx {p : Policy} {ctx : Context} {xs ys : List Section}
    {fuel : Nat} {lower : Lower}
    {success independent attached : Bool} {plan : RewriteEvidence.Plan}
    (ok : trusted attached (RewriteEvidence.verify false success independent
      (sqlx (checkSql p (checkedContext fuel lower ctx)) (some xs) (some ys)) plan) = true)
    {x y : Section} (pair : (x,y) ∈ xs.zip ys)
    (diff : x.text ≠ y.text) (meaningful : ¬ (x.blank = true ∧ y.blank = true))
    {a b : Nat} (left : x.mask = some a) (right : y.mask = some b)
    (changed : ctx.layout a b = false) :
    ∃ l r, ctx.parse a = some l ∧ ctx.parse b = some r ∧
      ∀ s t, (s,t) ∈ l.body.zip r.body →
        ∀ q u, s.query = some q → t.query = some u → q.id ≠ u.id →
          q.order = u.order ∧ permits p (project (ctx.evidence a b q.id u.id).assessment) = true ∧
          ∃ m n, lower a q.id = some m ∧ lower b u.id = some n ∧ BagEqual m n := by
  obtain ⟨_,_,_,_,_,_,_,i,j,hi,hj,path⟩ := sqlx_authorization ok pair diff meaningful
  have ai := Option.some.inj (hi.symm.trans left)
  have bj := Option.some.inj (hj.symm.trans right)
  subst i
  subst j
  rcases path with layout | ⟨l,r,hl,hr,_,_,just⟩
  · change ctx.layout a b = true at layout
    simp [changed] at layout
  refine ⟨l,r,hl,hr,?_⟩
  intro s t hst q u hq hu neq
  obtain ⟨order,status,permitted⟩ := just s t hst q u hq hu neq
  exact ⟨order,permitted,sameBag_sound (Bool.and_eq_true_iff.mp status).2⟩

-- DISTINCT can preserve membership while changing multiplicities.
example :
    let l := Containment.Query.select 0 false none
    let r := Containment.Query.select 0 true none
    Containment.check 0 .set l r = true ∧ Containment.check 0 .set r l = true ∧
      sameBag 0 (some l) (some r) = false := by decide

-- The independent route can accept a changed pair.
example :
    let l := Containment.Query.select 0 false (some 7)
    let r := Containment.Query.select 0 false (some 3)
    sameBag 0 (some (.combine .interAll l r)) (some l) = true := by decide

#print axioms sameBag_sound
#print axioms rechecked_sqlx
end RustAdmission
