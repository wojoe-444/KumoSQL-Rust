import RustSubstitution

namespace Substitution
open RustSqlx PhysicalRead ReadTree

abbrev Props := List (String × Option String)

def asField : Option String → Resolution.Field
  | none => .other
  | some s => .lit s

def get (fs : Props) (k : String) := ((fs.lookup k).map asField).getD .missing

def allowed (fs : Props) := fs.all fun p =>
  ["database","project","schema","dataset","name"].contains p.1

def fields (fs : Props) : Resolution.Fields :=
  ⟨get fs "database", get fs "project", get fs "schema", get fs "dataset", get fs "name",
   if allowed fs then .absent else .nonString⟩

def decoded : Arguments → Resolution.Request
  | .invalid => .when
  | .selfRef => .selfRef none
  | .positional args => .names (args.map asField)
  | .object fs => .object (fields fs)

theorem optional_eq (fs : Props) (k : String) :
    optional fs k = (get fs k).read := by
  unfold optional get
  rcases fs.lookup k with _ | (_ | _) <;> rfl

theorem object_eq (fs : Props) :
    fromArgs (.object fs) = (fields fs).object := by
  have name : (fs.lookup "name").join = (get fs "name").value := by
    unfold get
    rcases fs.lookup "name" with _ | (_ | _) <;> rfl
  simp only [fromArgs, optional_eq, name, Resolution.Fields.object, fields,
    Resolution.objectField, bind_assoc, pure_bind]

theorem positional_eq (xs : List (Option String)) :
    fromArgs (.positional xs) = Resolution.positional (xs.map asField) := by
  rcases xs with _ | ⟨a, _ | ⟨b, _ | ⟨c, _ | rest⟩⟩⟩
  · rfl
  · cases a <;> rfl
  · cases a <;> cases b <;> rfl
  · cases a <;> cases b <;> cases c <;> rfl
  · cases a <;> cases b <;> cases c <;> rfl

theorem discovery_eq (kind : Kind) (a : Arguments) :
    discovered kind a =
      match kind with
      | .ref | .resolve => (decoded a).target
      | _ => none := by
  cases kind <;> cases a <;> first | rfl | apply positional_eq | apply object_eq

theorem external_eq (a : Arguments) : externalTarget a = (decoded a).explicit := by
  cases a with
  | invalid | selfRef => rfl
  | positional xs => exact positional_eq xs
  | object fs =>
    change (if allowed fs then fromArgs (.object fs) else none) = _
    rw [object_eq]
    simp only [decoded, Resolution.Request.explicit]
    cases h : allowed fs <;> simp [fields, h]

theorem explicit_eq (t : Resolution.Target) : explicitPath t = t.path := by
  have ok (ps : List Qualified.Part) :
      (decide (ps.length > 3) || ps.any (fun p =>
        p.isEmpty || Qualified.trim Qualified.space p != p || p.contains '`')) =
        !(decide (ps.length ≤ 3) && ps.all Qualified.clean) := by
    apply Bool.eq_iff_iff.mpr
    simp [Qualified.clean, List.any_eq_true]
    grind
  simp only [explicitPath, Resolution.Target.path, Resolution.Target.render, Qualified.valid, ok]
  simp only [Bool.not_eq_true', Bool.eq_false_iff, ite_not]

theorem candidate_iff (a : Arguments) (t : String) :
    path a = some t ↔ (decoded a).path = some t := by
  simp only [path, external_eq, Resolution.Request.path, funext explicit_eq]

theorem eval_agrees (a : Arguments) (cfg : Option Resolution.Target)
    (h : a ≠ .selfRef) : evalPath a cfg = path a := by
  cases a <;> first | rfl | contradiction

theorem malformed_iff (a : Arguments) :
    malformed a = true ↔ (decoded a).explicit.isSome = true ∧ (decoded a).path = none := by
  simp [malformed, external_eq, path, Resolution.Request.path, funext explicit_eq]

def Literal : Arguments → Prop
  | .invalid => False
  | .selfRef => True
  | .positional args => (1 ≤ args.length ∧ args.length ≤ 3) ∧ ∀ a ∈ args, ∃ s, a = some s
  | .object fs => allowed fs = true ∧ (get fs "name").value.isSome = true ∧
      get fs "database" ≠ .other ∧ get fs "project" ≠ .other ∧
      get fs "schema" ≠ .other ∧ get fs "dataset" ≠ .other

theorem literal_iff (a : Arguments) : literalCall a = true ↔ Literal a := by
  cases a with
  | invalid | selfRef => simp [literalCall, Literal, externalTarget, fromArgs]
  | object fs =>
    change (if allowed fs then fromArgs (.object fs) else none).isSome = true ↔ _
    rw [object_eq]
    cases h : allowed fs <;> simp [Literal, h, Resolution.object_iff, fields]
  | positional xs =>
    rcases xs with _ | ⟨a, _ | ⟨b, _ | ⟨c, _ | rest⟩⟩⟩
    · simp [literalCall, externalTarget, fromArgs, Literal]
    · cases a <;> simp [literalCall, externalTarget, fromArgs, Literal]
    · cases a <;> cases b <;> simp [literalCall, externalTarget, fromArgs, Literal]
    · cases a <;> cases b <;> cases c <;> simp [literalCall, externalTarget, fromArgs, Literal]
    · cases a <;> cases b <;> cases c <;> simp [literalCall, externalTarget, fromArgs, Literal] <;> omega

theorem strict_eq (a : Arguments) : literalCall a = Resolution.strict (decoded a) true := by
  cases a with
  | invalid | selfRef => rfl
  | positional xs => simp [literalCall, external_eq, decoded, Resolution.strict, Resolution.Request.explicit]
  | object fs =>
    cases h : allowed fs <;>
      simp [literalCall, external_eq, decoded, Resolution.strict, fields, h, Resolution.Request.explicit,
        Resolution.Request.target]

theorem literal_fields {fs : Props} (nd : (fs.map Prod.fst).Nodup)
    (ok : Literal (.object fs)) {k : String} {v : Option String} (hit : (k,v) ∈ fs) :
    k ∈ ["database","project","schema","dataset","name"] ∧ ∃ s, v = some s := by
  obtain ⟨keys,n,d,p,s,t⟩ := ok
  have key := List.contains_iff_mem.mp (List.all_eq_true.mp keys _ hit)
  refine ⟨key,?_⟩
  have present : fs.lookup k = some v := by
    clear keys n d p s t
    induction fs with
    | nil => contradiction
    | cons hd tail ih =>
      obtain ⟨j,w⟩ := hd
      obtain ⟨fresh,rest⟩ := List.nodup_cons.mp nd
      rcases List.mem_cons.mp hit with eq | mem
      · cases eq; simp
      · have ne : k ≠ j := fun eq => fresh (List.mem_map.mpr ⟨_, mem,eq⟩)
        simp [List.lookup_cons, show (k == j) = false from beq_eq_false_iff_ne.mpr ne, ih rest mem]
  rcases v with _ | value
  · have bad : get fs k = .other := by simp [get, present, asField]
    simp at key
    rcases key with rfl | rfl | rfl | rfl | rfl <;> simp_all [Resolution.Field.value]
  · exact ⟨_,rfl⟩

theorem path_literal {a : Arguments} {t : String} (ok : path a = some t) :
    literalCall a = true := by
  obtain ⟨_,h,_⟩ := Option.bind_eq_some_iff.mp ok
  cases a <;> simp [literalCall,h]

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

/-- Strict decode results are shared across occurrences of a content key. -/
def collect (args : String → Arguments) (names : Entries) :=
  names.filterMap fun (k,raw) => (path (args raw)).map (k,·)

theorem collected (args : String → Arguments)
    {names : Entries} (nd : (names.map Prod.fst).Nodup) {k raw : String}
    (mem : (k,raw) ∈ names) :
    (collect args names).lookup k = path (args raw) := by
  induction names with
  | nil => contradiction
  | cons p ps ih =>
    obtain ⟨j,s⟩ := p
    obtain ⟨fresh,tail⟩ := List.nodup_cons.mp nd
    rcases List.mem_cons.mp mem with eq | h
    · cases eq
      have none : (collect args ps).lookup k = none := by
        apply List.lookup_eq_none_iff.mpr
        intro e he
        obtain ⟨⟨key,value⟩,hit,someEq⟩ := List.mem_filterMap.mp he
        obtain ⟨t,_,rfl⟩ := Option.map_eq_some_iff.mp someEq
        exact bne_iff_ne.mpr fun eq => fresh (List.mem_map.mpr ⟨_,hit,eq.symm⟩)
      cases hc : path (args raw) <;>
        simp [collect, hc] at none ⊢
      exact none
    · have ne : k ≠ j := by
        intro eq
        exact fresh (List.mem_map.mpr ⟨_,h,eq⟩)
      have rest := ih tail h
      cases hc : path (args s) <;>
        simpa [collect, hc, List.lookup_cons, show (k == j) = false from beq_eq_false_iff_ne.mpr ne] using rest

def document (parse : Parser) (p : Prepared) (sql : String)
    (args : String → Arguments) : ReadTree.Document :=
  ⟨{p with dynamic := p.names.any (fun e => malformed (args e.2)),
           targets := collect args p.names}, sql, parse (units sql), literalCall ∘ args⟩

theorem prepared_iff (parse : Parser) (p : Prepared) (sql : String)
    (args : String → Arguments) (nd : (p.names.map Prod.fst).Nodup) :
    (finish (before (document parse p sql args))).dynamic = false ↔
      (∀ e ∈ p.names, (decoded (args e.2)).explicit.isSome = true →
        (decoded (args e.2)).path ≠ none) ∧
      ∀ e ∈ p.names, Literal (args e.2) ∧
        (physical (parse (units sql))).count e.1 = occurrences sql e.1 := by
  rw [ReadTree.static_iff]
  simp only [document, Function.comp_apply]
  apply and_congr
  · simp [← Bool.not_eq_true, List.any_eq_true, malformed_iff]
  apply forall_congr'
  rintro ⟨k,raw⟩
  apply forall_congr'
  intro mem
  rw [collected args nd mem, literal_iff]
  apply and_congr_left
  intro _
  exact or_iff_right_of_imp fun h =>
    (literal_iff _).mp (path_literal (Option.isSome_iff_exists.mp h).choose_spec)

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
    {args : String → Arguments} {out : Text}
    (nd : (p.names.map Prod.fst).Nodup)
    (ok : run parse known (finish (before (document parse p sql args))) sql = some out)
    {k raw : String} (mem : (k,raw) ∈ p.names) (absent : known k = false) :
    Literal (args raw) ∧ 0 < occurrences sql k ∧
      (physical (parse (units sql))).count k = occurrences sql k ∧
      ∃ t, (decoded (args raw)).path = some t ∧ known t = true ∧ Simple t ∧
        t ∉ physical (parse (units sql)) ∧ (physical (parse out)).count t = occurrences sql k := by
  obtain ⟨static,es,plan,_,_,reads⟩ := (concrete_iff ..).mp ok
  obtain ⟨literal,beforeCount⟩ := ((prepared_iff _ _ _ _ nd).mp static).2 _ mem
  obtain ⟨t,m,hit,available,safe⟩ := planned plan (List.mem_map.mpr ⟨_,mem,rfl⟩) absent
  obtain ⟨fresh,pos,afterCount⟩ := reads _ m
  change (collect args p.names).lookup k = some t at hit
  rw [collected args nd mem,candidate_iff] at hit
  exact ⟨literal,pos,beforeCount,t,hit,available,safe,fresh,afterCount⟩

theorem collected_keys (args : String → Arguments) (names : Entries) :
    ((collect args names).map Prod.fst).Sublist (names.map Prod.fst) := by
  induction names with
  | nil => exact .slnil
  | cons e es ih =>
    obtain ⟨k,raw⟩ := e
    cases h : path (args raw) with
    | none => simpa [collect,h] using ih.cons k
    | some t => simpa [collect,h] using ih.cons₂ k

/-- Without assuming a target string or a static flag, a successful
    substitution for an unbound key uses the evaluator's path. When the
    catalog is registered, exact lookup beats every competing suffix. -/
theorem decoded_read {α : Type} {parse : Parser} {p : Prepared} {sql : String}
    {args : String → Arguments} {out : Text} {tables : Catalog α} {registered : List String}
    (nd : (p.names.map Prod.fst).Nodup)
    (catalog : ∀ t, (tables t).isSome = true → t ∈ registered)
    (ok : run parse (fun t => (tables t).isSome)
      (finish (before (document parse p sql args))) sql = some out)
    {k raw : String} (mem : (k,raw) ∈ p.names) (absent : tables k = none) :
    ∃ t, (∀ cfg, evalPath (args raw) cfg = some t) ∧ Simple t ∧
      bindings tables (collect args p.names) k = tables t ∧ (tables t).isSome = true ∧
      t ∉ physical (parse (units sql)) ∧ 0 < occurrences sql k ∧
      (physical (parse out)).count t = occurrences sql k ∧
      (Resolution.replay (decoded (args raw)) true false registered).result =
        .row ((registered.map Resolution.key).idxOf (Resolution.key t)) := by
  obtain ⟨literal,pos,_,t,resolved,known,safe,fresh,count⟩ := reference nd ok mem (by simp [absent])
  have target := (candidate_iff _ _).mpr resolved
  have external : args raw ≠ .selfRef := by
    intro h
    rw [h] at target
    contradiction
  refine ⟨t,fun cfg => (eval_agrees _ cfg external).trans target,safe,?_,known,fresh,pos,count,?_⟩
  · rw [binding_lookup _ _ (nd.sublist (collected_keys args _)), collected args nd mem, target, absent]
    rfl
  · exact Resolution.exact_read _ _ _ _ _ ((strict_eq _).symm.trans ((literal_iff _).mpr literal))
      resolved (List.mem_map.mpr ⟨_,catalog _ known,rfl⟩)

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

#print axioms optional_eq
#print axioms object_eq
#print axioms positional_eq
#print axioms discovery_eq
#print axioms external_eq
#print axioms explicit_eq
#print axioms candidate_iff
#print axioms eval_agrees
#print axioms malformed_iff
#print axioms literal_iff
#print axioms strict_eq
#print axioms literal_fields
#print axioms path_literal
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
#print axioms collected_keys
#print axioms decoded_read
#print axioms registered_read
end Substitution
