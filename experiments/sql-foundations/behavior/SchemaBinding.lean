import SchemaCertificate
import SqlxTargets
import RustSchemaBinding

namespace BoundSchema
open PremiseRegistry RustAdmission ProofAdmission

def aliasesFor (db : Catalog) (targets : RustSqlx.Entries) : Catalog :=
  targets.filterMap fun p =>
    if (view db p.1).isSome then none
    else (view db p.2).map fun t => {t with name := p.1}

def extend (db : Catalog) (targets : RustSqlx.Entries) := db ++ aliasesFor db targets

/-- Capture both the optional clone and the insertion order. The list
    projection of IndexMap assumes unique target keys, as checked below. -/
theorem ordered (db : Catalog) (ts : RustSqlx.Entries) (start : Option Catalog) :
    bindLoop db ts start =
      if (aliasesFor db ts).isEmpty then start
      else some (start.getD db ++ aliasesFor db ts) := by
  induction ts generalizing start with
  | nil => simp [bindLoop, aliasesFor]
  | cons p ts ih =>
    obtain ⟨key,target⟩ := p
    unfold bindLoop aliasesFor at ih ⊢
    simp only [List.foldl_cons, List.filterMap_cons]
    rw [ih]
    cases view db target <;> cases view db key <;> simp

theorem selected (schema : Option Catalog) (l : RustSqlx.Prepared) :
    assessment schema l = schema.map (fun db => extend db l.targets) := by
  cases schema with
  | none => rfl
  | some db =>
    simp only [assessment, Option.bind_some, ordered, Option.map_some, extend]
    cases aliasesFor db l.targets <;> simp

#print axioms ordered
#print axioms selected

theorem view_append (db extra : Catalog) (k : String) :
    view (db ++ extra) k = (view db k).or (view extra k) := by
  simp only [view, List.find?_append]
  cases db.find? (fun t => t.name == k) <;> rfl

theorem view_name {db : Catalog} {k : String} {t : Table} (h : view db k = some t) :
    t.name = "" ∧ {t with name := k} ∈ db := by
  obtain ⟨u,found,rfl⟩ := Option.map_eq_some_iff.mp h
  have he := List.find?_some found
  have eq : u.name = k := beq_iff_eq.mp he
  refine ⟨rfl,?_⟩
  rw [← eq]
  exact List.mem_of_find?_eq_some found

theorem alias_key {db : Catalog} {targets : RustSqlx.Entries} {k : String}
    (absent : k ∉ targets.map Prod.fst) : view (aliasesFor db targets) k = none := by
  cases eq : view (aliasesFor db targets) k with
  | none => rfl
  | some t =>
    obtain ⟨⟨key,target⟩,mem,hit⟩ := List.mem_filterMap.mp (view_name eq).2
    split at hit
    · contradiction
    obtain ⟨_,_,same⟩ := Option.map_eq_some_iff.mp hit
    have eqName := congrArg Table.name same
    exact absurd (List.mem_map.mpr ⟨(key,target),mem,eqName⟩) absent

theorem effective (db : Catalog) (ts : RustSqlx.Entries) (nd : (ts.map Prod.fst).Nodup)
    (k : String) :
    view (extend db ts) k = RustSqlx.bindings (view db) ts k := by
  rw [RustSqlx.binding_lookup _ _ nd, extend, view_append]
  cases known : view db k with
  | some t => rfl
  | none =>
    simp only [Option.none_or]
    induction ts with
    | nil => rfl
    | cons pair ts ih =>
      obtain ⟨key,target⟩ := pair
      simp only [List.map_cons, List.nodup_cons] at nd
      rw [List.lookup_cons]
      by_cases equal : k = key
      · subst key
        simp only [aliasesFor, List.filterMap_cons, known, Option.isSome_none, Bool.false_eq_true,
          if_false, beq_self_eq_true, Option.bind_some]
        cases h : view db target with
        | none => exact alias_key nd.1
        | some t =>
          have e := (view_name h).1
          simp [view]
          rw [← e]
      · have ne := Ne.symm equal
        simp only [beq_eq_false_iff_ne.mpr equal]
        have step := ih nd.2
        unfold aliasesFor at step ⊢
        cases hk : view db key <;> cases ht : view db target <;>
          simp only [List.filterMap_cons, hk, ht, Option.isSome_none, Option.isSome_some,
            Bool.false_eq_true, if_false, if_true, Option.map_none, Option.map_some]
        all_goals first | exact step | simpa only [view,List.find?_cons,beq_eq_false_iff_ne.mpr ne] using step

def checked (db : Catalog) (l r : RustSqlx.Prepared) (rows : Rows) :=
  RustSqlx.checkTargets l (view db) (db.map Table.name) &&
  (assessment (some db) l).any (fun bound => validate bound l r rows)

theorem checked_iff (db : Catalog) (l r : RustSqlx.Prepared) (rows : Rows) :
    checked db l r rows = true ↔
      RustSqlx.checkTargets l (view db) (db.map Table.name) = true ∧
      validate (extend db l.targets) l r rows = true := by
  simp [checked, selected]

#print axioms checked_iff

/-- A literal reference on the right must have the same source declaration
    in the caller catalog and under its masked key in the extended catalog. -/
theorem caller_binding {db : Catalog} {l r : RustSqlx.Prepared} {rows : Rows} {k : String}
    (ok : checked db l r rows = true) (hit : k ∈ r.names.map Prod.fst) :
    ∃ target t, r.names.lookup k = some (RustSqlx.literal target) ∧
      r.targets.lookup k = some target ∧ view db k = none ∧ view db target = some t ∧
      {t with name := target} ∈ db ∧ {t with name := k} ∈ extend db l.targets := by
  obtain ⟨targets,valid⟩ := (checked_iff ..).mp ok
  have verified := (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp valid).2).2
  obtain ⟨target,name,lookup,_,absent,known,bound,_⟩ :=
    RustSqlx.exact_target verified targets hit
  simp only [RustSqlx.checkTargets, Bool.and_eq_true, decide_eq_true_eq] at targets
  obtain ⟨t,ht⟩ := Option.isSome_iff_exists.mp known
  have copy : view (extend db l.targets) k = some t := by
    rw [effective _ _ targets.1.1.1.1, bound, ht]
  exact ⟨target,t,name,lookup,absent,ht,(view_name ht).2,(view_name copy).2⟩

theorem caller_authority {db : Catalog} {l r : RustSqlx.Prepared} {rows : Rows}
    {k label : String} {p : Policy} {a : Input} {s : Signals} {labels : List String}
    (ok : checked db l r rows = true) (hit : k ∈ r.names.map Prod.fst)
    (fact : ∀ target t, r.targets.lookup k = some target → view db target = some t →
      Fact (extend db l.targets) {t with name := k} label)
    (used : RustSqlx.restore r.names label ∈ labels) (distinct : s.sameQuery = false)
    (pass : admitUse p {a with
      premises := classify s (RustSqlx.registry l.names rows) note labels} = true) :
    p.facts = true := by
  obtain ⟨target,t,_,lookup,_,found,_,copy⟩ := caller_binding ok hit
  have valid := ((checked_iff ..).mp ok).2
  exact sqlx_authority (Bool.and_eq_true_iff.mp valid).2 copy (fact target t lookup found)
    used distinct pass

#print axioms effective
#print axioms caller_binding
#print axioms caller_authority

private theorem target_lookup {ts : RustSqlx.Entries} {k target : String}
    (nd : (ts.map Prod.fst).Nodup) (m : (k,target) ∈ ts) :
    ts.lookup k = some target := by
  induction ts with
  | nil => contradiction
  | cons p ts ih =>
    simp only [List.map_cons, List.nodup_cons] at nd
    rw [List.lookup_cons]
    rcases List.mem_cons.mp m with rfl | mem
    · simp
    · have ne : k ≠ p.1 := by
        intro eq
        exact nd.1 (List.mem_map.mpr ⟨(k,target),mem,eq⟩)
      simpa only [beq_eq_false_iff_ne.mpr ne] using ih nd.2 mem

/-- Recover the caller key even for a table that was registered directly. -/
def original (r : RustSqlx.Prepared) (t : Table) : Table :=
  {t with name := (r.targets.lookup t.name).getD t.name}

theorem supplied {db : Catalog} {l r : RustSqlx.Prepared} {rows : Rows} {t : Table}
    (ok : checked db l r rows = true) (mem : t ∈ extend db l.targets) :
    original r t ∈ db := by
  obtain ⟨targets,valid⟩ := (checked_iff ..).mp ok
  have verified := (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp valid).2).2
  have same := (RustSqlx.same_inputs verified).2.2.2.2.2.2.1
  simp only [RustSqlx.checkTargets, Bool.and_eq_true, decide_eq_true_eq, List.all_eq_true] at targets
  unfold original
  rw [← same]
  rcases List.mem_append.mp mem with direct | alias
  · have absent : l.targets.lookup t.name = none := by
      apply List.lookup_eq_none_iff.mpr
      intro p hp
      apply bne_iff_ne.mpr
      intro eq
      have missing := (targets.2 p hp).1.1.2
      rw [← eq] at missing
      simp [view, List.find?_eq_none] at missing
      exact missing t direct rfl
    rw [absent]
    exact direct
  · obtain ⟨⟨key,target⟩,m,hit⟩ := List.mem_filterMap.mp alias
    split at hit
    · contradiction
    obtain ⟨u,h,rfl⟩ := Option.map_eq_some_iff.mp hit
    simp only [target_lookup targets.1.1.1.1 m, Option.getD_some]
    exact (view_name h).2

#print axioms supplied

/-- Trace any restored fact (excluding the general note) to its unique
    masked source and the actual caller declaration. Foreign key parent
    resolution uses the extended catalog, even for a direct registration. -/
theorem provenance {db : Catalog} {l r : RustSqlx.Prepared} {rows : Rows} {raw : String}
    (ok : checked db l r rows = true) (real : raw ≠ note)
    (found : RustSqlx.registry l.names rows raw = some .DeclaredFact) :
    ∃ t ∈ extend db l.targets, original r t ∈ db ∧
      ∃ x, Fact (extend db l.targets) t x ∧ RustSqlx.restore r.names x = raw ∧
      ∀ u ∈ extend db l.targets, ∀ y, Source (extend db l.targets) u y →
        RustSqlx.restore r.names y = raw → y = x ∧ u = t ∧ original r u = original r t := by
  have valid := ((checked_iff ..).mp ok).2
  have verified := (Bool.and_eq_true_iff.mp valid).2
  obtain ⟨x,reg,restore⟩ := (sqlx_iff verified ..).mp found
  have known := (lookup_iff ..).mpr reg
  have ne : x ≠ note := fun eq => real (restore.symm.trans ((transfer verified known).2.mpr eq))
  obtain ⟨_,eq,t,mem,fact⟩ := (fact_iff _ _ ne).mp known
  cases eq
  refine ⟨t,mem,supplied ok mem,x,fact,restore,?_⟩
  intro u hu y src same
  have names := (RustSqlx.same_inputs (Bool.and_eq_true_iff.mp verified).2).2.2.2.2.2.1
  obtain ⟨text,table⟩ := unique_restored_table valid hu mem src (.inr fact)
    (by rw [names, same, restore])
  exact ⟨text,table,congrArg (original r) table⟩

#print axioms provenance

/-- Start with admission itself. No kind, target, table, masked label
    or registry lookup is supplied for the reported text. -/
theorem admitted_source {db : Catalog} {l r : RustSqlx.Prepared} {rows : Rows}
    {p : Policy} {a : Input} {s : Signals} {labels : List String} {raw : String}
    (ok : checked db l r rows = true) (used : raw ∈ labels)
    (schemaLabel : raw ∉ note :: expected.map Prod.fst)
    (pass : admitUse p {a with
      premises := classify s (RustSqlx.registry l.names rows) note labels} = true) :
    ∃ t ∈ extend db l.targets, original r t ∈ db ∧
      ∃ x, Source (extend db l.targets) t x ∧ RustSqlx.restore r.names x = raw ∧
        (Fact (extend db l.targets) t x → s.sameQuery = false → p.facts = true) ∧
        ∀ u ∈ extend db l.targets, ∀ y, Source (extend db l.targets) u y →
          RustSqlx.restore r.names y = raw → y = x ∧ u = t := by
  have valid := ((checked_iff ..).mp ok).2
  have cert := (Bool.and_eq_true_iff.mp valid).2
  have names := (RustSqlx.same_inputs (Bool.and_eq_true_iff.mp cert).2).2.2.2.2.2.1
  cases hit : RustSqlx.registry l.names rows raw with
  | none =>
    rw [missing_refused _ _ _ _ _ _ _ used hit] at pass
    contradiction
  | some k =>
    obtain ⟨x,reg,restore⟩ := (sqlx_iff cert ..).mp hit
    have fresh : x ∉ note :: expected.map Prod.fst := by
      intro fixed
      simp only [check, Bool.and_eq_true] at cert
      have stable := beq_iff_eq.mp (List.all_eq_true.mp cert.1.2 _ fixed)
      rw [names,restore] at stable
      exact schemaLabel (stable.symm ▸ fixed)
    rcases reg with constant | ⟨_,eq,h⟩
    · exact absurd (List.mem_cons_of_mem _ (List.mem_map.mpr ⟨_,constant,rfl⟩)) fresh
    cases eq
    rcases h with general | ⟨t,mem,origin⟩
    · exact absurd (List.mem_cons.mpr (.inl (congrArg Prod.fst general))) fresh
    have src : Source (extend db l.targets) t x :=
      origin.imp (fun ty => ty.1) (fun fact => fact.1)
    refine ⟨t,mem,supplied ok mem,x,src,restore,?_,?_⟩
    · intro fact distinct
      exact sqlx_authority cert mem fact (restore.symm ▸ used) distinct pass
    · intro u hu y hy same
      exact unique_restored_table valid hu mem hy src (by rw [names,same,restore])

#print axioms admitted_source

private def pairInput : RustSqlx.Prepared :=
  ⟨"SELECT * FROM ${ref('a')}", [], false, [("_ref_", RustSqlx.literal "a")], [("_ref_", "a")]⟩

private def caller : Table := {name := "a", notNull := ["c"]}
private def aliasFact : RustSqlx.Row :=
  ⟨"_ref_.c is NOT NULL (declared)", .DeclaredFact,
    [.ref "_ref_" (RustSqlx.literal "a") false, .literal ".c is NOT NULL (declared)"]⟩
private def directRows : Rows :=
  (("a.c is NOT NULL (declared)", Kind.DeclaredFact) :: (note, Kind.DeclaredFact) ::
    expected).map fun e => ⟨e.1,e.2,[.literal e.1]⟩

#guard checked [caller] pairInput pairInput (aliasFact :: directRows)
#guard !checked [caller] pairInput pairInput directRows
#guard !checked [{caller with notNull := []}] pairInput pairInput (aliasFact :: directRows)
#guard !checked [caller, {name := "_ref_"}] pairInput pairInput (aliasFact :: directRows)
#guard !checked [caller] pairInput {pairInput with targets := [("_ref_","b")]} (aliasFact :: directRows)

private def trial (facts : Bool) (label : String) :=
  let registry := RustSqlx.registry pairInput.names (aliasFact :: directRows)
  let premises := classify ⟨false,false,false⟩ registry note [note,label]
  admitUse ⟨facts,false⟩ ⟨.scoped,true,false,true,false,0,premises⟩

#guard trial true "${ref('a')}.c is NOT NULL (declared)"
#guard !trial false "${ref('a')}.c is NOT NULL (declared)"
#guard !trial true "${ref('b')}.c is NOT NULL (declared)"

end BoundSchema
