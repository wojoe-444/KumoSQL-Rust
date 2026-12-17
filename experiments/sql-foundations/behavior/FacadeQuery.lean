import RewriteEvidence

/- The query facade in crates/kumosql/src/query.rs.

   `Kumo::query` parses and traces one query against the context it was
   created with; each analysis of a `Query` is computed on first use and
   cached (`OnceLock`); `Kumo::analyze` is `query(text)?.report()`. The model
   keeps the engines abstract (`Engine`): section splitting, masking,
   tokenization, relation detection, parsing, formatting, restoration and
   the rewrite pipeline are inputs. It establishes how the facade combines
   them: which text and context each analysis sees, that caching never
   changes a result, how `format` keeps SQLX blocks and restores the single
   SQL body, and that `optimize` publishes a changed query only when the
   pipeline's verification admits it. The status of that verification is
   `RewriteEvidence.Status`, so `RewriteEvidence.changed` applies to it. -/
namespace FacadeQuery

/-- Source text as characters. -/
abbrev Text := List Char

inductive QueryError where
  | invalidQuery | invalidSchema | timedOut | unsupportedSqlx
  deriving DecidableEq

inductive Part where
  | block (text : Text)
  | sql (text : Text)
  deriving DecidableEq

def Part.text : Part → Text
  | .block t => t
  | .sql t => t

/-- What `mask_sqlx` returns: the masked text and each interpolation as written. -/
structure Masked where
  masked : Text
  originals : List Text

/-- A pipeline result (`PipelineResult`) with the parts the facade reads. -/
structure Pipeline where
  sql : Text
  rulesOk : Bool
  status : RewriteEvidence.Status
  permitted : Bool

structure Engine (Ctx Trace A : Type) where
  looksSqlx : Text → Bool
  split : Text → Option (List Part)
  mask : Text → Option Masked
  blank : Text → Bool
  relation : Text → Bool
  parses : Text → Bool
  formatSql : Text → Option Text
  restore : Masked → Text → Option Text
  preserve : Text → Text → Text
  trace : Ctx → Text → Except QueryError Trace
  analyses : Ctx → Trace → A
  rewrite : Text → Option Pipeline

variable {Ctx Trace A : Type} (e : Engine Ctx Trace A)

/-! ### Interpolations -/

/-- `interpolations`: one entry per masked interpolation of each SQL part, in
    source order, with the text as written and whether it names a relation. -/
def interpolations (text : Text) : Except QueryError (List (Text × Bool)) :=
  if !e.looksSqlx text then .ok []
  else match e.split text with
    | none => .error .invalidQuery
    | some parts =>
      parts.foldlM (init := []) fun acc p =>
        match p with
        | .block _ => .ok acc
        | .sql t => match e.mask t with
          | none => .error .invalidQuery
          | some m => .ok (acc ++ m.originals.map fun o => (o, e.relation o))

/-! ### The cached query -/

/-- A query value: the creating context, the text, the trace and the caches. -/
structure Query where
  ctx : Ctx
  text : Text
  trace : Trace
  interps : List (Text × Bool)
  cache : Option A

def query (ctx : Ctx) (text : Text) : Except QueryError (Query (Ctx := Ctx) (Trace := Trace) (A := A)) :=
  match interpolations e text with
  | .error err => .error err
  | .ok interps => match e.trace ctx text with
    | .error err => .error err
    | .ok tr => .ok ⟨ctx, text, tr, interps, none⟩

/-- `OnceLock::get_or_init`: the cached value if present, else compute and store. -/
def getOrInit (q : Query (Ctx := Ctx) (Trace := Trace) (A := A)) : A × Query (Ctx := Ctx) (Trace := Trace) (A := A) :=
  match q.cache with
  | some a => (a, q)
  | none => let a := e.analyses q.ctx q.trace; (a, { q with cache := some a })

/-- A cache only ever holds the value computed from the query's own context
    and trace. -/
def Coherent (q : Query (Ctx := Ctx) (Trace := Trace) (A := A)) : Prop :=
  ∀ a, q.cache = some a → a = e.analyses q.ctx q.trace

theorem query_coherent {ctx : Ctx} {text : Text} {q} (h : query e ctx text = .ok q) :
    Coherent e q ∧ q.ctx = ctx ∧ q.text = text := by
  unfold query at h
  split at h
  · cases h
  · split at h
    · cases h
    · cases h
      exact ⟨fun a c => (by cases c), rfl, rfl⟩

/-- Every read through the cache returns the analysis of the query's own
    context and trace, and leaves the cache coherent: caching never changes a
    result, and a query never sees another query's cache. -/
theorem cached_eq (q : Query (Ctx := Ctx) (Trace := Trace) (A := A)) (coh : Coherent e q) :
    (getOrInit e q).1 = e.analyses q.ctx q.trace ∧ Coherent e (getOrInit e q).2 ∧
      (getOrInit e q).2.ctx = q.ctx ∧ (getOrInit e q).2.text = q.text := by
  unfold getOrInit
  cases h : q.cache with
  | some a => exact ⟨coh a h, by simpa [h] using coh, rfl, rfl⟩
  | none => exact ⟨rfl, fun a c => (by cases c; rfl), rfl, rfl⟩

/-- Reading twice gives the same value as reading once. -/
theorem cached_twice (q : Query (Ctx := Ctx) (Trace := Trace) (A := A)) (coh : Coherent e q) :
    (getOrInit e (getOrInit e q).2).1 = (getOrInit e q).1 := by
  obtain ⟨one, coh', c, _⟩ := cached_eq e q coh
  obtain ⟨two, _, c', _⟩ := cached_eq e _ coh'
  rw [two, one]
  unfold getOrInit
  cases h : q.cache <;> simp

/-- `Kumo::analyze`: the report of the query built from this text and context.
    Every analysis in it depends only on the context the `Kumo` held and the
    text: replacing the schema later or analyzing other text cannot change it. -/
def analyze (ctx : Ctx) (text : Text) : Except QueryError (A × List (Text × Bool)) :=
  (query e ctx text).map fun q => ((getOrInit e q).1, q.interps)

theorem analyze_scope (ctx : Ctx) (text : Text) (a : A) (is : List (Text × Bool))
    (h : analyze e ctx text = .ok (a, is)) :
    ∃ tr, e.trace ctx text = .ok tr ∧ a = e.analyses ctx tr ∧
      interpolations e text = .ok is := by
  unfold analyze query at h
  cases hi : interpolations e text with
  | error err => simp [hi, Except.map] at h
  | ok interps =>
    cases ht : e.trace ctx text with
    | error err => simp [hi, ht, Except.map] at h
    | ok tr =>
      simp only [hi, ht, Except.map, Except.ok.injEq, Prod.mk.injEq] at h
      obtain ⟨ha, hs⟩ := h
      refine ⟨tr, rfl, ?_, hs ▸ rfl⟩
      rw [← ha]
      rfl

/-! ### Formatting -/

/-- The loop state of `format`: output so far and whether a body was found. -/
def formatStep (acc : Text × Bool) : Part → Except QueryError (Text × Bool)
  | .block t => .ok (acc.1 ++ t, acc.2)
  | .sql t =>
    match e.mask t with
    | none => .error .invalidQuery
    | some m =>
      if e.blank m.masked then .ok (acc.1 ++ t, acc.2)
      else if acc.2 then .error .invalidQuery
      else if m.originals.any (fun o => !e.relation o) then .error .unsupportedSqlx
      else if !e.parses m.masked then .error .invalidQuery
      else match e.formatSql m.masked with
        | none => .error .invalidQuery
        | some f => match e.restore m f with
          | none => .error .invalidQuery
          | some r => .ok (acc.1 ++ e.preserve t r, true)

def formatParts (acc : Text × Bool) : List Part → Except QueryError (Text × Bool)
  | [] => .ok acc
  | p :: ps => match formatStep e acc p with
    | .error err => .error err
    | .ok acc' => formatParts acc' ps

/-- `format`: the output and whether it differs from the input. -/
def format (text : Text) : Except QueryError (Text × Bool) :=
  match e.split text with
  | none => .error .invalidQuery
  | some parts => match formatParts e ([], false) parts with
    | .error err => .error err
    | .ok (out, found) => if found then .ok (out, out != text) else .error .invalidQuery

/-- A part kept verbatim: a block, or a SQL part with no tokens. -/
def Kept (p : Part) : Prop :=
  (∃ t, p = .block t) ∨ ∃ t m, p = .sql t ∧ e.mask t = some m ∧ e.blank m.masked = true

/-- The single rewritten body: every interpolation names a relation and the
    formatted text was restored. -/
def Body (t out : Text) : Prop :=
  ∃ m f r, e.mask t = some m ∧ e.blank m.masked = false ∧
    (∀ o ∈ m.originals, e.relation o = true) ∧ e.parses m.masked = true ∧
    e.formatSql m.masked = some f ∧ e.restore m f = some r ∧ out = e.preserve t r

def concat : List Part → Text
  | [] => []
  | p :: ps => p.text ++ concat ps

theorem formatParts_spec (ps : List Part) (s : Text) (b : Bool) (out : Text) (found : Bool)
    (h : formatParts e (s, b) ps = .ok (out, found)) :
    (found = b ∧ (∀ p ∈ ps, Kept e p) ∧ out = s ++ concat ps) ∨
    (b = false ∧ found = true ∧ ∃ pre t body post, ps = pre ++ .sql t :: post ∧
      (∀ p ∈ pre ++ post, Kept e p) ∧ Body e t body ∧
      out = s ++ concat pre ++ body ++ concat post) := by
  induction ps generalizing s b with
  | nil =>
    simp only [formatParts, Except.ok.injEq, Prod.mk.injEq] at h
    obtain ⟨rfl, rfl⟩ := h
    left; simp [concat]
  | cons p ps ih =>
    simp only [formatParts] at h
    cases hs : formatStep e (s, b) p with
    | error err => simp [hs] at h
    | ok acc =>
      rw [hs] at h
      obtain ⟨s', b'⟩ := acc
      have rest := ih s' b' h
      cases p with
      | block t =>
        simp only [formatStep, Except.ok.injEq, Prod.mk.injEq] at hs
        obtain ⟨rfl, rfl⟩ := hs
        rcases rest with ⟨fb, kept, ho⟩ | ⟨bf, ft, pre, u, body, post, eq, kept, bd, ho⟩
        · left
          refine ⟨fb, ?_, ?_⟩
          · intro q mq
            rcases List.mem_cons.mp mq with rfl | m
            · exact Or.inl ⟨t, rfl⟩
            · exact kept q m
          · simp [ho, concat, List.append_assoc, Part.text]
        · right
          refine ⟨bf, ft, .block t :: pre, u, body, post, by simp [eq], ?_, bd, ?_⟩
          · intro q mq
            simp only [List.cons_append, List.mem_cons] at mq
            rcases mq with rfl | m
            · exact Or.inl ⟨t, rfl⟩
            · exact kept q m
          · simp [ho, concat, List.append_assoc, Part.text]
      | sql t =>
        unfold formatStep at hs
        cases hm : e.mask t with
        | none => simp [hm] at hs
        | some m =>
          simp only [hm] at hs
          by_cases hb : e.blank m.masked = true
          · simp only [hb, if_true, Except.ok.injEq, Prod.mk.injEq] at hs
            obtain ⟨rfl, rfl⟩ := hs
            have k : Kept e (.sql t) := Or.inr ⟨t, m, rfl, hm, hb⟩
            rcases rest with ⟨fb, kept, ho⟩ | ⟨bf, ft, pre, u, body, post, eq, kept, bd, ho⟩
            · left
              refine ⟨fb, ?_, ?_⟩
              · intro q mq
                rcases List.mem_cons.mp mq with rfl | mm
                · exact k
                · exact kept q mm
              · simp [ho, concat, List.append_assoc, Part.text]
            · right
              refine ⟨bf, ft, .sql t :: pre, u, body, post, by simp [eq], ?_, bd, ?_⟩
              · intro q mq
                simp only [List.cons_append, List.mem_cons] at mq
                rcases mq with rfl | mm
                · exact k
                · exact kept q mm
              · simp [ho, concat, List.append_assoc, Part.text]
          · have hb' : e.blank m.masked = false := by simpa using hb
            simp only [hb', Bool.false_eq_true, if_false] at hs
            cases b with
            | true => simp at hs
            | false =>
              simp only [Bool.false_eq_true, if_false] at hs
              by_cases hr : m.originals.any (fun o => !e.relation o) = true
              · simp [hr] at hs
              · simp only [hr, Bool.false_eq_true, if_false] at hs
                by_cases hp : e.parses m.masked = true
                · simp only [hp, Bool.not_true, Bool.false_eq_true, if_false] at hs
                  cases hf : e.formatSql m.masked with
                  | none => simp [hf] at hs
                  | some f =>
                    cases hres : e.restore m f with
                    | none => simp [hf, hres] at hs
                    | some r =>
                      simp only [hf, hres, Except.ok.injEq, Prod.mk.injEq] at hs
                      obtain ⟨rfl, rfl⟩ := hs
                      have bd : Body e t (e.preserve t r) := by
                        refine ⟨m, f, r, hm, hb', fun o mo => ?_, hp, hf, hres, rfl⟩
                        apply Classical.byContradiction
                        intro no
                        apply hr
                        exact List.any_eq_true.mpr ⟨o, mo, by simpa using no⟩
                      rcases rest with ⟨fb, kept, ho⟩ | ⟨bf, _, _⟩
                      · right
                        refine ⟨rfl, fb, [], t, e.preserve t r, ps, rfl, by simpa using kept, bd, ?_⟩
                        simp [ho, concat, List.append_assoc]
                      · cases bf
                · simp [hp] at hs

/-- A successful `format` keeps every SQLX block and token-free part verbatim
    and in place, replaces exactly one SQL body by its restored formatting,
    and admits only relation interpolations there. -/
theorem format_spec (text : Text) (out : Text) (changed : Bool)
    (h : format e text = .ok (out, changed)) :
    ∃ parts pre t body post, e.split text = some parts ∧ parts = pre ++ .sql t :: post ∧
      (∀ p ∈ pre ++ post, Kept e p) ∧ Body e t body ∧
      out = concat pre ++ body ++ concat post ∧ changed = (out != text) := by
  unfold format at h
  cases hs : e.split text with
  | none => simp [hs] at h
  | some parts =>
    simp only [hs] at h
    cases hf : formatParts e ([], false) parts with
    | error err => simp [hf] at h
    | ok res =>
      obtain ⟨o, found⟩ := res
      simp only [hf] at h
      cases found with
      | false => simp at h
      | true =>
        simp only [if_true, Except.ok.injEq, Prod.mk.injEq] at h
        obtain ⟨rfl, rfl⟩ := h
        rcases formatParts_spec e parts [] false o true hf with ⟨c, _⟩ | ⟨_, _, pre, t, body, post, eq, kept, bd, ho⟩
        · cases c
        · exact ⟨parts, pre, t, body, post, rfl, eq, kept, bd, by simpa using ho, rfl⟩

/-- A computed (non-relation) interpolation in the body refuses formatting. -/
theorem format_refuses_computed (t : Text) (m : Masked) (hm : e.mask t = some m)
    (hb : e.blank m.masked = false) (o : Text) (mo : o ∈ m.originals)
    (ho : e.relation o = false) (s : Text) :
    formatStep e (s, false) (.sql t) = .error .unsupportedSqlx := by
  have : m.originals.any (fun o => !e.relation o) = true :=
    List.any_eq_true.mpr ⟨o, mo, by simp [ho]⟩
  simp [formatStep, hm, hb, this]

/-! ### Optimization -/

structure Optimization where
  sql : Text
  status : RewriteEvidence.Status
  permitted : Bool
  changed : Bool

/-- `PipelineResult::success`: every rule completed and the verification is
    trusted (`Verification::trusted`). -/
def admitted (p : Pipeline) : Bool := p.rulesOk && p.permitted && RewriteEvidence.trusted p.status

/-- `optimize`. A missing registered rule refuses with a failed status. -/
def optimize (text : Text) : Optimization :=
  match e.rewrite text with
  | none => ⟨text, .failed, false, false⟩
  | some p =>
    let sql := if admitted p then p.sql else text
    ⟨sql, p.status, admitted p, sql != text⟩

/-- Only an admitted pipeline result replaces the input: a changed output was
    produced by completed rules under a permitted, trusted verification, and
    otherwise the input is returned unchanged with a refusing admission. -/
theorem optimize_sound (text : Text) :
    let o := optimize e text
    (o.changed = true → ∃ p, e.rewrite text = some p ∧ admitted p = true ∧ o.sql = p.sql) ∧
    (o.permitted = true ↔ ∃ p, e.rewrite text = some p ∧ admitted p = true) ∧
    (o.permitted = false → o.sql = text) ∧ (o.changed = (o.sql != text)) := by
  unfold optimize
  cases h : e.rewrite text with
  | none => simp
  | some p =>
    by_cases a : admitted p = true
    · simp [a]
    · simp [a]

/-- A published change carries independent proof evidence: when the status
    follows `RewriteEvidence.verify` for a text change, admission implies a
    successful run, an independent check, a proof and a compatible planner. -/
theorem published_evidence (text : Text) (p : Pipeline) (hp : e.rewrite text = some p)
    (success independent proof : Bool) (planner : RewriteEvidence.Plan)
    (status : p.status = RewriteEvidence.verify false success independent proof planner)
    (changed : (optimize e text).changed = true) :
    success = true ∧ independent = true ∧ proof = true ∧
      RewriteEvidence.compatible planner = true := by
  obtain ⟨q, hq, a, _⟩ := (optimize_sound e text).1 changed
  rw [hp] at hq
  cases hq
  simp only [admitted, Bool.and_eq_true] at a
  rw [status] at a
  exact (RewriteEvidence.changed success independent proof planner).mp a.2

/-- Negative control: without the admission check the facade would publish
    a planner-checked rewrite, which `RewriteEvidence` does not trust. -/
theorem planner_only_refused (p : Pipeline) (h : p.status = .plannerChecked) :
    admitted p = false := by
  simp [admitted, h, RewriteEvidence.trusted]

#print axioms analyze_scope
#print axioms cached_eq
#print axioms format_spec
#print axioms optimize_sound
#print axioms published_evidence
end FacadeQuery
