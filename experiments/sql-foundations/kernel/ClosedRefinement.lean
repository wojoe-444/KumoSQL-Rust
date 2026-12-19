import ClosedKernel
import ClosedLower
import ClosedDenote
import BqEquiv

/-!
# The closed kernel refines the BigQuery closed-query specification (VP-02)

`ClosedKernel` and `ClosedLower` are generated with `--kernel` from the production Rust
(`closed_kernel.rs`, `closed_lower.rs`). `BqClosed` (`experiments/sql-foundations/bigquery`) is
an independent specification of BigQuery written from its documentation, and `ClosedDenote`
says which `BqClosed` query each parsed AST denotes. The main theorem, `decide_queries_sound`,
says that whenever the production decision `ClosedLower.decide_queries l r cn` returns
`some n`, both ASTs denote queries, the two are equivalent in BigQuery (`EquivOk`: same output
types, names agreeing case-insensitively when `cn` is set, the same bag of rows, and no
possible error), and `n` is the number of rows.

The proof goes through `eraseQ`, a map from specification syntax to the kernel IR used only
here: lowering an AST gives the erasure of its denotation (`lower_query_denote`), and every
kernel function on an erasure computes what the specification computes on the query
(`infer_query_erase`, `query_names_erase`, `eval_query_erase`).
-/

namespace ClosedRefinement

open ClosedKernel BqClosed

/-! ## Values, types and names -/

/-- The kernel's lower-case form of a name. -/
abbrev low (s : String) : String := Rust.to_ascii_lowercase s

theorem low_eq_iff {a b : String} : low a = low b ↔ nameKey a = nameKey b := by
  simp [low, Rust.to_ascii_lowercase, nameKey]

def val : CValue → Val
  | .Null => .null
  | .Bool b => .bool b
  | .Int i => .int i.toInt
  | .Str s => .str s

theorem val_inj : ∀ {a b : CValue}, val a = val b → a = b
  | .Null, .Null, _ => rfl
  | .Bool _, .Bool _, h => by simp [val] at h; rw [h]
  | .Int _, .Int _, h => by simp [val] at h; rw [Int64.toInt_inj.mp h]
  | .Str _, .Str _, h => by simp [val] at h; rw [h]
  | .Null, .Bool _, h | .Null, .Int _, h | .Null, .Str _, h
  | .Bool _, .Null, h | .Bool _, .Int _, h | .Bool _, .Str _, h
  | .Int _, .Null, h | .Int _, .Bool _, h | .Int _, .Str _, h
  | .Str _, .Null, h | .Str _, .Bool _, h | .Str _, .Int _, h => by simp [val] at h

def cty : Ty → CType
  | .int64 => .Int64
  | .bool => .Bool
  | .string => .Str

theorem cty_inj : ∀ {a b : Ty}, cty a = cty b → a = b := by
  intro a b h; cases a <;> cases b <;> first | rfl | cases h

def cOf : STy → CType
  | .null => .Null
  | .typed t => cty t

theorem finalized_cOf (s : STy) : finalized (cOf s) = cty s.finalize := by
  rcases s with _ | ⟨_ | _ | _⟩ <;> rfl

def cop : BinOp → CBinOp
  | .add => .Add | .sub => .Sub | .mul => .Mul
  | .eq => .Eq | .ne => .NotEq | .lt => .Lt | .le => .LtEq | .gt => .Gt | .ge => .GtEq
  | .and => .And | .or => .Or

/-! ## Erasure: specification syntax to kernel IR -/

def eraseE : Expr → Option CExpr
  | .lit .null => some .Null
  | .lit (.bool b) => some (.Bool b)
  | .lit (.int i) => if inRange i then some (.Int (Int64.ofInt i)) else none
  | .lit (.string s) => some (.Str s)
  | .ref (.col n) => if asciiName n then some (.Column [low n]) else none
  | .ref (.qual a n) => if asciiName a && asciiName n then some (.Column [low a, low n]) else none
  | .paren e => eraseE e
  | .unary .neg e => (eraseE e).map .Neg
  | .unary .not e => (eraseE e).map .Not
  | .isNull e n => (eraseE e).map (.IsNull · n)
  | .binary op l r => (eraseE l).bind fun x => (eraseE r).map fun y => .Binary x (cop op) y

def eraseItem : Item → Option CItem
  | .expr e a => if a.all asciiName then (eraseE e).map (.Expr ((a.or (implicitName e)).map low))
    else none
  | .star => some .Star

def eraseItems : List Item → Option (List CItem)
  | [] => some []
  | i :: is => (eraseItem i).bind fun k => (eraseItems is).map (k :: ·)

def eraseWhere : Option Expr → Option (Option CExpr)
  | none => some none
  | some e => (eraseE e).map some

mutual
def eraseQ : Query → Option CQuery
  | .select items f w => (eraseF f).bind fun fs => (eraseWhere w).bind fun kw =>
      (eraseItems items).map fun ks => .Select (.mk fs kw ks)
  | .paren q => (eraseQ q).map .Paren
  | .unionAll l r => (eraseQ l).bind fun x => (eraseQ r).map (.UnionAll x)

def eraseF : From → Option (List CSource)
  | .nil => some []
  | .cons q a rest => if a.all asciiName then
      (eraseQ q).bind fun k => (eraseF rest).map (.mk (a.map low) k :: ·)
    else none
end

/-! ## Scopes -/

/-- The kernel view of one `FROM` item: lower-case names, cells mapped by `g`. -/
def kCols (g : β → α) (s : Src β) : List (Option String × α) := s.cols.map fun c => (c.1.map low, g c.2)

def kT (s : Src Ty) : TypeSource := ⟨s.alias.map low, kCols cty s⟩
def kV (s : Src CValue) : RowSource := ⟨s.alias.map low, kCols id s⟩

theorem named_low (o : Option String) (n : String) : named (o.map low) (low n) = o.any (sameName n) := by
  cases o with
  | none => rfl
  | some m =>
    simp only [named, Rust.as_deref_eq, Option.map_some, Option.any_some, sameName]
    rw [Bool.eq_iff_iff]
    simp only [beq_iff_eq, Option.some.injEq, low_eq_iff]
    exact eq_comm

theorem hits_kCols (g : β → α) (s : Src β) (n : String) :
    ((kCols g s).filter (fun x => match x with | (m, _) => named m (low n))).map
      (fun x => match x with | (_, t) => t) = (s.hits n).map g := by
  obtain ⟨a, cols⟩ := s
  simp only [kCols, Src.hits]
  induction cols with
  | nil => rfl
  | cons c cs ih =>
    obtain ⟨m, b⟩ := c
    simp only [List.map_cons, List.filterMap_cons] at ih ⊢
    cases h : m.any (sameName n) <;> simp [named_low, h, ih]

theorem hasCol_kCols (g : β → α) (s : Src β) (n : String) :
    (kCols g s).any (fun x => match x with | (m, _) => named m (low n)) = s.hasCol n := by
  obtain ⟨a, cols⟩ := s
  simp only [kCols, Src.hasCol, List.any_map]
  congr 1
  funext c
  simp [named_low]

/-- The kernel's one-element match is `single?`. -/
theorem match_single (xs : List α) :
    (match xs with | [t] => some t | _ => none) = single? xs := by
  rcases xs with _ | ⟨_, _ | _⟩ <;> rfl

theorem single_map (g : β → α) (xs : List β) : single? (xs.map g) = (single? xs).map g := by
  rcases xs with _ | ⟨_, _ | _⟩ <;> rfl

theorem hits_map (h : β → γ) (s : Src β) (n : String) : (s.map h).hits n = (s.hits n).map h := by
  obtain ⟨a, cols⟩ := s
  simp only [Src.map, Src.hits]
  induction cols with
  | nil => rfl
  | cons c cs ih =>
    obtain ⟨m, b⟩ := c
    simp only [List.map_cons, List.filterMap_cons] at ih ⊢
    cases hc : m.any (sameName n) <;> simp [ih]

theorem resolve_map (h : β → γ) (sc : List (Src β)) (r : Ref) :
    resolve (sc.map (Src.map h)) r = (resolve sc r).map h := by
  have alias : ∀ n, (sc.map (Src.map h)).any (Src.isAlias n) = sc.any (Src.isAlias n) := by
    intro n; rw [List.any_map]; rfl
  have col : ∀ n, (sc.map (Src.map h)).any (Src.hasCol n) = sc.any (Src.hasCol n) := by
    intro n; simp [List.any_map, Function.comp_def, Src.hasCol, Src.map]; rfl
  cases r with
  | col n =>
    simp only [resolve, alias]
    split
    · rfl
    · simp [List.flatMap_map, hits_map, ← List.map_flatMap, single_map]
  | qual a n =>
    simp only [resolve, col]
    split
    · rfl
    · have : (sc.map (Src.map h)).filter (Src.isAlias a) = (sc.filter (Src.isAlias a)).map (Src.map h) := by
        rw [List.filter_map]; congr 1
      rw [this, single_map]
      cases single? (sc.filter (Src.isAlias a)) <;> simp [hits_map, single_map]

/-- The kernel parts of a reference. -/
def refParts : Ref → List String
  | .col n => [low n]
  | .qual a n => [low a, low n]

theorem type_hits_kT (s : Src Ty) (n : String) : type_hits (kT s) (low n) = (s.hits n).map cty :=
  hits_kCols cty s n

theorem value_hits_kV (s : Src CValue) (n : String) : value_hits (kV s) (low n) = s.hits n := by
  have := hits_kCols (id : CValue → CValue) s n
  rw [List.map_id] at this
  exact this

theorem any_alias_kT (sc : List (Src Ty)) (n : String) :
    (sc.map kT).any (fun s => named s.alias (low n)) = sc.any (Src.isAlias n) := by
  simp only [List.any_map, Function.comp_def, kT, named_low]; rfl

theorem any_alias_kV (sc : List (Src CValue)) (n : String) :
    (sc.map kV).any (fun s => named s.alias (low n)) = sc.any (Src.isAlias n) := by
  simp only [List.any_map, Function.comp_def, kV, named_low]; rfl

theorem any_col_kT (sc : List (Src Ty)) (n : String) :
    (sc.map kT).any (fun s => type_has_column s (low n)) = sc.any (Src.hasCol n) := by
  simp only [List.any_map, Function.comp_def, type_has_column, Rust.any, Rust.iter_eq]
  congr 1; funext s; exact hasCol_kCols cty s n

theorem any_col_kV (sc : List (Src CValue)) (n : String) :
    (sc.map kV).any (fun s => value_has_column s (low n)) = sc.any (Src.hasCol n) := by
  simp only [List.any_map, Function.comp_def, value_has_column, Rust.any, Rust.iter_eq]
  congr 1; funext s; exact hasCol_kCols id s n

theorem filter_alias_kT (sc : List (Src Ty)) (n : String) :
    (sc.map kT).filter (fun s => named s.alias (low n)) = (sc.filter (Src.isAlias n)).map kT := by
  rw [List.filter_map]; congr 1; apply List.filter_congr; intro s _; simp [kT, named_low, Src.isAlias]

theorem filter_alias_kV (sc : List (Src CValue)) (n : String) :
    (sc.map kV).filter (fun s => named s.alias (low n)) = (sc.filter (Src.isAlias n)).map kV := by
  rw [List.filter_map]; congr 1; apply List.filter_congr; intro s _; simp [kV, named_low, Src.isAlias]

theorem resolve_type_kT (sc : List (Src Ty)) (r : Ref) :
    resolve_type (sc.map kT) (refParts r) = (resolve sc r).map cty := by
  cases r with
  | col n =>
    simp only [resolve_type, refParts, Rust.iter_eq, Rust.any, Rust.collect_eq, Rust.flat_map_eq,
      Rust.as_slice_eq, any_alias_kT, List.flatMap_map, type_hits_kT, ← List.map_flatMap]
    simp only [resolve]
    split
    · rfl
    · rcases sc.flatMap (Src.hits n) with _ | ⟨_, _ | _⟩ <;> rfl
  | qual a n =>
    simp only [resolve_type, refParts, Rust.iter_eq, Rust.any, Rust.collect_eq, Rust.filter_list,
      Rust.as_slice_eq, any_col_kT, filter_alias_kT]
    simp only [resolve]
    split
    · rfl
    · rcases sc.filter (Src.isAlias a) with _ | ⟨s, _ | _⟩
      · rfl
      · simp only [List.map_cons, List.map_nil, type_hits_kT, single?, Option.bind_some]
        rcases s.hits n with _ | ⟨_, _ | _⟩ <;> rfl
      · rfl

theorem resolve_value_kV (sc : List (Src CValue)) (r : Ref) :
    resolve_value (sc.map kV) (refParts r) = resolve sc r := by
  cases r with
  | col n =>
    simp only [resolve_value, refParts, Rust.iter_eq, Rust.any, Rust.collect_eq, Rust.flat_map_eq,
      Rust.as_slice_eq, any_alias_kV, List.flatMap_map, value_hits_kV, Rust.clone_eq]
    simp only [resolve]
    split
    · rfl
    · rcases sc.flatMap (Src.hits n) with _ | ⟨_, _ | _⟩ <;> rfl
  | qual a n =>
    simp only [resolve_value, refParts, Rust.iter_eq, Rust.any, Rust.collect_eq, Rust.filter_list,
      Rust.as_slice_eq, any_col_kV, filter_alias_kV, Rust.clone_eq]
    simp only [resolve]
    split
    · rfl
    · rcases sc.filter (Src.isAlias a) with _ | ⟨s, _ | _⟩
      · rfl
      · simp only [List.map_cons, List.map_nil, value_hits_kV, single?, Option.bind_some]
        rcases s.hits n with _ | ⟨_, _ | _⟩ <;> rfl
      · rfl

/-! ## Typing: an equation -/

theorem numeric_cOf (s : STy) : numeric (cOf s) = s.accepts .int64 := by
  rcases s with _ | ⟨_ | _ | _⟩ <;> rfl

theorem boolean_cOf (s : STy) : boolean (cOf s) = s.accepts .bool := by
  rcases s with _ | ⟨_ | _ | _⟩ <;> rfl

theorem binary_type_cOf (op : BinOp) (a b : STy) :
    binary_type (cop op) (cOf a) (cOf b) = (binTy op a b).map cOf := by
  cases op <;> rcases a with _ | ⟨_ | _ | _⟩ <;> rcases b with _ | ⟨_ | _ | _⟩ <;> rfl

theorem erase_ref {r : Ref} {k : CExpr} (h : eraseE (.ref r) = some k) :
    r.ascii = true ∧ k = .Column (refParts r) := by
  cases r with
  | col n =>
    simp only [eraseE] at h
    split at h
    · rename_i hr; cases h; exact ⟨by simpa [Ref.ascii] using hr, rfl⟩
    · cases h
  | qual a n =>
    simp only [eraseE] at h
    split at h
    · rename_i hr; cases h; exact ⟨by simpa [Ref.ascii] using hr, rfl⟩
    · cases h

/-- Expression typing: the kernel computes the specification's type of every erasure. -/
theorem infer_expr_erase (sc : List (Src Ty)) :
    ∀ (e : Expr) (k : CExpr), eraseE e = some k → infer_expr k (sc.map kT) = (typeExpr sc e).map cOf
  | .lit l, k, h => by
    cases l with
    | int i =>
      simp only [eraseE] at h
      split at h
      · rename_i hi; cases h; simp [infer_expr, typeExpr, litTy, hi, cOf, cty]
      · cases h
    | null => simp only [eraseE, Option.some.injEq] at h; subst h; rfl
    | bool => simp only [eraseE, Option.some.injEq] at h; subst h; rfl
    | string => simp only [eraseE, Option.some.injEq] at h; subst h; rfl
  | .ref r, k, h => by
    obtain ⟨ha, rfl⟩ := erase_ref h
    simp only [infer_expr, resolve_type_kT, typeExpr, ha, if_true, Option.map_map]
    rfl
  | .paren e, k, h => infer_expr_erase sc e k h
  | .unary op e, k, h => by
    cases op <;> simp only [eraseE, Option.map_eq_some_iff] at h <;> obtain ⟨x, hx, rfl⟩ := h <;>
      simp only [infer_expr, infer_expr_erase sc e x hx, typeExpr] <;>
      rcases typeExpr sc e with _ | _ | ⟨_ | _ | _⟩ <;> rfl
  | .isNull e n, k, h => by
    simp only [eraseE, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, rfl⟩ := h
    simp only [infer_expr, infer_expr_erase sc e x hx, typeExpr]
    rcases typeExpr sc e with _ | _ <;> rfl
  | .binary op l r, k, h => by
    simp only [eraseE, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, y, hy, rfl⟩ := h
    simp only [infer_expr, infer_expr_erase sc l x hx, infer_expr_erase sc r y hy, typeExpr]
    rcases typeExpr sc l with _ | a <;> rcases typeExpr sc r with _ | b <;>
      simp [binary_type_cOf]

theorem star_types_kT (sc : List (Src Ty)) :
    star_types (sc.map kT) = (sc.flatMap fun s => s.cols.map fun c => STy.typed c.2).map cOf := by
  simp only [star_types, kT, kCols, Rust.collect_eq, Rust.flat_map_eq, Rust.iter_eq, Rust.map_list,
    List.flatMap_map, List.map_flatMap, List.map_map]
  congr 1

theorem infer_items_erase (sc : List (Src Ty)) :
    ∀ (items : List Item) (ks : List CItem), eraseItems items = some ks →
      infer_items ks (sc.map kT) = (typeItems sc items).map (·.map cOf)
  | [], ks, h => by simp only [eraseItems, Option.some.injEq] at h; subst h; rfl
  | .expr e a :: rest, ks, h => by
    simp only [eraseItems, eraseItem, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨k, hk, tail, ht, rfl⟩ := h
    split at hk
    · rename_i ha
      simp only [Option.map_eq_some_iff] at hk
      obtain ⟨x, hx, rfl⟩ := hk
      simp only [infer_items, infer_expr_erase sc e x hx, infer_items_erase sc rest tail ht,
        typeItems, ha, if_true]
      rcases typeExpr sc e with _ | t <;> rcases typeItems sc rest with _ | ts <;> rfl
    · cases hk
  | .star :: rest, ks, h => by
    simp only [eraseItems, eraseItem, Option.bind_eq_some_iff, Option.map_eq_some_iff,
      Option.some.injEq] at h
    obtain ⟨k, rfl, tail, ht, rfl⟩ := h
    simp only [infer_items, infer_items_erase sc rest tail ht, typeItems, star_types_kT]
    rcases typeItems sc rest with _ | ts <;> simp

theorem eraseItems_shape : ∀ {items : List Item} {ks : List CItem}, eraseItems items = some ks →
    ks.isEmpty = items.isEmpty ∧
      (ks.any fun i => match i with | .Star => true | _ => false) = items.contains .star
  | [], ks, h => by simp only [eraseItems, Option.some.injEq] at h; subst h; simp
  | i :: rest, ks, h => by
    simp only [eraseItems, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨k, hk, tail, ht, rfl⟩ := h
    have ih := (eraseItems_shape ht).2
    cases i with
    | expr e a =>
      simp only [eraseItem] at hk
      split at hk
      · simp only [Option.map_eq_some_iff] at hk
        obtain ⟨x, _, rfl⟩ := hk
        simp [ih]
      · cases hk
    | star => simp only [eraseItem, Option.some.injEq] at hk; subst hk; simp

theorem eraseItems_any {items : List Item} {ks : List CItem} (h : eraseItems items = some ks)
    (p : CItem → Bool) (h1 : p .Star = true) (h2 : ∀ n e, p (.Expr n e) = false) :
    Rust.any ks p = items.contains .star := by
  have := (eraseItems_shape h).2
  simp only [Rust.any]
  rw [← this]
  congr 1; funext i; cases i <;> simp [h1, h2]

theorem nodup_map_inj {f : α → β} (hf : ∀ a b, f a = f b → a = b) :
    ∀ {l : List α}, (l.map f).Nodup ↔ l.Nodup
  | [] => by simp
  | a :: l => by
    simp only [List.map_cons, List.nodup_cons, List.mem_map, nodup_map_inj hf]
    constructor
    · rintro ⟨h, n⟩; exact ⟨fun m => h ⟨a, m, rfl⟩, n⟩
    · rintro ⟨h, n⟩; exact ⟨fun ⟨b, m, e⟩ => h (hf b a e ▸ m), n⟩

theorem all_distinct_iff : ∀ (xs : List String), all_distinct xs = decide xs.Nodup
  | [] => by simp [all_distinct]
  | x :: xs => by
    simp only [all_distinct, Rust.contains, all_distinct_iff xs, List.nodup_cons]
    by_cases h : x ∈ xs <;> simp [h]

theorem distinct_aliases (as : List String) :
    all_distinct (as.map low) = decide (as.map nameKey).Nodup := by
  rw [all_distinct_iff]
  have : as.map low = (as.map nameKey).map String.mk := by
    simp only [List.map_map]; rfl
  rw [this, Bool.eq_iff_iff]
  simp only [decide_eq_true_eq]
  exact nodup_map_inj (fun a b e => by cases e; rfl)

theorem supertype_cOf (a b : STy) : supertype (cOf a) (cOf b) = (sup a b).map cty := by
  rcases a with _ | ⟨_ | _ | _⟩ <;> rcases b with _ | ⟨_ | _ | _⟩ <;> rfl

theorem supertypes_cOf : ∀ (a b : List STy),
    supertypes (a.map cOf) (b.map cOf) = (supCols a b).map (·.map cOf)
  | [], [] => rfl
  | [], _ :: _ => rfl
  | _ :: _, [] => rfl
  | x :: xs, y :: ys => by
    simp only [List.map_cons, supertypes, supertype_cOf, supCols, supertypes_cOf xs ys]
    rcases sup x y with _ | t <;> rcases supCols xs ys with _ | ts <;> rfl

theorem scope_cols (names : List (Option String)) (ts : List STy) :
    (Rust.zip (names.map (·.map low)) ((ts.map cOf).map finalized)) =
      kCols cty ⟨none, names.zip (ts.map STy.finalize)⟩ := by
  simp only [Rust.zip, kCols, List.map_map, Function.comp_def, finalized_cOf]
  induction names generalizing ts with
  | nil => rfl
  | cons n ns ih =>
    cases ts with
    | nil => rfl
    | cons t ts => simp only [List.map_cons, List.zip_cons_cons, ih]

mutual
/-- Query typing and output names: the kernel computes the specification's column types (before
the final `INT64` for untyped `NULL`) and its names, in lower case. -/
theorem infer_query_erase : ∀ (q : Query) (k : CQuery), eraseQ q = some k →
    infer_query k = q.typeSet.map (·.map cOf) ∧ query_names k = q.names.map (·.map low)
  | .select items f w, k, h => by
    simp only [eraseQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨fs, hf, kw, hw, ks, hks, rfl⟩ := h
    obtain ⟨hsc, hfn, hal, hnil, hascii⟩ := infer_sources_erase f fs hf
    obtain ⟨hempty, hstar⟩ := eraseItems_shape hks
    have e3 : Rust.is_some kw = w.isSome := by
      cases w with
      | none => simp only [eraseWhere, Option.some.injEq] at hw; subst hw; rfl
      | some e =>
        simp only [eraseWhere, Option.map_eq_some_iff] at hw
        obtain ⟨_, _, rfl⟩ := hw; rfl
    constructor
    · simp only [infer_query, Rust.iter_eq]
      rw [eraseItems_any hks _ rfl (fun _ _ => rfl)]
      have e1 : Rust.is_empty ks = items.isEmpty := by rw [← hempty]; cases ks <;> rfl
      have e2 : Rust.is_empty fs = f.isNil := by rw [← hnil]; cases fs <;> rfl
      simp only [e1, e2, e3, hal, distinct_aliases]
      have hg : (items.isEmpty || f.isNil && (w.isSome || items.contains .star) ||
          !decide (List.map nameKey f.aliases).Nodup) = !selectShape items f w := by
        simp only [selectShape, hascii, Bool.and_true]
        cases items.isEmpty <;> cases f.isNil <;> cases w <;> cases items.contains .star <;>
          cases decide (List.map nameKey f.aliases).Nodup <;> rfl
      rw [hg]
      simp only [Query.typeSet]
      cases selectShape items f w
      · rfl
      · simp only [Bool.not_true, Bool.false_eq_true, if_false, if_true, hsc]
        rcases f.scope with _ | scope
        · rfl
        · simp only [Option.map_some, Option.bind_some]
          cases w with
          | none =>
            simp only [eraseWhere, Option.some.injEq] at hw
            subst hw
            simp [whereOk, infer_items_erase scope items ks hks]
          | some e =>
            simp only [eraseWhere, Option.map_eq_some_iff] at hw
            obtain ⟨x, hx, rfl⟩ := hw
            simp only [infer_expr_erase scope e x hx, whereOk]
            split
            · rename_i t' ht'
              simp only [Option.map_eq_some_iff] at ht'
              obtain ⟨t, ht, rfl⟩ := ht'
              simp only [ht, Option.any_some, boolean_cOf]
              cases t.accepts .bool <;> simp [infer_items_erase scope items ks hks]
            · rename_i ht'
              simp only [Option.map_eq_none_iff] at ht'
              simp [ht']
    · simp only [query_names, Rust.collect_eq, Rust.flat_map_eq, Rust.iter_eq, Rust.clone_eq, hfn,
        Query.names, List.map_flatMap]
      clear hsc hfn hal hnil hascii hempty hstar hf hw
      induction items generalizing ks with
      | nil => simp only [eraseItems, Option.some.injEq] at hks; subst hks; rfl
      | cons i rest ih =>
        simp only [eraseItems, Option.bind_eq_some_iff, Option.map_eq_some_iff] at hks
        obtain ⟨c, hc, tail, ht, rfl⟩ := hks
        simp only [List.flatMap_cons, ih tail ht]
        cases i with
        | expr e a =>
          simp only [eraseItem] at hc
          split at hc
          · simp only [Option.map_eq_some_iff] at hc
            obtain ⟨x, _, rfl⟩ := hc
            rfl
          · cases hc
        | star => simp only [eraseItem, Option.some.injEq] at hc; subst hc; rfl
  | .paren q, k, h => by
    simp only [eraseQ, Option.map_eq_some_iff] at h
    obtain ⟨k', hk, rfl⟩ := h
    obtain ⟨ht, hn⟩ := infer_query_erase q k' hk
    refine ⟨?_, by simpa [query_names, Query.names] using hn⟩
    simp only [infer_query, ht, Query.typeSet]
    rcases q.typeSet with _ | ts
    · rfl
    · simp only [Option.map_some, Rust.collect_eq, Rust.into_iter_eq, Rust.map_list, List.map_map,
        Option.some.injEq]
      apply List.map_congr_left; intro a _; exact finalized_cOf a
  | .unionAll l r, k, h => by
    simp only [eraseQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, y, hy, rfl⟩ := h
    obtain ⟨hl, hln⟩ := infer_query_erase l x hx
    obtain ⟨hr, _⟩ := infer_query_erase r y hy
    refine ⟨?_, by simpa [query_names, Query.names] using hln⟩
    simp only [infer_query, hl, hr, Query.typeSet]
    rcases l.typeSet with _ | a
    · rfl
    · rcases r.typeSet with _ | b
      · rfl
      · simp [supertypes_cOf]

theorem infer_sources_erase : ∀ (f : From) (ks : List CSource), eraseF f = some ks →
    infer_sources ks = f.scope.map (·.map kT) ∧ from_names ks = f.names.map (·.map low) ∧
      from_aliases ks = f.aliases.map low ∧ ks.isEmpty = f.isNil ∧ f.aliases.all asciiName = true
  | .nil, ks, h => by
    simp only [eraseF, Option.some.injEq] at h; subst h
    exact ⟨rfl, rfl, rfl, rfl, rfl⟩
  | .cons q a rest, ks, h => by
    simp only [eraseF] at h
    split at h
    · rename_i ha
      simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨k, hk, tail, ht, rfl⟩ := h
      obtain ⟨hq, hqn⟩ := infer_query_erase q k hk
      obtain ⟨hs, hn, hal, _, hasc⟩ := infer_sources_erase rest tail ht
      refine ⟨?_, ?_, ?_, rfl, ?_⟩
      · simp only [infer_sources, hq, hs, From.scope, hqn]
        rcases q.typeSet with _ | ts
        · rfl
        · rcases rest.scope with _ | sc
          · rfl
          · simp only [Option.map_some, Option.bind_some, Rust.collect_eq, Rust.into_iter_eq,
              Rust.map_list, Rust.clone_eq, Rust.chain_eq, List.map_cons, List.singleton_append,
              Option.some.injEq, List.cons.injEq, and_true]
            rw [scope_cols]
            rfl
      · simp only [from_names, hqn, hn, From.names, Rust.collect_eq, Rust.chain_eq,
          Rust.into_iter_eq, List.map_append]
      · cases a with
        | none => simpa [from_aliases, From.aliases, CSource.alias] using hal
        | some n => simp [from_aliases, From.aliases, hal, CSource.alias]
      · cases a <;> simp_all [From.aliases]
    · cases h
end

/-! ## Evaluation: a simulation -/

theorem int64Of_checked {r : Int} {z : Int64} (h : Rust.int64Of r = some z) :
    checked r = .ok (.int z.toInt) := by
  have e := Rust.int64Of_toInt h
  unfold Rust.int64Of at h
  split at h
  · rename_i hr
    subst e
    unfold checked
    rw [if_pos (by simp only [inRange, Bool.and_eq_true, decide_eq_true_eq]; exact hr)]
  · cases h

theorem toInt_ofInt_of_inRange {i : Int} (h : inRange i = true) : (Int64.ofInt i).toInt = i := by
  have : Rust.int64Of i = some (Int64.ofInt i) := by
    simp only [inRange, Bool.and_eq_true, decide_eq_true_eq] at h
    unfold Rust.int64Of; rw [if_pos h]
  exact Rust.int64Of_toInt this

theorem compare_int (x y : Int) : compare x y = intCmp x y := by
  unfold intCmp
  by_cases h1 : x < y
  · simp [h1, compare, compareOfLessAndEq]
  · by_cases h2 : y < x
    · have : x ≠ y := by omega
      simp [h1, h2, this, compare, compareOfLessAndEq]
    · have : x = y := by omega
      subst this; simp [compare, compareOfLessAndEq]

theorem compare_nat (x y : Nat) : compare x y = intCmp x y := by
  unfold intCmp
  by_cases h1 : x < y
  · simp [h1, compare, compareOfLessAndEq]
  · by_cases h2 : y < x
    · have : x ≠ y := by omega
      simp [h1, h2, this, compare, compareOfLessAndEq]
    · have : x = y := by omega
      subst this; simp [compare, compareOfLessAndEq]

theorem listCmp_chars : ∀ (xs ys : List Char),
    Rust.listCmp xs ys = lexCmp (xs.map Char.toNat) (ys.map Char.toNat)
  | [], [] => rfl
  | [], _ :: _ => rfl
  | _ :: _, [] => rfl
  | a :: as, b :: bs => by
    simp only [Rust.listCmp, List.map_cons, lexCmp]
    have hc : Rust.Cmp.cmp a b = intCmp a.toNat b.toNat := compare_nat _ _
    rw [hc, listCmp_chars as bs]
    unfold intCmp
    by_cases h1 : (a.toNat : Int) < b.toNat
    · have : a.toNat < b.toNat := by omega
      simp [h1, this]
    · by_cases h2 : (b.toNat : Int) < a.toNat
      · have : b.toNat < a.toNat := by omega
        have : ¬ a.toNat < b.toNat := by omega
        simp [*]
      · have : ¬ a.toNat < b.toNat := by omega
        have : ¬ b.toNat < a.toNat := by omega
        simp [*]

theorem cmp_int64 (x y : Int64) : Rust.cmp x y = intCmp x.toInt y.toInt := compare_int _ _

theorem cmp_string (x y : String) : Rust.cmp x y = strCmp x y := listCmp_chars x.toList y.toList

theorem cmp_bool (x y : Bool) : Rust.cmp x y = BqClosed.boolCmp x y := by
  cases x <;> cases y <;> rfl

theorem truth_val : ∀ a : CValue, BqClosed.truth (val a) = ClosedKernel.truth a := by
  intro a; cases a <;> rfl

theorem negate_sim {a v : CValue} (h : negate a = some v) : unV .neg (val a) = some (.ok (val v)) := by
  cases a with
  | Null => simp only [negate, Option.some.injEq] at h; subst h; rfl
  | Int i =>
    simp only [negate, Rust.map_option, Option.map_eq_some_iff, Rust.checked_neg] at h
    obtain ⟨z, hz, rfl⟩ := h
    simp [unV, val, int64Of_checked hz]
  | Bool _ => simp [negate] at h
  | Str _ => simp [negate] at h

theorem not_sim {a v : CValue} (h : ClosedKernel.not a = some v) :
    unV .not (val a) = some (.ok (val v)) := by
  cases a with
  | Null => simp only [ClosedKernel.not, Option.some.injEq] at h; subst h; rfl
  | Bool b => simp only [ClosedKernel.not, Option.some.injEq] at h; subst h; rfl
  | Int _ => simp [ClosedKernel.not] at h
  | Str _ => simp [ClosedKernel.not] at h

theorem logic_sim {op : BinOp} (hop : op = .and ∨ op = .or) {a b v : CValue}
    (h : binary (cop op) a b = some v) : binV op (val a) (val b) = some (.ok (val v)) := by
  rcases hop with rfl | rfl <;>
  rcases a with _ | ⟨_ | _⟩ | _ | _ <;> rcases b with _ | ⟨_ | _⟩ | _ | _ <;>
    simp [binary, cop, ClosedKernel.truth] at h <;> subst h <;> rfl

theorem arith_sim {op : BinOp} (hop : op = .add ∨ op = .sub ∨ op = .mul) {a b v : CValue}
    (h : binary (cop op) a b = some v) : binV op (val a) (val b) = some (.ok (val v)) := by
  rcases hop with rfl | rfl | rfl <;>
  rcases a with _ | _ | x | _ <;> rcases b with _ | _ | y | _ <;>
    simp [binary, cop, arith] at h <;>
    first
    | (subst h; rfl)
    | (obtain ⟨z, hz, rfl⟩ := h
       simp only [binV, val, arithInt]
       first
       | exact congrArg some (int64Of_checked hz)
       | (simp only [Rust.checked_add, Rust.checked_sub, Rust.checked_mul] at hz
          exact congrArg some (int64Of_checked hz)))

theorem cmp_sim {op : BinOp} (hop : op.isCmp = true) {a b v : CValue}
    (h : binary (cop op) a b = some v) : binV op (val a) (val b) = some (.ok (val v)) := by
  cases op <;> simp only [BinOp.isCmp, Bool.false_eq_true] at hop <;>
  rcases a with _ | _ | _ | _ <;> rcases b with _ | _ | _ | _ <;>
    simp [binary, cop, compare_values] at h <;> subst h <;>
    simp [binV, val, cmpVal, cmpHolds, cmp_int64, cmp_string, cmp_bool]

theorem binary_sim {op : BinOp} {a b v : CValue} (h : binary (cop op) a b = some v) :
    binV op (val a) (val b) = some (.ok (val v)) := by
  cases op
  · exact arith_sim (Or.inl rfl) h
  · exact arith_sim (Or.inr (Or.inl rfl)) h
  · exact arith_sim (Or.inr (Or.inr rfl)) h
  all_goals first
    | exact cmp_sim rfl h
    | exact logic_sim (Or.inl rfl) h
    | exact logic_sim (Or.inr rfl) h

/-- The specification scope of a kernel-valued scope. -/
abbrev sEnv (sc : List (Src CValue)) : BqClosed.Env := sc.map (Src.map val)

/-- Expression evaluation: a kernel value is the specification's only outcome, and no error is
possible. -/
theorem eval_sim (sc : List (Src CValue)) : ∀ (e : Expr) (k : CExpr) (v : CValue),
    eraseE e = some k → eval_expr k (sc.map kV) = some v → outE (sEnv sc) e = (some (val v), false)
  | .lit l, k, v, h, hv => by
    cases l with
    | int i =>
      simp only [eraseE] at h
      split at h
      · rename_i hi
        cases h
        simp only [eval_expr, Option.some.injEq] at hv
        subst hv
        simp [outE, litVal, val, toInt_ofInt_of_inRange hi]
      · cases h
    | null =>
      simp only [eraseE, Option.some.injEq] at h; subst h
      simp only [eval_expr, Option.some.injEq] at hv; subst hv; rfl
    | bool b =>
      simp only [eraseE, Option.some.injEq] at h; subst h
      simp only [eval_expr, Option.some.injEq] at hv; subst hv; rfl
    | string s =>
      simp only [eraseE, Option.some.injEq] at h; subst h
      simp only [eval_expr, Rust.clone_eq, Option.some.injEq] at hv; subst hv; rfl
  | .ref r, k, v, h, hv => by
    obtain ⟨_, rfl⟩ := erase_ref h
    simp only [eval_expr, resolve_value_kV] at hv
    simp [outE, resolve_map, hv]
  | .paren e, k, v, h, hv => eval_sim sc e k v h hv
  | .unary op e, k, v, h, hv => by
    cases op <;> simp only [eraseE, Option.map_eq_some_iff] at h <;> obtain ⟨x, hx, rfl⟩ := h <;>
      simp only [eval_expr] at hv <;> split at hv <;> (try cases hv) <;>
      rename_i w hw <;> have ih := eval_sim sc e x w hx hw
    · simp [outE, ih, negate_sim hv, okOf, errOf]
    · simp [outE, ih, not_sim hv, okOf, errOf]
  | .isNull e n, k, v, h, hv => by
    simp only [eraseE, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, rfl⟩ := h
    simp only [eval_expr] at hv
    split at hv
    · rename_i w hw
      simp only [Option.some.injEq] at hv
      subst hv
      have ih := eval_sim sc e x w hx hw
      simp only [outE, ih, Option.map_some, Prod.mk.injEq, and_true, Option.some.injEq]
      cases w <;> rfl
    · cases hv
  | .binary op l r, k, v, h, hv => by
    simp only [eraseE, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, y, hy, rfl⟩ := h
    simp only [eval_expr] at hv
    split at hv
    · rename_i a ha
      split at hv
      · rename_i b hb
        have il := eval_sim sc l x a hx ha
        have ir := eval_sim sc r y b hy hb
        have hbin := binary_sim hv
        simp only [outE, il, ir, binErr, hbin, errOf, Bool.or_false, Prod.mk.injEq, and_true]
        simp only [binOut]
        split
        · rename_i z hz
          split
          · rename_i hor
            rcases hor with g | g
            · rw [Option.some.inj g] at hbin; cases binV_absorb_left hz hbin; rfl
            · rw [Option.some.inj g] at hbin; cases binV_absorb_right hz hbin; rfl
          · simp [hbin, okOf]
        · simp [hbin, okOf]
      · cases hv
    · cases hv

theorem colFree_erase : ∀ (e : Expr) (k : CExpr), eraseE e = some k → column_free k = e.colFree
  | .lit l, k, h => by
    cases l with
    | int i =>
      simp only [eraseE] at h
      split at h
      · cases h; rfl
      · cases h
    | null | bool _ | string _ => simp only [eraseE, Option.some.injEq] at h; subst h; rfl
  | .ref r, k, h => by obtain ⟨_, rfl⟩ := erase_ref h; rfl
  | .paren e, k, h => colFree_erase e k h
  | .unary op e, k, h => by
    cases op <;> simp only [eraseE, Option.map_eq_some_iff] at h <;> obtain ⟨x, hx, rfl⟩ := h <;>
      simp [column_free, Expr.colFree, colFree_erase e x hx]
  | .isNull e n, k, h => by
    simp only [eraseE, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, rfl⟩ := h
    simp [column_free, Expr.colFree, colFree_erase e x hx]
  | .binary op l r, k, h => by
    simp only [eraseE, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, y, hy, rfl⟩ := h
    simp [column_free, Expr.colFree, colFree_erase l x hx, colFree_erase r y hy]

theorem const_here {e : Expr} {k : CExpr} (h : eraseE e = some k) (hk : constants_ok k = true)
    (he : e.colFree = true) : (outE [] e).2 = false := by
  unfold constants_ok at hk
  simp only [Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true'] at hk
  rcases hk.1 with g | g
  · rw [colFree_erase e k h, he] at g; cases g
  · obtain ⟨w, hw⟩ := Option.isSome_iff_exists.1 g
    have := eval_sim [] e k w h hw
    show (outE (sEnv []) e).2 = false
    rw [this]

/-- The kernel's constant check rules out the specification's constant-folding errors. -/
theorem const_sim : ∀ (e : Expr) (k : CExpr), eraseE e = some k → constants_ok k = true →
    ∀ s ∈ e.subterms, s.colFree = true → (outE [] s).2 = false
  | .lit l, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_singleton] at hs; subst hs; exact const_here h hk hc
  | .ref r, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_singleton] at hs; subst hs; exact const_here h hk hc
  | .paren e, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_cons] at hs
    rcases hs with rfl | hs
    · have : eraseE e = some k := h
      simpa [outE, Expr.colFree] using const_here this hk hc
    · exact const_sim e k h hk s hs hc
  | .unary op e, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_cons] at hs
    rcases hs with rfl | hs
    · exact const_here h hk hc
    · cases op <;> simp only [eraseE, Option.map_eq_some_iff] at h <;> obtain ⟨x, hx, rfl⟩ := h <;>
        (unfold constants_ok at hk; simp only [Bool.and_eq_true] at hk) <;>
        exact const_sim e x hx hk.2 s hs hc
  | .isNull e n, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_cons] at hs
    rcases hs with rfl | hs
    · exact const_here h hk hc
    · simp only [eraseE, Option.map_eq_some_iff] at h
      obtain ⟨x, hx, rfl⟩ := h
      unfold constants_ok at hk; simp only [Bool.and_eq_true] at hk
      exact const_sim e x hx hk.2 s hs hc
  | .binary op l r, k, h, hk, s, hs, hc => by
    simp only [Expr.subterms, List.mem_cons, List.mem_append] at hs
    rcases hs with rfl | hs | hs
    · exact const_here h hk hc
    all_goals
      simp only [eraseE, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨x, hx, y, hy, rfl⟩ := h
      unfold constants_ok at hk; simp only [Bool.and_eq_true] at hk
    · exact const_sim l x hx hk.2.1 s hs hc
    · exact const_sim r y hy hk.2.2 s hs hc

theorem selectExprs_cons_expr (e : Expr) (a : Option String) (rest : List Item) :
    selectExprs (.expr e a :: rest) none = e :: selectExprs rest none := by simp [selectExprs]

theorem selectExprs_cons_star (rest : List Item) :
    selectExprs (.star :: rest) none = selectExprs rest none := by simp [selectExprs]

theorem selectExprs_where (items : List Item) (w : Option Expr) :
    selectExprs items w = w.toList ++ selectExprs items none := by simp [selectExprs]

theorem star_values_kV (sc : List (Src CValue)) :
    (star_values (sc.map kV)).map val = starVals (sEnv sc) := by
  simp only [star_values, starVals, sEnv, kV, kCols, Rust.collect_eq, Rust.flat_map_eq, Rust.iter_eq,
    Rust.map_list, Rust.clone_eq, List.flatMap_map, List.map_flatMap, List.map_map, Src.map]
  rfl

/-- Projection: the kernel row is the specification's row, and no item can fail. -/
theorem project_sim (sc : List (Src CValue)) : ∀ (items : List Item) (ks : List CItem),
    eraseItems items = some ks → ∀ row, project ks (sc.map kV) = some row →
      itemsFn (sEnv sc) items = some (row.map val) ∧
        ∀ e ∈ selectExprs items none, (outE (sEnv sc) e).2 = false
  | [], ks, h, row, hr => by
    simp only [eraseItems, Option.some.injEq] at h; subst h
    simp only [project, Option.some.injEq] at hr; subst hr
    simp [itemsFn, selectExprs]
  | .expr e a :: rest, ks, h, row, hr => by
    simp only [eraseItems, eraseItem, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨c, hc, tail, ht, rfl⟩ := h
    split at hc
    · simp only [Option.map_eq_some_iff] at hc
      obtain ⟨x, hx, rfl⟩ := hc
      simp only [project] at hr
      split at hr
      · rename_i v hv
        split at hr
        · rename_i tl htl
          simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.chain_eq, Option.some.injEq] at hr
          subst hr
          have ie := eval_sim sc e x v hx hv
          obtain ⟨ih1, ih2⟩ := project_sim sc rest tail ht tl htl
          refine ⟨by simp [itemsFn, ie, ih1], ?_⟩
          intro e' he'
          rw [selectExprs_cons_expr, List.mem_cons] at he'
          rcases he' with rfl | he'
          · rw [ie]
          · exact ih2 e' he'
        · cases hr
      · cases hr
    · cases hc
  | .star :: rest, ks, h, row, hr => by
    simp only [eraseItems, eraseItem, Option.bind_eq_some_iff, Option.map_eq_some_iff,
      Option.some.injEq] at h
    obtain ⟨c, rfl, tail, ht, rfl⟩ := h
    simp only [project] at hr
    split at hr
    · rename_i tl htl
      simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.chain_eq, Option.some.injEq] at hr
      subst hr
      obtain ⟨ih1, ih2⟩ := project_sim sc rest tail ht tl htl
      refine ⟨by simp [itemsFn, ih1, ← star_values_kV], ?_⟩
      rw [selectExprs_cons_star]
      exact ih2
    · cases hr

theorem keep_val {v : CValue} {t : Option Bool} (h : ClosedKernel.truth v = some t) :
    (t == some true) = decide (val v = .bool true) := by
  cases v with
  | Null => simp only [ClosedKernel.truth, Option.some.injEq] at h; subst h; rfl
  | Bool b =>
    simp only [ClosedKernel.truth, Option.some.injEq] at h; subst h
    cases b <;> rfl
  | Int _ => simp [ClosedKernel.truth] at h
  | Str _ => simp [ClosedKernel.truth] at h

/-- `WHERE` and projection over every row of the `FROM` product: the kernel's rows are the
specification's rows, and no row can make an expression fail (the kernel evaluates the items on
rows `WHERE` discards too). -/
theorem select_rows_sim (items : List Item) (ks : List CItem) (hks : eraseItems items = some ks)
    (w : Option Expr) (kw : Option CExpr) (hw : eraseWhere w = some kw) :
    ∀ (envs : List (List (Src CValue))) (rows : List (List CValue)),
      select_rows kw ks (envs.map (·.map kV)) = some rows →
      (∃ kept, keepOpt w (envs.map sEnv) = some kept ∧ projFn items kept = some (rows.map (·.map val))) ∧
      ∀ env ∈ envs, ∀ e ∈ selectExprs items w, (outE (sEnv env) e).2 = false
  | [], rows, h => by
    simp only [List.map_nil, select_rows, Option.some.injEq] at h; subst h
    refine ⟨⟨[], ?_, rfl⟩, by simp⟩
    cases w <;> rfl
  | env :: rest, rows, h => by
    simp only [List.map_cons, select_rows] at h
    split at h
    · rename_i keep hkeep
      split at h
      · rename_i row hrow
        split at h
        · rename_i tail htail
          obtain ⟨⟨kept, hk, hp⟩, herr⟩ := select_rows_sim items ks hks w kw hw rest tail htail
          obtain ⟨hi, hie⟩ := project_sim env items ks hks row hrow
          have rowsEq : rows = if keep then row :: tail else tail := by
            cases keep <;> simp_all
          subst rowsEq
          cases w with
          | none =>
            simp only [eraseWhere, Option.some.injEq] at hw; subst hw
            simp only [passes, Option.some.injEq] at hkeep; subst hkeep
            simp only [keepOpt, Option.some.injEq] at hk; subst hk
            refine ⟨⟨_, rfl, ?_⟩, ?_⟩
            · simp [projFn, hi, hp]
            · intro env' hm e he
              rcases List.mem_cons.1 hm with rfl | hm
              · exact hie e he
              · exact herr env' hm e he
          | some e0 =>
            simp only [eraseWhere, Option.map_eq_some_iff] at hw
            obtain ⟨x, hx, rfl⟩ := hw
            simp only [passes] at hkeep
            split at hkeep
            · rename_i v hv
              split at hkeep
              · rename_i t ht
                simp only [Option.some.injEq] at hkeep
                subst hkeep
                have ie := eval_sim env e0 x v hx hv
                simp only [keepOpt] at hk
                refine ⟨⟨if val v = .bool true then sEnv env :: kept else kept, ?_, ?_⟩, ?_⟩
                · simp [keepOpt, keepFn, ie, hk]
                · rw [keep_val ht]
                  by_cases g : val v = .bool true
                  · simp [g, projFn, hi, hp]
                  · simp [g, hp]
                · intro env' hm e he
                  rcases List.mem_cons.1 hm with rfl | hm
                  · rw [selectExprs_where, Option.toList_some, List.singleton_append,
                      List.mem_cons] at he
                    rcases he with rfl | he
                    · rw [ie]
                    · exact hie e he
                  · exact herr env' hm e he
              · cases hkeep
            · cases hkeep
        · cases h
      · cases h
    · cases h

theorem items_const {items : List Item} {ks : List CItem} (h : eraseItems items = some ks)
    (p : CItem → Bool) (hall : Rust.all ks p = true) (h1 : ∀ n x, p (.Expr n x) = constants_ok x) :
    ∀ e ∈ selectExprs items none, ∀ s ∈ e.subterms, s.colFree = true → (outE [] s).2 = false := by
  induction items generalizing ks with
  | nil => simp [selectExprs]
  | cons i rest ih =>
    simp only [eraseItems, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨c, hc, tail, ht, rfl⟩ := h
    simp only [Rust.all, List.all_cons, Bool.and_eq_true] at hall
    cases i with
    | expr e a =>
      simp only [eraseItem] at hc
      split at hc
      · simp only [Option.map_eq_some_iff] at hc
        obtain ⟨x, hx, rfl⟩ := hc
        rw [h1] at hall
        intro e' he'
        rw [selectExprs_cons_expr, List.mem_cons] at he'
        rcases he' with rfl | he'
        · exact const_sim e' x hx hall.1
        · exact ih ht hall.2 e' he'
      · cases hc
    | star =>
      rw [selectExprs_cons_star]
      exact ih ht hall.2

theorem fromOut_some (q : Query) (a : Option String) (rows : List Row) (envs : List BqClosed.Env) :
    fromOut q a (some rows) (some envs) = some (crossRows q a rows envs) := by
  unfold fromOut
  split
  · rename_i h
    simp only [Option.any_some, Bool.or_eq_true, List.isEmpty_iff] at h
    rcases h with rfl | rfl
    · rfl
    · simp [crossRows]
  · rfl

theorem guard_some {c : Bool} {x : Option α} {r : α} (h : (if (!c) = true then none else x) = some r) :
    c = true ∧ x = some r := by
  cases c <;> simp_all

/-- One `FROM` row as a kernel-valued scope entry. -/
def rsrc (q : Query) (a : Option String) (row : List CValue) : Src CValue := ⟨a, q.names.zip row⟩

mutual
/-- Query evaluation: a kernel result is the specification's only outcome, and no error is
possible. -/
theorem eval_query_sim : ∀ (q : Query) (k : CQuery) (rows : List (List CValue)),
    eraseQ q = some k → eval_query k = some rows → outQ q = (some (rows.map (·.map val)), false)
  | .select items f w, k, rows, h, hr => by
    simp only [eraseQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨fs, hf, kw, hw, ks, hks, rfl⟩ := h
    simp only [eval_query] at hr
    split at hr
    · rename_i kenvs hkenvs
      obtain ⟨envs, rfl, hout⟩ := eval_from_sim f fs kenvs hf hkenvs
      obtain ⟨hok, hr⟩ := guard_some hr
      simp only [Bool.and_eq_true] at hok
      obtain ⟨⟨kept, hk, hp⟩, herr⟩ := select_rows_sim items ks hks w kw hw envs rows hr
      have ic := items_const hks _ hok.2 (by intro _ _; rfl)
      have wc : ∀ e ∈ w.toList, ∀ s ∈ e.subterms, s.colFree = true → (outE [] s).2 = false := by
        cases w with
        | none => simp
        | some e0 =>
          simp only [eraseWhere, Option.map_eq_some_iff] at hw
          obtain ⟨x, hx, rfl⟩ := hw
          intro e' he'
          simp only [Option.toList_some, List.mem_singleton] at he'
          subst he'
          exact const_sim e' x hx (by simpa using hok.1)
      simp only [outQ, hout, Option.bind_some, hk, hp, Bool.false_or, Prod.mk.injEq, true_and]
      simp only [selErr, Option.any_some, Bool.or_eq_false_iff, List.any_eq_false, List.mem_map,
        Bool.not_eq_true, Bool.and_eq_false_iff]
      constructor
      · rintro _ ⟨env, hm, rfl⟩ e he
        exact herr env hm e he
      · intro e he s hs
        by_cases hc : s.colFree = true
        · right
          rw [selectExprs_where, List.mem_append] at he
          rcases he with he | he
          · exact wc e he s hs hc
          · exact ic e he s hs hc
        · left; simpa using hc
    · cases hr
  | .paren q, k, rows, h, hr => by
    simp only [eraseQ, Option.map_eq_some_iff] at h
    obtain ⟨k', hk, rfl⟩ := h
    simp only [eval_query] at hr
    simp only [outQ]
    exact eval_query_sim q k' rows hk hr
  | .unionAll l r, k, rows, h, hr => by
    simp only [eraseQ, Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
    obtain ⟨x, hx, y, hy, rfl⟩ := h
    simp only [eval_query] at hr
    split at hr
    · rename_i a ha
      split at hr
      · rename_i b hb
        simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.chain_eq, Option.some.injEq] at hr
        subst hr
        simp [outQ, eval_query_sim l x a hx ha, eval_query_sim r y b hy hb]
      · cases hr
    · cases hr

/-- `FROM` evaluation: the kernel's environments are the specification's, renamed. -/
theorem eval_from_sim : ∀ (f : From) (ks : List CSource) (kenvs : List ClosedKernel.Env),
    eraseF f = some ks → eval_from ks = some kenvs →
      ∃ envs : List (List (Src CValue)), kenvs = envs.map (·.map kV) ∧
        outF f = (some (envs.map sEnv), false)
  | .nil, ks, kenvs, h, hk => by
    simp only [eraseF, Option.some.injEq] at h; subst h
    simp only [eval_from, Option.some.injEq] at hk; subst hk
    exact ⟨[[]], rfl, rfl⟩
  | .cons q a rest, ks, kenvs, h, hk => by
    simp only [eraseF] at h
    split at h
    · simp only [Option.bind_eq_some_iff, Option.map_eq_some_iff] at h
      obtain ⟨k, hkq, tail, ht, rfl⟩ := h
      simp only [eval_from] at hk
      split at hk
      · rename_i rows hrows
        split at hk
        · rename_i kenvs' hkenvs'
          simp only [Option.some.injEq] at hk; subst hk
          have iq := eval_query_sim q k rows hkq hrows
          obtain ⟨envs', rfl, hf⟩ := eval_from_sim rest tail kenvs' ht hkenvs'
          obtain ⟨_, hqn⟩ := infer_query_erase q k hkq
          refine ⟨rows.flatMap fun row => envs'.map (rsrc q a row :: ·), ?_, ?_⟩
          · simp only [Rust.collect_eq, Rust.flat_map_eq, Rust.iter_eq, Rust.map_list, prepend,
              row_source, Rust.clone_eq, Rust.cloned_eq, Rust.zip, Rust.into_iter_eq, Rust.chain_eq,
              hqn, List.map_flatMap, List.map_map]
            congr 1; funext row
            simp only [Function.comp_def, List.map_cons, List.singleton_append, rsrc, kV, kCols,
              List.zip_map_left]
            rfl
          · simp only [outF, iq, hf, fromOut_some, crossRows, List.map_flatMap, List.map_map,
              Bool.or_false, Prod.mk.injEq, and_true, Option.some.injEq]
            simp only [List.flatMap_map]
            congr 1; funext row
            simp only [Function.comp_def, List.map_cons, srcOf, rsrc, Src.map, List.zip_map_right]
            rfl
        · cases hk
      · cases hk
    · cases h
end

/-! ## The decision -/

theorem perm_of_same_bag {a b : List (List CValue)} (h : same_bag a b = true) : a.Perm b := by
  simp only [same_bag, sorted_rows, Rust.to_vec_eq, beq_iff_eq] at h
  have hb : (Rust.sort a).Perm b := by rw [h]; exact Rust.sort_perm b
  exact (Rust.sort_perm a).symm.trans hb

theorem map_cty_inj : ∀ {xs ys : List Ty}, xs.map cty = ys.map cty → xs = ys
  | [], [], _ => rfl
  | x :: xs, y :: ys, h => by
    simp only [List.map_cons, List.cons.injEq] at h
    rw [cty_inj h.1, map_cty_inj h.2]
  | [], _ :: _, h | _ :: _, [], h => by simp at h

theorem final_types (ts : List STy) :
    Rust.collect (Rust.map (Rust.into_iter (ts.map cOf)) finalized) = (ts.map STy.finalize).map cty := by
  simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.map_list, List.map_map]
  apply List.map_congr_left; intro s _; exact finalized_cOf s

theorem foldNames_low (xs : List (Option String)) :
    foldNames xs = (xs.map (·.map low)).map (·.map String.data) := by
  simp only [foldNames, List.map_map, Function.comp_def, Option.map_map]
  rfl

/-- The production decision, on erasures, is sound for the specification: equal BigQuery output
types (the final untyped `NULL` → `INT64` included), names agreeing case-insensitively when
asked, the same bag of rows with no possible error, and `n` rows. -/
theorem decide_erase {ql qr : Query} {kl kr : CQuery} {cn : Bool} {n : Nat}
    (hl : eraseQ ql = some kl) (hr : eraseQ qr = some kr) (h : ClosedKernel.decide kl kr cn = some n) :
    EquivOk (if cn then .caseless else .ignore) ql qr ∧
      ∃ rows rows', EvalQ ql (.ok rows) ∧ EvalQ qr (.ok rows') ∧ rows.Perm rows' ∧ rows.length = n := by
  obtain ⟨tl, nl⟩ := infer_query_erase ql kl hl
  obtain ⟨tr, nr⟩ := infer_query_erase qr kr hr
  simp only [ClosedKernel.decide] at h
  split at h
  · rename_i a ha
    split at h
    · rename_i b hb
      split at h
      · cases h
      · rename_i hty
        split at h
        · rename_i x hx
          split at h
          · rename_i y hy
            split at h
            · cases h
            · rename_i hnm
              split at h
              · cases h
              · rename_i hbag
                simp only [Rust.len_list, Option.some.injEq] at h
                subst h
                rw [tl] at ha; obtain ⟨tsl, htsl, rfl⟩ := Option.map_eq_some_iff.1 ha
                rw [tr] at hb; obtain ⟨tsr, htsr, rfl⟩ := Option.map_eq_some_iff.1 hb
                simp only [final_types, bne_iff_ne, ne_eq, Decidable.not_not] at hty
                have ol := eval_query_sim ql kl x hl hx
                have or_ := eval_query_sim qr kr y hr hy
                have perm := (perm_of_same_bag (by simpa using hbag)).map (List.map val)
                have noErr : ∀ q rows, outQ q = (some rows, false) → ¬ EvalQ q .err := by
                  intro q rows ho e
                  have := (evalQ_iff q).2.1 e
                  rw [ho] at this; cases this
                refine ⟨⟨⟨⟨tsl.map STy.finalize, ?_, ?_⟩, ?_, ?_⟩, noErr ql _ ol, noErr qr _ or_⟩,
                  ⟨_, _, ((evalQ_iff ql).1 _).2 (by rw [ol]), ((evalQ_iff qr).1 _).2 (by rw [or_]),
                    perm, by simp⟩⟩
                · simp [typeQuery, htsl]
                · simp [typeQuery, htsr, map_cty_inj hty]
                · cases cn
                  · rfl
                  · simp only [Bool.true_and, bne_iff_ne, ne_eq, Decidable.not_not] at hnm
                    rw [nl, nr] at hnm
                    simp only [if_true, namesAgree, foldNames_low, hnm, beq_self_eq_true]
                · intro o₁ o₂ e₁ e₂
                  cases o₁ with
                  | ok r₁ =>
                    have h₁ := ((evalQ_iff ql).1 r₁).1 e₁
                    rw [ol] at h₁; cases h₁
                    cases o₂ with
                    | ok r₂ =>
                      have h₂ := ((evalQ_iff qr).1 r₂).1 e₂
                      rw [or_] at h₂; cases h₂
                      exact perm
                    | err => exact absurd e₂ (noErr qr _ or_)
                  | err => exact absurd e₁ (noErr ql _ ol)
          · cases h
        · cases h
    · cases h
  · cases h

/-! ## Lowering: the erasure of the denotation

### Integer literals -/

theorem digit_value_spec {c : Char} {d : Int64} (h : digit_value c = some d) :
    ClosedDenote.hexDigit c = some d.toInt.toNat ∧ 0 ≤ d.toInt ∧
      (Rust.ge d 10 = false → ClosedDenote.decDigit c = some d.toInt.toNat) := by
  unfold digit_value at h
  split at h <;> simp only [Option.some.injEq, reduceCtorEq] at h <;> subst h <;> decide

theorem parse_digits_spec (R : Int64) (base : Nat) (dig : Char → Option Nat) (hR : R.toInt = base)
    (hdig : ∀ c d, digit_value c = some d → Rust.ge d R = false →
      dig c = some d.toInt.toNat ∧ 0 ≤ d.toInt) :
    ∀ (chars : List Char) (acc r : Int64) (n : Nat), acc.toInt = n → parse_digits chars R acc = some r →
      ClosedDenote.digitsValue dig base n chars = some r.toInt.toNat ∧ 0 ≤ r.toInt
  | [], acc, r, n, ha, h => by
    simp only [parse_digits, Option.some.injEq] at h
    subst h
    simp [ClosedDenote.digitsValue, ha]
  | c :: rest, acc, r, n, ha, h => by
    simp only [parse_digits] at h
    split at h
    · rename_i d hd
      split at h
      · cases h
      · rename_i hge
        simp only [Bool.not_eq_true] at hge
        split at h
        · rename_i sh hsh
          split at h
          · rename_i nx hnx
            obtain ⟨hc, hd0⟩ := hdig c d hd hge
            have e1 := Rust.int64Of_toInt hsh
            have e2 := Rust.int64Of_toInt hnx
            have hn : nx.toInt = ((n * base + d.toInt.toNat : Nat) : Int) := by
              rw [e2, e1, ha, hR]; push_cast; rw [Int.toNat_of_nonneg hd0]
            simp only [ClosedDenote.digitsValue, hc, Option.bind_some]
            exact parse_digits_spec R base dig hR hdig rest nx r _ hn h
          · cases h
        · cases h
    · cases h

theorem strip2 (cs : List Char) (a b : Char) (ds : List Char) :
    Rust.stripPrefixList cs [a, b] = some ds ↔ cs = a :: b :: ds := by
  rcases cs with _ | ⟨x, _ | ⟨y, rest⟩⟩
  · simp [Rust.stripPrefixList]
  · simp [Rust.stripPrefixList]
  · by_cases hx : x = a <;> by_cases hy : y = b <;> simp [Rust.stripPrefixList, hx, hy]

theorem parse_radix_spec (R : Int64) (base : Nat) (dig : Char → Option Nat) (hR : R.toInt = base)
    (hdig : ∀ c d, digit_value c = some d → Rust.ge d R = false →
      dig c = some d.toInt.toNat ∧ 0 ≤ d.toInt)
    {ds : List Char} {i : Int64} (h : parse_radix ds R = some i) :
    (if ds.isEmpty then none else (ClosedDenote.digitsValue dig base 0 ds).map Int.ofNat) = some i.toInt := by
  simp only [parse_radix, Rust.is_empty_list] at h
  cases ds with
  | nil => simp at h
  | cons c cs =>
    simp only [List.length_cons, Nat.add_one_ne_zero, beq_iff_eq, if_false] at h
    obtain ⟨hv, hpos⟩ := parse_digits_spec R base dig hR hdig _ 0 i 0 rfl h
    simp only [List.isEmpty_cons, Bool.false_eq_true, if_false, hv, Option.map_some,
      Option.some.injEq]
    exact Int.toNat_of_nonneg hpos

theorem parse_int_spec {text : String} {i : Int64} (h : parse_int_literal text = some i) :
    ClosedDenote.intLitValue text = some i.toInt := by
  have hex : ∀ c d, digit_value c = some d → Rust.ge d 16 = false →
      ClosedDenote.hexDigit c = some d.toInt.toNat ∧ 0 ≤ d.toInt :=
    fun c d hd _ => ⟨(digit_value_spec hd).1, (digit_value_spec hd).2.1⟩
  have dec : ∀ c d, digit_value c = some d → Rust.ge d 10 = false →
      ClosedDenote.decDigit c = some d.toInt.toNat ∧ 0 ≤ d.toInt :=
    fun c d hd hge => ⟨(digit_value_spec hd).2.2 hge, (digit_value_spec hd).2.1⟩
  obtain ⟨cs⟩ := text
  simp only [parse_int_literal, Rust.strip_prefix, Rust.or_else, Rust.collect_eq, Rust.chars,
    String.toList] at h
  cases h1 : Rust.stripPrefixList cs ['0', 'x'] with
  | some ds =>
    simp only [h1, Option.map_some] at h
    have := (strip2 cs _ _ ds).1 h1; subst this
    have := parse_radix_spec 16 16 ClosedDenote.hexDigit rfl hex (ds := ds) h
    simpa [ClosedDenote.intLitValue] using this
  | none =>
    simp only [h1, Option.map_none] at h
    cases h2 : Rust.stripPrefixList cs ['0', 'X'] with
    | some ds =>
      simp only [h2, Option.map_some] at h
      have := (strip2 cs _ _ ds).1 h2; subst this
      have := parse_radix_spec 16 16 ClosedDenote.hexDigit rfl hex (ds := ds) h
      simpa [ClosedDenote.intLitValue] using this
    | none =>
      simp only [h2, Option.map_none] at h
      have := parse_radix_spec 10 10 ClosedDenote.decDigit rfl dec h
      unfold ClosedDenote.intLitValue
      split
      · rename_i ds heq; rw [(strip2 cs _ _ ds).2 heq] at h1; cases h1
      · rename_i ds heq; rw [(strip2 cs _ _ ds).2 heq] at h2; cases h2
      · exact this

/-! ### Expressions, items and queries -/

theorem lower_ident_spec {id : ClosedLower.KumosqlSql.Ast.Ident} {n : String}
    (h : ClosedLower.lower_ident id = some n) : asciiName id.value = true ∧ n = low id.value := by
  simp only [ClosedLower.lower_ident] at h
  split at h
  · cases h
  · rename_i ha
    simp only [Option.some.injEq] at h
    subst h
    refine ⟨?_, rfl⟩
    simpa [Rust.is_ascii, asciiName] using ha

theorem lower_alias_spec {a : Option ClosedLower.KumosqlSql.Ast.Ident} {o : Option String}
    (h : ClosedLower.lower_alias a = some o) :
    (a.map (·.value)).all asciiName = true ∧ o = (a.map (·.value)).map low := by
  cases a with
  | none => simp only [ClosedLower.lower_alias, Option.some.injEq] at h; subst h; simp
  | some x =>
    simp only [ClosedLower.lower_alias] at h
    split at h
    · rename_i n hn
      simp only [Option.some.injEq] at h
      subst h
      obtain ⟨ha, rfl⟩ := lower_ident_spec hn
      simp [ha]
    · cases h

theorem lower_binop_spec {op : ClosedLower.KumosqlSql.Ast.BinaryOperator} {o : CBinOp}
    (h : ClosedLower.lower_binop op = some o) : ∃ b, ClosedDenote.denOp op = some b ∧ cop b = o := by
  cases op <;> simp only [ClosedLower.lower_binop, Option.some.injEq, reduceCtorEq] at h <;>
    subst h <;> exact ⟨_, rfl, rfl⟩

/-- Lowering an expression gives the erasure of its denotation, and the same implicit name. -/
theorem lower_expr_spec : ∀ (e : ClosedLower.KumosqlSql.Ast.Expr) (k : CExpr),
    ClosedLower.lower_expr e = some k →
      ∃ x, ClosedDenote.denExpr e = some x ∧ eraseE x = some k ∧
        implicitName x = ClosedLower.implicit_name e
  | .Nested inner, k, h => by
    simp only [ClosedLower.lower_expr] at h
    obtain ⟨x, hx, he, hn⟩ := lower_expr_spec inner k h
    exact ⟨.paren x, by simp [ClosedDenote.denExpr, hx], he, by simp [implicitName, hn, ClosedLower.implicit_name]⟩
  | .Literal lit, k, h => by
    simp only [ClosedLower.lower_expr] at h
    cases lit with
    | Null =>
      simp only [ClosedLower.lower_literal, Option.some.injEq] at h; subst h
      exact ⟨.lit .null, rfl, rfl, rfl⟩
    | Bool b =>
      simp only [ClosedLower.lower_literal, Option.some.injEq] at h; subst h
      exact ⟨.lit (.bool b), rfl, rfl, rfl⟩
    | Int text =>
      simp only [ClosedLower.lower_literal, Rust.map_option, Option.map_eq_some_iff] at h
      obtain ⟨i, hi, rfl⟩ := h
      have hv := parse_int_spec hi
      refine ⟨.lit (.int i.toInt), by simp [ClosedDenote.denExpr, ClosedDenote.denLit, hv], ?_, rfl⟩
      have hr : inRange i.toInt = true := by
        simp only [inRange, Bool.and_eq_true, decide_eq_true_eq]
        exact ⟨Int64.le_toInt i, Int64.toInt_lt i⟩
      simp [eraseE, hr, Int64.ofInt_toInt]
    | String s =>
      simp only [ClosedLower.lower_literal, ClosedLower.string_value, Rust.clone_eq,
        Option.some.injEq] at h
      subst h
      exact ⟨.lit (.string s.value), rfl, rfl, rfl⟩
    | _ => simp [ClosedLower.lower_literal] at h
  | .Identifier id, k, h => by
    simp only [ClosedLower.lower_expr] at h
    split at h
    · rename_i n hn
      simp only [Option.some.injEq] at h
      subst h
      obtain ⟨ha, rfl⟩ := lower_ident_spec hn
      exact ⟨.ref (.col id.value), rfl, by simp [eraseE, ha],
        by simp [implicitName, ClosedLower.implicit_name]⟩
    · cases h
  | .CompoundIdentifier parts, k, h => by
    simp only [ClosedLower.lower_expr, Rust.as_slice_eq] at h
    split at h
    · rename_i c
      split at h
      · rename_i n hn
        simp only [Option.some.injEq] at h
        subst h
        obtain ⟨ha, rfl⟩ := lower_ident_spec hn
        exact ⟨.ref (.col c.value), rfl, by simp [eraseE, ha],
          by simp [implicitName, ClosedLower.implicit_name, Rust.last]⟩
      · cases h
    · rename_i a c
      split at h
      · rename_i q hq
        split at h
        · rename_i n hn
          simp only [Option.some.injEq] at h
          subst h
          obtain ⟨ha, rfl⟩ := lower_ident_spec hq
          obtain ⟨hc, rfl⟩ := lower_ident_spec hn
          exact ⟨.ref (.qual a.value c.value), rfl, by simp [eraseE, ha, hc],
            by simp [implicitName, ClosedLower.implicit_name, Rust.last]⟩
        · cases h
      · cases h
    · cases h
  | .UnaryOp op inner, k, h => by
    cases op with
    | Minus =>
      simp only [ClosedLower.lower_expr] at h
      split at h
      · rename_i x hx
        simp only [Option.some.injEq] at h; subst h
        obtain ⟨y, hy, he, _⟩ := lower_expr_spec inner x hx
        exact ⟨.unary .neg y, by simp [ClosedDenote.denExpr, hy], by simp [eraseE, he],
          by simp [implicitName, ClosedLower.implicit_name]⟩
      · cases h
    | Not =>
      simp only [ClosedLower.lower_expr] at h
      split at h
      · rename_i x hx
        simp only [Option.some.injEq] at h; subst h
        obtain ⟨y, hy, he, _⟩ := lower_expr_spec inner x hx
        exact ⟨.unary .not y, by simp [ClosedDenote.denExpr, hy], by simp [eraseE, he],
          by simp [implicitName, ClosedLower.implicit_name]⟩
      · cases h
    | _ => simp [ClosedLower.lower_expr] at h
  | .IsNull inner n, k, h => by
    simp only [ClosedLower.lower_expr] at h
    split at h
    · rename_i x hx
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨y, hy, he, _⟩ := lower_expr_spec inner x hx
      exact ⟨.isNull y n, by simp [ClosedDenote.denExpr, hy], by simp [eraseE, he],
        by simp [implicitName, ClosedLower.implicit_name]⟩
    · cases h
  | .BinaryOp l op r, k, h => by
    simp only [ClosedLower.lower_expr] at h
    split at h
    · rename_i o ho
      split at h
      · rename_i x hx
        split at h
        · rename_i y hy
          simp only [Option.some.injEq] at h; subst h
          obtain ⟨b, hb, rfl⟩ := lower_binop_spec ho
          obtain ⟨xl, hl, el, _⟩ := lower_expr_spec l x hx
          obtain ⟨xr, hr, er, _⟩ := lower_expr_spec r y hy
          exact ⟨.binary b xl xr, by simp [ClosedDenote.denExpr, hb, hl, hr],
            by simp [eraseE, el, er], by simp [implicitName, ClosedLower.implicit_name]⟩
        · cases h
      · cases h
    · cases h
  | .Parameter _, k, h | .IsBool .., k, h | .IsDistinctFrom .., k, h | .InList .., k, h
  | .InSubquery .., k, h | .InUnnest .., k, h | .Between .., k, h | .Like .., k, h
  | .LikeQuantified .., k, h | .Case .., k, h | .Cast .., k, h | .Extract .., k, h
  | .Struct .., k, h | .Tuple _, k, h | .Array .., k, h | .ArraySubquery _, k, h
  | .Subscript .., k, h | .FieldAccess .., k, h | .Function _, k, h | .Subquery _, k, h
  | .Exists _, k, h | .ScalarWith .., k, h | .Lambda .., k, h | .NamedArg .., k, h
  | .Default, k, h => by simp [ClosedLower.lower_expr] at h

theorem lower_item_spec {i : ClosedLower.KumosqlSql.Ast.SelectItem} {c : CItem}
    (h : ClosedLower.lower_item i = some c) :
    ∃ x, ClosedDenote.denItem i = some x ∧ eraseItem x = some c := by
  cases i with
  | Expr e alias =>
    simp only [ClosedLower.lower_item] at h
    split at h
    · rename_i k hk
      split at h
      · rename_i o ho
        simp only [Option.some.injEq] at h; subst h
        obtain ⟨x, hx, he, hn⟩ := lower_expr_spec e k hk
        obtain ⟨ha, rfl⟩ := lower_alias_spec ho
        refine ⟨.expr x (alias.map (·.value)), by simp [ClosedDenote.denItem, hx], ?_⟩
        simp only [eraseItem, ha, if_true, he, Option.map_some, hn]
        cases alias <;> rfl
      · cases h
    · cases h
  | Wildcard o =>
    obtain ⟨ex, rp⟩ := o
    simp only [ClosedLower.lower_item, ClosedLower.plain_wildcard] at h
    cases ex <;> cases rp <;> simp [Rust.then_some] at h
    subst h
    exact ⟨.star, rfl, rfl⟩
  | QualifiedWildcard _ _ => simp [ClosedLower.lower_item] at h

theorem lower_items_spec : ∀ (is : List ClosedLower.KumosqlSql.Ast.SelectItem) (ks : List CItem),
    ClosedLower.lower_items is = some ks → ∃ xs, ClosedDenote.denItems is = some xs ∧ eraseItems xs = some ks
  | [], ks, h => by
    simp only [ClosedLower.lower_items, Option.some.injEq] at h; subst h
    exact ⟨[], rfl, rfl⟩
  | i :: rest, ks, h => by
    simp only [ClosedLower.lower_items] at h
    split at h
    · rename_i c hc
      split at h
      · rename_i tl htl
        simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.chain_eq, Option.some.injEq] at h
        subst h
        obtain ⟨x, hx, ex⟩ := lower_item_spec hc
        obtain ⟨xs, hxs, exs⟩ := lower_items_spec rest tl htl
        exact ⟨x :: xs, by simp [ClosedDenote.denItems, hx, hxs], by simp [eraseItems, ex, exs]⟩
      · cases h
    · cases h

theorem lower_filter_spec {w : Option ClosedLower.KumosqlSql.Ast.Expr} {kw : Option CExpr}
    (h : ClosedLower.lower_filter w = some kw) :
    ∃ x, ClosedDenote.denWhere w = some x ∧ eraseWhere x = some kw := by
  cases w with
  | none =>
    simp only [ClosedLower.lower_filter, Option.some.injEq] at h; subst h
    exact ⟨none, rfl, rfl⟩
  | some e =>
    simp only [ClosedLower.lower_filter] at h
    split at h
    · rename_i x hx
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨y, hy, ey, _⟩ := lower_expr_spec e x hx
      exact ⟨some y, by simp [ClosedDenote.denWhere, hy], by simp [eraseWhere, ey]⟩
    · cases h

theorem set_op_case (op : ClosedLower.KumosqlSql.Ast.SetOperator)
    (quant : ClosedLower.KumosqlSql.Ast.SetQuantifier) (mode corr : Option Rust.Opaque)
    (l r : ClosedLower.KumosqlSql.Ast.SetExpr) (k : CQuery)
    (h : ClosedLower.lower_set (.SetOperation op quant mode corr l r) = some k)
    (ihl : ∀ k, ClosedLower.lower_set l = some k → ∃ x, ClosedDenote.denSet l = some x ∧ eraseQ x = some k)
    (ihr : ∀ k, ClosedLower.lower_set r = some k → ∃ x, ClosedDenote.denSet r = some x ∧ eraseQ x = some k) :
    ∃ x, ClosedDenote.denSet (.SetOperation op quant mode corr l r) = some x ∧ eraseQ x = some k := by
  cases op <;> cases quant <;> cases mode <;> cases corr <;>
    simp only [ClosedLower.lower_set, reduceCtorEq] at h
  split at h
  · rename_i a ha
    split at h
    · rename_i b hb
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨x, hx, ex⟩ := ihl a ha
      obtain ⟨y, hy, ey⟩ := ihr b hb
      exact ⟨.unionAll x y, by simp [ClosedDenote.denSet, hx, hy], by simp [eraseQ, ex, ey]⟩
    · cases h
  · cases h

mutual
theorem lower_query_spec : ∀ (q : ClosedLower.KumosqlSql.Ast.Query) (k : CQuery),
    ClosedLower.lower_query q = some k → ∃ x, ClosedDenote.denQuery q = some x ∧ eraseQ x = some k
  | .mk w body ob lim pipes, k, h => by
    simp only [ClosedLower.lower_query] at h
    split at h
    · cases h
    · rename_i hc
      obtain ⟨x, hx, ex⟩ := lower_set_spec body k h
      refine ⟨x, ?_, ex⟩
      simp only [ClosedDenote.denQuery]
      rw [if_neg]
      · exact hx
      · have e₁ : Rust.is_empty ob = ob.isEmpty := by cases ob <;> rfl
        have e₂ : Rust.is_empty pipes = pipes.isEmpty := by cases pipes <;> rfl
        rw [e₁, e₂] at hc
        exact hc

theorem lower_set_spec : ∀ (b : ClosedLower.KumosqlSql.Ast.SetExpr) (k : CQuery),
    ClosedLower.lower_set b = some k → ∃ x, ClosedDenote.denSet b = some x ∧ eraseQ x = some k
  | .Select s, k, h => by
    simp only [ClosedLower.lower_set] at h
    split at h
    · rename_i sel hs
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨x, hx, ex⟩ := lower_select_spec s sel hs
      exact ⟨x, by simp [ClosedDenote.denSet, hx], ex⟩
    · cases h
  | .Query q, k, h => by
    simp only [ClosedLower.lower_set] at h
    split at h
    · rename_i inner hi
      simp only [Option.some.injEq] at h; subst h
      obtain ⟨x, hx, ex⟩ := lower_query_spec q inner hi
      exact ⟨.paren x, by simp [ClosedDenote.denSet, hx], by simp [eraseQ, ex]⟩
    · cases h
  | .SetOperation op quant mode corr l r, k, h =>
    set_op_case op quant mode corr l r k h (lower_set_spec l) (lower_set_spec r)
  | .From _, k, h => by simp [ClosedLower.lower_set] at h

theorem lower_select_spec : ∀ (s : ClosedLower.KumosqlSql.Ast.Select) (sel : CSelect),
    ClosedLower.lower_select s = some sel → ∃ x, ClosedDenote.denSelect s = some x ∧ eraseQ x = some (.Select sel)
  | .mk distinct sa proj fr wh gb hv qu win, sel, h => by
    simp only [ClosedLower.lower_select] at h
    split at h
    · cases h
    · rename_i hc
      split at h
      · rename_i fs hfs
        split at h
        · rename_i kw hkw
          split at h
          · rename_i ks hks
            simp only [Option.some.injEq] at h; subst h
            obtain ⟨f, hf, ef⟩ := lower_sources_spec fr fs hfs
            obtain ⟨w, hw, ew⟩ := lower_filter_spec hkw
            obtain ⟨items, hi, ei⟩ := lower_items_spec proj ks hks
            refine ⟨.select items f w, ?_, by simp [eraseQ, ef, ew, ei]⟩
            simp only [ClosedDenote.denSelect]
            rw [if_neg]
            · simp [hf, hw, hi]
            · have e : Rust.is_empty win = win.isEmpty := by cases win <;> rfl
              rw [e] at hc
              exact hc
          · cases h
        · cases h
      · cases h

theorem lower_sources_spec : ∀ (ts : List ClosedLower.KumosqlSql.Ast.TableWithJoins) (ks : List CSource),
    ClosedLower.lower_sources ts = some ks → ∃ f, ClosedDenote.denFrom ts = some f ∧ eraseF f = some ks
  | [], ks, h => by
    simp only [ClosedLower.lower_sources, Option.some.injEq] at h; subst h
    exact ⟨.nil, rfl, rfl⟩
  | .mk (.Derived sub alias sample) joins :: rest, ks, h => by
    cases joins with
    | cons _ _ => simp [ClosedLower.lower_sources] at h
    | nil =>
      cases sample with
      | some _ => simp [ClosedLower.lower_sources] at h
      | none =>
        simp only [ClosedLower.lower_sources, Rust.is_empty_list, List.length_nil, beq_self_eq_true,
          Bool.not_true, Bool.false_eq_true, if_false] at h
        split at h
        · rename_i query hq
          split at h
          · rename_i a ha
            split at h
            · rename_i tail ht
              simp only [Rust.collect_eq, Rust.into_iter_eq, Rust.chain_eq, Option.some.injEq] at h
              subst h
              obtain ⟨q, hq', eq⟩ := lower_query_spec sub query hq
              obtain ⟨f, hf, ef⟩ := lower_sources_spec rest tail ht
              obtain ⟨hasc, rfl⟩ := lower_alias_spec ha
              refine ⟨.cons q (alias.map (·.value)) f, by simp [ClosedDenote.denFrom, hq', hf], ?_⟩
              simp [eraseF, hasc, eq, ef]
            · cases h
          · cases h
        · cases h
  | .mk (.Table ..) _ :: _, ks, h | .mk (.Unnest ..) _ :: _, ks, h
  | .mk (.TableFunction ..) _ :: _, ks, h | .mk (.NestedJoin ..) _ :: _, ks, h
  | .mk (.Pivot ..) _ :: _, ks, h | .mk (.Unpivot ..) _ :: _, ks, h
  | .mk (.MatchRecognize ..) _ :: _, ks, h | .mk (.Align ..) _ :: _, ks, h => by
    simp only [ClosedLower.lower_sources] at h
    split at h
    · cases h
    · simp at h
end

/-! ## VP-02: the closed route -/

theorem unique_outcome {q : Query} {rows : List Row} (ne : ¬ EvalQ q .err) (ok : EvalQ q (.ok rows)) :
    ∀ o, EvalQ q o ↔ o = .ok rows := by
  intro o
  constructor
  · intro e
    cases o with
    | ok r => rw [evalQ_ok_unique e ok]
    | err => exact absurd e ne
  · rintro rfl; exact ok

/-- **VP-02, the production decision.** Whenever `decide_queries` (what `prove_closed` runs)
returns `some n`, both parsed queries denote `BqClosed` queries that are equivalent in BigQuery
with no possible error (`EquivOk`: equal output types, the untyped-`NULL` → `INT64` rule
included; names agreeing case-insensitively when `cn` is set; the same bag of rows), and the
left query returns `n` rows. -/
theorem decide_queries_sound (l r : ClosedLower.KumosqlSql.Ast.Query) (cn : Bool) (n : Nat) :
    ClosedLower.decide_queries l r cn = some n →
      ∃ ql qr, ClosedDenote.denQuery l = some ql ∧ ClosedDenote.denQuery r = some qr ∧
        EquivOk (if cn then .caseless else .ignore) ql qr ∧
        ∃ rows, EvalQ ql (.ok rows) ∧ rows.length = n := by
  intro h
  simp only [ClosedLower.decide_queries] at h
  split at h
  · rename_i lk hlk
    split at h
    · rename_i rk hrk
      obtain ⟨ql, hl, el⟩ := lower_query_spec l lk hlk
      obtain ⟨qr, hr, er⟩ := lower_query_spec r rk hrk
      obtain ⟨heq, rows, _, hrows, _, _, hn⟩ := decide_erase el er h
      exact ⟨ql, qr, hl, hr, heq, rows, hrows, hn⟩
    · cases h
  · cases h

/-- **VP-02.O1.** When the production decision succeeds, each query has exactly one BigQuery
outcome, a bag of rows: no error is possible (`INT64` overflow, either order of `AND`/`OR`
operands, constant folding and rows that `WHERE` discards included). The two bags are equal
and the left one has `n` rows. -/
theorem closed_eval_exact (l r : ClosedLower.KumosqlSql.Ast.Query) (cn : Bool) (n : Nat) :
    ClosedLower.decide_queries l r cn = some n →
      ∃ ql qr rows rows', ClosedDenote.denQuery l = some ql ∧ ClosedDenote.denQuery r = some qr ∧
        (∀ o, EvalQ ql o ↔ o = .ok rows) ∧ (∀ o, EvalQ qr o ↔ o = .ok rows') ∧
        rows.Perm rows' ∧ rows.length = n := by
  intro h
  simp only [ClosedLower.decide_queries] at h
  split at h
  · rename_i lk hlk
    split at h
    · rename_i rk hrk
      obtain ⟨ql, hl, el⟩ := lower_query_spec l lk hlk
      obtain ⟨qr, hr, er⟩ := lower_query_spec r rk hrk
      obtain ⟨⟨_, nl, nr⟩, rows, rows', hl', hr', hp, hn⟩ := decide_erase el er h
      exact ⟨ql, qr, rows, rows', hl, hr, unique_outcome nl hl', unique_outcome nr hr', hp, hn⟩
    · cases h
  · cases h

/-- **VP-02.O2.** When the production decision succeeds, both queries have BigQuery's same output
column types (an untyped `NULL` column is `INT64`), their names agree case-insensitively when
`cn` is set, and every pair of their outcomes is equal as bags of rows. -/
theorem closed_types_exact (l r : ClosedLower.KumosqlSql.Ast.Query) (cn : Bool) (n : Nat) :
    ClosedLower.decide_queries l r cn = some n →
      ∃ ql qr ts, ClosedDenote.denQuery l = some ql ∧ ClosedDenote.denQuery r = some qr ∧
        typeQuery ql = some ts ∧ typeQuery qr = some ts ∧
        namesAgree (if cn then .caseless else .ignore) ql.names qr.names = true ∧
        ∀ o₁ o₂, EvalQ ql o₁ → EvalQ qr o₂ → ResEq o₁ o₂ := by
  intro h
  simp only [ClosedLower.decide_queries] at h
  split at h
  · rename_i lk hlk
    split at h
    · rename_i rk hrk
      obtain ⟨ql, hl, el⟩ := lower_query_spec l lk hlk
      obtain ⟨qr, hr, er⟩ := lower_query_spec r rk hrk
      obtain ⟨⟨⟨⟨ts, t₁, t₂⟩, hnames, hout⟩, _, _⟩, _⟩ := decide_erase el er h
      exact ⟨ql, qr, ts, hl, hr, t₁, t₂, hnames, hout⟩
    · cases h
  · cases h


#print axioms decide_queries_sound
#print axioms closed_eval_exact
#print axioms closed_types_exact
#print axioms decide_erase
#print axioms infer_query_erase
#print axioms eval_query_sim
#print axioms eval_sim
#print axioms select_rows_sim
#print axioms const_here
#print axioms perm_of_same_bag
#print axioms arith_sim
#print axioms logic_sim
#print axioms cmp_sim
#print axioms resolve_type_kT
#print axioms lower_query_spec
#print axioms lower_expr_spec
#print axioms lower_binop_spec
#print axioms lower_ident_spec
#print axioms parse_digits_spec
#print axioms parse_int_spec

end ClosedRefinement
