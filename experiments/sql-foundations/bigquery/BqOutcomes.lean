import BqDynamic

/-!
# The outcome sets, computed

Every outcome set of the relational semantics has the shape "at most one value, and possibly
an error". `outE` and `outQ` compute that pair, and the `*_iff` theorems prove it is exactly the
relation's outcome set. Consequences: a value outcome is unique (determinism), and an
expression without `AND`/`OR` has exactly one outcome.
-/

namespace BqClosed

def okOf : Option (Res Val) → Option Val
  | some (.ok v) => some v
  | _ => none

def errOf : Option (Res Val) → Bool
  | some .err => true
  | _ => false

def binOut (op : BinOp) (a b : Option Val) : Option Val :=
  match absorb op with
  | some z => if a = some z ∨ b = some z then some z else a.bind fun x => b.bind fun y => okOf (binV op x y)
  | none => a.bind fun x => b.bind fun y => okOf (binV op x y)

def binErr (op : BinOp) (a b : Option Val) : Bool :=
  match a, b with
  | some x, some y => errOf (binV op x y)
  | _, _ => false

/-- The value outcome (if any) and whether an error is an outcome. -/
def outE (env : Env) : Expr → Option Val × Bool
  | .lit l => (some (litVal l), false)
  | .ref r => (resolve env r, false)
  | .paren e => outE env e
  | .unary op e =>
    ((outE env e).1.bind fun v => okOf (unV op v),
     (outE env e).2 || (outE env e).1.any fun v => errOf (unV op v))
  | .isNull e n => ((outE env e).1.map fun v => .bool ((v == .null) != n), (outE env e).2)
  | .binary op l r =>
    (binOut op (outE env l).1 (outE env r).1,
     (outE env l).2 || (outE env r).2 || binErr op (outE env l).1 (outE env r).1)

theorem okOf_eq {o : Option (Res Val)} {v : Val} : okOf o = some v ↔ o = some (.ok v) := by
  rcases o with _ | _ | _ <;> simp [okOf]

theorem errOf_eq {o : Option (Res Val)} : errOf o = true ↔ o = some .err := by
  rcases o with _ | _ | _ <;> simp [errOf]

/-- The absorbing value decides `AND`/`OR` whatever the other operand is. -/
theorem binV_absorb_left {op : BinOp} {z y : Val} {o : Res Val} (hz : absorb op = some z)
    (h : binV op z y = some o) : o = .ok z := by
  cases op <;> simp [absorb] at hz <;> subst hz <;>
    cases y <;> simp [binV, truth, and3, or3, ofTruth] at h <;> (try cases ‹Bool›) <;>
    simp_all

theorem binV_absorb_right {op : BinOp} {x z : Val} {o : Res Val} (hz : absorb op = some z)
    (h : binV op x z = some o) : o = .ok z := by
  cases op <;> simp [absorb] at hz <;> subst hz <;>
    cases x <;> simp [binV, truth, and3, or3, ofTruth] at h <;> (try cases ‹Bool›) <;>
    simp_all

theorem eval_iff (env : Env) : ∀ e : Expr,
    (∀ v, Eval env e (.ok v) ↔ (outE env e).1 = some v) ∧ (Eval env e .err ↔ (outE env e).2 = true)
  | .lit l => by
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h; rfl
    · simp [outE] at h; subst h; exact .lit l
    · cases h
    · simp [outE] at h
  | .ref r => by
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h; simpa [outE]
    · exact .ref (by simpa [outE] using h)
    · cases h
    · simp [outE] at h
  | .paren e => by
    have ih := eval_iff env e
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with | paren h => exact (ih.1 v).1 h
    · exact .paren ((ih.1 v).2 h)
    · cases h with | paren h => exact ih.2.1 h
    · exact .paren (ih.2.2 h)
  | .unary op e => by
    have ih := eval_iff env e
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | unary he hv => simp [outE, (ih.1 _).1 he, okOf_eq, hv]
    · simp only [outE, Option.bind_eq_some_iff, okOf_eq] at h
      obtain ⟨x, hx, hv⟩ := h
      exact .unary ((ih.1 x).2 hx) hv
    · cases h with
      | unary he hv => simp [outE, (ih.1 _).1 he, errOf_eq, hv]
      | unaryErr he => simp [outE, ih.2.1 he]
    · simp only [outE, Bool.or_eq_true, Option.any_eq_true, errOf_eq] at h
      rcases h with h | ⟨x, hx, hv⟩
      · exact .unaryErr (ih.2.2 h)
      · exact .unary ((ih.1 x).2 hx) hv
  | .isNull e n => by
    have ih := eval_iff env e
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | isNull _ he => simp [outE, (ih.1 _).1 he]
    · simp only [outE, Option.map_eq_some_iff] at h
      obtain ⟨x, hx, rfl⟩ := h
      exact .isNull n ((ih.1 x).2 hx)
    · cases h with
      | isNullErr _ he => simpa [outE] using ih.2.1 he
    · exact .isNullErr n (ih.2.2 (by simpa [outE] using h))
  | .binary op l r => by
    have il := eval_iff env l
    have ir := eval_iff env r
    refine ⟨fun v => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | binary hl hr hv =>
        have ha := (il.1 _).1 hl
        have hb := (ir.1 _).1 hr
        simp only [outE, binOut]
        rw [ha, hb]
        split
        · rename_i z hz
          split
          · rename_i hor
            rcases hor with g | g
            · rw [Option.some.inj g] at hv; cases binV_absorb_left hz hv; rfl
            · rw [Option.some.inj g] at hv; cases binV_absorb_right hz hv; rfl
          · simp [okOf_eq, hv]
        · simp [okOf_eq, hv]
      | skipL _ hz hl =>
        simp [outE, binOut, hz, (il.1 _).1 hl]
      | skipR _ hz hr =>
        simp [outE, binOut, hz, (ir.1 _).1 hr]
    · simp only [outE, binOut] at h
      have general : ((outE env l).1.bind fun x => (outE env r).1.bind fun y => okOf (binV op x y))
          = some v → Eval env (.binary op l r) (.ok v) := by
        intro g
        simp only [Option.bind_eq_some_iff, okOf_eq] at g
        obtain ⟨x, hx, y, hy, hv⟩ := g
        exact .binary ((il.1 x).2 hx) ((ir.1 y).2 hy) hv
      split at h
      · rename_i z hz
        split at h
        · rename_i hor
          cases h
          rcases hor with g | g
          · exact .skipL r hz ((il.1 _).2 g)
          · exact .skipR l hz ((ir.1 _).2 g)
        · exact general h
      · exact general h
    · cases h with
      | binary hl hr hv => simp [outE, binErr, (il.1 _).1 hl, (ir.1 _).1 hr, errOf_eq, hv]
      | errL _ hl => simp [outE, il.2.1 hl]
      | errR _ hr => simp [outE, ir.2.1 hr]
    · simp only [outE, Bool.or_eq_true] at h
      rcases h with (g | g) | g
      · exact .errL r (il.2.2 g)
      · exact .errR l (ir.2.2 g)
      · unfold binErr at g
        split at g
        · rename_i x y hx hy
          exact .binary ((il.1 x).2 hx) ((ir.1 y).2 hy) (errOf_eq.1 g)
        · simp at g

/-- Determinism of values: two value outcomes of one expression are equal. -/
theorem eval_ok_unique {env : Env} {e : Expr} {v w : Val}
    (h₁ : Eval env e (.ok v)) (h₂ : Eval env e (.ok w)) : v = w := by
  have := ((eval_iff env e).1 v).1 h₁
  rw [((eval_iff env e).1 w).1 h₂] at this
  exact Option.some.inj this.symm

end BqClosed

namespace BqClosed

/-- Without `AND`/`OR` an expression cannot both produce a value and fail. -/
theorem orderFree_single (env : Env) : ∀ e : Expr, e.orderFree = true →
    (outE env e).1.isSome = true → (outE env e).2 = false
  | .lit _, _, _ => rfl
  | .ref _, _, _ => rfl
  | .paren e, h, hv => orderFree_single env e h hv
  | .unary op e, h, hv => by
    simp only [outE, Option.isSome_bind, Option.any_eq_true, Bool.or_eq_false_iff] at hv ⊢
    have hv' : (outE env e).1.isSome = true := by
      cases g : (outE env e).1 <;> simp_all
    refine ⟨orderFree_single env e h hv', ?_⟩
    cases g : (outE env e).1 with
    | none => simp
    | some x =>
      simp only [Option.any_some]
      simp only [g] at hv
      cases k : unV op x with
      | none => simp [k, okOf] at hv
      | some o => cases o <;> simp_all [okOf, errOf]
  | .isNull e _, h, hv => by
    simp only [outE, Option.isSome_map] at hv ⊢
    exact orderFree_single env e h hv
  | .binary op l r, h, hv => by
    simp only [Expr.orderFree, Bool.and_eq_true, Bool.not_eq_true'] at h
    obtain ⟨⟨hop, hl⟩, hr⟩ := h
    have hz : absorb op = none := by cases op <;> simp_all [absorb, BinOp.isLogic]
    simp only [outE, binOut, hz, Bool.or_eq_false_iff] at hv ⊢
    cases ga : (outE env l).1 with
    | none => simp [ga] at hv
    | some x =>
      cases gb : (outE env r).1 with
      | none => simp [ga, gb] at hv
      | some y =>
        rw [ga, gb] at hv
        refine ⟨⟨orderFree_single env l hl (by simp [ga]), orderFree_single env r hr (by simp [gb])⟩, ?_⟩
        simp only [Option.bind_some] at hv
        simp only [binErr]
        cases k : binV op x y with
        | none => simp [k, okOf] at hv
        | some o => cases o <;> simp_all [okOf, errOf]

/-- Determinism: an expression without `AND`/`OR` has at most one outcome. -/
theorem orderFree_unique {env : Env} {e : Expr} (h : e.orderFree = true) {o₁ o₂ : Res Val}
    (h₁ : Eval env e o₁) (h₂ : Eval env e o₂) : o₁ = o₂ := by
  have iff := eval_iff env e
  cases o₁ with
  | ok v =>
    cases o₂ with
    | ok w => rw [eval_ok_unique h₁ h₂]
    | err =>
      have hv := (iff.1 v).1 h₁
      have := orderFree_single env e h (by simp [hv])
      simp [iff.2.1 h₂] at this
  | err =>
    cases o₂ with
    | ok w =>
      have hv := (iff.1 w).1 h₂
      have := orderFree_single env e h (by simp [hv])
      simp [iff.2.1 h₁] at this
    | err => rfl

/-! ### Queries -/

def keepFn (w : Expr) : List Env → Option (List Env)
  | [] => some []
  | env :: envs => (outE env w).1.bind fun v =>
      (keepFn w envs).map fun k => if v = .bool true then env :: k else k

def keepOpt : Option Expr → List Env → Option (List Env)
  | none, envs => some envs
  | some w, envs => keepFn w envs

def itemsFn (env : Env) : List Item → Option Row
  | [] => some []
  | .expr e _ :: rest => (outE env e).1.bind fun v => (itemsFn env rest).map (v :: ·)
  | .star :: rest => (itemsFn env rest).map (starVals env ++ ·)

def projFn (items : List Item) : List Env → Option (List Row)
  | [] => some []
  | env :: envs => (itemsFn env items).bind fun row => (projFn items envs).map (row :: ·)

def crossRows (q : Query) (a : Option String) (rows : List Row) (envs : List Env) : List Env :=
  rows.flatMap fun row => envs.map (srcOf q a row :: ·)

def fromOut (q : Query) (a : Option String) (rows? : Option (List Row))
    (envs? : Option (List Env)) : Option (List Env) :=
  if (rows?.any List.isEmpty || envs?.any List.isEmpty) = true then some []
  else rows?.bind fun rows => envs?.map (crossRows q a rows)

def selErr (items : List Item) (w : Option Expr) (envs? : Option (List Env)) : Bool :=
  envs?.any (fun envs => envs.any fun env => (selectExprs items w).any fun e => (outE env e).2) ||
  (selectExprs items w).any fun e => e.subterms.any fun s => s.colFree && (outE [] s).2

mutual
def outQ : Query → Option (List Row) × Bool
  | .select items f w =>
    ((outF f).1.bind fun envs => (keepOpt w envs).bind (projFn items),
     (outF f).2 || selErr items w (outF f).1)
  | .paren q => outQ q
  | .unionAll l r => ((outQ l).1.bind fun a => (outQ r).1.map (a ++ ·), (outQ l).2 || (outQ r).2)

def outF : From → Option (List Env) × Bool
  | .nil => (some [[]], false)
  | .cons q a rest => (fromOut q a (outQ q).1 (outF rest).1, (outQ q).2 || (outF rest).2)
end

theorem keep_iff {w : Option Expr} {envs kept : List Env} :
    Keep w envs kept ↔ keepOpt w envs = some kept := by
  cases w with
  | none =>
    constructor
    · intro h; cases h; rfl
    · intro h; simp [keepOpt] at h; subst h; exact .all _
  | some w =>
    induction envs generalizing kept with
    | nil =>
      constructor
      · intro h; cases h; rfl
      · intro h; simp [keepOpt, keepFn] at h; subst h; exact .nil w
    | cons env envs ih =>
      simp only [keepOpt] at ih
      constructor
      · intro h
        cases h with
        | keep hw hk => simp [keepOpt, keepFn, ((eval_iff env w).1 _).1 hw, ih.1 hk]
        | drop hw hv hk => simp [keepOpt, keepFn, ((eval_iff env w).1 _).1 hw, ih.1 hk, hv]
      · intro h
        simp only [keepOpt, keepFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
        obtain ⟨v, hv, k, hk, rfl⟩ := h
        by_cases t : v = .bool true
        · subst t; simp only [if_true]
          exact .keep (((eval_iff env w).1 _).2 hv) (ih.2 hk)
        · simp only [t, if_false]
          exact .drop (((eval_iff env w).1 _).2 hv) t (ih.2 hk)

theorem items_iff {env : Env} {items : List Item} {row : Row} :
    ItemsOk env items row ↔ itemsFn env items = some row := by
  induction items generalizing row with
  | nil =>
    constructor
    · intro h; cases h; rfl
    · intro h; simp [itemsFn] at h; subst h; exact .nil
  | cons item items ih =>
    cases item with
    | expr e a =>
      constructor
      · intro h
        cases h with
        | expr he hr => simp [itemsFn, ((eval_iff env e).1 _).1 he, ih.1 hr]
      · intro h
        simp only [itemsFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
        obtain ⟨v, hv, r, hr, rfl⟩ := h
        exact .expr (((eval_iff env e).1 _).2 hv) (ih.2 hr)
    | star =>
      constructor
      · intro h
        cases h with
        | star hr => simp [itemsFn, ih.1 hr]
      · intro h
        simp only [itemsFn, Option.map_eq_some_iff] at h
        obtain ⟨r, hr, rfl⟩ := h
        exact .star (ih.2 hr)

theorem proj_iff {items : List Item} {envs : List Env} {rows : List Row} :
    Proj items envs rows ↔ projFn items envs = some rows := by
  induction envs generalizing rows with
  | nil =>
    constructor
    · intro h; cases h; rfl
    · intro h; simp [projFn] at h; subst h; exact .nil
  | cons env envs ih =>
    constructor
    · intro h
      cases h with
      | cons hi hp => simp [projFn, items_iff.1 hi, ih.1 hp]
    · intro h
      simp only [projFn, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨row, hrow, rs, hrs, rfl⟩ := h
      exact .cons (items_iff.2 hrow) (ih.2 hrs)

theorem crossRows_nil (q : Query) (a : Option String) (rows : List Row) :
    crossRows q a rows [] = [] := by
  simp [crossRows]

mutual
theorem evalQ_iff : ∀ q : Query,
    (∀ rows, EvalQ q (.ok rows) ↔ (outQ q).1 = some rows) ∧ (EvalQ q .err ↔ (outQ q).2 = true)
  | .select items f w => by
    have ih := evalFrom_iff f
    refine ⟨fun rows => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | select hf hk hp => simp [outQ, (ih.1 _).1 hf, keep_iff.1 hk, proj_iff.1 hp]
    · simp only [outQ, Option.bind_eq_some_iff] at h
      obtain ⟨envs, hf, kept, hk, hp⟩ := h
      exact .select ((ih.1 _).2 hf) (keep_iff.2 hk) (proj_iff.2 hp)
    · cases h with
      | fromErr hf => simp [outQ, ih.2.1 hf]
      | rowErr hf hm he hev =>
        simp only [outQ, selErr, (ih.1 _).1 hf, Bool.or_eq_true, Option.any_some, List.any_eq_true]
        exact Or.inr (Or.inl ⟨_, hm, _, he, ((eval_iff _ _).2.1 hev)⟩)
      | constErr he hs hc hev =>
        simp only [outQ, selErr, Bool.or_eq_true, List.any_eq_true, Bool.and_eq_true]
        exact Or.inr (Or.inr ⟨_, he, _, hs, hc, (eval_iff _ _).2.1 hev⟩)
    · simp only [outQ, selErr, Bool.or_eq_true, Option.any_eq_true, List.any_eq_true,
        Bool.and_eq_true] at h
      rcases h with h | ⟨envs, hf, env, hm, e, he, hev⟩ | ⟨e, he, s, hs, hc, hev⟩
      · exact .fromErr (ih.2.2 h)
      · exact .rowErr ((ih.1 _).2 hf) hm he ((eval_iff _ _).2.2 hev)
      · exact .constErr he hs hc ((eval_iff _ _).2.2 hev)
  | .paren q => by
    have ih := evalQ_iff q
    refine ⟨fun rows => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with | paren h => exact (ih.1 _).1 h
    · exact .paren ((ih.1 _).2 h)
    · cases h with | paren h => exact ih.2.1 h
    · exact .paren (ih.2.2 h)
  | .unionAll l r => by
    have il := evalQ_iff l
    have ir := evalQ_iff r
    refine ⟨fun rows => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | union hl hr => simp [outQ, (il.1 _).1 hl, (ir.1 _).1 hr]
    · simp only [outQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨a, ha, b, hb, rfl⟩ := h
      exact .union ((il.1 _).2 ha) ((ir.1 _).2 hb)
    · cases h with
      | unionErrL _ hl => simp [outQ, il.2.1 hl]
      | unionErrR _ hr => simp [outQ, ir.2.1 hr]
    · simp only [outQ, Bool.or_eq_true] at h
      rcases h with h | h
      · exact .unionErrL r (il.2.2 h)
      · exact .unionErrR l (ir.2.2 h)

theorem evalFrom_iff : ∀ f : From,
    (∀ envs, EvalFrom f (.ok envs) ↔ (outF f).1 = some envs) ∧ (EvalFrom f .err ↔ (outF f).2 = true)
  | .nil => by
    refine ⟨fun envs => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h; rfl
    · simp [outF] at h; subst h; exact .nil
    · cases h
    · simp [outF] at h
  | .cons q a rest => by
    have iq := evalQ_iff q
    have ir := evalFrom_iff rest
    refine ⟨fun envs => ⟨fun h => ?_, fun h => ?_⟩, ⟨fun h => ?_, fun h => ?_⟩⟩
    · cases h with
      | cons hq hr =>
        rename_i rows envs
        simp only [outF, fromOut, (iq.1 _).1 hq, (ir.1 _).1 hr, Option.any_some,
          Option.bind_some, Option.map_some]
        cases rows with
        | nil => simp
        | cons row rows =>
          cases envs with
          | nil => simp
          | cons e es => simp [crossRows]
      | emptyHead hq => simp [outF, fromOut, (iq.1 _).1 hq]
      | emptyTail hr => simp [outF, fromOut, (ir.1 _).1 hr]
    · simp only [outF, fromOut] at h
      split at h
      · rename_i hor
        cases h
        simp only [Bool.or_eq_true, Option.any_eq_true, List.isEmpty_iff] at hor
        rcases hor with ⟨x, g, rfl⟩ | ⟨x, g, rfl⟩
        · exact .emptyHead ((iq.1 _).2 g)
        · exact .emptyTail ((ir.1 _).2 g)
      · simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
        obtain ⟨rows, hq, es, hr, rfl⟩ := h
        exact .cons ((iq.1 _).2 hq) ((ir.1 _).2 hr)
    · cases h with
      | errHead hq => simp [outF, iq.2.1 hq]
      | errTail hr => simp [outF, ir.2.1 hr]
    · simp only [outF, Bool.or_eq_true] at h
      rcases h with h | h
      · exact .errHead (iq.2.2 h)
      · exact .errTail (ir.2.2 h)
end

/-- Determinism of values: a query has at most one result row list (in the listed order;
results are observed as bags). -/
theorem evalQ_ok_unique {q : Query} {a b : List Row}
    (h₁ : EvalQ q (.ok a)) (h₂ : EvalQ q (.ok b)) : a = b := by
  have := ((evalQ_iff q).1 a).1 h₁
  rw [((evalQ_iff q).1 b).1 h₂] at this
  exact Option.some.inj this.symm

end BqClosed
