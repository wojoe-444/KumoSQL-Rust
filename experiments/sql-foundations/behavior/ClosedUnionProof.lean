import RustClosedUnion

namespace ClosedUnion
open ClosedKeys ClosedTypes

theorem header_iff (h : Header) : header h = true ↔ h = {} := by
  cases h
  simp [header] <;> grind

theorem simple_iff (m : Modifiers) : simple m = true ↔ m = {} := by
  cases m
  simp [simple] <;> grind

theorem allowed_iff (all mode corr : Bool) :
    unionAllowed all mode corr = true ↔ all = true ∧ mode = false ∧ corr = false := by
  simp [unionAllowed] <;> grind

theorem where_iff (t : Ty) : whereType t = true ↔ t = .bool ∨ t = .null := by
  simp [whereType]

theorem keep_iff (v : Cell) (b : Bool) :
    keep v = some b ↔ v = .bool b ∨ v = .null ∧ b = false := by
  cases v <;> cases b <;> simp [keep]

def Filter : Option Term → Bool → Prop
  | none, b => b = true
  | some e, b => (Judges [] e .bool ∨ Judges [] e .null) ∧
    (ClosedTypes.eval e = some (.bool b) ∨ ClosedTypes.eval e = some .null ∧ b = false)

theorem filter_iff (w : Option Term) (b : Bool) :
    filterRow w = some b ↔ Filter w b := by
  cases w with
  | none => simp [filterRow,Filter,eq_comm]
  | some e =>
    simp [filterRow,Filter,Option.bind_eq_some_iff,where_iff,infer_iff,keep_iff]
    have hc := well_typed_closed [] e
    grind

def Columns : Projection → List Ty → Prop
  | [], [] => True
  | (_,e) :: es, t :: ts => Judges [] e t ∧ Columns es ts
  | _, _ => False

theorem schema_iff (es : Projection) (ts : List Ty) :
    schema es = some ts ↔ Columns es ts := by
  unfold schema
  induction es generalizing ts with
  | nil => cases ts <;> simp [Columns]
  | cons p ps ih =>
    obtain ⟨n,e⟩ := p
    cases ts <;> simp [List.mapM_cons,Option.bind_eq_some_iff,Columns,infer_iff,ih]

theorem columns_ok (es : Projection) (ts : List Ty) (h : Columns es ts) :
    es.length = ts.length ∧ es.all (fun p => closed p.2) = true := by
  induction es generalizing ts with
  | nil => cases ts <;> simp_all [Columns]
  | cons p ps ih =>
    obtain ⟨n,e⟩ := p
    cases ts with
    | nil => contradiction
    | cons t ts =>
      obtain ⟨a,b⟩ := ih ts h.2
      simp [a,b,well_typed_closed [] e t h.1]

theorem result_columns (es : Projection) (xs : Result) (h : Produces es xs) :
    Columns es (observe xs).inferred := by
  induction es generalizing xs with
  | nil => cases xs <;> simp_all [Produces,observe,Columns]
  | cons p ps ih =>
    obtain ⟨n,e⟩ := p
    cases xs with
    | nil => contradiction
    | cons x xs =>
      obtain ⟨m,t,v⟩ := x
      exact ⟨h.2.1,ih xs h.2.2.2⟩

/-- A discarded row still has a schema. Its expressions need only
    typecheck. Evaluation is required exactly on the retained branch. -/
def Selects (m : Modifiers) (es : Projection) (w : Option Term) (a : Observation) :=
  m = {} ∧ es ≠ [] ∧
  ((Filter w true ∧ ∃ xs, Produces es xs ∧ observe xs = a) ∨
   (Filter w false ∧ ∃ ts, Columns es ts ∧ Observation.mk ts (es.map Prod.fst) [] = a))

theorem select_iff (m : Modifiers) (es : Projection) (w : Option Term) (a : Observation) :
    select m es w = some a ↔ Selects m es w a := by
  have visible (xs : Result) (p : Produces es xs) :=
    (columns_ok es _ (result_columns es xs p)).2
  have hidden (ts : List Ty) (p : Columns es ts) := (columns_ok es ts p).2
  simp [select,Selects,Option.bind_eq_some_iff,filter_iff,simple_iff,project_iff,schema_iff]
  grind

theorem selects_typed {m : Modifiers} {es : Projection} {w : Option Term} {a : Observation}
    (s : Selects m es w a) : Typed a := by
  rcases s.2.2 with ⟨_,xs,h,rfl⟩ | ⟨_,ts,h,rfl⟩
  · exact produces_typed es xs h
  · simp [Typed,(columns_ok es ts h).1]

/-- Columns combine positionally. NULL is the only type that may
    change. In particular two untyped columns stay untyped here. -/
def Common : List Ty → List Ty → List Ty → Prop
  | [], [], [] => True
  | x :: xs, y :: ys, z :: zs =>
    Compatible x y ∧ z = (if x = .null then y else x) ∧ Common xs ys zs
  | _, _, _ => False

theorem merge_iff (l r ts : List Ty) :
    merge l r = some ts ↔ Common l r ts := by
  unfold merge
  induction l generalizing r ts with
  | nil => cases r <;> cases ts <;> simp [Common]
  | cons x xs ih =>
    cases r with
    | nil => cases ts <;> simp [Common]
    | cons y ys =>
      cases ts with
      | nil => simp [Common,List.mapM_cons,Option.bind_eq_some_iff]
      | cons z zs =>
        have tail := ih ys zs
        simp [List.mapM_cons,Common,Option.bind_eq_some_iff,unify_iff]
        grind

theorem widths {l r ts : List Ty} (h : Common l r ts) :
    l.length = ts.length ∧ r.length = ts.length := by
  induction l generalizing r ts with
  | nil => cases r <;> cases ts <;> simp_all [Common]
  | cons x xs ih =>
    cases r <;> cases ts <;> simp_all [Common]
    grind

def RowOK (r : Row) (ts : List Ty) :=
  r.length = ts.length ∧ (r.zip ts).all (fun p => fits p.1 p.2) = true

theorem valid_rows (a : Observation) : Typed a ↔
    a.names.length = a.inferred.length ∧ ∀ r ∈ a.rows, RowOK r a.inferred := by
  simp only [← valid_iff,valid,Bool.and_eq_true,beq_iff_eq,List.all_eq_true,RowOK]

theorem row_cons (v : Cell) (vs : Row) (t : Ty) (ts : List Ty) :
    RowOK (v :: vs) (t :: ts) ↔ fits v t = true ∧ RowOK vs ts := by
  simp only [RowOK,List.length_cons,Nat.succ.injEq,List.zip_cons_cons,List.all_cons,Bool.and_eq_true]
  grind

theorem widen {x y z : Ty} {v : Cell} (c : Compatible x y)
    (out : z = if x = .null then y else x)
    (h : fits v x = true ∨ fits v y = true) : fits v z = true := by
  have n (w : Ty) (hn : fits v .null = true) : fits v w = true := by
    cases v <;> simp_all [fits]
  unfold Compatible at c
  grind

theorem row_widen {l r ts : List Ty} (h : Common l r ts)
    (vs : Row) (ok : RowOK vs l ∨ RowOK vs r) : RowOK vs ts := by
  induction l generalizing r ts vs with
  | nil => cases r <;> cases ts <;> simp_all [Common]
  | cons x xs ih =>
    cases r <;> cases ts <;> simp only [Common] at h
    all_goals try contradiction
    next y ys z zs =>
      cases vs with
      | nil => simp [RowOK] at ok
      | cons v vs =>
        simp only [row_cons] at ok ⊢
        exact ⟨widen h.1 h.2.1 (by grind),ih h.2.2 vs (by grind)⟩

def UnionOf (a b out : Observation) :=
  Common a.inferred b.inferred out.inferred ∧
  a.names.length = b.names.length ∧ out.names = a.names ∧ out.rows = a.rows ++ b.rows

theorem combine_iff (a b out : Observation) :
    combine a b = some out ↔ UnionOf a b out := by
  cases out
  simp [combine,Option.bind_eq_some_iff,merge_iff,UnionOf] <;> grind

theorem union_typed {a b out : Observation} (u : UnionOf a b out)
    (ta : Typed a) (tb : Typed b) : Typed out := by
  rw [valid_rows] at ta tb ⊢
  refine ⟨by rw [u.2.2.1,ta.1,(widths u.1).1],?_⟩
  intro r mem
  rw [u.2.2.2,List.mem_append] at mem
  exact row_widen u.1 r (mem.imp (ta.2 r) (tb.2 r))

theorem multiplicity {a b out : Observation} (u : UnionOf a b out) (r : Row) :
    out.rows.count r = a.rows.count r + b.rows.count r := by
  rw [u.2.2.2,List.count_append]

def Returns : Tree → Observation → Prop
  | .reject, _ => False
  | .select m es w, a => Selects m es w a
  | .query h q, a => h = {} ∧ Returns q a
  | .union all mode corr l r, a =>
    all = true ∧ mode = false ∧ corr = false ∧
    ∃ x y, Returns l x ∧ Returns r y ∧ UnionOf x y a

theorem run_iff (q : Tree) (a : Observation) : run q = some a ↔ Returns q a := by
  induction q generalizing a with
  | reject => simp [run,Returns]
  | select => exact select_iff ..
  | query h body ih => simp [run,header_iff,Returns,ih]
  | union all mode corr l r il ir =>
    simp [run,Returns,Option.bind_eq_some_iff,allowed_iff,combine_iff,il,ir]
    grind

theorem returns_typed (q : Tree) (a : Observation) (h : Returns q a) : Typed a := by
  induction q generalizing a with
  | reject => contradiction
  | select => exact selects_typed h
  | query _ _ ih => exact ih a h.2
  | union _ _ _ _ _ il ir =>
    obtain ⟨x,y,hx,hy,u⟩ := h.2.2.2
    exact union_typed u (il x hx) (ir y hy)

/-- The only supplied verdict fields are the name policy and the row count.
    Both input observations are recomputed, including on empty branches. -/
def verify (names : Bool) (l r : Tree) (n : Nat) : Bool :=
  match run l, run r with
  | some a, some b => recheck names a b n
  | _, _ => false

theorem verify_iff (names : Bool) (l r : Tree) (n : Nat) :
    verify names l r n = true ↔ ∃ a b, Returns l a ∧ Returns r b ∧
      Agree names a b ∧ a.rows.length = n ∧ b.rows.length = n := by
  simp only [← run_iff]
  unfold verify
  cases hl : run l <;> cases hr : run r <;> simp
  next a b =>
    have ta := returns_typed l a ((run_iff ..).mp hl)
    have tb := returns_typed r b ((run_iff ..).mp hr)
    simp [recheck_iff,ta,tb]

theorem checked_success (c : Codec) (names : Bool) (l r : Tree) (n : Nat)
    (h : verify names l r n = true) : prove c names (run l) (run r) = some n := by
  unfold verify at h
  cases hl : run l <;> cases hr : run r <;> simp [hl,hr] at h
  exact recheck_implies_prove c _ _ _ _ h

theorem projected_iff (c : Codec) (ok : Faithful c) (names : Bool) (l r : Tree) (n : Nat) :
    prove c names (run l) (run r) = some n ↔ verify names l r n = true := by
  simp only [prove_iff c ok,verify_iff,run_iff]

theorem counts_agree {names : Bool} {l r : Tree} {n : Nat}
    (h : verify names l r n = true) {a b : Observation} (hl : Returns l a) (hr : Returns r b)
    (row : Row) : a.rows.count row = b.rows.count row := by
  obtain ⟨x,y,hx,hy,agree,_,_⟩ := (verify_iff ..).mp h
  rw [← run_iff] at hl hr hx hy
  have ex := Option.some.inj (hl.symm.trans hx)
  have ey := Option.some.inj (hr.symm.trans hy)
  rw [ex,ey]
  exact agree.2.2.2.count_eq row

private def one (e : Term) (w : Option Term := none) : Tree := .select {} [("n",e)] w
private def cat (l r : Tree) := Tree.union true false false l r
private def zero := one (.lit (.int 0))
private def emptyOf (v : Cell) := one (.lit v) (some (.lit .null))
private def overflow := Term.binary (.lit (.int (2^63-1))) (.math .add) (.lit (.int 1))

#guard !verify true (cat zero zero) zero 1
#guard !verify true (cat zero zero) (cat zero zero) 1
#guard !verify true (.union true true false zero zero) (cat zero zero) 2
#guard !verify true (.query {limit := true} zero) zero 1
#guard !verify true (emptyOf (.bool true)) (emptyOf (.int 0)) 0
#guard !verify true (one overflow) zero 1
#guard verify true (one overflow (some (.lit (.bool false)))) (emptyOf (.int 0)) 0
#guard !verify true (one (.neg (.lit (.int 1))) (some (.lit .null))) (emptyOf .null) 0
#guard verify true (cat (emptyOf .null) (one (.lit (.str "v")))) (one (.lit (.str "v"))) 1

#print axioms header_iff
#print axioms simple_iff
#print axioms allowed_iff
#print axioms where_iff
#print axioms keep_iff
#print axioms filter_iff
#print axioms schema_iff
#print axioms columns_ok
#print axioms result_columns
#print axioms select_iff
#print axioms selects_typed
#print axioms merge_iff
#print axioms widths
#print axioms valid_rows
#print axioms row_cons
#print axioms widen
#print axioms row_widen
#print axioms combine_iff
#print axioms union_typed
#print axioms multiplicity
#print axioms run_iff
#print axioms returns_typed
#print axioms verify_iff
#print axioms checked_success
#print axioms projected_iff
#print axioms counts_agree

end ClosedUnion
