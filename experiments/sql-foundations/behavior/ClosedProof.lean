import RustClosed
import BagObservation

namespace ClosedKeys
open JoinTrial.BagObservation

structure Code (sep : Char) (encode : α → Text) : Prop where
  nonempty : ∀ x, encode x ≠ []
  clean : ∀ x, sep ∉ encode x
  unique : ∀ x y, encode x = encode y → x = y

theorem split_code {sep : Char} {encode : α → Text} (c : Code sep encode)
    (x : α) (xs : List α) :
    (join sep encode (x :: xs)).takeWhile (· != sep) = encode x ∧
    ((join sep encode (x :: xs)).dropWhile (· != sep)).drop 1 = join sep encode xs := by
  have clean : ∀ b ∈ encode x, (b != sep) = true := by
    intro b mem
    simp
    intro eq
    exact c.clean x (eq ▸ mem)
  rw [join,List.takeWhile_append_of_pos clean,List.dropWhile_append_of_pos clean]
  cases xs <;> simp [join]

theorem join_unique {sep : Char} {encode : α → Text} (c : Code sep encode)
    (xs ys : List α) (eq : join sep encode xs = join sep encode ys) : xs = ys := by
  induction xs generalizing ys with
  | nil =>
    cases ys with
    | nil => rfl
    | cons y ys => simp [join,c.nonempty] at eq
  | cons x xs ih =>
    cases ys with
    | nil => simp [join,c.nonempty] at eq
    | cons y ys =>
      have a := split_code c x xs
      rw [eq] at a
      have b := split_code c y ys
      rw [c.unique x y (a.1.symm.trans b.1),ih ys (a.2.symm.trans b.2)]

structure Faithful (c : Codec) : Prop where
  decimal : ∀ i j, c.decimal i = c.decimal j → i = j
  debug : ∀ s t, c.debug s = c.debug t → s = t
  number : ∀ i, Char.ofNat 31 ∉ c.decimal i
  string : ∀ s, Char.ofNat 31 ∉ c.debug s

theorem string_encoding (c : Codec) (s : String) :
    group c (.str s) = 'S' :: c.debug s := rfl

theorem key_encoding (c : Codec) (r : Row) :
    key c r = join (Char.ofNat 31) (group c) r := rfl

theorem group_code (c : Codec) (ok : Faithful c) :
    Code (Char.ofNat 31) (group c) := by
  constructor
  · intro x
    cases x <;> simp [group]
  · intro x
    cases x with
    | null => simp only [group]; decide
    | bool b => simp only [group]; cases b <;> decide
    | int i => exact List.not_mem_cons_of_ne_of_not_mem (by decide) (ok.number i)
    | str s => exact List.not_mem_cons_of_ne_of_not_mem (by decide) (ok.string s)
  · intro x y
    cases x <;> cases y <;> simp [group]
    · rename_i b d
      cases b <;> cases d <;> decide
    · exact ok.decimal _ _
    · exact ok.debug _ _

theorem key_unique (c : Codec) (ok : Faithful c) (x y : Row)
    (h : key c x = key c y) : x = y :=
  join_unique (group_code c ok) x y h

theorem lookup_count (xs : List Text) (k : Text) (start : Nat) :
    lookup xs k start = start + xs.count k := by
  unfold lookup
  induction xs generalizing start with
  | nil => simp
  | cons x xs ih =>
    rw [List.foldl_cons,ih,List.count_cons]
    by_cases eq : x == k <;> simp [eq] <;> omega

theorem mapEq_iff (xs ys : List Text) : mapEq xs ys = true ↔ xs.Perm ys := by
  simp only [mapEq,List.all_eq_true,beq_iff_eq,lookup_count,Nat.zero_add,perm_iff_support_counts]

theorem keyed_count (c : Codec) (ok : Faithful c) (xs : List Row) (r : Row) :
    (xs.map (key c)).count (key c r) = xs.count r := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    have eq : key c x = key c r ↔ x = r := ⟨key_unique c ok x r,congrArg _⟩
    simp [List.count_cons,ih,eq]

theorem keyed_perm (c : Codec) (ok : Faithful c) (xs ys : List Row) :
    (xs.map (key c)).Perm (ys.map (key c)) ↔ xs.Perm ys := by
  refine ⟨fun h => perm_iff_multiplicity.mpr fun r => ?_,fun h => h.map _⟩
  simpa only [keyed_count c ok] using h.count_eq (key c r)

theorem bag_iff (c : Codec) (ok : Faithful c) (a b : Observation) :
    sameBag c a b = true ↔ a.names.length = b.names.length ∧ a.rows.Perm b.rows := by
  simp [sameBag,mapEq_iff,keyed_perm c ok]

#print axioms split_code
#print axioms join_unique
#print axioms string_encoding
#print axioms key_encoding
#print axioms group_code
#print axioms key_unique
#print axioms lookup_count
#print axioms mapEq_iff
#print axioms keyed_count
#print axioms keyed_perm
#print axioms bag_iff

def output : Ty → Ty
  | .null => .int
  | t => t

theorem finalized_eq (t : Ty) : finalized t = output t := by
  cases t <;> rfl

theorem kinds_perm (a b : Observation) (width : a.names.length = b.names.length)
    (rows : a.rows.Perm b.rows) : kinds a = kinds b := by
  have same (p : Row → Bool) : a.rows.any p = b.rows.any p := by
    apply Bool.eq_iff_iff.mpr
    simp only [List.any_eq_true,rows.mem_iff]
  simp only [kinds,width,same]

def Agree (names : Bool) (a b : Observation) : Prop :=
  a.inferred.map output = b.inferred.map output ∧
  (names = true → a.names = b.names) ∧
  a.names.length = b.names.length ∧ a.rows.Perm b.rows

theorem accepts_iff (c : Codec) (ok : Faithful c) (names : Bool) (a b : Observation) :
    accepts c names a b = true ↔ Agree names a b := by
  have final (ts : List Ty) : ts.map finalized = ts.map output :=
    congrArg (fun f => ts.map f) (funext finalized_eq)
  have bag := bag_iff c ok a b
  have kinds := kinds_perm a b
  unfold accepts Agree
  simp only [final]
  simp [bag]
  grind

/-- A missing evaluation or failed inference cannot yield a reason.
    The number in a success is the length of both bags. -/
theorem prove_iff (c : Codec) (ok : Faithful c) (names : Bool)
    (l r : Option Observation) (n : Nat) :
    prove c names l r = some n ↔ ∃ a b, l = some a ∧ r = some b ∧
      Agree names a b ∧ a.rows.length = n ∧ b.rows.length = n := by
  cases l <;> cases r <;> simp [prove]
  next a b =>
    rw [accepts_iff c ok]
    exact ⟨fun ⟨h,len⟩ => ⟨h,len,h.2.2.2.length_eq.symm.trans len⟩,
           fun ⟨h,len,_⟩ => ⟨h,len⟩⟩

#print axioms finalized_eq
#print axioms kinds_perm
#print axioms accepts_iff
#print axioms prove_iff

/-- Check the supplied result itself, without using string keys, their
    renderer, evaluator type labels or a Rust equality decision. -/
def fits : Cell → Ty → Bool
  | .null, _ => true
  | .int i, .int => decide (-(2^63) ≤ i ∧ i < 2^63)
  | .bool _, .bool | .str _, .str => true
  | _, _ => false

def valid (a : Observation) :=
  a.names.length == a.inferred.length && a.rows.all fun row =>
    row.length == a.inferred.length &&
    (row.zip a.inferred).all (fun p => fits p.1 p.2)

def Typed (a : Observation) : Prop :=
  a.names.length = a.inferred.length ∧ ∀ row ∈ a.rows,
    row.length = a.inferred.length ∧
    ∀ i (h : i < row.length) (k : i < a.inferred.length), fits row[i] a.inferred[i] = true

theorem valid_iff (a : Observation) : valid a = true ↔ Typed a := by
  simp only [valid,Typed,Bool.and_eq_true,beq_iff_eq,List.all_eq_true]
  apply and_congr_right
  intro _
  apply forall_congr'
  intro row
  apply forall_congr'
  intro _
  apply and_congr_right
  intro _
  constructor
  · intro all i h k
    have hi : i < (row.zip a.inferred).length := by rw [List.length_zip]; omega
    simpa using all _ (List.getElem_mem hi)
  · intro check pair mem
    obtain ⟨i,h,rfl⟩ := List.getElem_of_mem mem
    rw [List.length_zip] at h
    simpa using check i (by omega) (by omega)

def recheck (names : Bool) (a b : Observation) (n : Nat) : Bool :=
  valid a && valid b && a.rows.length == n &&
  a.inferred.map output == b.inferred.map output &&
  (!names || a.names == b.names) &&
  (separatingPayload? a.rows b.rows).isNone

theorem recheck_iff (names : Bool) (a b : Observation) (n : Nat) :
    recheck names a b n = true ↔
      Typed a ∧ Typed b ∧ Agree names a b ∧ a.rows.length = n ∧ b.rows.length = n := by
  simp only [recheck,Bool.and_eq_true,Bool.or_eq_true,Bool.not_eq_true',beq_iff_eq,
    valid_iff,Option.isNone_iff_eq_none,separatingPayload_none_iff,Agree]
  constructor
  · rintro ⟨⟨⟨⟨⟨va,vb⟩,len⟩,types⟩,name⟩,perm⟩
    have eq := congrArg List.length types
    simp only [List.length_map] at eq
    exact ⟨va,vb,⟨types,by grind,va.1.trans (eq.trans vb.1.symm),perm⟩,len,
      perm.length_eq.symm.trans len⟩
  · rintro ⟨va,vb,⟨types,name,_,perm⟩,len,_⟩
    exact ⟨⟨⟨⟨⟨va,vb⟩,len⟩,types⟩,by grind⟩,perm⟩

theorem checked_iff (c : Codec) (ok : Faithful c) (names : Bool) (a b : Observation)
    (n : Nat) : recheck names a b n = true ↔
      Typed a ∧ Typed b ∧ prove c names (some a) (some b) = some n := by
  simp [recheck_iff,prove_iff c ok]

theorem no_forged_bag {names : Bool} {a b : Observation} {n : Nat} {r : Row}
    (different : a.rows.count r ≠ b.rows.count r) : recheck names a b n = false := by
  apply Bool.eq_false_iff.mpr
  intro h
  exact different ((recheck_iff .. |>.mp h).2.2.1.2.2.2.count_eq r)

#print axioms valid_iff
#print axioms recheck_iff
#print axioms checked_iff
#print axioms no_forged_bag

/-- Equal typed observations always pass the projected comparison,
    even when formatted keys collide. Only the converse needs Faithful. -/
theorem recheck_implies_prove (c : Codec) (names : Bool) (a b : Observation)
    (n : Nat) (h : recheck names a b n = true) :
    prove c names (some a) (some b) = some n := by
  obtain ⟨_,_,⟨types,name,width,perm⟩,len,_⟩ := (recheck_iff ..).mp h
  have bag : sameBag c a b = true := by
    simp [sameBag,width,mapEq_iff,perm.map (key c)]
  have final : finalized = output := funext finalized_eq
  have accept : accepts c names a b = true := by
    cases names <;> simp_all [accepts,kinds_perm a b width perm]
  simp [prove,accept,len]

/-- Each multiplicity fits any bound that holds for the input length. -/
theorem count_bound (xs : List Text) (k : Text) {limit : Nat} (h : xs.length ≤ limit) :
    lookup xs k 0 ≤ limit := by
  rw [lookup_count,Nat.zero_add]
  exact Nat.le_trans (List.count_le_length) h

#print axioms recheck_implies_prove
#print axioms count_bound

/-- Negative control. A broken formatter collapses unequal strings even
    though the inferred types and run-time type sets still agree. -/
def broken : Codec := ⟨fun _ => [],fun _ => []⟩
def singleton (s : String) : Observation := ⟨[.str],["x"],[[.str s]]⟩

theorem collision_refused :
    prove broken true (some (singleton "a")) (some (singleton "b")) = some 1 ∧
    recheck true (singleton "a") (singleton "b") 1 = false := by
  decide

#print axioms collision_refused

#guard !valid ⟨[.int],["n"],[[.int (2^63)]]⟩
#guard !valid ⟨[.int],["n"],[[.bool true]]⟩
#guard !valid ⟨[.str],["x"],[[]]⟩
#guard !recheck true (singleton "a") (singleton "a") 2
#guard !recheck true ⟨[.bool],["a"],[]⟩ ⟨[.int],["a"],[]⟩ 0
#guard !recheck true ⟨[.null],["a"],[[.null]]⟩ ⟨[.int],["b"],[[.null]]⟩ 1
#guard recheck false ⟨[.null],["a"],[[.null]]⟩ ⟨[.int],["b"],[[.null]]⟩ 1
end ClosedKeys
