import RustReadonly

namespace WarehouseText
open RustReadonly

abbrev Text := List Char

/-- Actions always consume the first character. The count is the number
    of *additional* characters before the next token or delimiter search.
    Comments and whitespace have no token kind. -/
inductive Action where
  | take (kind : Option Kind) (extra : Nat)
  | seek (kind : Option Kind) (extra : Nat) (marker : Text) (escape : Option Char)

def emit (k : Option Kind) (piece : Text) (ts : Tokens) : Tokens :=
  match k with
  | none => ts
  | some tag => ⟨tag,String.mk piece⟩ :: ts

def asciiSpace (c : Char) := [9,10,12,13,32].contains c.toNat

/-- Whitespace used by Rust str::trim, separate from u8::is_ascii_whitespace. -/
def trimSpace (c : Char) :=
  let n := c.toNat
  (9 ≤ n && n ≤ 13) || (8192 ≤ n && n ≤ 8202) ||
    [32,133,160,5760,8232,8233,8239,8287,12288].contains n

def ident (c : Char) := c.isAlpha || c.isDigit || c == '_'
def quoted (c : Char) := c == '\'' || c == '"'

end WarehouseText
