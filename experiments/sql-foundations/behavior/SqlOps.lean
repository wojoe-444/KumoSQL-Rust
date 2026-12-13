/- Operator forms in kumosql-sql's ast.rs and printer.rs.
   A leaf denotes one primary. Already delimited lists and subqueries
   are opaque payloads of comparison predicates. -/
namespace SqlOps

inductive Unary where
  | neg | pos | bitNot | logicalNot
  deriving DecidableEq

inductive Binary where
  | disj | conj | eq | ne | lt | le | gt | ge
  | bitOr | bitXor | bitAnd | shl | shr | add | sub | mul | div | concat
  | like (negated : Bool) | distinct (negated : Bool)
  deriving DecidableEq

inductive Test where
  | isNull (negated : Bool)
  | isBool (negated : Bool) (value : Option Bool)
  | inList (negated : Bool) (payload : Nat)
  | quantifiedLike (negated : Bool) (payload : Nat)
  deriving DecidableEq

inductive Tree where
  | leaf (id : Nat)
  | unary (op : Unary) (arg : Tree)
  | binary (op : Binary) (left right : Tree)
  | test (op : Test) (arg : Tree)
  | between (negated : Bool) (arg low high : Tree)
  | nested (arg : Tree)
  deriving DecidableEq

def Unary.power : Unary → Nat
  | .logicalNot => 3
  | _ => 11

def Binary.power : Binary → Nat
  | .disj => 1
  | .conj => 2
  | .eq | .ne | .lt | .le | .gt | .ge | .like _ | .distinct _ => 4
  | .bitOr => 5
  | .bitXor => 6
  | .bitAnd => 7
  | .shl | .shr => 8
  | .add | .sub => 9
  | .mul | .div | .concat => 10

def power : Tree → Nat
  | .leaf _ | .nested _ => 255
  | .binary op _ _ => op.power
  | .unary op _ => op.power
  | .test .. | .between .. => 4

theorem positive (e : Tree) : 0 < power e := by
  cases e with
  | binary op _ _ => cases op <;> simp [power,Binary.power]
  | unary op _ => cases op <;> simp [power,Unary.power]
  | _ => simp [power]

theorem binary_power (op : Binary) : op.power ≤ 10 ∧ op.power ≠ 3 := by
  cases op <;> simp [Binary.power]

theorem unary_power (op : Unary) : op.power = 3 ∨ op.power = 11 := by
  cases op <;> decide

/-- Strict on the right of an infix operator and on both range bounds.
    Equal precedence on the left is handled by left associativity. -/
def operand (p : Nat) (strict : Bool) (e : Tree) : Tree :=
  if power e < p ∨ (strict = true ∧ power e = p) then .nested e else e

def layout : Tree → Tree
  | .leaf x => .leaf x
  | .nested e => .nested (layout e)
  | .unary u e => .unary u (operand u.power false (layout e))
  | .binary op x y => .binary op (operand op.power false (layout x))
      (operand op.power true (layout y))
  | .test op x => .test op (operand 4 false (layout x))
  | .between neg x lo hi => .between neg (operand 4 false (layout x))
      (operand 4 true (layout lo)) (operand 4 true (layout hi))

def ready : Tree → Prop
  | .leaf _ => True
  | .nested e => ready e
  | .unary u e => ready e ∧ u.power ≤ power e
  | .binary op x y => (ready x ∧ op.power ≤ power x) ∧ (ready y ∧ op.power < power y)
  | .test _ x => ready x ∧ 4 ≤ power x
  | .between _ x lo hi => (ready x ∧ 4 ≤ power x) ∧ (ready lo ∧ 4 < power lo) ∧
      (ready hi ∧ 4 < power hi)

theorem left_ready {x : Tree} (h : ready x) (p : Nat) (limit : p < 255) :
    ready (operand p false x) ∧ p ≤ power (operand p false x) := by
  unfold operand
  split <;> simp_all [ready,power] <;> omega

theorem right_ready {x : Tree} (h : ready x) (p : Nat) (limit : p < 255) :
    ready (operand p true x) ∧ p < power (operand p true x) := by
  unfold operand
  split <;> simp_all [ready,power] <;> omega

theorem layout_ready (e : Tree) : ready (layout e) := by
  induction e with
  | leaf => trivial
  | nested _ ih => exact ih
  | unary u _ ih => exact left_ready ih u.power (by have := unary_power u; omega)
  | binary op _ _ l r =>
    have bound : op.power < 255 := by have := binary_power op; omega
    exact ⟨left_ready l _ bound,right_ready r _ bound⟩
  | test _ _ ih => exact left_ready ih 4 (by decide)
  | between _ _ _ _ a b c =>
    exact ⟨left_ready a 4 (by decide), right_ready b 4 (by decide), right_ready c 4 (by decide)⟩

theorem unchanged {e : Tree} (h : ready e) : layout e = e := by
  induction e <;> simp only [ready] at h <;> simp_all [layout,operand] <;> omega

theorem stable (e : Tree) : layout (layout e) = layout e := unchanged (layout_ready e)

/-- The result type may carry NULL, failure or a delayed computation.
    The only restriction on the interpretation is that grouping is transparent. -/
structure Meaning (α : Type) where
  atom : Nat → α
  unary : Unary → α → α
  binary : Binary → α → α → α
  test : Test → α → α
  between : Bool → α → α → α → α

def eval {α : Type} (m : Meaning α) : Tree → α
  | .leaf i => m.atom i
  | .unary op x => m.unary op (eval m x)
  | .binary op x y => m.binary op (eval m x) (eval m y)
  | .test op x => m.test op (eval m x)
  | .between neg x a b => m.between neg (eval m x) (eval m a) (eval m b)
  | .nested x => eval m x

theorem eval_operand {α : Type} (m : Meaning α) (p : Nat) (strict : Bool) (e : Tree) :
    eval m (operand p strict e) = eval m e := by
  unfold operand
  split <;> rfl

theorem eval_layout {α : Type} (m : Meaning α) (e : Tree) :
    eval m (layout e) = eval m e := by
  induction e <;> simp_all [eval,layout,eval_operand]

#print axioms layout_ready
#print axioms stable
#print axioms eval_layout
end SqlOps
