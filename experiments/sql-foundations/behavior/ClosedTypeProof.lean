import RustClosedTypes
import ClosedProof

namespace ClosedTypes
open ClosedKeys

def Compatible (x y : Ty) := x = .null ∨ y = .null ∨ x = y

theorem unify_iff (x y t : Ty) :
    unify x y = some t ↔ Compatible x y ∧ t = (if x = .null then y else x) := by
  unfold Compatible
  cases x <;> cases y <;> cases t <;> decide

def named (c : String) (cols : List (String × Ty)) :=
  cols.filterMap fun p => if p.1 = c then some p.2 else none

def Binds (ss : List Source) (parts : List String) (t : Ty) : Prop :=
  (∃ c, parts = [c] ∧ named c (ss.flatMap Source.columns) = [t]) ∨
  (∃ a c s, parts = [a,c] ∧ ss.filter (fun x => x.qualifier == some a) = [s] ∧
    named c s.columns = [t])

theorem named_hits (c : String) (s : Source) : named c s.columns = hits s c := by
  unfold hits named
  induction s.columns with
  | nil => rfl
  | cons p ps ih => by_cases h : p.1 = c <;> simp [h,ih]

theorem all_hits (ss : List Source) (c : String) :
    named c (ss.flatMap Source.columns) = ss.flatMap (fun s => hits s c) := by
  induction ss with
  | nil => rfl
  | cons s ss ih =>
    have app (xs ys) : named c (xs ++ ys) = named c xs ++ named c ys := by
      simp [named]
    simp [app,named_hits,ih]

theorem resolve_iff (ss : List Source) (parts : List String) (t : Ty) :
    resolve ss parts = some t ↔ Binds ss parts t := by
  match parts with
  | [] | _ :: _ :: _ :: _ => simp [resolve,Binds]
  | [c] =>
    simp [resolve,Binds,all_hits]
    split <;> grind
  | [a,c] =>
    simp [resolve,Binds,named_hits]
    split <;> grind

def BinaryRule (op : Binary) (x y t : Ty) : Prop :=
  match op with
  | .math _ => (x = .null ∨ x = .int) ∧ (y = .null ∨ y = .int) ∧ t = .int
  | .logic _ => (x = .null ∨ x = .bool) ∧ (y = .null ∨ y = .bool) ∧ t = .bool
  | .rel _ => Compatible x y ∧ t = .bool
  | .other => False

theorem binary_iff (op : Binary) (x y t : Ty) :
    binaryType op x y = some t ↔ BinaryRule op x y t := by
  cases op <;> simp [binaryType,BinaryRule,unify_iff] <;> grind

def LitType : Cell → Ty
  | .null => .null
  | .int _ => .int
  | .bool _ => .bool
  | .str _ => .str

def Judges (ss : List Source) : Term → Ty → Prop
  | .lit v, t => LitType v = t
  | .col ps, t => Binds ss ps t
  | .nested e, t => Judges ss e t
  | .minus e, t => (Judges ss e .int ∨ Judges ss e .null) ∧ t = .int
  | .neg e, t => (Judges ss e .bool ∨ Judges ss e .null) ∧ t = .bool
  | .isNull e _, t => (∃ x, Judges ss e x) ∧ t = .bool
  | .binary l op r, t => ∃ x y, Judges ss l x ∧ Judges ss r y ∧ BinaryRule op x y t
  | .reject, _ => False

theorem infer_iff (ss : List Source) (e : Term) (t : Ty) :
    infer ss e = some t ↔ Judges ss e t := by
  induction e generalizing t with
  | lit v => cases v <;> simp [Judges,infer,LitType]
  | col => exact resolve_iff ..
  | nested e ih => exact ih t
  | minus e ih | neg e ih =>
    simp [Judges,infer,Option.bind_eq_some_iff,unaryType,← ih]
    grind
  | isNull e b ih => simp [Judges,infer,← ih] <;> grind
  | binary l op r il ir =>
    simp [Judges,infer,Option.bind_eq_some_iff,binary_iff,← il,← ir]
  | reject => simp [Judges,infer]

theorem closed_binary (l r : Term) (op : Binary) :
    closed (.binary l op r) = true ↔
      op ≠ .other ∧ closed l = true ∧ closed r = true := by
  cases op <;> simp [closed]

theorem well_typed_closed (ss : List Source) (e : Term) (t : Ty)
    (h : Judges ss e t) : closed e = true := by
  induction e generalizing t with
  | col | lit => rfl
  | nested e ih => exact ih t h
  | minus e ih | neg e ih => rcases h.1 with a | a <;> exact ih _ a
  | isNull e b ih => obtain ⟨x,a⟩ := h.1; exact ih x a
  | binary l op r il ir =>
    obtain ⟨x,y,a,b,rule⟩ := h
    cases op <;> simp_all [closed,BinaryRule,il x a,ir y b]
  | reject => exact False.elim h

#print axioms unify_iff
#print axioms named_hits
#print axioms all_hits
#print axioms resolve_iff
#print axioms binary_iff
#print axioms infer_iff
#print axioms closed_binary
#print axioms well_typed_closed

end ClosedTypes
