/- Script header and statement boundaries after scripts::lex. Quoted tokens
   are single atoms. A keyword is the requested THEN, DO or WHEN. -/
namespace ScriptCut

inductive Token where
  | atom | lparen | rparen | caseWord | endWord | keyword | semi
  deriving DecidableEq

inductive Mode where
  | header | untilEnd | simple (inside : Bool)
  deriving DecidableEq

structure Depth where
  parens : Nat
  cases : Nat
  deriving DecidableEq

def zero : Depth := ⟨0,0⟩

def advance (d : Depth) : Token → Depth
  | .lparen => ⟨d.parens+1,d.cases⟩
  | .rparen => ⟨d.parens-1,d.cases⟩
  | .caseWord => ⟨d.parens,d.cases+1⟩
  | .endWord => ⟨d.parens,d.cases-1⟩
  | _ => d

def boundary (m : Mode) (d : Depth) : Token → Bool
  | .semi => match m with
    | .simple _ => true
    | _ => d.parens == 0
  | .keyword => m == .header && d == zero
  | .endWord => (m == .untilEnd || m == .simple true) && d == zero
  | _ => false

def scan (m : Mode) (d : Depth) : List Token → Nat
  | [] => 0
  | x :: xs => if boundary m d x then 0 else (scan m (advance d x) xs) + 1

theorem bounded (m : Mode) (d : Depth) (xs : List Token) :
    scan m d xs ≤ xs.length := by
  induction xs generalizing d with
  | nil => exact Nat.le_refl _
  | cons x xs ih =>
    simp only [scan,List.length_cons]
    split
    · exact Nat.zero_le _
    · exact Nat.succ_le_succ (ih _)

/-- Every decomposition of the prefix has a non-delimiting next token. -/
def clear (m : Mode) (d : Depth) (xs : List Token) : Prop :=
  ∀ a x b, xs = a ++ x :: b → boundary m (a.foldl advance d) x = false

theorem clear_cons (m : Mode) (d : Depth) (x : Token) (xs : List Token) :
    clear m d (x :: xs) ↔ boundary m d x = false ∧ clear m (advance d x) xs := by
  constructor
  · intro h
    exact ⟨h [] x xs rfl, fun a y b eq => h (x :: a) y b (by simp [eq])⟩
  · rintro ⟨first,rest⟩ a y b eq
    cases a with
    | nil =>
      simp only [List.nil_append,List.cons.injEq] at eq
      exact eq.1 ▸ first
    | cons z zs =>
      simp only [List.cons_append,List.cons.injEq] at eq
      obtain ⟨rfl,eq⟩ := eq
      exact rest zs y b eq

def stopped (m : Mode) (d : Depth) : List Token → Prop
  | [] => True
  | x :: _ => boundary m d x = true

theorem first (m : Mode) (d : Depth) (a b : List Token) :
    scan m d (a ++ b) = a.length ↔ clear m d a ∧ stopped m (a.foldl advance d) b := by
  induction a generalizing d with
  | nil =>
    have h : clear m d [] := by
      intro a x b eq
      simp at eq
    cases b <;> simp [h,scan,stopped]
  | cons x xs ih =>
    simp only [List.cons_append,List.length_cons,List.foldl_cons,scan,clear_cons]
    cases h : boundary m d x <;> simp [ih]

/-- A consumed header separator is an actual token. At EOF the
    cursor stays on the exclusive upper bound. -/
def through (m : Mode) (xs : List Token) : Nat :=
  let n := scan m zero xs
  if n < xs.length then n + 1 else n

theorem through_bounds (m : Mode) (xs : List Token) :
    scan m zero xs ≤ through m xs ∧ through m xs ≤ xs.length := by
  have := bounded m zero xs
  simp only [through]
  split <;> omega

theorem eof (m : Mode) (xs : List Token) :
    clear m zero xs ↔ scan m zero xs = xs.length ∧ through m xs = xs.length := by
  have h := first m zero xs []
  simp only [List.append_nil,stopped,and_true] at h
  rw [← h]
  exact ⟨fun eq => ⟨eq,by simp [through,eq]⟩,And.left⟩

theorem separator (m : Mode) (prefixTokens suffix : List Token) (x : Token)
    (h : clear m zero prefixTokens)
    (atCut : boundary m (prefixTokens.foldl advance zero) x = true) :
    through m (prefixTokens ++ x :: suffix) = prefixTokens.length + 1 := by
  have eq := (first m zero prefixTokens (x :: suffix)).mpr ⟨h,atCut⟩
  simp [through,eq]

theorem body_semicolon (inside : Bool) (d : Depth) (xs : List Token) :
    scan (.simple inside) d (.semi :: xs) = 0 := rfl

theorem nested_end (m : Mode) (p c : Nat) (xs : List Token) :
    scan m ⟨p,c+1⟩ (.endWord :: xs) = scan m ⟨p,c⟩ xs + 1 := by
  cases m <;> simp [scan,boundary,zero,advance]

theorem header_keyword (d : Depth) (xs : List Token) :
    scan .header d (.keyword :: xs) = 0 ↔ d = zero := by
  simp [scan,boundary]

/-- The statement span excludes its terminator. A semicolon is consumed.
    A stray block END at the very start also advances the recovery cursor. -/
def simple (inside : Bool) (xs : List Token) : Nat × Nat :=
  let n := scan (.simple inside) zero xs
  (n, if n < xs.length ∧ (n = 0 ∨ xs[n]? = some .semi) then n+1 else n)

theorem progress (inside : Bool) (xs : List Token) (nonempty : 0 < xs.length) :
    (simple inside xs).1 ≤ (simple inside xs).2 ∧
    0 < (simple inside xs).2 ∧ (simple inside xs).2 ≤ xs.length := by
  have := bounded (.simple inside) zero xs
  simp only [simple]
  split <;> omega

theorem consume_semi (inside : Bool) (a b : List Token) (h : clear (.simple inside) zero a) :
    simple inside (a ++ .semi :: b) = (a.length,a.length+1) := by
  have eq := (first (.simple inside) zero a (.semi :: b)).mpr ⟨h,rfl⟩
  simp [simple,eq]

theorem leave_end (a b : List Token) (h : clear (.simple true) zero a)
    (nonempty : 0 < a.length) (closed : a.foldl advance zero = zero) :
    simple true (a ++ .endWord :: b) = (a.length,a.length) := by
  have eq := (first (.simple true) zero a (.endWord :: b)).mpr ⟨h,by rw [closed]; rfl⟩
  simp [simple,eq,Nat.ne_of_gt nonempty]

/-- A balanced fragment can contain header keywords inside parentheses
    or CASE, and a semicolon may occur inside header parentheses. -/
inductive Fragment (m : Mode) : Bool → Bool → List Token → Prop
  | nil : Fragment m k p []
  | atom : Fragment m k p [.atom]
  | keyword (ok : k = true ∨ m ≠ .header) : Fragment m k p [.keyword]
  | semi (ok : m = .header ∨ m = .untilEnd) : Fragment m k true [.semi]
  | append : Fragment m k p a → Fragment m k p b → Fragment m k p (a ++ b)
  | parens : Fragment m true true a → Fragment m k p (.lparen :: a ++ [.rparen])
  | cases : Fragment m true p a → Fragment m k p (.caseWord :: a ++ [.endWord])

theorem transparent {m : Mode} {k p : Bool} {xs : List Token} (frag : Fragment m k p xs)
    (d : Depth) (tail : List Token) (nested : k = true → d ≠ zero)
    (parens : p = true → 0 < d.parens) :
    scan m d (xs ++ tail) = xs.length + scan m d tail := by
  induction frag generalizing d tail with
  | nil => simp
  | atom => simp [scan,boundary,advance,Nat.add_comm]
  | keyword ok =>
    rcases ok with rfl | h
    · simp [scan,boundary,advance,nested rfl,Nat.add_comm]
    · simp [scan,boundary,advance,h,Nat.add_comm]
  | semi ok =>
    have h := Nat.ne_of_gt (parens rfl)
    rcases ok with rfl | rfl <;> simp [scan,boundary,advance,h,Nat.add_comm]
  | append _ _ ih jh =>
    rw [List.append_assoc,ih _ _ nested parens,jh _ _ nested parens,List.length_append,Nat.add_assoc]
  | parens _ ih =>
    rcases d with ⟨a,b⟩
    simp only [List.cons_append,List.append_assoc,List.length_cons,
      List.length_append,List.length_nil]
    rw [scan,if_neg (by simp [boundary]),advance,ih _ _ (by simp [zero]) (by simp)]
    simp [scan,boundary,advance]
    omega
  | cases _ ih =>
    rcases d with ⟨a,b⟩
    simp only [List.cons_append,List.append_assoc,List.length_cons,
      List.length_append,List.length_nil]
    rw [scan,if_neg (by simp [boundary]),advance,ih ⟨a,b+1⟩ _ (by simp [zero]) parens]
    simp [scan,boundary,advance,zero]
    omega

theorem header_cut {xs : List Token} (h : Fragment .header false false xs) (tail : List Token) :
    scan .header zero (xs ++ .keyword :: tail) = xs.length := by
  rw [transparent h _ _ (by simp) (by simp)]
  simp [scan,boundary]

theorem until_cut {xs : List Token} (h : Fragment .untilEnd false false xs) (tail : List Token) :
    scan .untilEnd zero (xs ++ .endWord :: tail) = xs.length := by
  rw [transparent h _ _ (by simp) (by simp)]
  simp [scan,boundary]

/-- A block introducer has already been consumed. last_end can read the
    previous token after consuming a separator or reaching EOF. -/
theorem last_end (base : Nat) (started : 0 < base) (m : Mode) (xs : List Token) :
    base + through m xs - 1 < base + xs.length := by
  have := through_bounds m xs
  omega

#print axioms last_end
#print axioms transparent

#print axioms progress
#print axioms leave_end
#print axioms first
#print axioms through_bounds
#print axioms separator
#print axioms eof
end ScriptCut
