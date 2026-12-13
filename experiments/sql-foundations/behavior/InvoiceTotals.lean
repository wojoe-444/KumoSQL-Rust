/- What a zero-row result of the invoice reconciliation check establishes.

   `kumosql_checks::reconciliation::InvoiceReconciliation` generates one
   query whose `UNION ALL` branches report NULL keys, missing sides,
   duplicate headers, NULL amounts and total mismatches. This model starts
   after evaluation. A row is an invoice key and an amount, `none` is SQL
   NULL, and amounts are exact integers in one fixed unit (for example
   10^-9 for NUMERIC). That integer domain is the arithmetic premise: Rust
   grants it only for declared INT64, NUMERIC and BIGNUMERIC amounts.

   The Rust tests check the generated SQL against a reference model with
   the same branches on every small instance. The correspondence between
   that reference model and `Clean` below is by inspection. -/
namespace InvoiceTotals

abbrev Row (K : Type) := Option K × Option Int

section Model

variable {K : Type} [DecidableEq K]

/-- The amounts of the rows whose key equals the non-NULL key `k`. -/
def amounts (rows : List (Row K)) (k : K) : List (Option Int) :=
  (rows.filter (fun r => decide (r.1 = some k))).map Prod.snd

/-- SQL `SUM` in exact arithmetic, skipping NULL. Every conclusion below
    holds only where no NULL amount is present. -/
def total : List (Option Int) → Int
  | [] => 0
  | none :: xs => total xs
  | some x :: xs => x + total xs

/-- The sum of every amount on one side. -/
def grand (rows : List (Row K)) : Int := total (rows.map Prod.snd)

/-- Zero rows: no branch of the generated query fires, for tolerance
    `tol` in the amount unit. Each field names its `violation` label. -/
structure Clean (tol : Nat) (h l : List (Row K)) : Prop where
  null_header_key : ∀ r ∈ h, r.1 ≠ none
  null_line_key : ∀ r ∈ l, r.1 ≠ none
  missing_lines : ∀ k, amounts h k ≠ [] → amounts l k ≠ []
  missing_header : ∀ k, amounts l k ≠ [] → amounts h k ≠ []
  duplicate_header : ∀ k, (amounts h k).length ≤ 1
  null_header_amount : ∀ k, none ∉ amounts h k
  null_line_amount : ∀ k, none ∉ amounts l k
  total_mismatch : ∀ k, (amounts h k).length = 1 → none ∉ amounts h k →
    none ∉ amounts l k → amounts l k ≠ [] →
    (total (amounts h k) - total (amounts l k)).natAbs ≤ tol

/-! ### Premises of the exact reading -/

/-- Grain: at most one header row per invoice. -/
def Grain (h : List (Row K)) : Prop := ∀ k, (amounts h k).length ≤ 1

/-- Coverage: an invoice has a header exactly when it has lines. -/
def Coverage (h l : List (Row K)) : Prop := ∀ k, amounts h k ≠ [] ↔ amounts l k ≠ []

/-- No NULL key and no NULL amount. -/
def NoNull (rows : List (Row K)) : Prop := ∀ r ∈ rows, r.1 ≠ none ∧ r.2 ≠ none

/-- Exact agreement of every invoice's header and line totals. -/
def Agree (h l : List (Row K)) : Prop := ∀ k, total (amounts h k) = total (amounts l k)

/-- The rows whose key is not `k`. -/
def dropKey (rows : List (Row K)) (k : K) : List (Row K) :=
  rows.filter (fun r => decide (r.1 ≠ some k))

theorem mem_amounts {rows : List (Row K)} {r : Row K} {k : K}
    (mem : r ∈ rows) (key : r.1 = some k) : r.2 ∈ amounts rows k := by
  unfold amounts
  exact List.mem_map.mpr ⟨r, List.mem_filter.mpr ⟨mem, by simp [key]⟩, rfl⟩

theorem of_mem_amounts {rows : List (Row K)} {a : Option Int} {k : K}
    (mem : a ∈ amounts rows k) : ∃ r ∈ rows, r.1 = some k ∧ r.2 = a := by
  unfold amounts at mem
  obtain ⟨r, fm, e⟩ := List.mem_map.mp mem
  obtain ⟨m, key⟩ := List.mem_filter.mp fm
  exact ⟨r, m, by simpa using key, e⟩

/-- Splitting one side into one invoice and the rest preserves the sum. -/
theorem grand_split (rows : List (Row K)) (k : K) :
    grand rows = total (amounts rows k) + grand (dropKey rows k) := by
  induction rows with
  | nil => rfl
  | cons r rs ih =>
    obtain ⟨key, a⟩ := r
    unfold grand amounts dropKey at *
    by_cases hk : key = some k
    · cases a <;> simp [hk, total] at * <;> omega
    · cases a <;> simp [hk, total] at * <;> omega

theorem amounts_drop_same (rows : List (Row K)) (k : K) :
    amounts (dropKey rows k) k = [] := by
  unfold amounts dropKey
  simp [List.filter_filter]

theorem amounts_drop_other (rows : List (Row K)) {k k' : K} (ne : k' ≠ k) :
    amounts (dropKey rows k) k' = amounts rows k' := by
  unfold amounts dropKey
  rw [List.filter_filter]
  congr 1
  apply List.filter_congr
  intro r _
  by_cases e : r.1 = some k'
  · simp [e, ne]
  · simp [e]

theorem drop_length_lt {rows : List (Row K)} {r : Row K} {k : K}
    (mem : r ∈ rows) (key : r.1 = some k) :
    (dropKey rows k).length < rows.length :=
  List.length_filter_lt_length_iff_exists.mpr ⟨r, mem, by simp [key]⟩

theorem drop_keys {rows : List (Row K)} (keys : ∀ r ∈ rows, r.1 ≠ none) (k : K) :
    ∀ r ∈ dropKey rows k, r.1 ≠ none :=
  fun r mem => keys r (List.mem_filter.mp mem).1

theorem drop_agree {h l : List (Row K)} (agree : Agree h l) (k : K) :
    Agree (dropKey h k) (dropKey l k) := by
  intro k'
  by_cases e : k' = k
  · subst e; simp [amounts_drop_same]
  · simp [amounts_drop_other _ e, agree k']

theorem sum_preserved_bound (n : Nat) : ∀ (h l : List (Row K)),
    h.length + l.length ≤ n → (∀ r ∈ h, r.1 ≠ none) → (∀ r ∈ l, r.1 ≠ none) →
    Agree h l → grand h = grand l := by
  induction n with
  | zero =>
    intro h l len _ _ _
    cases h with
    | cons _ _ => simp at len
    | nil => cases l with
      | cons _ _ => simp at len
      | nil => rfl
  | succ n ih =>
    intro h l len hk lk agree
    have step : ∀ r k, (r ∈ h ∨ r ∈ l) → r.1 = some k → grand h = grand l := by
      intro r k mem key
      have lt : (dropKey h k).length + (dropKey l k).length ≤ n := by
        have := List.length_filter_le (fun r : Row K => decide (r.1 ≠ some k)) h
        have := List.length_filter_le (fun r : Row K => decide (r.1 ≠ some k)) l
        unfold dropKey
        rcases mem with m | m
        · have := drop_length_lt m key; unfold dropKey at this; omega
        · have := drop_length_lt m key; unfold dropKey at this; omega
      rw [grand_split h k, grand_split l k, agree k,
        ih _ _ lt (drop_keys hk k) (drop_keys lk k) (drop_agree agree k)]
    cases h with
    | cons r _ =>
      cases e : r.1 with
      | none => exact absurd e (hk r (by simp))
      | some k => exact step r k (Or.inl (by simp)) e
    | nil =>
      cases l with
      | nil => rfl
      | cons r _ =>
        cases e : r.1 with
        | none => exact absurd e (lk r (by simp))
        | some k => exact step r k (Or.inr (by simp)) e

/-- Sum preservation: with non-NULL keys, exact agreement of every
    invoice makes the two grand totals equal. -/
theorem sum_preserved {h l : List (Row K)} (hk : ∀ r ∈ h, r.1 ≠ none)
    (lk : ∀ r ∈ l, r.1 ≠ none) (agree : Agree h l) : grand h = grand l :=
  sum_preserved_bound _ h l (Nat.le_refl _) hk lk agree

theorem length_one {xs : List (Option Int)} (le : xs.length ≤ 1) (ne : xs ≠ []) :
    xs.length = 1 := by
  cases xs with
  | nil => exact absurd rfl ne
  | cons _ t => simp only [List.length_cons] at le ⊢; omega

theorem no_null_amount {rows : List (Row K)} (c : ∀ k, none ∉ amounts rows k)
    (keys : ∀ r ∈ rows, r.1 ≠ none) : NoNull rows := by
  intro r mem
  refine ⟨keys r mem, ?_⟩
  cases e : r.1 with
  | none => exact absurd e (keys r mem)
  | some k =>
    intro n
    have := mem_amounts mem e
    rw [n] at this
    exact c k this

/-- A zero-row result with tolerance zero establishes the grain, coverage
    and NULL premises and exact agreement of every invoice. -/
theorem exact_premises {h l : List (Row K)} (c : Clean 0 h l) :
    Grain h ∧ Coverage h l ∧ NoNull h ∧ NoNull l ∧ Agree h l := by
  refine ⟨c.duplicate_header, fun k => ⟨c.missing_lines k, c.missing_header k⟩,
    no_null_amount c.null_header_amount c.null_header_key,
    no_null_amount c.null_line_amount c.null_line_key, ?_⟩
  intro k
  by_cases hk : amounts h k = []
  · have hl : amounts l k = [] :=
      Classical.byContradiction fun hl => c.missing_header k hl hk
    rw [hk, hl]
  · have d := c.total_mismatch k (length_one (c.duplicate_header k) hk)
      (c.null_header_amount k) (c.null_line_amount k) (c.missing_lines k hk)
    have := Int.natAbs_eq_zero.mp (Nat.le_zero.mp d)
    omega

/-- Conversely, data meeting every premise passes the check with tolerance
    zero: the exact reading is not stricter than its premises. -/
theorem exact_complete {h l : List (Row K)} (grain : Grain h) (cover : Coverage h l)
    (hn : NoNull h) (ln : NoNull l) (agree : Agree h l) : Clean 0 h l where
  null_header_key r m := (hn r m).1
  null_line_key r m := (ln r m).1
  missing_lines k := (cover k).mp
  missing_header k := (cover k).mpr
  duplicate_header := grain
  null_header_amount k m := by
    obtain ⟨r, mem, _, e⟩ := of_mem_amounts m
    exact (hn r mem).2 e
  null_line_amount k m := by
    obtain ⟨r, mem, _, e⟩ := of_mem_amounts m
    exact (ln r mem).2 e
  total_mismatch k _ _ _ _ := by rw [agree k]; simp

/-- The exact reading: zero rows with tolerance zero preserve the sum. -/
theorem exact_reconciliation {h l : List (Row K)} (c : Clean 0 h l) : grand h = grand l :=
  sum_preserved c.null_header_key c.null_line_key (exact_premises c).2.2.2.2

end Model

/-! ### A positive tolerance is not equality -/

/-- One row per key in `ks`, each with amount `a`. -/
def ledger (ks : List Nat) (a : Int) : List (Row Nat) := ks.map (fun i => (some i, some a))

theorem amounts_ledger (ks : List Nat) (nd : ks.Nodup) (a : Int) (k : Nat) :
    amounts (ledger ks a) k = if k ∈ ks then [some a] else [] := by
  induction ks with
  | nil => rfl
  | cons x xs ih =>
    have ⟨nx, nd'⟩ := List.nodup_cons.mp nd
    have rest := ih nd'
    unfold ledger amounts at *
    by_cases e : x = k
    · subst e
      simp [nx] at rest
      simpa using rest
    · have : k ≠ x := fun h => e h.symm
      simp [e, this, rest]

theorem grand_ledger (ks : List Nat) (a : Int) : grand (ledger ks a) = ks.length * a := by
  induction ks with
  | nil => simp [ledger, grand, total]
  | cons x xs ih =>
    unfold ledger grand at *
    simp only [List.map_cons, total, ih, List.length_cons]
    rw [Int.natCast_add, Int.add_mul, Int.add_comm]
    simp

/-- Every invoice in `ks` differs from its lines by exactly `tol`, so each
    passes. The grand totals differ by the number of invoices times `tol`. -/
theorem drift (ks : List Nat) (nd : ks.Nodup) (tol : Nat) :
    Clean tol (ledger ks tol) (ledger ks 0) ∧
      grand (ledger ks tol) - grand (ledger ks 0) = ks.length * (tol : Int) := by
  have keys : ∀ a, ∀ r ∈ ledger ks a, r.1 ≠ none := by
    intro a r m
    obtain ⟨i, _, e⟩ := List.mem_map.mp m
    subst e; simp
  refine ⟨⟨keys _, keys _, ?_, ?_, ?_, ?_, ?_, ?_⟩, ?_⟩ <;>
    try (intro k; rw [amounts_ledger ks nd, amounts_ledger ks nd]; split <;> simp [total])
  · intro k; rw [amounts_ledger ks nd]; split <;> simp
  · intro k; rw [amounts_ledger ks nd]; split <;> simp
  · intro k; rw [amounts_ledger ks nd]; split <;> simp
  · rw [grand_ledger, grand_ledger]; simp

theorem tolerance_not_equality (tol : Nat) (pos : 0 < tol) :
    ∃ h l : List (Row Nat), Clean tol h l ∧ grand h ≠ grand l := by
  refine ⟨ledger [0] tol, ledger [0] 0, (drift [0] (by simp) tol).1, ?_⟩
  have := (drift [0] (by simp) tol).2
  simp at this
  omega

/-! ### Rounding before the check -/

/-- Half-up rounding of a non-negative amount from 10^-3 to 10^-2. -/
def toCents (mills : Int) : Int := (mills + 5) / 10

/-- Three thirds of 1.000, at 10^-3. -/
def exactLines : List (Row Nat) := [(some 0, some 333), (some 0, some 333), (some 0, some 334)]
def exactHeader : List (Row Nat) := [(some 0, some 1000)]
/-- The same lines, each rounded to cents before the check. -/
def roundedLines : List (Row Nat) := exactLines.map (fun r => (r.1, r.2.map toCents))
def centHeader : List (Row Nat) := [(some 0, some 100)]

theorem key_zero {rows : List (Row Nat)} (all : ∀ r ∈ rows, r.1 = some 0) {k : Nat}
    (ne : k ≠ 0) : amounts rows k = [] := by
  unfold amounts
  rw [List.filter_eq_nil_iff.mpr]
  · rfl
  · intro r m
    rw [all r m]
    simp [Ne.symm ne]

/-- A one-invoice instance reduces `Clean` to its invoice `0`. -/
theorem clean_key_zero (tol : Nat) (h l : List (Row Nat))
    (hk : ∀ r ∈ h, r.1 = some 0) (lk : ∀ r ∈ l, r.1 = some 0)
    (c : (amounts h 0 ≠ [] ↔ amounts l 0 ≠ []) ∧ (amounts h 0).length ≤ 1 ∧
      none ∉ amounts h 0 ∧ none ∉ amounts l 0 ∧
      (total (amounts h 0) - total (amounts l 0)).natAbs ≤ tol) :
    Clean tol h l := by
  obtain ⟨cover, grain, hn, ln, diff⟩ := c
  have zero : ∀ k, k ≠ 0 → amounts h k = [] ∧ amounts l k = [] :=
    fun k ne => ⟨key_zero hk ne, key_zero lk ne⟩
  refine ⟨fun r m => by simp [hk r m], fun r m => by simp [lk r m],
    fun k => ?_, fun k => ?_, fun k => ?_, fun k => ?_, fun k => ?_, fun k => ?_⟩
  · by_cases e : k = 0
    · subst e; exact cover.mp
    · simp [(zero k e).1]
  · by_cases e : k = 0
    · subst e; exact cover.mpr
    · simp [(zero k e).2]
  · by_cases e : k = 0
    · subst e; exact grain
    · simp [(zero k e).1]
  · by_cases e : k = 0
    · subst e; exact hn
    · simp [(zero k e).1]
  · by_cases e : k = 0
    · subst e; exact ln
    · simp [(zero k e).2]
  · by_cases e : k = 0
    · subst e; exact fun _ _ _ _ => diff
    · simp [(zero k e).1]

/-- Rounding each line before an exact check loses a cent that the
    rounded header keeps. A tolerance of 0.01 hides the loss; the exact
    check reports it, and the unrounded amounts reconcile exactly. -/
theorem rounding_counterexample :
    Clean 0 exactHeader exactLines ∧
      toCents (grand exactLines) = grand centHeader ∧
      grand roundedLines ≠ grand centHeader ∧
      Clean 1 centHeader roundedLines ∧
      ¬ Clean 0 centHeader roundedLines := by
  have keys : ∀ rows : List (Row Nat), rows = exactLines ∨ rows = exactHeader ∨
      rows = roundedLines ∨ rows = centHeader → ∀ r ∈ rows, r.1 = some 0 := by
    intro rows e r m
    rcases e with rfl | rfl | rfl | rfl <;>
      simp [exactLines, exactHeader, roundedLines, centHeader] at m <;>
      rcases m with rfl | rfl | rfl <;> rfl
  refine ⟨clean_key_zero 0 _ _ (keys _ (by simp)) (keys _ (by simp)) (by decide),
    by decide, by decide,
    clean_key_zero 1 _ _ (keys _ (by simp)) (keys _ (by simp)) (by decide), ?_⟩
  intro c
  have := c.total_mismatch 0 (by decide) (by decide) (by decide) (by decide)
  revert this
  decide

/-! ### The Rust reading -/

/-- The declared type of one amount column. -/
inductive AmountType
  | int64 | numeric | bignumeric | float64
  deriving DecidableEq

/-- Exact sum and difference within range; overflow is a query error. -/
def AmountType.exact : AmountType → Bool
  | .float64 => false
  | _ => true

inductive Withheld
  | nonzeroTolerance | inexactHeaders | inexactLines
  deriving DecidableEq

/-- The reasons `exact_totals` returns, in order. No reason: the exact
    reading. -/
def withheld (tol : Nat) (headers lines : AmountType) : List Withheld :=
  (if tol = 0 then [] else [.nonzeroTolerance]) ++
    (if headers.exact then [] else [.inexactHeaders]) ++
    (if lines.exact then [] else [.inexactLines])

theorem exact_reading_iff (tol : Nat) (headers lines : AmountType) :
    withheld tol headers lines = [] ↔ tol = 0 ∧ headers.exact ∧ lines.exact := by
  unfold withheld
  by_cases t : tol = 0 <;> cases headers <;> cases lines <;> simp [t, AmountType.exact]

/-- Under the arithmetic premise, the exact reading is sound: zero rows
    imply equal grand totals. -/
theorem reading_sound {K : Type} [DecidableEq K] {tol : Nat} {headers lines : AmountType}
    {h l : List (Row K)} (ok : withheld tol headers lines = []) (c : Clean tol h l) :
    grand h = grand l := by
  have := ((exact_reading_iff tol headers lines).mp ok).1
  subst this
  exact exact_reconciliation c

#print axioms sum_preserved
#print axioms exact_premises
#print axioms exact_complete
#print axioms exact_reconciliation
#print axioms drift
#print axioms tolerance_not_equality
#print axioms rounding_counterexample
#print axioms exact_reading_iff
#print axioms reading_sound

end InvoiceTotals
