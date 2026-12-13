import WarehouseInput

/- Generated from kumosql-bq/src/sql_validation.rs with --warehouse.
   Scalar positions abstract UTF-8 byte positions. Delimiters are ASCII. -/
namespace WarehouseText
open RustReadonly

def literal (q : Char) (xs : Text) (offset : Nat) : Action :=
  if [q,q].isPrefixOf xs then .seek (some .str) (offset + 2) [q,q,q] (some (Char.ofNat 92))
  else .seek (some .str) offset [q] (some (Char.ofNat 92))

def wordAction (c : Char) (cs : Text) : Action :=
  let n := (cs.takeWhile ident).length
  let w := String.mk (c :: cs.take n)
  match cs.drop n with
  | q :: xs =>
      if quoted q && ["r","b","rb","br"].contains w.toLower then literal q xs (n + 1)
      else .take (some .word) n
  | [] => .take (some .word) n

def action (c : Char) (cs : Text) : Action :=
  if asciiSpace c then .take none 0
  else if c == (Char.ofNat 35) || (c == (Char.ofNat 45) && cs.head? == some (Char.ofNat 45)) then
    .take none (min cs.length ((cs.takeWhile (fun x => x != (Char.ofNat 10))).length + 1))
  else if c == (Char.ofNat 47) && cs.head? == some (Char.ofNat 42) then .seek none 1 [Char.ofNat 42,Char.ofNat 47] none
  else if quoted c then literal c cs 0
  else if c == (Char.ofNat 96) then .seek (some .quoted) 0 [(Char.ofNat 96)] (some (Char.ofNat 92))
  else if c.isAlpha || c == '_' then wordAction c cs
  else if c.isDigit then .take (some .number) (cs.takeWhile (fun x => ident x || x == (Char.ofNat 46))).length
  else .take (some .symbol) 0

def seek (mark : Text) (esc : Option Char) : Text → Option Nat
  | [] => none
  | c :: cs =>
    if esc == some c then
      match cs with
      | [] => none
      | _ :: rest => (seek mark esc rest).map (2 + ·)
    else if mark.isPrefixOf (c :: cs) then some mark.length
    else (seek mark esc cs).map (1 + ·)

def width (cs : Text) : Action → Option (Option Kind × Nat)
  | .take k n => some (k,n)
  | .seek k n mark esc => (seek mark esc (cs.drop n)).map (fun m => (k,n + m))

def loop : Nat → Text → Option Tokens
  | _, [] => some []
  | 0, _ :: _ => none
  | fuel+1, c :: cs => do
    let (k,n) ← width cs (action c cs)
    let rest ← loop fuel (cs.drop n)
    return emit k (c :: cs.take n) rest

def lex (s : String) := loop s.length s.toList

def validateText (s : String) (limit : Nat) :=
  warehouse s.length limit (!(s.toList.all trimSpace)) (lex s)

def validateDefault (s : String) := validateText s 20000

end WarehouseText
