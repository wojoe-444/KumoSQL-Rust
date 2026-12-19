import RustExternal

/-!
VP-09.O2 over the generated projection of the FROM clauses Z3's encoder
accepts (--external, RustExternal.lean).

`encode` encodes both queries with one encoder: `side` reads each query and
`add_source` records its FROM tables, and `encode` refuses the pair unless the
two table lists are equal. `side_plain` shows that a side `side` accepts is a
single SELECT of the shape BigQuery's inner-join semantics covers, over base
tables read as written, combined by commas and INNER or CROSS joins without
NATURAL or USING, with `tables` the tables of that FROM clause in order.
`z3_bags` then shows that the agreement a Proven `prove_equivalent_z3`
establishes on every interpretation (VP-09.O3) gives the same result bag, or
an error from both queries. It rests on BigQuery's semantics for such a
SELECT (`joins`) and on the encoding's meaning for one row combination
(`encoding`, VP-09.O1). `PlainShape` and `plainFrom` are written here, apart
from the translation, so that a change to a translated guard breaks
`side_plain`.
-/
namespace RustExternal

/-- The query shape the joins primitive covers: one SELECT, with no WITH,
    ORDER BY, LIMIT, pipe operator, DISTINCT, SELECT AS, GROUP BY, HAVING,
    QUALIFY or WINDOW clause. -/
def PlainShape (s : Shape) : Prop :=
  s.withSome = false ∧ s.orderByEmpty = true ∧ s.limitSome = false ∧ s.pipe = false ∧
    s.single = true ∧ s.distinct = false ∧ s.selectAsSome = false ∧ s.groupBySome = false ∧
    s.havingSome = false ∧ s.qualifySome = false ∧ s.windowEmpty = true

/-- A base table read as written (no FOR SYSTEM_TIME AS OF, no TABLESAMPLE):
    its key. -/
def plainFactor : Factor → Option String
  | .table key false false => some key
  | _ => none

/-- A join BigQuery evaluates as a filtered product: INNER or CROSS, not
    NATURAL, without USING, of a base table read as written. -/
def plainJoin (j : Join) : Option String :=
  if (j.kind = .inner ∨ j.kind = .cross) ∧ j.natural = false ∧ j.constraint ≠ .using then
    plainFactor j.relation
  else none

/-- The tables of a FROM clause the joins primitive covers, in order: each
    comma-separated item, then the items it joins. -/
def plainFrom : List Twj → Option (List String)
  | [] => some []
  | t :: ts =>
    match plainFactor t.relation, t.joins.mapM plainJoin, plainFrom ts with
    | some key, some keys, some rest => some (key :: keys ++ rest)
    | _, _, _ => none

theorem source_plain {f : Factor} {k : String} (h : source f = some k) :
    plainFactor f = some k := by
  cases f with
  | table key st sa => cases st <;> cases sa <;> simp_all [source, plainFactor]
  | other => simp [source] at h

theorem joined_plain {j : Join} {k : String} (h : joined j = some k) : plainJoin j = some k := by
  obtain ⟨kind, nat, rel, con⟩ := j
  cases hs : source rel with
  | none => cases kind <;> cases nat <;> cases con <;> simp [joined, hs] at h
  | some key =>
    have p := source_plain hs
    cases kind <;> cases nat <;> cases con <;> simp [joined, hs] at h <;> simp [plainJoin, p, h]

theorem mapM_joined : ∀ (js : List Join) (ks : List String),
    js.mapM joined = some ks → js.mapM plainJoin = some ks
  | [], ks, h => by simpa using h
  | j :: js, ks, h => by
    simp only [List.mapM_cons] at h ⊢
    cases hj : joined j with
    | none => simp [hj] at h
    | some k =>
      cases hs : js.mapM joined with
      | none => simp [hj, hs] at h
      | some rest =>
        simp only [hj, hs, Option.bind_eq_bind, Option.bind_some, Option.pure_def,
          Option.some.injEq] at h
        subst h
        simp [joined_plain hj, mapM_joined js rest hs]

theorem fromTables_plain : ∀ (f : List Twj) (ts : List String),
    fromTables f = some ts → plainFrom f = some ts
  | [], ts, h => by simpa [fromTables, plainFrom] using h
  | t :: f, ts, h => by
    simp only [fromTables] at h
    split at h
    · rename_i key keys rest hk hj hr
      cases h
      simp [plainFrom, source_plain hk, mapM_joined _ _ hj, fromTables_plain f rest hr]
    · cases h

/-- What `side` accepts is a query of the shape the joins primitive covers,
    with a nonempty FROM clause whose tables, in order, are `tables`. -/
theorem side_plain {s : Shape} {f : List Twj} {ts : List String} (h : side s f = some ts) :
    PlainShape s ∧ f ≠ [] ∧ plainFrom f = some ts := by
  obtain ⟨w, o, l, p, one, d, a, g, hv, q, win⟩ := s
  simp only [side] at h
  cases w <;> cases o <;> cases l <;> cases p <;> cases one <;> cases d <;> cases a <;>
    cases g <;> cases hv <;> cases q <;> cases win <;> simp at h
  cases f with
  | nil => simp at h
  | cons t f => exact ⟨by simp [PlainShape], by simp, fromTables_plain _ _ (by simpa using h)⟩

/-- Every combination of one row of each table, in FROM order. -/
def combos {Row : Type} (rowsOf : String → List Row) : List String → List (List Row)
  | [] => [[]]
  | t :: ts => (rowsOf t).flatMap fun row => (combos rowsOf ts).map (row :: ·)

/-- A query's answer over combinations: an error if the evaluation of some
    combination errs, otherwise the output rows of the combinations kept.
    `sem c` is none for an error, `some none` for a combination not kept. -/
def run {Row Out : Type} (sem : List Row → Option (Option Out)) (cs : List (List Row)) :
    Option (List Out) :=
  (cs.mapM sem).map (List.filterMap id)

/-- The same bag of rows, or an error from both. -/
def SameBag {Out : Type} : Option (List Out) → Option (List Out) → Prop
  | none, none => True
  | some a, some b => a.Perm b
  | _, _ => False

theorem sameBag_trans {Out : Type} {a b c : Option (List Out)} (x : SameBag a b)
    (y : SameBag b c) : SameBag a c := by
  cases a <;> cases b <;> cases c <;> simp_all [SameBag]
  exact x.trans y

theorem sameBag_symm {Out : Type} {a b : Option (List Out)} (x : SameBag a b) : SameBag b a := by
  cases a <;> cases b <;> simp_all [SameBag]
  exact x.symm

theorem mapM_congr' {α β : Type} {f g : α → Option β} :
    ∀ cs : List α, (∀ c ∈ cs, f c = g c) → cs.mapM f = cs.mapM g
  | [], _ => rfl
  | c :: cs, h => by
    simp only [List.mapM_cons, h c (by simp), mapM_congr' cs (fun x m => h x (by simp [m]))]

theorem sameTables_eq {lt rt : List String} (h : sameTables lt rt = true) : lt = rt := by
  simp only [sameTables] at h
  split at h
  · cases h
  · rename_i g
    simpa using g

/-- VP-09.O2: when Z3's encoder accepted both queries, they read the same
    tables in the same order, and on every interpretation in the row domain
    nothing lazy overflows, the queries overflow alike and, where neither
    does, they keep the row alike and compute the same output (what a Proven
    `prove_equivalent_z3` establishes, VP-09.O3), then BigQuery returns the
    same bag of rows for both, or an error for both. -/
theorem z3_bags {Q Row Out Env : Type} (shape : Q → Shape) (from_ : Q → List Twj)
    (path : Q → Bool) (rowsOf : String → List Row) (answer : Q → Option (List Out))
    (sem : Q → List Row → Option (Option Out)) (Dom : Env → Prop)
    (lazyF errL errR agreeF : Env → Bool) (l r : Q) (lt rt : List String)
    (joins : ∀ q ts, PlainShape (shape q) → from_ q ≠ [] → plainFrom (from_ q) = some ts →
      path q = false → SameBag (answer q) (run (sem q) (combos rowsOf ts)))
    (encoding : ∀ c ∈ combos rowsOf lt, ∃ env, Dom env ∧ (lazyF env = false →
      (errL env = true ↔ sem l c = none) ∧ (errR env = true ↔ sem r c = none) ∧
      (errL env = false → errR env = false → (agreeF env = true ↔ sem l c = sem r c)))) :
    side (shape l) (from_ l) = some lt → side (shape r) (from_ r) = some rt →
      sameTables lt rt = true → path l = false → path r = false →
      (∀ env, Dom env → lazyF env = false ∧ errL env = errR env ∧
        (errL env = false → errR env = false → agreeF env = true)) →
      SameBag (answer l) (answer r) := by
  intro hl hr same pl pr facts
  obtain ⟨sl, nl, fl⟩ := side_plain hl
  obtain ⟨sr, nr, fr⟩ := side_plain hr
  have e := sameTables_eq same
  subst e
  have bl := joins l lt sl nl fl pl
  have br := joins r lt sr nr fr pr
  have runs : run (sem l) (combos rowsOf lt) = run (sem r) (combos rowsOf lt) := by
    unfold run
    rw [mapM_congr' _ fun c m => ?_]
    obtain ⟨env, d, enc⟩ := encoding c m
    obtain ⟨nolazy, errs, agree⟩ := facts env d
    obtain ⟨el, er, ag⟩ := enc nolazy
    cases h : errL env
    · have h' : errR env = false := errs ▸ h
      exact (ag h h').mp (agree h h')
    · have h' : errR env = true := errs ▸ h
      rw [el.mp h, er.mp h']
  rw [runs] at bl
  exact sameBag_trans bl (sameBag_symm br)

/-- VP-09.O2 negative control: `plainFrom` reads the tables of a FROM
    clause in order, so the same tables in another order are other
    combinations, and `sameTables` refuses them. -/
theorem order_matters : sameTables ["a", "b"] ["b", "a"] = false := by decide

#print axioms side_plain
#print axioms z3_bags
#print axioms order_matters

end RustExternal
