/- Semantic model of the tie analysis in tie_determinism.rs.

   A positional site (ROW_NUMBER, LAG, ORDER BY ... LIMIT, ANY_VALUE, ...)
   observes some arrangement of its input rows that is sorted by its
   PARTITION BY and ORDER BY columns. BigQuery may return any such
   arrangement. The site is deterministic when every admissible arrangement
   gives the same observation.

   The Rust analysis accepts a site when its covered columns (partition and
   order elements) reach a unique key of the input through the
   functional-dependency closure, or when every column the site reads lies in
   that closure. Otherwise it reports a finding, which blocks the proof unless
   the caller asked to assume that ties are broken alike in both queries.

   Values are integers. NULL is one more value, compared null-safely, which is
   how unique keys and GROUP BY read it. Column names, CTE and join layout,
   scoped dependencies and the reading of the AST into sites stay trusted. -/
namespace TieGate

abbrev Row := Nat → Int

/-- Two rows tie on `cols` when they agree on every column in it. -/
def Agree (cols : List Nat) (a b : Row) : Prop := ∀ c ∈ cols, a c = b c

/-- A declared or derived functional dependency `lhs → rhs`. -/
structure Fd where
  lhs : List Nat
  rhs : Nat

def Fd.Holds (f : Fd) (rows : List Row) : Prop :=
  ∀ a ∈ rows, ∀ b ∈ rows, Agree f.lhs a b → a f.rhs = b f.rhs

/-- A null-safe unique key: no two rows at different positions agree on it.
    Two identical rows violate it, so a dependency is never a key. -/
def Unique (key : List Nat) (rows : List Row) : Prop :=
  rows.Pairwise fun a b => ¬Agree key a b

/-- One round of fd::FdSet::closure: add the dependent of every rule whose
    determinant is already covered. -/
def step (fds : List Fd) (xs : List Nat) : List Nat :=
  xs ++ (fds.filter fun f => f.lhs.all xs.contains).map (·.rhs)

/-- The closure after `n` rounds. Any number of rounds is sound. Rust iterates
    to the fixed point. -/
def closure (fds : List Fd) (xs : List Nat) : Nat → List Nat
  | 0 => xs
  | n + 1 => closure fds (step fds xs) n

theorem step_sound {fds : List Fd} {rows : List Row} (hold : ∀ f ∈ fds, f.Holds rows)
    {a b : Row} (ha : a ∈ rows) (hb : b ∈ rows) {xs : List Nat} (agree : Agree xs a b) :
    Agree (step fds xs) a b := by
  intro c hc
  simp only [step, List.mem_append, List.mem_map, List.mem_filter, List.all_eq_true,
    List.contains_iff_mem] at hc
  rcases hc with hc | ⟨f, ⟨hf, lhs⟩, rfl⟩
  · exact agree c hc
  · exact hold f hf a ha b hb fun c hc => agree c (lhs c hc)

/-- Agreement on the covered columns propagates to their closure on every
    pair of rows of a relation that satisfies the dependencies. -/
theorem closure_sound {fds : List Fd} {rows : List Row} (hold : ∀ f ∈ fds, f.Holds rows)
    {a b : Row} (ha : a ∈ rows) (hb : b ∈ rows) (n : Nat) :
    ∀ {xs : List Nat}, Agree xs a b → Agree (closure fds xs n) a b := by
  induction n with
  | zero => exact id
  | succ n ih => exact fun agree => ih (step_sound hold ha hb agree)

/-- If the closure of the covered columns contains a unique key of the
    input, no two input rows tie on the covered columns. -/
theorem covered_no_tie {fds : List Fd} {rows : List Row} {key cover : List Nat} {n : Nat}
    (hold : ∀ f ∈ fds, f.Holds rows) (unique : Unique key rows)
    (covered : ∀ c ∈ key, c ∈ closure fds cover n) : Unique cover rows :=
  unique.imp_of_mem fun ha hb apart tie =>
    apart fun c hc => closure_sound hold ha hb n tie c (covered c hc)

/-- An admissible arrangement: a permutation of the input sorted by the
    site's ordering. `le` is any preorder on rows whose mutual comparisons
    hold only for rows that agree on `cover` (the ordering compares exactly
    the partition and order columns). -/
def Arranged (le : Row → Row → Prop) (rows l : List Row) : Prop :=
  l.Perm rows ∧ l.Pairwise le

theorem map_front {β : Type} (proj : Row → β) (x : β) :
    ∀ (p : List Row) (rest : List β), (∀ c ∈ p, proj c = x) →
      p.map proj ++ x :: rest = x :: (p.map proj ++ rest)
  | [], _, _ => rfl
  | c :: p, rest, h => by
    simp only [List.map_cons, List.cons_append]
    rw [h c (by simp), map_front proj x p rest fun d hd => h d (by simp [hd])]

/-- Ties are harmless when tied rows read alike: if every pair of input rows
    that tie on `cover` has the same projection, every two admissible
    arrangements have the same projected sequence. -/
theorem arranged_map {β : Type} {le : Row → Row → Prop} {cover : List Nat}
    (tie : ∀ a b, le a b → le b a → Agree cover a b) (proj : Row → β) :
    ∀ {l₁ l₂ : List Row}, l₁.Perm l₂ → l₁.Pairwise le → l₂.Pairwise le →
      (∀ a ∈ l₁, ∀ b ∈ l₁, Agree cover a b → proj a = proj b) →
      l₁.map proj = l₂.map proj := by
  intro l₁
  induction l₁ with
  | nil => intro l₂ perm _ _ _; rw [List.Perm.nil_eq perm]
  | cons a t ih =>
    intro l₂ perm s₁ s₂ same
    have mem : a ∈ l₂ := perm.subset (by simp)
    obtain ⟨p, s, rfl⟩ := List.append_of_mem mem
    have before : ∀ c ∈ p, proj c = proj a := by
      intro c hc
      have lca : le c a := (List.pairwise_append.mp s₂).2.2 c hc a (by simp)
      have cl : c ∈ a :: t := perm.symm.subset (by simp [hc])
      rcases List.mem_cons.mp cl with rfl | ct
      · rfl
      · exact same c cl a (by simp) (tie c a lca (List.rel_of_pairwise_cons s₁ ct))
    have rest : t.Perm (p ++ s) :=
      List.Perm.cons_inv (perm.trans List.perm_middle)
    have sub : (p ++ s).Sublist (p ++ a :: s) :=
      List.Sublist.append_left (List.sublist_cons_self a s) p
    have ih' := ih rest (List.Pairwise.of_cons s₁) (s₂.sublist sub)
      (fun x hx y hy => same x (by simp [hx]) y (by simp [hy]))
    rw [List.map_cons, List.map_append, List.map_cons, map_front proj (proj a) p _ before, ih',
      List.map_append]

/-- Rows of a relation unique on `cols` that tie on `cols` are the same row. -/
theorem unique_eq {cols : List Nat} : ∀ {l : List Row}, Unique cols l →
    ∀ {a b : Row}, a ∈ l → b ∈ l → Agree cols a b → a = b
  | [], _, _, _, ha, _, _ => by cases ha
  | x :: t, u, a, b, ha, hb, agree => by
    have u' : Unique cols t := List.Pairwise.of_cons u
    rcases List.mem_cons.mp ha with rfl | at'
    · rcases List.mem_cons.mp hb with rfl | bt
      · rfl
      · exact absurd agree (List.rel_of_pairwise_cons u bt)
    · rcases List.mem_cons.mp hb with rfl | bt
      · exact absurd (fun c hc => (agree c hc).symm) (List.rel_of_pairwise_cons u at')
      · exact unique_eq u' at' bt agree

/-- A finding-free site whose cover reaches a key has one admissible
    arrangement: ROW_NUMBER, LAG, ORDER BY ... LIMIT and similar observations
    agree for every pair of arrangements. -/
theorem determined_site {le : Row → Row → Prop} {fds : List Fd} {rows : List Row}
    {key cover : List Nat} {n : Nat}
    (tie : ∀ a b, le a b → le b a → Agree cover a b)
    (hold : ∀ f ∈ fds, f.Holds rows) (unique : Unique key rows)
    (covered : ∀ c ∈ key, c ∈ closure fds cover n)
    {l₁ l₂ : List Row} (h₁ : Arranged le rows l₁) (h₂ : Arranged le rows l₂) : l₁ = l₂ := by
  have nt := covered_no_tie hold unique covered
  have r := arranged_map tie id (h₁.1.trans h₂.1.symm) h₁.2 h₂.2 fun a ha b hb agree =>
    unique_eq nt (h₁.1.subset ha) (h₁.1.subset hb) agree
  simpa using r

/-- The functional-dependency rule: tied rows are harmless when every column
    the select reads lies in the closure of the covered columns. -/
theorem harmless_site {le : Row → Row → Prop} {fds : List Fd} {rows : List Row}
    {cover reads : List Nat} {n : Nat}
    (tie : ∀ a b, le a b → le b a → Agree cover a b)
    (hold : ∀ f ∈ fds, f.Holds rows) (determined : ∀ c ∈ reads, c ∈ closure fds cover n)
    {l₁ l₂ : List Row} (h₁ : Arranged le rows l₁) (h₂ : Arranged le rows l₂) :
    l₁.map (fun r => reads.map r) = l₂.map (fun r => reads.map r) :=
  arranged_map tie _ (h₁.1.trans h₂.1.symm) h₁.2 h₂.2 fun _ ha _ hb agree =>
    List.map_congr_left fun c hc =>
      closure_sound hold (h₁.1.subset ha) (h₁.1.subset hb) n agree c (determined c hc)

/-- What the analyzer knows about one order-sensitive site. -/
structure Site where
  /-- PARTITION BY and ORDER BY elements, or the GROUP BY of ANY_VALUE. -/
  cover : List Nat
  /-- Every column the select reads. -/
  reads : List Nat
  /-- Unique keys of the site's input rows. -/
  keys : List (List Nat)
  /-- Dependencies that apply to the site's input rows. -/
  fds : List Fd

/-- Rust's judgement with `n` closure rounds. -/
def judge (n : Nat) (s : Site) : Bool :=
  s.keys.any (fun k => k.all (closure s.fds s.cover n).contains) ||
    s.reads.all (closure s.fds s.cover n).contains

def findings (n : Nat) (sites : List Site) : List Site := sites.filter (!judge n ·)

/-- Tie findings block unless the caller assumes the same tie breaking, in
    which case each finding becomes a listed premise. -/
def tiesPass (same : Bool) (n : Nat) (sites : List Site) : Bool :=
  same || (findings n sites).isEmpty

def premises (same : Bool) (n : Nat) (sites : List Site) : List Site :=
  if same then findings n sites else []

/-- The site's declared facts hold on its input rows. -/
def Valid (s : Site) (rows : List Row) : Prop :=
  (∀ f ∈ s.fds, f.Holds rows) ∧ ∀ k ∈ s.keys, Unique k rows

/-- Every two admissible arrangements read alike. -/
def Deterministic (le : Row → Row → Prop) (s : Site) (rows : List Row) : Prop :=
  ∀ l₁ l₂, Arranged le rows l₁ → Arranged le rows l₂ →
    l₁.map (fun r => s.reads.map r) = l₂.map (fun r => s.reads.map r)

theorem judge_sound {le : Row → Row → Prop} {s : Site} {rows : List Row} {n : Nat}
    (tie : ∀ a b, le a b → le b a → Agree s.cover a b) (valid : Valid s rows)
    (ok : judge n s = true) : Deterministic le s rows := by
  intro l₁ l₂ h₁ h₂
  simp only [judge, Bool.or_eq_true, List.any_eq_true, List.all_eq_true,
    List.contains_iff_mem] at ok
  rcases ok with ⟨k, hk, covered⟩ | determined
  · rw [determined_site tie valid.1 (valid.2 k hk) covered h₁ h₂]
  · exact harmless_site tie valid.1 determined h₁ h₂

/-- proof.ties: when the gate passes, every site is deterministic on rows
    meeting its facts, or it is a listed same-tie-breaking premise. -/
theorem admitted {same : Bool} {n : Nat} {sites : List Site} (pass : tiesPass same n sites = true)
    {s : Site} (mem : s ∈ sites) {le : Row → Row → Prop} {rows : List Row}
    (tie : ∀ a b, le a b → le b a → Agree s.cover a b) (valid : Valid s rows) :
    Deterministic le s rows ∨ s ∈ premises same n sites := by
  cases j : judge n s
  · right
    cases same
    · simp only [tiesPass, Bool.false_or, List.isEmpty_iff, findings] at pass
      have h : s ∈ (sites.filter (!judge n ·)) := List.mem_filter.mpr ⟨mem, by simp [j]⟩
      rw [pass] at h
      cases h
    · simp [premises, findings, mem, j]
  · exact Or.inl (judge_sound tie valid j)

theorem premises_iff (same : Bool) (n : Nat) (sites : List Site) (s : Site) :
    s ∈ premises same n sites ↔ same = true ∧ s ∈ sites ∧ judge n s = false := by
  cases same <;> simp [premises, findings]

private def ra : Row := fun c => if c = 1 then 1 else 0
private def rb : Row := fun c => if c = 1 then 2 else 0
private def byFirst (x y : Row) : Prop := x 0 ≤ y 0

private theorem ra_ne_rb : ra ≠ rb := fun h => by
  have := congrFun h 1; simp [ra, rb] at this

/-- Negative control: without a key, two rows that tie on the order column
    give two admissible arrangements that disagree on ROW_NUMBER = 1, and the
    analyzer reports the site. -/
theorem tie_counterexample :
    let s : Site := ⟨[0], [0, 1], [], []⟩
    judge 4 s = false ∧ Arranged byFirst [ra, rb] [ra, rb] ∧
      Arranged byFirst [ra, rb] [rb, ra] ∧ [ra, rb].head? ≠ [rb, ra].head? := by
  refine ⟨by decide, ⟨List.Perm.refl _, ?_⟩, ⟨List.Perm.swap _ _ _, ?_⟩, ?_⟩
  · simp [byFirst, ra, rb]
  · simp [byFirst, ra, rb]
  · simpa using ra_ne_rb

/-- Negative control: a dependency is not a key. Here `0 → 2` holds and puts
    column 2 in the closure of the order column, but treating column 2 as a key
    would accept a site whose arrangements differ. -/
theorem dependency_not_key :
    Fd.Holds ⟨[0], 2⟩ [ra, rb] ∧ 2 ∈ closure [⟨[0], 2⟩] [0] 1 ∧ ¬Unique [2] [ra, rb] ∧
      Arranged byFirst [ra, rb] [ra, rb] ∧ Arranged byFirst [ra, rb] [rb, ra] ∧ ra ≠ rb := by
  refine ⟨?_, by decide, ?_, ⟨List.Perm.refl _, by simp [byFirst, ra, rb]⟩,
    ⟨List.Perm.swap _ _ _, by simp [byFirst, ra, rb]⟩, ra_ne_rb⟩
  · intro a ha b hb _
    simp at ha hb
    rcases ha with rfl | rfl <;> rcases hb with rfl | rfl <;> rfl
  · simp [Unique, Agree, ra, rb]

/- SQLX output keys (VP-03.O14). A final SELECT without LIMIT, DISTINCT or
   QUALIFY keeps one output row per window input row. Rust maps each key
   column to a source column only when the output copies it. -/

/-- The output row copying input column `src i` to output column `i`. -/
def project (src : Nat → Nat) (r : Row) : Row := fun i => r (src i)

/-- A unique output key of such a SELECT is a unique key of its input on the
    source columns, so it can decide the window. -/
theorem output_key_input (src : Nat → Nat) (key : List Nat) (rows : List Row)
    (unique : Unique key (rows.map (project src))) : Unique (key.map src) rows := by
  unfold Unique at *
  rw [List.pairwise_map] at unique
  exact unique.imp fun h agree => h fun c hc => agree (src c) (List.mem_map_of_mem hc)

/-- Negative control: after row removal (QUALIFY rn = 1, LIMIT, DISTINCT) the
    output key says nothing about the rows the window numbered. -/
theorem removal_breaks_key :
    Unique [0] [ra] ∧ ¬Unique [0] [ra, rb] ∧ [ra] ⊆ [ra, rb] := by
  refine ⟨by simp [Unique], by simp [Unique, Agree, ra, rb], by simp⟩

/- Transfer from rewritten forms (VP-03.O13). Dependencies are facts about base
   tables, so they hold on the original query's rows too. An FD rewrite that
   only drops determined PARTITION BY or GROUP BY columns shrinks the cover. -/

theorem step_mono (fds : List Fd) {xs ys : List Nat} (sub : ∀ c ∈ xs, c ∈ ys) :
    ∀ c ∈ step fds xs, c ∈ step fds ys := by
  intro c hc
  simp only [step, List.mem_append, List.mem_map, List.mem_filter, List.all_eq_true,
    List.contains_iff_mem] at hc ⊢
  rcases hc with hc | ⟨f, ⟨hf, lhs⟩, rfl⟩
  · exact Or.inl (sub c hc)
  · exact Or.inr ⟨f, ⟨hf, fun d hd => sub d (lhs d hd)⟩, rfl⟩

theorem closure_mono (fds : List Fd) (n : Nat) :
    ∀ {xs ys : List Nat}, (∀ c ∈ xs, c ∈ ys) → ∀ c ∈ closure fds xs n, c ∈ closure fds ys n := by
  induction n with
  | zero => exact id
  | succ n ih => exact fun sub => ih (step_mono fds sub)

/-- A site judged on a rewritten form whose cover is a subset of the
    original cover is judged the same way on the original. -/
theorem judge_transfer {n : Nat} {s : Site} {cover : List Nat}
    (sub : ∀ c ∈ s.cover, c ∈ cover) (ok : judge n s = true) :
    judge n { s with cover := cover } = true := by
  simp only [judge, Bool.or_eq_true, List.any_eq_true, List.all_eq_true,
    List.contains_iff_mem] at ok ⊢
  rcases ok with ⟨k, hk, h⟩ | h
  · exact Or.inl ⟨k, hk, fun c hc => closure_mono _ _ sub c (h c hc)⟩
  · exact Or.inr fun c hc => closure_mono _ _ sub c (h c hc)

#print axioms step_sound
#print axioms closure_sound
#print axioms covered_no_tie
#print axioms map_front
#print axioms arranged_map
#print axioms unique_eq
#print axioms determined_site
#print axioms harmless_site
#print axioms judge_sound
#print axioms admitted
#print axioms premises_iff
#print axioms tie_counterexample
#print axioms dependency_not_key
#print axioms output_key_input
#print axioms removal_breaks_key
#print axioms step_mono
#print axioms closure_mono
#print axioms judge_transfer

end TieGate
