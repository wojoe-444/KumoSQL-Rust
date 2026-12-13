import FloatWalkInput

/- Generated with --float-walk. Only the conjunction of callbacks matters.
   Group pipe-specific visit_query checks with the corresponding pipe. -/
namespace FloatWalk
open FloatGuard

def walk : Node → List Event
  | .query ctes body orders counts offsets pipes =>
    ctes.flatMap walk ++ body.flatMap walk ++ orders.flatMap walk ++ counts.flatMap walk ++
      offsets.flatMap walk ++ pipes.flatMap walk
  | .setOp lhs rhs => lhs.flatMap walk ++ rhs.flatMap walk
  | .select items sources filters groups having qualify windows =>
    items.flatMap walk ++ sources.flatMap walk ++ filters.flatMap walk ++ groups.flatMap walk ++
      having.flatMap walk ++ qualify.flatMap walk ++ windows.flatMap walk
  | .star qualifier replacements => qualifier.flatMap walk ++ replacements.flatMap walk
  | .order value collate => value.flatMap walk ++ collate.flatMap walk
  | .window parts orders starts ends =>
    parts.flatMap walk ++ orders.flatMap walk ++ starts.flatMap walk ++ ends.flatMap walk
  | .fromItem relation joins => relation.flatMap walk ++ joins.flatMap walk
  | .join relation condition => relation.flatMap walk ++ condition.flatMap walk
  | .table times sample => .table :: (times.flatMap walk ++ sample.flatMap walk)
  | .derived sub sample => .derived :: (sub.flatMap walk ++ sample.flatMap walk)
  | .nestedJoin sources => .join :: sources.flatMap walk
  | .otherFactor contents => .otherFactor :: contents.flatMap walk
  | .pipeCall args => [Event.otherFactor] ++ args.flatMap walk
  | .unpivot keys => keys.flatMap walk
  | .patternSpec parts orders measures defs opts =>
    parts.flatMap walk ++ orders.flatMap walk ++ measures.flatMap walk ++
      defs.flatMap walk ++ opts.flatMap walk
  | .patternOrder value collate => value.flatMap walk ++ collate.flatMap walk
  | .call name args having orders limits windows =>
    .call name :: (args.flatMap walk ++ having.flatMap walk ++ orders.flatMap walk ++
      limits.flatMap walk ++ windows.flatMap walk)
  | .binary divide lhs rhs =>
    (if divide then .division else .otherBinary) :: (lhs.flatMap walk ++ rhs.flatMap walk)
  | .caseArm condition result => condition.flatMap walk ++ result.flatMap walk
  | .cast target operand formats zones =>
    .cast target :: (operand.flatMap walk ++ formats.flatMap walk ++ zones.flatMap walk)
  | .expr event args => event :: args.flatMap walk
  | .group contents => contents.flatMap walk

end FloatWalk
