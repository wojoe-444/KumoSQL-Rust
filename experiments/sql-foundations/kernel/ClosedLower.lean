/- Generated with --kernel crates/kumosql-prover/src/closed_lower.rs. Do not edit: change the Rust and regenerate. -/
/- Mirrors the imported types of crates/kumosql-sql/src/ast.rs. Fields of types that are not imported are `Rust.Opaque`. -/
import KernelPrelude
import ClosedKernel

set_option linter.unusedVariables false

structure ClosedLower.KumosqlSql.Ast.Ident where
  value : String
  quoted : Bool

inductive ClosedLower.KumosqlSql.Ast.SetOperator where
  | Union : ClosedLower.KumosqlSql.Ast.SetOperator
  | Intersect : ClosedLower.KumosqlSql.Ast.SetOperator
  | Except : ClosedLower.KumosqlSql.Ast.SetOperator

inductive ClosedLower.KumosqlSql.Ast.SetQuantifier where
  | All : ClosedLower.KumosqlSql.Ast.SetQuantifier
  | Distinct : ClosedLower.KumosqlSql.Ast.SetQuantifier
  | None : ClosedLower.KumosqlSql.Ast.SetQuantifier

structure ClosedLower.KumosqlSql.Ast.WildcardOptions where
  except : (List ClosedLower.KumosqlSql.Ast.Ident)
  replace : (List Rust.Opaque)

inductive ClosedLower.KumosqlSql.Ast.UnaryOperator where
  | Not : ClosedLower.KumosqlSql.Ast.UnaryOperator
  | Minus : ClosedLower.KumosqlSql.Ast.UnaryOperator
  | Plus : ClosedLower.KumosqlSql.Ast.UnaryOperator
  | BitNot : ClosedLower.KumosqlSql.Ast.UnaryOperator

inductive ClosedLower.KumosqlSql.Ast.BinaryOperator where
  | Or : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | And : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Eq : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | NotEq : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Lt : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | LtEq : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Gt : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | GtEq : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | BitOr : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | BitXor : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | BitAnd : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | ShiftLeft : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | ShiftRight : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Plus : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Minus : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Multiply : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Divide : ClosedLower.KumosqlSql.Ast.BinaryOperator
  | Concat : ClosedLower.KumosqlSql.Ast.BinaryOperator

structure ClosedLower.KumosqlSql.Ast.StringLiteral where
  value : String
  raw : Bool
  quote : Rust.Opaque

inductive ClosedLower.KumosqlSql.Ast.Literal where
  | Null : ClosedLower.KumosqlSql.Ast.Literal
  | Bool : Bool → ClosedLower.KumosqlSql.Ast.Literal
  | Int : String → ClosedLower.KumosqlSql.Ast.Literal
  | Float : String → ClosedLower.KumosqlSql.Ast.Literal
  | Numeric : String → ClosedLower.KumosqlSql.Ast.Literal
  | BigNumeric : String → ClosedLower.KumosqlSql.Ast.Literal
  | String : ClosedLower.KumosqlSql.Ast.StringLiteral → ClosedLower.KumosqlSql.Ast.Literal
  | Bytes : Rust.Opaque → ClosedLower.KumosqlSql.Ast.Literal
  | Date : String → ClosedLower.KumosqlSql.Ast.Literal
  | Datetime : String → ClosedLower.KumosqlSql.Ast.Literal
  | Time : String → ClosedLower.KumosqlSql.Ast.Literal
  | Timestamp : String → ClosedLower.KumosqlSql.Ast.Literal
  | Interval : Rust.Opaque → ClosedLower.KumosqlSql.Ast.Literal
  | Json : String → ClosedLower.KumosqlSql.Ast.Literal
  | Range (element : Rust.Opaque) (value : String) : ClosedLower.KumosqlSql.Ast.Literal

mutual
inductive ClosedLower.KumosqlSql.Ast.Query where
  | mk («with» : (Option Rust.Opaque)) (body : ClosedLower.KumosqlSql.Ast.SetExpr) (order_by : (List Rust.Opaque)) (limit : (Option Rust.Opaque)) (pipes : (List Rust.Opaque)) : ClosedLower.KumosqlSql.Ast.Query
inductive ClosedLower.KumosqlSql.Ast.SetExpr where
  | Select : ClosedLower.KumosqlSql.Ast.Select → ClosedLower.KumosqlSql.Ast.SetExpr
  | Query : ClosedLower.KumosqlSql.Ast.Query → ClosedLower.KumosqlSql.Ast.SetExpr
  | SetOperation (op : ClosedLower.KumosqlSql.Ast.SetOperator) (quantifier : ClosedLower.KumosqlSql.Ast.SetQuantifier) (mode : (Option Rust.Opaque)) (corresponding : (Option Rust.Opaque)) (left : ClosedLower.KumosqlSql.Ast.SetExpr) (right : ClosedLower.KumosqlSql.Ast.SetExpr) : ClosedLower.KumosqlSql.Ast.SetExpr
  | From : (List ClosedLower.KumosqlSql.Ast.TableWithJoins) → ClosedLower.KumosqlSql.Ast.SetExpr
inductive ClosedLower.KumosqlSql.Ast.Select where
  | mk (distinct : Bool) (select_as : (Option Rust.Opaque)) (projection : (List ClosedLower.KumosqlSql.Ast.SelectItem)) («from» : (List ClosedLower.KumosqlSql.Ast.TableWithJoins)) (where_clause : (Option ClosedLower.KumosqlSql.Ast.Expr)) (group_by : (Option Rust.Opaque)) (having : (Option ClosedLower.KumosqlSql.Ast.Expr)) (qualify : (Option ClosedLower.KumosqlSql.Ast.Expr)) (window : (List Rust.Opaque)) : ClosedLower.KumosqlSql.Ast.Select
inductive ClosedLower.KumosqlSql.Ast.SelectItem where
  | Expr (expr : ClosedLower.KumosqlSql.Ast.Expr) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.SelectItem
  | Wildcard : ClosedLower.KumosqlSql.Ast.WildcardOptions → ClosedLower.KumosqlSql.Ast.SelectItem
  | QualifiedWildcard (qualifier : ClosedLower.KumosqlSql.Ast.Expr) (options : ClosedLower.KumosqlSql.Ast.WildcardOptions) : ClosedLower.KumosqlSql.Ast.SelectItem
inductive ClosedLower.KumosqlSql.Ast.TableWithJoins where
  | mk (relation : ClosedLower.KumosqlSql.Ast.TableFactor) (joins : (List Rust.Opaque)) : ClosedLower.KumosqlSql.Ast.TableWithJoins
inductive ClosedLower.KumosqlSql.Ast.TableFactor where
  | Table (name : Rust.Opaque) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) (system_time : (Option ClosedLower.KumosqlSql.Ast.Expr)) (sample : (Option Rust.Opaque)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | Derived (subquery : ClosedLower.KumosqlSql.Ast.Query) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) (sample : (Option Rust.Opaque)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | Unnest (array : ClosedLower.KumosqlSql.Ast.Expr) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) (with_offset : (Option (Option ClosedLower.KumosqlSql.Ast.Ident))) : ClosedLower.KumosqlSql.Ast.TableFactor
  | TableFunction (function : Rust.Opaque) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | NestedJoin (table : ClosedLower.KumosqlSql.Ast.TableWithJoins) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | Pivot (table : ClosedLower.KumosqlSql.Ast.TableFactor) (aggregates : (List Rust.Opaque)) (value_column : ClosedLower.KumosqlSql.Ast.Expr) (values : (List Rust.Opaque)) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | Unpivot (table : ClosedLower.KumosqlSql.Ast.TableFactor) (include_nulls : (Option Bool)) (value_columns : (List ClosedLower.KumosqlSql.Ast.Ident)) (name_column : ClosedLower.KumosqlSql.Ast.Ident) (columns : (List Rust.Opaque)) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | MatchRecognize (table : ClosedLower.KumosqlSql.Ast.TableFactor) (spec : Rust.Opaque) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
  | Align (table : ClosedLower.KumosqlSql.Ast.TableFactor) (spec : Rust.Opaque) (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : ClosedLower.KumosqlSql.Ast.TableFactor
inductive ClosedLower.KumosqlSql.Ast.Expr where
  | Identifier : ClosedLower.KumosqlSql.Ast.Ident → ClosedLower.KumosqlSql.Ast.Expr
  | CompoundIdentifier : (List ClosedLower.KumosqlSql.Ast.Ident) → ClosedLower.KumosqlSql.Ast.Expr
  | Literal : ClosedLower.KumosqlSql.Ast.Literal → ClosedLower.KumosqlSql.Ast.Expr
  | Parameter : Rust.Opaque → ClosedLower.KumosqlSql.Ast.Expr
  | UnaryOp (op : ClosedLower.KumosqlSql.Ast.UnaryOperator) (expr : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | BinaryOp (left : ClosedLower.KumosqlSql.Ast.Expr) (op : ClosedLower.KumosqlSql.Ast.BinaryOperator) (right : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | IsNull (expr : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | IsBool (expr : ClosedLower.KumosqlSql.Ast.Expr) (value : (Option Bool)) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | IsDistinctFrom (left : ClosedLower.KumosqlSql.Ast.Expr) (right : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | InList (expr : ClosedLower.KumosqlSql.Ast.Expr) (list : (List ClosedLower.KumosqlSql.Ast.Expr)) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | InSubquery (expr : ClosedLower.KumosqlSql.Ast.Expr) (subquery : ClosedLower.KumosqlSql.Ast.Query) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | InUnnest (expr : ClosedLower.KumosqlSql.Ast.Expr) (array : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | Between (expr : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) (low : ClosedLower.KumosqlSql.Ast.Expr) (high : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | Like (expr : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) (pattern : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | LikeQuantified (expr : ClosedLower.KumosqlSql.Ast.Expr) (negated : Bool) (quantifier : Rust.Opaque) (patterns : Rust.Opaque) : ClosedLower.KumosqlSql.Ast.Expr
  | Case (operand : (Option ClosedLower.KumosqlSql.Ast.Expr)) (branches : (List Rust.Opaque)) (else_result : (Option ClosedLower.KumosqlSql.Ast.Expr)) : ClosedLower.KumosqlSql.Ast.Expr
  | Cast (expr : ClosedLower.KumosqlSql.Ast.Expr) (data_type : Rust.Opaque) (safe : Bool) (format : (Option ClosedLower.KumosqlSql.Ast.Expr)) (time_zone : (Option ClosedLower.KumosqlSql.Ast.Expr)) : ClosedLower.KumosqlSql.Ast.Expr
  | Extract (part : ClosedLower.KumosqlSql.Ast.Expr) (expr : ClosedLower.KumosqlSql.Ast.Expr) (time_zone : (Option ClosedLower.KumosqlSql.Ast.Expr)) : ClosedLower.KumosqlSql.Ast.Expr
  | Struct (fields : (List Rust.Opaque)) (typed : (Option (List Rust.Opaque))) : ClosedLower.KumosqlSql.Ast.Expr
  | Tuple : (List ClosedLower.KumosqlSql.Ast.Expr) → ClosedLower.KumosqlSql.Ast.Expr
  | Array (elements : (List ClosedLower.KumosqlSql.Ast.Expr)) (element_type : (Option Rust.Opaque)) (keyword : Bool) : ClosedLower.KumosqlSql.Ast.Expr
  | ArraySubquery : ClosedLower.KumosqlSql.Ast.Query → ClosedLower.KumosqlSql.Ast.Expr
  | Subscript (expr : ClosedLower.KumosqlSql.Ast.Expr) (kind : Rust.Opaque) (index : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | FieldAccess (expr : ClosedLower.KumosqlSql.Ast.Expr) (field : ClosedLower.KumosqlSql.Ast.Ident) : ClosedLower.KumosqlSql.Ast.Expr
  | Function : Rust.Opaque → ClosedLower.KumosqlSql.Ast.Expr
  | Subquery : ClosedLower.KumosqlSql.Ast.Query → ClosedLower.KumosqlSql.Ast.Expr
  | Exists : ClosedLower.KumosqlSql.Ast.Query → ClosedLower.KumosqlSql.Ast.Expr
  | ScalarWith (bindings : (List (ClosedLower.KumosqlSql.Ast.Ident × ClosedLower.KumosqlSql.Ast.Expr))) (body : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | Lambda (params : (List ClosedLower.KumosqlSql.Ast.Ident)) (body : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | NamedArg (name : ClosedLower.KumosqlSql.Ast.Ident) (value : ClosedLower.KumosqlSql.Ast.Expr) : ClosedLower.KumosqlSql.Ast.Expr
  | Nested : ClosedLower.KumosqlSql.Ast.Expr → ClosedLower.KumosqlSql.Ast.Expr
  | Default : ClosedLower.KumosqlSql.Ast.Expr
end

def ClosedLower.KumosqlSql.Ast.Query.«with» : ClosedLower.KumosqlSql.Ast.Query → (Option Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Query.mk x _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Query.body : ClosedLower.KumosqlSql.Ast.Query → ClosedLower.KumosqlSql.Ast.SetExpr
  | ClosedLower.KumosqlSql.Ast.Query.mk _ x _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Query.order_by : ClosedLower.KumosqlSql.Ast.Query → (List Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Query.mk _ _ x _ _ => x

def ClosedLower.KumosqlSql.Ast.Query.limit : ClosedLower.KumosqlSql.Ast.Query → (Option Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Query.mk _ _ _ x _ => x

def ClosedLower.KumosqlSql.Ast.Query.pipes : ClosedLower.KumosqlSql.Ast.Query → (List Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Query.mk _ _ _ _ x => x

def ClosedLower.KumosqlSql.Ast.Select.distinct : ClosedLower.KumosqlSql.Ast.Select → Bool
  | ClosedLower.KumosqlSql.Ast.Select.mk x _ _ _ _ _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.select_as : ClosedLower.KumosqlSql.Ast.Select → (Option Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ x _ _ _ _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.projection : ClosedLower.KumosqlSql.Ast.Select → (List ClosedLower.KumosqlSql.Ast.SelectItem)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ x _ _ _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.«from» : ClosedLower.KumosqlSql.Ast.Select → (List ClosedLower.KumosqlSql.Ast.TableWithJoins)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ x _ _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.where_clause : ClosedLower.KumosqlSql.Ast.Select → (Option ClosedLower.KumosqlSql.Ast.Expr)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ _ x _ _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.group_by : ClosedLower.KumosqlSql.Ast.Select → (Option Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ _ _ x _ _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.having : ClosedLower.KumosqlSql.Ast.Select → (Option ClosedLower.KumosqlSql.Ast.Expr)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ _ _ _ x _ _ => x

def ClosedLower.KumosqlSql.Ast.Select.qualify : ClosedLower.KumosqlSql.Ast.Select → (Option ClosedLower.KumosqlSql.Ast.Expr)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ _ _ _ _ x _ => x

def ClosedLower.KumosqlSql.Ast.Select.window : ClosedLower.KumosqlSql.Ast.Select → (List Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.Select.mk _ _ _ _ _ _ _ _ x => x

def ClosedLower.KumosqlSql.Ast.TableWithJoins.relation : ClosedLower.KumosqlSql.Ast.TableWithJoins → ClosedLower.KumosqlSql.Ast.TableFactor
  | ClosedLower.KumosqlSql.Ast.TableWithJoins.mk x _ => x

def ClosedLower.KumosqlSql.Ast.TableWithJoins.joins : ClosedLower.KumosqlSql.Ast.TableWithJoins → (List Rust.Opaque)
  | ClosedLower.KumosqlSql.Ast.TableWithJoins.mk _ x => x

def ClosedLower.lower_ident (id : ClosedLower.KumosqlSql.Ast.Ident) : (Option String) :=
  if !(Rust.is_ascii id.value) then
    none
  else
    some (Rust.to_ascii_lowercase id.value)

def ClosedLower.lower_alias (alias : (Option ClosedLower.KumosqlSql.Ast.Ident)) : (Option (Option String)) :=
  match alias with
  | none =>
      some none
  | some a =>
      (match (ClosedLower.lower_ident a) with
       | some «?1» =>
           let name := «?1»;
           some (some name)
       | none =>
           none)

def ClosedLower.string_value (s : ClosedLower.KumosqlSql.Ast.StringLiteral) : String :=
  Rust.clone s.value

def ClosedLower.plain_wildcard (o : ClosedLower.KumosqlSql.Ast.WildcardOptions) : Bool :=
  ((Rust.is_empty o.except) && (Rust.is_empty o.replace))

def ClosedLower.lower_binop (op : ClosedLower.KumosqlSql.Ast.BinaryOperator) : (Option ClosedKernel.CBinOp) :=
  match op with
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Plus =>
      some ClosedKernel.CBinOp.Add
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Minus =>
      some ClosedKernel.CBinOp.Sub
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Multiply =>
      some ClosedKernel.CBinOp.Mul
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Eq =>
      some ClosedKernel.CBinOp.Eq
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.NotEq =>
      some ClosedKernel.CBinOp.NotEq
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Lt =>
      some ClosedKernel.CBinOp.Lt
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.LtEq =>
      some ClosedKernel.CBinOp.LtEq
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Gt =>
      some ClosedKernel.CBinOp.Gt
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.GtEq =>
      some ClosedKernel.CBinOp.GtEq
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.And =>
      some ClosedKernel.CBinOp.And
  | ClosedLower.KumosqlSql.Ast.BinaryOperator.Or =>
      some ClosedKernel.CBinOp.Or
  | _ =>
      none

def ClosedLower.lower_literal (lit : ClosedLower.KumosqlSql.Ast.Literal) : (Option ClosedKernel.CExpr) :=
  match lit with
  | ClosedLower.KumosqlSql.Ast.Literal.Null =>
      some ClosedKernel.CExpr.Null
  | ClosedLower.KumosqlSql.Ast.Literal.Bool b =>
      some (ClosedKernel.CExpr.Bool b)
  | ClosedLower.KumosqlSql.Ast.Literal.Int text =>
      Rust.map (ClosedKernel.parse_int_literal text) ClosedKernel.CExpr.Int
  | ClosedLower.KumosqlSql.Ast.Literal.String s =>
      some (ClosedKernel.CExpr.Str (ClosedLower.string_value s))
  | _ =>
      none

mutual
def ClosedLower.lower_expr (e : ClosedLower.KumosqlSql.Ast.Expr) : (Option ClosedKernel.CExpr) :=
  match e with
  | ClosedLower.KumosqlSql.Ast.Expr.Nested inner =>
      ClosedLower.lower_expr inner
  | ClosedLower.KumosqlSql.Ast.Expr.Literal lit =>
      ClosedLower.lower_literal lit
  | ClosedLower.KumosqlSql.Ast.Expr.Identifier id =>
      (match (ClosedLower.lower_ident id) with
       | some «?1» =>
           let name := «?1»;
           some (ClosedKernel.CExpr.Column [name])
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.Expr.CompoundIdentifier parts =>
      (match (Rust.as_slice parts) with
       | [column] =>
           (match (ClosedLower.lower_ident column) with
            | some «?2» =>
                let name := «?2»;
                some (ClosedKernel.CExpr.Column [name])
            | none =>
                none)
       | [alias, column] =>
           (match (ClosedLower.lower_ident alias) with
            | some «?3» =>
                let qualifier := «?3»;
                (match (ClosedLower.lower_ident column) with
                 | some «?4» =>
                     let name := «?4»;
                     some (ClosedKernel.CExpr.Column [qualifier, name])
                 | none =>
                     none)
            | none =>
                none)
       | _ =>
           none)
  | ClosedLower.KumosqlSql.Ast.Expr.UnaryOp ClosedLower.KumosqlSql.Ast.UnaryOperator.Minus expr =>
      (match (ClosedLower.lower_expr expr) with
       | some «?5» =>
           let x := «?5»;
           some (ClosedKernel.CExpr.Neg x)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.Expr.UnaryOp ClosedLower.KumosqlSql.Ast.UnaryOperator.Not expr =>
      (match (ClosedLower.lower_expr expr) with
       | some «?6» =>
           let x := «?6»;
           some (ClosedKernel.CExpr.Not x)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.Expr.IsNull expr negated =>
      (match (ClosedLower.lower_expr expr) with
       | some «?7» =>
           let x := «?7»;
           some (ClosedKernel.CExpr.IsNull x negated)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.Expr.BinaryOp left op right =>
      (match (ClosedLower.lower_binop op) with
       | some «?8» =>
           let o := «?8»;
           (match (ClosedLower.lower_expr left) with
            | some «?9» =>
                let l := «?9»;
                (match (ClosedLower.lower_expr right) with
                 | some «?10» =>
                     let r := «?10»;
                     some (ClosedKernel.CExpr.Binary l o r)
                 | none =>
                     none)
            | none =>
                none)
       | none =>
           none)
  | _ =>
      none
termination_by structural e

end

mutual
def ClosedLower.implicit_name (e : ClosedLower.KumosqlSql.Ast.Expr) : (Option String) :=
  match e with
  | ClosedLower.KumosqlSql.Ast.Expr.Identifier id =>
      some (Rust.clone id.value)
  | ClosedLower.KumosqlSql.Ast.Expr.CompoundIdentifier parts =>
      Rust.map (Rust.last parts) (fun p =>
           Rust.clone p.value)
  | ClosedLower.KumosqlSql.Ast.Expr.Nested inner =>
      ClosedLower.implicit_name inner
  | _ =>
      none
termination_by structural e

end

def ClosedLower.lower_item (item : ClosedLower.KumosqlSql.Ast.SelectItem) : (Option ClosedKernel.CItem) :=
  match item with
  | ClosedLower.KumosqlSql.Ast.SelectItem.Expr expr alias =>
      (match (ClosedLower.lower_expr expr) with
       | some «?1» =>
           let x := «?1»;
           (match (ClosedLower.lower_alias alias) with
            | some «?2» =>
                let explicit := «?2»;
                let implicit := Rust.map (ClosedLower.implicit_name expr) (fun n =>
                       Rust.to_ascii_lowercase n);
                some (ClosedKernel.CItem.Expr (Rust.or explicit implicit) x)
            | none =>
                none)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.SelectItem.Wildcard o =>
      Rust.then_some (ClosedLower.plain_wildcard o) ClosedKernel.CItem.Star
  | ClosedLower.KumosqlSql.Ast.SelectItem.QualifiedWildcard _ _ =>
      none

mutual
def ClosedLower.lower_items (items : (List ClosedLower.KumosqlSql.Ast.SelectItem)) : (Option (List ClosedKernel.CItem)) :=
  match items with
  | [] =>
      some []
  | item :: rest =>
      (match (ClosedLower.lower_item item) with
       | some «?1» =>
           let head := «?1»;
           (match (ClosedLower.lower_items rest) with
            | some «?2» =>
                let tail := «?2»;
                some (Rust.collect (Rust.chain (Rust.into_iter [head]) tail))
            | none =>
                none)
       | none =>
           none)
termination_by structural items

end

def ClosedLower.lower_filter (w : (Option ClosedLower.KumosqlSql.Ast.Expr)) : (Option (Option ClosedKernel.CExpr)) :=
  match w with
  | none =>
      some none
  | some e =>
      (match (ClosedLower.lower_expr e) with
       | some «?1» =>
           let x := «?1»;
           some (some x)
       | none =>
           none)

mutual
def ClosedLower.lower_sources («from» : (List ClosedLower.KumosqlSql.Ast.TableWithJoins)) : (Option (List ClosedKernel.CSource)) :=
  match «from» with
  | [] =>
      some []
  | first :: rest =>
      (match first with
       | ClosedLower.KumosqlSql.Ast.TableWithJoins.mk relation joins =>
           if !(Rust.is_empty joins) then
             none
           else
             (match relation with
              | ClosedLower.KumosqlSql.Ast.TableFactor.Derived subquery alias none =>
                  (match (ClosedLower.lower_query subquery) with
                   | some «?1» =>
                       let query := «?1»;
                       (match (ClosedLower.lower_alias alias) with
                        | some «?2» =>
                            let alias := «?2»;
                            let source := ClosedKernel.CSource.mk alias query;
                            (match (ClosedLower.lower_sources rest) with
                             | some «?3» =>
                                 let tail := «?3»;
                                 some (Rust.collect (Rust.chain (Rust.into_iter [source]) tail))
                             | none =>
                                 none)
                        | none =>
                            none)
                   | none =>
                       none)
              | _ =>
                  none))
termination_by structural «from»

def ClosedLower.lower_select (s : ClosedLower.KumosqlSql.Ast.Select) : (Option ClosedKernel.CSelect) :=
  match s with
  | ClosedLower.KumosqlSql.Ast.Select.mk distinct select_as projection «from» where_clause group_by having qualify window =>
      if (((((distinct || (Rust.is_some select_as)) || (Rust.is_some group_by)) || (Rust.is_some having)) || (Rust.is_some qualify)) || (!(Rust.is_empty window))) then
        none
      else
        (match (ClosedLower.lower_sources «from») with
         | some «?1» =>
             let sources := «?1»;
             (match (ClosedLower.lower_filter where_clause) with
              | some «?2» =>
                  let filter := «?2»;
                  (match (ClosedLower.lower_items projection) with
                   | some «?3» =>
                       let items := «?3»;
                       some (ClosedKernel.CSelect.mk sources filter items)
                   | none =>
                       none)
              | none =>
                  none)
         | none =>
             none)
termination_by structural s

def ClosedLower.lower_set (body : ClosedLower.KumosqlSql.Ast.SetExpr) : (Option ClosedKernel.CQuery) :=
  match body with
  | ClosedLower.KumosqlSql.Ast.SetExpr.Select s =>
      (match (ClosedLower.lower_select s) with
       | some «?1» =>
           let sel := «?1»;
           some (ClosedKernel.CQuery.Select sel)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.SetExpr.Query q =>
      (match (ClosedLower.lower_query q) with
       | some «?2» =>
           let inner := «?2»;
           some (ClosedKernel.CQuery.Paren inner)
       | none =>
           none)
  | ClosedLower.KumosqlSql.Ast.SetExpr.SetOperation ClosedLower.KumosqlSql.Ast.SetOperator.Union ClosedLower.KumosqlSql.Ast.SetQuantifier.All none none left right =>
      (match (ClosedLower.lower_set left) with
       | some «?3» =>
           let l := «?3»;
           (match (ClosedLower.lower_set right) with
            | some «?4» =>
                let r := «?4»;
                some (ClosedKernel.CQuery.UnionAll l r)
            | none =>
                none)
       | none =>
           none)
  | _ =>
      none
termination_by structural body

def ClosedLower.lower_query (q : ClosedLower.KumosqlSql.Ast.Query) : (Option ClosedKernel.CQuery) :=
  match q with
  | ClosedLower.KumosqlSql.Ast.Query.mk «with» body order_by limit pipes =>
      if ((((Rust.is_some «with») || (!(Rust.is_empty order_by))) || (Rust.is_some limit)) || (!(Rust.is_empty pipes))) then
        none
      else
        ClosedLower.lower_set body
termination_by structural q

end

def ClosedLower.decide_queries (l : ClosedLower.KumosqlSql.Ast.Query) (r : ClosedLower.KumosqlSql.Ast.Query) (compare_names : Bool) : (Option Nat) :=
  match (ClosedLower.lower_query l) with
  | some «?1» =>
      let lk := «?1»;
      (match (ClosedLower.lower_query r) with
       | some «?2» =>
           let rk := «?2»;
           ClosedKernel.decide lk rk compare_names
       | none =>
           none)
  | none =>
      none

