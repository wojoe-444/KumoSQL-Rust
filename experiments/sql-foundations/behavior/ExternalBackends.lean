/-!
The SQLSolver backend and backend routing
(crates/kumosql-prover/src/sqlsolver.rs).

Part 1 models the verdict of `run_sqlsolver`: the main pair and two controls
that compare each query with an always-empty wrapper of itself. Part 2 states
when treating untyped columns as INT keeps a verdict. Part 3 models table name
flattening for the translation. Part 4 models `prove_equivalent_with_backend`.
SQLSolver itself, Calcite rendering and the parser are not modeled; their
behavior enters only through stated premises.
-/
namespace ExternalBackends

/-! Part 1: the SQLSolver controls. -/

/-- The end of `run_sqlsolver`: the answers for `(left, right)`,
    `(left, wrap left)` and `(right, wrap right)`. -/
def solverVerdict : List String → Bool
  | [main, lc, rc] => lc != "EQ" && rc != "EQ" && main == "EQ"
  | _ => false

/-- An external solver run, as far as the controls are concerned. -/
structure Solver (Q : Type) where
  answer : Q → Q → String
  /-- The solver's semantic checks accept the query. -/
  readable : Q → Prop
  /-- Bag equivalence under the declared schema. -/
  equiv : Q → Q → Prop
  /-- `SELECT * FROM (q) AS kumosql_control WHERE 1 = 0`. -/
  wrap : Q → Q

/-- Trusted: on inputs it reads, an EQ answer is correct. -/
def SoundReadable (m : Solver Q) : Prop :=
  ∀ a b, m.readable a → m.readable b → m.answer a b = "EQ" → m.equiv a b

/-- The documented failure mode: two inputs that fail its semantic checks
    compare EQ. -/
def FailsOpen (m : Solver Q) : Prop :=
  ∀ a b, ¬ m.readable a → ¬ m.readable b → m.answer a b = "EQ"

/-- The wrapper reads its query and adds nothing the solver could reject. -/
def WrapReadable (m : Solver Q) : Prop := ∀ q, m.readable (m.wrap q) ↔ m.readable q

def answers (m : Solver Q) (l r : Q) : List String :=
  [m.answer l r, m.answer l (m.wrap l), m.answer r (m.wrap r)]

/-- VP-08.O2: when both controls differ from EQ and the main pair is EQ,
    the solver read both queries, so its answer falls under the trusted
    soundness on readable input. -/
theorem controls_sound {m : Solver Q} (sound : SoundReadable m) (fails : FailsOpen m)
    (wrap : WrapReadable m) {l r : Q} (ok : solverVerdict (answers m l r) = true) :
    m.readable l ∧ m.readable r ∧ m.equiv l r := by
  simp only [answers, solverVerdict, Bool.and_eq_true, bne_iff_ne, ne_eq, beq_iff_eq] at ok
  obtain ⟨⟨lc, rc⟩, main⟩ := ok
  have rl : m.readable l := Classical.byContradiction fun h =>
    lc (fails _ _ h fun w => h ((wrap l).mp w))
  have rr : m.readable r := Classical.byContradiction fun h =>
    rc (fails _ _ h fun w => h ((wrap r).mp w))
  exact ⟨rl, rr, sound l r rl rr main⟩

/-- A solver that reads nothing and answers EQ to everything. -/
def blind : Solver Nat where
  answer _ _ := "EQ"
  readable _ := False
  equiv a b := a = b
  wrap q := q + 100

/-- VP-08.O2 negative control: without the controls, two different queries
    the solver cannot read would be reported equivalent. The controls refuse. -/
theorem controls_needed :
    FailsOpen blind ∧ WrapReadable blind ∧ blind.answer 0 1 = "EQ" ∧ ¬ blind.equiv 0 1 ∧
    solverVerdict (answers blind 0 1) = false :=
  ⟨fun _ _ _ _ => rfl, fun _ => Iff.rfl, rfl, by simp [blind], by decide⟩

#print axioms controls_sound
#print axioms controls_needed

/-! Part 2: untyped columns treated as INT. A query that uses a column only by
selecting it, comparing it for equality or testing it for NULL behaves
alike over every value type with a lawful equality. -/

abbrev Row (α : Type) := List (Option α)

def cell (r : Row α) (i : Nat) : Option α := (r[i]?).join

inductive GQ
  | scan
  | filterEq (i j : Nat) (q : GQ)
  | filterNull (i : Nat) (negated : Bool) (q : GQ)
  | project (cols : List Nat) (q : GQ)
  | unionAll (a b : GQ)

def evalG [DecidableEq α] (t : List (Row α)) : GQ → List (Row α)
  | .scan => t
  | .filterEq i j q => (evalG t q).filter fun r =>
    match cell r i, cell r j with
    | some x, some y => decide (x = y)
    | _, _ => false
  | .filterNull i n q => (evalG t q).filter fun r => (cell r i).isNone != n
  | .project cs q => (evalG t q).map fun r => cs.map (cell r)
  | .unionAll a b => evalG t a ++ evalG t b

def mapRow (f : α → β) (r : Row α) : Row β := r.map (Option.map f)

theorem cell_map (f : α → β) (r : Row α) (i : Nat) : cell (mapRow f r) i = (cell r i).map f := by
  simp only [cell, mapRow, List.getElem?_map]
  cases r[i]? with
  | none => rfl
  | some x => cases x <;> rfl

/-- Generic queries commute with injective maps of the value type. -/
theorem natural [DecidableEq α] [DecidableEq β] {f : α → β} (inj : ∀ x y, f x = f y → x = y)
    (t : List (Row α)) : ∀ q : GQ, evalG (t.map (mapRow f)) q = (evalG t q).map (mapRow f)
  | .scan => rfl
  | .filterEq i j q => by
    simp only [evalG, natural inj t q, List.filter_map]
    congr 1
    apply List.filter_congr
    intro r _
    simp only [Function.comp, cell_map]
    cases cell r i <;> cases cell r j <;> simp
    exact ⟨inj _ _, fun h => h ▸ rfl⟩
  | .filterNull i n q => by
    simp only [evalG, natural inj t q, List.filter_map]
    congr 1
    apply List.filter_congr
    intro r _
    simp only [Function.comp, cell_map]
    cases cell r i <;> rfl
  | .project cs q => by
    simp only [evalG, natural inj t q, List.map_map]
    congr 1
    funext r
    simp only [Function.comp, mapRow, List.map_map]
    apply List.map_congr_left
    intro a _
    exact cell_map f r a
  | .unionAll a b => by simp [evalG, natural inj t a, natural inj t b]

theorem count_map_inj [DecidableEq α] [DecidableEq β] {g : α → β} (inj : ∀ x y, g x = g y → x = y)
    (a : α) : ∀ l : List α, (l.map g).count (g a) = l.count a
  | [] => rfl
  | x :: xs => by
    simp only [List.map_cons, List.count_cons, count_map_inj inj a xs, beq_iff_eq]
    by_cases h : x = a
    · simp [h]
    · have : g x ≠ g a := fun e => h (inj _ _ e)
      simp [h, this]

theorem mapRow_inj {f : α → β} (inj : ∀ x y, f x = f y → x = y) :
    ∀ r s : Row α, mapRow f r = mapRow f s → r = s
  | [], [], _ => rfl
  | x :: xs, y :: ys, h => by
    simp only [mapRow, List.map_cons, List.cons.injEq] at h
    have hx : x = y := by
      cases x <;> cases y <;> simp_all
      exact inj _ _ h.1
    rw [hx, mapRow_inj inj xs ys h.2]
  | [], _ :: _, h => by simp [mapRow] at h
  | _ :: _, [], h => by simp [mapRow] at h

theorem perm_of_map [DecidableEq α] [DecidableEq β] {g : α → β} (inj : ∀ x y, g x = g y → x = y)
    {l₁ l₂ : List α} (p : (l₁.map g).Perm (l₂.map g)) : l₁.Perm l₂ := by
  refine List.perm_iff_count.mpr fun a => ?_
  rw [← count_map_inj inj a l₁, ← count_map_inj inj a l₂]
  exact List.perm_iff_count.mp p (g a)

/-- VP-08.O3: for generic queries, equivalence over INT (what SQLSolver checks
    with an untyped column read as INT) gives equivalence over any value type
    that embeds into INT, such as STRING, DATE or BOOL. -/
theorem int_transfer [DecidableEq α] {a b : GQ} (onInt : ∀ t : List (Row Int), (evalG t a).Perm (evalG t b))
    {e : α → Int} (inj : ∀ x y, e x = e y → x = y) (t : List (Row α)) :
    (evalG t a).Perm (evalG t b) := by
  have h := onInt (t.map (mapRow e))
  rw [natural inj t a, natural inj t b] at h
  exact perm_of_map (mapRow_inj inj) h

/-- A FLOAT64-like value: `=` is false on NaN, unlike any lawful equality. -/
inductive F
  | num (n : Int)
  | nan
deriving DecidableEq

def eqF : F → F → Bool
  | .num a, .num b => a == b
  | _, _ => false

/-- `WHERE c = c` and `WHERE c IS NOT NULL` over FLOAT64-like values. -/
def selfEq (t : List (Row F)) : List (Row F) :=
  t.filter fun r => match cell r 0 with
    | some x => eqF x x
    | none => false

/-- VP-08.O3 negative control: the two filters agree on every INT table but
    not when the untyped column holds NaN. Treating it as INT changes the verdict. -/
theorem nan_breaks :
    (∀ t : List (Row Int), evalG t (.filterEq 0 0 .scan) = evalG t (.filterNull 0 true .scan)) ∧
    selfEq [[some .nan]] ≠ evalG [[some F.nan]] (.filterNull 0 true .scan) := by
  refine ⟨fun t => ?_, by decide⟩
  simp only [evalG]
  apply List.filter_congr
  intro r _
  cases cell r 0 <;> simp

/-- `WHERE c > 1 AND c < 2` over a column of fixed-point values with `k` units
    per 1: `k = 1` for INT64, `k = 10` for a column holding tenths (a NUMERIC
    or FLOAT64 like 1.5). SQLSolver's linear integer arithmetic reads
    every column with `k = 1`. -/
def openUnit (k : Int) (t : List Int) : List Int := t.filter fun v => decide (k < v ∧ v < 2 * k)

/-- VP-08.O1 for an INT64 column: the integer reading is exact, and the filter
    keeps no row of any table, so SQLSolver's EQ against `WHERE FALSE` is right
    (the INT64 half of a_fractional_pair_never_reaches_sqlsolver). -/
theorem int_open_unit (t : List Int) : openUnit 1 t = [] :=
  List.filter_eq_nil_iff.mpr fun v _ => by simp only [decide_eq_true_eq]; omega

/-- VP-08.O1 negative control: over tenths the same filter keeps 1.5, so that
    EQ is wrong for a fractional column. translate_query refuses FLOAT64,
    NUMERIC and BIGNUMERIC values rather than hand them to SQLSolver
    (fractional_values_are_refused, a_fractional_pair_never_reaches_sqlsolver). -/
theorem fraction_gap : openUnit 10 [15] = [15] := by decide

#print axioms natural
#print axioms int_transfer
#print axioms nan_breaks
#print axioms int_open_unit
#print axioms fraction_gap

/-! Part 3: table names in the translation. -/

abbrev Name := List Char

def word (c : Char) : Bool := c.isAlphanum || c == '_'

/-- `flatten_table_name` after the backticks are trimmed. -/
def flattenFrom : Bool → Name → Name
  | _, [] => []
  | inRun, c :: cs =>
    if word c then c.toLower :: flattenFrom false cs
    else if inRun then flattenFrom true cs
    else '_' :: '_' :: flattenFrom true cs

def flatten (n : Name) : Name := flattenFrom false n

/-- `flat_tables`: refuse a name that collides with an earlier one. -/
def flatTables : List Name → List (Name × Name) → Option (List (Name × Name))
  | [], acc => some acc
  | n :: ns, acc =>
    if (acc.map Prod.fst).contains (flatten n) then none
    else flatTables ns ((flatten n, n) :: acc)

def lookupFlat (m : List (Name × Name)) (f : Name) : Option Name := (m.find? (·.1 == f)).map (·.2)

theorem flatTables_spec : ∀ (ns : List Name) (acc m : List (Name × Name)),
    flatTables ns acc = some m →
      (∀ p ∈ acc, flatten p.2 = p.1) → (acc.map Prod.fst).Nodup →
      (∀ p ∈ m, flatten p.2 = p.1) ∧ (m.map Prod.fst).Nodup ∧ ∀ n ∈ ns, (flatten n, n) ∈ m
  | [], acc, m, h, inv, nd => by
    simp only [flatTables, Option.some.injEq] at h
    subst h
    exact ⟨inv, nd, by simp⟩
  | n :: ns, acc, m, h, inv, nd => by
    simp only [flatTables] at h
    split at h
    · cases h
    · rename_i fresh
      have inv' : ∀ p ∈ (flatten n, n) :: acc, flatten p.2 = p.1 := by
        intro p mp
        rcases List.mem_cons.mp mp with e | e
        · rw [e]
        · exact inv p e
      have nd' : (((flatten n, n) :: acc).map Prod.fst).Nodup := by
        simp only [List.map_cons, List.nodup_cons]
        exact ⟨by simpa using fresh, nd⟩
      obtain ⟨a, b, c⟩ := flatTables_spec ns _ m h inv' nd'
      refine ⟨a, b, fun k mk => ?_⟩
      rcases List.mem_cons.mp mk with e | e
      · subst e
        have : ((flatten k, k) :: acc).map Prod.fst ≠ [] := by simp
        -- the entry for `k` is kept: later steps only add entries
        exact keep ns _ m h (flatten k, k) (by simp)
      · exact c k e
where
  keep : ∀ (ns : List Name) (acc m : List (Name × Name)), flatTables ns acc = some m →
      ∀ p ∈ acc, p ∈ m
    | [], acc, m, h, p, mp => by
      simp only [flatTables, Option.some.injEq] at h
      exact h ▸ mp
    | n :: ns, acc, m, h, p, mp => by
      simp only [flatTables] at h
      split at h
      · cases h
      · exact keep ns _ m h p (List.mem_cons_of_mem _ mp)

theorem nodup_key : ∀ m : List (Name × Name), (m.map Prod.fst).Nodup →
    ∀ p ∈ m, ∀ q ∈ m, p.1 = q.1 → p = q
  | [], _, _, mp, _, _, _ => by cases mp
  | x :: xs, nd, p, mp, q, mq, e => by
    simp only [List.map_cons, List.nodup_cons, List.mem_map, not_exists, not_and] at nd
    rcases List.mem_cons.mp mp with hp | hp <;> rcases List.mem_cons.mp mq with hq | hq
    · rw [hp, hq]
    · subst hp; exact absurd e.symm (nd.1 q hq)
    · subst hq; exact absurd e (nd.1 p hp)
    · exact nodup_key xs nd.2 p hp q hq e

/-- VP-08.O1: when `flat_tables` accepts a schema, distinct tables get
    distinct flat names, and a reference renamed to its flat name reads the
    table it named. -/
theorem flat_injective {ns : List Name} {m : List (Name × Name)} (ok : flatTables ns [] = some m) :
    (∀ a ∈ ns, ∀ b ∈ ns, flatten a = flatten b → a = b) ∧
    ∀ (cat : Name → Option α) (n : Name), n ∈ ns →
      ((lookupFlat m (flatten n)).bind cat) = cat n := by
  obtain ⟨inv, nd, all⟩ := flatTables_spec ns [] m ok (by simp) (by simp)
  have unique : ∀ p ∈ m, ∀ q ∈ m, p.1 = q.1 → p = q := nodup_key m nd
  have find : ∀ n ∈ ns, lookupFlat m (flatten n) = some n := by
    intro n mn
    have mem := all n mn
    obtain ⟨p, hp, hpe⟩ : ∃ p, m.find? (·.1 == flatten n) = some p ∧ p ∈ m ∧ p.1 = flatten n := by
      cases h : m.find? (·.1 == flatten n) with
      | none =>
        have := List.find?_eq_none.mp h _ mem
        simp at this
      | some p =>
        exact ⟨p, rfl, List.mem_of_find?_eq_some h, by simpa using List.find?_some h⟩
    simp only [lookupFlat, hp, Option.map_some]
    exact congrArg some (congrArg Prod.snd (unique p hpe.1 _ mem hpe.2))
  refine ⟨fun a ma b mb e => ?_, fun cat n mn => by simp [find n mn]⟩
  have := find a ma
  rw [e, find b mb] at this
  exact (Option.some.inj this).symm

/-- VP-08.O1 negative control: flattening alone merges names, so the clash
    check is needed. -/
theorem flatten_clash :
    flatten "a.b".toList = flatten "a__b".toList ∧ flatten "T".toList = flatten "t".toList ∧
    flatTables ["a.b".toList, "a__b".toList] [] = none := by
  decide

#print axioms flat_injective
#print axioms flatten_clash

/-! Part 4: `prove_equivalent_with_backend`. -/

inductive Backend
  | auto
  | algebraic
  | sqlsolver
  | z3
deriving DecidableEq

inductive Status
  | proven
  | notEquivalent
  | provenConditionally
  | unknown
deriving DecidableEq

structure Res where
  status : Status
  method : Option String
  assumptions : List String
  reason : String

def unknown (why : String) : Res := ⟨.unknown, none, [], why⟩

def sqlsolverAssumptions : List String :=
  ["proved by SQLSolver under bag semantics with the declared schema",
   "column types come from the schema; columns without a type are treated as INT",
   "runtime errors (division by zero, overflow, failed casts) are not modeled"]

/-- `run_sqlsolver` once it has a runtime: translation, then the verdict. -/
def runSolver (translated : Bool) (words : List String) : Res :=
  if !translated then unknown "cannot translate for SQLSolver"
  else if solverVerdict words then ⟨.proven, some "sqlsolver", sqlsolverAssumptions, "SQLSolver proved the queries equivalent"⟩
  else unknown "SQLSolver result"

/-- What the route reads, each an already computed outcome. -/
structure Inputs where
  pair : Bool
  dynamic : Bool
  parsed : Bool
  /-- `external_input_refusal`. -/
  refusal : Option Res
  /-- `prove_queries_for_fallback`: the native result and whether fallback is allowed. -/
  native : Res × Bool
  /-- `dynamic_identity`. -/
  identity : Res
  schema : Bool
  translated : Bool
  words : List String
  /-- `prove_equivalent_z3`. -/
  z3 : Res

def solverStep (i : Inputs) : Res :=
  if i.schema then runSolver i.translated i.words else unknown "SQLSolver needs a schema"

/-- The native result unless SQLSolver proves the pair. -/
def merge (first second : Res) : Res :=
  match second.status with
  | .proven => second
  | _ => { first with reason := first.reason ++ "; SQLSolver: " ++ second.reason }

/-- `prove_equivalent_with_backend`, in its order of checks. -/
def route (b : Backend) (i : Inputs) : Res :=
  match b, i.pair, i.dynamic, i.parsed with
  | .z3, _, _, _ => i.z3
  | _, false, _, _ => unknown "SQLX pairing failed"
  | .sqlsolver, true, true, _ => unknown "dynamic SQLX"
  | _, true, _, false => unknown "does not parse"
  | _, true, true, true => i.identity
  | .sqlsolver, true, false, true => i.refusal.getD (solverStep i)
  | .algebraic, true, false, true => i.native.1
  | .auto, true, false, true => if i.native.2 then merge i.native.1 (solverStep i) else i.native.1

theorem runSolver_proven {t : Bool} {w : List String} (h : (runSolver t w).status = .proven) :
    t = true ∧ solverVerdict w = true ∧ runSolver t w =
      ⟨.proven, some "sqlsolver", sqlsolverAssumptions, "SQLSolver proved the queries equivalent"⟩ := by
  unfold runSolver at h ⊢
  cases t <;> cases v : solverVerdict w <;> simp_all [unknown]

theorem solverStep_proven {i : Inputs} (h : (solverStep i).status = .proven) :
    i.schema = true ∧ solverVerdict i.words = true ∧
      (solverStep i).method = some "sqlsolver" ∧ (solverStep i).assumptions = sqlsolverAssumptions := by
  unfold solverStep at h ⊢
  cases s : i.schema
  · simp [s, unknown] at h
  · simp only [s, if_true] at h ⊢
    obtain ⟨_, v, e⟩ := runSolver_proven h
    exact ⟨trivial, v, by rw [e], by rw [e]⟩

theorem merge_proven {f s : Res} (h : (merge f s).status = .proven) :
    (s.status = .proven ∧ merge f s = s) ∨ f.status = .proven := by
  unfold merge at h ⊢
  cases e : s.status <;> simp_all

/-- proof.backend: the Z3 selection reports only Z3's result. -/
theorem z3_only (i : Inputs) : route .z3 i = i.z3 := by
  obtain ⟨pr, dy, pa⟩ := i
  cases pr <;> cases dy <;> cases pa <;> rfl

/-- proof.backend: an algebraic success comes from the native prover. -/
theorem algebraic_native (i : Inputs) (h : (route .algebraic i).status = .proven) :
    route .algebraic i = i.native.1 ∨ route .algebraic i = i.identity := by
  obtain ⟨pr, dy, pa⟩ := i
  cases pr <;> cases dy <;> cases pa <;> simp_all [route, unknown]

/-- proof.backend and VP-08: a SQLSolver selection never succeeds through
    the native prover or on dynamic SQLX. A success passed both controls and
    carries exactly the three SQLSolver assumptions, so assumptions of the
    native input checks are not carried. -/
theorem sqlsolver_only (i : Inputs) (refused : ∀ r, i.refusal = some r → r.status ≠ .proven)
    (h : (route .sqlsolver i).status = .proven) :
    i.dynamic = false ∧ i.schema = true ∧ solverVerdict i.words = true ∧
    (route .sqlsolver i).method = some "sqlsolver" ∧
    (route .sqlsolver i).assumptions = sqlsolverAssumptions := by
  obtain ⟨pr, dy, pa, rf⟩ := i
  cases pr <;> cases dy <;> cases pa <;> simp only [route, unknown] at h ⊢
  all_goals first | exact absurd h (by decide) | skip
  cases rf with
  | some x => exact absurd h (refused x rfl)
  | none =>
    simp only [Option.getD_none] at h ⊢
    obtain ⟨a, b, c, e⟩ := solverStep_proven h
    exact ⟨trivial, a, b, c, e⟩

/-- The native fallback flag: only an unproven, unrefuted native result may
    fall back (a premise from `prove_queries_for_fallback`). -/
def FallbackOnlyOpen (i : Inputs) : Prop :=
  i.native.2 = true → i.native.1.status = .unknown ∨ i.native.1.status = .provenConditionally

/-- proof.backend and VP-08: under `auto`, a success is the native success
    with its own assumptions, the dynamic identity result, or a SQLSolver
    success reached only through an allowed fallback, with the SQLSolver
    assumptions. A native refutation is returned unchanged. -/
theorem auto_route (i : Inputs) (fallback : FallbackOnlyOpen i) :
    ((route .auto i).status = .proven →
      route .auto i = i.native.1 ∨ route .auto i = i.identity ∨
      (i.native.2 = true ∧ i.schema = true ∧ solverVerdict i.words = true ∧
        (route .auto i).method = some "sqlsolver" ∧
        (route .auto i).assumptions = sqlsolverAssumptions)) ∧
    (i.pair = true → i.parsed = true → i.dynamic = false →
      i.native.1.status = .notEquivalent → route .auto i = i.native.1) := by
  obtain ⟨pr, dy, pa, rf, ⟨nat, allow⟩⟩ := i
  simp only [FallbackOnlyOpen] at fallback
  constructor
  · intro h
    cases pr <;> cases dy <;> cases pa <;> simp only [route, unknown] at h ⊢
    all_goals first | exact absurd h (by decide) | exact Or.inr (Or.inl trivial) | skip
    cases allow
    · simp
    · simp only [if_true] at h ⊢
      rcases merge_proven h with ⟨s, e⟩ | f
      · obtain ⟨a, b, c, d⟩ := solverStep_proven s
        rw [e]
        exact Or.inr (Or.inr ⟨trivial, a, b, c, d⟩)
      · rcases fallback rfl with x | x <;> rw [f] at x <;> cases x
  · intro a p d r
    simp only at a p d r
    subst a p d
    cases allow
    · rfl
    · rcases fallback rfl with x | x <;> rw [r] at x <;> cases x

#print axioms runSolver_proven
#print axioms solverStep_proven
#print axioms z3_only
#print axioms algebraic_native
#print axioms sqlsolver_only
#print axioms auto_route

end ExternalBackends
