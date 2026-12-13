/- Byte coordinates of a lexer diagnostic, using Lean's UTF-8 strings. -/
namespace LiteralSpans

private theorem positive (c : Char) : 0 < c.utf8Size := by
  unfold Char.utf8Size
  dsimp
  repeat' first | split | omega

private theorem advance (i : String.Pos) (c : Char) :
    (i + c).byteIdx = i.byteIdx + c.utf8Size := rfl

private theorem shift (i : String.Pos) (c : Char) (n : Nat) :
    i.byteIdx + (n + c.utf8Size) = (i + c).byteIdx + n := by
  rw [advance]
  omega

private theorem seek (pre rest : List Char) (i stop : String.Pos) :
    let start : String.Pos := ⟨i.byteIdx + String.utf8ByteSize.go pre⟩
    String.extract.go₁ (pre ++ rest) i start stop = String.extract.go₂ rest start stop := by
  induction pre generalizing i with
  | nil =>
    cases rest <;> simp [String.extract.go₁, String.extract.go₂, String.utf8ByteSize.go]
  | cons c cs ih =>
    have pos := positive c
    dsimp only
    rw [List.cons_append, String.extract.go₁, String.utf8ByteSize.go, if_neg]
    · rw [shift]
      exact ih (i + c)
    · intro eq
      have := congrArg String.Pos.byteIdx eq
      dsimp only at this
      omega

private theorem copy (body rest : List Char) (i : String.Pos) :
    String.extract.go₂ (body ++ rest) i ⟨i.byteIdx + String.utf8ByteSize.go body⟩ = body := by
  induction body generalizing i with
  | nil => cases rest <;> simp [String.extract.go₂, String.utf8ByteSize.go]
  | cons c cs ih =>
    have pos := positive c
    rw [List.cons_append, String.extract.go₂, String.utf8ByteSize.go, if_neg]
    · rw [shift, ih]
    · intro eq
      have := congrArg String.Pos.byteIdx eq
      dsimp only at this
      omega

/-- The UTF-8 offsets of any middle substring recover it exactly. -/
theorem slice (pre body rest : String) :
    (pre ++ body ++ rest).extract ⟨pre.utf8ByteSize⟩
      ⟨pre.utf8ByteSize + body.utf8ByteSize⟩ = body := by
  cases pre with | mk pre =>
  cases body with | mk body =>
  cases rest with | mk rest =>
  change (String.mk ((pre ++ body) ++ rest)).extract ⟨String.utf8ByteSize.go pre⟩
    ⟨String.utf8ByteSize.go pre + String.utf8ByteSize.go body⟩ = _
  rw [List.append_assoc, String.extract]
  split
  · cases body with
    | nil => rfl
    | cons c cs =>
      have := positive c
      rename_i bad
      dsimp only at bad
      rw [String.utf8ByteSize.go] at bad
      omega
  · have h := seek pre (body ++ rest) 0
      ⟨String.utf8ByteSize.go pre + String.utf8ByteSize.go body⟩
    simp only [show (0 : String.Pos).byteIdx = 0 from rfl, Nat.zero_add] at h
    rw [h]
    exact congrArg String.mk (copy body rest ⟨String.utf8ByteSize.go pre⟩)

/-- The diagnostic includes the backslash and the entire next character. -/
theorem invalid_escape (pre rest : String) (c : Char) :
    let bad := String.mk ['\\', c]
    (pre ++ bad ++ rest).extract ⟨pre.utf8ByteSize⟩
      ⟨pre.utf8ByteSize + 1 + c.utf8Size⟩ = bad := by
  have eq : (String.mk ['\\', c]).utf8ByteSize = 1 + c.utf8Size := by
    have slash : '\\'.utf8Size = 1 := by decide
    simp [String.utf8ByteSize, String.utf8ByteSize.go, slash, Nat.add_comm]
  rw [Nat.add_assoc, ← eq]
  exact slice _ _ _

#print axioms slice
#print axioms invalid_escape
end LiteralSpans
