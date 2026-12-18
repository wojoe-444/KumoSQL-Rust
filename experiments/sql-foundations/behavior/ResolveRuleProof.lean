/- Name resolution rules of canonical.rs (docs/prover-rule-audit.md,
   section 2.2): R-RES-04 (`resolve_twj`, `USING (k)`), R-RES-05
   (`expand_star`) and R-RES-06 (`resolve_group_key`, `resolve_alias_refs`
   and `ordinal`).

   R-RES-04: `USING (k)` becomes `ON l.k = r.k`, and the merged column `k`
   reads the left column for INNER and LEFT JOIN, the right column for RIGHT
   JOIN and `COALESCE(l.k, r.k)` for FULL JOIN. SQL defines the merged column
   as `COALESCE(l.k, r.k)` for every kind. The theorem shows the rewrite
   reads the same value on every output row, given that `=` on the key is
   exact equality (the recorded `USING_ASSUMPTION`) and that the left
   column is the one SQL picks (Rust requires one certain left source).
   R-RES-05: a plain star over one aliased base table becomes its declared
   column list. That is exact when the table has exactly those columns (the
   recorded assumption).
   R-RES-06: an ordinal names the select item at that position when no star
   comes before it, and a `GROUP BY` alias is replaced by its expression only
   when no column has that name or the alias is that very column. The alias
   theorems only enumerate the values a name may denote. resolve_alias_refs
   has a third branch outside the model: in an aggregated query an alias of an
   aggregate or window expression replaces a name that is not a GROUP BY name
   even when a column has it, inside aggregate arguments too. -/
namespace ResolveRules

/-! ## R-RES-04: USING -/

inductive Kind where
  | inner | left | right | full
  deriving DecidableEq

section Using
variable {L R : Type} (eq : Int → Int → Bool) (kl : L → Option Int) (kr : R → Option Int)

/-- `ON l.k = r.k`: NULL never matches. -/
def on (l : L) (r : R) : Bool :=
  match kl l, kr r with
  | some a, some b => eq a b
  | _, _ => false

def matched (ls : List L) (rs : List R) : List (Option L × Option R) :=
  ls.flatMap fun l => (rs.filter (on eq kl kr l)).map fun r => (some l, some r)

def leftPad (ls : List L) (rs : List R) : List (Option L × Option R) :=
  (ls.filter fun l => !rs.any (on eq kl kr l)).map fun l => (some l, none)

def rightPad (ls : List L) (rs : List R) : List (Option L × Option R) :=
  (rs.filter fun r => !ls.any fun l => on eq kl kr l r).map fun r => (none, some r)

def join (k : Kind) (ls : List L) (rs : List R) : List (Option L × Option R) :=
  matched eq kl kr ls rs ++
    (if k = .left ∨ k = .full then leftPad eq kl kr ls rs else []) ++
    (if k = .right ∨ k = .full then rightPad eq kl kr ls rs else [])

def colL (p : Option L × Option R) : Option Int := p.1.bind kl
def colR (p : Option L × Option R) : Option Int := p.2.bind kr

def coalesce : Option Int → Option Int → Option Int
  | some a, _ => some a
  | none, b => b

/-- The merged column `resolve_twj` writes. -/
def merged (k : Kind) (p : Option L × Option R) : Option Int :=
  match k with
  | .inner | .left => colL kl p
  | .right => colR kr p
  | .full => coalesce (colL kl p) (colR kr p)

theorem on_eq (exact : ∀ a b, eq a b = true → a = b) (l : L) (r : R)
    (h : on eq kl kr l r = true) : kl l = kr r ∧ (kl l).isSome := by
  unfold on at h
  split at h
  · rename_i a b ha hb
    rw [ha, hb, exact a b h]
    simp
  · exact absurd h (by simp)

/-- R-RES-04: on every output row, the rewritten merged column reads
    `COALESCE(l.k, r.k)`. -/
theorem using_merged (exact : ∀ a b, eq a b = true → a = b) (k : Kind)
    (ls : List L) (rs : List R) (p : Option L × Option R)
    (hp : p ∈ join eq kl kr k ls rs) :
    merged kl kr k p = coalesce (colL kl p) (colR kr p) := by
  simp only [join, List.mem_append] at hp
  rcases hp with (hp | hp) | hp
  · simp only [matched, List.mem_flatMap, List.mem_map, List.mem_filter] at hp
    obtain ⟨l, _, r, ⟨_, ho⟩, rfl⟩ := hp
    obtain ⟨e, s⟩ := on_eq eq kl kr exact l r ho
    cases k <;> simp only [merged, colL, colR, Option.bind_some] <;>
      cases h : kl l <;> simp_all [coalesce]
  · split at hp
    · rename_i hk
      simp only [leftPad, List.mem_map] at hp
      obtain ⟨l, _, rfl⟩ := hp
      rcases hk with rfl | rfl <;> cases h : kl l <;> simp [merged, colL, colR, coalesce, h]
    · simp at hp
  · split at hp
    · rename_i hk
      simp only [rightPad, List.mem_map] at hp
      obtain ⟨r, _, rfl⟩ := hp
      rcases hk with rfl | rfl <;> simp [merged, colL, colR, coalesce]
    · simp at hp

end Using

/-- Negative control: reading the left column for RIGHT JOIN gives NULL on
    an unmatched right row. -/
theorem right_owner_counterexample :
    join (· == ·) (fun l : Int => some l) (fun r : Int => some r) .right [] [7] = [(none, some 7)] ∧
      merged (fun l : Int => some l) (fun r : Int => some r) .inner (none, some 7) = none ∧
      coalesce (colL (fun l : Int => some l) ((none, some 7) : Option Int × Option Int))
        (colR (fun r : Int => some r) ((none, some 7) : Option Int × Option Int)) = some 7 := by
  decide

/-- Negative control: `=` that is coarser than identity (a lossy coercion,
    the unchecked `[lossy-eq]` premise) matches rows with different keys, so
    the right column of RIGHT JOIN differs from the left one. -/
theorem lossy_counterexample :
    join (fun a b => a / 2 == b / 2) (fun l : Int => some l) (fun r : Int => some r)
        .right [2] [3] = [(some 2, some 3)] ∧
      merged (fun l : Int => some l) (fun r : Int => some r) .right (some 2, some 3) = some 3 ∧
      coalesce (some 2) (some 3) = some 2 := by
  decide

/-- Negative control: with two left sources that both have `k`, the choice
    of owner changes the join, so Rust refuses an uncertain left side. -/
theorem owner_counterexample :
    join (· == ·) (fun l : Int × Int => some l.1) (fun r : Int => some r) .inner [(1, 2)] [1] ≠
      join (· == ·) (fun l : Int × Int => some l.2) (fun r : Int => some r) .inner [(1, 2)] [1] := by
  decide

/-! ## R-RES-05 and R-RES-06: stars and ordinals -/

/-- A select item: a plain star or an expression over the row. -/
inductive Item where
  | star
  | expr (f : (String → Int) → Int)

/-- The output columns of a select list over a table with columns `cols`. -/
def out (cols : List String) (row : String → Int) : List Item → List Int
  | [] => []
  | .star :: is => cols.map row ++ out cols row is
  | .expr f :: is => f row :: out cols row is

/-- `expand_star`: each plain star becomes the declared columns. -/
def expand (decl : List String) : List Item → List Item
  | [] => []
  | .star :: is => decl.map (fun c => Item.expr fun row => row c) ++ expand decl is
  | .expr f :: is => .expr f :: expand decl is

theorem out_exprs (cols decl : List String) (row : String → Int) (rest : List Item) :
    out cols row (decl.map (fun c => Item.expr fun row => row c) ++ rest) =
      decl.map row ++ out cols row rest := by
  induction decl with
  | nil => rfl
  | cons c cs ih => simp only [List.map_cons, List.cons_append, out, ih]

/-- R-RES-05: when the table has exactly its declared columns, the expanded
    list reads what the star read. -/
theorem star_declared (decl cols : List String) (exact : decl = cols) (row : String → Int) :
    ∀ items : List Item, out cols row (expand decl items) = out cols row items
  | [] => rfl
  | .star :: is => by
    simp only [expand, out, out_exprs]
    rw [star_declared decl cols exact row is, exact]
  | .expr f :: is => by
    simp only [expand, out, star_declared decl cols exact row is]

/-- Negative control: a table with a column the schema does not list. -/
theorem extra_column_counterexample :
    out ["a", "b"] (fun _ => 0) (expand ["a"] [.star]) ≠ out ["a", "b"] (fun _ => 0) [.star] := by
  decide

/-- Negative control: over `a JOIN b USING (k)` a star lists `k` once, so it
    is not the two tables' column lists joined end to end (Rust expands only
    one FROM item with no joins). -/
theorem join_star_counterexample :
    (["k", "x"] ++ ["k", "y"] : List String) ≠ ["k", "x", "y"] := by decide

def isExpr : Item → Bool
  | .star => false
  | .expr _ => true

/-- `ordinal n`: position `n` (from 1) when every item before it is an
    expression. -/
def ordinal : Nat → List Item → Option ((String → Int) → Int)
  | 1, .expr f :: _ => some f
  | n + 2, .expr _ :: is => ordinal (n + 1) is
  | _, _ => none

/-- R-RES-06: an ordinal Rust resolves names the output column at that
    position. -/
theorem ordinal_sound (cols : List String) (row : String → Int) :
    ∀ (n : Nat) (items : List Item) (f : (String → Int) → Int),
      ordinal n items = some f → (out cols row items)[n - 1]? = some (f row)
  | 1, .expr g :: _, f, h => by
    simp only [ordinal, Option.some.injEq] at h
    subst h
    rfl
  | n + 2, .expr _ :: is, f, h => by
    simp only [ordinal] at h
    simpa [out] using ordinal_sound cols row (n + 1) is f h
  | 0, _, _, h => by simp [ordinal] at h
  | 1, [], _, h => by simp [ordinal] at h
  | 1, .star :: _, _, h => by simp [ordinal] at h
  | _ + 2, [], _, h => by simp [ordinal] at h
  | _ + 2, .star :: _, _, h => by simp [ordinal] at h

/-- Negative control: counting select items instead of output columns past a
    star names the wrong column (Rust refuses an ordinal after a star). -/
theorem ordinal_star_counterexample :
    (out ["a", "b"] (fun c => if c = "a" then 1 else 2) [.star, .expr fun _ => 9])[1]? = some 2 := by
  decide

/-- The values a name in `GROUP BY` may denote: a source column of that name,
    and a select alias of that name. -/
def readings (column : Option Int) (alias : Option Int) : List Int :=
  column.toList ++ alias.toList

/-- R-RES-06: with no column of that name, the name denotes only the
    alias's expression, which is what Rust substitutes. -/
theorem alias_unique (alias : Int) : readings none (some alias) = [alias] := rfl

/-- The `same_column` exemption: `SELECT a AS a` reads the column itself, so
    both readings agree. -/
theorem same_column (v : Int) : ∀ x ∈ readings (some v) (some v), x = v := by
  simp [readings]

/-- Negative control: an alias that is also a column name may denote two
    different values, so Rust refuses it. -/
theorem alias_column_counterexample : readings (some 1) (some 2) = [1, 2] := rfl

#print axioms on_eq
#print axioms using_merged
#print axioms right_owner_counterexample
#print axioms lossy_counterexample
#print axioms owner_counterexample
#print axioms out_exprs
#print axioms star_declared
#print axioms extra_column_counterexample
#print axioms join_star_counterexample
#print axioms ordinal_sound
#print axioms ordinal_star_counterexample
#print axioms alias_unique
#print axioms same_column
#print axioms alias_column_counterexample

end ResolveRules
