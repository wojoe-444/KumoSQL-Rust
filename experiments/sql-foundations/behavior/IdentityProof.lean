import RustIdentity
import RegistryProof
import SqlxBinding
import VerdictProof

namespace DynamicIdentity
open PremiseRegistry RustSqlx RustAdmission ProofAdmission
open PredicateVerdict

theorem dedup_mem (xs : List String) (k : String) : k ∈ dedup xs ↔ k ∈ xs := by
  simp [dedup,labels_mem]

theorem dedup_empty (xs : List String) : (dedup xs).isEmpty = true ↔ xs = [] := by
  cases xs with
  | nil => simp [dedup]
  | cons x xs =>
    have h := (dedup_mem (x :: xs) x).mpr (by simp)
    simp only [List.isEmpty_iff, reduceCtorEq, iff_false]
    exact List.ne_nil_of_mem h

def Compatible (o : Options) (a b : Side) : Prop :=
  ∀ xs ys, a.columns = some xs → b.columns = some ys →
    xs.length = ys.length ∧
    (o.names = true → "" ∉ xs → "" ∉ ys → xs = ys)

theorem output_iff (o : Options) (a b : Side) :
    outputRefused o a b = false ↔ Compatible o a b := by
  cases x : a.columns <;> cases y : b.columns <;>
    simp [outputRefused,Compatible,x,y,List.all_eq_true] <;> grind

def extras (o : Options) (x y : Bool) :=
  if x || y then [FLOAT_AGGREGATION_ASSUMPTION]
  else if o.exact then [EXACT_ARITHMETIC_ASSUMPTION] else []

def Accepted (o : Options) (a b : Side) (xs : List String) : Prop :=
  ∃ x y, a.validation = some x ∧ b.validation = some y ∧
    a.blockers = [] ∧ b.blockers = [] ∧ Compatible o a b ∧
    xs = dedup (a.assumptions ++ b.assumptions) ++ extras o x y

theorem checks_iff (o : Options) (a b : Side) (xs : List String) :
    checks o a b = some xs ↔ Accepted o a b xs := by
  have hb := (dedup_empty (a.blockers ++ b.blockers)).trans List.append_eq_nil_iff
  cases x : a.validation <;> cases y : b.validation <;>
    simp [checks,Accepted,x,y,Option.bind_eq_bind]
  rename_i u v
  rw [← output_iff]
  cases h : (dedup (a.blockers ++ b.blockers)).isEmpty <;> simp [h] at hb ⊢
  · grind
  cases u <;> cases v <;> cases ho : o.exact <;>
    simp [extras,ho,hb,show dedup [] = [] from rfl] <;> grind

#print axioms dedup_mem
#print axioms dedup_empty
#print axioms output_iff
#print axioms checks_iff
variable {α : Type} [DecidableEq α]

theorem dynamic_iff (q t : α) (o : Options) (a b : Side) (out : List String) :
    dynamic q t o a b = some out ↔
      q = t ∧ ∃ xs, Accepted o a b xs ∧ out = xs ++ [assumption] := by
  by_cases h : q = t <;> simp [dynamic,h,Option.map_eq_some_iff,checks_iff,eq_comm (a := out)]

def render (l : Prepared) (text : String) :=
  if interpolated l then restore l.names text else text

theorem route_iff (l r : Prepared) (x y : Option α) (o : Options) (a b : Side) (out : List String) :
    route l r x y o a b = some out ↔
      l.dynamic = true ∧ l.source = r.source ∧ l.blocks = r.blocks ∧ l.names = r.names ∧
      ∃ q xs, x = some q ∧ y = some q ∧ Accepted o a b xs ∧
        out = xs.map (render l) ++ [render l assumption] := by
  cases x <;> cases y <;> cases hd : l.dynamic <;>
    simp [route,hd,guard,Option.bind_eq_bind,pair_iff,dynamic_iff,Option.bind_eq_some_iff]
  cases hi : interpolated l
  · have hr : render l = id := by funext t; simp [render,hi]
    simp [hr]
    grind only
  · have hr : render l = restore l.names := by funext t; simp [render,hi]
    simp [hr]
    constructor
    · rintro ⟨⟨blocks,names,source⟩,_,⟨eq,xs,ok,rfl⟩,rfl⟩
      exact ⟨source,blocks,names,eq.symm,xs,ok,by simp⟩
    · rintro ⟨source,blocks,names,eq,xs,ok,rfl⟩
      exact ⟨⟨blocks,names,source⟩,_,⟨eq.symm,xs,ok,rfl⟩,by simp⟩

theorem unregistered (schema : Schema) : build schema assumption = none := by
  have unknown : interpret assumption = none := by decide
  cases h : build schema assumption with
  | none => rfl
  | some k =>
    have known : interpret assumption = some k :=
      written_kind ((registered ..).mp h)
    rw [unknown] at known
    contradiction

theorem refusal {l r : Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} (success : route l r x y o a b = some out)
    (stable : render l assumption = assumption) (schema : Schema)
    (p : Policy) (i : Input) (s : Signals) :
    admitUse p {i with premises := classify s (build schema) note out} = false := by
  obtain ⟨_,_,_,_,_,xs,_,_,_,rfl⟩ := (route_iff ..).mp success
  exact missing_refused _ _ _ _ _ _ assumption (by simp [stable]) (unregistered schema)

#print axioms dynamic_iff
#print axioms route_iff
#print axioms unregistered
#print axioms refusal

/-- The compile premise is external. One resolution function models a
    common compilation context. Keep executions relational so determinism
    must be supplied even for the same compiled program. -/
theorem observations {l r : Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} (success : route l r x y o a b = some out)
    {Program Database Observation : Type} (compile : String → α → Program)
    (runs : Program → Database → Observation → Prop)
    (det : ∀ q db u v, runs q db u → runs q db v → u = v)
    {q t : α} (left : x = some q) (right : y = some t)
    {db : Database} {u v : Observation}
    (first : runs (compile l.source q) db u) (second : runs (compile r.source t) db v) :
    u = v := by
  obtain ⟨_,source,_,_,ast,_,hx,hy,_⟩ := (route_iff ..).mp success
  have same := Option.some.inj (left.symm.trans (hx.trans (hy.symm.trans right)))
  rw [source,same] at first
  exact det _ _ _ _ first second

theorem no_automatic_rewrite {l r : Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} (success : route l r x y o a b = some out)
    (stable : render l assumption = assumption) (schema : Schema)
    (p : Policy) (i : Input) (s : Signals) (status : RewriteEvidence.Status) :
    RustAdmission.trusted (admitUse p {i with
      premises := classify s (build schema) note out}) status = false := by
  rw [refusal success stable,trust_agrees]
  rfl

private def template : Prepared :=
  ⟨"SELECT ${expr}", [], true, [("__sqlx_0000000000000000__", "${expr}")], []⟩
private def side : Side := ⟨some false,[],[],some ["x"]⟩
private def exampleRun (r : Prepared) (right : Side) (q : Nat) :=
  route template r (some 1) (some q) ⟨false,true⟩ side right

#guard exampleRun template side 1 == some [assumption]
#guard exampleRun {template with source := "SELECT ${other}"} side 1 == none
#guard exampleRun template side 2 == none
#guard exampleRun template {side with blockers := ["volatile"]} 1 == none
#guard exampleRun template {side with columns := some ["y"]} 1 == none
#guard exampleRun template {side with validation := none} 1 == none

/-- A successful verdict cannot imply equality for independent compile
    contexts, even if each one by itself is deterministic. -/
theorem contexts_matter :
    ∃ out, exampleRun template side 1 = some out ∧
      ∃ c d : String → Nat, c template.source ≠ d template.source := by
  refine ⟨[render template assumption],?_,fun _ => 0,fun _ => 1,by decide⟩
  exact (route_iff ..).mpr ⟨rfl,rfl,rfl,rfl,1,[],rfl,rfl,
    (checks_iff ..).mp (by decide),rfl⟩

#print axioms observations
#print axioms no_automatic_rewrite
#print axioms contexts_matter

theorem plain_registry {l r : Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} (success : route l r x y o a b = some out)
    (candidate : Bool) (schema : Schema) (restored : Registry) :
    selectRegistry candidate l r schema restored = build schema := by
  have hd := ((route_iff ..).mp success).1
  simp [selectRegistry,staticQuery,hd]

#print axioms plain_registry

/-- Development check on a submitted report. In addition to the projected
    decision it checks the full list, original compilation premise and the
    effect of restoring this premise under the supplied name map. -/
def recheck (l r : Prepared) (x y : Option α) (o : Options) (a b : Side) (out : List String) :=
  route l r x y o a b == some out && render l assumption == assumption

theorem checked_refusal {l r : Prepared} {x y : Option α} {o : Options} {a b : Side}
    {out : List String} (ok : recheck l r x y o a b out = true) (schema : Schema)
    (candidate : Bool) (restored : Registry)
    (p : Policy) (i : Input) (s : Signals) (status : RewriteEvidence.Status) :
    assumption ∈ out ∧
    (∀ t ∈ a.assumptions ++ b.assumptions, render l t ∈ out) ∧
    RustAdmission.trusted (admitUse p {i with
      premises := classify s (selectRegistry candidate l r schema restored) note out}) status = false := by
  simp only [recheck,Bool.and_eq_true,beq_iff_eq] at ok
  rw [plain_registry ok.1]
  refine ⟨?_,?_,no_automatic_rewrite ok.1 ok.2 schema p i s status⟩
  · obtain ⟨_,_,_,_,_,_,_,_,_,rfl⟩ := (route_iff ..).mp ok.1
    simp [ok.2]
  · obtain ⟨_,_,_,_,_,_,_,_,⟨_,_,_,_,_,_,_,rfl⟩,rfl⟩ := (route_iff ..).mp ok.1
    intro t mem
    exact List.mem_append_left _ (List.mem_map.mpr
      ⟨t,List.mem_append_left _ ((dedup_mem ..).mpr mem),rfl⟩)

#guard recheck template template (some 1) (some 1) ⟨false,true⟩ side side [assumption]
#guard !recheck template template (some 1) (some 1) ⟨false,true⟩ side side []
private def collision := {template with names := [("Dataform","other")]}
#guard !recheck collision collision (some 1) (some 1) ⟨false,true⟩ side side [render collision assumption]

#print axioms checked_refusal

end DynamicIdentity
