import SqlxRegistry
import Resolution

namespace RustSqlx
open Resolution

/-- Restrict the independent check to canonical one-argument literal refs.
    No escapes, dotted paths, computed names, config or JS evaluation. -/
def literal (target : String) := "${ref('" ++ target ++ "')}"

def request (target : String) : Request := .names [.lit target]

def checkTargets {α : Type} (i : Prepared) (tables : Catalog α) (registered : List String) :=
  decide (i.targets.map Prod.fst).Nodup &&
  decide (i.targets.map (fun p => key p.2)).Nodup &&
  decide (((i.targets.map Prod.fst) ++ registered).map key).Nodup &&
  i.targets.map Prod.fst == i.names.map Prod.fst &&
  i.targets.all fun (k,t) =>
    i.names.lookup k == some (literal t) && t.toList.all (fun c => c.isAlphanum || c == '_') &&
    Qualified.valid t.toList && (tables k).isNone && (tables t).isSome &&
    registered.contains t

theorem separate_targets {α : Type} {i : Prepared} {tables : Catalog α}
    {registered : List String} {k j a b : String}
    (ok : checkTargets i tables registered = true)
    (first : (k,a) ∈ i.targets) (second : (j,b) ∈ i.targets) (diff : k ≠ j) :
    key a ≠ key b := by
  simp only [checkTargets, Bool.and_eq_true, decide_eq_true_eq] at ok
  have nd := List.pairwise_map.mp ok.1.1.1.2
  let R := fun p q : String × String => p.1 ≠ q.1 → key p.2 ≠ key q.2
  exact List.Pairwise.forall_of_forall_of_flip (R := R) (fun _ _ h => absurd rfl h)
    (nd.imp (S := R) fun h _ => h) (nd.imp (S := flip R) fun h _ => Ne.symm h)
    first second diff

/-- Check the target spelling and derive both schema binding and the
    evaluator's exact (non-suffix) read at the named registration. -/
theorem exact_target {α : Type} {l r : Prepared} {tables : Catalog α} {registered : List String}
    {note : String} {rows : List Row} {k : String}
    (ok : verify l r note rows = true) (targets : checkTargets l tables registered = true)
    (hit : k ∈ r.names.map Prod.fst) :
    ∃ t, r.names.lookup k = some (literal t) ∧ r.targets.lookup k = some t ∧
      t ∈ registered ∧ tables k = none ∧ (tables t).isSome = true ∧
      bindings tables l.targets k = tables t ∧
      (replay (request t) true false registered).result =
        .row ((registered.map key).idxOf (key t)) := by
  obtain ⟨_,_,_,_,_,names,same,_⟩ := same_inputs ok
  rw [← names] at hit
  rw [← names,← same]
  simp only [checkTargets, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq,
    List.all_eq_true] at targets
  obtain ⟨⟨⟨⟨unique,_⟩,_⟩,keys⟩,all⟩ := targets
  rw [← keys] at hit
  cases h : l.targets.lookup k with
  | none =>
    obtain ⟨p,mem,eq⟩ := List.mem_map.mp hit
    exact absurd eq.symm (bne_iff_ne.mp (List.lookup_eq_none_iff.mp h p mem))
  | some t =>
    obtain ⟨pre,post,split,_⟩ := List.lookup_eq_some_iff.mp h
    have row := all (k,t) (by simp [split])
    simp only [Option.isNone_iff_eq_none, List.contains_iff_mem] at row
    obtain ⟨⟨⟨⟨⟨name,_⟩,valid⟩,absent⟩,known⟩,reg⟩ := row
    refine ⟨t,name,rfl,reg,absent,known,?_,?_⟩
    · rw [binding_lookup _ _ unique,h,absent]
      rfl
    · have path : (request t).path = some t := by
        simp [request, Request.path, Request.explicit, Request.target, positional,
          Target.path, Target.render, Qualified.join]
        exact valid
      exact exact_read _ _ _ _ t rfl path (List.mem_map.mpr ⟨t,reg,rfl⟩)

/- Short synthetic key. The check starts after allocation. -/
private def sample : Prepared :=
  ⟨"SELECT * FROM ${ref('t')}", [], false, [("K",literal "t")], [("K","t")]⟩

private def fact : Row :=
  ⟨"unique `K`", .DeclaredFact, [.literal "unique ", .ref "K" (literal "t") true]⟩

private def catalog : Catalog Nat := fun k => if k = "t" then some 1 else none

-- Executable controls for String.replace, separate from the universal proofs.
#guard verify sample sample "note" [fact]
example : checkTargets sample catalog ["t"] = true := by decide

-- Each kind would win in one of the two iteration orders.
private def clash : Row :=
  ⟨"unique K", .DeclaredType, [.literal "unique ", .ref "K" (literal "t") false]⟩

#guard !(verify sample sample "note" [clash,fact])
#guard !(verify sample sample "note" [fact,clash])

example : verify sample sample "note" [{fact with pieces :=
    [.literal "unique ", .ref "K" (literal "other") true]}] = false := by decide

example : checkTargets {sample with targets := [("K","other")]}
    (fun s => if s = "other" then some 1 else none) ["other"] = false ∧
    checkTargets sample (fun _ => some 1) ["t"] = false ∧
    checkTargets sample catalog ["k","t"] = false := by decide

#print axioms exact_target
#print axioms separate_targets
end RustSqlx
