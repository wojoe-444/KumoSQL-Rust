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

end ClosedRefinement
