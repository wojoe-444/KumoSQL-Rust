/- Set operations, grouping and the UNION ALL aggregate pull-up of
   canonical.rs and canonical/union_rules.rs (docs/prover-rule-audit.md,
   section 2.4): R-REL-11 (group_by_and_distinct without a declared key),
   R-REL-13 (norm_set_expr and canonical_set_op) and R-REL-16
   (pull_up_union_aggregates).

   A bag is the number of copies of each row (`α → Nat`), so UNION ALL adds
   counts, INTERSECT ALL takes their minimum and a DISTINCT operation keeps
   one copy of each row present. Rows are compared by identity: grouping and
   DISTINCT use the same equality in BigQuery, and a coarser one (a collation)
   is the separate premise recorded for keys (U-03, U-05). Each rewrite is
   stated under the conditions Rust checks, with a negative control per
   dropped condition. -/
namespace SetRules

/-! ## Bags and the n-ary set operations -/

abbrev Bag (α : Type) := α → Nat

def total : List Nat → Nat
  | [] => 0
  | n :: ns => n + total ns

/-- One copy of a row that is present. -/
def ind (n : Nat) : Nat := if 0 < n then 1 else 0

/-- The minimum of a nonempty list (`none` for the empty list). -/
def meet : List Nat → Option Nat
  | [] => none
  | n :: ns => some (match meet ns with | none => n | some m => min n m)

variable {α β ρ κ K P M : Type}

def at_ (bs : List (Bag α)) (x : α) : List Nat := bs.map (· x)

/-- `b₁ UNION ALL b₂ UNION ALL ...` -/
def unionAll (bs : List (Bag α)) : Bag α := fun x => total (at_ bs x)

/-- `b₁ UNION DISTINCT b₂ UNION DISTINCT ...` -/
def unionD (bs : List (Bag α)) : Bag α := fun x => ind (total (at_ bs x))

/-- `b₁ INTERSECT ALL b₂ INTERSECT ALL ...` -/
def interAll (bs : List (Bag α)) : Bag α := fun x => (meet (at_ bs x)).getD 0

/-- `b₁ INTERSECT DISTINCT b₂ INTERSECT DISTINCT ...` -/
def interD (bs : List (Bag α)) : Bag α := fun x => ind ((meet (at_ bs x)).getD 0)

def exceptD (a b : Bag α) : Bag α := fun x => if b x = 0 then ind (a x) else 0

theorem total_append (xs ys : List Nat) : total (xs ++ ys) = total xs + total ys := by
  induction xs with
  | nil => simp [total]
  | cons x xs ih => simp only [List.cons_append, total, ih]; omega

theorem total_perm {xs ys : List Nat} (h : xs.Perm ys) : total xs = total ys := by
  induction h with
  | nil => rfl
  | cons x _ ih => simp only [total, ih]
  | swap x y l => simp only [total]; omega
  | trans _ _ ih₁ ih₂ => exact ih₁.trans ih₂

theorem meet_cons (n : Nat) (ns : List Nat) :
    meet (n :: ns) = some ((meet ns).elim n (min n)) := by
  simp only [meet]; cases meet ns <;> rfl

theorem meet_perm {xs ys : List Nat} (h : xs.Perm ys) : meet xs = meet ys := by
  induction h with
  | nil => rfl
  | cons x _ ih => simp only [meet, ih]
  | swap x y l =>
    simp only [meet]
    cases meet l <;> simp only [Option.some.injEq] <;> omega
  | trans _ _ ih₁ ih₂ => exact ih₁.trans ih₂

/-- The minimum of a nonempty list is a member and a lower bound. -/
theorem meet_spec : ∀ (l : List Nat), l ≠ [] →
    (meet l).getD 0 ∈ l ∧ ∀ n ∈ l, (meet l).getD 0 ≤ n
  | [], h => absurd rfl h
  | [x], _ => by simp [meet]
  | x :: y :: ys, _ => by
    obtain ⟨mem, low⟩ := meet_spec (y :: ys) (List.cons_ne_nil _ _)
    rw [meet_cons]
    cases h : meet (y :: ys) with
    | none => simp [meet] at h
    | some m =>
      simp only [h, Option.getD_some] at mem low
      simp only [Option.elim, Option.getD_some]
      refine ⟨?_, ?_⟩
      · rcases Nat.le_total x m with c | c
        · rw [Nat.min_eq_left c]; exact List.mem_cons_self ..
        · rw [Nat.min_eq_right c]; exact List.mem_cons_of_mem _ mem
      · intro n hn
        rcases List.mem_cons.mp hn with rfl | hn
        · exact Nat.min_le_left _ _
        · exact Nat.le_trans (Nat.min_le_right _ _) (low n hn)

theorem meet_eq {l : List Nat} {v : Nat} (h : l ≠ []) (mem : v ∈ l) (low : ∀ n ∈ l, v ≤ n) :
    (meet l).getD 0 = v := by
  obtain ⟨m, lm⟩ := meet_spec l h
  exact Nat.le_antisymm (lm v mem) (low _ m)

theorem meet_pos (xs : List Nat) :
    0 < (meet xs).getD 0 ↔ xs ≠ [] ∧ ∀ n ∈ xs, 0 < n := by
  by_cases h : xs = []
  · subst h; simp [meet]
  · obtain ⟨m, low⟩ := meet_spec xs h
    constructor
    · intro p; exact ⟨h, fun n hn => Nat.lt_of_lt_of_le p (low n hn)⟩
    · intro ⟨_, all⟩; exact all _ m

/-! ## List lemmas behind the bag operations -/

theorem ind_congr {m n : Nat} (h : 0 < m ↔ 0 < n) : ind m = ind n := by
  unfold ind
  by_cases p : 0 < m
  · rw [if_pos p, if_pos (h.mp p)]
  · rw [if_neg p, if_neg (fun q => p (h.mpr q))]

theorem ind_pos (n : Nat) : 0 < ind n ↔ 0 < n := by
  unfold ind; by_cases p : 0 < n <;> simp [p]

theorem total_mid (a c : List Nat) (n : Nat) : total (a ++ n :: c) = total a + n + total c := by
  simp only [total_append, total]; try omega

theorem total_app3 (a b c : List Nat) : total (a ++ b ++ c) = total a + total b + total c := by
  rw [total_append, total_append, Nat.add_assoc]

theorem mem_le_total {y : Nat} : ∀ {l : List Nat}, y ∈ l → y ≤ total l
  | _ :: _, .head _ => by simp only [total]; omega
  | _ :: _, .tail _ h => by have := mem_le_total h; simp only [total]; omega

theorem meet_flatten (a b c : List Nat) (hb : b ≠ []) :
    (meet (a ++ (meet b).getD 0 :: c)).getD 0 = (meet (a ++ b ++ c)).getD 0 := by
  obtain ⟨mb, lb⟩ := meet_spec b hb
  obtain ⟨ml, ll⟩ := meet_spec (a ++ (meet b).getD 0 :: c) (by simp)
  refine (meet_eq (by simp [hb]) ?_ ?_).symm
  · simp only [List.mem_append, List.mem_cons] at ml ⊢
    rcases ml with h | h | h
    · exact Or.inl (Or.inl h)
    · rw [h]; exact Or.inl (Or.inr mb)
    · exact Or.inr h
  · intro n hn
    simp only [List.mem_append] at hn
    rcases hn with (h | h) | h
    · exact ll n (by simp [h])
    · exact Nat.le_trans (ll _ (by simp)) (lb n h)
    · exact ll n (by simp [h])

theorem meet_ind_flatten (a b c : List Nat) (hb : b ≠ []) :
    ind ((meet (a ++ ind ((meet b).getD 0) :: c)).getD 0) = ind ((meet (a ++ b ++ c)).getD 0) := by
  apply ind_congr
  rw [meet_pos, meet_pos]
  have hm := meet_pos b
  simp only [ne_eq, List.append_eq_nil_iff, reduceCtorEq, and_false, not_false_eq_true,
    true_and, hb, false_and, List.mem_append, List.mem_cons]
  constructor
  · intro all n hn
    rcases hn with (h | h) | h
    · exact all n (Or.inl h)
    · exact (hm.mp ((ind_pos _).mp (all _ (Or.inr (Or.inl rfl))))).2 n h
    · exact all n (Or.inr (Or.inr h))
  · intro all n hn
    rcases hn with h | rfl | h
    · exact all n (Or.inl (Or.inl h))
    · exact (ind_pos _).mpr (hm.mpr ⟨hb, fun m h => all m (Or.inl (Or.inr h))⟩)
    · exact all n (Or.inr h)

/-! ## R-REL-13: flattening, sorting and deduplicating set operations -/

theorem at_mid (xs zs : List (Bag α)) (b : Bag α) (x : α) :
    at_ (xs ++ b :: zs) x = at_ xs x ++ b x :: at_ zs x := by simp [at_]

theorem at_app3 (xs ys zs : List (Bag α)) (x : α) :
    at_ (xs ++ ys ++ zs) x = at_ xs x ++ at_ ys x ++ at_ zs x := by simp [at_]

/-- Sorting branches (commutativity) keeps every n-ary operation. -/
theorem sort_unionAll {bs cs : List (Bag α)} (h : bs.Perm cs) : unionAll bs = unionAll cs :=
  funext fun x => by simp only [unionAll, at_]; exact total_perm (h.map _)

theorem sort_unionD {bs cs : List (Bag α)} (h : bs.Perm cs) : unionD bs = unionD cs :=
  funext fun x => by simp only [unionD, at_]; rw [total_perm (h.map _)]

theorem sort_interAll {bs cs : List (Bag α)} (h : bs.Perm cs) : interAll bs = interAll cs :=
  funext fun x => by simp only [interAll, at_]; rw [meet_perm (h.map _)]

theorem sort_interD {bs cs : List (Bag α)} (h : bs.Perm cs) : interD bs = interD cs :=
  funext fun x => by simp only [interD, at_]; rw [meet_perm (h.map _)]

/-- UNION ALL inside UNION ALL flattens. -/
theorem flatten_unionAll (xs ys zs : List (Bag α)) :
    unionAll (xs ++ unionAll ys :: zs) = unionAll (xs ++ ys ++ zs) := funext fun x => by
  simp only [unionAll, at_mid, at_app3, total_mid, total_app3]

/-- A UNION DISTINCT flattens a nested UNION of either quantifier. -/
theorem flatten_unionD (xs ys zs : List (Bag α)) (nested : Bag α)
    (h : nested = unionAll ys ∨ nested = unionD ys) :
    unionD (xs ++ nested :: zs) = unionD (xs ++ ys ++ zs) := funext fun x => by
  simp only [unionD, at_mid, at_app3, total_mid, total_app3]
  apply ind_congr
  have : 0 < nested x ↔ 0 < total (at_ ys x) := by
    rcases h with rfl | rfl
    · exact Iff.rfl
    · exact ind_pos _
  omega

/-- INTERSECT ALL inside INTERSECT ALL flattens over one row type. Rust does
    not apply it: see coerced_intersect_all_counterexample. -/
theorem flatten_interAll (xs ys zs : List (Bag α)) (hy : ys ≠ []) :
    interAll (xs ++ interAll ys :: zs) = interAll (xs ++ ys ++ zs) := funext fun x => by
  simp only [interAll, at_mid, at_app3]
  exact meet_flatten _ _ _ (by simpa [at_] using hy)

/-- INTERSECT DISTINCT inside INTERSECT DISTINCT flattens over one row type.
    Rust does not apply it: see coerced_intersect_counterexample. -/
theorem flatten_interD (xs ys zs : List (Bag α)) (hy : ys ≠ []) :
    interD (xs ++ interD ys :: zs) = interD (xs ++ ys ++ zs) := funext fun x => by
  simp only [interD, at_mid, at_app3]
  exact meet_ind_flatten _ _ _ (by simpa [at_] using hy)

/-- Idempotence: a DISTINCT operation keeps its value when a repeated
    branch is removed (Rust compares branches up to alias renaming). -/
theorem dedup_unionD (xs ys : List (Bag α)) (b : Bag α) (mem : b ∈ xs ++ ys) :
    unionD (xs ++ b :: ys) = unionD (xs ++ ys) := funext fun x => by
  have e : at_ (xs ++ ys) x = at_ xs x ++ at_ ys x := by simp [at_]
  have le : b x ≤ total (at_ xs x) + total (at_ ys x) := by
    have := mem_le_total (List.mem_map.mpr ⟨b, mem, rfl⟩ : b x ∈ (xs ++ ys).map (· x))
    rw [← total_append, ← e]; exact this
  simp only [unionD, at_mid, total_mid]
  rw [e, total_append]
  apply ind_congr
  omega

theorem dedup_interD (xs ys : List (Bag α)) (b : Bag α) (mem : b ∈ xs ++ ys) :
    interD (xs ++ b :: ys) = interD (xs ++ ys) := funext fun x => by
  have e : at_ (xs ++ ys) x = at_ xs x ++ at_ ys x := by simp [at_]
  have m : b x ∈ at_ xs x ++ at_ ys x := by
    rw [← e]; exact List.mem_map.mpr ⟨b, mem, rfl⟩
  simp only [interD, at_mid]
  rw [e]
  apply ind_congr
  rw [meet_pos, meet_pos]
  have same : ∀ n, n ∈ at_ xs x ++ b x :: at_ ys x ↔ n ∈ at_ xs x ++ at_ ys x := by
    intro n; simp only [List.mem_append, List.mem_cons]
    constructor
    · rintro (h | rfl | h)
      · exact Or.inl h
      · exact List.mem_append.mp m
      · exact Or.inr h
    · rintro (h | h)
      · exact Or.inl h
      · exact Or.inr (Or.inr h)
  have ne : at_ xs x ++ at_ ys x ≠ [] := fun z => by rw [z] at m; cases m
  constructor
  · rintro ⟨_, all⟩; exact ⟨ne, fun n hn => all n ((same n).mpr hn)⟩
  · rintro ⟨_, all⟩; exact ⟨by simp, fun n hn => all n ((same n).mp hn)⟩

/-- One distinct branch left: `b UNION DISTINCT b` is `SELECT DISTINCT b`. -/
theorem single_unionD (b : Bag α) : unionD [b] = fun x => ind (b x) :=
  funext fun x => by simp [unionD, at_, total]

/-- What a caller sees of a set operation: the first branch's column names. -/
def named (bs : List (List String × Bag α)) : Option (List String) := bs.head?.map (·.1)

/-- Rust sorts only when every branch names its columns alike. -/
theorem sort_names {bs cs : List (List String × Bag α)} (h : bs.Perm cs)
    (same : ∀ b ∈ bs, ∀ c ∈ bs, b.1 = c.1) : named bs = named cs := by
  cases bs with
  | nil =>
    cases cs with
    | nil => rfl
    | cons _ _ => exact absurd h.length_eq (by simp)
  | cons b bs =>
    cases cs with
    | nil => exact absurd h.length_eq (by simp)
    | cons c cs =>
      simp only [named, List.head?_cons, Option.map]
      rw [same b (List.mem_cons_self ..) c (h.mem_iff.mpr (List.mem_cons_self ..))]

/-! Negative controls for R-REL-13. -/

private def one : Bag Nat := fun _ => 1
private def two : Bag Nat := fun _ => 2
private def zero : Bag Nat := fun _ => 0

/-- UNION ALL is not idempotent, so its branches are never deduplicated. -/
theorem unionAll_dup_counterexample : unionAll [one, one] 0 ≠ unionAll [one] 0 := by decide

/-- A UNION DISTINCT inside a UNION ALL does not flatten. -/
theorem mixed_union_counterexample :
    unionAll [unionD [one, one], one] 0 ≠ unionAll [one, one, one] 0 := by decide

/-- An INTERSECT DISTINCT inside an INTERSECT ALL does not flatten. -/
theorem mixed_intersect_counterexample :
    interAll [interD [two, two], two] 0 ≠ interAll [two, two, two] 0 := by decide

/-- EXCEPT is neither commutative nor flattened. -/
theorem except_counterexample : exceptD one zero 0 ≠ exceptD zero one 0 := by decide

/-- Sorting branches whose names differ would change the output names. -/
theorem names_counterexample :
    named [(["a"], one), (["b"], one)] ≠ named [(["b"], one), (["a"], one)] := by decide

/-! The bags above share one row type. In BigQuery a nested set operation
    compares its rows in the supertype of its own branches, and only its result
    is coerced to the enclosing operation's supertype. That coercion need not be
    injective: INT64 2^53 + 1 and 2^53 differ, and both become the FLOAT64 2^53.
    `push c dom b` coerces a bag supported on `dom` along `c`. Flattening a
    UNION survives the coercion (it only adds or deduplicates rows), and so does
    swapping the two operands of one INTERSECT, whose supertype is symmetric.
    Regrouping an INTERSECT does not, so Rust keeps a nested INTERSECT as
    written (regression test an_intersect_is_not_regrouped_across_branch_types). -/

def push (c : Nat → Nat) (dom : List Nat) (b : Bag Nat) : Bag Nat :=
  fun y => total ((dom.filter (fun x => c x == y)).map b)

/-- 2^53 + 1 as an INT64, coded 1. -/
private def above : Bag Nat := fun x => if x = 1 then 1 else 0
/-- 2^53 as an INT64 or a FLOAT64, coded 0. -/
private def exact : Bag Nat := fun x => if x = 0 then 1 else 0
/-- The coercion to FLOAT64 rounds both codes to 2^53. -/
private def toFloat : Nat → Nat := fun _ => 0

/-- `f INTERSECT DISTINCT (a INTERSECT DISTINCT k)` returns no row where
    `(f INTERSECT DISTINCT a) INTERSECT DISTINCT k` returns 2^53. -/
theorem coerced_intersect_counterexample :
    interD [exact, push toFloat [0, 1] (interD [above, exact])] 0 ≠
      interD [exact, push toFloat [0, 1] above, push toFloat [0, 1] exact] 0 := by decide

/-- The same for INTERSECT ALL. -/
theorem coerced_intersect_all_counterexample :
    interAll [exact, push toFloat [0, 1] (interAll [above, exact])] 0 ≠
      interAll [exact, push toFloat [0, 1] above, push toFloat [0, 1] exact] 0 := by decide

theorem total_map_add (l : List Nat) (f g : Nat → Nat) :
    total (l.map fun x => f x + g x) = total (l.map f) + total (l.map g) := by
  induction l with
  | nil => rfl
  | cons x xs ih => simp only [List.map, total, ih]; omega

/-- The coercion distributes over UNION ALL, whatever it merges, so a nested
    UNION still flattens across branch types. -/
theorem push_unionAll (c : Nat → Nat) (dom : List Nat) (a b : Bag Nat) :
    push c dom (unionAll [a, b]) = unionAll [push c dom a, push c dom b] := funext fun y => by
  simp only [push, unionAll, at_, List.map, total, Nat.add_zero]
  exact total_map_add _ _ _

/-- What Rust still does with a nested INTERSECT: it sorts the operands of
    each INTERSECT, the nested one under its coercion, and never regroups. -/
theorem coerced_intersect_sorted (c : Nat → Nat) (dom : List Nat) (x a b : Bag Nat) :
    interD [x, push c dom (interD [a, b])] = interD [push c dom (interD [b, a]), x] ∧
      interAll [x, push c dom (interAll [a, b])] =
        interAll [push c dom (interAll [b, a]), x] := by
  rw [sort_interD (List.Perm.swap b a []), sort_interAll (List.Perm.swap b a [])]
  exact ⟨sort_interD (List.Perm.swap _ _ []), sort_interAll (List.Perm.swap _ _ [])⟩

/-! ## R-REL-11: GROUP BY and DISTINCT without declared keys -/

/-- SELECT DISTINCT keeps the first copy of each row. -/
def distinctL [DecidableEq β] : List β → List β
  | [] => []
  | x :: xs => if x ∈ xs then x :: (distinctL xs).erase x else x :: distinctL xs

theorem distinctL_nodup [DecidableEq β] : ∀ {l : List β}, l.Nodup → distinctL l = l
  | [], _ => rfl
  | x :: xs, h => by
    rw [List.nodup_cons] at h
    simp only [distinctL, if_neg h.1, distinctL_nodup h.2]

theorem count_nodup [DecidableEq β] (a : β) : ∀ {l : List β}, l.Nodup →
    l.count a = if a ∈ l then 1 else 0
  | [], _ => by simp
  | x :: xs, h => by
    rw [List.nodup_cons] at h
    rw [List.count_cons, count_nodup a h.2]
    by_cases e : x = a
    · subst e; simp [h.1]
    · have : (x == a) = false := by simp [e]
      simp only [this, List.mem_cons]
      by_cases m : a ∈ xs <;> simp [m, Ne.symm e]

/-- Two duplicate-free lists with the same rows are the same bag. -/
theorem perm_of_nodup [DecidableEq β] {l₁ l₂ : List β} (n₁ : l₁.Nodup) (n₂ : l₂.Nodup)
    (same : ∀ x, x ∈ l₁ ↔ x ∈ l₂) : l₁.Perm l₂ := by
  rw [List.perm_iff_count]
  intro a
  rw [count_nodup a n₁, count_nodup a n₂]
  by_cases h : a ∈ l₁
  · rw [if_pos h, if_pos ((same a).mp h)]
  · rw [if_neg h, if_neg (fun h' => h ((same a).mpr h'))]

/-- GROUP BY keys with no aggregate, HAVING or QUALIFY, projecting exactly
    the keys (each projected item is a key, `within`, and each key is
    projected, `covers`): one row per group is one row per distinct
    projection. `gs` lists each key value present once. -/
theorem group_is_distinct [DecidableEq K] [DecidableEq P] {rows : List ρ} {key : ρ → K}
    {proj : ρ → P} {g : K → P} {h : P → K} {gs ds : List P} {ks : List K}
    (groups : ks.Nodup ∧ ∀ k, k ∈ ks ↔ ∃ r ∈ rows, key r = k)
    (within : ∀ r, proj r = g (key r)) (covers : ∀ k, h (g k) = k)
    (out : gs = ks.map g) (dist : ds.Nodup ∧ ∀ y, y ∈ ds ↔ ∃ r ∈ rows, proj r = y) :
    gs.Perm ds := by
  subst out
  apply perm_of_nodup _ dist.1
  · intro y
    rw [dist.2 y, List.mem_map]
    constructor
    · rintro ⟨k, hk, rfl⟩
      obtain ⟨r, hr, rfl⟩ := (groups.2 k).mp hk
      exact ⟨r, hr, within r⟩
    · rintro ⟨r, hr, rfl⟩
      exact ⟨key r, (groups.2 _).mpr ⟨r, hr, rfl⟩, (within r).symm⟩
  · rw [List.nodup_iff_pairwise_ne, List.pairwise_map]
    exact (List.nodup_iff_pairwise_ne.mp groups.1).imp fun ne e => ne (by
      have := congrArg h e; rwa [covers, covers] at this)

/-- DISTINCT over a grouped select whose projection holds every GROUP BY
    key: the groups are distinct, so DISTINCT changes nothing, whatever
    aggregates are projected beside the keys. -/
theorem distinct_over_groups [DecidableEq P] {ks : List K} {out : K → P} {h : P → K}
    (nodup : ks.Nodup) (covers : ∀ k, h (out k) = k) :
    distinctL (ks.map out) = ks.map out := by
  apply distinctL_nodup
  rw [List.nodup_iff_pairwise_ne, List.pairwise_map]
  exact (List.nodup_iff_pairwise_ne.mp nodup).imp fun ne e => ne (by
    have := congrArg h e; rwa [covers, covers] at this)

/-- A select with only aggregates and no GROUP BY returns at most one row. -/
theorem one_row_distinct [DecidableEq P] (l : List P) (one : l.length ≤ 1) : distinctL l = l := by
  match l, one with
  | [], _ => rfl
  | [_], _ => rfl

/-- Negative control: projecting a strict subset of the keys
    (`GROUP BY k, v` reading only `k`) repeats a row that DISTINCT removes. -/
theorem uncovered_counterexample :
    [(1, 1), (1, 2)].map Prod.fst ≠ distinctL ([(1, 1), (1, 2)].map Prod.fst) := by decide

/-- Negative control: with GROUP BY, two groups can share their aggregate
    values, so DISTINCT over aggregates alone is not redundant. -/
theorem grouped_aggregate_counterexample : distinctL [1, 1] ≠ [1, 1] := by decide

/-- DISTINCT under a grouping equality `eq`: keep the first row of each class. -/
def distinctBy {α : Type} (eq : α → α → Bool) : List α → List α → List α
  | _, [] => []
  | seen, x :: xs =>
    if seen.any (eq · x) then distinctBy eq seen xs else x :: distinctBy eq (x :: seen) xs

/-- Negative control for R-REL-12 (DISTINCT over a declared key): a key unique
    by exact value ('A' and 'a', code points 65 and 97) still loses a row when
    DISTINCT groups under a case-insensitive collation. The rule is sound
    only over key columns whose grouping reflects value identity
    (CanonicalProof.distinct_by_key). DistinctKeyProof proves the three-way
    classification Rust applies (F-01): exact types prove, a key whose type
    does not say proves under a disclosed premise, and FLOAT64 or a
    non-binary collation is refused. -/
theorem collated_key_counterexample :
    ([65, 97] : List Nat).Nodup ∧
      distinctBy (fun a b => (if a < 97 then a + 32 else a) == (if b < 97 then b + 32 else b))
        [] [65, 97] = [65] := by decide

/-! ## R-REL-16: aggregate pull-up across UNION ALL

   `SELECT k, SUM(c) FROM (SELECT k, j, COUNT(x) AS c FROM t GROUP BY k, j
   UNION ALL ...) GROUP BY k` reads as `SELECT k, COUNT(x) FROM (SELECT k, j,
   x FROM t UNION ALL ...) GROUP BY k`, and MIN over MIN and MAX over MAX
   alike. The outer query groups by key columns of the branches (`o` maps a
   branch key to the outer key), branches group by a plain key list with no
   HAVING, and nothing else reads the aggregate column. A branch emits one
   row per key present. -/

/-- A commutative monoid: SUM of counts, MIN or MAX. -/
structure CMonoid (M : Type) where
  op : M → M → M
  e : M
  assoc : ∀ a b c, op (op a b) c = op a (op b c)
  comm : ∀ a b, op a b = op b a
  unit : ∀ a, op e a = a

def agg (m : CMonoid M) (f : ρ → M) : List ρ → M
  | [] => m.e
  | r :: rs => m.op (f r) (agg m f rs)

theorem agg_append (m : CMonoid M) (f : ρ → M) (xs ys : List ρ) :
    agg m f (xs ++ ys) = m.op (agg m f xs) (agg m f ys) := by
  induction xs with
  | nil => exact (m.unit _).symm
  | cons r rs ih => simp only [List.cons_append, agg, ih, m.assoc]

theorem agg_or (m : CMonoid M) (f : ρ → M) (A B : ρ → Bool) (dis : ∀ r, ¬(A r = true ∧ B r = true))
    (l : List ρ) :
    agg m f (l.filter fun r => A r || B r) = m.op (agg m f (l.filter A)) (agg m f (l.filter B)) := by
  induction l with
  | nil => exact (m.unit _).symm
  | cons r rs ih =>
    have d := dis r
    cases hA : A r <;> cases hB : B r
    · simp [hA, hB, ih]
    · simp [hA, hB, agg, ih]
      rw [← m.assoc, m.comm (f r), m.assoc]
    · simp [hA, hB, agg, ih]
      rw [m.assoc]
    · exact absurd ⟨hA, hB⟩ d

/-- Combining the aggregates of the groups `ks` (each key once) is the
    aggregate over the rows whose key is in `ks`. -/
theorem agg_groups [DecidableEq κ] (m : CMonoid M) (f : ρ → M) (key : ρ → κ) (l : List ρ) :
    ∀ ks : List κ, ks.Nodup →
      agg m (fun k => agg m f (l.filter fun r => key r = k)) ks =
        agg m f (l.filter fun r => key r ∈ ks)
  | [], _ => by
    have : l.filter (fun r => decide (key r ∈ ([] : List κ))) = [] := by simp
    rw [this]; rfl
  | k :: ks, nd => by
    rw [List.nodup_cons] at nd
    rw [agg, agg_groups m f key l ks nd.2,
      ← agg_or m f _ _ (fun r ⟨a, b⟩ => nd.1 (by simp at a b; exact a ▸ b))]
    congr 1
    exact List.filter_congr fun r _ => by simp

/-- What a branch emits: one row per key in `ks`, with the aggregate of the
    branch rows in that group. -/
def emit [DecidableEq κ] (m : CMonoid M) (f : ρ → M) (key : ρ → κ) (b : List ρ) (ks : List κ) :
    List (κ × M) :=
  ks.map fun k => (k, agg m f (b.filter fun r => key r = k))

/-- The outer aggregate of the group `k` over the rows the branches emit is
    the aggregate over the union of the branch rows in that group. -/
theorem pull_up [DecidableEq κ] [DecidableEq K] (m : CMonoid M) (f : ρ → M) (key : ρ → κ)
    (o : κ → K) (k : K) :
    ∀ bs : List (List ρ × List κ), (∀ p ∈ bs, p.2.Nodup ∧ ∀ r ∈ p.1, key r ∈ p.2) →
      agg m (·.2) ((bs.flatMap fun p => emit m f key p.1 p.2).filter fun e => o e.1 = k) =
        agg m f ((bs.flatMap (·.1)).filter fun r => o (key r) = k)
  | [], _ => rfl
  | (b, ks) :: bs, valid => by
    obtain ⟨nd, cover⟩ := valid _ (List.mem_cons_self ..)
    rw [List.flatMap_cons, List.flatMap_cons, List.filter_append, List.filter_append,
      agg_append, agg_append, pull_up m f key o k bs fun p hp => valid p (List.mem_cons_of_mem _ hp)]
    congr 1
    simp only [emit, List.filter_map]
    have : ∀ (l : List κ), agg m (·.2) (l.map fun k' => (k', agg m f (b.filter fun r => key r = k'))) =
        agg m (fun k' => agg m f (b.filter fun r => key r = k')) l := by
      intro l; induction l with
      | nil => rfl
      | cons _ _ ih => simp only [List.map_cons, agg, ih]
    rw [this, agg_groups m f key b _ (nd.filter _)]
    congr 1
    exact List.filter_congr fun r hr => by simp [cover r hr]

/-- The outer group `k` exists exactly when a union row has outer key `k`. -/
theorem pull_up_groups [DecidableEq κ] (m : CMonoid M) (f : ρ → M) (key : ρ → κ) (o : κ → K)
    (k : K) (bs : List (List ρ × List κ))
    (valid : ∀ p ∈ bs, (∀ r ∈ p.1, key r ∈ p.2) ∧ ∀ k' ∈ p.2, ∃ r ∈ p.1, key r = k') :
    (∃ e ∈ bs.flatMap (fun p => emit m f key p.1 p.2), o e.1 = k) ↔
      ∃ r ∈ bs.flatMap (·.1), o (key r) = k := by
  simp only [List.mem_flatMap, emit, List.mem_map]
  constructor
  · rintro ⟨_, ⟨p, hp, k', hk, rfl⟩, rfl⟩
    obtain ⟨r, hr, rfl⟩ := (valid p hp).2 k' hk
    exact ⟨r, ⟨p, hp, hr⟩, rfl⟩
  · rintro ⟨r, ⟨p, hp, hr⟩, rfl⟩
    exact ⟨_, ⟨p, hp, key r, (valid p hp).1 r hr, rfl⟩, rfl⟩

/-- SUM over branch counts: the sum of nonnegative counts. -/
def sumNat : CMonoid Nat := ⟨(· + ·), 0, Nat.add_assoc, Nat.add_comm, Nat.zero_add⟩

def minO : Option Int → Option Int → Option Int
  | none, b => b
  | a, none => a
  | some a, some b => some (min a b)

def maxO : Option Int → Option Int → Option Int
  | none, b => b
  | a, none => a
  | some a, some b => some (max a b)

/-- MIN ignores NULL inputs. -/
def minM : CMonoid (Option Int) where
  op := minO
  e := none
  assoc a b c := by cases a <;> cases b <;> cases c <;> simp [minO, Int.min_assoc]
  comm a b := by cases a <;> cases b <;> simp [minO, Int.min_comm]
  unit a := by cases a <;> rfl

def maxM : CMonoid (Option Int) where
  op := maxO
  e := none
  assoc a b c := by cases a <;> cases b <;> cases c <;> simp [maxO, Int.max_assoc]
  comm a b := by cases a <;> cases b <;> simp [maxO, Int.max_comm]
  unit a := by cases a <;> rfl

/-- `SUM(COUNT(x))` over the branches is `COUNT(x)` over the union of rows. -/
theorem count_pull_up [DecidableEq κ] [DecidableEq K] (x : ρ → Option Int) (key : ρ → κ)
    (o : κ → K) (k : K) (bs : List (List ρ × List κ))
    (valid : ∀ p ∈ bs, p.2.Nodup ∧ ∀ r ∈ p.1, key r ∈ p.2) :
    agg sumNat (·.2) ((bs.flatMap fun p => emit sumNat (fun r => if (x r).isSome then 1 else 0)
        key p.1 p.2).filter fun e => o e.1 = k) =
      agg sumNat (fun r => if (x r).isSome then 1 else 0)
        ((bs.flatMap (·.1)).filter fun r => o (key r) = k) :=
  pull_up _ _ _ _ _ _ valid

theorem min_pull_up [DecidableEq κ] [DecidableEq K] (x : ρ → Option Int) (key : ρ → κ)
    (o : κ → K) (k : K) (bs : List (List ρ × List κ))
    (valid : ∀ p ∈ bs, p.2.Nodup ∧ ∀ r ∈ p.1, key r ∈ p.2) :
    agg minM (·.2) ((bs.flatMap fun p => emit minM x key p.1 p.2).filter fun e => o e.1 = k) =
      agg minM x ((bs.flatMap (·.1)).filter fun r => o (key r) = k) :=
  pull_up _ _ _ _ _ _ valid

theorem max_pull_up [DecidableEq κ] [DecidableEq K] (x : ρ → Option Int) (key : ρ → κ)
    (o : κ → K) (k : K) (bs : List (List ρ × List κ))
    (valid : ∀ p ∈ bs, p.2.Nodup ∧ ∀ r ∈ p.1, key r ∈ p.2) :
    agg maxM (·.2) ((bs.flatMap fun p => emit maxM x key p.1 p.2).filter fun e => o e.1 = k) =
      agg maxM x ((bs.flatMap (·.1)).filter fun r => o (key r) = k) :=
  pull_up _ _ _ _ _ _ valid

/-- SQL SUM: NULL over no rows. -/
def sumSQL : List Nat → Option Nat
  | [] => none
  | ns => some (total ns)

/-- Negative control: without an outer GROUP BY the aggregate is global,
    and over no rows SUM of the counts is NULL while COUNT is 0. -/
theorem global_counterexample : sumSQL [] ≠ some 0 := by decide

/-- Negative control: COUNT(DISTINCT x) is not additive across branches. -/
theorem count_distinct_counterexample :
    (distinctL [1]).length + (distinctL [1]).length ≠ (distinctL [1, 1]).length := by decide

/-- Negative control: an aggregate over a key column sums once per group,
    not once per row. -/
theorem key_aggregate_counterexample :
    total ((distinctL [1, 1]).map id) ≠ total [1, 1] := by decide

#print axioms total_append
#print axioms total_perm
#print axioms meet_cons
#print axioms meet_perm
#print axioms meet_spec
#print axioms meet_eq
#print axioms meet_pos
#print axioms ind_congr
#print axioms ind_pos
#print axioms total_mid
#print axioms total_app3
#print axioms mem_le_total
#print axioms meet_flatten
#print axioms meet_ind_flatten
#print axioms at_mid
#print axioms at_app3
#print axioms sort_unionAll
#print axioms sort_unionD
#print axioms sort_interAll
#print axioms sort_interD
#print axioms flatten_unionAll
#print axioms flatten_unionD
#print axioms flatten_interAll
#print axioms flatten_interD
#print axioms dedup_unionD
#print axioms dedup_interD
#print axioms single_unionD
#print axioms sort_names
#print axioms unionAll_dup_counterexample
#print axioms mixed_union_counterexample
#print axioms mixed_intersect_counterexample
#print axioms except_counterexample
#print axioms names_counterexample
#print axioms coerced_intersect_counterexample
#print axioms coerced_intersect_all_counterexample
#print axioms total_map_add
#print axioms push_unionAll
#print axioms coerced_intersect_sorted
#print axioms distinctL_nodup
#print axioms count_nodup
#print axioms perm_of_nodup
#print axioms group_is_distinct
#print axioms distinct_over_groups
#print axioms one_row_distinct
#print axioms uncovered_counterexample
#print axioms grouped_aggregate_counterexample
#print axioms collated_key_counterexample
#print axioms agg_append
#print axioms agg_or
#print axioms agg_groups
#print axioms pull_up
#print axioms pull_up_groups
#print axioms count_pull_up
#print axioms min_pull_up
#print axioms max_pull_up
#print axioms global_counterexample
#print axioms count_distinct_counterexample
#print axioms key_aggregate_counterexample

end SetRules
