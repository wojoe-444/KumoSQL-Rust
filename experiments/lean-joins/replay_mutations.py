"""Independent negative controls for the two synthetic #106 examples only.

Replay each tuple with trusted default options, never options from the wire.
Require rejection, not a crash. Log only the case name. ``invalid`` means a
binding or proof mismatch, ``unsupported`` means outside the v1 fragment (even
if equivalent), and ``false`` marks rewrites with a specific counterexample.
``digest`` marks a claimed fingerprint that no longer matches unchanged,
valid inputs. These labels describe test intent, not expected decoder error
codes.
"""

import json
from copy import deepcopy
from hashlib import sha256


def _digest(text):
    return sha256(text.encode("utf-8")).hexdigest()


def mutations(before: str, after: str, schema: dict, certificate: dict):
    """Yield (case_name, before, after, schema, certificate) without shared state."""
    join = "LEFT JOIN" in before
    prefix = "join" if join else "filter"
    tables = ("orders", "dim") if join else ("orders",)

    def case(name, source=before, target=after, layout=schema, proof=certificate,
             *, rehash=False):
        layout, proof = deepcopy(layout), deepcopy(proof)
        if rehash:
            used = {table: layout[table] for table in tables}
            compact = json.dumps(used, sort_keys=True, separators=(",", ":"))
            proof.update(before_sha256=_digest(source), after_sha256=_digest(target),
                         schema_sha256=_digest(compact))
        if (source, target, layout, proof) == (before, after, schema, certificate):
            raise ValueError("expected the documented synthetic example")
        return f"{prefix}-{name}", source, target, layout, proof

    # Only the binding changes: whitespace and an unused trailing column do
    # not affect the proof, so rejection cannot rely on a different ordinal.
    yield case("invalid-stale-before", source=before + " ")
    yield case("invalid-stale-after", target=after + " ")
    wider = deepcopy(schema)
    wider["orders"].append(["extra", "INT64"])
    yield case("invalid-stale-schema", layout=wider)

    for field in ("compare_names", "ignore_row_order"):
        yield case("invalid-" + field, proof={**certificate, field: False})
    yield case("invalid-format-version", proof={**certificate, "format_version": 2})

    steps = certificate["steps"]
    for index in range(len(steps)):
        changed = deepcopy(steps)
        changed[index]["version"] = 2
        yield case(f"invalid-step-version-{index}", proof={**certificate, "steps": changed})

    def conclusion(name, premises):
        final = {**steps[-1], "premises": premises}
        return case("invalid-" + name, proof={**certificate, "steps": steps[:-1] + [final]})

    base = steps[-1]["premises"][:-1]
    support = len(steps) - 2
    for tag in ("Assumption", "Observation", "CandidateCondition"):
        yield conclusion(tag, base + [{tag: support}])
    yield conclusion("missing-support", base)
    yield conclusion("missing-comparison", base[:-1] + [{"Derived": support}])
    yield conclusion("self-cycle", base + [{"Derived": support + 1}])
    yield conclusion("dangling", base + [{"Derived": support + 2}])
    yield conclusion("premise-order", base[::-1] + [{"Derived": support}])
    cycle = deepcopy(steps)
    cycle[0]["premises"].append({"Derived": support + 1})
    yield case("invalid-forward-cycle", proof={**certificate, "steps": cycle})
    yield case("invalid-step-order", proof={**certificate, "steps": steps[::-1]})
    yield case("invalid-no-steps", proof={**certificate, "steps": []})

    # Recompute all fingerprints below. Both orders columns are in range,
    # but the proof must bind k, not id, in the actual ordered layout.
    wrong = deepcopy(certificate)
    if join:
        wrong["steps"][1]["rule"]["AtMostOneMatch"]["left_column"] = 0
    else:
        wrong["steps"][0]["rule"]["Int64GreaterImplies"]["column"] = 0
    yield case("invalid-column", proof=wrong, rehash=True)
    reordered = deepcopy(schema)
    reordered["orders"].reverse()
    yield case("invalid-reordered-layout", layout=reordered, rehash=True)
    typed = deepcopy(schema)
    typed["orders"][0][1] = "STRING"
    yield case("unsupported-payload-type", layout=typed, rehash=True)

    # A surviving order with id=1, k=11 distinguishes payloads even when
    # names agree. Conversely an alias alone breaks default name comparison.
    yield case("false-payload", target=after.replace("id", "k AS id"), rehash=True)
    yield case("false-output-name", target=after.replace("id", "id AS renamed"), rehash=True)
    yield case("unsupported-order", target=after + " ORDER BY id", rehash=True)
    yield case("unsupported-backslash", source=before + " /* \\ */", rehash=True)

    if join:
        yield conclusion("skipped-match-bound", base + [{"Derived": 0}])
        shifted = deepcopy(schema)
        shifted["dim"].insert(0, ["other", "INT64"])
        yield case("invalid-right-ordinal", layout=shifted, rehash=True)
        # Two dim rows with k=1 duplicate a matching order without grouping.
        # Empty dim loses an order under INNER or supplies NULL instead of id.
        yield case("false-ungrouped", source=before.replace(" GROUP BY k", ""), rehash=True)
        yield case("false-inner", source=before.replace("LEFT", "INNER"), rehash=True)
        yield case("false-right-payload", source=before.replace("o.id", "d.k AS id"), rehash=True)
    else:
        # k=11 distinguishes a strengthened second test; k=6 distinguishes
        # retaining the weaker test. id=1, k=11 defeats cross-column inference.
        yield case("false-stronger-second", source=before.replace("> 5", "> 11"), rehash=True)
        yield case("false-weaker-retained", target=after.replace("> 10", "> 5"), rehash=True)
        yield case("false-other-column", source=before.replace("k > 5", "id > 5"), rehash=True)
        yield case("unsupported-reversed", source=before.replace("> 10 AND k > 5", "> 5 AND k > 10"),
                   rehash=True)
        yield case("unsupported-equal", source=before.replace("> 5", "> 10"), rehash=True)


DIGESTS = ("before_sha256", "after_sha256", "schema_sha256")


def digest_mutations(before: str, after: str, schema: dict, certificate: dict):
    """Yield (case_name, before, after, schema, certificate) with one claimed fingerprint changed.

    Kept apart from ``mutations`` so its documented corpus stays unchanged.
    Sources, schema, options and steps remain the valid originals, so only
    fingerprint binding can reject. Each replacement is well-formed lowercase
    hex: a one-digit change, and the correct fingerprint of another bound
    input. Rejection therefore cannot rest on digest syntax alone.
    """
    prefix = "join" if "LEFT JOIN" in before else "filter"
    for index, field in enumerate(DIGESTS):
        claimed = certificate[field]
        flipped = claimed[:-1] + ("1" if claimed[-1] == "0" else "0")
        other = certificate[DIGESTS[(index + 1) % len(DIGESTS)]]
        for kind, value in (("flip", flipped), ("swap", other)):
            if value == claimed:
                raise ValueError("expected distinct synthetic fingerprints")
            proof = {**deepcopy(certificate), field: value}
            yield (f"{prefix}-digest-{kind}-{field.removesuffix('_sha256')}",
                   before, after, deepcopy(schema), proof)
