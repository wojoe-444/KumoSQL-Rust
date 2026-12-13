import VolatilityProof

namespace VolatilityGate
open DynamicIdentity PremiseRegistry

theorem order_iff (c : Call) :
    decides c = true ↔
      (c.name = "ARRAY_AGG" ∨ c.name = "STRING_AGG" ∨ c.name = "ARRAY_CONCAT_AGG") ∧
      ∃ key, c.first = some key ∧ key ∈ c.orderBy := by
  cases h : c.first <;> simp [decides,h] <;> grind

theorem call_mem (v : Evidence) (c : Call) :
    c ∈ (trace v).calls ↔ Visit.call c ∈ v.visits := by
  rw [trace, List.mem_filterMap]
  constructor
  · rintro ⟨a,h,e⟩
    cases a <;> simp at e
    exact e ▸ h
  · intro h
    exact ⟨.call c,h,rfl⟩

theorem inner_mem (v : Evidence) (q : QueryVisit) :
    q ∈ queries v ↔ Visit.inner q ∈ v.visits := by
  rw [queries, List.mem_filterMap]
  constructor
  · rintro ⟨a,h,e⟩
    cases a <;> simp at e
    exact e ▸ h
  · intro h
    exact ⟨.inner q,h,rfl⟩

theorem limit_iff (v : Evidence) :
    0 < (trace v).innerLimits ↔
      ∃ q, Visit.inner q ∈ v.visits ∧ (q.limit = true ∨ Pipe.limit ∈ q.pipes) := by
  change 0 < ((queries v).filter hasLimit).length ↔ _
  simp [List.length_pos_iff_exists_mem,inner_mem,hasLimit]

theorem array_mem (r : Report) (d : String) :
    d ∈ arraysOf r ↔ Finding.array d ∈ r.findings := by
  rw [arraysOf,List.mem_filterMap]
  constructor
  · rintro ⟨a,h,e⟩
    cases a <;> simp at e
    exact e ▸ h
  · intro h
    exact ⟨.array d,h,rfl⟩

theorem window_mem (r : Report) (d : String) :
    d ∈ windowsOf r ↔ Finding.window d ∈ r.findings := by
  rw [windowsOf,List.mem_filterMap]
  constructor
  · rintro ⟨a,h,e⟩
    cases a <;> simp at e
    exact e ▸ h
  · intro h
    exact ⟨.window d,h,rfl⟩

theorem array_iff (v : Evidence) :
    ((trace v).expansion && (trace v).constructed) = true ↔
      Visit.unnest ∈ v.visits ∧ Visit.arraySubquery ∈ v.visits := by
  simp [trace,List.any_eq_true]
  constructor
  · rintro ⟨⟨a,h,e⟩,⟨b,k,f⟩⟩
    constructor
    · cases a <;> simp_all
    · cases b <;> simp_all
  · rintro ⟨h,k⟩
    exact ⟨⟨.unnest,h,rfl⟩,⟨.arraySubquery,k,rfl⟩⟩

#print axioms order_iff
#print axioms call_mem
#print axioms inner_mem
#print axioms limit_iff
#print axioms array_mem
#print axioms window_mem
#print axioms array_iff

/-- A tie that must be blocked or disclosed, before any deduplication. -/
def Site (v : Evidence) (s : String) : Prop :=
  (∃ c, Visit.call c ∈ v.visits ∧ tieCall c = true ∧
    "order-dependent aggregate " ++ c.text = s) ∨
  (Visit.unnest ∈ v.visits ∧ Visit.arraySubquery ∈ v.visits ∧
    ∃ d, Finding.array d ∈ v.report.findings ∧ "tie-dependent array order: " ++ d = s) ∨
  (0 < (trace v).innerLimits ∧ v.report.unsupported = none ∧ .limit ∈ v.report.findings ∧
    s = "LIMIT inside a subquery can select different rows on each run") ∨
  ((trace v).calls.any byWindow = true ∧
    ∃ d, Finding.window d ∈ v.keyed.findings ∧ "tie-dependent window: " ++ d = s)

private theorem gated {α : Type} (x : α) (b : Bool) (xs : List α) :
    x ∈ (if b then xs else []) ↔ b = true ∧ x ∈ xs := by
  cases b <;> simp

theorem site_iff (v : Evidence) (s : String) : s ∈ sites v ↔ Site v s := by
  have unsupported : (trace v).unsupported = false ↔ v.report.unsupported = none := by
    simp [trace]
  have tied : (trace v).limitTie = true ↔ .limit ∈ v.report.findings := by simp [trace]
  simp only [sites,Site,List.mem_append,gated,array_iff,List.mem_map,List.mem_filter,
    call_mem, array_mem, window_mem, List.mem_singleton]
  simp only [Bool.and_eq_true,
    Bool.not_eq_true',decide_eq_true_eq,unsupported,tied]
  simp only [or_assoc,and_assoc]

theorem tie_opt_in {v : Evidence} {same : Bool} (clear : Clear (trace v) same)
    {s : String} (site : Site v s) : same = true := by
  obtain ⟨_,_,_,arr,lim,win,agg⟩ := clear
  rw [← Bool.not_eq_false]
  intro off
  rcases site with ⟨c,h,t,_⟩ | ⟨u,a,d,h,_⟩ | ⟨l,_,m,_⟩ | ⟨w,d,h,_⟩
  · have hc := List.any_eq_true.mpr ⟨c,(call_mem v c).mpr h,t⟩
    rw [agg off] at hc
    contradiction
  · obtain ⟨u',a'⟩ := Bool.and_eq_true_iff.mp ((array_iff v).mpr ⟨u,a⟩)
    have empty := (arr u' a').2 off
    have mem := (array_mem _ _).mpr h
    simp [trace] at empty
    simp [empty] at mem
  · have no := (lim l).2 off
    simp [trace,m] at no
  · have empty := (win w).2 off
    have mem := (window_mem _ _).mpr h
    simp [trace] at empty
    simp [empty] at mem

/-- A necessary label on a clear trace. The array and inner LIMIT paths
    may both use the same unkeyed facts. -/
def Required (v : Evidence) (t : String) : Prop :=
  ((Visit.unnest ∈ v.visits ∧ Visit.arraySubquery ∈ v.visits) ∧ t ∈ v.report.facts) ∨
  ((∃ c, Visit.call c ∈ v.visits ∧ stableCall c = true) ∧ t = sharedTime) ∨
  ((∃ c, Visit.call c ∈ v.visits ∧ routineCall c = true) ∧ t = ROUTINE_ASSUMPTION) ∨
  (0 < (trace v).innerLimits ∧ .limit ∉ v.report.findings ∧ t ∈ v.report.facts) ∨
  ((trace v).calls.any byWindow = true ∧ t ∈ v.keyed.facts) ∨
  ∃ s, Site v s ∧ tieLabel s = t

theorem premise_iff {v : Evidence} {same : Bool} (clear : Clear (trace v) same)
    (t : String) : t ∈ assumptions v same ↔ Required v t := by
  have opt (h : ∃ s, Site v s ∧ tieLabel s = t) : same = true := by
    obtain ⟨_,site,_⟩ := h
    exact tie_opt_in clear site
  have supported (h : 0 < (trace v).innerLimits) := (clear.2.2.2.2.1 h).1
  have untied : (trace v).limitTie = false ↔ .limit ∉ v.report.findings := by simp [trace]
  have calls (p : Call → Bool) : (trace v).calls.any p = true ↔
      ∃ c, Visit.call c ∈ v.visits ∧ p c = true := by simp [List.any_eq_true,call_mem]
  simp only [assumptions,Required,List.mem_append,gated,array_iff,List.mem_singleton,
    calls stableCall,calls routineCall, List.mem_map, site_iff]
  simp only [Bool.and_eq_true,
    Bool.not_eq_true',decide_eq_true_eq,untied]
  have opt' : (same = true ∧ ∃ s, Site v s ∧ tieLabel s = t) ↔
      ∃ s, Site v s ∧ tieLabel s = t := ⟨And.right,fun h => ⟨opt h,h⟩⟩
  have remove (P : Prop) : (0 < (trace v).innerLimits ∧ (trace v).unsupported = false ∧ P) ↔
      0 < (trace v).innerLimits ∧ P := ⟨fun h => ⟨h.1,h.2.2⟩,fun h => ⟨h.1,supported h.1,h.2⟩⟩
  simp only [or_assoc,and_assoc,opt',remove]

#print axioms site_iff
#print axioms tie_opt_in
#print axioms premise_iff

/-- Validation and output inference are still external. Neither the
    blocker bit nor the volatility labels are supplied to the checker. -/
structure Analysis where
  evidence : Evidence
  validation : Option Bool := some false
  columns : Option (List String) := none

def project (a : Analysis) (same : Bool) : Side where
  validation := a.validation
  columns := a.columns
  blockers := if blocked (trace a.evidence) same then ["blocked"] else []
  assumptions := assumptions a.evidence same

variable {α : Type} [DecidableEq α]

def checkReport (l r : RustSqlx.Prepared) (x y : Option α) (o : Options)
    (a b : Analysis) (out : List String) (same : Bool) :=
  recheck l r x y o (project a same) (project b same) out

theorem project_iff (l r : RustSqlx.Prepared) (x y : Option α) (o : Options)
    (a b : Analysis) (out : List String) (same : Bool) :
    checkReport l r x y o a b out same = true ↔
      verify l r x y o (project a same) (project b same) out
        (trace a.evidence) (trace b.evidence) same = true := by
  have agree (c : Analysis) : (project c same).blockers.isEmpty =
      !blocked (trace c.evidence) same := by
    cases h : blocked (trace c.evidence) same <;> simp [project,h]
  simp [checkReport,verify,agree]

variable {l r : RustSqlx.Prepared} {x y : Option α} {o : Options}
  {a b : Analysis} {out : List String} {same : Bool}

theorem clear_sides (ok : checkReport l r x y o a b out same = true) :
    Clear (trace a.evidence) same ∧ Clear (trace b.evidence) same :=
  let h := checked ((project_iff ..).mp ok)
  ⟨h.1,h.2.1⟩

/-- Every output label has a source, even if a collision during restoration
    makes that source nonunique. Structural and arithmetic extras are
    determined by the two validations and the arithmetic option. -/
theorem labels_iff (ok : checkReport l r x y o a b out same = true) (t : String) :
    t ∈ out ↔ t = assumption ∨ ∃ u, render l u = t ∧
      (Required a.evidence u ∨ Required b.evidence u ∨
       u ∈ extras o (a.validation.getD false) (b.validation.getD false)) := by
  obtain ⟨ha,hb⟩ := clear_sides ok
  simp only [checkReport,recheck,Bool.and_eq_true,beq_iff_eq] at ok
  obtain ⟨_,_,_,_,_,_,_,_,⟨i,j,hi,hj,_,_,_,rfl⟩,rfl⟩ := (route_iff ..).mp ok.1
  change a.validation = some i at hi
  change b.validation = some j at hj
  simp only [List.mem_append,List.mem_map,List.mem_singleton,ok.2,dedup_mem,
    hi,hj,Option.getD_some]
  simp only [project,premise_iff ha,premise_iff hb,or_assoc]
  constructor
  · rintro (⟨u,h,e⟩ | eq)
    · exact Or.inr ⟨u,e,h⟩
    · exact Or.inl eq
  · rintro (eq | ⟨u,e,h⟩)
    · exact Or.inr eq
    · exact Or.inl ⟨u,h,e⟩

theorem tie_disclosed (ok : checkReport l r x y o a b out same = true)
    {s : String} (hit : Site a.evidence s ∨ Site b.evidence s) :
    same = true ∧ render l (tieLabel s) ∈ out := by
  have req (v : Evidence) (h : Site v s) : Required v (tieLabel s) :=
    .inr (.inr (.inr (.inr (.inr ⟨s,h,rfl⟩))))
  obtain ⟨ha,hb⟩ := clear_sides ok
  refine ⟨hit.elim (tie_opt_in ha) (tie_opt_in hb), (labels_iff ok _).mpr ?_⟩
  exact .inr ⟨_,rfl,hit.elim (fun h => .inl (req _ h)) (fun h => .inr (.inl (req _ h)))⟩

theorem refusal (ok : checkReport l r x y o a b out same = true) (schema : Schema)
    (candidate : Bool) (restored : RustAdmission.Registry)
    (p : ProofAdmission.Policy) (i : RustAdmission.Input) (s : RustAdmission.Signals)
    (status : RewriteEvidence.Status) :
    RustAdmission.trusted (RustAdmission.admitUse p {i with
      premises := RustAdmission.classify s (selectRegistry candidate l r schema restored) note out})
      status = false :=
  (checked_refusal ok schema candidate restored p i s status).2.2

#print axioms project_iff
#print axioms clear_sides
#print axioms labels_iff
#print axioms tie_disclosed
#print axioms refusal

/-- Names whose evaluation is tied to a clock or a session, specified
    independently of the Rust table. -/
def Contextual (n : String) : Prop :=
  n = "CURRENT_DATE" ∨ n = "CURRENT_DATETIME" ∨ n = "CURRENT_TIME" ∨
  n = "CURRENT_TIMESTAMP" ∨ n = "SESSION_USER" ∨ n = "CURRENT_USER"

theorem contextual_iff (c : Call) :
    stableCall c = true ↔ byWindow c = false ∧ Contextual (base c.name) := by
  have names (n : String) : n ∈ stable ↔ Contextual n := by simp [stable,Contextual]
  have disjoint {n : String} (h : Contextual n) : n ∉ perRow := by
    rcases h with rfl|rfl|rfl|rfl|rfl|rfl <;> decide
  simp [stableCall,names]
  exact fun h _ => disjoint h

/-- This boundary still depends on the supplied aggregate and builtin
    catalogs. Membership does not certify the listed routines. -/
def UnknownName (n : String) : Prop :=
  ¬ Fresh n ∧ ¬ Approx n ∧ ¬ Contextual n ∧ n ∉ ordered ∧ n ∉ aggregates ∧ n ∉ builtins

theorem routine_iff (c : Call) :
    routineCall c = true ↔ byWindow c = false ∧ UnknownName (base c.name) := by
  have names (n : String) : n ∈ stable ↔ Contextual n := by simp [stable,Contextual]
  have m (xs : List String) (n : String) : xs.contains n = false ↔ n ∉ xs := by simp
  have h := call_iff c
  simp only [routineCall,UnknownName,Bool.and_eq_true,Bool.not_eq_true',m,names]
  grind only

theorem context_disclosed (ok : checkReport l r x y o a b out same = true)
    {c : Call} (seen : Visit.call c ∈ a.evidence.visits ∨ Visit.call c ∈ b.evidence.visits)
    (plain : c.over = false) (ctx : Contextual (base c.name)) : render l sharedTime ∈ out := by
  have hit := (contextual_iff c).mpr ⟨by simp [byWindow,plain],ctx⟩
  have req (v : Evidence) (h : Visit.call c ∈ v.visits) : Required v sharedTime :=
    .inr (.inl ⟨⟨c,h,hit⟩,rfl⟩)
  exact (labels_iff ok _).mpr (.inr
    ⟨_,rfl,seen.elim (fun h => .inl (req _ h)) (fun h => .inr (.inl (req _ h)))⟩)

theorem routine_disclosed (ok : checkReport l r x y o a b out same = true)
    {c : Call} (seen : Visit.call c ∈ a.evidence.visits ∨ Visit.call c ∈ b.evidence.visits)
    (plain : c.over = false) (unknown : UnknownName (base c.name)) :
    render l ROUTINE_ASSUMPTION ∈ out := by
  have hit := (routine_iff c).mpr ⟨by simp [byWindow,plain],unknown⟩
  have req (v : Evidence) (h : Visit.call c ∈ v.visits) : Required v ROUTINE_ASSUMPTION :=
    .inr (.inr (.inl ⟨⟨c,h,hit⟩,rfl⟩))
  exact (labels_iff ok _).mpr (.inr
    ⟨_,rfl,seen.elim (fun h => .inl (req _ h)) (fun h => .inr (.inl (req _ h)))⟩)

#print axioms contextual_iff
#print axioms routine_iff
#print axioms context_disclosed
#print axioms routine_disclosed

open PredicateVerdict

theorem dedup_twice (xs : List String) : dedup (xs ++ xs) = dedup xs := by
  have fixed (acc ys : List String) (sub : ∀ t ∈ ys, t ∈ acc) :
      ys.foldl insertLabel acc = acc := by
    induction ys with
    | nil => rfl
    | cons y ys ih =>
      have hit := sub y (by simp)
      rw [List.foldl_cons,show insertLabel acc y = acc by simp [insertLabel,hit]]
      exact ih (fun t h => sub t (List.mem_cons_of_mem _ h))
  rw [dedup,List.foldl_append]
  exact fixed (dedup xs) xs (fun t h => (dedup_mem xs t).mpr h)

/-- When both visits and validations agree, acceptance fixes the exact
    sequence, including the order of restoration relative to deduplication.
    Arbitrary SQLX maps can make two different labels render identically. -/
theorem direct_iff (q : RustSqlx.Prepared) (ast : α) (o : Options)
    (a : Analysis) (same : Bool) (out : List String) :
    checkReport q q (some ast) (some ast) o a a out same = true ↔
      q.dynamic = true ∧ render q assumption = assumption ∧
      Clear (trace a.evidence) same ∧ ∃ structural,
        a.validation = some structural ∧
        out = (dedup (assumptions a.evidence same) ++
          extras o structural structural).map (render q) ++ [assumption] := by
  have compatible : Compatible o (project a same) (project a same) := by
    intro xs ys hx hy
    have eq := Option.some.inj (hx.symm.trans hy)
    simp [eq]
  have empty : (project a same).blockers = [] ↔ Clear (trace a.evidence) same := by
    rw [← clear_iff]
    cases h : blocked (trace a.evidence) same <;> simp [project,h]
  simp only [checkReport,recheck,Bool.and_eq_true,beq_iff_eq,route_iff,Accepted,
    compatible,empty,dedup_twice, Option.some.injEq]
  constructor
  · rintro ⟨⟨hd,_,_,_,_,_,_,_,⟨i,j,hi,hj,h,_,_,rfl⟩,rfl⟩,stable⟩
    have eq := Option.some.inj (hi.symm.trans hj)
    exact ⟨hd,stable,h,i,hi,by rw [stable,eq]; rfl⟩
  · rintro ⟨hd,stable,h,i,hi,rfl⟩
    exact ⟨⟨hd,trivial,trivial,trivial,ast,_,rfl,rfl,⟨i,i,hi,hi,h,h,trivial,rfl⟩,
      by rw [stable]; rfl⟩,stable⟩

#print axioms dedup_twice
#print axioms direct_iff

end VolatilityGate
