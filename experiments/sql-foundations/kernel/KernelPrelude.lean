/-!
# Kernel prelude

Lean models of the Rust standard-library operations that kernel Rust may use.
`experiments/proof-coverage/KERNEL.md` states the subset; the `--kernel`
translator maps every allowed method call `recv.m(args)` to `Rust.m recv args`
and every comparison `a < b` to `Rust.lt a b`. A method outside this file is
refused by the translator, never guessed.

This file is hand-written and trusted. Each definition cites the Rust
documentation it follows. Where the model is not literally the Rust algorithm,
the comment says why the two compute the same value. The lemmas at the end are
the facts that generated-code proofs use.

Conventions shared by every model:
* Ownership and references are erased: `&T`, `Box<T>` and `T` are one Lean type.
  Kernel Rust has no interior mutability, so erasing them loses no behaviour.
* `Vec<T>`, `&[T]` and every iterator over them are `List T`. Kernel iterators
  are finite and side-effect free, so evaluating an adaptor chain eagerly
  yields the same sequence that a lazy Rust iterator yields.
* `usize` is `Nat`. The translator refuses `usize` arithmetic, so only lengths
  and indices (which are always in range on real machines) reach this type.
-/

namespace Rust

/-- A Rust value that kernel code never inspects: a field of a mirrored type
whose own type is not imported. Nothing about it is known. -/
opaque Opaque : Type

/-! ## Ordering (`std::cmp`) -/

/-- `Ord::cmp` (https://doc.rust-lang.org/std/cmp/trait.Ord.html#tymethod.cmp).
Derived `Ord` instances of kernel types are generated beside the type. -/
class Cmp (α : Type) where
  cmp : α → α → Ordering

/-- `a.cmp(&b)`. -/
def cmp [Cmp α] (a b : α) : Ordering := Cmp.cmp a b

/-- `a < b`. `PartialOrd` must agree with `Ord` for these types
(https://doc.rust-lang.org/std/cmp/trait.Ord.html#how-can-i-implement-ord). -/
def lt [Cmp α] (a b : α) : Bool := cmp a b == .lt
/-- `a <= b`. -/
def le [Cmp α] (a b : α) : Bool := cmp a b != .gt
/-- `a > b`. -/
def gt [Cmp α] (a b : α) : Bool := cmp a b == .gt
/-- `a >= b`. -/
def ge [Cmp α] (a b : α) : Bool := cmp a b != .lt

/-- Primitive integers compare by numeric value
(https://doc.rust-lang.org/std/primitive.i64.html#impl-Ord-for-i64). -/
instance : Cmp Int64 := ⟨fun a b => compare a.toInt b.toInt⟩
instance : Cmp Int32 := ⟨fun a b => compare a.toInt b.toInt⟩
instance : Cmp UInt8 := ⟨fun a b => compare a.toNat b.toNat⟩
instance : Cmp UInt32 := ⟨fun a b => compare a.toNat b.toNat⟩
instance : Cmp UInt64 := ⟨fun a b => compare a.toNat b.toNat⟩
instance : Cmp Nat := ⟨fun a b => compare a b⟩

/-- `false < true` (https://doc.rust-lang.org/std/primitive.bool.html#impl-Ord-for-bool). -/
def boolCmp : Bool → Bool → Ordering
  | false, true => .lt
  | true, false => .gt
  | _, _ => .eq
instance : Cmp Bool := ⟨boolCmp⟩

/-- `char` compares by Unicode scalar value
(https://doc.rust-lang.org/std/primitive.char.html#impl-Ord-for-char). -/
instance : Cmp Char := ⟨fun a b => compare a.val.toNat b.val.toNat⟩

/-- Slices and vectors compare lexicographically; a proper prefix is less
(https://doc.rust-lang.org/std/primitive.slice.html#impl-Ord-for-%5BT%5D). -/
def listCmp [Cmp α] : List α → List α → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | a :: as, b :: bs =>
      match Cmp.cmp a b with
      | .eq => listCmp as bs
      | o => o
instance [Cmp α] : Cmp (List α) := ⟨listCmp⟩

/-- `str` compares its UTF-8 bytes lexicographically
(https://doc.rust-lang.org/std/primitive.str.html#impl-Ord-for-str). RFC 3629
§1 states that byte-wise lexicographic order of UTF-8 strings equals order by
code point, so comparing the character lists lexicographically is the same
order. -/
instance : Cmp String := ⟨fun a b => listCmp a.toList b.toList⟩

/-- `None < Some(_)` (https://doc.rust-lang.org/std/option/enum.Option.html#impl-Ord-for-Option%3CT%3E). -/
instance [Cmp α] : Cmp (Option α) where
  cmp
    | none, none => .eq
    | none, some _ => .lt
    | some _, none => .gt
    | some a, some b => Cmp.cmp a b

/-- Tuples compare lexicographically
(https://doc.rust-lang.org/std/primitive.tuple.html#trait-implementations-1). -/
instance [Cmp α] [Cmp β] : Cmp (α × β) where
  cmp a b :=
    match Cmp.cmp a.1 b.1 with
    | .eq => Cmp.cmp a.2 b.2
    | o => o

/-- `Ordering::is_eq` and friends (https://doc.rust-lang.org/std/cmp/enum.Ordering.html). -/
def is_eq (o : Ordering) : Bool := o == .eq
def is_ne (o : Ordering) : Bool := o != .eq
def is_lt (o : Ordering) : Bool := o == .lt
def is_le (o : Ordering) : Bool := o != .gt
def is_gt (o : Ordering) : Bool := o == .gt
def is_ge (o : Ordering) : Bool := o != .lt
/-- `Ordering::reverse`. -/
def reverse (o : Ordering) : Ordering := o.swap

/-! ## Value-preserving conversions

`clone`, borrowing adaptors and `collect` into the same sequence type return
the same value. `collect` is only translated where its target is a `Vec`; any
other target fails to elaborate because the types differ. -/

def clone (x : α) : α := x
def iter (x : α) : α := x
def into_iter (x : α) : α := x
def as_slice (x : α) : α := x
def as_ref (x : α) : α := x
def as_str (x : α) : α := x
def as_deref (x : α) : α := x
def to_vec (x : α) : α := x
def to_owned (x : α) : α := x
def to_string (x : α) : α := x
def cloned (x : α) : α := x
def copied (x : α) : α := x
def collect (x : α) : α := x

/-! ## Sequences (`Vec`, slices, iterators) -/

/-- `len` and `is_empty`. -/
class Len (α : Type) where
  len : α → Nat

/-- `<[T]>::len` counts elements. -/
instance : Len (List α) := ⟨List.length⟩
/-- `str::len` counts UTF-8 bytes (https://doc.rust-lang.org/std/primitive.str.html#method.len). -/
instance : Len String := ⟨String.utf8ByteSize⟩

def len [Len α] (x : α) : Nat := Len.len x
/-- `is_empty` is `len() == 0` for slices and strings. -/
def is_empty [Len α] (x : α) : Bool := len x == 0

/-- Functor-like methods shared by iterators, `Option` and `Result`. -/
class Mappable (F : Type → Type) where
  map {α β : Type} : F α → (α → β) → F β

/-- `Iterator::map`. -/
instance : Mappable List := ⟨fun xs f => xs.map f⟩
/-- `Option::map`. -/
instance : Mappable Option := ⟨fun o f => o.map f⟩
/-- `Result::map`. -/
instance : Mappable (Except ε) := ⟨fun e f => e.map f⟩

def map [Mappable F] (x : F α) (f : α → β) : F β := Mappable.map x f

/-- `Iterator::filter` and `Option::filter`. -/
class Filterable (F : Type → Type) where
  filter {α : Type} : F α → (α → Bool) → F α
instance : Filterable List := ⟨fun xs p => xs.filter p⟩
instance : Filterable Option := ⟨fun o p => o.filter p⟩
def filter [Filterable F] (x : F α) (p : α → Bool) : F α := Filterable.filter x p

/-- `Iterator::all`, true on an empty iterator. -/
def all (xs : List α) (p : α → Bool) : Bool := xs.all p
/-- `Iterator::any`, false on an empty iterator. -/
def any (xs : List α) (p : α → Bool) : Bool := xs.any p
/-- `Iterator::zip` stops at the shorter input. -/
def zip (xs : List α) (ys : List β) : List (α × β) := List.zip xs ys
/-- `Iterator::enumerate` pairs each element with its index, from 0. -/
def enumerate (xs : List α) : List (Nat × α) := List.zip (List.range xs.length) xs
/-- `Iterator::flat_map`. -/
def flat_map (xs : List α) (f : α → List β) : List β := xs.flatMap f
/-- `Iterator::count`. -/
def count (xs : List α) : Nat := xs.length
/-- `Iterator::rev`. -/
def rev (xs : List α) : List α := xs.reverse
/-- `Iterator::find`: the first element satisfying `p`. -/
def find (xs : List α) (p : α → Bool) : Option α := xs.find? p
/-- `Iterator::position`: the index of the first element satisfying `p`. -/
def position (xs : List α) (p : α → Bool) : Option Nat := xs.findIdx? p
/-- `Iterator::chain`. -/
def chain (xs ys : List α) : List α := xs ++ ys
/-- `<[Vec<T>]>::concat`. -/
def concat (xss : List (List α)) : List α := xss.flatten
/-- `<[T]>::first`. -/
def first (xs : List α) : Option α := xs.head?
/-- `<[T]>::last`. -/
def last (xs : List α) : Option α := xs.getLast?
/-- `<[T]>::get` with a `usize` index. -/
def get (xs : List α) (i : Nat) : Option α := xs[i]?
/-- `<[T]>::contains` uses `PartialEq`; generated equality agrees with `=`. -/
def contains [BEq α] (xs : List α) (x : α) : Bool := xs.contains x
/-- `Iterator::fold` folds from the front. -/
def fold (xs : List α) (init : β) (f : β → α → β) : β := xs.foldl f init

/-- `Vec::push` as a statement on a `let mut` local: the local becomes this. -/
def push (xs : List α) (x : α) : List α := xs ++ [x]
/-- `Vec::extend`. -/
def extend (xs ys : List α) : List α := xs ++ ys
/-- `<[T]>::sort` is a stable sort by `Ord`
(https://doc.rust-lang.org/std/primitive.slice.html#method.sort). A stable sort's
result is determined by the input order and the comparison, so Lean's stable
merge sort with the same `≤` returns the same list. -/
def sort [Cmp α] (xs : List α) : List α := xs.mergeSort (fun a b => le a b)

/-! ## `Option`, `Result` and `bool` -/

/-- `Option::is_some`. -/
def is_some (o : Option α) : Bool := o.isSome
/-- `Option::is_none`. -/
def is_none (o : Option α) : Bool := o.isNone

/-- `and_then` and `unwrap_or` on `Option` and `Result`. -/
class Bindable (F : Type → Type) where
  and_then {α β : Type} : F α → (α → F β) → F β
  unwrap_or {α : Type} : F α → α → α
instance : Bindable Option where
  and_then o f := o.bind f
  unwrap_or o d := o.getD d
instance : Bindable (Except ε) where
  and_then e f := e.bind f
  unwrap_or e d := match e with | .ok x => x | .error _ => d
def and_then [Bindable F] (x : F α) (f : α → F β) : F β := Bindable.and_then x f
def unwrap_or [Bindable F] (x : F α) (d : α) : α := Bindable.unwrap_or x d

/-- `Default::default` for the types kernel code unwraps to
(https://doc.rust-lang.org/std/default/trait.Default.html#implementors). -/
class Default (α : Type) where
  default : α
instance : Default String := ⟨""⟩
instance : Default (List α) := ⟨[]⟩
instance : Default (Option α) := ⟨none⟩
instance : Default Bool := ⟨false⟩
instance : Default Nat := ⟨0⟩
instance : Default Int64 := ⟨0⟩

/-- `Option::unwrap_or_default`. -/
def unwrap_or_default [Default α] (o : Option α) : α := o.getD Default.default
/-- `Option::ok_or`. -/
def ok_or (o : Option α) (e : ε) : Except ε α := match o with | some x => .ok x | none => .error e
/-- `Option::or`. -/
def or (o p : Option α) : Option α := match o with | some x => some x | none => p
/-- `Option::or_else`; the closure takes no argument. -/
def or_else (o : Option α) (f : Unit → Option α) : Option α :=
  match o with | some x => some x | none => f ()
/-- `bool::then_some`. Its argument is evaluated eagerly in Rust too. -/
def then_some (b : Bool) (x : α) : Option α := if b then some x else none

/-! ## Strings -/

/-- `str::chars` yields the Unicode scalar values in order. -/
def chars (s : String) : List Char := s.toList

/-- `str::to_lowercase` applies the full Unicode lowercase mapping, including
context-dependent rules. Kernel proofs never depend on its values, so it is a
constant about which nothing is known: every theorem holds for any mapping. -/
opaque to_lowercase : String → String

/-- `str::to_ascii_lowercase`: "ASCII letters 'A' to 'Z' are mapped to 'a' to
'z', but non-ASCII letters are unchanged"
(https://doc.rust-lang.org/std/primitive.str.html#method.to_ascii_lowercase).
`Char.toLower` changes exactly `A`-`Z`. -/
def to_ascii_lowercase (s : String) : String := ⟨s.data.map Char.toLower⟩

/-- `str::is_ascii`: "Checks if all characters in this string are within the
ASCII range" (https://doc.rust-lang.org/std/primitive.str.html#method.is_ascii),
that is below U+0080. -/
def is_ascii (s : String) : Bool := s.data.all fun c => c.toNat < 128

/-- Removes a prefix of characters, if present. -/
def stripPrefixList : List Char → List Char → Option (List Char)
  | s, [] => some s
  | [], _ :: _ => none
  | c :: s, d :: p => if c = d then stripPrefixList s p else none

/-- `str::strip_prefix` with a `&str` pattern. Byte prefixes of UTF-8 that are
themselves valid UTF-8 are exactly character prefixes. -/
def strip_prefix (s p : String) : Option String := (stripPrefixList s.toList p.toList).map List.asString
/-- `str::starts_with` with a `&str` pattern. -/
def starts_with (s p : String) : Bool := (stripPrefixList s.toList p.toList).isSome

/-! ## Checked integer arithmetic

The translator refuses `+`, `-` and `*` on fixed-width integers; kernel code
calls these instead. Each returns `None` exactly when the mathematical result is
outside the type's range (https://doc.rust-lang.org/std/primitive.i64.html#method.checked_add). -/

/-- The `Int64` holding `r`, when `r` is in range. -/
def int64Of (r : Int) : Option Int64 :=
  if -2 ^ 63 ≤ r ∧ r < 2 ^ 63 then some (Int64.ofInt r) else none

def checked_add (a b : Int64) : Option Int64 := int64Of (a.toInt + b.toInt)
def checked_sub (a b : Int64) : Option Int64 := int64Of (a.toInt - b.toInt)
def checked_mul (a b : Int64) : Option Int64 := int64Of (a.toInt * b.toInt)
/-- `i64::checked_neg` fails only on `i64::MIN`. -/
def checked_neg (a : Int64) : Option Int64 := int64Of (- a.toInt)

/-! ## Lemmas -/

theorem int64Of_toInt {r : Int} {x : Int64} (h : int64Of r = some x) : x.toInt = r := by
  unfold int64Of at h
  split at h
  · rename_i hr
    cases h
    rw [Int64.toInt_ofInt]
    exact Int.bmod_eq_of_le (by have := hr.1; simp [Int64.size] at *; omega)
      (by have := hr.2; simp [Int64.size] at *; omega)
  · cases h

/-- What Rust requires of every `Ord` implementation: `cmp` is a total order
(https://doc.rust-lang.org/std/cmp/trait.Ord.html#corollaries). -/
structure LawfulCmp (α : Type) [Cmp α] : Prop where
  eq_of : ∀ a b : α, Cmp.cmp a b = .eq → a = b
  swap : ∀ a b : α, Cmp.cmp b a = (Cmp.cmp a b).swap
  trans : ∀ a b c : α, Cmp.cmp a b ≠ .gt → Cmp.cmp b c ≠ .gt → Cmp.cmp a c ≠ .gt

namespace LawfulCmp

variable {α : Type} [Cmp α] (h : LawfulCmp α)
include h

theorem refl (a : α) : Cmp.cmp a a = .eq := by
  have := h.swap a a
  cases e : Cmp.cmp a a <;> simp_all [Ordering.swap]

theorem lt_trans_le {a b c : α} (hab : Cmp.cmp a b = .lt) (hbc : Cmp.cmp b c ≠ .gt) :
    Cmp.cmp a c = .lt := by
  have hac := h.trans a b c (by simp [hab]) hbc
  cases e : Cmp.cmp a c
  · rfl
  · have := h.eq_of a c e
    subst this
    have := h.swap a b
    simp_all [Ordering.swap]
  · exact absurd e hac

theorem le_trans_lt {a b c : α} (hab : Cmp.cmp a b ≠ .gt) (hbc : Cmp.cmp b c = .lt) :
    Cmp.cmp a c = .lt := by
  have hac := h.trans a b c hab (by simp [hbc])
  cases e : Cmp.cmp a c
  · rfl
  · have := h.eq_of a c e
    subst this
    have hs := h.swap a b
    rw [hbc] at hs
    cases e2 : Cmp.cmp a b <;> simp [e2, Ordering.swap] at hs hab
  · exact absurd e hac

end LawfulCmp

/-- A comparison by an injective integer key is a total order. -/
theorem LawfulCmp.ofInt {α : Type} [Cmp α] (f : α → Int) (inj : ∀ a b, f a = f b → a = b)
    (hc : ∀ a b, Cmp.cmp a b = compare (f a) (f b)) : LawfulCmp α where
  eq_of a b e := by
    rw [hc] at e
    exact inj a b (Int.compare_eq_eq.mp e)
  swap a b := by
    simp only [hc]
    exact (Int.compare_swap _ _).symm
  trans a b c x y := by
    simp only [hc, ne_eq, Int.compare_eq_gt, Int.not_lt] at *
    omega

theorem lawful_int64 : LawfulCmp Int64 :=
  LawfulCmp.ofInt Int64.toInt (fun _ _ e => Int64.toInt_inj.mp e) (fun _ _ => rfl)

/-- A comparison by an injective natural-number key is a total order. -/
theorem LawfulCmp.ofNat {α : Type} [Cmp α] (f : α → Nat) (inj : ∀ a b, f a = f b → a = b)
    (hc : ∀ a b, Cmp.cmp a b = compare (f a) (f b)) : LawfulCmp α where
  eq_of a b e := by
    rw [hc] at e
    exact inj a b (Nat.compare_eq_eq.mp e)
  swap a b := by
    simp only [hc]
    exact (Nat.compare_swap _ _).symm
  trans a b c x y := by
    simp only [hc, ne_eq, Nat.compare_eq_gt, Nat.not_lt] at *
    omega

theorem lawful_char : LawfulCmp Char :=
  LawfulCmp.ofNat (fun c => c.val.toNat) (fun _ _ e => Char.ext (UInt32.toNat_inj.mp e))
    (fun _ _ => rfl)

theorem lawful_bool : LawfulCmp Bool where
  eq_of a b := by cases a <;> cases b <;> simp [Cmp.cmp, boolCmp]
  swap a b := by cases a <;> cases b <;> rfl
  trans a b c := by cases a <;> cases b <;> cases c <;> simp [Cmp.cmp, boolCmp]

theorem lawful_list {α : Type} [Cmp α] (h : LawfulCmp α) : LawfulCmp (List α) where
  eq_of := by
    intro xs
    induction xs with
    | nil => intro ys e; cases ys <;> simp_all [Cmp.cmp, listCmp]
    | cons a as ih =>
      intro ys e
      cases ys with
      | nil => simp [Cmp.cmp, listCmp] at e
      | cons b bs =>
        simp only [Cmp.cmp, listCmp] at e
        cases hab : Cmp.cmp a b <;> simp [hab] at e
        rw [h.eq_of a b hab, ih bs e]
  swap := by
    intro xs
    induction xs with
    | nil => intro ys; cases ys <;> rfl
    | cons a as ih =>
      intro ys
      cases ys with
      | nil => rfl
      | cons b bs =>
        have hs := h.swap a b
        show listCmp (b :: bs) (a :: as) = (listCmp (a :: as) (b :: bs)).swap
        simp only [listCmp]
        cases e : Cmp.cmp a b <;> simp only [e, Ordering.swap] at hs <;>
          simp only [hs, Ordering.swap] <;> exact ih bs
  trans := by
    intro xs
    induction xs with
    | nil => intro ys zs _ _; cases zs <;> simp [Cmp.cmp, listCmp]
    | cons a as ih =>
      intro ys zs h1 h2
      cases ys with
      | nil => simp [Cmp.cmp, listCmp] at h1
      | cons b bs =>
        cases zs with
        | nil => simp [Cmp.cmp, listCmp] at h2
        | cons c cs =>
          simp only [Cmp.cmp, listCmp] at h1 h2 ⊢
          cases x : Cmp.cmp a b <;> simp only [x] at h1
          · rw [h.lt_trans_le x (by intro g; simp [g] at h2)]
            simp
          · have := h.eq_of a b x
            subst this
            cases y : Cmp.cmp a c <;> simp only [y] at h2 ⊢
            · simp
            · exact ih bs cs h1 h2
            · exact absurd rfl h2
          · exact absurd rfl h1

theorem lawful_string : LawfulCmp String where
  eq_of a b e := String.ext ((lawful_list lawful_char).eq_of a.toList b.toList e)
  swap a b := (lawful_list lawful_char).swap a.toList b.toList
  trans a b c := (lawful_list lawful_char).trans a.toList b.toList c.toList

theorem sort_perm [Cmp α] (xs : List α) : (sort xs).Perm xs := List.mergeSort_perm _ _

/-- Under a total order, `sort` maps permutations of one list to one list. -/
theorem sort_eq_of_perm {α : Type} [Cmp α] (h : LawfulCmp α) {xs ys : List α}
    (p : xs.Perm ys) : sort xs = sort ys := by
  have le_total : ∀ a b : α, (le a b || le b a) = true := by
    intro a b
    have := h.swap a b
    simp only [le, cmp, Bool.or_eq_true, bne_iff_ne, ne_eq]
    cases e : Cmp.cmp a b <;> simp_all [Ordering.swap]
  have le_trans : ∀ a b c : α, le a b = true → le b c = true → le a c = true := by
    intro a b c
    simp only [le, cmp, bne_iff_ne, ne_eq]
    exact h.trans a b c
  apply List.Perm.eq_of_sorted (le := fun a b => le a b = true)
  · intro a b _ _ hab hba
    apply h.eq_of
    have := h.swap a b
    simp only [le, cmp, bne_iff_ne, ne_eq] at hab hba
    cases e : Cmp.cmp a b <;> simp_all [Ordering.swap]
  · exact List.sorted_mergeSort le_trans le_total xs
  · exact List.sorted_mergeSort le_trans le_total ys
  · exact (List.mergeSort_perm xs _).trans (p.trans (List.mergeSort_perm ys _).symm)

/-! ### Unfolding

Generated code keeps every Rust call visible. These `simp` lemmas unfold the
calls that do not change a value, so proofs read the definitions directly. -/

section Unfold
variable {α β : Type}
@[simp] theorem clone_eq (x : α) : clone x = x := rfl
@[simp] theorem iter_eq (x : α) : iter x = x := rfl
@[simp] theorem into_iter_eq (x : α) : into_iter x = x := rfl
@[simp] theorem as_slice_eq (x : α) : as_slice x = x := rfl
@[simp] theorem as_ref_eq (x : α) : as_ref x = x := rfl
@[simp] theorem as_str_eq (x : α) : as_str x = x := rfl
@[simp] theorem as_deref_eq (x : α) : as_deref x = x := rfl
@[simp] theorem to_vec_eq (x : α) : to_vec x = x := rfl
@[simp] theorem to_owned_eq (x : α) : to_owned x = x := rfl
@[simp] theorem to_string_eq (x : α) : to_string x = x := rfl
@[simp] theorem cloned_eq (x : α) : cloned x = x := rfl
@[simp] theorem copied_eq (x : α) : copied x = x := rfl
@[simp] theorem collect_eq (x : α) : collect x = x := rfl
@[simp] theorem chain_eq (xs ys : List α) : chain xs ys = xs ++ ys := rfl
@[simp] theorem len_list (xs : List α) : len xs = xs.length := rfl
@[simp] theorem is_empty_list (xs : List α) : is_empty xs = (xs.length == 0) := rfl
@[simp] theorem map_list (xs : List α) (f : α → β) : map xs f = xs.map f := rfl
@[simp] theorem map_option (o : Option α) (f : α → β) : map o f = o.map f := rfl
@[simp] theorem filter_list (xs : List α) (p : α → Bool) : filter xs p = xs.filter p := rfl
@[simp] theorem flat_map_eq (xs : List α) (f : α → List β) : flat_map xs f = xs.flatMap f := rfl
@[simp] theorem fold_eq (xs : List α) (init : β) (f : β → α → β) : fold xs init f = xs.foldl f init := rfl
@[simp] theorem get_eq (xs : List α) (i : Nat) : get xs i = xs[i]? := rfl
@[simp] theorem push_eq (xs : List α) (x : α) : push xs x = xs ++ [x] := rfl
@[simp] theorem then_some_true (x : α) : then_some true x = some x := rfl
@[simp] theorem then_some_false (x : α) : then_some false x = none := rfl
end Unfold

end Rust
