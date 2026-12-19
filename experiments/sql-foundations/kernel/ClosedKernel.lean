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
  | Int : String → ClosedKernel.CExpr
  | Str : String → ClosedKernel.CExpr
  | Column : (List String) → ClosedKernel.CExpr
  | Neg : ClosedKernel.CExpr → ClosedKernel.CExpr
  | Not : ClosedKernel.CExpr → ClosedKernel.CExpr
  | IsNull : ClosedKernel.CExpr → Bool → ClosedKernel.CExpr
  | Binary : ClosedKernel.CExpr → ClosedKernel.CBinOp → ClosedKernel.CExpr → ClosedKernel.CExpr
end

deriving instance DecidableEq for ClosedKernel.CExpr

inductive ClosedKernel.CItem where
  | Expr : String → ClosedKernel.CExpr → ClosedKernel.CItem
  | Star : ClosedKernel.CItem
deriving DecidableEq

mutual
inductive ClosedKernel.CSource where
  | mk (alias : (Option String)) (query : ClosedKernel.CQuery) : ClosedKernel.CSource
inductive ClosedKernel.CSelect where
  | mk («from» : (List ClosedKernel.CSource)) (filter : (Option ClosedKernel.CExpr)) (items : (List ClosedKernel.CItem)) : ClosedKernel.CSelect
inductive ClosedKernel.CQuery where
  | Select : ClosedKernel.CSelect → ClosedKernel.CQuery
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

structure ClosedKernel.CColumn where
  name : String
  ty : ClosedKernel.CType
deriving DecidableEq

structure ClosedKernel.Scope where
  alias : (Option String)
  names : (List String)
deriving DecidableEq

structure ClosedKernel.Relation where
  names : (List String)
  rows : (List (List ClosedKernel.CValue))
deriving DecidableEq

abbrev ClosedKernel.Env := (List (List ClosedKernel.CValue))

def ClosedKernel.column_hits (names : (List String)) (column : String) : (List Nat) :=
  Rust.collect (Rust.map (Rust.filter (Rust.enumerate (Rust.iter names)) (fun (_, n) =>
             (n == column))) (fun (i, _) =>
          i))

def ClosedKernel.resolve (scopes : (List ClosedKernel.Scope)) (parts : (List String)) : (Option (Nat × Nat)) :=
  match parts with
  | [alias, column] =>
      let owners : (List Nat) := Rust.collect (Rust.map (Rust.filter (Rust.enumerate (Rust.iter scopes)) (fun (_, s) =>
                   ((Rust.as_ref s.alias) == (some alias)))) (fun (i, _) =>
                i));
      (match (Rust.as_slice owners) with
       | [owner] =>
           (match (Rust.get scopes owner) with
            | some «?1» =>
                let scope := «?1»;
                (match (Rust.as_slice (ClosedKernel.column_hits scope.names column)) with
                 | [hit] =>
                     some (owner, hit)
                 | _ =>
                     none)
            | none =>
                none)
       | _ =>
           none)
  | [column] =>
      let hits : (List (Nat × Nat)) := Rust.collect (Rust.flat_map (Rust.enumerate (Rust.iter scopes)) (fun (i, s) =>
                Rust.map (Rust.into_iter (ClosedKernel.column_hits s.names column)) (fun c =>
                     (i, c))));
      (match (Rust.as_slice hits) with
       | [hit] =>
           some hit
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

def ClosedKernel.type_at (types : (List (List ClosedKernel.CType))) («at» : (Nat × Nat)) : (Option ClosedKernel.CType) :=
  let (source, column) := «at»;
  (match (Rust.get types source) with
   | some «?1» =>
       let cells := «?1»;
       Rust.copied (Rust.get cells column)
   | none =>
       none)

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
def ClosedKernel.infer_expr (e : ClosedKernel.CExpr) (scopes : (List ClosedKernel.Scope)) (types : (List (List ClosedKernel.CType))) : (Option ClosedKernel.CType) :=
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
      (match (ClosedKernel.resolve scopes parts) with
       | some «?1» =>
           let «at» := «?1»;
           ClosedKernel.type_at types «at»
       | none =>
           none)
  | ClosedKernel.CExpr.Neg inner =>
      (match (ClosedKernel.infer_expr inner scopes types) with
       | some «?2» =>
           let t := «?2»;
           Rust.then_some (ClosedKernel.numeric t) ClosedKernel.CType.Int64
       | none =>
           none)
  | ClosedKernel.CExpr.Not inner =>
      (match (ClosedKernel.infer_expr inner scopes types) with
       | some «?3» =>
           let t := «?3»;
           Rust.then_some (ClosedKernel.boolean t) ClosedKernel.CType.Bool
       | none =>
           none)
  | ClosedKernel.CExpr.IsNull inner _ =>
      (match (ClosedKernel.infer_expr inner scopes types) with
       | some «?4» =>
           let _ := «?4»;
           some ClosedKernel.CType.Bool
       | none =>
           none)
  | ClosedKernel.CExpr.Binary left op right =>
      (match (ClosedKernel.infer_expr left scopes types) with
       | some «?5» =>
           let lt := «?5»;
           (match (ClosedKernel.infer_expr right scopes types) with
            | some «?6» =>
                let rt := «?6»;
                ClosedKernel.binary_type op lt rt
            | none =>
                none)
       | none =>
           none)
termination_by structural e

end

def ClosedKernel.scope_of (alias : (Option String)) (columns : (List ClosedKernel.CColumn)) : ClosedKernel.Scope :=
  ClosedKernel.Scope.mk (Rust.clone alias) (Rust.collect (Rust.map (Rust.iter columns) (fun c =>
             Rust.clone c.name)))

def ClosedKernel.item_columns (item : ClosedKernel.CItem) (scopes : (List ClosedKernel.Scope)) (types : (List (List ClosedKernel.CType))) : (Option (List ClosedKernel.CColumn)) :=
  match item with
  | ClosedKernel.CItem.Expr name e =>
      (match (ClosedKernel.infer_expr e scopes types) with
       | some «?1» =>
           let ty := «?1»;
           some [(ClosedKernel.CColumn.mk (Rust.clone name) ty)]
       | none =>
           none)
  | ClosedKernel.CItem.Star =>
      if Rust.is_empty scopes then
        none
      else
        some (Rust.collect (Rust.flat_map (Rust.zip (Rust.iter scopes) types) (fun (s, ts) =>
                   Rust.map (Rust.zip (Rust.iter s.names) ts) (fun (n, t) =>
                        ClosedKernel.CColumn.mk (Rust.clone n) t))))

mutual
def ClosedKernel.infer_items (items : (List ClosedKernel.CItem)) (scopes : (List ClosedKernel.Scope)) (types : (List (List ClosedKernel.CType))) : (Option (List ClosedKernel.CColumn)) :=
  match items with
  | [] =>
      some []
  | item :: rest =>
      (match (ClosedKernel.item_columns item scopes types) with
       | some «?1» =>
           let head := «?1»;
           (match (ClosedKernel.infer_items rest scopes types) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter head) tail))
            | none =>
                none)
       | none =>
           none)
termination_by structural items

end

mutual
def ClosedKernel.merge_columns (l : (List ClosedKernel.CColumn)) (r : (List ClosedKernel.CColumn)) : (Option (List ClosedKernel.CColumn)) :=
  match l, r with
  | [], [] =>
      some []
  | a :: ls, b :: rs =>
      (match (ClosedKernel.unify a.ty b.ty) with
       | some «?1» =>
           let ty := «?1»;
           (match (ClosedKernel.merge_columns ls rs) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [(ClosedKernel.CColumn.mk (Rust.clone a.name) ty)]) tail))
            | none =>
                none)
       | none =>
           none)
  | _, _ =>
      none
termination_by structural l

end

mutual
def ClosedKernel.infer_sources («from» : (List ClosedKernel.CSource)) : (Option (List (ClosedKernel.Scope × (List ClosedKernel.CType)))) :=
  match «from» with
  | [] =>
      some []
  | first :: rest =>
      (match first with
       | ClosedKernel.CSource.mk alias query =>
           (match (ClosedKernel.infer_query query) with
            | some «?1» =>
                let columns := «?1»;
                (match (ClosedKernel.infer_sources rest) with
                 | some «?2» =>
                     let tail := «?2»;
                     let types : (List ClosedKernel.CType) := Rust.collect (Rust.map (Rust.iter columns) (fun c =>
                               c.ty));
                     some (Rust.collect (Rust.chain (Rust.into_iter [((ClosedKernel.scope_of alias columns), types)]) tail))
                 | none =>
                     none)
            | none =>
                none))
termination_by structural «from»

def ClosedKernel.infer_query (q : ClosedKernel.CQuery) : (Option (List ClosedKernel.CColumn)) :=
  match q with
  | ClosedKernel.CQuery.Select s =>
      (match s with
       | ClosedKernel.CSelect.mk «from» filter items =>
           (match (ClosedKernel.infer_sources «from») with
            | some «?1» =>
                let sources := «?1»;
                let scopes : (List ClosedKernel.Scope) := Rust.collect (Rust.map (Rust.iter sources) (fun (sc, _) =>
                          Rust.clone sc));
                let types : (List (List ClosedKernel.CType)) := Rust.collect (Rust.map (Rust.iter sources) (fun (_, ts) =>
                          Rust.clone ts));
                (match filter with
                 | some f =>
                     (match (ClosedKernel.infer_expr f scopes types) with
                      | some «?2» =>
                          let t := «?2»;
                          if !(ClosedKernel.boolean t) then
                            none
                          else
                            ClosedKernel.infer_items items scopes types
                      | none =>
                          none)
                 | _ =>
                     ClosedKernel.infer_items items scopes types)
            | none =>
                none))
  | ClosedKernel.CQuery.UnionAll left right =>
      (match (ClosedKernel.infer_query left) with
       | some «?3» =>
           let lc := «?3»;
           (match (ClosedKernel.infer_query right) with
            | some «?4» =>
                let rc := «?4»;
                ClosedKernel.merge_columns lc rc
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
def ClosedKernel.parse_digits (chars : (List Char)) (radix : Int64) (negative : Bool) (acc : Int64) : (Option Int64) :=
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
                  (match (if negative then
                            Rust.checked_sub shifted d
                          else
                            Rust.checked_add shifted d) with
                   | some «?3» =>
                       let next := «?3»;
                       ClosedKernel.parse_digits rest radix negative next
                   | none =>
                       none)
              | none =>
                  none)
       | none =>
           none)
termination_by structural chars

end

def ClosedKernel.parse_radix (chars : (List Char)) (radix : Int64) : (Option Int64) :=
  match chars with
  | [] | ['+'] | ['-'] =>
      none
  | '+' :: rest =>
      ClosedKernel.parse_digits rest radix false 0
  | '-' :: rest =>
      ClosedKernel.parse_digits rest radix true 0
  | _ =>
      ClosedKernel.parse_digits chars radix false 0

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

def ClosedKernel.value_at (row : (List (List ClosedKernel.CValue))) («at» : (Nat × Nat)) : (Option ClosedKernel.CValue) :=
  let (source, column) := «at»;
  (match (Rust.get row source) with
   | some «?1» =>
       let cells := «?1»;
       Rust.cloned (Rust.get cells column)
   | none =>
       none)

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
  | ClosedKernel.CValue.Null, _ | _, ClosedKernel.CValue.Null =>
      some ClosedKernel.CValue.Null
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
def ClosedKernel.eval_expr (e : ClosedKernel.CExpr) (scopes : (List ClosedKernel.Scope)) (row : (List (List ClosedKernel.CValue))) : (Option ClosedKernel.CValue) :=
  match e with
  | ClosedKernel.CExpr.Null =>
      some ClosedKernel.CValue.Null
  | ClosedKernel.CExpr.Bool b =>
      some (ClosedKernel.CValue.Bool b)
  | ClosedKernel.CExpr.Int text =>
      (match (ClosedKernel.parse_int_literal text) with
       | some «?1» =>
           let i := «?1»;
           some (ClosedKernel.CValue.Int i)
       | none =>
           none)
  | ClosedKernel.CExpr.Str s =>
      some (ClosedKernel.CValue.Str (Rust.clone s))
  | ClosedKernel.CExpr.Column parts =>
      (match (ClosedKernel.resolve scopes parts) with
       | some «?2» =>
           let «at» := «?2»;
           ClosedKernel.value_at row «at»
       | none =>
           none)
  | ClosedKernel.CExpr.Neg inner =>
      (match (ClosedKernel.eval_expr inner scopes row) with
       | some «?3» =>
           let v := «?3»;
           ClosedKernel.negate v
       | none =>
           none)
  | ClosedKernel.CExpr.Not inner =>
      (match (ClosedKernel.eval_expr inner scopes row) with
       | some «?4» =>
           let v := «?4»;
           ClosedKernel.not v
       | none =>
           none)
  | ClosedKernel.CExpr.IsNull inner negated =>
      (match (ClosedKernel.eval_expr inner scopes row) with
       | some «?5» =>
           let v := «?5»;
           some (ClosedKernel.CValue.Bool ((v == ClosedKernel.CValue.Null) != negated))
       | none =>
           none)
  | ClosedKernel.CExpr.Binary left op right =>
      (match (ClosedKernel.eval_expr left scopes row) with
       | some «?6» =>
           let a := «?6»;
           (match (ClosedKernel.eval_expr right scopes row) with
            | some «?7» =>
                let b := «?7»;
                ClosedKernel.binary op a b
            | none =>
                none)
       | none =>
           none)
termination_by structural e

end

def ClosedKernel.passes (filter : (Option ClosedKernel.CExpr)) (scopes : (List ClosedKernel.Scope)) (row : (List (List ClosedKernel.CValue))) : (Option Bool) :=
  match filter with
  | none =>
      some true
  | some f =>
      (match (ClosedKernel.eval_expr f scopes row) with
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

mutual
def ClosedKernel.keep_rows (filter : (Option ClosedKernel.CExpr)) (scopes : (List ClosedKernel.Scope)) (rows : (List ClosedKernel.Env)) : (Option (List ClosedKernel.Env)) :=
  match rows with
  | [] =>
      some []
  | row :: rest =>
      (match (ClosedKernel.passes filter scopes row) with
       | some «?1» =>
           let keep := «?1»;
           (match (ClosedKernel.keep_rows filter scopes rest) with
            | some «?2» =>
                let tail := «?2»;
                if keep then
                  some (Rust.collect (Rust.chain (Rust.into_iter [(Rust.clone row)]) tail))
                else
                  some tail
            | none =>
                none)
       | none =>
           none)
termination_by structural rows

end

def ClosedKernel.item_names (item : ClosedKernel.CItem) (scopes : (List ClosedKernel.Scope)) : (List String) :=
  match item with
  | ClosedKernel.CItem.Expr name _ =>
      [(Rust.clone name)]
  | ClosedKernel.CItem.Star =>
      Rust.collect (Rust.flat_map (Rust.iter scopes) (fun s =>
              Rust.clone s.names))

def ClosedKernel.item_values (item : ClosedKernel.CItem) (scopes : (List ClosedKernel.Scope)) (row : (List (List ClosedKernel.CValue))) : (Option (List ClosedKernel.CValue)) :=
  match item with
  | ClosedKernel.CItem.Expr _ e =>
      (match (ClosedKernel.eval_expr e scopes row) with
       | some «?1» =>
           let v := «?1»;
           some [v]
       | none =>
           none)
  | ClosedKernel.CItem.Star =>
      some (Rust.concat row)

mutual
def ClosedKernel.project_row (items : (List ClosedKernel.CItem)) (scopes : (List ClosedKernel.Scope)) (row : (List (List ClosedKernel.CValue))) : (Option (List ClosedKernel.CValue)) :=
  match items with
  | [] =>
      some []
  | item :: rest =>
      (match (ClosedKernel.item_values item scopes row) with
       | some «?1» =>
           let head := «?1»;
           (match (ClosedKernel.project_row rest scopes row) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter head) tail))
            | none =>
                none)
       | none =>
           none)
termination_by structural items

end

mutual
def ClosedKernel.project_rows (items : (List ClosedKernel.CItem)) (scopes : (List ClosedKernel.Scope)) (rows : (List ClosedKernel.Env)) : (Option (List (List ClosedKernel.CValue))) :=
  match rows with
  | [] =>
      some []
  | row :: rest =>
      (match (ClosedKernel.project_row items scopes row) with
       | some «?1» =>
           let head := «?1»;
           (match (ClosedKernel.project_rows items scopes rest) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [head]) tail))
            | none =>
                none)
       | none =>
           none)
termination_by structural rows

end

def ClosedKernel.snoc (env : (List (List ClosedKernel.CValue))) (cells : (List ClosedKernel.CValue)) : ClosedKernel.Env :=
  let out := Rust.to_vec env;
  let out := Rust.push out (Rust.to_vec cells);
  out

def ClosedKernel.product (acc : (List ClosedKernel.Env)) (rows : (List (List ClosedKernel.CValue))) : (List ClosedKernel.Env) :=
  Rust.collect (Rust.flat_map (Rust.iter acc) (fun a =>
          Rust.map (Rust.iter rows) (fun r =>
               ClosedKernel.snoc a r)))

mutual
def ClosedKernel.eval_sources («from» : (List ClosedKernel.CSource)) : (Option (List (ClosedKernel.Scope × (List (List ClosedKernel.CValue))))) :=
  match «from» with
  | [] =>
      some []
  | first :: rest =>
      (match first with
       | ClosedKernel.CSource.mk alias query =>
           (match (ClosedKernel.eval_query query) with
            | some «?1» =>
                let rel := «?1»;
                (match (ClosedKernel.eval_sources rest) with
                 | some «?2» =>
                     let tail := «?2»;
                     let scope := ClosedKernel.Scope.mk (Rust.clone alias) rel.names;
                     some (Rust.collect (Rust.chain (Rust.into_iter [(scope, rel.rows)]) tail))
                 | none =>
                     none)
            | none =>
                none))
termination_by structural «from»

def ClosedKernel.eval_query (q : ClosedKernel.CQuery) : (Option ClosedKernel.Relation) :=
  match q with
  | ClosedKernel.CQuery.Select s =>
      (match s with
       | ClosedKernel.CSelect.mk «from» filter items =>
           (match (ClosedKernel.eval_sources «from») with
            | some «?1» =>
                let sources := «?1»;
                let scopes : (List ClosedKernel.Scope) := Rust.collect (Rust.map (Rust.iter sources) (fun (sc, _) =>
                          Rust.clone sc));
                let rows := Rust.fold (Rust.iter sources) [[]] (fun acc (_, rs) =>
                       ClosedKernel.product acc rs);
                (match (ClosedKernel.keep_rows filter scopes rows) with
                 | some «?2» =>
                     let kept := «?2»;
                     let names : (List String) := Rust.collect (Rust.flat_map (Rust.iter items) (fun i =>
                               ClosedKernel.item_names i scopes));
                     (match (ClosedKernel.project_rows items scopes kept) with
                      | some «?3» =>
                          let out := «?3»;
                          some (ClosedKernel.Relation.mk names out)
                      | none =>
                          none)
                 | none =>
                     none)
            | none =>
                none))
  | ClosedKernel.CQuery.UnionAll left right =>
      (match (ClosedKernel.eval_query left) with
       | some «?4» =>
           let a := «?4»;
           (match (ClosedKernel.eval_query right) with
            | some «?5» =>
                let b := «?5»;
                if ((Rust.len a.names) != (Rust.len b.names)) then
                  none
                else
                  some (ClosedKernel.Relation.mk a.names (Rust.collect (Rust.chain (Rust.into_iter a.rows) b.rows)))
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
      let lc := «?1»;
      (match (ClosedKernel.infer_query r) with
       | some «?2» =>
           let rc := «?2»;
           let lt : (List ClosedKernel.CType) := Rust.collect (Rust.map (Rust.iter lc) (fun c =>
                     ClosedKernel.finalized c.ty));
           let rt : (List ClosedKernel.CType) := Rust.collect (Rust.map (Rust.iter rc) (fun c =>
                     ClosedKernel.finalized c.ty));
           if (lt != rt) then
             none
           else
             (match (ClosedKernel.eval_query l) with
              | some «?3» =>
                  let a := «?3»;
                  (match (ClosedKernel.eval_query r) with
                   | some «?4» =>
                       let b := «?4»;
                       if (compare_names && (a.names != b.names)) then
                         none
                       else
                         if !(ClosedKernel.same_bag a.rows b.rows) then
                           none
                         else
                           some (Rust.len a.rows)
                   | none =>
                       none)
              | none =>
                  none)
       | none =>
           none)
  | none =>
      none

