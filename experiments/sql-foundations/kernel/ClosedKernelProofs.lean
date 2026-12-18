import ClosedKernel
import ClosedLower

/-!
# Sanity theorems about the generated closed-route kernel

`ClosedKernel` and `ClosedLower` are generated with `--kernel` from
`crates/kumosql-prover/src/closed_kernel.rs` and `closed_lower.rs`: the
production closed-query decision and its lowering from the parsed AST. The theorems below are about those generated
definitions, not about a model. They are not a specification of BigQuery: they
check properties the Rust must have for its decision to mean anything.

Every theorem named in `experiments/proof-coverage/kernel_mutations.json` has a
source mutation of the Rust that, once regenerated, makes it fail to check.
-/

namespace ClosedKernelProofs

open ClosedKernel

/-! ## Type unification -/

/-- `unify` does not depend on the order of its arguments. -/
theorem unify_comm (a b : CType) : unify a b = unify b a := by
  cases a <;> cases b <;> rfl

/-- Every type unifies with itself. -/
theorem unify_self (t : CType) : unify t t = some t := by
  cases t <;> rfl

/-- Column merging for UNION ALL: both sides have the same arity, the output
keeps the left names, and each output type is the unification of the two
input types at its position. -/
theorem merge_columns_spec : ∀ (l r cs : List CColumn), merge_columns l r = some cs →
    l.length = r.length ∧ cs.map (·.name) = l.map (·.name) ∧
    ∀ (i : Nat) (a b c : CColumn), l[i]? = some a → r[i]? = some b → cs[i]? = some c →
      unify a.ty b.ty = some c.ty
  | [], [], cs, h => by
    simp only [merge_columns, Option.some.injEq] at h
    subst h
    simp
  | [], _ :: _, _, h => by simp [merge_columns] at h
  | _ :: _, [], _, h => by simp [merge_columns] at h
  | a :: ls, b :: rs, cs, h => by
    simp only [merge_columns] at h
    cases hu : unify a.ty b.ty with
    | none => simp [hu] at h
    | some ty =>
      cases hm : merge_columns ls rs with
      | none => simp [hu, hm] at h
      | some tail =>
        simp only [hu, hm, Rust.collect_eq, Rust.chain_eq, Rust.into_iter_eq, Rust.clone_eq,
          List.singleton_append, Option.some.injEq] at h
        subst h
        obtain ⟨hl, hn, hi⟩ := merge_columns_spec ls rs tail hm
        refine ⟨by simp [hl], by simp [hn], ?_⟩
        intro i a' b' c' ha hb hc
        cases i with
        | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at ha hb hc
          subst ha hb hc
          exact hu
        | succ i =>
          simp only [List.getElem?_cons_succ] at ha hb hc
          exact hi i a' b' c' ha hb hc

/-- UNION ALL inference: both branches type, they have the same arity, the
result keeps the left names and unifies the column types position by position. -/
theorem union_columns (l r : CQuery) (cs : List CColumn)
    (h : infer_query (.UnionAll l r) = some cs) :
    ∃ lc rc, infer_query l = some lc ∧ infer_query r = some rc ∧
      lc.length = rc.length ∧ cs.map (·.name) = lc.map (·.name) ∧
      ∀ (i : Nat) (a b c : CColumn), lc[i]? = some a → rc[i]? = some b → cs[i]? = some c →
        unify a.ty b.ty = some c.ty := by
  simp only [infer_query] at h
  cases hl : infer_query l with
  | none => simp [hl] at h
  | some lc =>
    cases hr : infer_query r with
    | none => simp [hl, hr] at h
    | some rc =>
      simp only [hl, hr] at h
      exact ⟨lc, rc, rfl, rfl, merge_columns_spec lc rc cs h⟩

/-! ## Bag comparison -/

/-- The derived `Ord` of `CValue` is a total order. -/
theorem lawful_cvalue : Rust.LawfulCmp CValue where
  eq_of a b e := by
    change CValue.rcmp a b = .eq at e
    cases a <;> cases b <;> simp only [CValue.rcmp, CValue.rank] at e <;>
      first
      | rfl
      | exact absurd e (by decide)
      | rw [Rust.lawful_bool.eq_of _ _ e]
      | rw [Rust.lawful_int64.eq_of _ _ e]
      | rw [Rust.lawful_string.eq_of _ _ e]
  swap a b := by
    change CValue.rcmp b a = (CValue.rcmp a b).swap
    cases a <;> cases b <;> simp only [CValue.rcmp, CValue.rank] <;>
      first
      | decide
      | exact Rust.lawful_bool.swap _ _
      | exact Rust.lawful_int64.swap _ _
      | exact Rust.lawful_string.swap _ _
  trans a b c := by
    change CValue.rcmp a b ≠ .gt → CValue.rcmp b c ≠ .gt → CValue.rcmp a c ≠ .gt
    cases a <;> cases b <;> cases c <;> simp only [CValue.rcmp, CValue.rank] <;>
      first
      | exact Rust.lawful_bool.trans _ _ _
      | exact Rust.lawful_int64.trans _ _ _
      | exact Rust.lawful_string.trans _ _ _
      | (intro _ _; decide)
      | (intro h1 _; exact absurd (by decide) h1)
      | (intro _ h2; exact absurd (by decide) h2)

/-- Rows that `same_bag` accepts are permutations of each other: the same rows,
each the same number of times. -/
theorem same_bag_perm (a b : List (List CValue)) (h : same_bag a b = true) : a.Perm b := by
  simp only [same_bag, sorted_rows, Rust.to_vec_eq, beq_iff_eq] at h
  have p := Rust.sort_perm a
  rw [h] at p
  exact p.symm.trans (Rust.sort_perm b)

/-- `same_bag` ignores row order: it accepts every permutation. -/
theorem same_bag_of_perm (a b : List (List CValue)) (p : a.Perm b) : same_bag a b = true := by
  simp only [same_bag, sorted_rows, Rust.to_vec_eq, beq_iff_eq]
  exact Rust.sort_eq_of_perm (Rust.lawful_list lawful_cvalue) p

/-! ## Evaluation -/

/-- A comparison with NULL on either side is NULL, for every operator. -/
theorem compare_null (op : CBinOp) (v : CValue) :
    compare_values op .Null v = some .Null ∧ compare_values op v .Null = some .Null := by
  cases v <;> simp [compare_values]

/-- `<` on integers is the signed order of their values. -/
theorem compare_lt_int (x y : Int64) :
    compare_values .Lt (.Int x) (.Int y) = some (.Bool (decide (x.toInt < y.toInt))) := by
  show some (CValue.Bool (compare x.toInt y.toInt == .lt)) = _
  cases h : compare x.toInt y.toInt <;>
    simp_all [Int.compare_eq_lt, Int.compare_eq_gt] <;> omega

/-- FALSE decides AND on either side when the other side is a truth value
(TRUE, FALSE or NULL): Kleene's three-valued AND. -/
theorem and_false (v : CValue) (hv : truth v ≠ none) :
    binary .And (.Bool false) v = some (.Bool false) ∧
      binary .And v (.Bool false) = some (.Bool false) := by
  cases v with
  | Bool b => cases b <;> simp [binary, truth]
  | _ => simp_all [binary, truth]

/-! ## The decision -/

/-- A query that types and evaluates is equivalent to itself, with its own row count. -/
theorem decide_refl (q : CQuery) (cn : Bool) (cs : List CColumn) (rel : Relation)
    (hi : infer_query q = some cs) (he : eval_query q = some rel) :
    ClosedKernel.decide q q cn = some rel.rows.length := by
  simp [ClosedKernel.decide, hi, he, same_bag]

/-- What a success of `decide` establishes: both queries type with the same
finalized column types, both evaluate, the names agree when asked, and the rows
are a permutation of each other; the count is the left row count. -/
theorem decide_sound (l r : CQuery) (cn : Bool) (n : Nat)
    (h : ClosedKernel.decide l r cn = some n) :
    ∃ lc rc a b, infer_query l = some lc ∧ infer_query r = some rc ∧
      lc.map (fun c => finalized c.ty) = rc.map (fun c => finalized c.ty) ∧
      eval_query l = some a ∧ eval_query r = some b ∧
      (cn = true → a.names = b.names) ∧ a.rows.Perm b.rows ∧ n = a.rows.length := by
  simp only [ClosedKernel.decide] at h
  cases hl : infer_query l with
  | none => simp [hl] at h
  | some lc =>
    cases hr : infer_query r with
    | none => simp [hl, hr] at h
    | some rc =>
      simp only [hl, hr, Rust.collect_eq, Rust.map_list, Rust.iter_eq] at h
      by_cases ht : lc.map (fun c => finalized c.ty) = rc.map (fun c => finalized c.ty)
      · simp only [ht, bne_self_eq_false, Bool.false_eq_true, if_false] at h
        cases ha : eval_query l with
        | none => simp [ha] at h
        | some a =>
          cases hb : eval_query r with
          | none => simp [ha, hb] at h
          | some b =>
            simp only [ha, hb] at h
            by_cases hn : (cn && a.names != b.names) = true
            · simp [hn] at h
            · by_cases hs : same_bag a.rows b.rows = true
              · simp only [hn, hs, Bool.false_eq_true, if_false, Bool.not_true, Rust.len_list,
                  Option.some.injEq] at h
                refine ⟨lc, rc, a, b, rfl, rfl, ht, rfl, rfl, ?_, same_bag_perm _ _ hs, h.symm⟩
                intro hc
                simpa [hc] using hn
              · simp [hn, hs] at h
      · simp [ht] at h

/-! ## Lowering from the parsed AST -/

open ClosedLower.KumosqlSql.Ast in
/-- Only UNION ALL, without BY NAME or CORRESPONDING, lowers to a set operation.
UNION DISTINCT, INTERSECT and EXCEPT are refused, not approximated. -/
theorem lower_set_union (op : SetOperator) (q : SetQuantifier) (m c : Option Rust.Opaque)
    (l r : SetExpr) (k : CQuery) (h : ClosedLower.lower_set (.SetOperation op q m c l r) = some k) :
    op = .Union ∧ q = .All ∧ m = none ∧ c = none := by
  cases op <;> cases q <;> cases m <;> cases c <;> simp [ClosedLower.lower_set] at h ⊢

open ClosedLower.KumosqlSql.Ast in
/-- A query with WITH, ORDER BY, LIMIT or pipe operators is not lowered. -/
theorem lower_query_plain (w : Option Rust.Opaque) (body : SetExpr) (o : List Rust.Opaque)
    (lim : Option Rust.Opaque) (p : List Rust.Opaque) (k : CQuery)
    (h : ClosedLower.lower_query (.mk w body o lim p) = some k) :
    w = none ∧ o = [] ∧ lim = none ∧ p = [] ∧ ClosedLower.lower_set body = some k := by
  simp only [ClosedLower.lower_query] at h
  cases w <;> cases o <;> cases lim <;> cases p <;> simp_all [Rust.is_some]

/-- The decision on parsed queries is the kernel decision on their lowerings. -/
theorem decide_queries_lowered (l r : ClosedLower.KumosqlSql.Ast.Query) (cn : Bool) (n : Nat)
    (h : ClosedLower.decide_queries l r cn = some n) :
    ∃ lk rk, ClosedLower.lower_query l = some lk ∧ ClosedLower.lower_query r = some rk ∧
      ClosedKernel.decide lk rk cn = some n := by
  simp only [ClosedLower.decide_queries] at h
  cases hl : ClosedLower.lower_query l with
  | none => simp [hl] at h
  | some lk =>
    cases hr : ClosedLower.lower_query r with
    | none => simp [hl, hr] at h
    | some rk =>
      simp only [hl, hr] at h
      exact ⟨lk, rk, rfl, rfl, h⟩

end ClosedKernelProofs

#print axioms ClosedKernelProofs.unify_comm
#print axioms ClosedKernelProofs.unify_self
#print axioms ClosedKernelProofs.merge_columns_spec
#print axioms ClosedKernelProofs.union_columns
#print axioms ClosedKernelProofs.lawful_cvalue
#print axioms ClosedKernelProofs.same_bag_perm
#print axioms ClosedKernelProofs.same_bag_of_perm
#print axioms ClosedKernelProofs.compare_null
#print axioms ClosedKernelProofs.compare_lt_int
#print axioms ClosedKernelProofs.and_false
#print axioms ClosedKernelProofs.decide_refl
#print axioms ClosedKernelProofs.decide_sound
#print axioms ClosedKernelProofs.lower_set_union
#print axioms ClosedKernelProofs.lower_query_plain
#print axioms ClosedKernelProofs.decide_queries_lowered
