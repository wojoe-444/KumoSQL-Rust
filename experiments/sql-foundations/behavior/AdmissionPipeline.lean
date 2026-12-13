import AdmissionCorrespondence
import RewriteGate

/- Connect the source projection to modeled SQLX verification. Mask IDs
   identify static source pairs. The caller supplies parser results, the
   layout shortcut, routine agreement, proof status and assessment. -/
namespace RustAdmission
open ProofAdmission RewriteGate

structure Evidence where
  proven : Bool
  assessment : Input

structure Context where
  parse : Nat → Option Parsed
  layout : Proof
  routines : Proof
  evidence : Nat → Nat → Nat → Nat → Evidence

def authorized (p : Policy) (e : Evidence) : Bool :=
  e.proven && admitUse p e.assessment

def checkSql (p : Policy) (ctx : Context) (a b : Nat) : Bool :=
  sql (ctx.layout a b) (ctx.routines a b)
    (fun q r => authorized p (ctx.evidence a b q r)) (ctx.parse a) (ctx.parse b)

/-- A changed pair must keep final order and have both a positive verdict
    and a permitted assessment. Quantification covers every paired statement. -/
def justified (p : Policy) (ev : Nat → Nat → Evidence) (l r : Parsed) : Prop :=
  ∀ x y, (x,y) ∈ l.body.zip r.body →
    ∀ q t, x.query = some q → y.query = some t → q.id ≠ t.id →
      q.order = t.order ∧ (ev q.id t.id).proven = true ∧
        permits p (project (ev q.id t.id).assessment) = true

theorem parsed_authorization {p : Policy} {ctx : Context} {a b : Nat}
    (ok : checkSql p ctx a b = true) (changed : ctx.layout a b = false) :
    ∃ l r, ctx.parse a = some l ∧ ctx.parse b = some r ∧
      ctx.routines a b = true ∧
      l.body.map Statement.shell = r.body.map Statement.shell ∧
      justified p (ctx.evidence a b) l r := by
  unfold checkSql at ok
  rw [changed] at ok
  obtain ⟨l,r,hl,hr,routines,_,_⟩ := parsed ok
  rw [hl,hr] at ok
  refine ⟨l,r,hl,hr,routines,shells ok,?_⟩
  intro x y pair q t hq ht diff
  obtain ⟨order,admitted⟩ := ordered ok pair hq ht diff
  simp only [authorized, Bool.and_eq_true, admission_agrees] at admitted
  exact ⟨order,admitted⟩

/-- A planner pass cannot upgrade a changed SQLX section that fails either
    the static-mask check or the SQL check. The layout shortcut is explicit. -/
theorem sqlx_authorization {p : Policy} {ctx : Context} {xs ys : List Section}
    {success independent attached : Bool} {plan : RewriteEvidence.Plan}
    (ok : trusted attached (RewriteEvidence.verify false success independent
      (sqlx (checkSql p ctx) (some xs) (some ys)) plan) = true)
    {x y : Section} (pair : (x,y) ∈ xs.zip ys)
    (diff : x.text ≠ y.text) (meaningful : ¬ (x.blank = true ∧ y.blank = true)) :
    attached = true ∧ success = true ∧ independent = true ∧
    RewriteEvidence.compatible plan = true ∧ xs.map block = ys.map block ∧
    x.kind = none ∧ y.kind = none ∧
    ∃ a b, x.mask = some a ∧ y.mask = some b ∧
      (ctx.layout a b = true ∨
        ∃ l r, ctx.parse a = some l ∧ ctx.parse b = some r ∧
          ctx.routines a b = true ∧
          l.body.map Statement.shell = r.body.map Statement.shell ∧
          justified p (ctx.evidence a b) l r) := by
  rw [trust_agrees, ProofAdmission.trusted, Bool.and_eq_true, RewriteEvidence.changed] at ok
  obtain ⟨ha,hs,hi,checked,hp⟩ := ok
  obtain ⟨kx,ky,a,b,ax,byMask,h⟩ := static_change checked pair diff meaningful
  refine ⟨ha,hs,hi,hp,blocks checked,kx,ky,a,b,ax,byMask,?_⟩
  cases layout : ctx.layout a b with
  | true => exact Or.inl rfl
  | false => exact Or.inr (parsed_authorization h layout)

#print axioms parsed_authorization
#print axioms sqlx_authorization
end RustAdmission
