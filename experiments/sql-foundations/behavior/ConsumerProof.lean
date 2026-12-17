/-!
Consumers of equivalence proofs.

* `prove_pair` (crates/kumosql-mcp/src/tools/compare.rs) proves without
  facts, then retries with the project's schema.
* `prove` (crates/kumosql-analysis/src/model_reuse.rs) retries an unknown
  pair on view-merged forms.
* `prover_schema_checked` (crates/kumosql-refactor/src/pipeline_equivalence.rs)
  writes model config facts to the prover schema or withholds them.

Each consumer is modeled over an arbitrary prover. The theorems state which
run a reported result comes from, with which options it is assessed, and
where every assumption it rests on is reported.
-/
namespace ConsumerProof

inductive Status
  | proven
  | notEquivalent
  | unknown
deriving DecidableEq

/-! The MCP comparison tool. -/

structure Outcome (O R : Type) where
  result : R
  /-- The options passed to `assess` and `decide`. -/
  assessed : O
  withFacts : Bool

/-- `prove_pair`: `plain` has no schema, `scope` carries the project facts. -/
def mcpPair (prove : O → R) (status : R → Status) (plain scope : O) (empty : Bool) : Outcome O R :=
  let first := prove plain
  if status first = .proven || empty then ⟨first, plain, false⟩
  else
    let second := prove scope
    if status second = .unknown && status first = .unknown then ⟨first, plain, false⟩
    else ⟨second, scope, true⟩

/-- proof.consumer: the reported result is always the one computed with the
    options it is assessed with, so the admission sees the facts the proof
    used, and `with_facts` marks exactly the schema-scoped run. A success
    without facts comes from the plain run. -/
theorem mcp_scope (prove : O → R) (status : R → Status) (plain scope : O) (empty : Bool)
    (distinct : plain ≠ scope) :
    let o := mcpPair prove status plain scope empty
    o.result = prove o.assessed ∧ (o.withFacts = true ↔ o.assessed = scope ∧ empty = false ∧
      status (prove plain) ≠ .proven) ∧
    (status o.result = .proven → o.withFacts = false → o.assessed = plain) := by
  simp only [mcpPair]
  cases h1 : status (prove plain) <;> cases empty <;> cases h2 : status (prove scope) <;>
    simp [h1, h2, distinct]

/-- proof.consumer negative control: the retry can report a refutation that
    holds only under the project facts; it is marked as such. -/
theorem mcp_refutation_marked :
    let o := mcpPair (fun b : Bool => if b then Status.notEquivalent else .unknown) id false true false
    o.result = .notEquivalent ∧ o.withFacts = true := by
  decide

#print axioms mcp_scope
#print axioms mcp_refutation_marked

/-! Model reuse. -/

structure Result where
  status : Status
  assumptions : List String

def viewMerging : String :=
  "the replacement was proven after merging derived tables into their outer queries; this holds where both queries run without error"

structure Proof where
  result : Result
  left : String
  right : String
  merged : Bool

/-- `prove`: a first proof, then for an unknown pair one retry on the
    view-merged forms when merging changed either query. Only a success of
    the retry is used. -/
def reuse (prove : String → String → Result) (merge : String → Option String) (q r : String) : Proof :=
  let first := prove q r
  if first.status ≠ .unknown then ⟨first, q, r, false⟩
  else
    match merge q, merge r with
    | some l, some r' =>
      if l ≠ q ∨ r' ≠ r then
        let second := prove l r'
        if second.status = .proven then
          ⟨{ second with assumptions := second.assumptions ++ [viewMerging] }, l, r', true⟩
        else ⟨first, q, r, false⟩
      else ⟨first, q, r, false⟩
    | _, _ => ⟨first, q, r, false⟩

/-- proof.consumer: a merged success names the SQL actually proven, keeps
    every assumption of that proof and adds the view-merging assumption.
    Otherwise the result is the first proof of the pair asked about. A
    refutation always comes from the pair asked about. -/
theorem reuse_scope (prove : String → String → Result) (merge : String → Option String) (q r : String) :
    let p := reuse prove merge q r
    (p.merged = false → p.result = prove q r ∧ p.left = q ∧ p.right = r) ∧
    (p.merged = true → merge q = some p.left ∧ merge r = some p.right ∧
      (prove p.left p.right).status = .proven ∧ p.result.status = .proven ∧
      p.result.assumptions = (prove p.left p.right).assumptions ++ [viewMerging]) ∧
    (p.result.status = .notEquivalent → p.merged = false) := by
  simp only [reuse]
  by_cases a : (prove q r).status ≠ .unknown
  · simp [a]
  · simp only [a, if_false]
    cases hq : merge q <;> cases hr : merge r <;> simp only
    all_goals try simp
    rename_i l r'
    by_cases c : l ≠ q ∨ r' ≠ r
    · simp only [c, if_true]
      by_cases s : (prove l r').status = .proven
      · simp [s]
      · simp [s]
    · simp [c]

#print axioms reuse_scope

/-! Pipeline config facts. -/

inductive Standing
  | live
  | disabled
  | unknown
deriving DecidableEq

/-- What `checked_model_facts` reads for one model: its standing, its
    config facts in order, and which ones the per-fact checks block (a merge
    key, an inactive or unconfirmed generated assertion). -/
structure Model (F : Type) where
  standing : Standing
  facts : List F
  blocked : F → Bool

/-- One config fact of a live model. -/
def step [DecidableEq F] (m : Model F) (denied : Option String)
    (acc : List F × List (F × String)) (f : F) : List F × List (F × String) :=
  if m.blocked f then (acc.1, acc.2 ++ [(f, "merge key or inactive assertion")])
  else match denied with
    | some why => (acc.1, acc.2 ++ [(f, why)])
    | none => if f ∈ acc.1 then acc else (acc.1 ++ [f], acc.2)

/-- Used facts (deduplicated) and withheld facts (with their reasons). -/
def modelFacts [DecidableEq F] (m : Model F) (denied : Option String) : List F × List (F × String) :=
  match m.standing with
  | .disabled => ([], m.facts.map fun f => (f, "the model is disabled"))
  | .unknown => ([], m.facts.map fun f => (f, "its `disabled` is computed"))
  | .live => m.facts.foldl (step m denied) ([], [])

def usable [DecidableEq F] (m : Model F) (denied : Option String) (f : F) : Bool :=
  m.standing == .live && !m.blocked f && denied.isNone

theorem step_spec [DecidableEq F] (m : Model F) (denied : Option String)
    (acc : List F × List (F × String)) (f : F) :
    (∀ g, g ∈ (step m denied acc f).1 ↔ g ∈ acc.1 ∨ (g = f ∧ m.blocked f = false ∧ denied = none)) ∧
    (step m denied acc f).2.map Prod.fst =
      acc.2.map Prod.fst ++ (if m.blocked f || denied.isSome then [f] else []) := by
  unfold step
  cases b : m.blocked f
  · cases denied with
    | some why => simp
    | none =>
      by_cases mem : f ∈ acc.1
      · simp only [Bool.false_eq_true, if_false, mem, if_true, Option.isSome_none,
          Bool.or_self, List.append_nil, and_true]
        exact fun g => ⟨Or.inl, fun h => h.elim id (fun e => e ▸ mem)⟩
      · simp [mem]
  · simp

theorem fold_spec [DecidableEq F] (m : Model F) (denied : Option String) :
    ∀ (fs : List F) (acc : List F × List (F × String)),
      (∀ g, g ∈ (fs.foldl (step m denied) acc).1 ↔
        g ∈ acc.1 ∨ (g ∈ fs ∧ m.blocked g = false ∧ denied = none)) ∧
      (fs.foldl (step m denied) acc).2.map Prod.fst =
        acc.2.map Prod.fst ++ fs.filter (fun f => m.blocked f || denied.isSome)
  | [], acc => by simp
  | f :: fs, acc => by
    simp only [List.foldl_cons]
    obtain ⟨h1, h2⟩ := fold_spec m denied fs (step m denied acc f)
    obtain ⟨s1, s2⟩ := step_spec m denied acc f
    refine ⟨fun g => ?_, ?_⟩
    · rw [h1 g, s1 g]
      simp only [List.mem_cons]
      constructor
      · rintro ((x | ⟨rfl, y, z⟩) | ⟨x, y, z⟩)
        · exact Or.inl x
        · exact Or.inr ⟨Or.inl rfl, y, z⟩
        · exact Or.inr ⟨Or.inr x, y, z⟩
      · rintro (x | ⟨rfl | x, y, z⟩)
        · exact Or.inl (Or.inl x)
        · exact Or.inl (Or.inr ⟨rfl, y, z⟩)
        · exact Or.inr ⟨x, y, z⟩
    · rw [h2, s2, List.filter_cons]
      split <;> simp_all

/-- proof.consumer: a model's config fact reaches the prover schema exactly
    when the model is live, the fact is not blocked and the policy does not
    deny it. Every other fact is withheld with a reason, in order, so a
    proof rests on no config fact the report omits. -/
theorem facts_partition [DecidableEq F] (m : Model F) (denied : Option String) :
    (∀ f, f ∈ (modelFacts m denied).1 ↔ f ∈ m.facts ∧ usable m denied f = true) ∧
    (modelFacts m denied).2.map Prod.fst = m.facts.filter fun f => !usable m denied f := by
  unfold modelFacts usable
  cases s : m.standing <;> dsimp only
  · obtain ⟨h1, h2⟩ := fold_spec m denied m.facts ([], [])
    refine ⟨fun f => ?_, ?_⟩
    · rw [h1 f]
      cases denied <;> cases m.blocked f <;> simp
    · rw [h2]
      simp only [List.map_nil, List.nil_append]
      congr 1
      funext f
      cases denied <;> cases m.blocked f <;> rfl
  · refine ⟨by simp, ?_⟩
    simp only [List.map_map, Function.comp_def, List.map_id']
    exact (List.filter_eq_self.mpr fun _ _ => rfl).symm
  · refine ⟨by simp, ?_⟩
    simp only [List.map_map, Function.comp_def, List.map_id']
    exact (List.filter_eq_self.mpr fun _ _ => rfl).symm

/-- proof.consumer negative control: under a denying policy nothing from a
    live model is written, and every fact is reported as withheld. -/
theorem denied_withholds :
    let m : Model Nat := ⟨.live, [1, 2], fun _ => false⟩
    (modelFacts m (some "strict policy")).1 = [] ∧ (modelFacts m (some "strict policy")).2.length = 2 := by
  decide

#print axioms facts_partition
#print axioms denied_withholds

end ConsumerProof
