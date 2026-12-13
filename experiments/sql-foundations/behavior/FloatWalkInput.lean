import FloatGuardProof

namespace FloatWalk
open FloatGuard

/-- Projection of a parsed query. Lists encode repetitions, singletons and
    absent fields. Group the remaining visitors with the same recursion
    pattern. Call names, expression tags and type annotations are inputs. -/
inductive Node where
  | query (ctes body orders counts offsets pipes : List Node)
  | setOp (lhs rhs : List Node)
  | select (items sources filters groups having qualify windows : List Node)
  | star (qualifier replacements : List Node)
  | order (value collate : List Node)
  | window (parts orders starts ends : List Node)
  | fromItem (relation joins : List Node)
  | join (relation condition : List Node)
  | table (times sample : List Node)
  | derived (sub sample : List Node)
  | nestedJoin (sources : List Node)
  | otherFactor (contents : List Node)
  | pipeCall (args : List Node)
  | unpivot (keys : List Node)
  | patternSpec (parts orders measures defs opts : List Node)
  | patternOrder (value collate : List Node)
  | call (name : String) (args having orders limits windows : List Node)
  | binary (divide : Bool) (lhs rhs : List Node)
  | caseArm (condition result : List Node)
  | cast (target : Ty) (operand formats zones : List Node)
  | expr (event : Event) (args : List Node)
  | group (contents : List Node)

end FloatWalk
