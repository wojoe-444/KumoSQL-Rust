/-
  Theorems about the nondeterminism gate generated from `gate_kernel.rs` (GateKernel.lean),
  against the BigQuery nondeterminism specification (BqNondet*, NONDET.md).

  * The kernel's catalog against the specification's catalog: every function the BigQuery
    documentation calls random is blocked, and every per-statement function is disclosed.
  * What admission means: an admitted query or statement has no blocked site, no table
    function, and every nested query, view body and nested statement is admitted.
    `same_tie_breaking` only moves tie-dependent notes from blocking to assumptions.
  * Refinement: a specification term recorded by the summary the gate admits (`RecQ`, `RecS`)
    is clean (`CleanQ`, `CleanS`), so its outcomes are determinate (`query_determinate`,
    `exec_determinate`). Each assumption the gate records maps to a named hypothesis:

      | recorded note                    | hypothesis                                      |
      |----------------------------------|-------------------------------------------------|
      | `Routine` (ROUTINE_ASSUMPTION)   | `Routines`: routine and procedure bodies, and   |
      |                                  | user aggregates, have no source                 |
      | `ViewsPremise` (VIEWS_PREMISE)   | `ViewsClean`: view bodies have no source        |
      | `DefaultsPremise`                | `DefaultsClean`: column defaults have no source |
      | `StableQuery`, `StableStatement` | both executions share one `run` (the clock)     |

    `Catalog` is the external trust point: the kernel's classification of a name agrees with
    the model of BigQuery's built-ins. `catalog_of_faithful` derives it from the specification's
    catalog (`Faithful`), given that the names the kernel lists as built-ins are built-ins and
    that the aggregates read no floating-point values.

  The refinement covers the sources the kernel classifies itself. It does not cover the
  constructs whose verdict comes from the tie analysis (ordered aggregates, windows, `LIMIT`,
  `ARRAY(SELECT ...)`, `FOR ... IN`): the kernel receives that analysis's reports as inputs.
  `RecQ` and `RecS` are the lowering's contract; the lowering itself is trusted (KERNEL.md).
-/
import GateKernel
import BqNondetDeterminacy
import BqNondetCatalog

namespace GateKernelProofs

open GateKernel BqNondet

/-! ## The catalog -/

/-- Every function the specification's catalog calls volatile is blocked as a per-row
    volatile call. -/
theorem volatile_blocked : ∀ f ∈ volatileFunctions, classify f = .PerRow := by decide

/-- Every function with one value per statement is disclosed as stable, never treated as a
    function of its arguments. -/
theorem per_statement_disclosed : ∀ f ∈ perStatementFunctions, classify f = .StablePerQuery := by
  decide

/-- Every approximate aggregate is blocked. -/
theorem approximate_blocked : ∀ f ∈ approximateAggregates, classify f = .Approximate := by
  decide

/-- Every order-dependent aggregate is tie-dependent. -/
theorem ordered_tied : ∀ f ∈ orderedAggregates, classify f = .OrderDependent := by decide

/-- `SAFE.` does not hide a volatile call. -/
theorem safe_volatile : ∀ f ∈ volatileFunctions, classify ("SAFE." ++ f) = .PerRow := by decide

/-! ## Sites -/

/-- A site kind the gate admits without a tie assumption. -/
def Ok (k : Kind) : Prop :=
  k ≠ .PerRow ∧ k ≠ .Approximate ∧ k ≠ .Sample ∧ k ≠ .System ∧ k ≠ .OrderDependent

/-- Every site is of a kind the gate admits. -/
def Clear (sites : List Site) : Prop := ∀ s ∈ sites, Ok (classify_site s).kind

theorem texts_nil {found : List Found} {k : Kind} (h : texts found k = []) :
    ∀ f ∈ found, f.kind ≠ k := by
  intro f hf hk
  simp only [texts, Rust.collect_eq, Rust.iter_eq, Rust.filter_list, Rust.map_list,
    Rust.clone_eq, List.map_eq_nil_iff, List.filter_eq_nil_iff, beq_iff_eq] at h
  exact h f hf hk

theorem has_false {found : List Found} {k : Kind} (h : has found k = false) :
    ∀ f ∈ found, f.kind ≠ k := by
  intro f hf hk
  simp only [has, Rust.any, Rust.iter_eq, List.any_eq_false, beq_iff_eq] at h
  exact h f hf hk

theorem has_true {found : List Found} {k : Kind} {f : Found} (hf : f ∈ found) (hk : f.kind = k) :
    has found k = true := by
  simp only [has, Rust.any, Rust.iter_eq, List.any_eq_true, beq_iff_eq]
  exact ⟨f, hf, hk⟩

theorem when_nil {c : Bool} {n : Note} (h : «when» c n = []) : c = false := by
  cases c <;> simp_all [«when»]

theorem mem_when {c : Bool} {n : Note} (h : c = true) : n ∈ «when» c n := by
  simp [«when», h]

theorem scan_mem {sites : List Site} {s : Site} (h : s ∈ sites) : classify_site s ∈ scan sites := by
  simp only [scan, Rust.collect_eq, Rust.iter_eq, Rust.map_list]
  exact List.mem_map_of_mem h

/-- No hard note and no tie note: every site is admitted. -/
theorem clear_of_nil {sites : List Site} (hh : hard (scan sites) = [])
    (ht : tie_notes (scan sites) = []) : Clear sites := by
  intro s hs
  have hm := scan_mem hs
  simp only [hard, Rust.concat, List.flatten_cons, List.flatten_nil, List.append_nil,
    List.append_eq_nil_iff] at hh
  obtain ⟨hv, ha, hsm, hsy⟩ := hh
  simp only [volatile_notes, approximate_notes, system_notes, Rust.collect_eq, Rust.iter_eq,
    Rust.map_list, List.map_eq_nil_iff] at hv ha hsy
  simp only [tie_notes, Rust.collect_eq, Rust.iter_eq, Rust.map_list, List.map_eq_nil_iff] at ht
  exact ⟨texts_nil hv _ hm, texts_nil ha _ hm, has_false (when_nil hsm) _ hm, texts_nil hsy _ hm,
    texts_nil ht _ hm⟩

/-! ## The query gate -/

/-- An admitted query has only admitted sites. -/
theorem query_clear {q : QueryFacts} (h : (query_gate false q).blocking = []) : Clear q.sites := by
  simp only [query_gate, settle, Bool.false_eq_true, ↓reduceIte, Rust.concat, List.flatten_cons,
    List.flatten_nil, List.append_nil, List.append_eq_nil_iff] at h
  exact clear_of_nil h.1.1 h.2.1

/-- A routine call in a query is disclosed. -/
theorem query_routine {q : QueryFacts} {s : Site} (hs : s ∈ q.sites)
    (hk : (classify_site s).kind = .Routine) :
    Note.Routine ∈ (query_gate false q).assumptions := by
  have ht := has_true (scan_mem hs) hk
  simp [query_gate, settle, Rust.concat, ht, «when»]

/-- `same_tie_breaking` moves tie-dependent notes from blocking to assumptions, and changes
    nothing else. -/
theorem query_same_ties (q : QueryFacts) : ∃ ties,
    (query_gate false q).blocking = (query_gate true q).blocking ++ ties ∧
    (query_gate true q).assumptions =
      (query_gate false q).assumptions ++ ties.map Note.SameTies := by
  refine ⟨_, rfl, ?_⟩
  simp [query_gate, settle, same_ties, Rust.concat]

/-! ## The statement gate -/

theorem joined_nil {vs : List Verdict} (h : (joined vs).blocking = []) :
    ∀ v ∈ vs, v.blocking = [] := by
  simp only [joined, Rust.collect_eq, Rust.iter_eq, Rust.flat_map_eq, Rust.clone_eq,
    List.flatMap_eq_nil_iff] at h
  exact h

theorem joined_mem {vs : List Verdict} {v : Verdict} {n : Note} (hv : v ∈ vs)
    (hn : n ∈ v.assumptions) : n ∈ (joined vs).assumptions := by
  simp only [joined, Rust.collect_eq, Rust.iter_eq, Rust.flat_map_eq, Rust.clone_eq,
    List.mem_flatMap]
  exact ⟨v, hv, hn⟩

theorem views_nil {s : Bool} {vs : List ViewRead} (h : (views_verdict s vs).blocking = []) :
    ∀ v ∈ vs, (view_read s v).blocking = [] := by
  induction vs with
  | nil => intro v hv; cases hv
  | cons v rest ih =>
    simp only [views_verdict, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
      List.flatten_nil, List.append_nil, List.append_eq_nil_iff] at h
    intro w hw
    rcases List.mem_cons.1 hw with rfl | hw
    · exact h.1
    · exact ih h.2 w hw

theorem views_mem {s : Bool} {vs : List ViewRead} {v : ViewRead} {n : Note} (hv : v ∈ vs)
    (hn : n ∈ (view_read s v).assumptions) : n ∈ (views_verdict s vs).assumptions := by
  induction vs with
  | nil => cases hv
  | cons w rest ih =>
    simp only [views_verdict, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
      List.flatten_nil, List.append_nil, List.mem_append]
    rcases List.mem_cons.1 hv with rfl | hv
    · exact Or.inl hn
    · exact Or.inr (ih hv)

theorem runs_nil {s : Bool} {rs : List Gate} (h : (runs_verdict s rs).blocking = []) :
    ∀ r ∈ rs, (gate s r).blocking = [] := by
  induction rs with
  | nil => intro r hr; cases hr
  | cons r rest ih =>
    simp only [runs_verdict, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
      List.flatten_nil, List.append_nil, List.append_eq_nil_iff] at h
    intro w hw
    rcases List.mem_cons.1 hw with rfl | hw
    · exact h.1
    · exact ih h.2 w hw

theorem runs_mem {s : Bool} {rs : List Gate} {r : Gate} {n : Note} (hr : r ∈ rs)
    (hn : n ∈ (gate s r).assumptions) : n ∈ (runs_verdict s rs).assumptions := by
  induction rs with
  | nil => cases hr
  | cons w rest ih =>
    simp only [runs_verdict, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
      List.flatten_nil, List.append_nil, List.mem_append]
    rcases List.mem_cons.1 hr with rfl | hr
    · exact Or.inl hn
    · exact Or.inr (ih hr)

theorem queries_nil {qs : List StatementQuery} (h : (queries_verdict qs false).blocking = []) :
    ∀ q ∈ qs, (query_gate false q.facts).blocking = [] := by
  intro q hq
  have := joined_nil h _ (by
    simp only [Rust.collect_eq, Rust.iter_eq, Rust.map_list]; exact List.mem_map_of_mem hq)
  simp only [statement_query, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
    List.flatten_nil, List.append_nil, List.append_eq_nil_iff] at this
  exact this.1

theorem queries_mem {qs : List StatementQuery} {q : StatementQuery} {n : Note} (hq : q ∈ qs)
    (hn : n ∈ (query_gate false q.facts).assumptions) :
    n ∈ (queries_verdict qs false).assumptions := by
  refine joined_mem (v := statement_query q false) ?_ ?_
  · simp only [Rust.collect_eq, Rust.iter_eq, Rust.map_list]; exact List.mem_map_of_mem hq
  · simp only [statement_query, join, Rust.concat, Rust.clone_eq, List.flatten_cons,
      List.flatten_nil, List.append_nil, List.mem_append]
    exact Or.inl hn

theorem defaults_nil {ds : List DefaultUse} (h : (defaults_verdict ds false).blocking = []) :
    ∀ d ∈ ds, (default_use d false).blocking = [] := by
  intro d hd
  exact joined_nil h _ (by
    simp only [Rust.collect_eq, Rust.iter_eq, Rust.map_list]; exact List.mem_map_of_mem hd)

theorem defaults_mem {ds : List DefaultUse} {d : DefaultUse} {n : Note} (hd : d ∈ ds)
    (hn : n ∈ (default_use d false).assumptions) :
    n ∈ (defaults_verdict ds false).assumptions :=
  joined_mem (by simp only [Rust.collect_eq, Rust.iter_eq, Rust.map_list]
                 exact List.mem_map_of_mem hd) hn

/-- **Statement admission.** An admitted statement is of a kind the gate models, calls no
    table function, has only admitted sites outside its queries, and every query, column
    default, view and nested statement it runs is admitted. -/
theorem gate_admits {g : Gate} (h : (gate false g).blocking = []) :
    kind_blocks g.kind = [] ∧ g.table_functions = [] ∧ Clear g.outside ∧
    (∀ q ∈ g.queries, (query_gate false q.facts).blocking = []) ∧
    (∀ d ∈ g.defaults, (default_use d false).blocking = []) ∧
    (∀ v ∈ g.views, (view_read false v).blocking = []) ∧
    (∀ r ∈ g.runs, (gate false r).blocking = []) := by
  cases g
  simp only [gate, Gate.kind, Gate.outside, Gate.table_functions, Gate.queries, Gate.defaults,
    Gate.views, Gate.runs] at h ⊢
  have hp := joined_nil h
  have ho := hp _ List.mem_cons_self
  simp only [Rust.concat, Rust.collect_eq, Rust.iter_eq, Rust.map_list, Rust.clone_eq,
    Bool.false_eq_true, ↓reduceIte, List.flatten_cons, List.flatten_nil, List.append_nil,
    List.append_eq_nil_iff, List.map_eq_nil_iff] at ho
  exact ⟨ho.1, ho.2.1, clear_of_nil ho.2.2.1 ho.2.2.2, queries_nil (hp _ (by simp)),
    defaults_nil (hp _ (by simp)), views_nil (hp _ (by simp)), runs_nil (hp _ (by simp))⟩

/-- **Statement disclosure.** What a statement's parts assume, the statement assumes; a `CALL`
    and a routine call outside queries record the routine assumption. -/
theorem gate_assumes (g : Gate) :
    (g.kind = .Call → Note.Routine ∈ (gate false g).assumptions) ∧
    (∀ s ∈ g.outside, (classify_site s).kind = .Routine →
      Note.Routine ∈ (gate false g).assumptions) ∧
    (∀ q ∈ g.queries, ∀ n ∈ (query_gate false q.facts).assumptions,
      n ∈ (gate false g).assumptions) ∧
    (∀ d ∈ g.defaults, ∀ n ∈ (default_use d false).assumptions,
      n ∈ (gate false g).assumptions) ∧
    (∀ v ∈ g.views, ∀ n ∈ (view_read false v).assumptions, n ∈ (gate false g).assumptions) ∧
    (∀ r ∈ g.runs, ∀ n ∈ (gate false r).assumptions, n ∈ (gate false g).assumptions) := by
  cases g
  simp only [gate, Gate.kind, Gate.outside, Gate.queries, Gate.defaults, Gate.views, Gate.runs]
  refine ⟨fun hk => joined_mem List.mem_cons_self ?_,
    fun s hs hk => joined_mem List.mem_cons_self ?_,
    fun q hq n hn => joined_mem (by simp) (queries_mem hq hn),
    fun d hd n hn => joined_mem (by simp) (defaults_mem hd hn),
    fun v hv n hn => joined_mem (by simp) (views_mem hv hn),
    fun r hr n hn => joined_mem (by simp) (runs_mem hr hn)⟩
  · simp [Rust.concat, «when», hk]
  · simp [Rust.concat, «when», has_true (scan_mem hs) hk]

/-- An admitted view body is admitted as a statement, and its assumptions are the reading
    statement's. -/
theorem view_body {n : String} {g : Gate} (h : (view_read false (.Body n g)).blocking = []) :
    (gate false g).blocking = [] ∧
    (view_read false (.Body n g)).assumptions = (gate false g).assumptions := by
  simp only [view_read, in_view, Rust.collect_eq, Rust.iter_eq, Rust.map_list,
    List.map_eq_nil_iff] at h ⊢
  exact ⟨h, trivial⟩

theorem view_unrecorded : Note.ViewsPremise ∈ (view_read false .Unrecorded).assumptions := by
  simp [view_read, assumes]

/-- An admitted declared default has only admitted sites; a routine call in it is disclosed. -/
theorem default_declared {dd : DeclaredDefault}
    (h : (default_use (.Declared dd) false).blocking = []) :
    Clear dd.sites ∧ (∀ s ∈ dd.sites, (classify_site s).kind = .Routine →
      Note.Routine ∈ (default_use (.Declared dd) false).assumptions) := by
  simp only [default_use, judge_default, Bool.false_eq_true, ↓reduceIte, Rust.concat,
    List.flatten_cons, List.flatten_nil, List.append_nil, List.append_eq_nil_iff, in_default,
    Rust.collect_eq, Rust.iter_eq, Rust.map_list, List.map_eq_nil_iff] at h
  refine ⟨clear_of_nil h.1.2 h.2, fun s hs hk => ?_⟩
  simp [default_use, judge_default, Rust.concat, «when», has_true (scan_mem hs) hk]

theorem default_undeclared :
    Note.DefaultsPremise ∈ (default_use .Undeclared false).assumptions := by
  simp [default_use, assumes]

/-! ## Refinement against the specification -/

section Refinement
variable {V : Type}

/-- The catalog trust point: the kernel's classification of a name agrees with the model of
    BigQuery's built-ins on every class the kernel admits. -/
structure Catalog (B : Builtins V) : Prop where
  deterministic : ∀ f, classify f = .Deterministic → B.fnClass f = .deterministic
  stable : ∀ f, classify f = .StablePerQuery →
    B.fnClass f = .deterministic ∨ B.fnClass f = .perStatement
  routine : ∀ f, classify f = .Routine → B.fnClass f ≠ .volatile
  bag : ∀ f vs, classify f = .Deterministic ∨ classify f = .StablePerQuery →
    B.aggClass f vs = .bag

/-- The specification's catalog (`Faithful`) meets the kernel's, given that the names the
    kernel treats as built-in functions are BigQuery built-ins and that aggregates read no
    floating-point values. The last premise is the floating-point gap: `SUM` and `AVG` over
    `FLOAT64` depend on the order of summation, and the gate admits them as exact. -/
theorem catalog_of_faithful {B : Builtins V} {builtin : String → Bool} {isFloat : V → Bool}
    (hB : Faithful B builtin isFloat)
    (builtins : ∀ f, classify f = .Deterministic ∨ classify f = .StablePerQuery →
      builtin f = true)
    (exact : ∀ v, isFloat v = false) : Catalog B := by
  obtain ⟨hf, ha, -⟩ := hB
  have notVolatile : ∀ f, classify f ≠ .PerRow → f ∉ volatileFunctions :=
    fun f h hm => h (volatile_blocked f hm)
  have notStable : ∀ f, classify f ≠ .StablePerQuery → f ∉ perStatementFunctions :=
    fun f h hm => h (per_statement_disclosed f hm)
  refine ⟨fun f h => ?_, fun f h => ?_, fun f h => ?_, fun f vs h => ?_⟩
  · rw [hf, catalogFn, if_neg (notVolatile f (by rw [h]; decide)),
      if_neg (notStable f (by rw [h]; decide)), if_pos (builtins f (Or.inl h))]
  · rw [hf, catalogFn, if_neg (notVolatile f (by rw [h]; decide))]
    by_cases hm : f ∈ perStatementFunctions
    · exact Or.inr (if_pos hm)
    · exact Or.inl (by rw [if_neg hm, if_pos (builtins f (Or.inr h))])
  · rw [hf, catalogFn, if_neg (notVolatile f (by rw [h]; decide))]
    split
    · exact (by decide)
    · split <;> exact (by decide)
  · have na : f ∉ approximateAggregates := fun hm => by
      have := approximate_blocked f hm; rcases h with h | h <;> rw [h] at this <;> cases this
    have no : f ∉ orderedAggregates := fun hm => by
      have := ordered_tied f hm; rcases h with h | h <;> rw [h] at this <;> cases this
    have nf : ¬ (f ∈ floatAggregates ∧ vs.any isFloat = true) := fun ⟨_, hx⟩ => by
      simp [exact] at hx
    rw [ha, catalogAgg, if_neg na, if_neg no, if_neg nf]

/-- What the routine assumption (`ROUTINE_ASSUMPTION`) asserts about databases with the
    definitions `d`: routine and procedure bodies have no source, and a user-defined
    aggregate reads its inputs as a multiset. -/
structure Routines [DecidableEq V] (B : Builtins V) (d : Defs V) (run : Run V) : Prop where
  functions : ∀ st : State V, st.defs = d → ∀ f body, d.functions f = some body →
    CleanE B st run body
  procedures : ∀ env (st : State V), st.defs = d → ∀ p body, d.procedures p = some body →
    CleanS B run env st body
  aggregates : ∀ f vs, classify f = .Routine → B.aggClass f vs = .bag

/-- What `VIEWS_PREMISE` asserts: the views of `d` have bodies with no source. -/
def ViewsClean [DecidableEq V] (B : Builtins V) (d : Defs V) (run : Run V) : Prop :=
  ∀ st : State V, st.defs = d → ∀ n q, st.tables n = none → d.views n = some q →
    CleanQ B st run q

/-- What `DEFAULTS_PREMISE` asserts: the column defaults of `d` have no source. -/
def DefaultsClean [DecidableEq V] (B : Builtins V) (d : Defs V) (run : Run V) : Prop :=
  ∀ st : State V, st.defs = d → ∀ t e, d.defaults t = some e → CleanE B st run e

/-- A relation `n` read in `st` is a table, or a view whose body has no source. -/
def ViewClean [DecidableEq V] (B : Builtins V) (st : State V) (run : Run V) (n : String) : Prop :=
  ∀ q, st.tables n = none → st.defs.views n = some q → CleanQ B st run q

mutual
/-- The lowering's contract for an expression inside a query: every call (with no window and
    no deciding `ORDER BY`) and every system variable is among the query's sites. -/
inductive RecE (sites : List Site) (views : String → Prop) : Expr V → Prop
  | lit {v : V} : RecE sites views (.lit v)
  | col {i : Nat} : RecE sites views (.col i)
  | var {i : Nat} : RecE sites views (.var i)
  | call {f : String} {args : List (Expr V)} {t : String} :
      Site.Call ⟨f, t, .Plain, false⟩ ∈ sites → RecArgs sites views args →
      RecE sites views (.call f args)
  | sys {n t : String} : Site.System t ∈ sites → RecE sites views (.sys n)
  | sub {q : Query V} : RecQ sites views q → RecE sites views (.sub q)
  | mem {e : Expr V} {q : Query V} : RecE sites views e → RecQ sites views q →
      RecE sites views (.mem e q)

inductive RecArgs (sites : List Site) (views : String → Prop) : List (Expr V) → Prop
  | nil : RecArgs sites views []
  | cons {e : Expr V} {es : List (Expr V)} : RecE sites views e → RecArgs sites views es →
      RecArgs sites views (e :: es)

/-- The lowering's contract for a query: its calls, aggregates and samples are among its
    sites, and each relation it reads is recorded as `views` says. -/
inductive RecQ (sites : List Site) (views : String → Prop) : Query V → Prop
  | rel {n : String} : views n → RecQ sites views (.rel n)
  | select {src : Query V} {cond : Expr V} {items : List (Expr V)} : RecQ sites views src →
      RecE sites views cond → RecArgs sites views items → RecQ sites views (.select src cond items)
  | sample {src : Query V} : Site.Sample ∈ sites → RecQ sites views (.sample src)
  | agg {src : Query V} {f : String} {arg : Nat} {order : List Nat} {t : String} :
      RecQ sites views src → Site.Call ⟨f, t, .Plain, false⟩ ∈ sites →
      RecQ sites views (.agg src f arg order)
  | orderBy {src : Query V} {keys : List Nat} : RecQ sites views src →
      RecQ sites views (.orderBy src keys)
  | unionAll {a b : Query V} : RecQ sites views a → RecQ sites views b →
      RecQ sites views (.unionAll a b)
end

theorem call_kind_plain (f t : String) :
    call_kind ⟨f, t, .Plain, false⟩ = match classify f with
      | .PerRow => .PerRow | .StablePerQuery => .Stable | .OrderDependent => .OrderDependent
      | .Approximate => .Approximate | .Routine => .Routine | .Deterministic => .Clear := by
  simp only [call_kind]
  cases classify f <;> rfl

theorem site_call (c : Call) : (classify_site (.Call c)).kind = call_kind c := by
  simp only [classify_site]
  split <;> rfl

/-- An admitted call is deterministic, stable or a routine call. -/
theorem admitted_call {sites : List Site} {f t : String} (hc : Clear sites)
    (hs : Site.Call ⟨f, t, .Plain, false⟩ ∈ sites) :
    classify f = .Deterministic ∨ classify f = .StablePerQuery ∨
      (classify f = .Routine ∧ (classify_site (.Call ⟨f, t, .Plain, false⟩)).kind = .Routine) := by
  have ok := hc _ hs
  rw [site_call, call_kind_plain] at ok ⊢
  unfold Ok at ok
  cases h : classify f <;> simp_all

variable {B : Builtins V} {st : State V} {run : Run V}

theorem admitted_bag [DecidableEq V] {sites : List Site} {f t : String} (cat : Catalog B) (hc : Clear sites)
    (hs : Site.Call ⟨f, t, .Plain, false⟩ ∈ sites)
    (hr : (∃ s ∈ sites, (classify_site s).kind = .Routine) → Routines B st.defs run)
    (vs : List V) : B.aggClass f vs = .bag := by
  rcases admitted_call hc hs with h | h | ⟨h, hk⟩
  · exact cat.bag f vs (Or.inl h)
  · exact cat.bag f vs (Or.inr h)
  · exact (hr ⟨_, hs, hk⟩).aggregates f vs h

mutual
theorem cleanE [DecidableEq V] {sites : List Site} {views : String → Prop} {e : Expr V} (cat : Catalog B)
    (hc : Clear sites)
    (hr : (∃ s ∈ sites, (classify_site s).kind = .Routine) → Routines B st.defs run)
    (hv : ∀ n, views n → ViewClean B st run n) (h : RecE sites views e) : CleanE B st run e :=
  match h with
  | .lit => .lit
  | .col => .col
  | .var => .var
  | .call (f := f) hs ha => by
    have hargs := cleanArgs cat hc hr hv ha
    rcases admitted_call hc hs with h | h | ⟨h, hk⟩
    · exact .deterministic (cat.deterministic f h) hargs
    · rcases cat.stable f h with h' | h'
      · exact .deterministic h' hargs
      · exact .perStatement h' hargs
    · have R := hr ⟨_, hs, hk⟩
      cases hf : B.fnClass f with
      | deterministic => exact .deterministic hf hargs
      | perStatement => exact .perStatement hf hargs
      | volatile => exact absurd hf (cat.routine f h)
      | routine => exact .routine hf hargs (fun body hb => R.functions st rfl f body hb)
  | .sys hs => absurd rfl (hc _ hs).2.2.2.1
  | .sub hq => .sub (cleanQ cat hc hr hv hq)
  | .mem he hq => .mem (cleanE cat hc hr hv he) (cleanQ cat hc hr hv hq)
termination_by structural h

theorem cleanArgs [DecidableEq V] {sites : List Site} {views : String → Prop} {es : List (Expr V)}
    (cat : Catalog B) (hc : Clear sites)
    (hr : (∃ s ∈ sites, (classify_site s).kind = .Routine) → Routines B st.defs run)
    (hv : ∀ n, views n → ViewClean B st run n) (h : RecArgs sites views es) :
    CleanArgs B st run es :=
  match h with
  | .nil => .nil
  | .cons he hs => .cons (cleanE cat hc hr hv he) (cleanArgs cat hc hr hv hs)
termination_by structural h

theorem cleanQ [DecidableEq V] {sites : List Site} {views : String → Prop} {q : Query V} (cat : Catalog B)
    (hc : Clear sites)
    (hr : (∃ s ∈ sites, (classify_site s).kind = .Routine) → Routines B st.defs run)
    (hv : ∀ n, views n → ViewClean B st run n) (h : RecQ sites views q) : CleanQ B st run q :=
  match h with
  | .rel hn => .rel (hv _ hn)
  | .select hs hcond hitems =>
    .select (cleanQ cat hc hr hv hs) (cleanE cat hc hr hv hcond) (cleanArgs cat hc hr hv hitems)
  | .sample hs => absurd rfl (hc _ hs).2.2.1
  | .agg hsrc hs => .aggBag (cleanQ cat hc hr hv hsrc)
      (fun _ _ vs _ _ => admitted_bag cat hc hs hr vs)
  | .orderBy hs => .orderBy (cleanQ cat hc hr hv hs)
  | .unionAll ha hb => .unionAll (cleanQ cat hc hr hv ha) (cleanQ cat hc hr hv hb)
termination_by structural h
end

/-- **Query gate refinement (VP-03.O1, VP-01.O2).** A query the lowering records in `facts`,
    which the gate admits without `same_tie_breaking`, has no source of nondeterminism when
    the routine assumption holds if the gate records it. The query gate does not read view
    bodies: `unread` is the views gap of the query paths (no assumption records it). -/
theorem query_gate_sound [DecidableEq V] {facts : QueryFacts} {q : Query V}
    (adm : (query_gate false facts).blocking = []) (cat : Catalog B)
    (routines : Note.Routine ∈ (query_gate false facts).assumptions → Routines B st.defs run)
    (unread : ∀ n, ViewClean B st run n) (rec : RecQ facts.sites (fun _ => True) q) :
    CleanQ B st run q :=
  cleanQ cat (query_clear adm)
    (fun ⟨_, hs, hk⟩ => routines (query_routine hs hk)) (fun n _ => unread n) rec

/-- The outcomes of an admitted query are one bag of rows. -/
theorem query_gate_determinate [DecidableEq V] {facts : QueryFacts} {q : Query V} {env : List V}
    {x y : List (Row V)} (adm : (query_gate false facts).blocking = []) (cat : Catalog B)
    (routines : Note.Routine ∈ (query_gate false facts).assumptions → Routines B st.defs run)
    (unread : ∀ n, ViewClean B st run n) (rec : RecQ facts.sites (fun _ => True) q)
    (h₁ : EvalQ B st run env q x) (h₂ : EvalQ B st run env q y) : x.Perm y :=
  query_determinate (query_gate_sound adm cat routines unread rec) h₁ h₂

/-! ### Statements -/

/-- What the recorded assumptions assert, each when the gate records it. -/
structure Guards [DecidableEq V] (B : Builtins V) (d : Defs V) (run : Run V) (A : List Note) :
    Prop where
  routines : Note.Routine ∈ A → Routines B d run
  views : Note.ViewsPremise ∈ A → ViewsClean B d run
  defaults : Note.DefaultsPremise ∈ A → DefaultsClean B d run

theorem Guards.sub [DecidableEq V] {B : Builtins V} {d : Defs V} {run : Run V}
    {A A' : List Note} (h : Guards B d run A) (hs : ∀ n ∈ A', n ∈ A) : Guards B d run A' :=
  ⟨fun hn => h.routines (hs _ hn), fun hn => h.views (hs _ hn), fun hn => h.defaults (hs _ hn)⟩

/-- How the relations a view body reads are recorded: unrecorded relations, or relations that
    are not views. -/
def BodyViews (g : Gate) (d : Defs V) (m : String) : Prop :=
  ViewRead.Unrecorded ∈ g.views ∨ d.views m = none

/-- How the summary `g` records a relation `n` a statement reads: the schema does not record
    it (`VIEWS_PREMISE`), it is not a view, or it is a view whose body the summary holds. -/
def SViews (g : Gate) (d : Defs V) (n : String) : Prop :=
  ViewRead.Unrecorded ∈ g.views ∨ d.views n = none ∨
  ∃ g', ViewRead.Body n g' ∈ g.views ∧ ∀ q, d.views n = some q →
    ∃ sq ∈ g'.queries, RecQ sq.facts.sites (BodyViews g' d) q

mutual
/-- The lowering's contract for an expression outside a statement's queries. -/
inductive RecT (g : Gate) (d : Defs V) : Expr V → Prop
  | lit {v : V} : RecT g d (.lit v)
  | col {i : Nat} : RecT g d (.col i)
  | var {i : Nat} : RecT g d (.var i)
  | call {f : String} {args : List (Expr V)} {t : String} :
      Site.Call ⟨f, t, .Plain, false⟩ ∈ g.outside → RecTs g d args → RecT g d (.call f args)
  | sys {n t : String} : Site.System t ∈ g.outside → RecT g d (.sys n)
  | sub {q : Query V} : (∃ sq ∈ g.queries, RecQ sq.facts.sites (SViews g d) q) →
      RecT g d (.sub q)
  | mem {e : Expr V} {q : Query V} : RecT g d e →
      (∃ sq ∈ g.queries, RecQ sq.facts.sites (SViews g d) q) → RecT g d (.mem e q)

inductive RecTs (g : Gate) (d : Defs V) : List (Expr V) → Prop
  | nil : RecTs g d []
  | cons {e : Expr V} {es : List (Expr V)} : RecT g d e → RecTs g d es → RecTs g d (e :: es)
end

/-- How the summary records the `DEFAULT` of table `t`: the schema does not record it
    (`DEFAULTS_PREMISE`), or it declares an expression whose sites the summary holds. -/
def DefaultRec (g : Gate) (d : Defs V) (t : String) : Prop :=
  DefaultUse.Undeclared ∈ g.defaults ∨
  ∃ dd, DefaultUse.Declared dd ∈ g.defaults ∧
    ∀ e, d.defaults t = some e → RecE dd.sites (fun _ => False) e

/-- The lowering's contract for a statement over databases with the definitions `d`. A block
    `a; b` is recorded by nested statements of the summary. -/
inductive RecS (d : Defs V) : Gate → Stmt V → Prop
  | insert {g : Gate} {t : String} {src : Query V} {dflt : Bool} :
      (∃ sq ∈ g.queries, RecQ sq.facts.sites (SViews g d) src) →
      (dflt = true → DefaultRec g d t) → RecS d g (.insert t src dflt)
  | update {g : Gate} {t : String} {cond : Expr V} {i : Nat} {e : Expr V} :
      RecT g d cond → RecT g d e → RecS d g (.update t cond i e)
  | delete {g : Gate} {t : String} {cond : Expr V} : RecT g d cond → RecS d g (.delete t cond)
  | seq {g ga gb : Gate} {a b : Stmt V} : ga ∈ g.runs → gb ∈ g.runs → RecS d ga a →
      RecS d gb b → RecS d g (.seq a b)
  | call {g : Gate} {p : String} : g.kind = .Call → RecS d g (.call p)
  | skip {g : Gate} : RecS d g .skip

mutual
/-- Statements change rows, never definitions. -/
theorem exec_defs [DecidableEq V] {B : Builtins V} {run : Run V} {env : List V}
    {st st' : State V} {s : Stmt V} (h : Exec B run env st s st') : st'.defs = st.defs :=
  match h with
  | .insert .. => rfl
  | .update .. => rfl
  | .delete .. => rfl
  | .seq a b => (exec_defs b).trans (exec_defs a)
  | .forIn _ l => loop_defs l
  | .call _ x => exec_defs x
  | .skip => rfl
termination_by structural h

theorem loop_defs [DecidableEq V] {B : Builtins V} {run : Run V} {env : List V}
    {body : Stmt V} {st st' : State V} {rows : List (Row V)}
    (h : Loop B run env body st rows st') : st'.defs = st.defs :=
  match h with
  | .nil => rfl
  | .cons x l => (loop_defs l).trans (exec_defs x)
termination_by structural h
end

section Statements
variable [DecidableEq V] {d : Defs V}

/-- A relation recorded by an admitted summary is a table or a view with no source. -/
theorem sviews_clean {g : Gate} {n : String} (cat : Catalog B) (adm : (gate false g).blocking = [])
    (guards : Guards B d run (gate false g).assumptions) (hst : st.defs = d)
    (h : SViews g d n) : ViewClean B st run n := by
  have As := gate_assumes g
  rcases h with hu | hn | ⟨g', hb, hq⟩
  · exact fun q ht hv => guards.views (As.2.2.2.2.1 _ hu _ view_unrecorded) st hst n q ht
      (hst ▸ hv)
  · intro q _ hv; rw [hst, hn] at hv; cases hv
  · intro q ht hv
    obtain ⟨hadm, hass⟩ := view_body ((gate_admits adm).2.2.2.2.2.1 _ hb)
    have sub : ∀ m ∈ (gate false g').assumptions, m ∈ (gate false g).assumptions :=
      fun m hm => As.2.2.2.2.1 _ hb m (hass ▸ hm)
    have guards' := guards.sub sub
    obtain ⟨sq, hsq, hrq⟩ := hq q (hst ▸ hv)
    have As' := gate_assumes g'
    exact cleanQ (st := st) cat (query_clear ((gate_admits hadm).2.2.2.1 sq hsq))
      (fun ⟨_, hs, hk⟩ => hst ▸ guards'.routines (As'.2.2.1 sq hsq _ (query_routine hs hk)))
      (fun m hm => by
        rcases hm with hu | hn
        · exact fun q' ht' hv' => guards'.views (As'.2.2.2.2.1 _ hu _ view_unrecorded) st hst
            m q' ht' (hst ▸ hv')
        · intro q' _ hv'; rw [hst, hn] at hv'; cases hv')
      hrq

/-- A query of an admitted statement, recorded by its summary, has no source. -/
theorem statement_query_clean {g : Gate} {q : Query V} (cat : Catalog B)
    (adm : (gate false g).blocking = []) (guards : Guards B d run (gate false g).assumptions)
    (hst : st.defs = d) (h : ∃ sq ∈ g.queries, RecQ sq.facts.sites (SViews g d) q) :
    CleanQ B st run q := by
  obtain ⟨sq, hsq, hrq⟩ := h
  exact cleanQ cat (query_clear ((gate_admits adm).2.2.2.1 sq hsq))
    (fun ⟨_, hs, hk⟩ => hst ▸ guards.routines ((gate_assumes g).2.2.1 sq hsq _
      (query_routine hs hk)))
    (fun n hn => sviews_clean cat adm guards hst hn) hrq

mutual
theorem cleanT {g : Gate} {e : Expr V} (cat : Catalog B) (adm : (gate false g).blocking = [])
    (guards : Guards B d run (gate false g).assumptions) (hst : st.defs = d)
    (h : RecT g d e) : CleanE B st run e :=
  match h with
  | .lit => .lit
  | .col => .col
  | .var => .var
  | .call (f := f) hs ha => by
    have hargs := cleanTs cat adm guards hst ha
    have hc := (gate_admits adm).2.2.1
    rcases admitted_call hc hs with h | h | ⟨h, hk⟩
    · exact .deterministic (cat.deterministic f h) hargs
    · rcases cat.stable f h with h' | h'
      · exact .deterministic h' hargs
      · exact .perStatement h' hargs
    · have R := guards.routines ((gate_assumes g).2.1 _ hs hk)
      cases hf : B.fnClass f with
      | deterministic => exact .deterministic hf hargs
      | perStatement => exact .perStatement hf hargs
      | volatile => exact absurd hf (cat.routine f h)
      | routine => exact .routine hf hargs (fun body hb => R.functions st hst f body (hst ▸ hb))
  | .sys hs => absurd rfl ((gate_admits adm).2.2.1 _ hs).2.2.2.1
  | .sub hq => .sub (statement_query_clean cat adm guards hst hq)
  | .mem he hq => .mem (cleanT cat adm guards hst he) (statement_query_clean cat adm guards hst hq)
termination_by structural h

theorem cleanTs {g : Gate} {es : List (Expr V)} (cat : Catalog B)
    (adm : (gate false g).blocking = []) (guards : Guards B d run (gate false g).assumptions)
    (hst : st.defs = d) (h : RecTs g d es) : CleanArgs B st run es :=
  match h with
  | .nil => .nil
  | .cons he hs => .cons (cleanT cat adm guards hst he) (cleanTs cat adm guards hst hs)
termination_by structural h
end

/-- The `DEFAULT` an admitted insert writes has no source. -/
theorem default_clean {g : Gate} {t : String} (cat : Catalog B)
    (adm : (gate false g).blocking = []) (guards : Guards B d run (gate false g).assumptions)
    (hst : st.defs = d) (h : DefaultRec g d t) :
    ∀ e, st.defs.defaults t = some e → CleanE B st run e := by
  intro e he
  rw [hst] at he
  have As := gate_assumes g
  rcases h with hu | ⟨dd, hdd, hr⟩
  · exact guards.defaults (As.2.2.2.1 _ hu _ default_undeclared) st hst t e he
  · obtain ⟨hc, hroutine⟩ := default_declared ((gate_admits adm).2.2.2.2.1 _ hdd)
    exact cleanE cat hc
      (fun ⟨_, hs, hk⟩ => hst ▸ guards.routines (As.2.2.2.1 _ hdd _ (hroutine _ hs hk)))
      (fun _ hn => hn.elim) (hr e he)

/-- **Statement gate refinement (VP-06.O1).** A statement the lowering records in the summary
    `g`, which the gate admits without `same_tie_breaking`, has no source of nondeterminism in
    any database with the definitions `d`, when each assumption the gate records holds. -/
theorem gate_sound {g : Gate} {s : Stmt V} (cat : Catalog B) (rec : RecS d g s)
    (adm : (gate false g).blocking = []) (guards : Guards B d run (gate false g).assumptions) :
    ∀ env (st : State V), st.defs = d → CleanS B run env st s := by
  induction rec with
  | insert hq hd =>
    intro env st hst
    exact .insert (statement_query_clean cat adm guards hst hq)
      (fun h => default_clean cat adm guards hst (hd h))
  | update hc he =>
    intro env st hst
    exact .update (cleanT cat adm guards hst hc) (cleanT cat adm guards hst he)
  | delete hc =>
    intro env st hst
    exact .delete (cleanT cat adm guards hst hc)
  | @seq g ga gb a b ha hb _ _ iha ihb =>
    intro env st hst
    have A := (gate_admits adm).2.2.2.2.2.2
    have As := (gate_assumes g).2.2.2.2.2
    exact .seq (iha (A ga ha) (guards.sub (As ga ha)) env st hst)
      (fun st₁ hx => ihb (A gb hb) (guards.sub (As gb hb)) env st₁ ((exec_defs hx).trans hst))
  | @call g p hk =>
    intro env st hst
    exact .call (fun body hb => (guards.routines ((gate_assumes g).1 hk)).procedures env st hst p
      body (hst ▸ hb))
  | skip => intro env st _; exact .skip

/-- **Statement determinacy.** An admitted statement, run twice in one statement run from
    databases that agree up to the order of stored rows, ends in databases that agree up to
    the order of stored rows. -/
theorem gate_determinate {g : Gate} {s : Stmt V} {env : List V} {st₁ st₂ o₁ o₂ : State V}
    (cat : Catalog B) (rec : RecS d g s) (adm : (gate false g).blocking = [])
    (guards : Guards B d run (gate false g).assumptions) (hst : st₁.defs = d)
    (hs : Same st₁ st₂) (h₁ : Exec B run env st₁ s o₁) (h₂ : Exec B run env st₂ s o₂) :
    Same o₁ o₂ :=
  exec_determinate hs (gate_sound cat rec adm guards env st₁ hst) h₁ h₂

end Statements

end Refinement

/-! ## Controls

The refinement's premises are satisfiable by statements the gate admits, and the gate refuses
the sources the theorems say it refuses. -/

/-- The summary of `DELETE FROM t WHERE UPPER(c) = ...`: one plain call outside any query. -/
def upperDelete : Gate := .mk .Other [.Call ⟨"UPPER", "UPPER(c)", .Plain, false⟩] [] [] [] [] [] []

/-- The same summary with `RAND()` in place of `UPPER(c)`. -/
def randDelete : Gate := .mk .Other [.Call ⟨"RAND", "RAND()", .Plain, false⟩] [] [] [] [] [] []

theorem upper_admitted : (gate false upperDelete).blocking = [] ∧
    (gate false upperDelete).assumptions = [] := by decide

theorem rand_blocked : (gate false randDelete).blocking ≠ [] := by decide

theorem rand_blocked_with_ties : (gate true randDelete).blocking ≠ [] := by decide

/-- `gate_sound` applies to an admitted statement, with no recorded assumption to discharge. -/
example {V : Type} [DecidableEq V] {B : Builtins V} {d : Defs V} {run : Run V} (cat : Catalog B)
    (env : List V) (st : State V) (hst : st.defs = d) :
    CleanS B run env st (.delete "t" (.call "UPPER" [.col 0])) :=
  gate_sound cat (.delete (.call (t := "UPPER(c)") (by simp [upperDelete, Gate.outside])
      (.cons .col .nil)))
    upper_admitted.1 ⟨fun h => by simp [upper_admitted.2] at h,
      fun h => by simp [upper_admitted.2] at h, fun h => by simp [upper_admitted.2] at h⟩
    env st hst

end GateKernelProofs

#print axioms GateKernelProofs.volatile_blocked
#print axioms GateKernelProofs.query_clear
#print axioms GateKernelProofs.query_same_ties
#print axioms GateKernelProofs.gate_admits
#print axioms GateKernelProofs.gate_assumes
#print axioms GateKernelProofs.catalog_of_faithful
#print axioms GateKernelProofs.query_gate_sound
#print axioms GateKernelProofs.query_gate_determinate
#print axioms GateKernelProofs.gate_sound
#print axioms GateKernelProofs.gate_determinate
#print axioms GateKernelProofs.per_statement_disclosed
#print axioms GateKernelProofs.approximate_blocked
#print axioms GateKernelProofs.ordered_tied
#print axioms GateKernelProofs.safe_volatile
#print axioms GateKernelProofs.clear_of_nil
#print axioms GateKernelProofs.query_routine
#print axioms GateKernelProofs.view_body
#print axioms GateKernelProofs.view_unrecorded
#print axioms GateKernelProofs.default_undeclared
#print axioms GateKernelProofs.upper_admitted
#print axioms GateKernelProofs.rand_blocked
#print axioms GateKernelProofs.rand_blocked_with_ties
