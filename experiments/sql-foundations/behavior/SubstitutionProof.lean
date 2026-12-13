import RustSubstitution

namespace Substitution
open RustSqlx PhysicalRead ReadTree

def Literal : Arguments → Prop
  | .invalid => False
  | .selfRef => True
  | .positional args => (1 ≤ args.length ∧ args.length ≤ 3) ∧ ∀ a ∈ args, ∃ s, a = some s
  | .object fields => "name" ∈ fields.map Prod.fst ∧ ∀ entry ∈ fields,
      entry.1 ∈ ["database","project","schema","dataset","name"] ∧ ∃ s, entry.2 = some s

theorem literal_iff (a : Arguments) : literalCall a = true ↔ Literal a := by
  cases a <;> simp only [literalCall, Literal, List.all_eq_true, Bool.and_eq_true,
    decide_eq_true_eq, List.contains_iff_mem, Option.isSome_iff_exists] <;> simp

theorem candidate_iff (a : Arguments) (d : Option String) (t : String) :
    candidate a d = some t ↔ d = some t ∧ Literal a := by
  simp [candidate, Option.filter_eq_some_iff, literal_iff]

def Simple (t : String) : Prop :=
  ∀ part ∈ t.splitOn ".", part.toList ≠ [] ∧
    ∀ c ∈ part.toList, c.isAlphanum = true ∨ c = '_' ∨ c = '-'

theorem simple_iff (t : String) : simple t = true ↔ Simple t := by
  simp [simple, Simple, or_assoc]

/-- Reassemble the original fields with a different separator. The mask
    supplies nonempty keys. Empty needles leave text unchanged in this model. -/
def splice (text needle value : Text) : Text :=
  if needle = [] then text else TextSplit.join value (TextSplit.split text needle)

theorem splice_eq (text needle value : Text) :
    TextSplit.replace text needle value = splice text needle value := by
  by_cases h : needle = []
  · simp [h, splice, TextSplit.replace]
  · rw [← TextSplit.replacement _ _ _ h]
    simp [splice,h]

def edit (text : Text) (k t : String) :=
  splice (splice text (units (quoted k)) (units k)) (units k) (units (quoted t))

theorem write_eq (sql : String) (st : State) (k t : String) :
    write sql st k t = ⟨edit st.sql k t, (t, occurrences sql k) :: st.bound⟩ := by
  simp only [write, edit, splice_eq]

theorem loop_spec (sql : String) (known : String → Bool) (targets : Entries)
    (k : String) (ks : List String) (st out : State) :
    loop sql known targets (k :: ks) st = some out ↔
      (known k = true ∧ loop sql known targets ks st = some out) ∨
      (known k = false ∧ ∃ t, targets.lookup k = some t ∧ known t = true ∧
        Simple t ∧ t ∉ st.bound.map Prod.fst ∧
        loop sql known targets ks (write sql st k t) = some out) := by
  cases hk : known k <;> cases ht : targets.lookup k <;>
    simp [loop, hk, ht, simple_iff, and_assoc]

theorem run_spec (parse : Parser) (known : String → Bool) (p : Prepared) (sql : String)
    (out : Text) :
    run parse known p sql = some out ↔
      p.dynamic = false ∧ ∃ st, loop sql known p.targets (p.names.map Prod.fst)
        ⟨units sql, []⟩ = some st ∧
        (∀ b ∈ st.bound, b.1 ∉ physical (parse (units sql)) ∧ 0 < b.2 ∧
          (physical (parse st.sql)).count b.1 = b.2) ∧ st.sql = out := by
  cases h : p.dynamic <;>
    simp [run, h, Option.bind_eq_some_iff, binding_iff]

/-- A plan contains an edit for each key the caller did not supply.
    The order follows the original map of names. -/
inductive Plan (known : String → Bool) (targets : Entries) : List String → Entries → Prop where
  | nil : Plan known targets [] []
  | keep {k ks es} : known k = true → Plan known targets ks es → Plan known targets (k::ks) es
  | bind {k t ks es} : known k = false → targets.lookup k = some t →
      known t = true → Simple t → Plan known targets ks es →
      Plan known targets (k::ks) ((k,t)::es)

def render (text : Text) (es : Entries) := es.foldl (fun s e => edit s e.1 e.2) text

def counts (sql : String) (es : Entries) :=
  es.map (fun e => (e.2, occurrences sql e.1))

theorem plans (sql : String) (known : String → Bool) (targets : Entries)
    (ks : List String) (st out : State) (nd : (st.bound.map Prod.fst).Nodup) :
    loop sql known targets ks st = some out ↔
      ∃ es, Plan known targets ks es ∧ out.sql = render st.sql es ∧
        out.bound = (counts sql es).reverse ++ st.bound ∧ (out.bound.map Prod.fst).Nodup := by
  induction ks generalizing st with
  | nil =>
    constructor
    · intro ok
      cases Option.some.inj ok
      exact ⟨[], .nil, rfl, rfl, nd⟩
    · rintro ⟨es, plan, text, bound, _⟩
      cases plan
      cases out
      cases st
      simp [loop, render, counts] at *
      exact ⟨text.symm, bound.symm⟩
  | cons k ks ih =>
    rw [loop_spec]
    constructor
    · rintro (⟨given, tail⟩ | ⟨absent,t,hit,present,safe,fresh,tail⟩)
      · obtain ⟨es,plan,text,bound,unique⟩ := (ih _ nd).mp tail
        exact ⟨es,.keep given plan,text,bound,unique⟩
      · have next : ((write sql st k t).bound.map Prod.fst).Nodup := by
          simp [write_eq,fresh,nd]
        obtain ⟨es,plan,text,bound,unique⟩ := (ih _ next).mp tail
        refine ⟨(k,t)::es,.bind absent hit present safe plan,?_,?_,unique⟩
        · simpa [write_eq, render] using text
        · simpa [counts, write_eq] using bound
    · rintro ⟨es,plan,text,bound,unique⟩
      cases plan with
      | keep given rest =>
        exact .inl ⟨given,(ih _ nd).mpr ⟨_,rest,text,bound,unique⟩⟩
      | @bind _ t _ more absent hit present safe rest =>
        have step : out.bound = (counts sql more).reverse ++ (write sql st k t).bound := by
          simpa [counts, write_eq] using bound
        have next : ((write sql st k t).bound.map Prod.fst).Nodup := by
          rw [step, List.map_append] at unique
          exact (List.pairwise_append.mp unique).2.1
        have fresh : t ∉ st.bound.map Prod.fst := by
          simpa [write_eq,nd] using next
        refine .inr ⟨absent,t,hit,present,safe,fresh,(ih _ next).mpr
          ⟨more,rest,?_,step,unique⟩⟩
        simpa [render,write_eq] using text

theorem reverse_unique (xs : List String) : xs.reverse.Nodup ↔ xs.Nodup := by
  rw [List.Nodup, List.pairwise_reverse]
  exact ⟨fun h => h.imp (fun ne => Ne.symm ne),fun h => h.imp (fun ne => Ne.symm ne)⟩

theorem concrete_iff (parse : Parser) (known : String → Bool) (p : Prepared)
    (sql : String) (out : Text) :
    run parse known p sql = some out ↔
      p.dynamic = false ∧ ∃ es, Plan known p.targets (p.names.map Prod.fst) es ∧
        out = render (units sql) es ∧ (es.map Prod.snd).Nodup ∧
        ∀ e ∈ es, e.2 ∉ physical (parse (units sql)) ∧ 0 < occurrences sql e.1 ∧
          (physical (parse out)).count e.2 = occurrences sql e.1 := by
  rw [run_spec]
  apply and_congr_right
  intro _
  constructor
  · rintro ⟨st,ok,guard,rfl⟩
    obtain ⟨es,plan,text,bound,unique⟩ := (plans _ _ _ _ _ _ (by simp)).mp ok
    refine ⟨es,plan,text,?_,?_⟩
    · simpa [bound,counts,Function.comp_def,reverse_unique] using unique
    · intro e he
      exact guard (e.2,occurrences sql e.1) (by
        rw [bound]
        simp only [List.append_nil, List.mem_reverse]
        exact List.mem_map.mpr ⟨e,he,rfl⟩)
  · rintro ⟨es,plan,text,unique,guard⟩
    refine ⟨⟨out,(counts sql es).reverse⟩,(plans _ _ _ _ _ _ (by simp)).mpr
      ⟨es,plan,text,by simp,?_⟩,?_,rfl⟩
    · simpa [counts,Function.comp_def,reverse_unique] using unique
    · intro b hb
      obtain ⟨e,mem,rfl⟩ := List.mem_map.mp (List.mem_reverse.mp hb)
      exact guard e mem

/-- Inputs to this stage are the unique content keys, strict parse results
    and the paths returned by lenient discovery for each interpolation.
    Repeated occurrences of the same interpolation share these inputs. -/
def collect (args : String → Arguments) (found : String → Option String) (names : Entries) :=
  names.filterMap fun (k,raw) => (candidate (args raw) (found raw)).map (k,·)

theorem collected (args : String → Arguments) (found : String → Option String)
    {names : Entries} (nd : (names.map Prod.fst).Nodup) {k raw : String}
    (mem : (k,raw) ∈ names) :
    (collect args found names).lookup k = candidate (args raw) (found raw) := by
  induction names with
  | nil => contradiction
  | cons p ps ih =>
    obtain ⟨j,s⟩ := p
    obtain ⟨fresh,tail⟩ := List.nodup_cons.mp nd
    rcases List.mem_cons.mp mem with eq | h
    · cases eq
      have none : (collect args found ps).lookup k = none := by
        apply List.lookup_eq_none_iff.mpr
        intro e he
        obtain ⟨⟨key,value⟩,hit,someEq⟩ := List.mem_filterMap.mp he
        obtain ⟨t,_,rfl⟩ := Option.map_eq_some_iff.mp someEq
        exact bne_iff_ne.mpr fun eq => fresh (List.mem_map.mpr ⟨_,hit,eq.symm⟩)
      cases hc : candidate (args raw) (found raw) <;>
        simp [collect, hc] at none ⊢
      exact none
    · have ne : k ≠ j := by
        intro eq
        exact fresh (List.mem_map.mpr ⟨_,h,eq⟩)
      have rest := ih tail h
      cases hc : candidate (args s) (found s) <;>
        simpa [collect, hc, List.lookup_cons, show (k == j) = false from beq_eq_false_iff_ne.mpr ne] using rest

def document (parse : Parser) (p : Prepared) (sql : String)
    (args : String → Arguments) (found : String → Option String) : ReadTree.Document :=
  ⟨{p with targets := collect args found p.names}, sql, parse (units sql), literalCall ∘ args⟩

theorem prepared_iff (parse : Parser) (p : Prepared) (sql : String)
    (args : String → Arguments) (found : String → Option String)
    (nd : (p.names.map Prod.fst).Nodup) :
    (finish (before (document parse p sql args found))).dynamic = false ↔
      p.dynamic = false ∧ ∀ e ∈ p.names, Literal (args e.2) ∧
        (physical (parse (units sql))).count e.1 = occurrences sql e.1 := by
  rw [ReadTree.static_iff]
  simp only [document, Function.comp_apply]
  apply and_congr_right
  intro _
  apply forall_congr'
  rintro ⟨k,raw⟩
  apply forall_congr'
  intro mem
  rw [collected args found nd mem]
  simp [Option.isSome_iff_exists, candidate_iff, literal_iff]

theorem planned {known : String → Bool} {targets : Entries} {ks : List String}
    {es : Entries} (plan : Plan known targets ks es)
    {k : String} (mem : k ∈ ks) (absent : known k = false) :
    ∃ t, (k,t) ∈ es ∧ targets.lookup k = some t ∧ known t = true ∧ Simple t := by
  induction plan with
  | nil => contradiction
  | keep given _ ih =>
    rcases List.mem_cons.mp mem with rfl | tail
    · simp [absent] at given
    exact ih tail
  | bind _ hit available safe _ ih =>
    rcases List.mem_cons.mp mem with rfl | tail
    · exact ⟨_,List.mem_cons_self,hit,available,safe⟩
    obtain ⟨t,m,rest⟩ := ih tail
    exact ⟨t,List.mem_cons_of_mem _ m,rest⟩

theorem reference {parse : Parser} {known : String → Bool} {p : Prepared} {sql : String}
    {args : String → Arguments} {found : String → Option String} {out : Text}
    (nd : (p.names.map Prod.fst).Nodup)
    (ok : run parse known (finish (before (document parse p sql args found))) sql = some out)
    {k raw : String} (mem : (k,raw) ∈ p.names) (absent : known k = false) :
    Literal (args raw) ∧ 0 < occurrences sql k ∧
      (physical (parse (units sql))).count k = occurrences sql k ∧
      ∃ t, found raw = some t ∧ known t = true ∧ Simple t ∧
        t ∉ physical (parse (units sql)) ∧ (physical (parse out)).count t = occurrences sql k := by
  obtain ⟨static,es,plan,_,_,reads⟩ := (concrete_iff ..).mp ok
  obtain ⟨literal,beforeCount⟩ := ((prepared_iff _ _ _ _ _ nd).mp static).2 _ mem
  obtain ⟨t,m,hit,available,safe⟩ := planned plan (List.mem_map.mpr ⟨_,mem,rfl⟩) absent
  obtain ⟨fresh,pos,afterCount⟩ := reads _ m
  change (collect args found p.names).lookup k = some t at hit
  rw [collected args found nd mem,candidate_iff] at hit
  exact ⟨literal,pos,beforeCount,t,hit.1,available,safe,fresh,afterCount⟩

/-- For the development check's canonical literal references, the
    output multiplicity belongs to the same registered table selected
    by the independent resolution model and the caller's schema. -/
theorem registered_read {α : Type} {parse : Parser} {l r : Prepared} {sql : String}
    {tables : Catalog α} {registered : List String} {note : String} {rows : List Row}
    {k : String} {out : Text}
    (paired : verify l r note rows = true) (checked : checkTargets l tables registered = true)
    (ok : run parse (fun n => (tables n).isSome) r sql = some out)
    (hit : k ∈ r.names.map Prod.fst) :
    ∃ t, r.names.lookup k = some (literal t) ∧ t ∈ registered ∧
      bindings tables l.targets k = tables t ∧ Simple t ∧
      t ∉ physical (parse (units sql)) ∧ 0 < occurrences sql k ∧
      (physical (parse out)).count t = occurrences sql k ∧
      (Resolution.replay (request t) true false registered).result =
        .row ((registered.map Resolution.key).idxOf (Resolution.key t)) := by
  obtain ⟨t,name,target,reg,absent,_,binding,resolved⟩ := exact_target paired checked hit
  obtain ⟨_,es,plan,_,_,reads⟩ := (concrete_iff ..).mp ok
  obtain ⟨u,mem,lookup,_,simpleTarget⟩ := planned plan hit (by simp [absent])
  have eq := Option.some.inj (lookup.symm.trans target)
  subst u
  obtain ⟨fresh,pos,count⟩ := reads _ mem
  exact ⟨t,name,reg,binding,simpleTarget,fresh,pos,count,resolved⟩

#print axioms literal_iff
#print axioms candidate_iff
#print axioms simple_iff
#print axioms splice_eq
#print axioms write_eq
#print axioms loop_spec
#print axioms run_spec
#print axioms plans
#print axioms reverse_unique
#print axioms concrete_iff
#print axioms collected
#print axioms prepared_iff
#print axioms planned
#print axioms reference
#print axioms registered_read
end Substitution
