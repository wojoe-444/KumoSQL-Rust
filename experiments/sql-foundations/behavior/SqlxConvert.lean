/- GoogleSQL to Dataform conversion in kumosql-pipeline/src/to_sqlx/mod.rs.

   `convert` plans each decoded unit into actions, refuses when any unit or
   target is unsafe or ambiguous, then emits one file per action in order:
   a model's query has its FROM/JOIN paths that name an earlier model's
   target rewritten to `${ref(...)}`, an operation without a target gets a
   generated name outside every reserved model name, and each file depends
   on the previous one. The model starts after decoding, tokenization and
   statement classification: a unit's plan is an input (`plan`), a query is
   a token list whose table-position paths are already identified, and
   lower-casing, the allowed target characters and the generated base name
   are parameters. Rendering of config text and SQLX escaping are not
   modeled. -/
namespace SqlxConvert

abbrev Text := List Char

/-- A query token: plain text, a dotted path (with whether it follows FROM or
    JOIN outside EXTRACT and is not a function call), or an inserted ref. -/
inductive Tok where
  | text (t : Text)
  | path (parts : List Text) (table : Bool)
  | ref (parts : List Text)
  deriving DecidableEq

/-- An action. An empty target is an operation that writes no declared table. -/
structure Action where
  target : List Text
  ops : Bool
  query : List Tok
  deriving DecidableEq

structure File where
  index : Nat
  target : List Text
  ops : Bool
  query : List Tok
  dep : Option (List Text)
  deriving DecidableEq

def joinDot : List Text → Text
  | [] => []
  | [p] => p
  | p :: ps => p ++ '.' :: joinDot ps

/-- The parameters: lower-casing, allowed target characters and the base of a
    generated operation name for an action index. -/
structure Names where
  lower : Text → Text
  allowed : Char → Bool
  base : Nat → Text

/-- `references`: replace each table-position dotted path naming an available
    target by a ref. Everything else is kept. -/
def references (avail : List Text) (q : List Tok) : List Tok :=
  q.map fun t => match t with
    | .path ps true => if 2 ≤ ps.length ∧ joinDot ps ∈ avail then .ref ps else t
    | t => t

def unref : Tok → Tok
  | .ref ps => .path ps true
  | t => t

def NoRefs (q : List Tok) : Prop := ∀ ps, Tok.ref ps ∉ q

/-- Rewriting changes only ref spellings: erasing the refs restores the query. -/
theorem references_restore (avail : List Text) (q : List Tok) (h : NoRefs q) :
    (references avail q).map unref = q := by
  unfold references
  rw [List.map_map]
  conv => rhs; rw [← List.map_id q]
  apply List.map_congr_left
  intro t mt
  cases t with
  | text => rfl
  | ref ps => exact absurd mt (h ps)
  | path ps tb =>
    cases tb with
    | false => rfl
    | true =>
      simp only [Function.comp]
      split <;> rfl

/-- Every inserted ref names an available target. -/
theorem references_avail (avail : List Text) (q : List Tok) (h : NoRefs q) (ps : List Text)
    (m : Tok.ref ps ∈ references avail q) : joinDot ps ∈ avail ∧ 2 ≤ ps.length := by
  unfold references at m
  obtain ⟨t, mt, e⟩ := List.mem_map.mp m
  cases t with
  | text => cases e
  | ref qs => exact absurd mt (h qs)
  | path qs tb =>
    cases tb with
    | false => cases e
    | true =>
      simp only at e
      split at e
      · rename_i c
        cases e
        exact ⟨c.2, c.1⟩
      · cases e

/-! ### Target validation -/

def validTarget (n : Names) (t : List Text) : Bool :=
  1 ≤ t.length && t.length ≤ 3 && t.all fun p => !p.isEmpty && p.all n.allowed

/-- The target loop of `convert`: shape, then case-insensitive uniqueness. -/
def checkTargets (n : Names) (seen : List Text) : List Action → Bool
  | [] => true
  | a :: as =>
    if a.target.isEmpty then checkTargets n seen as
    else validTarget n a.target && !seen.contains (n.lower (joinDot a.target)) &&
      checkTargets n (n.lower (joinDot a.target) :: seen) as

/-- `reserved`: the lower-cased last part of every declared target. -/
def reserved (n : Names) (as : List Action) : List Text :=
  as.filterMap fun a => a.target.getLast?.map n.lower

/-- Append `_` until the name is not reserved (fuel bounds the Rust loop). -/
def pad (r : List Text) (name : Text) : Nat → Text
  | 0 => name
  | fuel + 1 => if name ∈ r then pad r (name ++ ['_']) fuel else name

def maxLen (r : List Text) : Nat := (r.map List.length).foldr max 0

theorem le_maxLen {r : List Text} {x : Text} (m : x ∈ r) : x.length ≤ maxLen r := by
  induction r with
  | nil => cases m
  | cons y ys ih =>
    simp only [maxLen, List.map_cons, List.foldr_cons] at ih ⊢
    rcases List.mem_cons.mp m with rfl | m
    · exact Nat.le_max_left _ _
    · exact Nat.le_trans (ih m) (Nat.le_max_right _ _)

/-- A padded name is never reserved once the fuel exceeds every reserved length. -/
theorem pad_free (r : List Text) (name : Text) (fuel : Nat) (enough : maxLen r < fuel + name.length) :
    pad r name fuel ∉ r := by
  induction fuel generalizing name with
  | zero =>
    intro m
    have := le_maxLen m
    simp only [pad] at this
    omega
  | succ fuel ih =>
    simp only [pad]
    split
    · rename_i h
      apply ih
      have := le_maxLen h
      simp only [List.length_append, List.length_cons, List.length_nil] at *
      omega
    · assumption

theorem pad_shape (r : List Text) (name : Text) (fuel : Nat) :
    ∃ k, pad r name fuel = name ++ List.replicate k '_' := by
  induction fuel generalizing name with
  | zero => exact ⟨0, by simp [pad]⟩
  | succ fuel ih =>
    simp only [pad]
    split
    · obtain ⟨k, e⟩ := ih (name ++ ['_'])
      exact ⟨k + 1, by rw [e, List.append_assoc, List.replicate_succ]; rfl⟩
    · exact ⟨0, by simp⟩

/-! ### Emission -/

/-- The emission loop: available targets, the previous dependency and the
    one-based index carried from action to action. -/
def emit (n : Names) (r : List Text) (fuel : Nat) :
    Nat → List Text → Option (List Text) → List Action → List File
  | _, _, _, [] => []
  | i, avail, prev, a :: as =>
    let q := if a.ops then a.query else references avail a.query
    let avail' := if a.ops then avail else joinDot a.target :: avail
    let target := if a.target.isEmpty then [pad r (n.base i) fuel] else a.target
    ⟨i, target, a.ops, q, prev⟩ :: emit n r fuel (i + 1) avail' (some target) as

/-- `convert` after planning: nothing, an error, or every file. -/
def convert (n : Names) (as : List Action) : Option (List File) :=
  if as.isEmpty then none
  else if !checkTargets n [] as then none
  else
    let r := reserved n as
    some (emit n r (maxLen r + 1) 1 [] none as)

/-- `convert` over units: the first unit that fails to plan refuses the whole
    input, so no file is ever produced for part of it. -/
def convertUnits {U : Type} (plan : U → Option (List Action)) (n : Names) (us : List U) :
    Option (List File) :=
  (us.mapM plan).bind fun groups => convert n groups.flatten

theorem atomic {U : Type} (plan : U → Option (List Action)) (n : Names) (us : List U)
    (u : U) (mu : u ∈ us) (bad : plan u = none) : convertUnits plan n us = none := by
  unfold convertUnits
  have : us.mapM plan = none := by
    induction us with
    | nil => cases mu
    | cons x xs ih =>
      rcases List.mem_cons.mp mu with rfl | m
      · simp [List.mapM_cons, bad]
      · simp only [List.mapM_cons]
        rw [ih m]
        cases plan x <;> rfl
  rw [this]
  rfl

theorem emit_length (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (avail : List Text)
    (prev : Option (List Text)) (as : List Action) :
    (emit n r fuel i avail prev as).length = as.length := by
  induction as generalizing i avail prev with
  | nil => rfl
  | cons a as ih => simp [emit, ih]

/-- Files come in action order with consecutive indexes from `i`, and each
    depends on the target of the file before it. -/
theorem emit_order (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (avail : List Text)
    (prev : Option (List Text)) (as : List Action) :
    let fs := emit n r fuel i avail prev as
    fs.map File.index = List.range' i as.length ∧
    fs.map File.dep = (prev :: (fs.map fun f => some f.target)).take as.length ∧
    fs.map File.ops = as.map Action.ops := by
  induction as generalizing i avail prev with
  | nil => simp [emit]
  | cons a as ih =>
    obtain ⟨hi, hd, ho⟩ := ih (i + 1) (if a.ops then avail else joinDot a.target :: avail)
      (some (if a.target.isEmpty then [pad r (n.base i) fuel] else a.target))
    simp only [emit, List.map_cons, List.length_cons, List.range'_succ, List.take_succ_cons,
      List.cons.injEq, true_and] at hi hd ho ⊢
    refine ⟨hi, ?_, ho⟩
    rw [hd]

/-- Every ref inserted into the file at position `k` names the target of a
    model (not an operation) strictly before it, or a target available on
    entry: references are scoped to prior targets and never to the model itself. -/
theorem refs_scoped (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (avail : List Text)
    (prev : Option (List Text)) (as : List Action) (clean : ∀ a ∈ as, NoRefs a.query)
    (k : Nat) (f : File) (hf : (emit n r fuel i avail prev as)[k]? = some f)
    (ps : List Text) (m : Tok.ref ps ∈ f.query) :
    joinDot ps ∈ avail ∨ ∃ a ∈ as.take k, a.ops = false ∧ joinDot a.target = joinDot ps := by
  induction as generalizing i avail prev k with
  | nil => simp [emit] at hf
  | cons a as ih =>
    cases k with
    | zero =>
      simp only [emit, List.getElem?_cons_zero, Option.some.injEq] at hf
      subst hf
      simp only at m
      split at m
      · exact absurd m (clean a (.head _) ps)
      · exact Or.inl (references_avail avail a.query (clean a (.head _)) ps m).1
    | succ k =>
      simp only [emit, List.getElem?_cons_succ] at hf
      rcases ih _ _ _ (fun b mb => clean b (.tail _ mb)) k hf with h | ⟨b, mb, bo, bt⟩
      · split at h
        · exact Or.inl h
        · rename_i ho
          rcases List.mem_cons.mp h with e | h
          · exact Or.inr ⟨a, by simp, by simpa using ho, e.symm⟩
          · exact Or.inl h
      · exact Or.inr ⟨b, by simp [mb], bo, bt⟩

/-- Generated names keep their action's base and only append underscores. -/
theorem generated_name (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (avail : List Text)
    (prev : Option (List Text)) (as : List Action) (k : Nat) (f : File)
    (hf : (emit n r fuel i avail prev as)[k]? = some f) (a : Action) (ha : as[k]? = some a) :
    (a.target.isEmpty = false → f.target = a.target) ∧
    (a.target.isEmpty = true → f.target = [pad r (n.base (i + k)) fuel]) := by
  induction as generalizing i avail prev k with
  | nil => simp at ha
  | cons b bs ih =>
    cases k with
    | zero =>
      simp only [emit, List.getElem?_cons_zero, Option.some.injEq] at hf ha
      subst hf ha
      constructor <;> intro h <;> simp [h]
    | succ k =>
      simp only [emit, List.getElem?_cons_succ] at hf ha
      have := ih (i + 1) _ _ k hf ha
      simpa [Nat.add_assoc, Nat.add_comm 1 k] using this

/-! ### Unique identities -/

theorem strip_underscores (x y : Text) (a b : Nat)
    (hx : x.getLast? ≠ some '_') (hy : y.getLast? ≠ some '_')
    (e : x ++ List.replicate a '_' = y ++ List.replicate b '_') : x = y ∧ a = b := by
  induction a generalizing b with
  | zero =>
    cases b with
    | zero => simpa using e
    | succ b =>
      exfalso
      apply hx
      simp only [List.replicate_zero, List.append_nil] at e
      rw [e]
      simp [List.replicate_succ', List.getLast?_append]
  | succ a ih =>
    cases b with
    | zero =>
      exfalso
      apply hy
      simp only [List.replicate_zero, List.append_nil] at e
      rw [← e]
      simp [List.replicate_succ', List.getLast?_append]
    | succ b =>
      rw [List.replicate_succ', List.replicate_succ', ← List.append_assoc,
        ← List.append_assoc] at e
      have := List.append_inj_left' e rfl
      obtain ⟨h1, h2⟩ := ih b this
      exact ⟨h1, by omega⟩

/-- The identity Dataform compares: the lower-cased dotted target. -/
def identity (n : Names) (t : List Text) : Text := n.lower (joinDot t)

/-- Premises on the name parameters that Rust's formatting provides: a
    generated base is lower-case, has no dot, does not end in `_`, appending
    underscores keeps it lower-case, distinct indexes give distinct bases, and
    lower-casing keeps the dots of a multi-part target. -/
structure BaseOk (n : Names) : Prop where
  lower_pad : ∀ i k, n.lower (n.base i ++ List.replicate k '_') = n.base i ++ List.replicate k '_'
  no_dot : ∀ i k, '.' ∉ n.base i ++ List.replicate k '_'
  last : ∀ i, (n.base i).getLast? ≠ some '_'
  injective : ∀ i j, n.base i = n.base j → i = j
  lower_dot : ∀ t : List Text, 2 ≤ t.length → '.' ∈ n.lower (joinDot t)

/-- Accepted declared targets are well-formed and their identities pairwise
    distinct, so no two models write the same table. -/
theorem checkTargets_spec (n : Names) (seen : List Text) (as : List Action)
    (h : checkTargets n seen as = true) :
    (∀ a ∈ as, a.target.isEmpty = false → validTarget n a.target = true) ∧
    ((as.filter fun a => !a.target.isEmpty).map fun a => identity n a.target).Nodup ∧
    (∀ a ∈ as, a.target.isEmpty = false → identity n a.target ∉ seen) := by
  induction as generalizing seen with
  | nil => simp
  | cons c cs ih =>
    unfold checkTargets at h
    by_cases ce : c.target.isEmpty = true
    · rw [if_pos ce] at h
      obtain ⟨v, nd, s⟩ := ih seen h
      refine ⟨fun a ma ne => ?_, by simpa [List.filter_cons, ce] using nd, fun a ma ne => ?_⟩
      · rcases List.mem_cons.mp ma with rfl | ma
        · simp [ce] at ne
        · exact v a ma ne
      · rcases List.mem_cons.mp ma with rfl | ma
        · simp [ce] at ne
        · exact s a ma ne
    · rw [if_neg ce] at h
      simp only [Bool.and_eq_true, Bool.not_eq_true', List.contains_eq_mem,
        decide_eq_false_iff_not] at h
      obtain ⟨⟨vc, nc⟩, rest⟩ := h
      obtain ⟨v, nd, s⟩ := ih _ rest
      have ce' : c.target.isEmpty = false := by simpa using ce
      refine ⟨fun a ma ne => ?_, ?_, fun a ma ne => ?_⟩
      · rcases List.mem_cons.mp ma with rfl | ma
        · exact vc
        · exact v a ma ne
      · simp only [List.filter_cons, ce', Bool.not_false, if_true, List.map_cons,
          List.nodup_cons]
        refine ⟨fun m => ?_, nd⟩
        obtain ⟨a, ma, e⟩ := List.mem_map.mp m
        obtain ⟨ma, ne⟩ := List.mem_filter.mp ma
        exact s a ma (by simpa using ne) (List.mem_cons.mpr (Or.inl e))
      · rcases List.mem_cons.mp ma with rfl | ma
        · exact nc
        · exact fun hs => s a ma ne (List.mem_cons_of_mem _ hs)

/-- Two generated operation names of different actions never coincide, and a
    generated name is never the identity of a declared target. -/
theorem generated_distinct (n : Names) (ok : BaseOk n) (r : List Text) (fuel : Nat)
    (i j : Nat) (ne : i ≠ j) :
    pad r (n.base i) fuel ≠ pad r (n.base j) fuel := by
  obtain ⟨a, ea⟩ := pad_shape r (n.base i) fuel
  obtain ⟨b, eb⟩ := pad_shape r (n.base j) fuel
  rw [ea, eb]
  intro e
  exact ne (ok.injective i j (strip_underscores _ _ a b (ok.last i) (ok.last j) e).1)

theorem generated_not_declared (n : Names) (ok : BaseOk n) (r : List Text) (fuel i : Nat)
    (enough : maxLen r < fuel + (n.base i).length) (t : List Text) (ne : t ≠ [])
    (hr : ∀ p, t.getLast? = some p → n.lower p ∈ r) :
    identity n [pad r (n.base i) fuel] ≠ identity n t := by
  have free := pad_free r (n.base i) fuel enough
  obtain ⟨k, ek⟩ := pad_shape r (n.base i) fuel
  unfold identity
  intro e
  simp only [joinDot] at e
  rw [ek, ok.lower_pad] at e
  match t, ne, hr, e with
  | [p], _, hr, e =>
    apply free
    rw [ek]
    simp only [joinDot] at e
    rw [e]
    exact hr p rfl
  | p :: q :: rest, _, _, e =>
    have dot := ok.lower_dot (p :: q :: rest) (by simp)
    rw [← e] at dot
    exact ok.no_dot i k dot

/-- The target each file receives. -/
def targets (n : Names) (r : List Text) (fuel : Nat) : Nat → List Action → List (List Text)
  | _, [] => []
  | i, a :: as => (if a.target.isEmpty then [pad r (n.base i) fuel] else a.target) ::
      targets n r fuel (i + 1) as

theorem emit_targets (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (avail : List Text)
    (prev : Option (List Text)) (as : List Action) :
    (emit n r fuel i avail prev as).map File.target = targets n r fuel i as := by
  induction as generalizing i avail prev with
  | nil => rfl
  | cons a as ih => simp [emit, targets, ih]

theorem mem_targets (n : Names) (r : List Text) (fuel : Nat) (i : Nat) (as : List Action)
    (x : List Text) (m : x ∈ targets n r fuel i as) :
    (∃ b ∈ as, b.target.isEmpty = false ∧ x = b.target) ∨
    ∃ k, i ≤ k ∧ x = [pad r (n.base k) fuel] := by
  induction as generalizing i with
  | nil => cases m
  | cons a as ih =>
    simp only [targets, List.mem_cons] at m
    rcases m with rfl | m
    · by_cases e : a.target.isEmpty = true
      · rw [if_pos e]; exact Or.inr ⟨i, Nat.le_refl _, rfl⟩
      · rw [if_neg e]; exact Or.inl ⟨a, .head _, by simpa using e, rfl⟩
    · rcases ih (i + 1) m with ⟨b, mb, eb, rfl⟩ | ⟨k, hk, rfl⟩
      · exact Or.inl ⟨b, .tail _ mb, eb, rfl⟩
      · exact Or.inr ⟨k, by omega, rfl⟩

theorem identity_generated (n : Names) (ok : BaseOk n) (r : List Text) (fuel i : Nat) :
    identity n [pad r (n.base i) fuel] = pad r (n.base i) fuel := by
  obtain ⟨k, ek⟩ := pad_shape r (n.base i) fuel
  simp only [identity, joinDot]
  rw [ek, ok.lower_pad]

/-- Every emitted target has its own identity. -/
theorem targets_unique (n : Names) (ok : BaseOk n) (r : List Text) (fuel i : Nat)
    (as : List Action)
    (decl : ((as.filter fun a => !a.target.isEmpty).map fun a => identity n a.target).Nodup)
    (res : ∀ a ∈ as, ∀ p, a.target.getLast? = some p → n.lower p ∈ r)
    (enough : ∀ j, maxLen r < fuel + (n.base j).length) :
    ((targets n r fuel i as).map (identity n)).Nodup := by
  induction as generalizing i with
  | nil => simp [targets]
  | cons a as ih =>
    simp only [targets, List.map_cons, List.nodup_cons]
    by_cases ae : a.target.isEmpty = true
    · simp only [List.filter_cons, ae, Bool.not_true, Bool.false_eq_true, if_false] at decl
      rw [if_pos ae]
      refine ⟨fun m => ?_, ih (i + 1) decl (fun b mb => res b (.tail _ mb))⟩
      obtain ⟨x, mx, ex⟩ := List.mem_map.mp m
      rcases mem_targets n r fuel (i + 1) as x mx with ⟨b, mb, eb, rfl⟩ | ⟨k, hk, rfl⟩
      · exact generated_not_declared n ok r fuel i (enough i) b.target (by simpa using eb)
          (res b (.tail _ mb)) ex.symm
      · rw [identity_generated n ok, identity_generated n ok] at ex
        exact generated_distinct n ok r fuel k i (by omega) ex
    · have ae' : a.target.isEmpty = false := by simpa using ae
      simp only [List.filter_cons, ae', Bool.not_false, if_true, List.map_cons,
        List.nodup_cons] at decl
      rw [if_neg ae]
      refine ⟨fun m => ?_, ih (i + 1) decl.2 (fun b mb => res b (.tail _ mb))⟩
      obtain ⟨x, mx, ex⟩ := List.mem_map.mp m
      rcases mem_targets n r fuel (i + 1) as x mx with ⟨b, mb, eb, rfl⟩ | ⟨k, _, rfl⟩
      · exact decl.1 (List.mem_map.mpr ⟨b, List.mem_filter.mpr ⟨mb, by simp [eb]⟩, ex⟩)
      · exact generated_not_declared n ok r fuel k (enough k) a.target (by simpa using ae')
          (res a (.head _)) ex

/-- A successful conversion gives every file a distinct Dataform identity. -/
theorem convert_unique (n : Names) (ok : BaseOk n) (as : List Action) (fs : List File)
    (h : convert n as = some fs) : (fs.map fun f => identity n f.target).Nodup := by
  unfold convert at h
  split at h
  · cases h
  split at h
  · cases h
  rename_i checked
  simp only [Option.some.injEq] at h
  subst h
  have spec := checkTargets_spec n [] as (by simpa using checked)
  have : (fs : List File) → (fs.map fun f => identity n f.target) =
      (fs.map File.target).map (identity n) := fun fs => by simp [List.map_map, Function.comp]
  rw [this, emit_targets]
  apply targets_unique n ok _ _ 1 as spec.2.1
  · intro a ma p hp
    exact List.mem_filterMap.mpr ⟨a, ma, by simp [hp]⟩
  · intro j
    omega

#print axioms references_restore
#print axioms atomic
#print axioms emit_order
#print axioms refs_scoped
#print axioms pad_free
#print axioms checkTargets_spec
#print axioms generated_distinct
#print axioms generated_not_declared
#print axioms convert_unique
end SqlxConvert
