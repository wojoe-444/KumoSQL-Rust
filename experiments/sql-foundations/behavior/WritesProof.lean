import RustWrites

/-!
VP-07.O2 over the translated source (`--writes`, RustWrites.lean): the
declared facts `prove_statements` gives a statement's proof still hold in the
state the earlier statements of the script produced.

`prove_statements` proves statement pair `i` with `restrict(schema, w)`, where
`w` collects `written` of every earlier statement of both scripts. Both are
translated. Three premises carry what lies outside Rust:

* `Frame` (BigQuery statement semantics): a statement changes only the
  objects `spec` lists for it, read from the BigQuery statement reference and
  written here independently of Rust. A table whose last name segment differs,
  after `to_lowercase`, from the base name of every object the statement
  writes keeps its schema and rows, or gets back those of the open
  transaction's snapshot (a ROLLBACK, or an error inside a transaction).
* `Local` (declared facts): a declared fact is a property of the stored
  tables its entry key, and for a foreign key its parent, name.
* `start` (session): no multi-statement transaction is open when the script
  starts.

`written_covers` shows that the translated `written` covers `spec`, and
`facts_step` that the facts `restrict` keeps survive each step. `facts_hold`
is the obligation for every prefix of a script.
-/
namespace WritesProof
open RustWrites

/-! ## What BigQuery statements may change -/

/-- Object names a statement may write: tables whose rows may change, objects
    that may be created, replaced, altered or dropped, or anything. -/
structure Spec where
  rows : List Name := []
  schema : List Name := []
  all : Bool := false

def Spec.union (a b : Spec) : Spec := ⟨a.rows ++ b.rows, a.schema ++ b.schema, a.all || b.all⟩

/-- The new name an `ALTER TABLE ... RENAME TO` gives. -/
def Action.target : Action → Option Name
  | .renameTo t => some t
  | .other => none

/-- A `SET` target that is not a script variable: a system variable
    (`@@dataset_id` changes what names refer to) or another expression. -/
def systemTarget : Target → Bool
  | .identifier v => v.startsWith "@"
  | .other => true

mutual
/-- The BigQuery statement reference, statement by statement. Queries,
    routine and schema creation, variables, control flow, assertions,
    transaction statements and EXPORT DATA write no table (a transaction's
    effect on tables is its snapshot, which `Frame` covers). DML and TRUNCATE
    change the rows of their target. CREATE TABLE and VIEW, LOAD DATA, DROP of
    a relation and ALTER TABLE (with a new name) may replace an object. DROP
    SCHEMA, a system variable, CALL, EXECUTE IMMEDIATE and statements the
    parser keeps as text may change anything. A compound statement changes
    what its nested statements change. -/
def spec : Stmt → Spec
  | .query | .createFunction | .createTableFunction | .createProcedure | .createSchema => {}
  | .createTable n | .createView n | .loadData n => { schema := [n] }
  | .insert n | .update n | .delete n | .merge n | .truncate n => { rows := [n] }
  | .drop o n =>
    match o with
    | .schema => { all := true }
    | .table | .externalTable | .snapshotTable | .view | .materializedView => { schema := [n] }
    | .function | .tableFunction | .procedure | .model => {}
  | .alterTable n as => { schema := n :: as.filterMap Action.target }
  | .declare | .control | .returns | .raise | .assert | .transaction | .exportData => {}
  | .set ts => if ts.any systemTarget then { all := true } else {}
  | .beginEnd b e => (specIn b).union (specOpt e)
  | .ifThen bs e => (specOpt e).union (specBranches bs)
  | .caseWhen bs e => (specOpt e).union (specBranches bs)
  | .loop b => specIn b
  | .whileDo b => specIn b
  | .forIn b => specIn b
  | .repeatUntil b => specIn b
  | .call | .executeImmediate | .raw => { all := true }
def specIn : List Stmt → Spec
  | [] => {}
  | s :: ss => (spec s).union (specIn ss)
def specOpt : Option (List Stmt) → Spec
  | none => {}
  | some ss => specIn ss
def specBranches : List (List Stmt) → Spec
  | [] => {}
  | b :: bs => (specIn b).union (specBranches bs)
end

/-- The last `.`-separated segment of a key. -/
def lastSegment (k : String) : String := (k.splitOn ".").getLast?.getD k

section
variable {σ S R Φ : Type}

/-- After a step from `d` to `e`, `g` of what key `k` reads is what it was,
    or what the open transaction's snapshot holds; the same for the snapshot
    after the step. -/
def Kept {X : Type} (g : S × R → X) (read : σ → String → S × R)
    (snap : σ → Option (String → S × R)) (d e : σ) (k : String) : Prop :=
  (g (read e k) = g (read d k) ∨ ∃ f, snap d = some f ∧ g (read e k) = g (f k)) ∧
  ∀ f', snap e = some f' → g (f' k) = g (read d k) ∨ ∃ f, snap d = some f ∧ g (f' k) = g (f k)

/-- BigQuery statement semantics (trusted): a statement that `spec` does not
    let write anything leaves a key's table schema alone unless it may
    replace an object of that base name, and its rows too unless it may also
    change the rows of one. -/
def Frame (lower : String → String) (read : σ → String → S × R)
    (snap : σ → Option (String → S × R)) (run : Stmt → σ → σ → Prop) : Prop :=
  ∀ s d e, run s d e → (spec s).all = false → ∀ k,
    ((∀ n ∈ (spec s).schema, lower (lastSegment k) ≠ lower (baseName n)) →
      Kept Prod.fst read snap d e k) ∧
    ((∀ n ∈ (spec s).schema ++ (spec s).rows, lower (lastSegment k) ≠ lower (baseName n)) →
      Kept id read snap d e k)

/-- A declared fact: the column list and types of an entry, one of its other
    facts (NOT NULL, keys, scoped keys, dependencies, row conditions,
    non-NaN columns), or one of its foreign keys. -/
inductive Fact (Φ : Type) where
  | cols (key : String) (columns : List String) (types : List (String × String))
  | row (key : String) (fact : Φ)
  | fk (key : String) (fk : FK)

/-- The declared facts of one schema entry. -/
def atoms (p : String × Table Φ) : List (Fact Φ) :=
  .cols p.1 p.2.columns p.2.types :: (p.2.facts.map (.row p.1) ++ p.2.foreignKeys.map (.fk p.1))

/-- The declared facts of a schema. -/
def facts (s : Schema Φ) : List (Fact Φ) := s.flatMap atoms

/-- Declared facts describe stored tables (trusted): column facts the
    schema of the table their key names, other facts its schema and rows, and
    a foreign key also the table its normalized parent names. -/
def Local (normalize : String → String) (read : σ → String → S × R)
    (holds : Fact Φ → σ → Prop) : Prop :=
  (∀ k cs ts d e, (read e k).1 = (read d k).1 → holds (.cols k cs ts) d → holds (.cols k cs ts) e) ∧
  (∀ k φ d e, read e k = read d k → holds (.row k φ) d → holds (.row k φ) e) ∧
  (∀ k f d e, read e k = read d k → read e (normalize f.parent) = read d (normalize f.parent) →
    holds (.fk k f) d → holds (.fk k f) e)

/-- A sequence of statements runs without error from `d` to `e`. -/
inductive Runs (run : Stmt → σ → σ → Prop) : List Stmt → σ → σ → Prop
  | nil (d : σ) : Runs run [] d d
  | cons {s : Stmt} {ss : List Stmt} {d e f : σ} : run s d e → Runs run ss e f → Runs run (s :: ss) d f

end

/-- The writes `prove_statements` has collected after these pairs: each
    pair adds `written` of its left, then of its right statement. -/
def before (lower : String → String) : List (Stmt × Stmt) → WSet → WSet
  | [], w => w
  | (a, b) :: ps, w => before lower ps ((w.extend (written lower a)).extend (written lower b))

/-! ## `written` covers `spec` -/

section
variable (lower : String → String)

/-- What a write set must hold to cover a spec: anything, or every object
    the spec may replace among the replaced names, and every table whose rows
    it may change among the changed or replaced names. -/
def Covers (w : WSet) (p : Spec) : Prop :=
  w.all = false → p.all = false ∧ (∀ n ∈ p.schema, base lower n ∈ w.schema) ∧
    ∀ n ∈ p.rows, base lower n ∈ w.rows ∨ base lower n ∈ w.schema

theorem covers_union {w v : WSet} {p q : Spec} (hw : Covers lower w p) (hv : Covers lower v q) :
    Covers lower (w.extend v) (p.union q) := by
  intro h
  simp only [WSet.extend, Bool.or_eq_false_iff] at h
  obtain ⟨a, b, c⟩ := hw h.1
  obtain ⟨x, y, z⟩ := hv h.2
  refine ⟨by simp [Spec.union, a, x], fun n m => ?_, fun n m => ?_⟩
  · simp only [Spec.union, List.mem_append] at m
    simp only [WSet.extend, List.mem_append]
    exact m.elim (fun m => .inl (b n m)) (fun m => .inr (y n m))
  · simp only [Spec.union, List.mem_append] at m
    simp only [WSet.extend, List.mem_append]
    rcases m with m | m
    · rcases c n m with h | h
      · exact .inl (.inl h)
      · exact .inr (.inl h)
    · rcases z n m with h | h
      · exact .inl (.inr h)
      · exact .inr (.inr h)

theorem covers_empty (w : WSet) : Covers lower w {} := fun _ => ⟨rfl, by simp, by simp⟩

theorem covers_every (p : Spec) : Covers lower WSet.every p := fun h => by simp [WSet.every] at h

theorem covers_renames : ∀ as : List Action,
    Covers lower (renames lower as) { schema := as.filterMap Action.target }
  | [] => covers_empty lower _
  | .other :: as => by simpa [renames, Action.target] using covers_renames as
  | .renameTo t :: as => by
    intro h
    have := covers_renames as (by simpa [renames, WSet.extend, WSet.ofSchema] using h)
    refine ⟨rfl, fun n m => ?_, by simp⟩
    simp only [List.filterMap_cons, Action.target, List.mem_cons] at m
    simp only [renames, WSet.extend, WSet.ofSchema, List.mem_append, List.mem_cons]
    rcases m with m | m
    · exact .inl (.inl (by rw [m]))
    · exact .inr (this.2.1 n m)

theorem not_all_iff (ts : List Target) : ts.all plainVariable = !ts.any systemTarget := by
  induction ts with
  | nil => rfl
  | cons t ts ih =>
    cases t <;> simp [plainVariable, systemTarget, ih]

mutual
theorem written_covers : ∀ s : Stmt, Covers lower (written lower s) (spec s)
  | .query | .createFunction | .createTableFunction | .createProcedure | .createSchema
  | .declare | .control | .returns | .raise | .assert | .transaction | .exportData => by
    simp only [written, spec]; exact covers_empty lower _
  | .createTable n | .createView n | .loadData n => by
    simp only [written, spec]
    exact fun _ => ⟨rfl, by simp [WSet.ofSchema], by simp⟩
  | .insert n | .update n | .delete n | .merge n | .truncate n => by
    simp only [written, spec]
    exact fun _ => ⟨rfl, by simp, by simp [WSet.ofRows]⟩
  | .drop o n => by
    cases o <;> simp only [written, spec, isRelation] <;> first
      | exact covers_every lower _
      | exact covers_empty lower _
      | exact fun _ => ⟨rfl, by simp [WSet.ofSchema], by simp⟩
      | (simp only [List.contains, List.elem, reduceCtorEq, Bool.false_eq_true, if_false,
          decide_false, decide_true, beq_iff_eq]
         first
           | exact fun _ => ⟨rfl, by simp [WSet.ofSchema], by simp⟩
           | exact covers_empty lower _)
  | .alterTable n as => by
    simp only [written, spec]
    intro h
    have r := covers_renames lower as (by simpa [WSet.extend, WSet.ofSchema] using h)
    refine ⟨rfl, fun m hm => ?_, by simp⟩
    simp only [List.mem_cons] at hm
    simp only [WSet.extend, WSet.ofSchema, List.mem_append, List.mem_cons]
    rcases hm with hm | hm
    · exact .inl (.inl (by rw [hm]))
    · exact .inr (r.2.1 m hm)
  | .set ts => by
    simp only [written, spec, not_all_iff]
    cases ts.any systemTarget
    · exact covers_empty lower _
    · exact covers_every lower _
  | .beginEnd b e => by
    simp only [written, spec]; exact covers_union lower (writtenIn_covers b) (writtenOpt_covers e)
  | .ifThen bs e => by
    simp only [written, spec]
    exact covers_union lower (writtenOpt_covers e) (writtenBranches_covers bs)
  | .caseWhen bs e => by
    simp only [written, spec]
    exact covers_union lower (writtenOpt_covers e) (writtenBranches_covers bs)
  | .loop b | .whileDo b | .forIn b | .repeatUntil b => by
    simp only [written, spec]; exact writtenIn_covers b
  | .call | .executeImmediate | .raw => by
    simp only [written, spec]; exact covers_every lower _
theorem writtenIn_covers : ∀ ss : List Stmt, Covers lower (writtenIn lower ss) (specIn ss)
  | [] => by simp only [writtenIn, specIn]; exact covers_empty lower _
  | s :: ss => by
    simp only [writtenIn, specIn]; exact covers_union lower (written_covers s) (writtenIn_covers ss)
theorem writtenOpt_covers : ∀ o : Option (List Stmt), Covers lower (writtenOpt lower o) (specOpt o)
  | none => by simp only [writtenOpt, specOpt]; exact covers_empty lower _
  | some ss => by simp only [writtenOpt, specOpt]; exact writtenIn_covers ss
theorem writtenBranches_covers : ∀ bs : List (List Stmt),
    Covers lower (writtenBranches lower bs) (specBranches bs)
  | [] => by simp only [writtenBranches, specBranches]; exact covers_empty lower _
  | b :: bs => by
    simp only [writtenBranches, specBranches]
    exact covers_union lower (writtenIn_covers b) (writtenBranches_covers bs)
end

end

/-! ## The facts `restrict` keeps -/

section
variable {Φ : Type} (lower normalize : String → String)

/-- Writes `w` may replace an object with the base name of key `k`. -/
def hitSchema (w : WSet) (k : String) : Bool := w.schema.contains (baseOfKey lower k)

/-- Writes `w` may replace an object with the base name of key `k`, or
    change its rows. -/
def hit (w : WSet) (k : String) : Bool :=
  w.rows.contains (baseOfKey lower k) || w.schema.contains (baseOfKey lower k)

/-- The facts that writes `w` leave alone. -/
def Keeps (w : WSet) : Fact Φ → Prop
  | .cols k _ _ => hitSchema lower w k = false
  | .row k _ => hit lower w k = false
  | .fk k f => hit lower w k = false ∧ hit lower w (normalize f.parent) = false

theorem hit_extend {w v : WSet} {k : String} :
    hit lower (w.extend v) k = false ↔ hit lower w k = false ∧ hit lower v k = false := by
  simp only [hit, WSet.extend, List.contains_append, Bool.or_eq_false_iff]
  exact ⟨fun ⟨⟨a, b⟩, c, d⟩ => ⟨⟨a, c⟩, b, d⟩, fun ⟨⟨a, c⟩, b, d⟩ => ⟨⟨a, b⟩, c, d⟩⟩

theorem hitSchema_extend {w v : WSet} {k : String} :
    hitSchema lower (w.extend v) k = false ↔
      hitSchema lower w k = false ∧ hitSchema lower v k = false := by
  simp only [hitSchema, WSet.extend, List.contains_append, Bool.or_eq_false_iff]

theorem keeps_extend {w v : WSet} {a : Fact Φ} (h : Keeps lower normalize (w.extend v) a) :
    Keeps lower normalize w a := by
  cases a with
  | cols k _ _ => exact ((hitSchema_extend lower).1 h).1
  | row k _ => exact ((hit_extend lower).1 h).1
  | fk k f => exact ⟨((hit_extend lower).1 h.1).1, ((hit_extend lower).1 h.2).1⟩

theorem mem_atoms {p : String × Table Φ} {a : Fact Φ} :
    a ∈ atoms p ↔ a = .cols p.1 p.2.columns p.2.types ∨ (∃ φ ∈ p.2.facts, a = .row p.1 φ) ∨
      ∃ f ∈ p.2.foreignKeys, a = .fk p.1 f := by
  simp only [atoms, List.mem_cons, List.mem_append, List.mem_map]
  constructor
  · rintro (h | ⟨φ, m, rfl⟩ | ⟨f, m, rfl⟩)
    · exact .inl h
    · exact .inr (.inl ⟨φ, m, rfl⟩)
    · exact .inr (.inr ⟨f, m, rfl⟩)
  · rintro (h | ⟨φ, m, rfl⟩ | ⟨f, m, rfl⟩)
    · exact .inl h
    · exact .inr (.inl ⟨φ, m, rfl⟩)
    · exact .inr (.inr ⟨f, m, rfl⟩)

/-- The facts `restrict` keeps are the declared facts the writes leave alone. -/
theorem mem_restrict {w : WSet} (hw : w.all = false) (schema : Schema Φ) (a : Fact Φ) :
    a ∈ facts (restrict lower normalize schema w) ↔ a ∈ facts schema ∧ Keeps lower normalize w a := by
  unfold restrict
  simp only [hw, Bool.false_eq_true, if_false]
  split
  · rename_i he
    simp only [WSet.isEmpty, hw, Bool.not_false, Bool.true_and, Bool.and_eq_true,
      List.isEmpty_iff] at he
    refine ⟨fun m => ⟨m, ?_⟩, fun h => h.1⟩
    cases a <;> simp [Keeps, hit, hitSchema, he]
  · simp only [facts, List.mem_flatMap, List.mem_filterMap]
    constructor
    · rintro ⟨q, ⟨⟨key, t⟩, hp, hq⟩, m⟩
      by_cases hs : baseOfKey lower key ∈ w.schema
      · simp [hs] at hq
      by_cases hr : baseOfKey lower key ∈ w.rows
      · simp [hs, hr] at hq
        subst hq
        simp [mem_atoms] at m
        subst m
        exact ⟨⟨_, hp, by simp [atoms]⟩, by simp [Keeps, hitSchema, hs]⟩
      · simp [hs, hr] at hq
        subst hq
        rw [mem_atoms] at m
        have hk : hit lower w key = false := by simp [hit, hs, hr]
        rcases m with h | ⟨φ, m, h⟩ | ⟨f, m, h⟩ <;> subst h
        · exact ⟨⟨_, hp, by simp [atoms]⟩, by simp [Keeps, hitSchema, hs]⟩
        · exact ⟨⟨_, hp, by rw [mem_atoms]; exact .inr (.inl ⟨φ, m, rfl⟩)⟩, hk⟩
        · simp only [List.mem_filter] at m
          refine ⟨⟨_, hp, by rw [mem_atoms]; exact .inr (.inr ⟨f, m.1, rfl⟩)⟩, hk, ?_⟩
          simpa [hit] using m.2
    · rintro ⟨⟨⟨key, t⟩, hp, m⟩, k⟩
      rw [mem_atoms] at m
      have hs : baseOfKey lower key ∉ w.schema := by
        rcases m with h | ⟨φ, _, h⟩ | ⟨f, _, h⟩ <;> subst h <;> simp_all [Keeps, hit, hitSchema]
      by_cases hr : baseOfKey lower key ∈ w.rows
      · rcases m with h | ⟨φ, _, h⟩ | ⟨f, _, h⟩ <;> subst h
        · exact ⟨_, ⟨_, hp, by simp [hs, hr]; rfl⟩, by simp [atoms]⟩
        · simp [Keeps, hit, hr] at k
        · simp [Keeps, hit, hr] at k
      · refine ⟨_, ⟨_, hp, by simp [hs, hr]; rfl⟩, ?_⟩
        rw [mem_atoms]
        rcases m with h | ⟨φ, m, h⟩ | ⟨f, m, h⟩ <;> subst h
        · exact .inl rfl
        · exact .inr (.inl ⟨φ, m, rfl⟩)
        · refine .inr (.inr ⟨f, ?_, rfl⟩)
          simp only [List.mem_filter]
          exact ⟨m, by simpa [hit] using k.2⟩

end

/-! ## Facts survive each statement -/

section
variable {σ S R Φ : Type} (lower normalize : String → String) (read : σ → String → S × R)
  (snap : σ → Option (String → S × R)) (run : Stmt → σ → σ → Prop) (holds : Fact Φ → σ → Prop)

/-- What holds before pair `i`: the facts `restrict` leaves after the writes
    `w` of the earlier statements, and an open transaction's snapshot agrees
    with the state on every table those writes leave alone. -/
def Inv (schema : Schema Φ) (w : WSet) (d : σ) : Prop :=
  w.all = false →
    (∀ a ∈ facts (restrict lower normalize schema w), holds a d) ∧
    ∀ f, snap d = some f → ∀ k,
      (hitSchema lower w k = false → (f k).1 = (read d k).1) ∧
      (hit lower w k = false → f k = read d k)

theorem base_ne {w : WSet} {n : Name} {k : String} (m : base lower n ∈ w.schema)
    (h : w.schema.contains (baseOfKey lower k) = false) :
    lower (lastSegment k) ≠ lower (baseName n) := by
  intro e
  have : baseOfKey lower k = base lower n := e
  simp [this, m] at h

theorem base_ne_rows {w : WSet} {n : Name} {k : String} (m : base lower n ∈ w.rows)
    (h : w.rows.contains (baseOfKey lower k) = false) :
    lower (lastSegment k) ≠ lower (baseName n) := by
  intro e
  have : baseOfKey lower k = base lower n := e
  simp [this, m] at h

variable {lower read snap run}

/-- A step leaves the schema a key reads alone unless the statement may
    replace an object of that base name. -/
theorem step_schema (frame : Frame lower read snap run) {s : Stmt} {d e : σ} (x : run s d e)
    (ws : (written lower s).all = false) {k : String} (hk : hitSchema lower (written lower s) k = false)
    (hd : ∀ f, snap d = some f → (f k).1 = (read d k).1) :
    (read e k).1 = (read d k).1 ∧ ∀ f', snap e = some f' → (f' k).1 = (read d k).1 := by
  obtain ⟨sa, sc, -⟩ := written_covers lower s ws
  have hn : ∀ n ∈ (spec s).schema, lower (lastSegment k) ≠ lower (baseName n) :=
    fun n m => base_ne lower (sc n m) hk
  obtain ⟨now, later⟩ := (frame s d e x sa k).1 hn
  refine ⟨?_, fun f' h' => ?_⟩
  · rcases now with h | ⟨f, hf, h⟩
    · exact h
    · rw [h, hd f hf]
  · rcases later f' h' with h | ⟨f, hf, h⟩
    · exact h
    · rw [h, hd f hf]

/-- A step leaves the table a key reads alone unless the statement may
    replace an object of that base name or change its rows. -/
theorem step_rows (frame : Frame lower read snap run) {s : Stmt} {d e : σ} (x : run s d e)
    (ws : (written lower s).all = false) {k : String} (hk : hit lower (written lower s) k = false)
    (hd : ∀ f, snap d = some f → f k = read d k) :
    read e k = read d k ∧ ∀ f', snap e = some f' → f' k = read d k := by
  obtain ⟨sa, sc, sr⟩ := written_covers lower s ws
  simp only [hit, Bool.or_eq_false_iff] at hk
  have hn : ∀ n ∈ (spec s).schema ++ (spec s).rows, lower (lastSegment k) ≠ lower (baseName n) := by
    intro n m
    rcases List.mem_append.1 m with m | m
    · exact base_ne lower (sc n m) hk.2
    · rcases sr n m with h | h
      · exact base_ne_rows lower h hk.1
      · exact base_ne lower h hk.2
  obtain ⟨now, later⟩ := (frame s d e x sa k).2 hn
  simp only [id] at now later
  refine ⟨?_, fun f' h' => ?_⟩
  · rcases now with h | ⟨f, hf, h⟩
    · exact h
    · rw [h, hd f hf]
  · rcases later f' h' with h | ⟨f, hf, h⟩
    · exact h
    · rw [h, hd f hf]

variable {normalize holds}

/-- The facts the scripts' writes leave alone survive one more pair: the
    left statement runs, and the writes of both statements are added. This is
    the `facts` premise of `ScriptProof.script_sound`. -/
theorem facts_step (frame : Frame lower read snap run) (loc : Local normalize read holds)
    {schema : Schema Φ} {w : WSet} {a b : Stmt} {d e : σ}
    (h : Inv lower normalize read snap holds schema w d) (x : run a d e) :
    Inv lower normalize read snap holds schema
      ((w.extend (written lower a)).extend (written lower b)) e := by
  intro hall
  have hw : w.all = false := by simp_all [WSet.extend]
  have ha : (written lower a).all = false := by simp_all [WSet.extend]
  obtain ⟨facts_d, snap_d⟩ := h hw
  -- What each untouched key reads is unchanged by the step.
  have sch : ∀ k, hitSchema lower ((w.extend (written lower a)).extend (written lower b)) k = false →
      (read e k).1 = (read d k).1 ∧ ∀ f', snap e = some f' → (f' k).1 = (read d k).1 := by
    intro k hk
    obtain ⟨⟨hk, hka⟩, -⟩ := (hitSchema_extend lower).1 hk |>.imp_left (hitSchema_extend lower).1
    exact step_schema frame x ha hka fun f hf => (snap_d f hf k).1 hk
  have row : ∀ k, hit lower ((w.extend (written lower a)).extend (written lower b)) k = false →
      read e k = read d k ∧ ∀ f', snap e = some f' → f' k = read d k := by
    intro k hk
    obtain ⟨⟨hk, hka⟩, -⟩ := (hit_extend lower).1 hk |>.imp_left (hit_extend lower).1
    exact step_rows frame x ha hka fun f hf => (snap_d f hf k).2 hk
  refine ⟨fun c m => ?_, fun f' hf' k => ⟨fun hk => ?_, fun hk => ?_⟩⟩
  · obtain ⟨m0, keep⟩ := (mem_restrict lower normalize hall schema c).1 m
    have hc : holds c d := facts_d c ((mem_restrict lower normalize hw schema c).2
      ⟨m0, keeps_extend lower normalize (keeps_extend lower normalize keep)⟩)
    cases c with
    | cols k cs ts => exact loc.1 k cs ts d e (sch k keep).1 hc
    | row k φ => exact loc.2.1 k φ d e (row k keep).1 hc
    | fk k f => exact loc.2.2 k f d e (row k keep.1).1 (row _ keep.2).1 hc
  · rw [(sch k hk).2 f' hf', (sch k hk).1]
  · rw [(row k hk).2 f' hf', (row k hk).1]

/-- The invariant holds before every pair of a script prefix whose left
    statements ran without error. -/
theorem inv_runs (frame : Frame lower read snap run) (loc : Local normalize read holds)
    {schema : Schema Φ} :
    ∀ {ls rs : List Stmt} {w : WSet} {d d' : σ}, Inv lower normalize read snap holds schema w d →
      Runs run ls d d' → ls.length = rs.length →
      Inv lower normalize read snap holds schema (before lower (ls.zip rs) w) d'
  | [], _, _, _, _, h, .nil _, _ => by simpa [before] using h
  | _ :: _, [], _, _, _, _, _, n => by simp at n
  | _ :: _, _ :: _, _, _, _, h, .cons x xs, n => by
    simp only [List.zip_cons_cons, before]
    exact inv_runs frame loc (facts_step frame loc h x) xs (by simpa using n)

end

/-- VP-07.O2. The scripts' earlier statements `ls` and `rs` (as many on
    each side) have been paired, and the left ones ran without error from
    `d0`, where the declared facts hold and no transaction is open, to `d`.
    Then every fact that `restrict` leaves after the writes `prove_statements`
    collected from both sides holds in `d`: the facts the next pair's proof is
    given still hold where its left statement starts. -/
theorem facts_hold {State S R F : Type} (lower normalize : String → String)
    (read : State → String → S × R) (snap : State → Option (String → S × R))
    (run : Stmt → State → State → Prop) (holds : Fact F → State → Prop)
    (frame : Frame lower read snap run) (loc : Local normalize read holds)
    (schema : Schema F) (ls rs : List Stmt) (d0 d : State) (start : snap d0 = none) :
    ls.length = rs.length → Runs run ls d0 d → (∀ a ∈ facts schema, holds a d0) →
      ∀ a ∈ facts (restrict lower normalize schema (before lower (ls.zip rs) {})), holds a d := by
  intro n xs h0 a m
  have init : Inv lower normalize read snap holds schema {} d0 := by
    intro _
    refine ⟨fun c mc => h0 c ?_, fun f hf => by simp [start] at hf⟩
    simpa [restrict, WSet.isEmpty] using mc
  have inv := inv_runs frame loc init xs n
  cases hall : (before lower (ls.zip rs) {}).all
  · exact (inv hall).1 a m
  · simp [restrict, hall, facts] at m

#print axioms written_covers
#print axioms mem_restrict
#print axioms facts_step
#print axioms facts_hold

end WritesProof
