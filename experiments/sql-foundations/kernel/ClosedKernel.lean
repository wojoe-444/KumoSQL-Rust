/- Generated with --kernel crates/kumosql-prover/src/closed_kernel.rs. Do not edit: change the Rust and regenerate. -/
import KernelPrelude

set_option linter.unusedVariables false

inductive ClosedKernel.CType where
  | Int64 : ClosedKernel.CType
  | Bool : ClosedKernel.CType
  | Str : ClosedKernel.CType
  | Null : ClosedKernel.CType
deriving DecidableEq

inductive ClosedKernel.CValue where
  | Null : ClosedKernel.CValue
  | Bool : Bool → ClosedKernel.CValue
  | Int : Int64 → ClosedKernel.CValue
  | Str : String → ClosedKernel.CValue
deriving DecidableEq

def ClosedKernel.CValue.rank : ClosedKernel.CValue → Nat
  | .Null => 0
  | .Bool _ => 1
  | .Int _ => 2
  | .Str _ => 3

def ClosedKernel.CValue.rcmp (a b : ClosedKernel.CValue) : Ordering :=
  match a, b with
  | .Bool x0, .Bool y0 => (Rust.cmp x0 y0)
  | .Int x0, .Int y0 => (Rust.cmp x0 y0)
  | .Str x0, .Str y0 => (Rust.cmp x0 y0)
  | _, _ => compare (ClosedKernel.CValue.rank a) (ClosedKernel.CValue.rank b)

instance : Rust.Cmp ClosedKernel.CValue := ⟨ClosedKernel.CValue.rcmp⟩

inductive ClosedKernel.CBinOp where
  | Add : ClosedKernel.CBinOp
  | Sub : ClosedKernel.CBinOp
  | Mul : ClosedKernel.CBinOp
  | Eq : ClosedKernel.CBinOp
  | NotEq : ClosedKernel.CBinOp
  | Lt : ClosedKernel.CBinOp
  | LtEq : ClosedKernel.CBinOp
  | Gt : ClosedKernel.CBinOp
  | GtEq : ClosedKernel.CBinOp
  | And : ClosedKernel.CBinOp
  | Or : ClosedKernel.CBinOp
deriving DecidableEq

mutual
inductive ClosedKernel.CExpr where
  | Null : ClosedKernel.CExpr
  | Bool : Bool → ClosedKernel.CExpr
  | Int : Int64 → ClosedKernel.CExpr
  | Str : String → ClosedKernel.CExpr
  | Column : (List String) → ClosedKernel.CExpr
  | Neg : ClosedKernel.CExpr → ClosedKernel.CExpr
  | Not : ClosedKernel.CExpr → ClosedKernel.CExpr
  | IsNull : ClosedKernel.CExpr → Bool → ClosedKernel.CExpr
  | Binary : ClosedKernel.CExpr → ClosedKernel.CBinOp → ClosedKernel.CExpr → ClosedKernel.CExpr
end

deriving instance DecidableEq for ClosedKernel.CExpr

inductive ClosedKernel.CItem where
  | Expr : (Option String) → ClosedKernel.CExpr → ClosedKernel.CItem
  | Star : ClosedKernel.CItem
deriving DecidableEq

mutual
inductive ClosedKernel.CSource where
  | mk (alias : (Option String)) (query : ClosedKernel.CQuery) : ClosedKernel.CSource
inductive ClosedKernel.CSelect where
  | mk («from» : (List ClosedKernel.CSource)) (filter : (Option ClosedKernel.CExpr)) (items : (List ClosedKernel.CItem)) : ClosedKernel.CSelect
inductive ClosedKernel.CQuery where
  | Select : ClosedKernel.CSelect → ClosedKernel.CQuery
  | Paren : ClosedKernel.CQuery → ClosedKernel.CQuery
  | UnionAll : ClosedKernel.CQuery → ClosedKernel.CQuery → ClosedKernel.CQuery
end

-- No Lean equality for CSource, CSelect, CQuery: Lean cannot derive it for mutual inductives, so `==` on them does not elaborate.

def ClosedKernel.CSource.alias : ClosedKernel.CSource → (Option String)
  | ClosedKernel.CSource.mk x _ => x

def ClosedKernel.CSource.query : ClosedKernel.CSource → ClosedKernel.CQuery
  | ClosedKernel.CSource.mk _ x => x

def ClosedKernel.CSelect.«from» : ClosedKernel.CSelect → (List ClosedKernel.CSource)
  | ClosedKernel.CSelect.mk x _ _ => x

def ClosedKernel.CSelect.filter : ClosedKernel.CSelect → (Option ClosedKernel.CExpr)
  | ClosedKernel.CSelect.mk _ x _ => x

def ClosedKernel.CSelect.items : ClosedKernel.CSelect → (List ClosedKernel.CItem)
  | ClosedKernel.CSelect.mk _ _ x => x

structure ClosedKernel.TypeSource where
  alias : (Option String)
  cols : (List ((Option String) × ClosedKernel.CType))
deriving DecidableEq

structure ClosedKernel.RowSource where
  alias : (Option String)
  cols : (List ((Option String) × ClosedKernel.CValue))
deriving DecidableEq

abbrev ClosedKernel.Env := (List ClosedKernel.RowSource)

def ClosedKernel.named (name : (Option String)) (wanted : String) : Bool :=
  ((Rust.as_deref name) == (some wanted))

mutual
def ClosedKernel.query_names (q : ClosedKernel.CQuery) : (List (Option String)) :=
  match q with
  | ClosedKernel.CQuery.Select s =>
      (match s with
       | ClosedKernel.CSelect.mk «from» _ items =>
           let star := ClosedKernel.from_names «from»;
           Rust.collect (Rust.flat_map (Rust.iter items) (fun i =>
                   (match i with
                    | ClosedKernel.CItem.Expr name _ =>
                        [(Rust.clone name)]
                    | ClosedKernel.CItem.Star =>
                        Rust.clone star))))
  | ClosedKernel.CQuery.Paren inner =>
      ClosedKernel.query_names inner
  | ClosedKernel.CQuery.UnionAll left _ =>
      ClosedKernel.query_names left
termination_by structural q

def ClosedKernel.from_names («from» : (List ClosedKernel.CSource)) : (List (Option String)) :=
  match «from» with
  | [] =>
      []
  | first :: rest =>
      (match first with
       | ClosedKernel.CSource.mk _ query =>
           let head := ClosedKernel.query_names query;
           let tail := ClosedKernel.from_names rest;
           Rust.collect (Rust.chain (Rust.into_iter head) tail))
termination_by structural «from»

end

mutual
def ClosedKernel.from_aliases («from» : (List ClosedKernel.CSource)) : (List String) :=
  match «from» with
  | [] =>
      []
  | first :: rest =>
      let tail := ClosedKernel.from_aliases rest;
      (match first.alias with
       | some a =>
           Rust.collect (Rust.chain (Rust.into_iter [(Rust.clone a)]) tail)
       | none =>
           tail)
termination_by structural «from»

end

mutual
def ClosedKernel.all_distinct (names : (List String)) : Bool :=
  match names with
  | [] =>
      true
  | first :: rest =>
      ((!(Rust.contains rest first)) && (ClosedKernel.all_distinct rest))
termination_by structural names

end

def ClosedKernel.type_hits (s : ClosedKernel.TypeSource) (column : String) : (List ClosedKernel.CType) :=
  Rust.collect (Rust.map (Rust.filter (Rust.iter s.cols) (fun (n, _) =>
             ClosedKernel.named n column)) (fun (_, t) =>
          t))

def ClosedKernel.type_has_column (s : ClosedKernel.TypeSource) (column : String) : Bool :=
  Rust.any (Rust.iter s.cols) (fun (n, _) =>
       ClosedKernel.named n column)

def ClosedKernel.resolve_type (scope : (List ClosedKernel.TypeSource)) (parts : (List String)) : (Option ClosedKernel.CType) :=
  match parts with
  | [column] =>
      if Rust.any (Rust.iter scope) (fun s =>
              ClosedKernel.named s.alias column) then
        none
      else
        let hits : (List ClosedKernel.CType) := Rust.collect (Rust.flat_map (Rust.iter scope) (fun s =>
                  ClosedKernel.type_hits s column));
        (match (Rust.as_slice hits) with
         | [t] =>
             some t
         | _ =>
             none)
  | [alias, column] =>
      if Rust.any (Rust.iter scope) (fun s =>
              ClosedKernel.type_has_column s alias) then
        none
      else
        let owners : (List ClosedKernel.TypeSource) := Rust.collect (Rust.filter (Rust.iter scope) (fun s =>
                  ClosedKernel.named s.alias alias));
        (match (Rust.as_slice owners) with
         | [owner] =>
             (match (Rust.as_slice (ClosedKernel.type_hits owner column)) with
              | [t] =>
                  some t
              | _ =>
                  none)
         | _ =>
             none)
  | _ =>
      none

def ClosedKernel.value_hits (s : ClosedKernel.RowSource) (column : String) : (List ClosedKernel.CValue) :=
  Rust.collect (Rust.map (Rust.filter (Rust.iter s.cols) (fun (n, _) =>
             ClosedKernel.named n column)) (fun (_, v) =>
          Rust.clone v))

def ClosedKernel.value_has_column (s : ClosedKernel.RowSource) (column : String) : Bool :=
  Rust.any (Rust.iter s.cols) (fun (n, _) =>
       ClosedKernel.named n column)

def ClosedKernel.resolve_value (env : (List ClosedKernel.RowSource)) (parts : (List String)) : (Option ClosedKernel.CValue) :=
  match parts with
  | [column] =>
      if Rust.any (Rust.iter env) (fun s =>
              ClosedKernel.named s.alias column) then
        none
      else
        let hits : (List ClosedKernel.CValue) := Rust.collect (Rust.flat_map (Rust.iter env) (fun s =>
                  ClosedKernel.value_hits s column));
        (match (Rust.as_slice hits) with
         | [v] =>
             some (Rust.clone v)
         | _ =>
             none)
  | [alias, column] =>
      if Rust.any (Rust.iter env) (fun s =>
              ClosedKernel.value_has_column s alias) then
        none
      else
        let owners : (List ClosedKernel.RowSource) := Rust.collect (Rust.filter (Rust.iter env) (fun s =>
                  ClosedKernel.named s.alias alias));
        (match (Rust.as_slice owners) with
         | [owner] =>
             (match (Rust.as_slice (ClosedKernel.value_hits owner column)) with
              | [v] =>
                  some (Rust.clone v)
              | _ =>
                  none)
         | _ =>
             none)
  | _ =>
      none

def ClosedKernel.finalized (t : ClosedKernel.CType) : ClosedKernel.CType :=
  match t with
  | ClosedKernel.CType.Null =>
      ClosedKernel.CType.Int64
  | other =>
      other

def ClosedKernel.unify (a : ClosedKernel.CType) (b : ClosedKernel.CType) : (Option ClosedKernel.CType) :=
  match a, b with
  | ClosedKernel.CType.Null, t | t, ClosedKernel.CType.Null =>
      some t
  | x, y =>
      if (x == y) then
        some x
      else
        (match a, b with
         | _, _ =>
             none)

def ClosedKernel.supertype (a : ClosedKernel.CType) (b : ClosedKernel.CType) : (Option ClosedKernel.CType) :=
  match (ClosedKernel.unify a b) with
  | some «?1» =>
      let t := «?1»;
      some (ClosedKernel.finalized t)
  | none =>
      none

def ClosedKernel.numeric (t : ClosedKernel.CType) : Bool :=
  match t with
  | ClosedKernel.CType.Int64 | ClosedKernel.CType.Null =>
      true
  | _ =>
      false

def ClosedKernel.boolean (t : ClosedKernel.CType) : Bool :=
  match t with
  | ClosedKernel.CType.Bool | ClosedKernel.CType.Null =>
      true
  | _ =>
      false

def ClosedKernel.binary_type (op : ClosedKernel.CBinOp) (lt : ClosedKernel.CType) (rt : ClosedKernel.CType) : (Option ClosedKernel.CType) :=
  match op with
  | ClosedKernel.CBinOp.Add | ClosedKernel.CBinOp.Sub | ClosedKernel.CBinOp.Mul =>
      Rust.then_some ((ClosedKernel.numeric lt) && (ClosedKernel.numeric rt)) ClosedKernel.CType.Int64
  | ClosedKernel.CBinOp.And | ClosedKernel.CBinOp.Or =>
      Rust.then_some ((ClosedKernel.boolean lt) && (ClosedKernel.boolean rt)) ClosedKernel.CType.Bool
  | ClosedKernel.CBinOp.Eq | ClosedKernel.CBinOp.NotEq | ClosedKernel.CBinOp.Lt | ClosedKernel.CBinOp.LtEq | ClosedKernel.CBinOp.Gt | ClosedKernel.CBinOp.GtEq =>
      Rust.map (ClosedKernel.unify lt rt) (fun _ =>
           ClosedKernel.CType.Bool)

mutual
def ClosedKernel.infer_expr (e : ClosedKernel.CExpr) (scope : (List ClosedKernel.TypeSource)) : (Option ClosedKernel.CType) :=
  match e with
  | ClosedKernel.CExpr.Null =>
      some ClosedKernel.CType.Null
  | ClosedKernel.CExpr.Bool _ =>
      some ClosedKernel.CType.Bool
  | ClosedKernel.CExpr.Int _ =>
      some ClosedKernel.CType.Int64
  | ClosedKernel.CExpr.Str _ =>
      some ClosedKernel.CType.Str
  | ClosedKernel.CExpr.Column parts =>
      ClosedKernel.resolve_type scope parts
  | ClosedKernel.CExpr.Neg inner =>
      (match (ClosedKernel.infer_expr inner scope) with
       | some «?1» =>
           let t := «?1»;
           Rust.then_some (ClosedKernel.numeric t) ClosedKernel.CType.Int64
       | none =>
           none)
  | ClosedKernel.CExpr.Not inner =>
      (match (ClosedKernel.infer_expr inner scope) with
       | some «?2» =>
           let t := «?2»;
           Rust.then_some (ClosedKernel.boolean t) ClosedKernel.CType.Bool
       | none =>
           none)
  | ClosedKernel.CExpr.IsNull inner _ =>
      (match (ClosedKernel.infer_expr inner scope) with
       | some «?3» =>
           let _ := «?3»;
           some ClosedKernel.CType.Bool
       | none =>
           none)
  | ClosedKernel.CExpr.Binary left op right =>
      (match (ClosedKernel.infer_expr left scope) with
       | some «?4» =>
           let lt := «?4»;
           (match (ClosedKernel.infer_expr right scope) with
            | some «?5» =>
                let rt := «?5»;
                ClosedKernel.binary_type op lt rt
            | none =>
                none)
       | none =>
           none)
termination_by structural e

end

def ClosedKernel.star_types (scope : (List ClosedKernel.TypeSource)) : (List ClosedKernel.CType) :=
  Rust.collect (Rust.flat_map (Rust.iter scope) (fun s =>
          Rust.map (Rust.iter s.cols) (fun (_, t) =>
               t)))

mutual
def ClosedKernel.infer_items (items : (List ClosedKernel.CItem)) (scope : (List ClosedKernel.TypeSource)) : (Option (List ClosedKernel.CType)) :=
  match items with
  | [] =>
      some []
  | (ClosedKernel.CItem.Expr _ e) :: rest =>
      (match (ClosedKernel.infer_expr e scope) with
       | some «?1» =>
           let t := «?1»;
           (match (ClosedKernel.infer_items rest scope) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [t]) tail))
            | none =>
                none)
       | none =>
           none)
  | ClosedKernel.CItem.Star :: rest =>
      (match (ClosedKernel.infer_items rest scope) with
       | some «?3» =>
           let tail := «?3»;
           some (Rust.collect (Rust.chain (Rust.into_iter (ClosedKernel.star_types scope)) tail))
       | none =>
           none)
termination_by structural items

end

mutual
def ClosedKernel.supertypes (a : (List ClosedKernel.CType)) (b : (List ClosedKernel.CType)) : (Option (List ClosedKernel.CType)) :=
  match a, b with
  | [], [] =>
      some []
  | x :: xs, y :: ys =>
      (match (ClosedKernel.supertype x y) with
       | some «?1» =>
           let t := «?1»;
           (match (ClosedKernel.supertypes xs ys) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [t]) tail))
            | none =>
                none)
       | none =>
           none)
  | _, _ =>
      none
termination_by structural a

end

mutual
def ClosedKernel.infer_sources («from» : (List ClosedKernel.CSource)) : (Option (List ClosedKernel.TypeSource)) :=
  match «from» with
  | [] =>
      some []
  | first :: rest =>
      (match first with
       | ClosedKernel.CSource.mk alias query =>
           (match (ClosedKernel.infer_query query) with
            | some «?1» =>
                let types := «?1»;
                (match (ClosedKernel.infer_sources rest) with
                 | some «?2» =>
                     let tail := «?2»;
                     let cols : (List ((Option String) × ClosedKernel.CType)) := Rust.collect (Rust.zip (Rust.into_iter (ClosedKernel.query_names query)) (Rust.map (Rust.into_iter types) ClosedKernel.finalized));
                     let source := ClosedKernel.TypeSource.mk (Rust.clone alias) cols;
                     some (Rust.collect (Rust.chain (Rust.into_iter [source]) tail))
                 | none =>
                     none)
            | none =>
                none))
termination_by structural «from»

def ClosedKernel.infer_query (q : ClosedKernel.CQuery) : (Option (List ClosedKernel.CType)) :=
  match q with
  | ClosedKernel.CQuery.Select s =>
      (match s with
       | ClosedKernel.CSelect.mk «from» filter items =>
           let no_from := ((Rust.is_empty «from») && ((Rust.is_some filter) || (Rust.any (Rust.iter items) (fun i =>
                     (match i with
                      | ClosedKernel.CItem.Star =>
                          true
                      | _ =>
                          false)))));
           if (((Rust.is_empty items) || no_from) || (!(ClosedKernel.all_distinct (ClosedKernel.from_aliases «from»)))) then
             none
           else
             (match (ClosedKernel.infer_sources «from») with
              | some «?1» =>
                  let scope := «?1»;
                  (match filter with
                   | some f =>
                       (match (ClosedKernel.infer_expr f scope) with
                        | some «?2» =>
                            let t := «?2»;
                            if !(ClosedKernel.boolean t) then
                              none
                            else
                              ClosedKernel.infer_items items scope
                        | none =>
                            none)
                   | _ =>
                       ClosedKernel.infer_items items scope)
              | none =>
                  none))
  | ClosedKernel.CQuery.Paren inner =>
      (match (ClosedKernel.infer_query inner) with
       | some «?3» =>
           let types := «?3»;
           some (Rust.collect (Rust.map (Rust.into_iter types) ClosedKernel.finalized))
       | none =>
           none)
  | ClosedKernel.CQuery.UnionAll left right =>
      (match (ClosedKernel.infer_query left) with
       | some «?4» =>
           let a := «?4»;
           (match (ClosedKernel.infer_query right) with
            | some «?5» =>
                let b := «?5»;
                ClosedKernel.supertypes a b
            | none =>
                none)
       | none =>
           none)
termination_by structural q

end

def ClosedKernel.digit_value (c : Char) : (Option Int64) :=
  match c with
  | '0' =>
      some 0
  | '1' =>
      some 1
  | '2' =>
      some 2
  | '3' =>
      some 3
  | '4' =>
      some 4
  | '5' =>
      some 5
  | '6' =>
      some 6
  | '7' =>
      some 7
  | '8' =>
      some 8
  | '9' =>
      some 9
  | 'a' | 'A' =>
      some 10
  | 'b' | 'B' =>
      some 11
  | 'c' | 'C' =>
      some 12
  | 'd' | 'D' =>
      some 13
  | 'e' | 'E' =>
      some 14
  | 'f' | 'F' =>
      some 15
  | _ =>
      none

mutual
def ClosedKernel.parse_digits (chars : (List Char)) (radix : Int64) (acc : Int64) : (Option Int64) :=
  match chars with
  | [] =>
      some acc
  | c :: rest =>
      (match (ClosedKernel.digit_value c) with
       | some «?1» =>
           let d := «?1»;
           if Rust.ge d radix then
             none
           else
             (match (Rust.checked_mul acc radix) with
              | some «?2» =>
                  let shifted := «?2»;
                  (match (Rust.checked_add shifted d) with
                   | some «?3» =>
                       let next := «?3»;
                       ClosedKernel.parse_digits rest radix next
                   | none =>
                       none)
              | none =>
                  none)
       | none =>
           none)
termination_by structural chars

end

def ClosedKernel.parse_radix (chars : (List Char)) (radix : Int64) : (Option Int64) :=
  if Rust.is_empty chars then
    none
  else
    ClosedKernel.parse_digits chars radix 0

def ClosedKernel.parse_int_literal (text : String) : (Option Int64) :=
  let hex := Rust.or_else (Rust.strip_prefix text "0x") (fun () =>
         Rust.strip_prefix text "0X");
  (match hex with
   | some digits =>
       let chars : (List Char) := Rust.collect (Rust.chars digits);
       ClosedKernel.parse_radix chars 16
   | none =>
       let chars : (List Char) := Rust.collect (Rust.chars text);
       ClosedKernel.parse_radix chars 10)

def ClosedKernel.truth (v : ClosedKernel.CValue) : (Option (Option Bool)) :=
  match v with
  | ClosedKernel.CValue.Null =>
      some none
  | ClosedKernel.CValue.Bool b =>
      some (some b)
  | _ =>
      none

def ClosedKernel.negate (v : ClosedKernel.CValue) : (Option ClosedKernel.CValue) :=
  match v with
  | ClosedKernel.CValue.Null =>
      some ClosedKernel.CValue.Null
  | ClosedKernel.CValue.Int i =>
      Rust.map (Rust.checked_neg i) ClosedKernel.CValue.Int
  | _ =>
      none

def ClosedKernel.not (v : ClosedKernel.CValue) : (Option ClosedKernel.CValue) :=
  match v with
  | ClosedKernel.CValue.Null =>
      some ClosedKernel.CValue.Null
  | ClosedKernel.CValue.Bool b =>
      some (ClosedKernel.CValue.Bool (!b))
  | _ =>
      none

def ClosedKernel.arith (op : ClosedKernel.CBinOp) (a : ClosedKernel.CValue) (b : ClosedKernel.CValue) : (Option ClosedKernel.CValue) :=
  match a, b with
  | ClosedKernel.CValue.Int x, ClosedKernel.CValue.Int y =>
      (match op with
       | ClosedKernel.CBinOp.Add =>
           Rust.map (Rust.checked_add x y) ClosedKernel.CValue.Int
       | ClosedKernel.CBinOp.Sub =>
           Rust.map (Rust.checked_sub x y) ClosedKernel.CValue.Int
       | ClosedKernel.CBinOp.Mul =>
           Rust.map (Rust.checked_mul x y) ClosedKernel.CValue.Int
       | _ =>
           none)
  | ClosedKernel.CValue.Null, ClosedKernel.CValue.Null | ClosedKernel.CValue.Null, ClosedKernel.CValue.Int _ | ClosedKernel.CValue.Int _, ClosedKernel.CValue.Null =>
      some ClosedKernel.CValue.Null
  | _, _ =>
      none

def ClosedKernel.compare_values (op : ClosedKernel.CBinOp) (a : ClosedKernel.CValue) (b : ClosedKernel.CValue) : (Option ClosedKernel.CValue) :=
  match a, b with
  | ClosedKernel.CValue.Null, _ | _, ClosedKernel.CValue.Null =>
      some ClosedKernel.CValue.Null
  | ClosedKernel.CValue.Int x, ClosedKernel.CValue.Int y =>
      let ord := Rust.cmp x y;
      (match op with
       | ClosedKernel.CBinOp.Eq =>
           let holds := (ord == Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.NotEq =>
           let holds := (ord != Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Lt =>
           let holds := (ord == Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.LtEq =>
           let holds := (ord != Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Gt =>
           let holds := (ord == Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.GtEq =>
           let holds := (ord != Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | _ =>
           none)
  | ClosedKernel.CValue.Str x, ClosedKernel.CValue.Str y =>
      let ord := Rust.cmp x y;
      (match op with
       | ClosedKernel.CBinOp.Eq =>
           let holds := (ord == Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.NotEq =>
           let holds := (ord != Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Lt =>
           let holds := (ord == Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.LtEq =>
           let holds := (ord != Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Gt =>
           let holds := (ord == Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.GtEq =>
           let holds := (ord != Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | _ =>
           none)
  | ClosedKernel.CValue.Bool x, ClosedKernel.CValue.Bool y =>
      let ord := Rust.cmp x y;
      (match op with
       | ClosedKernel.CBinOp.Eq =>
           let holds := (ord == Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.NotEq =>
           let holds := (ord != Ordering.eq);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Lt =>
           let holds := (ord == Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.LtEq =>
           let holds := (ord != Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.Gt =>
           let holds := (ord == Ordering.gt);
           some (ClosedKernel.CValue.Bool holds)
       | ClosedKernel.CBinOp.GtEq =>
           let holds := (ord != Ordering.lt);
           some (ClosedKernel.CValue.Bool holds)
       | _ =>
           none)
  | _, _ =>
      none

def ClosedKernel.binary (op : ClosedKernel.CBinOp) (a : ClosedKernel.CValue) (b : ClosedKernel.CValue) : (Option ClosedKernel.CValue) :=
  match op with
  | ClosedKernel.CBinOp.And =>
      (match (ClosedKernel.truth a) with
       | some «?1» =>
           let x := «?1»;
           (match (ClosedKernel.truth b) with
            | some «?2» =>
                let y := «?2»;
                some (match x, y with
                   | some false, _ | _, some false =>
                       ClosedKernel.CValue.Bool false
                   | some true, some true =>
                       ClosedKernel.CValue.Bool true
                   | _, _ =>
                       ClosedKernel.CValue.Null)
            | none =>
                none)
       | none =>
           none)
  | ClosedKernel.CBinOp.Or =>
      (match (ClosedKernel.truth a) with
       | some «?3» =>
           let x := «?3»;
           (match (ClosedKernel.truth b) with
            | some «?4» =>
                let y := «?4»;
                some (match x, y with
                   | some true, _ | _, some true =>
                       ClosedKernel.CValue.Bool true
                   | some false, some false =>
                       ClosedKernel.CValue.Bool false
                   | _, _ =>
                       ClosedKernel.CValue.Null)
            | none =>
                none)
       | none =>
           none)
  | ClosedKernel.CBinOp.Add | ClosedKernel.CBinOp.Sub | ClosedKernel.CBinOp.Mul =>
      ClosedKernel.arith op a b
  | ClosedKernel.CBinOp.Eq | ClosedKernel.CBinOp.NotEq | ClosedKernel.CBinOp.Lt | ClosedKernel.CBinOp.LtEq | ClosedKernel.CBinOp.Gt | ClosedKernel.CBinOp.GtEq =>
      ClosedKernel.compare_values op a b

mutual
def ClosedKernel.eval_expr (e : ClosedKernel.CExpr) (env : (List ClosedKernel.RowSource)) : (Option ClosedKernel.CValue) :=
  match e with
  | ClosedKernel.CExpr.Null =>
      some ClosedKernel.CValue.Null
  | ClosedKernel.CExpr.Bool b =>
      some (ClosedKernel.CValue.Bool b)
  | ClosedKernel.CExpr.Int i =>
      some (ClosedKernel.CValue.Int i)
  | ClosedKernel.CExpr.Str s =>
      some (ClosedKernel.CValue.Str (Rust.clone s))
  | ClosedKernel.CExpr.Column parts =>
      ClosedKernel.resolve_value env parts
  | ClosedKernel.CExpr.Neg inner =>
      (match (ClosedKernel.eval_expr inner env) with
       | some «?1» =>
           let v := «?1»;
           ClosedKernel.negate v
       | none =>
           none)
  | ClosedKernel.CExpr.Not inner =>
      (match (ClosedKernel.eval_expr inner env) with
       | some «?2» =>
           let v := «?2»;
           ClosedKernel.not v
       | none =>
           none)
  | ClosedKernel.CExpr.IsNull inner negated =>
      (match (ClosedKernel.eval_expr inner env) with
       | some «?3» =>
           let v := «?3»;
           some (ClosedKernel.CValue.Bool ((v == ClosedKernel.CValue.Null) != negated))
       | none =>
           none)
  | ClosedKernel.CExpr.Binary left op right =>
      (match (ClosedKernel.eval_expr left env) with
       | some «?4» =>
           let a := «?4»;
           (match (ClosedKernel.eval_expr right env) with
            | some «?5» =>
                let b := «?5»;
                ClosedKernel.binary op a b
            | none =>
                none)
       | none =>
           none)
termination_by structural e

end

mutual
def ClosedKernel.column_free (e : ClosedKernel.CExpr) : Bool :=
  match e with
  | ClosedKernel.CExpr.Column _ =>
      false
  | ClosedKernel.CExpr.Neg inner | ClosedKernel.CExpr.Not inner | ClosedKernel.CExpr.IsNull inner _ =>
      ClosedKernel.column_free inner
  | ClosedKernel.CExpr.Binary left _ right =>
      ((ClosedKernel.column_free left) && (ClosedKernel.column_free right))
  | _ =>
      true
termination_by structural e

end

mutual
def ClosedKernel.constants_ok (e : ClosedKernel.CExpr) : Bool :=
  let here := ((!(ClosedKernel.column_free e)) || (Rust.is_some (ClosedKernel.eval_expr e [])));
  let below := (match e with
     | ClosedKernel.CExpr.Neg inner | ClosedKernel.CExpr.Not inner | ClosedKernel.CExpr.IsNull inner _ =>
         ClosedKernel.constants_ok inner
     | ClosedKernel.CExpr.Binary left _ right =>
         ((ClosedKernel.constants_ok left) && (ClosedKernel.constants_ok right))
     | _ =>
         true);
  (here && below)
termination_by structural e

end

def ClosedKernel.passes (filter : (Option ClosedKernel.CExpr)) (env : (List ClosedKernel.RowSource)) : (Option Bool) :=
  match filter with
  | none =>
      some true
  | some f =>
      (match (ClosedKernel.eval_expr f env) with
       | some «?1» =>
           let v := «?1»;
           (match (ClosedKernel.truth v) with
            | some «?2» =>
                let t := «?2»;
                some (t == (some true))
            | none =>
                none)
       | none =>
           none)

def ClosedKernel.star_values (env : (List ClosedKernel.RowSource)) : (List ClosedKernel.CValue) :=
  Rust.collect (Rust.flat_map (Rust.iter env) (fun s =>
          Rust.map (Rust.iter s.cols) (fun (_, v) =>
               Rust.clone v)))

mutual
def ClosedKernel.project (items : (List ClosedKernel.CItem)) (env : (List ClosedKernel.RowSource)) : (Option (List ClosedKernel.CValue)) :=
  match items with
  | [] =>
      some []
  | (ClosedKernel.CItem.Expr _ e) :: rest =>
      (match (ClosedKernel.eval_expr e env) with
       | some «?1» =>
           let v := «?1»;
           (match (ClosedKernel.project rest env) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [v]) tail))
            | none =>
                none)
       | none =>
           none)
  | ClosedKernel.CItem.Star :: rest =>
      (match (ClosedKernel.project rest env) with
       | some «?3» =>
           let tail := «?3»;
           some (Rust.collect (Rust.chain (Rust.into_iter (ClosedKernel.star_values env)) tail))
       | none =>
           none)
termination_by structural items

end

mutual
def ClosedKernel.select_rows (filter : (Option ClosedKernel.CExpr)) (items : (List ClosedKernel.CItem)) (envs : (List ClosedKernel.Env)) : (Option (List (List ClosedKernel.CValue))) :=
  match envs with
  | [] =>
      some []
  | env :: rest =>
      (match (ClosedKernel.passes filter env) with
       | some «?1» =>
           let keep := «?1»;
           (match (ClosedKernel.project items env) with
            | some «?2» =>
                let row := «?2»;
                (match (ClosedKernel.select_rows filter items rest) with
                 | some «?3» =>
                     let tail := «?3»;
                     if keep then
                       some (Rust.collect (Rust.chain (Rust.into_iter [row]) tail))
                     else
                       some tail
                 | none =>
                     none)
            | none =>
                none)
       | none =>
           none)
termination_by structural envs

end

def ClosedKernel.row_source (alias : (Option String)) (names : (List (Option String))) (row : (List ClosedKernel.CValue)) : ClosedKernel.RowSource :=
  ClosedKernel.RowSource.mk (Rust.clone alias) (Rust.collect (Rust.zip (Rust.cloned (Rust.iter names)) (Rust.cloned (Rust.iter row))))

def ClosedKernel.prepend (source : ClosedKernel.RowSource) (env : (List ClosedKernel.RowSource)) : ClosedKernel.Env :=
  Rust.collect (Rust.chain (Rust.into_iter [source]) (Rust.cloned (Rust.iter env)))

mutual
def ClosedKernel.eval_from («from» : (List ClosedKernel.CSource)) : (Option (List ClosedKernel.Env)) :=
  match «from» with
  | [] =>
      some [[]]
  | first :: rest =>
      (match first with
       | ClosedKernel.CSource.mk alias query =>
           (match (ClosedKernel.eval_query query) with
            | some «?1» =>
                let rows := «?1»;
                (match (ClosedKernel.eval_from rest) with
                 | some «?2» =>
                     let envs := «?2»;
                     let names := ClosedKernel.query_names query;
                     some (Rust.collect (Rust.flat_map (Rust.iter rows) (fun row =>
                                Rust.map (Rust.iter envs) (fun env =>
                                     ClosedKernel.prepend (ClosedKernel.row_source alias names row) env))))
                 | none =>
                     none)
            | none =>
                none))
termination_by structural «from»

def ClosedKernel.eval_query (q : ClosedKernel.CQuery) : (Option (List (List ClosedKernel.CValue))) :=
  match q with
  | ClosedKernel.CQuery.Select s =>
      (match s with
       | ClosedKernel.CSelect.mk «from» filter items =>
           (match (ClosedKernel.eval_from «from») with
            | some «?1» =>
                let envs := «?1»;
                let filter_ok := (match filter with
                   | some f =>
                       ClosedKernel.constants_ok f
                   | none =>
                       true);
                let items_ok := Rust.all (Rust.iter items) (fun i =>
                       (match i with
                        | ClosedKernel.CItem.Expr _ e =>
                            ClosedKernel.constants_ok e
                        | ClosedKernel.CItem.Star =>
                            true));
                if !(filter_ok && items_ok) then
                  none
                else
                  ClosedKernel.select_rows filter items envs
            | none =>
                none))
  | ClosedKernel.CQuery.Paren inner =>
      ClosedKernel.eval_query inner
  | ClosedKernel.CQuery.UnionAll left right =>
      (match (ClosedKernel.eval_query left) with
       | some «?2» =>
           let a := «?2»;
           (match (ClosedKernel.eval_query right) with
            | some «?3» =>
                let b := «?3»;
                some (Rust.collect (Rust.chain (Rust.into_iter a) b))
            | none =>
                none)
       | none =>
           none)
termination_by structural q

end

def ClosedKernel.sorted_rows (rows : (List (List ClosedKernel.CValue))) : (List (List ClosedKernel.CValue)) :=
  let out := Rust.to_vec rows;
  let out := Rust.sort out;
  out

def ClosedKernel.same_bag (a : (List (List ClosedKernel.CValue))) (b : (List (List ClosedKernel.CValue))) : Bool :=
  ((ClosedKernel.sorted_rows a) == (ClosedKernel.sorted_rows b))

def ClosedKernel.decide (l : ClosedKernel.CQuery) (r : ClosedKernel.CQuery) (compare_names : Bool) : (Option Nat) :=
  match (ClosedKernel.infer_query l) with
  | some «?1» =>
      let lt : (List ClosedKernel.CType) := Rust.collect (Rust.map (Rust.into_iter «?1») ClosedKernel.finalized);
      (match (ClosedKernel.infer_query r) with
       | some «?2» =>
           let rt : (List ClosedKernel.CType) := Rust.collect (Rust.map (Rust.into_iter «?2») ClosedKernel.finalized);
           if (lt != rt) then
             none
           else
             (match (ClosedKernel.eval_query l) with
              | some «?3» =>
                  let a := «?3»;
                  (match (ClosedKernel.eval_query r) with
                   | some «?4» =>
                       let b := «?4»;
                       if (compare_names && ((ClosedKernel.query_names l) != (ClosedKernel.query_names r))) then
                         none
                       else
                         if !(ClosedKernel.same_bag a b) then
                           none
                         else
                           some (Rust.len a)
                   | none =>
                       none)
              | none =>
                  none)
       | none =>
           none)
  | none =>
      none

