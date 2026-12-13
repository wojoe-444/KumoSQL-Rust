/- Paths, normalization, and the exact-first lookup shared by tables and
   table functions. Work on decoded characters with the lowercasing pass
   supplied separately. An empty component survives splitting. -/
namespace Qualified
abbrev Part := List Char

def split : Part → List Part
  | [] => [[]]
  | c :: cs =>
    if c = '.' then [] :: split cs
    else match split cs with
      | [] => [[c]]
      | p :: ps => (c :: p) :: ps

def join : List Part → Part
  | [] => []
  | [p] => p
  | p :: q :: ps => p ++ '.' :: join (q :: ps)

theorem split_ne (s : Part) : split s ≠ [] := by
  cases s with
  | nil => simp [split]
  | cons c cs => rw [split]; split <;> simp_all <;> split <;> simp

theorem join_split (s : Part) : join (split s) = s := by
  induction s with
  | nil => rfl
  | cons c cs ih =>
    have ne := split_ne cs
    rw [split]
    cases hs : split cs with
    | nil => contradiction
    | cons p ps =>
      rw [hs] at ih
      by_cases dot : c = '.'
      · simp [dot, join, ih]
      · cases ps <;> simp [dot, join] at * <;> assumption

/-- Unicode White_Space used by Rust str::trim. -/
def space (c : Char) : Bool :=
  let n := c.toNat
  (9 ≤ n && n ≤ 13) || (8192 ≤ n && n ≤ 8202) ||
    [32, 133, 160, 5760, 8232, 8233, 8239, 8287, 12288].contains n

def trim (p : Char → Bool) (s : Part) := ((s.dropWhile p).reverse.dropWhile p).reverse

def clean (p : Part) : Bool :=
  !p.isEmpty && trim space p == p && !p.contains '`'

def valid (s : Part) := ((split s).length ≤ 3 : Bool) && (split s).all clean

theorem valid_iff (s : Part) :
    valid s = true ↔ 1 ≤ (split s).length ∧ (split s).length ≤ 3 ∧
      ∀ p ∈ split s, p ≠ [] ∧ trim space p = p ∧ '`' ∉ p := by
  have pos : 1 ≤ (split s).length := List.length_pos_iff.mpr (split_ne s)
  simp [valid, clean, List.all_eq_true, pos, and_assoc]

def strip (p : Part) := trim (· == '`') (trim space p)

def normalize (lower : Part → Part) (s : Part) : Part :=
  lower (join (((split s).map strip).filter (!·.isEmpty)))

private theorem no_ticks (s : Part) (h : '`' ∉ s) : s.dropWhile (· == '`') = s := by
  cases s with
  | nil => rfl
  | cons c cs => exact List.dropWhile_cons_of_neg (by simp at *; grind)

theorem normalized (s : Part) (lower : Part → Part) (ok : valid s = true) :
    normalize lower s = lower s := by
  have conditions := ((valid_iff s).mp ok).2.2
  have same (ps : List Part)
      (h : ∀ p ∈ ps, p ≠ [] ∧ trim space p = p ∧ '`' ∉ p) :
      (ps.map strip).filter (!·.isEmpty) = ps := by
    induction ps with
    | nil => rfl
    | cons p ps ih =>
      obtain ⟨ne, eq, tick⟩ := h p (.head _)
      have keep : strip p = p := by
        unfold strip
        rw [eq, trim, no_ticks p tick, no_ticks p.reverse (by simpa using tick),
          List.reverse_reverse]
      rw [List.map_cons, keep, List.filter_cons, ih (fun x hx => h x (.tail _ hx))]
      simp [ne]
  rw [normalize, same _ conditions, join_split]

/-- A suffix starts at a component boundary, in either direction. -/
def candidate (q k : Part) : Bool :=
  ('.' :: q).isSuffixOf k || ('.' :: k).isSuffixOf q

theorem candidate_iff (q k : Part) :
    candidate q k = true ↔
      (∃ pre, pre ++ '.' :: q = k) ∨ (∃ pre, pre ++ '.' :: k = q) := by
  simp only [candidate, Bool.or_eq_true, List.isSuffixOf_iff_suffix]
  rfl

inductive Result where
  | found (key : Part)
  | missing
  | ambiguous
  deriving DecidableEq

def lookup (q : Part) (keys : List Part) : Result :=
  if q ∈ keys then .found q
  else match keys.filter (candidate q) with
    | [] => .missing
    | [k] => .found k
    | _ :: _ :: _ => .ambiguous

theorem exact_wins (q : Part) (keys : List Part) (h : q ∈ keys) :
    lookup q keys = .found q := by simp [lookup, h]

theorem missing_iff (q : Part) (keys : List Part) :
    lookup q keys = .missing ↔ q ∉ keys ∧ ∀ k ∈ keys, candidate q k = false := by
  rw [show (∀ k ∈ keys, candidate q k = false) ↔ keys.filter (candidate q) = [] by
    simp [List.filter_eq_nil_iff]]
  by_cases h : q ∈ keys
  · simp [lookup, h]
  simp only [lookup, h, not_false_eq_true, true_and, if_false]
  split <;> simp_all

private theorem singleton (xs : List Part) (k : Part) (nd : xs.Nodup) :
    xs = [k] ↔ k ∈ xs ∧ ∀ y ∈ xs, y = k := by
  constructor
  · rintro rfl; simp
  · rintro ⟨mem, all⟩
    cases xs with
    | nil => contradiction
    | cons a xs =>
      have eq := all a (.head _)
      subst a
      have empty : xs = [] := by
        apply List.eq_nil_iff_forall_not_mem.mpr
        intro x hx
        exact (List.nodup_cons.mp nd).1 ((all x (.tail _ hx)) ▸ hx)
      rw [empty]

theorem found_iff (q k : Part) (keys : List Part) (nd : keys.Nodup) :
    lookup q keys = .found k ↔
      (q ∈ keys ∧ q = k) ∨ (q ∉ keys ∧ k ∈ keys ∧ candidate q k = true ∧
        ∀ y ∈ keys, candidate q y = true → y = k) := by
  by_cases h : q ∈ keys
  · simp [lookup, h]
  have one := singleton (keys.filter (candidate q)) k (nd.sublist List.filter_sublist)
  simp only [List.mem_filter, and_imp, and_assoc] at one
  simp only [lookup, h, if_false, false_and, false_or, not_false_eq_true, true_and, ← one]
  generalize keys.filter (candidate q) = hits
  rcases hits with _ | ⟨a, _ | ⟨b, tail⟩⟩ <;> simp

theorem ambiguous_iff (q : Part) (keys : List Part) (nd : keys.Nodup) :
    lookup q keys = .ambiguous ↔ q ∉ keys ∧
      ∃ a ∈ keys, ∃ b ∈ keys, candidate q a = true ∧ candidate q b = true ∧ a ≠ b := by
  constructor
  · intro amb
    have absent : q ∉ keys := fun h => by rw [exact_wins q keys h] at amb; contradiction
    refine ⟨absent, ?_⟩
    unfold lookup at amb
    rw [if_neg absent] at amb
    split at amb
    · contradiction
    · contradiction
    · rename_i a b tail eq
      have m : ∀ x ∈ a :: b :: tail, x ∈ keys ∧ candidate q x = true := by
        intro x hx
        exact List.mem_filter.mp (eq.symm ▸ hx : x ∈ keys.filter (candidate q))
      have dn : (a :: b :: tail).Nodup := eq ▸ nd.sublist List.filter_sublist
      obtain ⟨ma, ca⟩ := m a (by simp)
      obtain ⟨mb, cb⟩ := m b (by simp)
      exact ⟨a, ma, b, mb, ca, cb, by simp at dn; exact dn.1.1⟩
  · rintro ⟨miss, a, ma, b, mb, ca, cb, ne⟩
    cases h : lookup q keys with
    | ambiguous => rfl
    | missing => simp [(missing_iff _ _).mp h |>.2 a ma] at ca
    | found k =>
      have one := ((found_iff _ _ _ nd).mp h).resolve_left (by simp [miss])
      exact absurd ((one.2.2.2 a ma ca).trans (one.2.2.2 b mb cb).symm) ne

theorem order_independent (q : Part) (xs ys : List Part) (perm : xs.Perm ys) :
    lookup q xs = lookup q ys := by
  simp only [lookup, perm.mem_iff]
  split
  · rfl
  · have p := perm.filter (candidate q)
    generalize xs.filter (candidate q) = a at *
    generalize ys.filter (candidate q) = b at *
    have len := p.length_eq
    rcases a with _ | ⟨x, _ | ⟨x', xx⟩⟩ <;>
      rcases b with _ | ⟨y, _ | ⟨y', yy⟩⟩ <;> simp_all

#print axioms order_independent
#print axioms join_split
#print axioms valid_iff
#print axioms normalized
#print axioms candidate_iff
#print axioms exact_wins
#print axioms missing_iff
#print axioms found_iff
#print axioms ambiguous_iff
end Qualified
