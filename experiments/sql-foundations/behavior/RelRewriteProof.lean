import CanonicalProof

/- Relational rewrites of canonical.rs that CanonicalProof leaves out
   (VP-03.O10): merging derived tables (R-REL-05, R-REL-06), moving a
   projection into an ordered LIMIT (R-REL-07), removing identity projections
   (R-REL-08), what EXISTS selects and folding EXISTS and IN over provably
   empty queries (R-REL-09), and pruning unused UNION ALL columns (R-REL-17).

   Bags are lists; most results hold as list equalities, so they keep both
   multiplicity and order. Each rewrite is stated with the conditions Rust
   checks before applying it, and a negative control shows that a dropped
   condition changes the result. Rows and projections are abstract; the AST
   recognition of each shape, expression normalization and evaluation errors
   outside the modeled cannot_fail checks (X-01) stay trusted. -/
namespace RelRewrite

variable {α β γ ι ω : Type}

/- R-REL-05 (absorb_one with mergeable or mergeable_joined). The derived
   table `(SELECT e₁ AS c₁, ... FROM inner WHERE p) AS d` is read by a
   select whose FROM list is `as, d, bs`. Rust merges it when the derived
   select is plain (no DISTINCT, grouping, HAVING, QUALIFY, window,
   aggregate, ORDER BY or LIMIT) and every read of `d.cᵢ` can be replaced by
   `eᵢ`: the inner FROM items take the place of `d` and `p` joins the outer
   WHERE. -/

/-- The rows of a comma-separated FROM list with the derived table in the
    middle, in SQL's nested-loop order. -/
def prod3 (as : List α) (ds : List β) (bs : List γ) : List (α × β × γ) :=
  as.flatMap fun a => ds.flatMap fun d => bs.map fun b => (a, d, b)

/-- A plain derived select: the rows of its FROM that pass its WHERE, through
    its projection. -/
def plain (p : ι → Bool) (proj : ι → β) (inner : List ι) : List β :=
  (inner.filter p).map proj

/-- Everything the outer select does after its FROM (WHERE `w`, then the
    per-row values that grouping, aggregates, HAVING, windows, DISTINCT,
    ORDER BY and LIMIT consume) is determined by the list of rows passing `w`
    seen through `view`; the merge keeps that list exactly. -/
theorem merge (w : α × β × γ → Bool) (view : α × β × γ → ω) (p : ι → Bool) (proj : ι → β)
    (as : List α) (inner : List ι) (bs : List γ) :
    ((prod3 as (plain p proj inner) bs).filter w).map view =
      ((prod3 as inner bs).filter fun x => w (x.1, proj x.2.1, x.2.2) && p x.2.1).map
        fun x => view (x.1, proj x.2.1, x.2.2) := by
  induction as with
  | nil => rfl
  | cons a as ih =>
    simp only [prod3, List.flatMap_cons, List.filter_append, List.map_append] at ih ⊢
    rw [ih]
    congr 1
    clear ih
    induction inner with
    | nil => rfl
    | cons i is ih =>
      simp only [plain, List.filter_cons] at ih ⊢
      by_cases hp : p i = true
      · simp only [hp, if_true, List.map_cons, List.flatMap_cons, List.filter_append,
          List.map_append]
        rw [ih, List.filter_map, List.map_map, List.filter_map, List.map_map]
        simp [Function.comp_def, hp]
      · have hp' : p i = false := by simpa using hp
        simp only [hp', Bool.false_eq_true, if_false, List.flatMap_cons, List.filter_append,
          List.map_append]
        rw [ih, List.filter_map]
        simp [hp']

/-- Any computation of the outer select over the rows it reads agrees. -/
theorem merge_query {Out : Type} (consume : List ω → Out) (w : α × β × γ → Bool)
    (view : α × β × γ → ω) (p : ι → Bool) (proj : ι → β) (as : List α) (inner : List ι)
    (bs : List γ) :
    consume (((prod3 as (plain p proj inner) bs).filter w).map view) =
      consume (((prod3 as inner bs).filter fun x => w (x.1, proj x.2.1, x.2.2) && p x.2.1).map
        fun x => view (x.1, proj x.2.1, x.2.2)) := by
  rw [merge]

/-- Negative control: a DISTINCT derived table cannot merge, since the merged
    select reads both duplicates. -/
theorem merge_distinct_counterexample :
    ((prod3 [()] (CanonicalForm.distinct ([1, 1] : List Nat)) [()]).filter fun _ => true).length = 1 ∧
      ((prod3 [()] ([1, 1] : List Nat) [()]).filter fun _ => true).length = 2 := by
  decide

/-- Negative control: a derived table with a LIMIT cannot merge, since the
    outer WHERE would run before the LIMIT. -/
theorem merge_limit_counterexample :
    (([1, 2] : List Nat).take 1).filter (· == 2) = [] ∧
      (([1, 2] : List Nat).filter (· == 2)).take 1 = [2] := by
  decide

/-- A window or aggregate computed over the whole input, as COUNT(*) OVER ()
    does. -/
def withCount (rows : List Nat) : List (Nat × Nat) := rows.map fun r => (r, rows.length)

/-- Negative control: a derived table with a window cannot merge, since the
    window would see only the rows the outer WHERE keeps. -/
theorem merge_window_counterexample :
    (withCount [1, 2]).filter (fun x => x.1 == 1) = [(1, 2)] ∧
      withCount ([1, 2].filter (· == 1)) = [(1, 1)] := by
  decide

/- R-REL-06 (absorb_join_operand). A derived operand of a chain of INNER and
   LEFT joins that selects from one table merges into the chain: as the
   null-supplied side of a LEFT JOIN its filter joins the ON condition and
   its columns must be plain columns; as the first, preserved operand its
   filter joins WHERE. RIGHT and FULL joins are refused. -/

/-- LEFT JOIN: the matching right rows, or one NULL-extended row. -/
def leftJoin (on : α → β → Bool) (ls : List α) (rs : List β) : List (α × Option β) :=
  ls.flatMap fun l =>
    match rs.filter (on l) with
    | [] => [(l, none)]
    | ms => ms.map fun r => (l, some r)

private theorem match_map (l : α) (f : ι → β) (xs : List ι) :
    (match xs.map f with
      | [] => [(l, none)]
      | ms => ms.map fun r => (l, some r)) =
      (match xs with
        | [] => [(l, none)]
        | ms => ms.map fun r => (l, some r)).map fun (x : α × Option ι) => (x.1, x.2.map f) := by
  cases xs with
  | nil => rfl
  | cons x xs => simp

/-- The null-supplied side: `l LEFT JOIN (SELECT ... FROM t WHERE p) d ON c`
    pairs each left row with the same matches, up to the projection, as
    `l LEFT JOIN t ON c AND p`. -/
theorem right_merge (on : α → β → Bool) (p : ι → Bool) (proj : ι → β) (ls : List α)
    (rs : List ι) :
    leftJoin on ls (plain p proj rs) =
      (leftJoin (fun l i => on l (proj i) && p i) ls rs).map fun x => (x.1, x.2.map proj) := by
  induction ls with
  | nil => rfl
  | cons l ls ih =>
    simp only [leftJoin, List.flatMap_cons, List.map_append] at ih ⊢
    rw [ih]
    congr 1
    have : (plain p proj rs).filter (on l) = (rs.filter fun i => on l (proj i) && p i).map proj := by
      simp only [plain, List.filter_map, List.filter_filter]
      rfl
    rw [this, match_map]

abbrev Row := Nat → Option Int

/-- The row an outer expression reads through the null-supplied alias: all
    NULL on a NULL-extended row. -/
def fill : Option Row → Row := fun o c => o.bind (· c)

/-- A derived column `e` reads NULL on a NULL-extended row of the derived
    table; after the merge the outer query evaluates `e` itself on the
    NULL-extended table row. They agree for every row exactly when `e` is NULL
    on the all-NULL row, as a plain column is. -/
theorem fill_read (e : Row → Option Int) (strict : e (fun _ => none) = none) (o : Option Row) :
    o.bind e = e (fill o) := by
  cases o with
  | none => exact strict.symm
  | some r => rfl

theorem plain_column_strict (k : Nat) : (fun r : Row => r k) (fun _ => none) = none := rfl

/-- Negative control: a computed column such as COALESCE(x, 0) reads 0 after
    the merge where the derived table supplied NULL. -/
theorem computed_column_counterexample :
    let e : Row → Option Int := fun r => some ((r 0).getD 0)
    (none : Option Row).bind e = none ∧ e (fill none) = some 0 := by
  decide

/-- A filter on a column the rows keep commutes with any step that keeps that
    column, as each later INNER or LEFT join keeps its preserved row. -/
theorem filter_through {δ ε κ : Type} (key₁ : δ → κ) (key₂ : ε → κ) (p : κ → Bool)
    (f : δ → List ε) (keep : ∀ x, ∀ y ∈ f x, key₂ y = key₁ x) :
    ∀ xs : List δ, (xs.flatMap f).filter (fun y => p (key₂ y)) =
      (xs.filter fun x => p (key₁ x)).flatMap f
  | [] => rfl
  | x :: xs => by
    simp only [List.flatMap_cons, List.filter_append, List.filter_cons]
    rw [filter_through key₁ key₂ p f keep xs]
    by_cases h : p (key₁ x) = true
    · simp only [h, if_true, List.flatMap_cons]
      congr 1
      exact List.filter_eq_self.mpr fun y hy => by rw [keep x y hy]; exact h
    · have h' : p (key₁ x) = false := by simpa using h
      simp only [h', Bool.false_eq_true, if_false]
      rw [List.filter_eq_nil_iff.mpr fun y hy => by rw [keep x y hy, h']; decide]
      rfl

theorem left_keeps (on : α → β → Bool) (rs : List β) :
    ∀ l, ∀ y ∈ (fun l => match rs.filter (on l) with
        | [] => [(l, none)]
        | ms => ms.map fun r => (l, some r)) l, y.1 = l := by
  intro l y h
  simp only at h
  split at h
  · simp only [List.mem_singleton] at h; rw [h]
  · simp only [List.mem_map] at h
    obtain ⟨_, _, rfl⟩ := h
    rfl

/-- The preserved side: `(SELECT ... FROM t WHERE p) d LEFT JOIN r ON c` keeps
    the rows of `t LEFT JOIN r ON c` that pass `p`, as the merged WHERE does. -/
theorem preserved_merge (on : β → γ → Bool) (p : ι → Bool) (proj : ι → β) (ls : List ι)
    (rs : List γ) :
    leftJoin on (plain p proj ls) rs =
      ((leftJoin (fun i r => on (proj i) r) ls rs).filter fun x => p x.1).map
        fun x => (proj x.1, x.2) := by
  unfold leftJoin
  rw [filter_through (fun i => i) Prod.fst p _ (left_keeps _ rs)]
  induction ls with
  | nil => rfl
  | cons i is ih =>
    simp only [plain, List.filter_cons] at ih ⊢
    by_cases hp : p i = true
    · simp only [hp, if_true, List.map_cons, List.flatMap_cons, List.map_append]
      rw [ih]
      congr 1
      cases rs.filter (on (proj i)) with
      | nil => rfl
      | cons r rs' => simp
    · have hp' : p i = false := by simpa using hp
      simp only [hp', Bool.false_eq_true, if_false]
      exact ih

/-- Negative control: the filter of a null-supplied operand cannot move to
    WHERE, as it would for a preserved operand, because a left row whose only
    candidate fails it loses its NULL-extended row. This is also why derived
    operands of RIGHT and FULL joins stay in place. -/
theorem right_filter_in_where_counterexample :
    let on : Nat → Nat → Bool := fun _ _ => true
    let p : Nat → Bool := fun r => r == 1
    leftJoin on [0] ([2].filter p) = [(0, none)] ∧
      (leftJoin on [0] [2]).filter (fun x => x.2.any p) = [] := by
  decide

/- R-REL-07 (merge_limited_projection). `SELECT f(a.x) FROM (SELECT ... FROM t
   WHERE p ORDER BY k LIMIT n OFFSET m) a` becomes `SELECT f(t.x) FROM t WHERE p
   ORDER BY k LIMIT n OFFSET m` when the outer select only projects (no
   filter, grouping, DISTINCT or ordering of its own) and the inner ORDER BY
   reads table columns rather than output names. -/

/-- The inner select: WHERE, ORDER BY on the table rows, OFFSET, LIMIT and
    the projection. -/
structure Limited (ι β : Type) where
  keep : ι → Bool
  le : ι → ι → Bool
  offset : Nat
  count : Nat
  proj : ι → β

def Limited.eval (q : Limited ι β) (rows : List ι) : List β :=
  (((CanonicalForm.sort q.le (rows.filter q.keep)).drop q.offset).take q.count).map q.proj

/-- The outer select: an optional WHERE, DISTINCT and a row-wise projection. -/
structure Outer (β ω : Type) where
  filter : Option (β → Bool)
  distinct : Bool
  proj : β → ω

def Outer.eval [BEq ω] (o : Outer β ω) (xs : List β) : List ω :=
  let out := (match o.filter with
    | some f => xs.filter f
    | none => xs).map o.proj
  if o.distinct then CanonicalForm.distinct out else out

/-- The rewrite: the outer projection replaces the inner one. -/
def mergeLimited (o : Outer β ω) (q : Limited ι β) : Limited ι ω :=
  { keep := q.keep, le := q.le, offset := q.offset, count := q.count, proj := o.proj ∘ q.proj }

/-- An outer select that only projects reads the same rows from the merged
    ordered LIMIT. -/
theorem limited_projection [BEq ω] (o : Outer β ω) (q : Limited ι β)
    (no_filter : o.filter = none) (no_distinct : o.distinct = false) (rows : List ι) :
    o.eval (q.eval rows) = (mergeLimited o q).eval rows := by
  simp only [Outer.eval, Limited.eval, mergeLimited, no_filter, no_distinct, List.map_map,
    Bool.false_eq_true, if_false]

/-- Negative control: an outer WHERE would run before the LIMIT once merged. -/
theorem limited_filter_counterexample :
    let q : Limited Nat Nat := ⟨fun _ => true, fun a b => decide (a ≤ b), 0, 1, id⟩
    let o : Outer Nat Nat := ⟨some (· == 2), false, id⟩
    o.eval (q.eval [1, 2]) = [] ∧
      ({ q with keep := fun x => q.keep x && (x == 2) } : Limited Nat Nat).eval [1, 2] = [2] := by
  decide

/-- Negative control: an outer DISTINCT would run before the LIMIT once
    merged. -/
theorem limited_distinct_counterexample :
    let q : Limited Nat Nat := ⟨fun _ => true, fun a b => decide (a ≤ b), 0, 2, id⟩
    let o : Outer Nat Nat := ⟨none, true, id⟩
    o.eval (q.eval [1, 1, 2]) = [1] ∧
      (CanonicalForm.distinct (CanonicalForm.sort q.le [1, 1, 2])).take 2 = [1, 2] := by
  decide

/-- Negative control: an inner ORDER BY on an output name would, after the
    merge, sort by the outer expression that now carries that name. -/
theorem limited_output_name_counterexample :
    let inner : Nat → Nat := id
    let outer : Nat → Nat := fun x => 10 - x
    ((CanonicalForm.sort (fun a b => decide (inner a ≤ inner b)) [2, 1]).take 1).map
        (outer ∘ inner) = [9] ∧
      ((CanonicalForm.sort (fun a b => decide (outer (inner a) ≤ outer (inner b))) [2, 1]).take
        1).map (outer ∘ inner) = [8] := by
  decide

/- R-REL-08 (identity_inner). `SELECT a.c₁ AS c₁, ..., a.cₙ AS cₙ FROM (q) AS a`
   is `q` when the items name every output column of `q` in order, under the
   same names, and those names are distinct (`SELECT *` reads them in order
   by definition), and `q` is not a value table. A row is a list of named
   cells, so value tables are outside the model: `SELECT AS STRUCT` and
   `SELECT AS VALUE` return one STRUCT column, which reading its fields turns
   into several. Rust kept no such guard and proved `SELECT d.x, d.y FROM
   (SELECT AS STRUCT ...) AS d` equal to the bare value-table query;
   identity_inner now keeps the projection over a value table or a pipe
   query (an_identity_projection_over_a_value_table_is_kept). -/

def lookup {V : Type} (r : List (String × V)) (c : String) : Option V :=
  (r.find? (·.1 == c)).map (·.2)

/-- An explicit projection: each item reads a column and names the output. -/
def project {V : Type} (items : List (String × String)) (r : List (String × V)) :
    List (String × Option V) :=
  items.map fun i => (i.2, lookup r i.1)

private theorem project_skip {V : Type} (c : String) (v : V) (rest : List (String × V)) :
    ∀ items : List (String × String), (∀ i ∈ items, i.1 ≠ c) →
      project items ((c, v) :: rest) = project items rest := by
  intro items h
  unfold project
  apply List.map_congr_left
  intro i m
  have ne : (c == i.1) = false := by simpa using fun e : c = i.1 => h i m e.symm
  simp [lookup, ne]

/-- Reading every column once, in order, by a unique name returns the row. -/
theorem identity {V : Type} : ∀ (r : List (String × V)), (r.map (·.1)).Nodup →
    project ((r.map (·.1)).map fun c => (c, c)) r = r.map fun x => (x.1, some x.2)
  | [], _ => rfl
  | (c, v) :: rest, nd => by
    simp only [List.map_cons, List.nodup_cons] at nd ⊢
    have head : lookup ((c, v) :: rest) c = some v := by simp [lookup]
    have tail := project_skip c v rest ((rest.map (·.1)).map fun c => (c, c)) (by
      intro i m
      simp only [List.map_map, List.mem_map] at m
      obtain ⟨x, hx, rfl⟩ := m
      exact fun e => nd.1 (e ▸ List.mem_map_of_mem hx))
    simp only [project, List.map_cons] at tail ⊢
    rw [head, tail]
    have ih := identity rest nd.2
    simp only [project] at ih
    rw [ih]

/-- Negative control: with a repeated output name the projection reads the
    first column twice. -/
theorem identity_duplicate_counterexample :
    project [("x", "x"), ("x", "x")] [("x", 1), ("x", 2)] = [("x", some 1), ("x", some 1)] := by
  decide

/-- Negative control: the same columns in another order are another row
    shape. -/
theorem identity_order_counterexample :
    project [("y", "y"), ("x", "x")] [("x", 1), ("y", 2)] = [("y", some 2), ("x", some 1)] := by
  decide

/- R-REL-09 (norm_query at Pos::Exists, norm_expr, provably_empty). -/

/-- A select: the rows its WHERE keeps, then either one row per kept row or,
    for an aggregate without GROUP BY, one grand-total row. -/
structure Sel (ρ β : Type) where
  keep : ρ → Bool
  grandTotal : Bool
  out : List ρ → β

def Sel.eval (s : Sel ρ β) (rows : List ρ) : List β :=
  if s.grandTotal then [s.out (rows.filter s.keep)]
  else (rows.filter s.keep).map fun r => s.out [r]

/-- EXISTS selects 1: without an aggregate (or DISTINCT, grouping, HAVING,
    QUALIFY or window, which Rust also refuses) the select list does not
    change whether a row exists. -/
theorem exists_select_one (s : Sel ρ β) (plain : s.grandTotal = false) (rows : List ρ) :
    (s.eval rows).isEmpty = ((⟨s.keep, false, fun _ => 1⟩ : Sel ρ Nat).eval rows).isEmpty := by
  simp only [Sel.eval, plain, Bool.false_eq_true, if_false]
  cases rows.filter s.keep <;> rfl

/-- Negative control: an aggregate select always returns a row, so
    `EXISTS (SELECT COUNT(*) FROM t WHERE FALSE)` is TRUE while
    `EXISTS (SELECT 1 FROM t WHERE FALSE)` is FALSE. -/
theorem exists_aggregate_counterexample :
    let total : Sel Nat Nat := ⟨fun _ => false, true, List.length⟩
    (total.eval [1, 2]).isEmpty = false ∧
      ((⟨total.keep, false, fun _ => 1⟩ : Sel Nat Nat).eval [1, 2]).isEmpty = true := by
  decide

/-- A WHERE clause: absent, a literal (FALSE, NULL or TRUE) or a predicate. -/
inductive Where (ρ : Type) where
  | absent
  | lit (v : Option Bool)
  | pred (f : ρ → Option Bool)

def Where.keeps : Where ρ → ρ → Bool
  | .absent, _ => true
  | .lit v, _ => v == some true
  | .pred f, r => f r == some true

/-- How a select forms its rows: none (per row, or one grand total when it
    aggregates or has HAVING), GROUP BY plain non-empty expressions,
    a grouping that adds a grand-total row (GROUP BY (), ROLLUP, CUBE,
    GROUPING SETS), or GROUP BY ALL, which groups by the projected
    non-aggregate columns and is a grand total without them. -/
inductive Grouping (ρ : Type) where
  | none
  | keys (k : ρ → Nat)
  | total (sets : List (ρ → Nat))
  | all (k : Option (ρ → Nat))

structure Select (ρ β : Type) where
  filter : Where ρ
  grouping : Grouping ρ
  aggregate : Bool
  having : Option (List ρ → Bool)
  out : List ρ → β

def groupBy (k : ρ → Nat) (rows : List ρ) : List (List ρ) :=
  (CanonicalForm.distinct (rows.map k)).map fun v => rows.filter (k · == v)

def Select.groups (s : Select ρ β) (kept : List ρ) : List (List ρ) :=
  match s.grouping with
  | .none => if s.aggregate || s.having.isSome then [kept] else kept.map ([·])
  | .keys k => groupBy k kept
  | .total sets => sets.flatMap (groupBy · kept) ++ [kept]
  | .all (some k) => groupBy k kept
  | .all none => [kept]

def Select.eval (s : Select ρ β) (rows : List ρ) : List β :=
  ((s.groups (rows.filter s.filter.keeps)).filter (s.having.getD fun _ => true)).map s.out

inductive Query (ρ β : Type) where
  | select (s : Select ρ β)
  | union (all : Bool) (a b : Query ρ β)
  | intersect (a b : Query ρ β)
  | except (a b : Query ρ β)

def Query.eval [BEq β] (rows : List ρ) : Query ρ β → List β
  | .select s => s.eval rows
  | .union all a b => if all then a.eval rows ++ b.eval rows
      else CanonicalForm.distinct (a.eval rows ++ b.eval rows)
  | .intersect a b => CanonicalForm.distinct ((a.eval rows).filter fun x => (b.eval rows).contains x)
  | .except a b => CanonicalForm.distinct ((a.eval rows).filter fun x => !(b.eval rows).contains x)

/-- select_empty: WHERE is literally FALSE or NULL and the select is not a
    grand total. -/
def Select.empty (s : Select ρ β) : Bool :=
  (match s.filter with
    | .lit v => v != some true
    | _ => false) &&
  (match s.grouping with
    | .none => !s.aggregate && s.having.isNone
    | .keys _ => true
    | .total _ => false
    | .all _ => false)

/-- set_expr_empty. -/
def Query.empty : Query ρ β → Bool
  | .select s => s.empty
  | .union _ a b => a.empty && b.empty
  | .intersect a b => a.empty || b.empty
  | .except a _ => a.empty

theorem distinct_nil [BEq α] : CanonicalForm.distinct ([] : List α) = [] := rfl

theorem filter_false (l : List α) : l.filter (fun _ => false) = [] :=
  List.filter_eq_nil_iff.mpr (by simp)

theorem select_empty (s : Select ρ β) (h : s.empty = true) (rows : List ρ) : s.eval rows = [] := by
  unfold Select.empty at h
  have kept : rows.filter s.filter.keeps = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro r _
    cases hf : s.filter with
    | lit v =>
      simp only [hf] at h
      cases v with
      | none => simp [Where.keeps]
      | some b => cases b <;> simp_all [Where.keeps]
    | absent => simp [hf] at h
    | pred _ => simp [hf] at h
  simp only [Select.eval, kept, Select.groups]
  cases hg : s.grouping with
  | none =>
    simp only [hg, Bool.and_eq_true, Bool.not_eq_true'] at h
    have hh : s.having.isSome = false := by
      cases e : s.having <;> simp_all
    simp [h.2.1, hh]
  | keys k => rfl
  | total _ => simp [hg] at h
  | all _ => simp [hg] at h

/-- provably_empty is sound: such a query returns no rows on any input. -/
theorem provably_empty [BEq β] (rows : List ρ) : ∀ q : Query ρ β, q.empty = true → q.eval rows = []
  | .select s, h => select_empty s h rows
  | .union all a b, h => by
    simp only [Query.empty, Bool.and_eq_true] at h
    simp only [Query.eval, provably_empty rows a h.1, provably_empty rows b h.2]
    cases all <;> rfl
  | .intersect a b, h => by
    simp only [Query.empty, Bool.or_eq_true] at h
    rcases h with ha | hb
    · simp [Query.eval, provably_empty rows a ha, distinct_nil]
    · simp [Query.eval, provably_empty rows b hb, filter_false, distinct_nil]
  | .except a _, h => by
    simp [Query.eval, provably_empty rows a h, distinct_nil]

/-- Negative control: a grand-total aggregate over WHERE FALSE returns one
    row, which is why select_empty excludes aggregates and HAVING. -/
theorem grand_total_counterexample :
    let s : Select Nat Nat := ⟨.lit (some false), .none, true, none, List.length⟩
    s.eval [1, 2] = [0] := by
  decide

/-- Negative control (R-EXPR-13, R-REL-09): `aggregate` is whether the select
    aggregates anywhere: its select list, ORDER BY, QUALIFY or a named window.
    `SELECT 1 FROM t ORDER BY COUNT(*)` is a grand total with one row whatever
    `t` holds, with or without WHERE FALSE, and so is `SELECT 1 FROM t WHERE
    FALSE QUALIFY MAX(COUNT(*)) OVER () >= 0`. Dropping that ORDER BY gives one
    row per row of `t`, so Rust keeps an ORDER BY that aggregates, and
    provably_empty refuses an aggregate in any of these clauses (regression
    test an_order_by_aggregate_keeps_the_grand_total). -/
theorem order_aggregate_counterexample :
    let ordered : Select Nat Nat := ⟨.absent, .none, true, none, fun _ => 1⟩
    let dropped : Select Nat Nat := ⟨.absent, .none, false, none, fun _ => 1⟩
    let empty : Select Nat Nat := ⟨.lit (some false), .none, true, none, fun _ => 1⟩
    ordered.eval [1, 2] = [1] ∧ dropped.eval [1, 2] = [1, 1] ∧ empty.eval [1, 2] = [1] := by
  decide

/-- The clauses of an ungrouped select that can hold an aggregate. Rust's
    `aggregate` is their disjunction: select_empty reads the select list,
    QUALIFY and named windows, and order_aggregates the ORDER BY. -/
structure AggregateIn where
  list : Bool
  order : Bool
  qualify : Bool
  window : Bool

def AggregateIn.any (c : AggregateIn) : Bool := c.list || c.order || c.qualify || c.window

/-- R-EXPR-13 as corrected: dropping an ORDER BY that holds no aggregate
    leaves the select, and so its rows, unchanged. -/
theorem order_drop_keeps_select {ρ β : Type} (c : AggregateIn) (h : c.order = false)
    (f : Where ρ) (out : List ρ → β) :
    (⟨f, .none, ({ c with order := false } : AggregateIn).any, none, out⟩ : Select ρ β) =
      ⟨f, .none, c.any, none, out⟩ := by
  cases c; simp_all [AggregateIn.any]

/-- R-REL-09 as corrected: an ungrouped select over WHERE FALSE is empty
    once none of its clauses aggregates. order_aggregate_counterexample is the
    control for a clause that does. -/
theorem ungrouped_empty {ρ β : Type} (c : AggregateIn) (h : c.any = false)
    (out : List ρ → β) (rows : List ρ) :
    (⟨.lit (some false), .none, c.any, none, out⟩ : Select ρ β).eval rows = [] :=
  select_empty _ (by simp [Select.empty, h]) rows

/-- Negative control: a grouping with a grand-total set returns a row on no
    input. -/
theorem grouping_total_counterexample :
    let s : Select Nat Nat := ⟨.lit none, .total [], false, none, List.length⟩
    s.eval [1, 2] = [0] := by
  decide

/-- Negative control: EXCEPT with an empty right side keeps its left side. -/
theorem except_right_counterexample :
    let l : Select Nat Nat := ⟨.absent, .none, false, none, List.length⟩
    let r : Select Nat Nat := ⟨.lit (some false), .none, false, none, List.length⟩
    (Query.except (.select l) (.select r)).eval [5] = [1] := by
  decide

/- Folding EXISTS and IN over a provably empty query. -/

def or3 : Option Bool → Option Bool → Option Bool
  | some true, _ => some true
  | _, some true => some true
  | some false, some false => some false
  | _, _ => none

def eq3 : Option Int → Option Int → Option Bool
  | some a, some b => some (a == b)
  | _, _ => none

def not3 : Option Bool → Option Bool := Option.map (!·)

/-- `x IN (values)` under three-valued logic. -/
def inValues (x : Option Int) (vs : List (Option Int)) : Option Bool :=
  vs.foldr (fun v acc => or3 (eq3 x v) acc) (some false)

/-- `x IN (subquery)`: `x` is evaluated first and a runtime error (none)
    propagates. -/
def inQuery (x : Option (Option Int)) (vs : List (Option Int)) : Option (Option Bool) :=
  x.map (inValues · vs)

/-- EXISTS over a provably empty query is FALSE. -/
theorem exists_empty [BEq β] (q : Query ρ β) (h : q.empty = true) (rows : List ρ) :
    (q.eval rows).isEmpty = true := by
  rw [provably_empty rows q h]
  rfl

/-- `x IN (q)` is FALSE and `x NOT IN (q)` is TRUE over a provably empty
    query, even when `x` is NULL, provided `x` cannot fail (cannot_fail). -/
theorem in_empty (q : Query ρ (Option Int)) (h : q.empty = true) (rows : List ρ)
    (v : Option Int) :
    inQuery (some v) (q.eval rows) = some (some false) ∧
      (inQuery (some v) (q.eval rows)).map not3 = some (some true) := by
  rw [provably_empty rows q h]
  exact ⟨rfl, rfl⟩

/-- Negative control: an operand that can fail raises its error, which the
    folded FALSE would hide. -/
theorem in_error_counterexample : inQuery none [] ≠ some (some false) := by decide

/-- Contrast: over a non-empty query a NULL operand gives NULL, so only
    emptiness lets the fold ignore the operand. -/
theorem null_in_nonempty : inValues none [some 1] = none := by decide

/- R-REL-17 (prune_union_columns with droppable_from). A branch of a UNION ALL
   derived table forms its rows from its grouping and columns. A column is a
   function of a group (the group's single row for a select without
   grouping); `none` stands for a runtime error. -/

/-- How a branch forms its rows: no GROUP BY, a grouping whose rows do not
    depend on the select list (plain items, ROLLUP, (), sets), or GROUP BY
    ALL, which groups by the values of the non-aggregate columns. -/
inductive BranchGrouping (ρ : Type) where
  | none
  | fixed (groups : List ρ → List (List ρ))
  | all

structure Col (ρ V : Type) where
  aggregate : Bool
  val : List ρ → Option V

structure Branch (ρ V : Type) where
  grouping : BranchGrouping ρ
  having : Option (List ρ → Bool)
  cols : List (Col ρ V)

def groupByCols [BEq V] (cols : List (Col ρ V)) (rows : List ρ) : List (List ρ) :=
  (CanonicalForm.distinct (rows.map fun r => (cols.filter (!·.aggregate)).map (·.val [r]))).map
    fun v => rows.filter fun r => (cols.filter (!·.aggregate)).map (·.val [r]) == v

def Branch.groups [BEq V] (b : Branch ρ V) (rows : List ρ) : List (List ρ) :=
  match b.grouping with
  | .none => if b.having.isSome || b.cols.any (·.aggregate) then [rows] else rows.map ([·])
  | .fixed g => g rows
  | .all => groupByCols b.cols rows

def Branch.eval [BEq V] (b : Branch ρ V) (rows : List ρ) : List (List (Option V)) :=
  ((b.groups rows).filter (b.having.getD fun _ => true)).map fun g => b.cols.map (·.val g)

/-- The rows' values, or none when any cell raises an error. -/
def observe (rows : List (List (Option V))) : Option (List (List V)) :=
  rows.mapM (·.mapM id)

/-- The kept positions of a row. -/
def select : List Bool → List τ → List τ
  | k :: ks, x :: xs => if k then x :: select ks xs else select ks xs
  | _, _ => []

/-- The dropped positions (including any past the end of the mask). -/
def dropped : List Bool → List τ → List τ
  | k :: ks, x :: xs => if k then dropped ks xs else x :: dropped ks xs
  | [], xs => xs
  | _ :: _, [] => []

def Branch.prune (keep : List Bool) (b : Branch ρ V) : Branch ρ V :=
  { b with cols := select keep b.cols }

/-- droppable_from: the column cannot fail, the branch does not group by
    ALL, and it is not an aggregate that alone makes an ungrouped branch one
    grand-total row. -/
def DroppableFrom (b : Branch ρ V) (c : Col ρ V) : Prop :=
  (∀ g, (c.val g).isSome) ∧ (match b.grouping with
    | .none => b.having.isSome ∨ c.aggregate = false
    | .fixed _ => True
    | .all => False)

theorem select_map (f : τ → σ) : ∀ (keep : List Bool) (xs : List τ),
    select keep (xs.map f) = (select keep xs).map f
  | k :: ks, x :: xs => by cases k <;> simp [select, select_map f ks xs]
  | [], _ => by simp [select]
  | _ :: _, [] => by simp [select]

theorem dropped_map (f : τ → σ) : ∀ (keep : List Bool) (xs : List τ),
    dropped keep (xs.map f) = (dropped keep xs).map f
  | k :: ks, x :: xs => by cases k <;> simp [dropped, dropped_map f ks xs]
  | [], _ => rfl
  | _ :: _, [] => rfl

theorem select_any (p : τ → Bool) : ∀ (keep : List Bool) (xs : List τ),
    (∀ x ∈ dropped keep xs, p x = false) → (select keep xs).any p = xs.any p
  | k :: ks, x :: xs, h => by
    cases k
    · have hx : p x = false := h x (by simp [dropped])
      simp only [select, Bool.false_eq_true, if_false, List.any_cons, hx, Bool.false_or]
      exact select_any p ks xs fun y m => h y (by simp [dropped, m])
    · simp only [select, if_true, List.any_cons]
      rw [select_any p ks xs fun y m => h y (by simpa [dropped] using m)]
  | [], xs, h => by
    simp only [select, dropped] at h ⊢
    exact (List.any_eq_false.mpr fun x m => by simp [h x m]).symm
  | _ :: _, [], _ => rfl

theorem mapM_isSome : ∀ r : List (Option V), (∀ x ∈ r, x.isSome) → (r.mapM id).isSome
  | [], _ => rfl
  | x :: xs, h => by
    obtain ⟨v, rfl⟩ := Option.isSome_iff_exists.mp (h x (List.mem_cons_self ..))
    obtain ⟨vs, e⟩ := Option.isSome_iff_exists.mp
      (mapM_isSome xs fun y m => h y (List.mem_cons_of_mem _ m))
    simp [List.mapM_cons, e]

/-- Dropping cells that hold values keeps the row's observation. -/
theorem select_mapM : ∀ (keep : List Bool) (r : List (Option V)),
    (∀ x ∈ dropped keep r, x.isSome) →
      (select keep r).mapM id = (r.mapM id).map (select keep)
  | k :: ks, x :: xs, h => by
    have rest := select_mapM ks xs fun y m => h y (by
      cases k <;> simp [dropped, m])
    cases k
    · obtain ⟨v, rfl⟩ := Option.isSome_iff_exists.mp (h x (by simp [dropped]))
      simp only [select, Bool.false_eq_true, if_false, List.mapM_cons, id, rest]
      cases xs.mapM id <;> simp [select]
    · simp only [select, if_true, List.mapM_cons, id, rest]
      cases x <;> cases xs.mapM id <;> simp [select]
  | [], r, h => by
    obtain ⟨vs, e⟩ := Option.isSome_iff_exists.mp (mapM_isSome r (by simpa [dropped] using h))
    simp [select, e]
  | _ :: _, [], _ => rfl

theorem observe_select (keep : List Bool) : ∀ rows : List (List (Option V)),
    (∀ r ∈ rows, ∀ x ∈ dropped keep r, x.isSome) →
      observe (rows.map (select keep)) = (observe rows).map (·.map (select keep))
  | [], _ => rfl
  | r :: rs, h => by
    have hr := select_mapM keep r (h r (List.mem_cons_self ..))
    have rest := observe_select keep rs fun s m => h s (List.mem_cons_of_mem _ m)
    simp only [observe, List.map_cons, List.mapM_cons] at rest ⊢
    rw [hr, rest]
    cases r.mapM id <;> cases rs.mapM (·.mapM id) <;> rfl

theorem select_all : ∀ (keep : List Bool) (xs : List τ), dropped keep xs = [] → select keep xs = xs
  | k :: ks, x :: xs, h => by
    cases k
    · simp [dropped] at h
    · simp only [dropped, if_true] at h
      simp [select, select_all ks xs h]
  | [], xs, h => by simp only [dropped] at h; simp [select, h]
  | _ :: _, [], _ => rfl

/-- Pruning droppable columns keeps the branch's groups, so its rows are the
    original rows without the dropped cells, errors included. -/
theorem prune_branch [BEq V] (keep : List Bool) (b : Branch ρ V)
    (ok : ∀ c ∈ dropped keep b.cols, DroppableFrom b c) (rows : List ρ) :
    observe ((b.prune keep).eval rows) = (observe (b.eval rows)).map (·.map (select keep)) := by
  have same : (b.prune keep).groups rows = b.groups rows := by
    unfold Branch.groups Branch.prune
    cases hg : b.grouping with
    | none =>
      simp only
      cases hh : b.having with
      | some _ => rfl
      | none =>
        rw [select_any _ keep b.cols fun c m => by
          have := (ok c m).2
          simp only [hg, hh, Option.isSome_none, Bool.false_eq_true, false_or] at this
          exact this]
    | fixed _ => rfl
    | all =>
      have none : dropped keep b.cols = [] := by
        cases e : dropped keep b.cols with
        | nil => rfl
        | cons c _ =>
          have := (ok c (by simp [e])).2
          simp [hg] at this
      simp only [select_all keep b.cols none]
  have cells : ∀ g, (b.prune keep).cols.map (·.val g) = select keep (b.cols.map (·.val g)) :=
    fun g => (select_map _ keep b.cols).symm
  unfold Branch.eval
  rw [same]
  simp only [cells]
  have e : ∀ L : List (List ρ), L.map (fun g => select keep (b.cols.map (·.val g))) =
      (L.map fun g => b.cols.map (·.val g)).map (select keep) :=
    fun L => by simp [List.map_map, Function.comp_def]
  rw [e]
  apply observe_select
  intro r m x hx
  simp only [List.mem_map] at m
  obtain ⟨g, _, rfl⟩ := m
  rw [dropped_map] at hx
  simp only [List.mem_map] at hx
  obtain ⟨c, hc, rfl⟩ := hx
  exact (ok c hc).1 g

/-- The UNION ALL of the branches: the outer query reads only the kept
    columns, which pruning every branch with the same mask preserves. -/
def unionObserve [BEq V] : List (Branch ρ V) → List ρ → Option (List (List V))
  | [], _ => some []
  | b :: bs, rows => do
    let x ← observe (b.eval rows)
    let y ← unionObserve bs rows
    pure (x ++ y)

theorem prune_union [BEq V] (keep : List Bool) (rows : List ρ) : ∀ bs : List (Branch ρ V),
    (∀ b ∈ bs, ∀ c ∈ dropped keep b.cols, DroppableFrom b c) →
      unionObserve (bs.map (Branch.prune keep)) rows =
        (unionObserve bs rows).map (·.map (select keep))
  | [], _ => rfl
  | b :: bs, ok => by
    have hb := prune_branch keep b (ok b (List.mem_cons_self ..)) rows
    have rest := prune_union keep rows bs fun b' m => ok b' (List.mem_cons_of_mem _ m)
    simp only [List.map_cons, unionObserve, hb, rest]
    cases observe (b.eval rows) <;> cases unionObserve bs rows <;> simp

/-- Negative control (the defect droppable_from fixes): COUNT(*) cannot fail,
    yet dropping it from `SELECT 1 AS k, COUNT(*) AS c FROM t` turns one
    grand-total row into one row per row of `t`. -/
theorem grand_total_prune_counterexample :
    let k : Col Nat Nat := ⟨false, fun _ => some 1⟩
    let c : Col Nat Nat := ⟨true, fun g => some g.length⟩
    let b : Branch Nat Nat := ⟨.none, none, [k, c]⟩
    (∀ g, (c.val g).isSome) ∧ ¬DroppableFrom b c ∧
      (b.eval [7, 8]).length = 1 ∧ ((b.prune [true, false]).eval [7, 8]).length = 2 := by
  refine ⟨fun _ => rfl, fun h => ?_, by decide, by decide⟩
  simp [DroppableFrom] at h

/-- Negative control: under GROUP BY ALL, dropping a column merges groups. -/
theorem group_all_prune_counterexample :
    let k : Col (Nat × Nat) Nat := ⟨false, fun g => g.head?.map (·.1)⟩
    let y : Col (Nat × Nat) Nat := ⟨false, fun g => g.head?.map (·.2)⟩
    let b : Branch (Nat × Nat) Nat := ⟨.all, none, [k, y]⟩
    (b.eval [(1, 1), (1, 2)]).length = 2 ∧ ((b.prune [true, false]).eval [(1, 1), (1, 2)]).length = 1 := by
  decide

/-- Negative control: dropping a column that can fail hides its error. -/
theorem failing_prune_counterexample :
    let k : Col Nat Nat := ⟨false, fun _ => some 1⟩
    let q : Col Nat Nat := ⟨false, fun _ => none⟩
    let b : Branch Nat Nat := ⟨.none, none, [k, q]⟩
    observe (b.eval [7]) = none ∧ observe ((b.prune [true, false]).eval [7]) = some [[1]] := by
  decide

/-- Negative control: under UNION DISTINCT a dropped column decides which
    rows are duplicates. -/
theorem union_distinct_prune_counterexample :
    (CanonicalForm.distinct [[1, 1], [1, 2]]).map (select [true, false]) = [[1], [1]] ∧
      CanonicalForm.distinct ([[1, 1], [1, 2]].map (select [true, false])) = [[1]] := by
  decide

#print axioms merge
#print axioms merge_query
#print axioms merge_distinct_counterexample
#print axioms merge_limit_counterexample
#print axioms merge_window_counterexample
#print axioms right_merge
#print axioms fill_read
#print axioms plain_column_strict
#print axioms computed_column_counterexample
#print axioms filter_through
#print axioms preserved_merge
#print axioms right_filter_in_where_counterexample

#print axioms limited_projection
#print axioms limited_filter_counterexample
#print axioms limited_distinct_counterexample
#print axioms limited_output_name_counterexample
#print axioms identity
#print axioms identity_duplicate_counterexample
#print axioms identity_order_counterexample
#print axioms exists_select_one
#print axioms exists_aggregate_counterexample
#print axioms select_empty
#print axioms provably_empty
#print axioms grand_total_counterexample
#print axioms order_aggregate_counterexample
#print axioms order_drop_keeps_select
#print axioms ungrouped_empty
#print axioms grouping_total_counterexample
#print axioms except_right_counterexample
#print axioms exists_empty
#print axioms in_empty
#print axioms in_error_counterexample
#print axioms null_in_nonempty
#print axioms select_any
#print axioms select_mapM
#print axioms observe_select
#print axioms prune_branch
#print axioms prune_union
#print axioms grand_total_prune_counterexample
#print axioms group_all_prune_counterexample
#print axioms failing_prune_counterexample
#print axioms union_distinct_prune_counterexample

/-! ## R-REL-10 (aggregates_over_nothing) -/

/-- The aggregates aggregates_over_nothing folds, over a group's argument
    values (NULL is none; a BOOL argument is 0 or 1). -/
inductive Agg
  | count | countIf | sum | avg | min | max | anyValue | logicalAnd | logicalOr

def Agg.eval : Agg → List (Option Int) → Option Int
  | .count, vs => some (vs.filter (·.isSome)).length
  | .countIf, vs => some (vs.filter (· == some 1)).length
  | .sum, vs => if (vs.filterMap id).isEmpty then none else some (vs.filterMap id).sum
  | .avg, vs => if (vs.filterMap id).isEmpty then none
      else some ((vs.filterMap id).sum / (vs.filterMap id).length)
  | .min, vs => (vs.filterMap id).min?
  | .max, vs => (vs.filterMap id).max?
  | .anyValue, vs => (vs.filterMap id).head?
  | .logicalAnd, vs => if (vs.filterMap id).isEmpty then none
      else some (if (vs.filterMap id).all (· == 1) then 1 else 0)
  | .logicalOr, vs => if (vs.filterMap id).isEmpty then none
      else some (if (vs.filterMap id).any (· == 1) then 1 else 0)

/-- What Rust writes in place of each aggregate: 0 for COUNT and COUNTIF,
    NULL otherwise. -/
def Agg.folded : Agg → Option Int
  | .count | .countIf => some 0
  | _ => none

/-- A select item aggregates_over_nothing accepts: a constant or a plain
    aggregate call. -/
inductive Item (ρ : Type) where
  | const (v : Option Int)
  | agg (a : Agg) (arg : ρ → Option Int)

def Item.isAgg : Item ρ → Bool
  | .const _ => false
  | .agg .. => true

def Item.eval (g : List ρ) : Item ρ → Option Int
  | .const v => v
  | .agg a arg => a.eval (g.map arg)

def Item.folded : Item ρ → Option Int
  | .const v => v
  | .agg a _ => a.folded

/-- `SELECT items FROM t WHERE w`, an aggregate select when any item is. -/
def itemsSelect (w : Where ρ) (items : List (Item ρ)) : Select ρ (List (Option Int)) :=
  ⟨w, .none, items.any Item.isAgg, none, fun g => items.map (Item.eval g)⟩

/-- R-REL-10: with WHERE FALSE or NULL, no GROUP BY or HAVING and an
    aggregate among the items, the select returns exactly one row, the one
    Rust writes (`SELECT 0, NULL, constant` without FROM). -/
theorem empty_aggregate_row (v : Option Bool) (hv : v ≠ some true) (items : List (Item ρ))
    (agg : items.any Item.isAgg = true) (rows : List ρ) :
    (itemsSelect (.lit v) items).eval rows = [items.map Item.folded] := by
  have kept : rows.filter (Where.lit v).keeps = [] :=
    List.filter_eq_nil_iff.mpr fun _ _ => by simpa [Where.keeps] using hv
  simp only [Select.eval, itemsSelect, Select.groups, kept, agg, Bool.true_or, if_true,
    Option.getD_none, List.filter_cons, List.filter_nil, List.map_cons, List.map_nil]
  congr 1
  apply List.map_congr_left
  intro i _
  cases i with
  | const v => rfl
  | agg a arg => cases a <;> rfl

/-- Negative control: without an aggregate the select returns no row, so
    folding its constants into one row would add a row. -/
theorem constants_over_nothing_counterexample :
    (itemsSelect (.lit (some false)) [(.const (some 1) : Item Nat)]).eval [7] = [] := by
  decide

#print axioms empty_aggregate_row
#print axioms constants_over_nothing_counterexample

end RelRewrite
