import RustScript
import IdentityProof

/-!
Theorems over the generated projection of `prove_statements`,
`statement_pair` and `script_routine_calls_match`
(crates/kumosql-prover/src/equivalence.rs, translated by
`experiments/proof-coverage/src/admission/script.rs` into RustScript.lean).

* VP-07.O4 (`routines_sound`): when the generated routine check passes, each
  statement pair reaches the same script-local functions in the same order,
  for every resolver that reaches a script function only through a folded
  name the scripts create.
* VP-07.O1 (`script_sound`): when the generated script check succeeds, and
  every pair verdict it consumed is sound from a state meeting the facts that
  pair was given, the two scripts run from equivalent states to equivalent
  states with equivalent statement results, or both stop with an error.
* VP-06.O2 (`pair_discloses`, `script_discloses`, `masked_refused`): an
  identical pair in a dynamic SQLX file records the compilation premise
  that the dynamic query route records, the premise survives the script
  loop, and no admission policy authorizes automatic use of the result.
-/
namespace ScriptProof
open RustScript ScriptRoutines

/-! VP-07.O4: script-local routines. -/

theorem localCalls_agree (cs : List Name) (s : St) :
    RustScript.localCalls cs s = ScriptRoutines.localCalls cs s := by
  simp [RustScript.localCalls, ScriptRoutines.localCalls]

theorem routines_agree (l r : List St) :
    RustScript.routinesMatch l r = ScriptRoutines.routinesMatch l r := by
  have h : ∀ cs, (fun p : St × St => RustScript.localCalls cs p.1 == RustScript.localCalls cs p.2) =
      (fun p => ScriptRoutines.localCalls cs p.1 == ScriptRoutines.localCalls cs p.2) := by
    intro cs; funext p; simp [localCalls_agree]
  simp only [RustScript.routinesMatch, ScriptRoutines.routinesMatch, RustScript.created,
    ScriptRoutines.created, h]
  cases ((l ++ r).filterMap fun s => s.creates.map fold).isEmpty <;> rfl

/-- VP-07.O4. `resolve` is any resolution rule for calls given the scripts'
    definitions `defs`: it may fold case or not, provided a call reaches a
    script function only when its folded spelling names one. -/
theorem routines_sound {B : Type} (resolve : List (Name × B) → Name → Callee B)
    (loc : ScriptRoutines.Local resolve) (defs : List (Name × B)) (l r : List St)
    (sub : ∀ d ∈ defs, fold d.1 ∈ ScriptRoutines.created l r) :
    RustScript.routinesMatch l r = true →
      ∀ p ∈ l.zip r, scriptCallees resolve defs p.1 = scriptCallees resolve defs p.2 := by
  intro ok
  rw [routines_agree] at ok
  exact calls_consistent loc sub ok

#print axioms routines_agree
#print axioms routines_sound

/-! VP-07.O1: sequential composition. -/

section
variable {S D R W : Type}

/-- Sequential execution: the statements run in order from the state the
    previous one left, and the first error stops the script. A statement
    outcome is `none` (an error) or the next state and the statement's result. -/
inductive Run (step : S → D → Option (D × R) → Prop) : List S → D → Option (D × List R) → Prop
  | nil (d : D) : Run step [] d (some (d, []))
  | error {s : S} {ss : List S} {d : D} : step s d none → Run step (s :: ss) d none
  | cons {s : S} {ss : List S} {d d' : D} {r : R} {o : Option (D × List R)} :
      step s d (some (d', r)) → Run step ss d' o →
      Run step (s :: ss) d (o.map fun x => (x.1, r :: x.2))

/-- Equivalent statement outcomes: both fail, or both succeed with
    equivalent states and results. -/
def OutRel (E : D → D → Prop) (Rr : R → R → Prop) : Option (D × R) → Option (D × R) → Prop
  | none, none => True
  | some (d, r), some (e, s) => E d e ∧ Rr r s
  | _, _ => False

/-- Pointwise related lists of the same length. -/
def AllRel (Rr : R → R → Prop) : List R → List R → Prop
  | [], [] => True
  | a :: as, b :: bs => Rr a b ∧ AllRel Rr as bs
  | _, _ => False

/-- Equivalent script outcomes: both stop with an error, or both finish
    with equivalent states and pointwise equivalent statement results. -/
def RunRel (E : D → D → Prop) (Rr : R → R → Prop) :
    Option (D × List R) → Option (D × List R) → Prop
  | none, none => True
  | some (d, rs), some (e, ss) => E d e ∧ AllRel Rr rs ss
  | _, _ => False

theorem pairs_acc (pair : W → S → S → Option (List String)) (written : S → W)
    (union : W → W → W) :
    ∀ (ls rs : List S) (w : W) (acc out : List String),
      pairs pair written union w ls rs acc = some out → ∀ x ∈ acc, x ∈ out
  | [], _, _, _, _, ok => by simp only [pairs] at ok; cases ok; exact fun _ m => m
  | _ :: _, [], _, _, _, ok => by simp only [pairs] at ok; cases ok; exact fun _ m => m
  | a :: ls, b :: rs, w, acc, out, ok => by
    simp only [pairs] at ok
    split at ok
    · exact fun x m => pairs_acc pair written union ls rs _ _ out ok x (List.mem_append_left _ m)
    · cases ok

theorem pairs_sound (step : S → D → Option (D × R) → Prop) (E : D → D → Prop)
    (Rr : R → R → Prop) (pair : W → S → S → Option (List String)) (written : S → W)
    (union : W → W → W) (Facts : W → D → Prop) (holds : String → Prop)
    (pairwise : ∀ w a b xs, pair w a b = some xs → (∀ x ∈ xs, holds x) →
      ∀ d e o o', Facts w d → E d e → step a d o → step b e o' → OutRel E Rr o o')
    (facts : ∀ w a b d d' r, Facts w d → step a d (some (d', r)) →
      Facts (union (union w (written a)) (written b)) d') :
    ∀ (ls rs : List S) (w : W) (acc out : List String),
      pairs pair written union w ls rs acc = some out → (∀ x ∈ out, holds x) →
      ls.length = rs.length →
      ∀ d e o o', Facts w d → E d e → Run step ls d o → Run step rs e o' → RunRel E Rr o o'
  | [], [], _, _, _, _, _, _, d, e, _, _, _, de, .nil _, .nil _ => ⟨de, trivial⟩
  | [], _ :: _, _, _, _, _, _, n, _, _, _, _, _, _, _, _ => by simp at n
  | _ :: _, [], _, _, _, _, _, n, _, _, _, _, _, _, _, _ => by simp at n
  | a :: ls, b :: rs, w, acc, out, ok, hA, n, d, e, o, o', fd, de, x, y => by
    simp only [pairs] at ok
    split at ok
    · rename_i xs hp
      have hx : ∀ t ∈ xs, holds t := fun t m =>
        hA t (pairs_acc pair written union ls rs _ _ out ok t (List.mem_append_right _ m))
      have one := pairwise w a b xs hp hx d e
      cases x with
      | error sx =>
        cases y with
        | error sy => trivial
        | cons sy _ => exact (one _ _ fd de sx sy).elim
      | cons sx rx =>
        cases y with
        | error sy => exact (one _ _ fd de sx sy).elim
        | cons sy ry =>
          rename_i d' r1 o1 e' r2 o2
          obtain ⟨de', rr⟩ := one _ _ fd de sx sy
          have rest := pairs_sound step E Rr pair written union Facts holds pairwise facts ls rs _ _
            out ok hA (by simpa using n) d' e' o1 o2 (facts w a b d d' r1 fd sx) de' rx ry
          revert rest
          cases o1 <;> cases o2 <;> simp [RunRel, AllRel, Option.map]
          exact fun a b => ⟨a, rr, b⟩
    · cases ok

theorem run_single {step : S → D → Option (D × R) → Prop} {s : S} {d : D}
    {o : Option (D × List R)} (x : Run step [s] d o) :
    ∃ p, step s d p ∧ o = p.map fun q => (q.1, [q.2]) := by
  cases x with
  | error h => exact ⟨none, h, rfl⟩
  | cons h rest =>
    rename_i d' r o1
    cases rest
    exact ⟨some (d', r), h, rfl⟩

/-- VP-07.O4: a successful script check passed the routine check, so `routines_sound` applies to every pair it proved. -/
theorem script_routines (pair : W → S → S → Option (List String))
    (single : S → S → Option (List String)) (written : S → W) (union : W → W → W)
    (empty : W) (routines : List S → List S → Bool) (render : String → String)
    (ls rs : List S) (out : List String) :
    RustScript.script pair single written union empty routines render ls rs = some out →
      routines ls rs = true := by
  intro ok
  unfold RustScript.script at ok
  split at ok
  · cases ok
  split at ok
  · cases ok
  split at ok
  · cases ok
  · rename_i hr
    simpa using hr

/-- VP-07.O1. The generated check of `prove_statements` succeeds with the
    restored assumptions `out`. Every pair verdict it consumed with
    assumptions that hold is sound from a state meeting the facts the pair
    was given (`pairwise`, `one`), and those facts survive the earlier
    statements (`facts`). Then the scripts run from equivalent states that
    meet the declared facts to equivalent outcomes. -/
theorem script_sound (step : S → D → Option (D × R) → Prop) (E : D → D → Prop)
    (Rr : R → R → Prop) (pair : W → S → S → Option (List String))
    (single : S → S → Option (List String)) (written : S → W) (union : W → W → W)
    (empty : W) (routines : List S → List S → Bool) (render : String → String)
    (Facts : W → D → Prop) (holds : String → Prop)
    (pairwise : ∀ w a b xs, pair w a b = some xs → (∀ x ∈ xs, holds (render x)) →
      ∀ d e o o', Facts w d → E d e → step a d o → step b e o' → OutRel E Rr o o')
    (one : ∀ a b xs, single a b = some xs → (∀ x ∈ xs, holds (render x)) →
      ∀ d e o o', Facts empty d → E d e → step a d o → step b e o' → OutRel E Rr o o')
    (facts : ∀ w a b d d' r, Facts w d → step a d (some (d', r)) →
      Facts (union (union w (written a)) (written b)) d')
    (ls rs : List S) (out : List String) (d e : D) (o o' : Option (D × List R)) :
    RustScript.script pair single written union empty routines render ls rs = some out →
      (∀ x ∈ out, holds x) → Facts empty d → E d e → Run step ls d o → Run step rs e o' →
      RunRel E Rr o o' := by
  intro ok hA fd de x y
  unfold RustScript.script at ok
  split at ok
  · cases ok
  rename_i n0
  have n : ls.length = rs.length := by simpa using n0
  split at ok
  · cases ok
  split at ok
  · cases ok
  simp only [Option.map_eq_some_iff] at ok
  obtain ⟨ys, hy, rfl⟩ := ok
  have hr : ∀ t ∈ ys, holds (render t) := fun t m => hA _ (List.mem_map_of_mem m)
  split at hy
  · rename_i single1
    have l1 : ls.length = 1 := by simpa using single1
    match ls, rs, n, l1, x, y with
    | [a], [b], _, _, x, y =>
      simp only at hy
      obtain ⟨p, sp, rfl⟩ := run_single x
      obtain ⟨q, sq, rfl⟩ := run_single y
      have h := one a b ys hy hr d e p q fd de sp sq
      revert h
      cases p <;> cases q <;> simp [OutRel, RunRel, AllRel, Option.map]
  · simp only [Option.map_eq_some_iff] at hy
    obtain ⟨acc, hp, rfl⟩ := hy
    exact pairs_sound step E Rr pair written union Facts (fun t => holds (render t))
      pairwise facts ls rs empty [] acc hp
      (fun t m => hr t ((DynamicIdentity.dedup_mem acc t).mpr m)) n d e o o' fd de x y

end

#print axioms pairs_sound
#print axioms script_routines
#print axioms script_sound

/-! VP-06.O2: masked identical statements disclose the compilation premise. -/

/-- The generated premise is the one the dynamic query route records. -/
theorem premise_eq : RustScript.premise = DynamicIdentity.assumption := by
  rfl

section
variable {S H Q F W : Type} [DecidableEq S] [DecidableEq H]

/-- A successful pair in a dynamic SQLX file records the premise: the
    identical branch adds it, and the query and header branches pass on a
    `prove_parsed` verdict, which takes the dynamic identity route that ends
    with it (`DynamicIdentity.route_iff`, hypothesis `dyn`). -/
theorem pair_discloses (p : Shape S H Q)
    (parsed : Option F → Bool → Q → Q → Option (List String))
    (cols : Option F → Bool → Q → Q → Bool)
    (order : Option F → H → Q → Q → List String × List String)
    (gate : Option F → S → List String × List String)
    (dyn : ∀ fs a b ys, parsed fs true a b = some ys → premise ∈ ys)
    (fs : Option F) (l r : S) (xs : List String) :
    statementPair p parsed cols order gate fs true l r = some xs → premise ∈ xs := by
  intro ok
  unfold statementPair at ok
  split at ok
  · exact dyn _ _ _ _ ok
  · split at ok
    · rename_i lh lq rh rq _ _
      dsimp only at ok
      by_cases e : lh ≠ rh
      · simp [e] at ok
      · rw [if_neg e] at ok
        generalize (if (p.view lh && fs.isSome) = true then none else fs) = inner at ok
        cases hp : parsed inner true lq rq with
        | none => simp [hp] at ok
        | some ys =>
          rw [hp] at ok
          by_cases c : cols inner (!p.insert lh) lq rq = true
          · simp only [c, if_true] at ok
            generalize order inner lh lq rq = g at ok
            obtain ⟨bl, zs⟩ := g
            by_cases hb : bl.isEmpty <;> simp [hb] at ok
            subst ok
            exact (DynamicIdentity.dedup_mem _ _).mpr (List.mem_append_left _ (dyn _ _ _ _ hp))
          · simp [c] at ok
    · split at ok
      · generalize gate fs l = g at ok
        obtain ⟨bl, as⟩ := g
        by_cases hb : bl.isEmpty <;> simp [hb] at ok
        subst ok
        simp
      · cases ok

omit [DecidableEq S] in
theorem pairs_discloses (pair : W → S → S → Option (List String)) (written : S → W)
    (union : W → W → W) (t : String)
    (dyn : ∀ w a b ys, pair w a b = some ys → t ∈ ys) :
    ∀ (a : S) (ls : List S) (b : S) (rs : List S) (w : W) (acc out : List String),
      pairs pair written union w (a :: ls) (b :: rs) acc = some out → t ∈ out := by
  intro a ls b rs w acc out ok
  have ok' := ok
  simp only [pairs] at ok'
  split at ok'
  · rename_i ys hp
    exact pairs_acc pair written union ls rs _ _ out ok' t (List.mem_append_right _ (dyn _ _ _ _ hp))
  · cases ok'

omit [DecidableEq S] in
/-- Every successful script check in a dynamic SQLX file records the
    restored premise, given that every successful pair and single
    statement verdict records it (`pair_discloses`). -/
theorem script_discloses (pair : W → S → S → Option (List String))
    (single : S → S → Option (List String)) (written : S → W) (union : W → W → W)
    (empty : W) (routines : List S → List S → Bool) (render : String → String)
    (dyn : ∀ w a b ys, pair w a b = some ys → premise ∈ ys)
    (dyn1 : ∀ a b ys, single a b = some ys → premise ∈ ys)
    (ls rs : List S) (out : List String) :
    RustScript.script pair single written union empty routines render ls rs = some out →
      render premise ∈ out := by
  intro ok
  unfold RustScript.script at ok
  split at ok
  · cases ok
  split at ok
  · cases ok
  split at ok
  · cases ok
  simp only [Option.map_eq_some_iff] at ok
  obtain ⟨ys, hy, rfl⟩ := ok
  apply List.mem_map_of_mem
  split at hy
  · split at hy
    · exact dyn1 _ _ _ hy
    · cases hy
  · simp only [Option.map_eq_some_iff] at hy
    obtain ⟨acc, hp, rfl⟩ := hy
    apply (DynamicIdentity.dedup_mem acc premise).mpr
    match ls, rs, hp with
    | a :: ls, b :: rs, hp => exact pairs_discloses pair written union premise dyn a ls b rs empty [] acc hp
    | [], _, _ => simp_all
    | _ :: _, [], _ => simp_all

open PremiseRegistry RustAdmission ProofAdmission in
/-- The disclosed premise is in no registry the assessment builds for a
    dynamic input, so no admission policy authorizes automatic use. -/
theorem masked_refused (out : List String) (mem : premise ∈ out) (schema : Schema)
    (pol : Policy) (i : Input) (s : Signals) :
    admitUse pol {i with premises := classify s (build schema) note out} = false :=
  missing_refused _ _ _ _ _ _ premise mem (premise_eq ▸ DynamicIdentity.unregistered schema)

end

#print axioms premise_eq
#print axioms pair_discloses
#print axioms pairs_discloses
#print axioms script_discloses
#print axioms masked_refused

end ScriptProof
