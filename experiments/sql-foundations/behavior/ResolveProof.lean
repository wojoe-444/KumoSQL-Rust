/- Name resolution in canonical.rs: CTE inlining, column lookup and fresh
   aliases.

   inline_ctes replaces each reference to a non-recursive CTE by its body,
   children first, so an inner WITH has already been removed before an outer
   one is substituted. A WITH list is a chain of single bindings in which later
   definitions see earlier ones, as the sequential `defs` loop gives them.

   Canon::lookup qualifies an unqualified column with the source that owns it,
   searching from the innermost scope. It qualifies only when it can tell which
   source owns the name: one source with a declared column of that name and no
   source of unknown shape in that scope, or one unknown source when no outer
   scope has a source. resolve_factor then names every source by a fresh alias.

   Qualified names, USING merges, UNNEST values, struct fields, select-list
   aliases and table metadata stay outside this model. -/
namespace NameScope

/- CTE inlining. Bags are abstract. A query reads a table name, a derived
   table, a binary combination (join or set operation), a filter, or binds one
   CTE name for a body. -/

variable {Bag : Type}

inductive Q (Bag : Type) where
  | table (name : String)
  | derived (q : Q Bag)
  | combine (f : Bag → Bag → Bag) (a b : Q Bag)
  | filter (f : Bag → Bag) (q : Q Bag)
  | bind (name : String) (def_ : Q Bag) (body : Q Bag)

abbrev Env (Bag : Type) := String → Option Bag

def Env.set (env : Env Bag) (n : String) (v : Bag) : Env Bag :=
  fun m => if m = n then some v else env m

/-- A table name reads the innermost CTE binding of that name, else the
    database. -/
def eval (db : String → Bag) : Env Bag → Q Bag → Bag
  | env, .table n => (env n).getD (db n)
  | env, .derived q => eval db env q
  | env, .combine f a b => f (eval db env a) (eval db env b)
  | env, .filter f q => f (eval db env q)
  | env, .bind n d b => eval db (env.set n (eval db env d)) b

/-- No CTE bindings remain. -/
def Q.Flat : Q Bag → Prop
  | .table _ => True
  | .derived q => q.Flat
  | .combine _ a b => a.Flat ∧ b.Flat
  | .filter _ q => q.Flat
  | .bind .. => False

/-- substitute_ctes for one name: each table reference becomes a derived
    table holding the definition. An inner binding of the same name stops it.
    inline only applies it to queries without inner bindings. -/
def subst (n : String) (d : Q Bag) : Q Bag → Q Bag
  | .table m => if m = n then .derived d else .table m
  | .derived q => .derived (subst n d q)
  | .combine f a b => .combine f (subst n d a) (subst n d b)
  | .filter f q => .filter f (subst n d q)
  | .bind m d' b => .bind m (subst n d d') (if m = n then b else subst n d b)

/-- inline_ctes: children first, then the binding. -/
def inline : Q Bag → Q Bag
  | .table m => .table m
  | .derived q => .derived (inline q)
  | .combine f a b => .combine f (inline a) (inline b)
  | .filter f q => .filter f (inline q)
  | .bind n d b => subst n (inline d) (inline b)

theorem subst_flat {n : String} {d : Q Bag} (fd : d.Flat) :
    ∀ {q : Q Bag}, q.Flat → (subst n d q).Flat
  | .table m, _ => by unfold subst; split <;> simp [Q.Flat, fd]
  | .derived q, h => subst_flat fd (q := q) h
  | .combine _ a b, h => ⟨subst_flat fd (q := a) h.1, subst_flat fd (q := b) h.2⟩
  | .filter _ q, h => subst_flat fd (q := q) h

theorem inline_flat : ∀ q : Q Bag, (inline q).Flat
  | .table _ => trivial
  | .derived q => inline_flat q
  | .combine _ a b => ⟨inline_flat a, inline_flat b⟩
  | .filter _ q => inline_flat q
  | .bind _ d b => subst_flat (inline_flat d) (inline_flat b)

/-- Substituting a definition into a query without inner bindings reads the
    definition where the binding would have supplied its value. -/
theorem subst_eval (db : String → Bag) (env : Env Bag) (n : String) (d : Q Bag) :
    ∀ {q : Q Bag}, q.Flat →
      eval db env (subst n d q) = eval db (env.set n (eval db env d)) q
  | .table m, _ => by
    unfold subst
    by_cases h : m = n <;> simp [h, eval, Env.set]
  | .derived q, h => subst_eval db env n d (q := q) h
  | .combine f a b, h => by
    simp only [subst, eval, subst_eval db env n d h.1, subst_eval db env n d h.2]
  | .filter f q, h => by simp only [subst, eval, subst_eval db env n d (q := q) h]

/-- VP-03.O3 (CTE inlining): inlining preserves the result in every
    environment, so in particular for the top-level query. -/
theorem inline_eval (db : String → Bag) : ∀ (q : Q Bag) (env : Env Bag),
    eval db env (inline q) = eval db env q
  | .table _, _ => rfl
  | .derived q, env => inline_eval db q env
  | .combine f a b, env => by simp only [inline, eval, inline_eval db a, inline_eval db b]
  | .filter f q, env => by simp only [inline, eval, inline_eval db q]
  | .bind n d b, env => by
    simp only [inline, eval]
    rw [subst_eval db env n _ (inline_flat b), inline_eval db d, inline_eval db b]

/-- Substitution that ignores inner bindings, as a top-down pass would. -/
def naive (n : String) (d : Q Bag) : Q Bag → Q Bag
  | .table m => if m = n then .derived d else .table m
  | .derived q => .derived (naive n d q)
  | .combine f a b => .combine f (naive n d a) (naive n d b)
  | .filter f q => .filter f (naive n d q)
  | .bind m d' b => .bind m (naive n d d') (naive n d b)

/-- Negative control: substituting an outer CTE through an inner one of the
    same name reads the wrong definition. Bottom-up inlining avoids it. -/
theorem shadow_counterexample :
    let db : String → Nat := fun s => if s = "t" then 1 else 2
    let inner : Q Nat := .bind "a" (.table "u") (.table "a")
    eval db (fun _ => none) (inline (.bind "a" (.table "t") inner)) = 2 ∧
    eval db (fun _ => none) (.bind "a" (.table "t") inner) = 2 ∧
    eval db (fun _ => none) (naive "a" (.table "t") inner) = 1 := by
  decide

/- Column lookup. Scopes are listed innermost first. -/

structure Source where
  alias : Nat
  /-- Declared output columns, or none when the shape is unknown. -/
  columns : Option (List String)
  deriving DecidableEq

/-- The true columns agree with every declared shape. -/
def Consistent (cols : Source → List String) (scopes : List (List Source)) : Prop :=
  ∀ sc ∈ scopes, ∀ s ∈ sc, ∀ l, s.columns = some l → cols s = l

/-- SQL binding: the innermost scope in which some source has the column,
    an error when two sources there have it. -/
def sqlBind (cols : Source → List String) (c : String) : List (List Source) → Option Source
  | [] => none
  | sc :: outer =>
    match sc.filter (fun s => c ∈ cols s) with
    | [] => sqlBind cols c outer
    | [s] => some s
    | _ => none

def knows (c : String) (s : Source) : Bool := s.columns.any (c ∈ ·)

inductive Lookup where
  | found (s : Source)
  | ambiguous
  | unresolved
  deriving DecidableEq

/-- Canon::lookup for an unqualified name, without USING or value sources. -/
def lookup (c : String) : List (List Source) → Lookup
  | [] => .unresolved
  | sc :: outer =>
    match sc.filter (knows c), sc.filter (fun s => s.columns.isNone) with
    | [s], [] => .found s
    | [], [] => lookup c outer
    | [], [s] => if outer.all (·.isEmpty) then .found s else .unresolved
    | _ :: _ :: _, _ => .ambiguous
    | _, _ => .unresolved

theorem filter_known {cols : Source → List String} {sc : List Source} {c : String}
    (cons : ∀ s ∈ sc, ∀ l, s.columns = some l → cols s = l)
    (none : sc.filter (fun s => s.columns.isNone) = []) :
    sc.filter (fun s => c ∈ cols s) = sc.filter (knows c) := by
  apply List.filter_congr
  intro s hs
  cases h : s.columns with
  | none =>
    have : s ∈ sc.filter (fun s => s.columns.isNone) := List.mem_filter.mpr ⟨hs, by simp [h]⟩
    rw [none] at this; cases this
  | some l => simp [knows, h, cons s hs l h]

theorem sql_empty (cols : Source → List String) (c : String) :
    ∀ outer : List (List Source), outer.all (·.isEmpty) = true → sqlBind cols c outer = none
  | [], _ => rfl
  | sc :: outer, h => by
    simp only [List.all_cons, Bool.and_eq_true, List.isEmpty_iff] at h
    simp [sqlBind, h.1, sql_empty cols c outer (by simpa using h.2)]

theorem sql_some {cols : Source → List String} {c : String} {sc : List Source}
    {outer : List (List Source)} {s : Source} (h : sqlBind cols c (sc :: outer) = some s) :
    (s ∈ sc ∧ c ∈ cols s) ∨ sqlBind cols c outer = some s := by
  simp only [sqlBind] at h
  cases hf : sc.filter (fun s => c ∈ cols s) with
  | nil => rw [hf] at h; exact Or.inr h
  | cons x xs =>
    cases xs with
    | nil =>
      rw [hf] at h
      cases h
      have hm : s ∈ sc.filter (fun s => c ∈ cols s) := by rw [hf]; simp
      have := List.mem_filter.mp hm
      exact Or.inl ⟨this.1, by simpa using this.2⟩
    | cons _ _ => rw [hf] at h; cases h

/-- proof.resolve and VP-03.O3 (ownership): whenever Rust qualifies a column
    with a source, SQL binds the column to that source or to nothing. A
    declared column of the chosen source is always the SQL binding. -/
theorem lookup_sound {cols : Source → List String} {c : String} :
    ∀ {scopes : List (List Source)} {s : Source}, Consistent cols scopes →
      lookup c scopes = .found s →
      (∀ s', sqlBind cols c scopes = some s' → s' = s) ∧
      (s.columns.isSome → sqlBind cols c scopes = some s)
  | [], _, _, h => by cases h
  | sc :: outer, s, cons, h => by
    have here : ∀ x ∈ sc, ∀ l, x.columns = some l → cols x = l :=
      cons sc (List.mem_cons_self ..)
    have rest : Consistent cols outer := fun sc' m => cons sc' (List.mem_cons_of_mem _ m)
    unfold lookup at h
    split at h
    · rename_i hk hm
      cases h
      have e : sqlBind cols c (sc :: outer) = some s := by
        simp only [sqlBind, filter_known here hm, hk]
      exact ⟨fun s' h' => by rw [e] at h'; cases h'; rfl, fun _ => e⟩
    · rename_i hk hm
      have e : sqlBind cols c (sc :: outer) = sqlBind cols c outer := by
        simp only [sqlBind, filter_known here hm, hk]
      rw [e]
      exact lookup_sound rest h
    · rename_i hk hm
      split at h
      · rename_i empty
        cases h
        have unknown : s.columns = none := by
          have : s ∈ sc.filter (fun s => s.columns.isNone) := by rw [hm]; simp
          simpa using (List.mem_filter.mp this).2
        have only : ∀ x ∈ sc, c ∈ cols x → x = s := by
          intro x hx hc
          cases hx' : x.columns with
          | none =>
            have : x ∈ sc.filter (fun s => s.columns.isNone) := List.mem_filter.mpr ⟨hx, by simp [hx']⟩
            rw [hm] at this; simpa using this
          | some l =>
            have : x ∈ sc.filter (knows c) :=
              List.mem_filter.mpr ⟨hx, by simp [knows, hx', ← here x hx l hx', hc]⟩
            rw [hk] at this; cases this
        refine ⟨fun s' h' => ?_, fun some => by simp [unknown] at some⟩
        rcases sql_some h' with ⟨m, hc⟩ | h'
        · exact only s' m hc
        · rw [sql_empty cols c outer empty] at h'; cases h'
      · cases h
    · cases h
    · cases h

/-- Negative control: an unknown source next to a declared one may own the
    column, so the lookup does not qualify it. -/
theorem unknown_unresolved :
    let declared : Source := ⟨0, some ["id"]⟩
    let unknown : Source := ⟨1, none⟩
    lookup "id" [[declared, unknown]] = .unresolved ∧
    sqlBind (fun s => if s.alias = 1 then ["id"] else ["id"]) "id" [[declared, unknown]] = none ∧
    sqlBind (fun s => if s.alias = 1 then ["x"] else ["id"]) "id" [[declared, unknown]] =
      some declared := by
  decide

/-- Fresh aliases keep ownership when distinct sources get distinct names:
    the renamed environment reads each source's row through its new name. -/
theorem fresh_preserves {Row : Type} (sources : List Source) (fresh : Source → Nat)
    (inj : ∀ s ∈ sources, ∀ t ∈ sources, fresh s = fresh t → s = t) (rows : Source → Row) :
    ∃ renamed : Nat → Option Row, ∀ s ∈ sources, renamed (fresh s) = some (rows s) := by
  classical
  refine ⟨fun n => (sources.find? fun s => fresh s = n).map rows, fun s hs => ?_⟩
  cases h : sources.find? (fun t => fresh t = fresh s) with
  | none =>
    exact absurd (List.find?_eq_none.mp h s hs) (by simp)
  | some t =>
    have ht := List.mem_of_find?_eq_some h
    have e : fresh t = fresh s := by simpa using List.find?_some h
    simp [h, inj t ht s hs e]

/-- Negative control: two sources under one alias cannot both be read back. -/
theorem shared_alias {Row : Type} (a b : Row) (ne : a ≠ b) :
    ¬∃ renamed : Nat → Option Row, renamed 0 = some a ∧ renamed 0 = some b := by
  rintro ⟨r, ha, hb⟩
  rw [ha] at hb
  exact ne (Option.some.inj hb)

#print axioms subst_flat
#print axioms inline_flat
#print axioms subst_eval
#print axioms inline_eval
#print axioms shadow_counterexample
#print axioms filter_known
#print axioms sql_empty
#print axioms sql_some
#print axioms lookup_sound
#print axioms unknown_unresolved
#print axioms fresh_preserves
#print axioms shared_alias

end NameScope
