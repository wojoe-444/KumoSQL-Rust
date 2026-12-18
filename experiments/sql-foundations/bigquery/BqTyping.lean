import BqOutcomes

/-!
# Typing soundness

A well-typed expression, in a scope whose values fit their column types, has an outcome, and
each value outcome fits the expression's type (an `INT64` value is in range). A well-typed query
has an outcome, and each row of a value outcome fits the column types.
-/

namespace BqClosed

/-- Values of a static type. An untyped `NULL` has only the value `NULL`; `NULL` is a value of
every type: "All data types are nullable" [doc: data-types, "Nullable data types"]. -/
def fits : Val → STy → Bool
  | .null, _ => true
  | .int i, .typed .int64 => inRange i
  | .bool _, .typed .bool => true
  | .str _, .typed .string => true
  | _, _ => false

def rowFits : Row → List STy → Bool
  | [], [] => true
  | v :: vs, t :: ts => fits v t && rowFits vs ts
  | _, _ => false

/-! ### Related scopes -/

inductive Forall2 {α β : Type} (R : α → β → Prop) : List α → List β → Prop
  | nil : Forall2 R [] []
  | cons {a : α} {b : β} {as : List α} {bs : List β} : R a b → Forall2 R as bs → Forall2 R (a :: as) (b :: bs)

def OptRel (R : α → β → Prop) : Option α → Option β → Prop
  | some a, some b => R a b
  | none, none => True
  | _, _ => False

def SrcRel (R : α → β → Prop) (s : Src α) (t : Src β) : Prop :=
  s.alias = t.alias ∧ Forall2 (fun c d => c.1 = d.1 ∧ R c.2 d.2) s.cols t.cols

/-- A scope of values fits a scope of types. -/
def EnvFits (env : Env) (scope : List (Src Ty)) : Prop :=
  Forall2 (SrcRel fun v t => fits v (.typed t) = true) env scope

section Rel
variable {α β : Type} {R : α → β → Prop}

theorem forall2_append {a c : List α} {b d : List β} (h₁ : Forall2 R a b)
    (h₂ : Forall2 R c d) : Forall2 R (a ++ c) (b ++ d) := by
  induction h₁ with
  | nil => exact h₂
  | cons h _ ih => exact .cons h ih

theorem hits_rel {s : Src α} {t : Src β} (n : String) (h : SrcRel R s t) :
    Forall2 R (s.hits n) (t.hits n) := by
  obtain ⟨sa, sc⟩ := s
  obtain ⟨ta, tc⟩ := t
  obtain ⟨-, h⟩ := h
  change Forall2 _ sc tc at h
  simp only [Src.hits]
  induction h with
  | nil => exact .nil
  | @cons c d _ _ hc _ ih =>
    obtain ⟨hn, hr⟩ := hc
    simp only [List.filterMap_cons, hn]
    by_cases g : d.1.any (sameName n) = true
    · simp only [g, if_true]; exact .cons hr ih
    · simp only [g]; exact ih

theorem hasCol_eq {s : Src α} {t : Src β} (n : String) (h : SrcRel R s t) :
    s.hasCol n = t.hasCol n := by
  obtain ⟨sa, sc⟩ := s
  obtain ⟨ta, tc⟩ := t
  obtain ⟨-, h⟩ := h
  change Forall2 _ sc tc at h
  simp only [Src.hasCol]
  induction h with
  | nil => rfl
  | cons hc _ ih => simp [List.any_cons, hc.1, ih]

theorem isAlias_eq {s : Src α} {t : Src β} (n : String) (h : SrcRel R s t) :
    s.isAlias n = t.isAlias n := by
  unfold Src.isAlias; rw [h.1]

theorem any_rel_eq {xs : List α} {ys : List β} {p : α → Bool} {q : β → Bool}
    (h : Forall2 R xs ys) (hpq : ∀ {x y}, R x y → p x = q y) : xs.any p = ys.any q := by
  induction h with
  | nil => rfl
  | cons hc _ ih => simp [List.any_cons, hpq hc, ih]

theorem single_rel {xs : List α} {ys : List β} (h : Forall2 R xs ys) :
    OptRel R (single? xs) (single? ys) := by
  rcases h with _ | ⟨h1, h⟩
  · trivial
  · rcases h with _ | ⟨_, _⟩
    · exact h1
    · trivial

theorem flatMap_hits_rel {env : List (Src α)} {scope : List (Src β)}
    (h : Forall2 (SrcRel R) env scope) (n : String) :
    Forall2 R (env.flatMap (Src.hits n)) (scope.flatMap (Src.hits n)) := by
  induction h with
  | nil => exact .nil
  | cons hs _ ih => simpa [List.flatMap_cons] using forall2_append (hits_rel n hs) ih

theorem filter_alias_rel {env : List (Src α)} {scope : List (Src β)}
    (h : Forall2 (SrcRel R) env scope) (a : String) :
    Forall2 (SrcRel R) (env.filter (Src.isAlias a)) (scope.filter (Src.isAlias a)) := by
  induction h with
  | nil => exact .nil
  | cons hs _ ih =>
    simp only [List.filter_cons, isAlias_eq a hs]
    split
    · exact .cons hs ih
    · exact ih

theorem resolve_rel {env : List (Src α)} {scope : List (Src β)} (h : Forall2 (SrcRel R) env scope)
    (r : Ref) : OptRel R (resolve env r) (resolve scope r) := by
  cases r with
  | col n =>
    simp only [resolve]
    rw [any_rel_eq h (fun hs => isAlias_eq n hs)]
    split
    · trivial
    · exact single_rel (flatMap_hits_rel h n)
  | qual a n =>
    simp only [resolve]
    rw [any_rel_eq h (fun hs => hasCol_eq a hs)]
    split
    · trivial
    · have := single_rel (filter_alias_rel h a)
      revert this
      cases single? (env.filter (Src.isAlias a)) <;> cases single? (scope.filter (Src.isAlias a)) <;>
        simp [OptRel]
      intro hs
      exact single_rel (hits_rel n hs)

end Rel

theorem resolve_fits {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) {r : Ref} {t : Ty}
    (hr : resolve scope r = some t) : ∃ v, resolve env r = some v ∧ fits v (.typed t) = true := by
  have := resolve_rel (R := fun v t => fits v (.typed t) = true) h r
  rw [hr] at this
  revert this
  cases resolve env r <;> simp [OptRel]

/-! ### Operators -/

theorem checked_fits {i : Int} {v : Val} (h : checked i = .ok v) : fits v (.typed .int64) = true := by
  unfold checked at h
  split at h
  · cases h; simpa [fits]
  · cases h

theorem fits_accepts_int {x : Val} {a : STy} (ha : a.accepts .int64 = true) (hx : fits x a = true) :
    x = .null ∨ ∃ i, x = .int i ∧ inRange i = true := by
  cases a with
  | null => cases x <;> simp_all [fits]
  | typed t =>
    simp [STy.accepts] at ha; subst ha
    cases x <;> simp_all [fits]

theorem fits_accepts_bool {x : Val} {a : STy} (ha : a.accepts .bool = true) (hx : fits x a = true) :
    truth x ≠ none := by
  cases a with
  | null => cases x <;> simp_all [fits, truth]
  | typed t =>
    simp [STy.accepts] at ha; subst ha
    cases x <;> simp_all [fits, truth]

theorem fits_comparable {x y : Val} {a b : STy} (hab : a.comparable b = true)
    (hx : fits x a = true) (hy : fits y b = true) :
    x = .null ∨ y = .null ∨ cmpVal x y ≠ none := by
  cases a with
  | null => cases x <;> simp_all [fits]
  | typed t =>
    cases b with
    | null => cases y <;> simp_all [fits]
    | typed u =>
      simp [STy.comparable] at hab; subst hab
      cases t <;> cases x <;> cases y <;> simp_all [fits, cmpVal]

theorem unV_sound {op : UnOp} {s t : STy} {x : Val} (ht : unTy op s = some t) (hx : fits x s = true) :
    ∃ o, unV op x = some o ∧ ∀ v, o = .ok v → fits v t = true := by
  cases op with
  | neg =>
    simp only [unTy] at ht
    split at ht
    · rename_i ha
      cases ht
      rcases fits_accepts_int ha hx with rfl | ⟨i, rfl, _⟩
      · exact ⟨_, rfl, by intro v h; cases h; rfl⟩
      · exact ⟨_, rfl, fun v h => checked_fits h⟩
    · cases ht
  | not =>
    simp only [unTy] at ht
    split at ht
    · rename_i ha
      cases ht
      have := fits_accepts_bool ha hx
      cases x <;> simp_all [truth, unV, fits]
    · cases ht

theorem fits_ofTruth (o : Option Bool) : fits (ofTruth o) (.typed .bool) = true := by
  cases o <;> rfl

theorem binV_sound {op : BinOp} {a b t : STy} {x y : Val} (ht : binTy op a b = some t)
    (hx : fits x a = true) (hy : fits y b = true) :
    ∃ o, binV op x y = some o ∧ ∀ v, o = .ok v → fits v t = true := by
  cases op <;> simp only [binTy] at ht <;> split at ht <;> (try cases ht) <;> rename_i h
  case add | sub | mul =>
    simp only [Bool.and_eq_true] at h
    rcases fits_accepts_int h.1 hx with rfl | ⟨i, rfl, _⟩ <;>
      rcases fits_accepts_int h.2 hy with rfl | ⟨j, rfl, _⟩ <;>
      simp [binV, fits] <;> exact fun v h => checked_fits h
  case eq | ne | lt | le | gt | ge =>
    have := fits_comparable h hx hy
    cases x <;> cases y <;> simp_all [binV, cmpVal, fits]
  case and | or =>
    simp only [Bool.and_eq_true] at h
    have h1 := fits_accepts_bool h.1 hx
    have h2 := fits_accepts_bool h.2 hy
    cases x <;> cases y <;> simp_all [binV, truth, fits_ofTruth]

end BqClosed

namespace BqClosed

/-! ### Expressions -/

theorem litVal_fits {l : Lit} {t : STy} (h : litTy l = some t) : fits (litVal l) t = true := by
  cases l with
  | int i =>
    simp only [litTy] at h
    split at h
    · cases h; simpa [litVal, fits]
    · cases h
  | bool b => cases h; rfl
  | string s => cases h; rfl
  | null => cases h; rfl

theorem absorb_fits {op : BinOp} {z : Val} {a b t : STy} (hz : absorb op = some z)
    (ht : binTy op a b = some t) : fits z t = true := by
  cases op <;> simp [absorb] at hz <;> subst hz <;> simp only [binTy] at ht <;>
    split at ht <;> cases ht <;> rfl

/-- Progress and preservation on the computed outcome set. -/
theorem outE_sound {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) :
    ∀ (e : Expr) (t : STy), typeExpr scope e = some t →
      ((outE env e).1.isSome = true ∨ (outE env e).2 = true) ∧
      ∀ v, (outE env e).1 = some v → fits v t = true
  | .lit l, t, ht => ⟨by simp [outE], fun v hv => by
      simp only [outE, Option.some.injEq] at hv; subst hv; exact litVal_fits ht⟩
  | .ref r, t, ht => by
    simp only [typeExpr] at ht
    split at ht
    · simp only [Option.map_eq_some_iff] at ht
      obtain ⟨u, hu, rfl⟩ := ht
      obtain ⟨v, hv, hf⟩ := resolve_fits h hu
      exact ⟨by simp [outE, hv], fun w hw => by simp only [outE, hv, Option.some.injEq] at hw; subst hw; exact hf⟩
    · cases ht
  | .paren e, t, ht => outE_sound h e t ht
  | .unary op e, t, ht => by
    simp only [typeExpr, Option.bind_eq_some_iff] at ht
    obtain ⟨s, hs, ht⟩ := ht
    obtain ⟨prog, pres⟩ := outE_sound h e s hs
    constructor
    · cases g : (outE env e).1 with
      | none =>
        simp only [g, Option.isSome_none, Bool.false_eq_true, false_or] at prog
        simp [outE, prog]
      | some x =>
        obtain ⟨o, ho, _⟩ := unV_sound ht (pres x g)
        cases o <;> simp [outE, g, ho, okOf, errOf]
    · intro v hv
      simp only [outE, Option.bind_eq_some_iff, okOf_eq] at hv
      obtain ⟨x, hx, hv⟩ := hv
      obtain ⟨o, ho, hf⟩ := unV_sound ht (pres x hx)
      rw [ho] at hv
      exact hf v (Option.some.inj hv)
  | .isNull e n, t, ht => by
    simp only [typeExpr, Option.map_eq_some_iff] at ht
    obtain ⟨s, hs, rfl⟩ := ht
    obtain ⟨prog, _⟩ := outE_sound h e s hs
    refine ⟨by simpa [outE] using prog, fun v hv => ?_⟩
    simp only [outE, Option.map_eq_some_iff] at hv
    obtain ⟨_, _, rfl⟩ := hv
    rfl
  | .binary op l r, t, ht => by
    simp only [typeExpr, Option.bind_eq_some_iff] at ht
    obtain ⟨a, ha, b, hb, ht⟩ := ht
    obtain ⟨pl, sl⟩ := outE_sound h l a ha
    obtain ⟨pr, sr⟩ := outE_sound h r b hb
    constructor
    · cases gl : (outE env l).1 with
      | none =>
        simp only [gl, Option.isSome_none, Bool.false_eq_true, false_or] at pl
        simp [outE, pl]
      | some x =>
        cases gr : (outE env r).1 with
        | none =>
          simp only [gr, Option.isSome_none, Bool.false_eq_true, false_or] at pr
          simp [outE, pr]
        | some y =>
          obtain ⟨o, ho, _⟩ := binV_sound ht (sl x gl) (sr y gr)
          cases o with
          | err => simp [outE, gl, gr, binErr, ho, errOf]
          | ok v =>
            left
            simp only [outE, gl, gr, binOut]
            split
            · split <;> simp [ho, okOf]
            · simp [ho, okOf]
    · intro v hv
      simp only [outE, binOut] at hv
      have general : ((outE env l).1.bind fun x => (outE env r).1.bind fun y => okOf (binV op x y))
          = some v → fits v t = true := by
        intro g
        simp only [Option.bind_eq_some_iff, okOf_eq] at g
        obtain ⟨x, hx, y, hy, hv⟩ := g
        obtain ⟨o, ho, hf⟩ := binV_sound ht (sl x hx) (sr y hy)
        rw [ho] at hv
        exact hf v (Option.some.inj hv)
      split at hv
      · rename_i z hz
        split at hv
        · cases hv; exact absorb_fits hz ht
        · exact general hv
      · exact general hv

/-- Typing soundness for expressions, stated on the relation: a well-typed expression has an
outcome (a value or an error), and every value outcome is a value of its type. -/
theorem eval_progress {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) {e : Expr}
    {t : STy} (ht : typeExpr scope e = some t) : ∃ o, Eval env e o := by
  rcases (outE_sound h e t ht).1 with g | g
  · obtain ⟨v, hv⟩ := Option.isSome_iff_exists.1 g
    exact ⟨_, ((eval_iff env e).1 v).2 hv⟩
  · exact ⟨_, (eval_iff env e).2.2 g⟩

theorem eval_preservation {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) {e : Expr}
    {t : STy} (ht : typeExpr scope e = some t) {v : Val} (hv : Eval env e (.ok v)) :
    fits v t = true :=
  (outE_sound h e t ht).2 v (((eval_iff env e).1 v).1 hv)

end BqClosed

namespace BqClosed

/-! ### Queries -/

theorem mem_selectExprs {e : Expr} {items : List Item} {w : Option Expr} :
    e ∈ selectExprs items w ↔ w = some e ∨ ∃ a, Item.expr e a ∈ items := by
  simp only [selectExprs, List.mem_append, Option.mem_toList, List.mem_filterMap]
  constructor
  · rintro (h | ⟨i, hi, he⟩)
    · exact Or.inl (by simpa [eq_comm] using h)
    · cases i with
      | expr e' a => simp at he; subst he; exact Or.inr ⟨a, hi⟩
      | star => simp at he
  · rintro (h | ⟨a, hi⟩)
    · exact Or.inl (by simp [h])
    · exact Or.inr ⟨_, hi, rfl⟩

theorem typeItems_expr {scope : List (Src Ty)} :
    ∀ {items : List Item} {ts : List STy}, typeItems scope items = some ts →
      ∀ {e a}, Item.expr e a ∈ items → ∃ t, typeExpr scope e = some t
  | [], _, _, _, _, hm => by simp at hm
  | .expr e' a' :: rest, ts, h, e, a, hm => by
    simp only [typeItems] at h
    split at h
    · simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨t, ht, ts', hts, _⟩ := h
      rcases List.mem_cons.1 hm with g | g
      · cases g; exact ⟨t, ht⟩
      · exact typeItems_expr hts g
    · cases h
  | .star :: rest, ts, h, e, a, hm => by
    simp only [typeItems, Option.map_eq_some_iff] at h
    obtain ⟨ts', hts, _⟩ := h
    rcases List.mem_cons.1 hm with g | g
    · cases g
    · exact typeItems_expr hts g

theorem selectExprs_typed {scope : List (Src Ty)} {items : List Item} {w : Option Expr}
    {ts : List STy} (hw : whereOk scope w = true) (hi : typeItems scope items = some ts)
    {e : Expr} (he : e ∈ selectExprs items w) : ∃ t, typeExpr scope e = some t := by
  rcases mem_selectExprs.1 he with rfl | ⟨a, ha⟩
  · simp only [whereOk, Option.any_eq_true] at hw
    obtain ⟨t, ht, _⟩ := hw
    exact ⟨t, ht⟩
  · exact typeItems_expr hi ha

theorem keepFn_sub {w : Expr} : ∀ {envs kept : List Env}, keepFn w envs = some kept →
    ∀ x ∈ kept, x ∈ envs
  | [], kept, h => by simp [keepFn] at h; subst h; simp
  | env :: envs, kept, h => by
    simp only [keepFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨v, _, k, hk, rfl⟩ := h
    intro x hx
    split at hx
    · rcases List.mem_cons.1 hx with rfl | g
      · exact List.mem_cons_self
      · exact List.mem_cons_of_mem _ (keepFn_sub hk x g)
    · exact List.mem_cons_of_mem _ (keepFn_sub hk x hx)

theorem keepOpt_sub {w : Option Expr} {envs kept : List Env} (h : keepOpt w envs = some kept) :
    ∀ x ∈ kept, x ∈ envs := by
  cases w with
  | none => simp [keepOpt] at h; subst h; exact fun _ hx => hx
  | some w => exact keepFn_sub h

theorem keepFn_some {w : Expr} : ∀ {envs : List Env}, (∀ env ∈ envs, (outE env w).1.isSome = true) →
    (keepFn w envs).isSome = true
  | [], _ => rfl
  | env :: envs, h => by
    obtain ⟨v, hv⟩ := Option.isSome_iff_exists.1 (h env List.mem_cons_self)
    obtain ⟨k, hk⟩ := Option.isSome_iff_exists.1
      (keepFn_some (envs := envs) fun x hx => h x (List.mem_cons_of_mem _ hx))
    simp [keepFn, hv, hk]

theorem itemsFn_some {env : Env} : ∀ {items : List Item},
    (∀ e a, Item.expr e a ∈ items → (outE env e).1.isSome = true) → (itemsFn env items).isSome = true
  | [], _ => rfl
  | .expr e a :: rest, h => by
    obtain ⟨v, hv⟩ := Option.isSome_iff_exists.1 (h e a List.mem_cons_self)
    obtain ⟨r, hr⟩ := Option.isSome_iff_exists.1
      (itemsFn_some (items := rest) fun e a hm => h e a (List.mem_cons_of_mem _ hm))
    simp [itemsFn, hv, hr]
  | .star :: rest, h => by
    obtain ⟨r, hr⟩ := Option.isSome_iff_exists.1
      (itemsFn_some (items := rest) fun e a hm => h e a (List.mem_cons_of_mem _ hm))
    simp [itemsFn, hr]

theorem projFn_some {items : List Item} : ∀ {envs : List Env},
    (∀ env ∈ envs, (itemsFn env items).isSome = true) → (projFn items envs).isSome = true
  | [], _ => rfl
  | env :: envs, h => by
    obtain ⟨r, hr⟩ := Option.isSome_iff_exists.1 (h env List.mem_cons_self)
    obtain ⟨rs, hrs⟩ := Option.isSome_iff_exists.1
      (projFn_some (envs := envs) fun x hx => h x (List.mem_cons_of_mem _ hx))
    simp [projFn, hr, hrs]

theorem projFn_mem {items : List Item} : ∀ {envs : List Env} {rows : List Row},
    projFn items envs = some rows → ∀ row ∈ rows, ∃ env ∈ envs, itemsFn env items = some row
  | [], rows, h => by simp [projFn] at h; subst h; simp
  | env :: envs, rows, h => by
    simp only [projFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨r, hr, rs, hrs, rfl⟩ := h
    intro row hrow
    rcases List.mem_cons.1 hrow with rfl | g
    · exact ⟨env, List.mem_cons_self, hr⟩
    · obtain ⟨x, hx, hxr⟩ := projFn_mem hrs row g
      exact ⟨x, List.mem_cons_of_mem _ hx, hxr⟩

theorem rowFits_append : ∀ {a b : Row} {s t : List STy}, rowFits a s = true → rowFits b t = true →
    rowFits (a ++ b) (s ++ t) = true
  | [], _, [], _, _, h => h
  | v :: vs, _, u :: us, _, h₁, h₂ => by
    simp only [List.cons_append, rowFits, Bool.and_eq_true] at h₁ ⊢
    exact ⟨h₁.1, rowFits_append h₁.2 h₂⟩
  | [], _, _ :: _, _, h, _ => by simp [rowFits] at h
  | _ :: _, _, [], _, h, _ => by simp [rowFits] at h

theorem srcStar_fits {s : Src Val} {t : Src Ty} (h : SrcRel (fun v t => fits v (.typed t) = true) s t) :
    rowFits (s.cols.map Prod.snd) (t.cols.map fun c => .typed c.2) = true := by
  obtain ⟨sa, sc⟩ := s
  obtain ⟨ta, tc⟩ := t
  obtain ⟨-, hc⟩ := h
  change Forall2 _ sc tc at hc
  induction hc with
  | nil => rfl
  | cons hc _ ihc => simp [rowFits, hc.2, ihc]

theorem starVals_fits {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) :
    rowFits (starVals env) (scope.flatMap fun s => s.cols.map fun c => .typed c.2) = true := by
  induction h with
  | nil => rfl
  | cons hs _ ih =>
    simp only [starVals, List.flatMap_cons] at ih ⊢
    exact rowFits_append (srcStar_fits hs) ih

theorem itemsFn_fits {env : Env} {scope : List (Src Ty)} (h : EnvFits env scope) :
    ∀ {items : List Item} {ts : List STy} {row : Row}, typeItems scope items = some ts →
      itemsFn env items = some row → rowFits row ts = true
  | [], ts, row, ht, hr => by
    simp [typeItems] at ht; simp [itemsFn] at hr; subst ht; subst hr; rfl
  | .expr e a :: rest, ts, row, ht, hr => by
    simp only [typeItems] at ht
    split at ht
    · simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at ht
      obtain ⟨t, het, ts', hts, rfl⟩ := ht
      simp only [itemsFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at hr
      obtain ⟨v, hv, r, hr', rfl⟩ := hr
      simp only [rowFits, Bool.and_eq_true]
      exact ⟨(outE_sound h e t het).2 v hv, itemsFn_fits h hts hr'⟩
    · cases ht
  | .star :: rest, ts, row, ht, hr => by
    simp only [typeItems, Option.map_eq_some_iff] at ht
    obtain ⟨ts', hts, rfl⟩ := ht
    simp only [itemsFn, Option.map_eq_some_iff] at hr
    obtain ⟨r, hr', rfl⟩ := hr
    exact rowFits_append (starVals_fits h) (itemsFn_fits h hts hr')

theorem fits_finalize {v : Val} {s : STy} (h : fits v s = true) : fits v (.typed s.finalize) = true := by
  cases s with
  | null => cases v <;> simp_all [fits]
  | typed t => exact h

theorem rowFits_finalize : ∀ {row : Row} {ts : List STy}, rowFits row ts = true →
    rowFits row (ts.map fun s => .typed s.finalize) = true
  | [], [], _ => rfl
  | v :: vs, t :: ts, h => by
    simp only [rowFits, Bool.and_eq_true, List.map_cons] at h ⊢
    exact ⟨fits_finalize h.1, rowFits_finalize h.2⟩
  | [], _ :: _, h => by simp [rowFits] at h
  | _ :: _, [], h => by simp [rowFits] at h

theorem fits_sup_left {v : Val} {a b : STy} {t : Ty} (hv : fits v a = true) (h : sup a b = some t) :
    fits v (.typed t) = true := by
  cases a with
  | null => cases v <;> simp_all [fits]
  | typed u =>
    cases b with
    | null => simp [sup] at h; subst h; exact hv
    | typed w =>
      simp only [sup] at h
      split at h
      · cases h; exact hv
      · cases h

theorem fits_sup_right {v : Val} {a b : STy} {t : Ty} (hv : fits v b = true) (h : sup a b = some t) :
    fits v (.typed t) = true := by
  cases b with
  | null => cases v <;> simp_all [fits]
  | typed u =>
    cases a with
    | null => simp [sup] at h; subst h; exact hv
    | typed w =>
      simp only [sup] at h
      split at h
      · rename_i g; cases h; subst g; exact hv
      · cases h

theorem supCols_left : ∀ {row : Row} {a b ts : List STy}, rowFits row a = true →
    supCols a b = some ts → rowFits row ts = true
  | [], [], [], ts, _, h => by simp [supCols] at h; subst h; rfl
  | v :: vs, x :: xs, y :: ys, ts, hr, h => by
    simp only [supCols, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨t, ht, ts', hts, rfl⟩ := h
    simp only [rowFits, Bool.and_eq_true] at hr ⊢
    exact ⟨fits_sup_left hr.1 ht, supCols_left hr.2 hts⟩
  | [], _ :: _, _, _, hr, _ => by simp [rowFits] at hr
  | _ :: _, [], _, _, hr, _ => by simp [rowFits] at hr
  | _, [], _ :: _, _, _, h => by simp [supCols] at h
  | _, _ :: _, [], _, _, h => by simp [supCols] at h

theorem supCols_right : ∀ {row : Row} {a b ts : List STy}, rowFits row b = true →
    supCols a b = some ts → rowFits row ts = true
  | [], [], [], ts, _, h => by simp [supCols] at h; subst h; rfl
  | v :: vs, x :: xs, y :: ys, ts, hr, h => by
    simp only [supCols, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨t, ht, ts', hts, rfl⟩ := h
    simp only [rowFits, Bool.and_eq_true] at hr ⊢
    exact ⟨fits_sup_right hr.1 ht, supCols_right hr.2 hts⟩
  | [], _, _ :: _, _, hr, _ => by simp [rowFits] at hr
  | _ :: _, _, [], _, hr, _ => by simp [rowFits] at hr
  | _, [], _ :: _, _, _, h => by simp [supCols] at h
  | _, _ :: _, [], _, _, h => by simp [supCols] at h

theorem srcOf_fits (q : Query) (a : Option String) {row : Row} {ts : List STy}
    (h : rowFits row ts = true) :
    SrcRel (fun v t => fits v (.typed t) = true) (srcOf q a row) ⟨a, q.names.zip (ts.map STy.finalize)⟩ := by
  refine ⟨rfl, ?_⟩
  simp only [srcOf]
  generalize q.names = names
  induction names generalizing row ts with
  | nil => exact .nil
  | cons n names ih =>
    cases row with
    | nil => cases ts with
      | nil => exact .nil
      | cons _ _ => simp [rowFits] at h
    | cons v vs =>
      cases ts with
      | nil => simp [rowFits] at h
      | cons t ts =>
        simp only [rowFits, Bool.and_eq_true] at h
        exact .cons ⟨rfl, fits_finalize h.1⟩ (ih h.2)

mutual
theorem typeSet_sound : ∀ (q : Query) (ts : List STy), q.typeSet = some ts →
    ((outQ q).1.isSome = true ∨ (outQ q).2 = true) ∧
      ∀ rows, (outQ q).1 = some rows → ∀ row ∈ rows, rowFits row ts = true
  | .select items f w, ts, ht => by
    simp only [Query.typeSet] at ht
    split at ht
    · simp only [Option.bind_eq_some_iff] at ht
      obtain ⟨scope, hsc, ht⟩ := ht
      split at ht
      · rename_i hw
        obtain ⟨pf, sf⟩ := scope_sound f scope hsc
        constructor
        · by_cases herr : (outQ (.select items f w)).2 = true
          · exact Or.inr herr
          · left
            cases g : (outF f).1 with
            | none =>
              simp only [g, Option.isSome_none, Bool.false_eq_true, false_or] at pf
              exact absurd (by simp [outQ, pf]) herr
            | some envs =>
              have rowOk : ∀ env ∈ envs, ∀ e ∈ selectExprs items w, (outE env e).2 = false := by
                intro env he e hm
                cases c : (outE env e).2
                · rfl
                · exact absurd (by
                    simp only [outQ, selErr, g, Bool.or_eq_true, Option.any_some, List.any_eq_true]
                    exact Or.inr (Or.inl ⟨env, he, e, hm, c⟩)) herr
              have valued : ∀ env ∈ envs, ∀ e ∈ selectExprs items w, (outE env e).1.isSome = true := by
                intro env he e hm
                obtain ⟨t, het⟩ := selectExprs_typed hw ht hm
                rcases (outE_sound (sf envs g env he) e t het).1 with v | v
                · exact v
                · rw [rowOk env he e hm] at v; cases v
              have hk : (keepOpt w envs).isSome = true := by
                cases w with
                | none => rfl
                | some w =>
                  exact keepFn_some fun env he =>
                    valued env he w (mem_selectExprs.2 (Or.inl rfl))
              obtain ⟨kept, hkept⟩ := Option.isSome_iff_exists.1 hk
              have hp : (projFn items kept).isSome = true :=
                projFn_some fun env he => itemsFn_some fun e a hm =>
                  valued env (keepOpt_sub hkept env he) e (mem_selectExprs.2 (Or.inr ⟨a, hm⟩))
              obtain ⟨rows, hrows⟩ := Option.isSome_iff_exists.1 hp
              simp [outQ, g, hkept, hrows]
        · intro rows hrows row hrow
          simp only [outQ, Option.bind_eq_some_iff] at hrows
          obtain ⟨envs, g, kept, hkept, hp⟩ := hrows
          obtain ⟨env, hm, hi⟩ := projFn_mem hp row hrow
          exact itemsFn_fits (sf envs g env (keepOpt_sub hkept env hm)) ht hi
      · cases ht
    · cases ht
  | .paren q, ts, ht => by
    simp only [Query.typeSet, Option.map_eq_some_iff] at ht
    obtain ⟨ts', hts, rfl⟩ := ht
    obtain ⟨p, s⟩ := typeSet_sound q ts' hts
    exact ⟨p, fun rows h row hrow => rowFits_finalize (s rows h row hrow)⟩
  | .unionAll l r, ts, ht => by
    simp only [Query.typeSet, Option.bind_eq_some_iff] at ht
    obtain ⟨a, ha, b, hb, ht⟩ := ht
    obtain ⟨pl, sl⟩ := typeSet_sound l a ha
    obtain ⟨pr, sr⟩ := typeSet_sound r b hb
    constructor
    · cases gl : (outQ l).1 with
      | none =>
        simp only [gl, Option.isSome_none, Bool.false_eq_true, false_or] at pl
        simp [outQ, pl]
      | some x =>
        cases gr : (outQ r).1 with
        | none =>
          simp only [gr, Option.isSome_none, Bool.false_eq_true, false_or] at pr
          simp [outQ, pr]
        | some y => simp [outQ, gl, gr]
    · intro rows hrows row hrow
      simp only [outQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at hrows
      obtain ⟨x, gx, y, gy, rfl⟩ := hrows
      rcases List.mem_append.1 hrow with g | g
      · exact supCols_left (sl x gx row g) ht
      · exact supCols_right (sr y gy row g) ht

theorem scope_sound : ∀ (f : From) (scope : List (Src Ty)), f.scope = some scope →
    ((outF f).1.isSome = true ∨ (outF f).2 = true) ∧
      ∀ envs, (outF f).1 = some envs → ∀ env ∈ envs, EnvFits env scope
  | .nil, scope, h => by
    simp only [From.scope, Option.some.injEq] at h
    subst h
    refine ⟨by simp [outF], fun envs he env hm => ?_⟩
    simp only [outF, Option.some.injEq] at he
    subst he
    simp only [List.mem_singleton] at hm
    subst hm
    exact .nil
  | .cons q a rest, scope, h => by
    simp only [From.scope, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨ts, hts, sc, hsc, rfl⟩ := h
    obtain ⟨pq, sq⟩ := typeSet_sound q ts hts
    obtain ⟨pr, sr⟩ := scope_sound rest sc hsc
    constructor
    · cases gq : (outQ q).1 with
      | none =>
        simp only [gq, Option.isSome_none, Bool.false_eq_true, false_or] at pq
        simp [outF, pq]
      | some rows =>
        cases gr : (outF rest).1 with
        | none =>
          simp only [gr, Option.isSome_none, Bool.false_eq_true, false_or] at pr
          simp [outF, pr]
        | some envs =>
          left
          simp only [outF, fromOut, gq, gr]
          split <;> simp
    · intro envs he env hm
      simp only [outF, fromOut] at he
      split at he
      · cases he; simp at hm
      · simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at he
        obtain ⟨rows, gq, es, gr, rfl⟩ := he
        simp only [crossRows, List.mem_flatMap, List.mem_map] at hm
        obtain ⟨row, hrow, e, he, rfl⟩ := hm
        exact .cons (srcOf_fits q a (sq rows gq row hrow)) (sr es gr e he)
end

/-- Typing soundness for queries, on the relation: a well-typed closed query has an outcome. -/
theorem evalQ_progress {q : Query} {ts : List Ty} (h : typeQuery q = some ts) : ∃ o, EvalQ q o := by
  simp only [typeQuery, Option.map_eq_some_iff] at h
  obtain ⟨ss, hss, _⟩ := h
  rcases (typeSet_sound q ss hss).1 with g | g
  · obtain ⟨rows, hr⟩ := Option.isSome_iff_exists.1 g
    exact ⟨_, ((evalQ_iff q).1 rows).2 hr⟩
  · exact ⟨_, (evalQ_iff q).2.2 g⟩

/-- Every row of a value outcome fits the output column types (`INT64` values in range). -/
theorem evalQ_preservation {q : Query} {ts : List Ty} (h : typeQuery q = some ts) {rows : List Row}
    (hr : EvalQ q (.ok rows)) : ∀ row ∈ rows, rowFits row (ts.map .typed) = true := by
  simp only [typeQuery, Option.map_eq_some_iff] at h
  obtain ⟨ss, hss, rfl⟩ := h
  intro row hrow
  have := rowFits_finalize ((typeSet_sound q ss hss).2 rows (((evalQ_iff q).1 rows).1 hr) row hrow)
  simpa [List.map_map] using this

end BqClosed
