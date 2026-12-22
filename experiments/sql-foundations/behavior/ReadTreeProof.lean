import RustReadTree
namespace ReadTree
open PhysicalRead

/-- Resolve a table against a flat list of visible names, without a
    stack of frames or a callback trace. Qualified names bypass WITH. -/
def lookup (env : List String) (parts : List String) : Option String :=
  if parts.length ≤ 1 && env.any (fun n => n.toLower == (parts.getLast?.getD "").toLower)
  then none else some (BoundSchema.joinDots parts)

def direct : Tree → List String → List String
  | .leaf t, env => (t.bind (lookup env)).toList
  | .seq xs, env => xs.flatMap fun x => direct x env
  | .scope recursive defs body, env =>
    let names := defs.map Prod.fst
    let children := defs.map fun d => direct d.2
    (children.mapIdx fun i child =>
      child ((if recursive then names else names.take i) ++ env)).flatten ++
      direct body (names ++ env)
termination_by t _ => sizeOf t
decreasing_by
  all_goals simp_wf
  all_goals
    first
    | omega
    | have := List.sizeOf_lt_of_mem (by assumption : d ∈ defs)
      cases d
      simp_all
      omega
    | exact Nat.lt_trans (List.sizeOf_lt_of_mem (by assumption)) (by omega)

def resolve (env : List String) (v : Visit) :=
  v.table.bind (lookup (v.frames.flatMap visible ++ env))

theorem outer (f : Frame) (env : List String) :
    resolve env ∘ under f = resolve (visible f ++ env) := by
  funext v
  simp only [Function.comp_apply, resolve, under, List.flatMap_cons, List.append_assoc]
  congr 1
  funext parts
  simp only [lookup, List.any_append]
  rw [Bool.or_left_comm]

theorem initial : resolve [] = kept := by
  funext v
  simp only [resolve, kept, List.append_nil]
  congr 1
  funext parts
  simp [lookup, localName, List.any_flatMap]

theorem direct_eq (t : Tree) (env : List String) :
    (emit t).filterMap (resolve env) = direct t env := by
  induction t using emit.induct generalizing env with
  | case1 t =>
    cases t <;> simp [emit, direct, resolve, List.filterMap_cons]
    split <;> simp_all
  | case2 xs ih =>
    simp only [emit, direct, List.filterMap_flatMap]
    simp only [List.flatMap_def]
    congr 1
    exact List.map_congr_left fun x h => ih x h env
  | case3 recFlag defs body ih ib =>
    simp only [emit, enter, direct, List.filterMap_append, List.filterMap_flatten,
      List.map_map, Function.comp_def]
    congr 1
    · apply congrArg List.flatten
      apply List.ext_getElem
      · simp
      · intro i hl hr
        simp only [List.getElem_map, List.getElem_mapIdx, List.filterMap_map, outer, visible]
        exact ih _ (List.getElem_mem ..) _
    · rw [List.filterMap_map, outer, ib]
      rfl

def children : Fields → List Tree
  | .query body orders lim pipes => body ++ orders ++ lim ++ pipes
  | .assertion condition payload => condition ++ payload
  | .order key collation => key ++ collation
  | .limit count offset => count ++ offset
  | .star qualifier replace => qualifier ++ replace
  | .grouping nested => nested
  | .window parts order starts ends => parts ++ order ++ starts ++ ends
  | .pivot aggregates key values => aggregates ++ values ++ key
  | .unpivot keys => keys
  | .select items sources filters groups windows => items ++ sources ++ filters ++ groups ++ windows
  | .table times sample callback => times ++ sample ++ callback
  | .call having args order limit over => args ++ having ++ order ++ limit ++ over
  | .extract part value zone => part ++ value ++ zone

theorem lower_eq (fields : Fields) : lower fields = children fields := by
  cases fields <;> rfl

theorem field_reads (fields : Fields) (env : List String) :
    (emit (.seq (lower fields))).filterMap (resolve env) =
    (children fields).flatMap (fun t => direct t env) := by
  rw [direct_eq, lower_eq, direct]

abbrev Parsed := Option (List Tree)

def callbacks (ts : Parsed) : Trace := ts.map (List.map emit)

def physical (ts : Parsed) : List String :=
  (ts.getD []).flatMap fun t => direct t []

theorem all_reads (ts : Parsed) :
    ((callbacks ts).getD []).flatten.filterMap kept = physical ts := by
  cases ts with
  | none => rfl
  | some xs =>
    simp only [callbacks, Option.map_some, Option.getD_some, List.filterMap_flatten,
      List.map_map, Function.comp_def, ← initial, direct_eq, physical, List.flatMap_def]

theorem multiplicity (ts : Parsed) (k : String) :
    reads (callbacks ts) k = (physical ts).count k := by
  rw [read_count, all_reads]

structure Document where
  input : RustSqlx.Prepared
  masked : String
  parsed : Parsed
  literalTable : String → Bool

def before (d : Document) : Before :=
  ⟨d.input, d.masked, callbacks d.parsed, d.literalTable⟩

theorem static_iff (d : Document) :
    (finish (before d)).dynamic = false ↔ d.input.dynamic = false ∧
      ∀ pair ∈ d.input.names,
        ((d.input.targets.lookup pair.1).isSome = true ∨ d.literalTable pair.2 = true) ∧
        (physical d.parsed).count pair.1 = occurrences d.masked pair.1 := by
  simp only [finish, before, dynamic_iff, all_reads]

theorem static_read {d : Document} {k : String} (h : Uncaptured (before d) k) :
    k ∈ physical d.parsed ∧ (physical d.parsed).count k = occurrences d.masked k := by
  have eq := (multiplicity d.parsed k).symm.trans h.2.1
  exact ⟨List.count_pos_iff.mp (eq.symm ▸ h.1),eq⟩

theorem checked_pair {db : BoundSchema.Catalog} {l r : Document} {rows : PremiseRegistry.Rows}
    {k : String} (ok : validate db (before l) (before r) rows = true)
    (hit : k ∈ r.input.names.map Prod.fst) :
    (k ∈ physical l.parsed ∧ (physical l.parsed).count k = occurrences l.masked k) ∧
    (k ∈ physical r.parsed ∧ (physical r.parsed).count k = occurrences r.masked k) ∧
    ∃ target t, r.input.targets.lookup k = some target ∧
      BoundSchema.view db target = some t ∧
      {t with name := k} ∈ BoundSchema.extend db l.input.targets := by
  obtain ⟨left,right,found⟩ := checked_read ok hit
  exact ⟨static_read left, static_read right, found⟩

open PremiseRegistry RustAdmission ProofAdmission

/-- A restored premise that relies on an alias must be backed by physical
    reads in both trees. Ordinary catalog declarations require no read. -/
theorem admitted_alias {db : BoundSchema.Catalog} {l r : Document} {rows : Rows}
    {p : Policy} {a : Input} {s : Signals} {labels : List String} {raw : String}
    (ok : validate db (before l) (before r) rows = true) (used : raw ∈ labels)
    (schemaLabel : raw ∉ note :: expected.map Prod.fst)
    (pass : admitUse p {a with
      premises := classify s (RustSqlx.registry l.input.names rows) note labels} = true) :
    ∃ t ∈ BoundSchema.extend db l.input.targets, BoundSchema.original r.input t ∈ db ∧
      (t ∈ db ∨
        (t.name ∈ physical l.parsed ∧ (physical l.parsed).count t.name = occurrences l.masked t.name ∧
         t.name ∈ physical r.parsed ∧ (physical r.parsed).count t.name = occurrences r.masked t.name ∧
         r.input.names.lookup t.name = some (RustSqlx.literal (BoundSchema.original r.input t).name))) ∧
      ∃ x, BoundSchema.Source (BoundSchema.extend db l.input.targets) t x ∧
        RustSqlx.restore r.input.names x = raw ∧
        (BoundSchema.Fact (BoundSchema.extend db l.input.targets) t x →
          s.sameQuery = false → p.facts = true) ∧
        ∀ u ∈ BoundSchema.extend db l.input.targets, ∀ y,
          BoundSchema.Source (BoundSchema.extend db l.input.targets) u y →
          RustSqlx.restore r.input.names y = raw → y = x ∧ u = t := by
  obtain ⟨t,mem,origin,read,source⟩ :=
    admitted_read (a := a) (s := s) ok used schemaLabel pass
  refine ⟨t,mem,origin,?_,source⟩
  rcases read with plain | ⟨left,right,ref⟩
  · exact .inl plain
  obtain ⟨lm,lc⟩ := static_read left
  obtain ⟨rm,rc⟩ := static_read right
  exact .inr ⟨lm,lc,rm,rc,ref⟩

/-- The final concrete guard, assuming the precomputed bindings and
    exact parse trees for the masked and substituted texts. -/
theorem binding_iff (old new : Parsed) (bindings : List (String × Nat)) :
    bindOk (callbacks old) (callbacks new) bindings = true ↔
    ∀ b ∈ bindings, b.1 ∉ physical old ∧ 0 < b.2 ∧
      (physical new).count b.1 = b.2 := by
  simp only [bindOk, List.all_eq_true, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq,
    multiplicity, List.count_eq_zero]
  grind

theorem collision {old new : Parsed} {bindings : List (String × Nat)}
    {k : String} {n : Nat} (member : (k,n) ∈ bindings) (plain : k ∈ physical old) :
    bindOk (callbacks old) (callbacks new) bindings = false := by
  exact Bool.eq_false_iff.mpr fun h => ((binding_iff ..).mp h _ member).1 plain

theorem captured {old new : Parsed} {bindings : List (String × Nat)}
    {k : String} {n : Nat} (member : (k,n) ∈ bindings)
    (short : (physical new).count k < n) :
    bindOk (callbacks old) (callbacks new) bindings = false := by
  exact Bool.eq_false_iff.mpr fun h => Nat.ne_of_lt short (((binding_iff ..).mp h _ member).2.2)

-- The captured reference contributes no physical read, while the other
-- branch contributes one. A test of the final multiplicity alone passes.
private def oldSql : Parsed := some [.seq [.leaf (some ["orders"]),
  .scope false [("orders", .seq [])] (.leaf (some ["key"]))]]
private def newSql : Parsed := some [.seq [.leaf (some ["orders"]),
  .scope false [("orders", .seq [])] (.leaf (some ["orders"]))]]

#guard reads (callbacks newSql) "orders" == 1
#guard !bindOk (callbacks oldSql) (callbacks newSql) [("orders",1)]
#guard bindOk (callbacks (some [.leaf (some ["key"])]))
  (callbacks (some [.leaf (some ["orders"])])) [("orders",1)]

#print axioms outer
#print axioms initial
#print axioms direct_eq
#print axioms lower_eq
#print axioms field_reads
#print axioms all_reads
#print axioms multiplicity
#print axioms static_iff
#print axioms static_read
#print axioms checked_pair
#print axioms admitted_alias
#print axioms binding_iff
#print axioms collision
#print axioms captured
end ReadTree
