import ClosedTypeProof

/- Independent reference evaluation of expressions with an explicit lookup. An
   unsupported operand, unresolved column or arithmetic error stops the
   whole derivation. Both operands are evaluated before applying a rule. -/
namespace ClosedTypes
open ClosedKeys

def checked (i : Int) : Option Cell :=
  if -(2^63) ≤ i ∧ i < 2^63 then some (.int i) else none

def minus : Cell → Option Cell
  | .null => some .null
  | .int i => checked (-i)
  | _ => none

def neg : Cell → Option Cell
  | .null => some .null
  | .bool b => some (.bool (!b))
  | _ => none

def arithmetic (op : MathOp) : Cell → Cell → Option Cell
  | .null, _ | _, .null => some .null
  | .int x, .int y => checked (match op with
    | .add => x + y
    | .sub => x - y
    | .mul => x * y)
  | _, _ => none

def logic (op : LogicOp) : Cell → Cell → Option Cell
  | .bool a, .bool b => some (.bool (match op with
    | .conj => a && b
    | .disj => a || b))
  | .null, .null => some .null
  | .bool a, .null | .null, .bool a => some (match op with
    | .conj => if a then .null else .bool false
    | .disj => if a then .bool true else .null)
  | _, _ => none

def relation (op : RelOp) (o : Ordering) : Cell :=
  .bool (match op with
    | .eq => o == .eq
    | .ne => o != .eq
    | .lt => o == .lt
    | .le => o != .gt
    | .gt => o == .gt
    | .ge => o != .lt)

def relational (op : RelOp) : Cell → Cell → Option Cell
  | .null, _ | _, .null => some .null
  | .int x, .int y => some (relation op (compare x y))
  | .bool x, .bool y => some (relation op (compare x y))
  | .str x, .str y => some (relation op (compare x y))
  | _, _ => none

def applyOp : Binary → Cell → Cell → Option Cell
  | .math op => arithmetic op
  | .logic op => logic op
  | .rel op => relational op
  | .other => fun _ _ => none

def evalWith (get : List String → Option Cell) : Term → Option Cell
  | .lit (.int i) => checked i
  | .lit v => some v
  | .col ps => get ps
  | .reject => none
  | .nested e => evalWith get e
  | .minus e => (evalWith get e).bind minus
  | .neg e => (evalWith get e).bind neg
  | .isNull e b => (evalWith get e).map fun v => .bool ((v == .null) != b)
  | .binary l op r => do
    let a ← evalWith get l
    let b ← evalWith get r
    applyOp op a b

def eval := evalWith (fun _ => none)

theorem checked_iff_value (i : Int) (v : Cell) :
    checked i = some v ↔ -(2^63) ≤ i ∧ i < 2^63 ∧ v = .int i := by
  unfold checked
  split <;> simp_all <;> grind

theorem checked_fits {i : Int} {v : Cell} (h : checked i = some v) : fits v .int = true := by
  obtain ⟨a,b,rfl⟩ := (checked_iff_value ..).mp h
  exact decide_eq_true ⟨a,b⟩

theorem math_fits (op : MathOp) (a b v : Cell) (h : arithmetic op a b = some v) :
    fits v .int = true := by
  cases a <;> cases b <;> simp [arithmetic] at h <;>
    first | exact checked_fits h | subst v; rfl

theorem logic_fits (op : LogicOp) (a b v : Cell) (h : logic op a b = some v) :
    fits v .bool = true := by
  cases a <;> cases b <;> simp [logic] at h <;> subst v <;> cases op <;>
    first | rfl | rename_i x; cases x <;> rfl

theorem rel_fits (op : RelOp) (a b v : Cell) (h : relational op a b = some v) :
    fits v .bool = true := by
  cases a <;> cases b <;> simp [relational] at h <;> subst v <;> rfl

theorem eval_with_fits {ss : List Source} {get : List String → Option Cell}
    (correct : ∀ ps t v, Binds ss ps t → get ps = some v → fits v t = true)
    (e : Term) (t : Ty) (v : Cell)
    (typed : Judges ss e t) (h : evalWith get e = some v) : fits v t = true := by
  induction e generalizing v t with
  | lit c =>
    cases c <;> simp [Judges,LitType] at typed <;> subst t <;> simp [evalWith] at h
    all_goals first | exact checked_fits h | subst v; rfl
  | nested e ih => exact ih t v typed h
  | col ps => exact correct ps t v typed h
  | reject => contradiction
  | minus e =>
    rw [Judges] at typed
    rw [typed.2]
    obtain ⟨a,_,ha⟩ := Option.bind_eq_some_iff.mp h
    cases a <;> simp [minus] at ha
    all_goals first | exact checked_fits ha | subst v; rfl
  | neg e =>
    rw [Judges] at typed
    rw [typed.2]
    obtain ⟨a,_,ha⟩ := Option.bind_eq_some_iff.mp h
    cases a <;> simp [neg] at ha <;> subst v <;> rfl
  | isNull e b =>
    rw [Judges] at typed
    rw [typed.2]
    simp [evalWith] at h
    obtain ⟨_,_,rfl⟩ := h
    rfl
  | binary l op r =>
    obtain ⟨x,y,_,_,ht⟩ := typed
    simp [evalWith,Option.bind_eq_some_iff] at h
    obtain ⟨a,_,b,_,hv⟩ := h
    cases op <;> simp [BinaryRule] at ht
    · exact ht.2.2.symm ▸ math_fits _ a b v hv
    · exact ht.2.2.symm ▸ logic_fits _ a b v hv
    · exact ht.2.symm ▸ rel_fits _ a b v hv

theorem eval_fits (e : Term) (t : Ty) (v : Cell)
    (typed : Judges [] e t) (h : eval e = some v) : fits v t = true := by
  exact eval_with_fits (get := fun _ => none) (by simp) e t v typed h

#print axioms eval_with_fits
#print axioms checked_iff_value
#print axioms checked_fits
#print axioms math_fits
#print axioms logic_fits
#print axioms rel_fits
#print axioms eval_fits

abbrev Projection := List (String × Term)
abbrev Result := List (String × Ty × Cell)

def derive : Projection → Option Result
  | [] => some []
  | (name,e) :: es => do
    let t ← infer [] e
    let v ← eval e
    let rest ← derive es
    return (name,t,v) :: rest

def Produces : Projection → Result → Prop
  | [], [] => True
  | (name,e) :: es, (label,t,v) :: vs =>
    name = label ∧ Judges [] e t ∧ eval e = some v ∧ Produces es vs
  | _, _ => False

theorem derive_iff (es : Projection) (xs : Result) :
    derive es = some xs ↔ Produces es xs := by
  induction es generalizing xs with
  | nil => cases xs <;> simp [derive,Produces]
  | cons p ps ih =>
    obtain ⟨n,e⟩ := p
    cases xs with
    | nil => simp [derive,Produces,Option.bind_eq_some_iff]
    | cons x xs =>
      obtain ⟨m,t,v⟩ := x
      simp [derive,Produces,Option.bind_eq_some_iff,infer_iff,ih] <;> grind

def observe (xs : Result) : Observation :=
  ⟨xs.map (·.2.1),xs.map Prod.fst,[xs.map (·.2.2)]⟩

theorem produces_typed (es : Projection) (xs : Result)
    (h : Produces es xs) : Typed (observe xs) := by
  rw [← valid_iff]
  simp [observe,valid]
  induction es generalizing xs with
  | nil => cases xs <;> simp_all [Produces]
  | cons p ps ih =>
    obtain ⟨n,e⟩ := p
    cases xs with
    | nil => contradiction
    | cons x xs =>
      obtain ⟨m,t,v⟩ := x
      obtain ⟨_,ht,hv,hs⟩ := h
      simp
      rintro a b (⟨rfl,rfl⟩ | mem)
      · exact eval_fits e _ _ ht hv
      · exact ih xs hs a b mem

def project (es : Projection) : Option Result :=
  if es.isEmpty then none else derive es

theorem project_iff (es : Projection) (xs : Result) :
    project es = some xs ↔ es ≠ [] ∧ Produces es xs := by
  cases es <;> simp [project,derive_iff]

/-- Reconstruct the full observations from both SELECT lists, without
    trusting either a caller's schema or the evaluator's row or keys. -/
def verify (names : Bool) (l r : Projection) : Bool :=
  match project l, project r with
  | some a, some b => recheck names (observe a) (observe b) 1
  | _, _ => false

theorem verify_iff (names : Bool) (l r : Projection) :
    verify names l r = true ↔
    ∃ a b, (l ≠ [] ∧ Produces l a) ∧ (r ≠ [] ∧ Produces r b) ∧ Agree names (observe a) (observe b) := by
  simp only [← project_iff]
  unfold verify
  cases hl : project l <;> cases hr : project r <;> simp
  next a b =>
    have ta := produces_typed l a ((project_iff ..).mp hl |>.2)
    have tb := produces_typed r b ((project_iff ..).mp hr |>.2)
    simp only [recheck_iff,ta,tb,true_and]
    simp [observe]

theorem projected_iff (c : Codec) (ok : Faithful c) (names : Bool) (l r : Projection) :
    prove c names ((project l).map observe) ((project r).map observe) = some 1 ↔
    verify names l r = true := by
  simp only [prove_iff c ok,verify_iff,← project_iff]
  cases project l <;> cases project r <;> simp [observe]

#print axioms derive_iff
#print axioms produces_typed
#print axioms project_iff
#print axioms verify_iff
#print axioms projected_iff

#guard !verify true [] []
#guard resolve [⟨some "a",[("x",.int)]⟩,⟨some "a",[]⟩] ["a","x"] == none
#guard resolve [⟨none,[("x",.int),("x",.int)]⟩] ["x"] == none
#guard resolve [⟨some "a",[("x",.int)]⟩,⟨none,[("x",.bool)]⟩] ["a","x"] == some .int
#guard !verify true [("n",.binary (.lit (.int (2^63-1))) (.math .add) (.lit (.int 1)))]
  [("n",.lit (.int (-(2^63))))]
#guard !verify true [("n",.binary (.lit .null) (.math .mul) (.lit (.bool true)))]
  [("n",.lit .null)]
#guard !verify true [("n",.col ["x"])] [("n",.col ["x"])]
#guard !verify true [("n",.neg (.lit .null))] [("n",.lit .null)]
#guard verify true [("n",.binary (.lit (.bool false)) (.logic .conj) (.lit .null))]
  [("n",.lit (.bool false))]

end ClosedTypes
