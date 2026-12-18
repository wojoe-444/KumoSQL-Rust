import RustScript
import ScriptChecks

/- VP-05.O1 over the generated projection of `statement_pair` (--script,
   RustScript.lean): the header route with the statement semantics of
   ScriptComposition. -/
namespace HeaderProof
open ScriptComposition ScriptChecks RustScript

variable {V H Q S F : Type}

/-- The dispatch of `statement_pair`, read on the modeled statements: a bare
    query, a statement `header` reads (its shell and query), or another
    statement. -/
def shape : Shape (Stmt H Q S) (Shell H) Q where
  query
    | .query q => some q
    | _ => none
  header
    | .shell h q => some (h, q)
    | _ => none
  view h := h.kind == .createView
  insert h := h.kind == .insert

variable [DecidableEq H] [DecidableEq Q] [DecidableEq S]

/-- VP-05.O1: two CREATE TABLE AS, CREATE VIEW or INSERT ... SELECT statements
    that the generated `statement_pair` proves, with the recorded assumptions
    holding, have equal headers (the same kind, object and options) and step
    equivalent databases that meet the declared facts to equivalent databases:
    the same rows written to the same object with the same options. A view's
    queries are proven with no declared facts, so the stored definitions are
    equivalent on every later database. The soundness of the inner verdict
    and of `columns_agree` are separate obligations (VP-01 to VP-04, VP-05.O2). -/
theorem header_sound
    (sem : Sem V Q S) (Facts : Option F → DB V Q → Prop) (holds : String → Prop)
    (parsed : Option F → Bool → Q → Q → Option (List String))
    (cols : Option F → Bool → Q → Q → Bool)
    (gate : Option F → Stmt H Q S → List String × List String)
    (cong : Congruent sem)
    (bare : ∀ d, Facts none d)
    (psound : ∀ fs dyn a b xs, parsed fs dyn a b = some xs → (∀ x ∈ xs, holds x) →
      ∀ d, Facts fs d → OptRel RowsEq (sem.eval a d) (sem.eval b d))
    (csound : ∀ fs names a b, cols fs names a b = true → ∀ d, Facts fs d → ∀ r s,
      sem.eval a d = some r → sem.eval b d = some s → ColsMatch names r s)
    (fs : Option F) (dynamic : Bool) (h k : Shell H) (a b : Q) (out : List String)
    (d e : DB V Q) :
    statementPair shape parsed cols gate fs dynamic (.shell h a) (.shell k b) = some out →
      (∀ x ∈ out, holds x) → Facts fs d → DBEquiv sem d e →
      h = k ∧ OptRel (DBEquiv sem) (shellEffect sem h a d) (shellEffect sem k b e) := by
  intro ok hold fd de
  simp only [statementPair, shape] at ok
  by_cases hk : h = k
  · subst hk
    refine ⟨rfl, ?_⟩
    rw [if_neg (by simp)] at ok
    by_cases v : h.kind = .createView
    · have bare_inner : (if (h.kind == .createView && fs.isSome) = true then none else fs) = none := by
        cases fs <;> simp [v]
      simp only [bare_inner] at ok
      split at ok
      · cases ok
      rename_i xs px
      split at ok
      · rename_i c
        cases ok
        have p := psound none dynamic a b out px hold
        have qe : QEquiv sem a b := by
          intro d'
          have rows := p d' (bare d')
          have cs := csound none true a b (by simpa [v] using c) d' (bare d')
          revert rows cs
          cases sem.eval a d' <;> cases sem.eval b d' <;> simp [OptRel, ColsMatch]
          exact fun r cs => ⟨cs, r⟩
        exact shellC_sound h (fun _ => qe) (fun t => by rw [v] at t; cases t)
          (fun t => by rw [v] at t; cases t) de
      · cases ok
    · have same : (if (h.kind == .createView && fs.isSome) = true then none else fs) = fs := by
        simp [v]
      simp only [same] at ok
      split at ok
      · cases ok
      rename_i xs px
      split at ok
      · rename_i c
        cases ok
        have p := psound fs dynamic a b out px hold
        refine shellC_sound h (fun t => absurd t v) (fun t => ?_) (fun t => ?_) de
        · exact combine (p d fd)
            (fun r s hr hs => by
              simpa [ColsMatch] using csound fs true a b (by simpa [t] using c) d fd r s hr hs)
            (cong b d e de)
        · exact combineTy (p d fd)
            (fun r s hr hs => by
              simpa [ColsMatch] using csound fs false a b (by simpa [t] using c) d fd r s hr hs)
            (cong b d e de)
      · cases ok
  · rw [if_pos hk] at ok
    cases ok

#print axioms header_sound

end HeaderProof
