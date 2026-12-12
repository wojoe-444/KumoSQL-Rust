import Join

namespace JoinTrial

def countStar {α : Type} (rows : List α) := rows.length

def countKey (keys : List Key) := (keys.filterMap id).length

def addKey : Key → List Nat → List Nat
  | none, seen => seen
  | some key, seen => seen.insert key

def distinctKeys (keys : List Key) := keys.foldr addKey []

def countDistinct (keys : List Key) := (distinctKeys keys).length

variable {children : List Key} {parents : List Parent}

theorem countStarLeftToInner (covered : Covered children parents) :
    countStar (leftJoin children parents) = countStar (innerJoin children parents) := by
  rw [leftToInner covered]

theorem countStarChildOnly (rows : List Joined) :
    countStar (childOnly rows) = countStar rows := List.length_map Prod.fst

theorem countStarRemoveLeft (bound : AtMostOne children parents) :
    countStar (leftJoin children parents) = countStar children := by
  rw [← countStarChildOnly, removeLeft bound]

theorem countStarRemoveInner (single : ExactlyOne children parents) :
    countStar (innerJoin children parents) = countStar children := by
  rw [← countStarChildOnly, removeInner single]

theorem distinctKeysSpec (keys : List Key) :
    (distinctKeys keys).Nodup ∧ (∀ key, key ∈ distinctKeys keys ↔ some key ∈ keys) := by
  induction keys with
  | nil => simp [distinctKeys]
  | cons child rest ih =>
    change (addKey child (distinctKeys rest)).Nodup ∧
      (∀ key, key ∈ addKey child (distinctKeys rest) ↔ some key ∈ child :: rest)
    cases child with
    | none => simp [addKey, ih.1, ih.2]
    | some value =>
      constructor
      · by_cases present : value ∈ distinctKeys rest
        · rw [addKey, List.insert_of_mem present]; exact ih.1
        · rw [addKey, List.insert_of_not_mem present]; exact List.nodup_cons.mpr ⟨present, ih.1⟩
      · simp [addKey, ih.2]

theorem countDistinctNull (keys : List Key) :
    countDistinct (none :: keys) = countDistinct keys := rfl

theorem foldLeftRows (child : Key) (parents : List Parent) (seen : List Nat) :
    (childOnly (leftRows child parents)).foldr addKey seen = addKey child seen := by
  unfold childOnly leftRows innerRows
  cases hits child parents with
  | nil => rfl
  | cons first more =>
    simp only [List.map_cons, List.map_map, Function.comp_def, List.foldr_cons]
    induction more with
    | nil => rfl
    | cons parent rest ih =>
      rw [List.map_cons, List.foldr_cons, ih]
      cases child with
      | none => rfl
      | some key => exact List.insert_of_mem List.mem_insert_self

theorem countDistinctRemoveLeft (children : List Key) (parents : List Parent) :
    countDistinct (childOnly (leftJoin children parents)) = countDistinct children := by
  apply congrArg List.length
  induction children with
  | nil => rfl
  | cons child rest ih =>
    change distinctKeys (childOnly (leftRows child parents ++ leftJoin rest parents)) =
      distinctKeys (child :: rest)
    unfold distinctKeys childOnly at *
    rw [List.map_append, List.foldr_append, ih, List.foldr_cons]
    exact foldLeftRows child parents _

theorem duplicateWitness :
    let children := [some 0]
    let parents : List Parent := [⟨some 0, true⟩, ⟨some 0, true⟩]
    ¬ AtMostOne children parents ∧
    countStar (leftJoin children parents) = 2 ∧ countStar children = 1 ∧
    countDistinct (childOnly (leftJoin children parents)) = 1 ∧ countDistinct children = 1 := by
  refine ⟨fun bound => ?_, rfl, rfl, rfl, rfl⟩
  exact Nat.not_succ_le_self 1 (bound (some 0) List.mem_cons_self)

theorem nullWitness :
    let keys := childOnly (leftJoin [none] [⟨none, true⟩])
    countStar keys = 1 ∧ countKey keys = 0 ∧ countDistinct keys = 0 := by
  exact ⟨rfl, rfl, rfl⟩

#print axioms countStarLeftToInner
#print axioms countStarChildOnly
#print axioms countStarRemoveLeft
#print axioms countStarRemoveInner
#print axioms distinctKeysSpec
#print axioms countDistinctNull
#print axioms foldLeftRows
#print axioms countDistinctRemoveLeft
#print axioms duplicateWitness
#print axioms nullWitness

end JoinTrial
