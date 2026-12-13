import ReadonlyInput

/- Generated from the production AST and validation gates with --readonly. -/
namespace RustReadonly

inductive Node where
  | Statement
  | AfterMatchSkip
  | Align
  | AlignMetric
  | Assignment
  | BinaryOperator
  | BytesLiteral
  | CaseWhen
  | Corresponding
  | Cte
  | DataType
  | Expr
  | ExprWithAlias
  | FrameBound
  | FrameUnits
  | Function
  | FunctionArg
  | GroupBy
  | GroupByItem
  | HavingBound
  | Ident
  | IntervalLiteral
  | Join
  | JoinConstraint
  | JoinKind
  | LikePatterns
  | LikeQuantifier
  | Limit
  | Literal
  | MatchRecognize
  | NamedWindow
  | NullTreatment
  | ObjectName
  | OrderByExpr
  | Parameter
  | PatternQuantifier
  | PipeExprItem
  | PipeOperator
  | Query
  | QuoteStyle
  | RowPattern
  | SampleUnit
  | Select
  | SelectAs
  | SelectItem
  | SetExpr
  | SetOpMode
  | SetOperator
  | SetQuantifier
  | SqlOption
  | StringLiteral
  | StructExprField
  | StructField
  | SubscriptKind
  | TableFactor
  | TableSample
  | TableWithJoins
  | UnaryOperator
  | UnpivotColumns
  | WildcardOptions
  | WindowFrame
  | WindowSpec
  | WindowType
  | With
  deriving DecidableEq

def children : Node → List Node
  | .Statement => []
  | .AfterMatchSkip => []
  | .Align => [.AlignMetric, .Expr, .ExprWithAlias, .Ident]
  | .AlignMetric => [.Expr, .Ident]
  | .Assignment => [.Expr, .Ident]
  | .BinaryOperator => []
  | .BytesLiteral => [.QuoteStyle]
  | .CaseWhen => [.Expr]
  | .Corresponding => [.Ident]
  | .Cte => [.Ident, .Query]
  | .DataType => [.DataType, .StructField]
  | .Expr => [.BinaryOperator, .CaseWhen, .DataType, .Expr, .Function, .Ident, .LikePatterns, .LikeQuantifier, .Literal, .Parameter, .Query, .StructExprField, .StructField, .SubscriptKind, .UnaryOperator]
  | .ExprWithAlias => [.Expr, .Ident]
  | .FrameBound => [.Expr]
  | .FrameUnits => []
  | .Function => [.Expr, .FunctionArg, .HavingBound, .NullTreatment, .ObjectName, .OrderByExpr, .WindowType]
  | .FunctionArg => [.Expr, .ObjectName]
  | .GroupBy => [.GroupByItem]
  | .GroupByItem => [.Expr, .GroupByItem]
  | .HavingBound => [.Expr]
  | .Ident => []
  | .IntervalLiteral => [.Expr]
  | .Join => [.JoinConstraint, .JoinKind, .TableFactor]
  | .JoinConstraint => [.Expr, .Ident]
  | .JoinKind => []
  | .LikePatterns => [.Expr, .Query]
  | .LikeQuantifier => []
  | .Limit => [.Expr]
  | .Literal => [.BytesLiteral, .DataType, .IntervalLiteral, .StringLiteral]
  | .MatchRecognize => [.AfterMatchSkip, .Expr, .Ident, .OrderByExpr, .RowPattern, .SqlOption]
  | .NamedWindow => [.Ident, .WindowSpec]
  | .NullTreatment => []
  | .ObjectName => [.Ident]
  | .OrderByExpr => [.Expr]
  | .Parameter => []
  | .PatternQuantifier => []
  | .PipeExprItem => [.Expr, .Ident]
  | .PipeOperator => [.Align, .Assignment, .Corresponding, .Expr, .ExprWithAlias, .Function, .Ident, .Join, .Limit, .MatchRecognize, .OrderByExpr, .PipeExprItem, .Query, .SelectAs, .SelectItem, .SetOpMode, .SetOperator, .SetQuantifier, .TableSample, .UnpivotColumns]
  | .Query => [.Limit, .OrderByExpr, .PipeOperator, .SetExpr, .With]
  | .QuoteStyle => []
  | .RowPattern => [.Ident, .PatternQuantifier, .RowPattern]
  | .SampleUnit => []
  | .Select => [.Expr, .GroupBy, .NamedWindow, .SelectAs, .SelectItem, .TableWithJoins]
  | .SelectAs => []
  | .SelectItem => [.Expr, .Ident, .WildcardOptions]
  | .SetExpr => [.Corresponding, .Query, .Select, .SetExpr, .SetOpMode, .SetOperator, .SetQuantifier, .TableWithJoins]
  | .SetOpMode => []
  | .SetOperator => []
  | .SetQuantifier => []
  | .SqlOption => [.Expr, .Ident]
  | .StringLiteral => [.QuoteStyle]
  | .StructExprField => [.Expr, .Ident]
  | .StructField => [.DataType, .Ident, .SqlOption]
  | .SubscriptKind => []
  | .TableFactor => [.Align, .Expr, .ExprWithAlias, .Function, .Ident, .MatchRecognize, .ObjectName, .Query, .TableFactor, .TableSample, .TableWithJoins, .UnpivotColumns]
  | .TableSample => [.Expr, .Ident, .SampleUnit]
  | .TableWithJoins => [.Join, .TableFactor]
  | .UnaryOperator => []
  | .UnpivotColumns => [.Expr, .Ident]
  | .WildcardOptions => [.ExprWithAlias, .Ident]
  | .WindowFrame => [.FrameBound, .FrameUnits]
  | .WindowSpec => [.Expr, .Ident, .OrderByExpr, .WindowFrame]
  | .WindowType => [.Ident, .WindowSpec]
  | .With => [.Cte]

def shaped : Shape → Bool
  | .select | .fromTable => true
  | .subquery q => shaped q
  | .combine l r | .withCte l r => shaped l && shaped r

def writes (events : List Tag) := events.any (fun e => e != .query)
def dml (events : List Tag) := events.any (fun e => e != .query)

def validate (chars limit : Nat) (nonblank : Bool) (parsed : Option (List Root)) : Bool :=
  if (!nonblank || decide (chars > limit)) then false else
  match parsed with
  | some [.query shape events] =>
    if !shaped shape then false else
    if writes events || dml events then false else true
  | _ => false

def symbol (t : Token) (s : String) := t.kind == .symbol && t.text == s
def word (t : Token) (s : String) := t.kind == .word && t.text.toUpper == s

def beforeEnd (t : Token) := !symbol t ";"

def singleQuery (ts : Tokens) : Option Tokens := do
  let tail := ts.dropWhile beforeEnd
  if tail.any (fun t => !symbol t ";") then none else
    let stmt := ts.takeWhile beforeEnd
    let first ← stmt.find? (fun t => !symbol t "(")
    if word first "SELECT" || word first "WITH" then some stmt else none

def forbidden : List String := ["INTO", "CREATE", "MERGE", "SET", "ASSERT_ROWS_MODIFIED"]

def permitsToken (prev : Option Token) (t : Token) (next : Option Token) : Bool :=
  if t.kind != .word then true else
  if prev.any (fun p => symbol p ".") then true else
  let upper := t.text.toUpper
  if forbidden.contains upper then false else
  if upper == "FOR" && next.any (fun n => word n "UPDATE" || word n "SHARE") then false else true

def scan : Option Token → Tokens → Bool
  | _, [] => true
  | prev, t :: ts => permitsToken prev t ts.head? && scan (some t) ts

def warehouse (chars limit : Nat) (nonblank : Bool) (lexed : Option Tokens) : Bool :=
  if (!nonblank || decide (chars > limit)) then false else
  ((lexed.bind singleQuery).any (scan none))

end RustReadonly
