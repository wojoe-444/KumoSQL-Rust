# What a BigQuery equivalence verdict guarantees

This is the target contract for #90, including scoring (#92) and rule review
(#94). The existing Rust statuses are evidence to interpret. They do not
certify that every obligation below was checked.

## Decision table

First fix the question. For the same finite database, bindings, parameter
values and evaluation context, compare two valid read-only queries. Quantify
over **every** admissible input, including empty tables, duplicates and NULLs.
The default observation is the ordered output schema and an unordered bag of
typed rows. For each row r require count(left, r) = count(right, r).
Compare independent permitted executions, even for identical query text.

| Analyst outcome | Required evidence | Automatic production substitution |
| --- | --- | --- |
| Unconditional | For every input both queries finish without SQL errors and all executions agree on the full requested observation, without extra hypotheses | Eligible only after the production checks below |
| Scoped | Universal proof for an explicitly narrower observation or domain, e.g. positions only, unordered when order matters, or inputs where both succeed | Refuse outside that scope |
| Conditional | A proved implication under listed additional premises, e.g. uniqueness or coupled tie breaking. Retain any scope restrictions | Refuse while any premise remains external |
| Witnessed difference | One admissible input with a checked discrepancy in the requested observation, e.g. one copy versus two | Refuse and show the discrepancy |
| Unresolved | Missing obligation, unsupported construct, inconclusive search or exhausted budget | Refuse and identify the cause |

Score the original question. A checked witness against it takes precedence
over a narrower theorem. Keep the theorem separately with its restrictions.
A witness violating a premise cannot refute the restricted claim. A proposed
fix without a proof of sufficiency is a hint only. Record unsupported and
timed out separately from ordinary unknown. A wrong answer is a scoring
failure, never additional coverage.

## Inputs and dependencies

Record the run mode separately from the facts actually used. Retain their
sources, scope and dependencies through every step, including containment.

| Mode | Admissible evidence |
| --- | --- |
| SQL only | Query text, including CTEs, literals, casts and language guarantees. Quantify over all compatible resolutions of unknowns |
| Names and types | Also bind supplied column names and types, including known comparison metadata. No key, range or non-NULL promises |
| Upstream derived | Also use facts proved from the supplied upstream SQL at the bound model version. Preserve schema dependencies and prove the input really is that output |
| Authorized assumptions | Also use explicitly admitted premises for this operation and scope. List each consumed premise and label dependent results conditional |

A theorem can be unconditional for a resolved schema or composed project
without being SQL-only. An upstream proof that consumes a contract inherits
it. A declaration, passing sample, inferred business key or solver suggestion
does not authorize a fact. Never silently retry a weaker mode with stronger
inputs.
