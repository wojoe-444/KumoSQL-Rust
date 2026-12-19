"""Check the repository's Lean modules in fresh, isolated import paths."""

from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
LEAN = shutil.which("lean")
PIN = (HERE / "lean-joins/lean-toolchain").read_text().strip().split(":v")[1]
_LEAN_VERSION = None
_REPLAY_BINS = {}
_PRINT_LOCK = threading.Lock()


def _workers():
    return max(1, min(8, os.cpu_count() or 2))


def _log(*args):
    with _PRINT_LOCK:
        print(*args, flush=True)


def _atomic_copy(src, dst):
    dst.parent.mkdir(parents=True, exist_ok=True)
    tmp_dst = dst.with_name(f".{dst.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    shutil.copy2(src, tmp_dst)
    os.replace(tmp_dst, dst)


def compile_module(source, out, paths, quiet=False):
    env = dict(os.environ, LEAN_PATH=os.pathsep.join(map(str, paths)))
    env.pop("LEAN_SRC_PATH", None)
    result = subprocess.run(
        [LEAN, "-j1", "-DwarningAsError=true", "-o", out / (source.stem + ".olean"), source.name],
        cwd=source.parent, env=env, capture_output=True, encoding="utf-8", timeout=240,
    )
    if result.returncode:
        raise RuntimeError(result.stdout + result.stderr)
    for report in re.findall(r"depends on axioms: \[([^\]]*)\]", result.stdout):
        if {item.strip() for item in report.split(",")} - {"propext", "Classical.choice", "Quot.sound"}:
            raise RuntimeError(f"Unexpected axiom in {source.name}: {report}")
    if not quiet:
        _log("Checked", source.name)


def build(sources, out, paths, cache_dir=None, external_keys=None):
    """Compile Lean modules in DAG-parallel topological order.

    Never resolves an import to a stale .olean in a working directory.
    When `cache_dir` is set, caches verified .olean artifacts keyed by the exact
    Lean version, compiler flags, module stem, source bytes, and resolved
    transitive import keys for this namespace graph.
    """
    pending = {src.stem: src for src in sources}
    if len(pending) != len(sources):
        raise RuntimeError("Duplicate Lean module name in one import path")
    external = dict(external_keys or {})
    src_bytes = {}
    all_imports = {}
    deps = {}
    rdeps = {name: [] for name in pending}
    for name, src in pending.items():
        raw = src.read_bytes()
        text = raw.decode("utf-8")
        if re.search(r"\b(sorry|admit|axiom|native_decide)\b", text):
            raise RuntimeError(f"Unsupported declaration or tactic in {src.name}")
        src_bytes[name] = raw
        imps = re.findall(r"^import (\w+)", text, re.M)
        all_imports[name] = imps
        local = set(imps) & pending.keys()
        deps[name] = local
        for d in local:
            rdeps[d].append(name)

    # Validate DAG acyclicity and compute content-addressed keys in topological order.
    indeg = {name: len(local) for name, local in deps.items()}
    order = []
    ready = sorted(name for name, d in indeg.items() if d == 0)
    while ready:
        name = ready.pop(0)
        order.append(name)
        for nxt in rdeps[name]:
            indeg[nxt] -= 1
            if indeg[nxt] == 0:
                ready.append(nxt)
    if len(order) != len(pending):
        cycle = sorted(set(pending) - set(order))
        raise RuntimeError(f"Cycle in Lean modules: {cycle}")

    lean_ver = _LEAN_VERSION or PIN
    keys = {}
    for name in order:
        h = hashlib.sha256()
        h.update(f"{lean_ver}\0-j1 -DwarningAsError=true\0{name}\0".encode("utf-8"))
        h.update(hashlib.sha256(src_bytes[name]).hexdigest().encode("ascii"))
        h.update(b"\0")
        imp_parts = []
        for imp in sorted(set(all_imports[name])):
            if imp in keys:
                imp_parts.append(f"{imp}={keys[imp]}")
            elif imp in external:
                imp_parts.append(f"{imp}={external[imp]}")
            else:
                imp_parts.append(f"{imp}=std")
        h.update(",".join(imp_parts).encode("ascii"))
        keys[name] = h.hexdigest()

    def cache_path(name):
        if cache_dir is None:
            return None
        k = keys[name]
        return Path(cache_dir) / k[:2] / f"{k}.olean"

    def run_one(name):
        src = pending[name]
        cpath = cache_path(name)
        target = out / f"{name}.olean"
        if cpath is not None and cpath.is_file():
            _atomic_copy(cpath, target)
            return name, True
        compile_module(src, out, paths, quiet=True)
        if cpath is not None:
            _atomic_copy(target, cpath)
        return name, False

    rem = {name: len(local) for name, local in deps.items()}
    hits = 0
    compiled = 0
    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        in_flight = {}
        for name in sorted(n for n, d in rem.items() if d == 0):
            in_flight[pool.submit(run_one, name)] = name
        while in_flight:
            done, _ = wait(in_flight, return_when=FIRST_COMPLETED)
            for fut in done:
                in_flight.pop(fut)
                name, was_hit = fut.result()
                if was_hit:
                    hits += 1
                else:
                    compiled += 1
                for nxt in rdeps[name]:
                    rem[nxt] -= 1
                    if rem[nxt] == 0:
                        in_flight[pool.submit(run_one, nxt)] = nxt
    if cache_dir is not None:
        _log(f"Built {len(order)} Lean modules ({hits} cached, {compiled} compiled)")
    else:
        _log(f"Built {len(order)} Lean modules ({compiled} compiled)")
    return keys


REPLAY_BUILD_TARGETS = [
    ("kumosql-bq", True, []),
    ("kumosql-eval", True, [
        "lean_behavior", "lean_arrays", "lean_text", "lean_codecs",
        "safe_boundaries", "lean_conditionals", "lean_search",
    ]),
    ("kumosql-pipeline", False, ["lean_scanner"]),
    ("kumosql-prover", True, [
        "closed_bags", "containment_admission", "dynamic_identity", "lean_rule_boundaries",
    ]),
    ("kumosql-rewrite", True, ["lean_ordered", "ternary_partition"]),
    ("kumosql-sql", True, ["lean_operators", "lean_literals", "lean_sentinels"]),
]


def prebuild_replay_tests(targets=REPLAY_BUILD_TARGETS):
    """Compile only the Rust test targets that check_lean.py replays, once."""
    bins = {}
    for pkg, include_lib, tests in targets:
        cmd = ["cargo", "test", "--locked", "--no-run", "--message-format=json", "-p", pkg]
        if include_lib:
            cmd.append("--lib")
        for t in tests:
            cmd.extend(["--test", t])
        result = subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8", check=True)
        for line in result.stdout.splitlines():
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("reason") != "compiler-artifact" or not msg.get("executable"):
                continue
            target = msg.get("target") or {}
            kinds = target.get("kind") or []
            manifest_dir = Path(msg["manifest_path"]).parent
            exe = msg["executable"]
            if "lib" in kinds and msg.get("profile", {}).get("test"):
                bins[(pkg, "lib", None)] = (exe, manifest_dir)
            elif "test" in kinds:
                bins[(pkg, "test", target.get("name"))] = (exe, manifest_dir)
    _REPLAY_BINS.update(bins)


def _run_cargo_test(cmd):
    """Invoke a prebuilt Rust test binary directly when available, else cargo test."""
    if _REPLAY_BINS and cmd[:4] == ["cargo", "test", "--locked", "-p"]:
        pkg = cmd[4]
        i = 5
        key = None
        if i < len(cmd) and cmd[i] == "--lib":
            key = (pkg, "lib", None)
            i += 1
        elif i + 1 < len(cmd) and cmd[i] == "--test":
            key = (pkg, "test", cmd[i + 1])
            i += 2
        if key in _REPLAY_BINS:
            exe, manifest_dir = _REPLAY_BINS[key]
            sep = cmd.index("--", i) if "--" in cmd[i:] else len(cmd)
            test_args = cmd[i:sep] + cmd[sep + 1:]
            env = dict(os.environ, CARGO_MANIFEST_DIR=str(manifest_dir))
            return subprocess.run(
                [exe, *test_args],
                cwd=manifest_dir, env=env,
                stdout=subprocess.PIPE, encoding="utf-8", check=True,
            )
    return subprocess.run(cmd, cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8", check=True)


def observations(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-eval", "--test", "lean_behavior",
         "--", "--ignored", "--nocapture", "--test-threads=1"])
    lines = result.stdout.splitlines()
    summary = next(line for line in lines if line.startswith("COVERAGE "))
    print(summary, flush=True)
    files = int(summary.split()[1])
    examples = [line.partition("LEAN ")[2] for line in lines if "LEAN example :" in line]
    counts = {
        "Front.allow": 3 * files,
        "Front.report": files,
        "Front.partition": files - 1,  # one deliberately malformed SQLX file
        "Bags.combine": 64,
        "Aggregates.sum64": 32,
        "DecimalSQL.arithmetic": 2 * 11 * 4,
        "DecimalSQL.round": 2 * (12 * 3 + 6 * 2),
        "DecimalSQL.aggregate": 2 * 9 * 2,
        "DecimalSQL.textValue": 2 * 10,
        "Numbering.ranks": 6,  # four reference cases, one with three partitions
        "WindowReplay.observed": 18,
        "WindowReplay.ranges": 2,
    }
    if any(sum(name in line for line in examples) != count for name, count in counts.items()):
        sys.exit("Incomplete Rust observation stream")
    src = tmp / "FixtureReplay.lean"
    imports = "import Front\nimport Bags\nimport Aggregates\nimport DecimalSQL\nimport WindowReplay\n"
    src.write_text(imports + "\n".join(examples) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean verified {len(examples)} observations from Rust")
    return files


def predicates(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "logic::lean::replay_boolean_search", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    records = re.findall(r"PRED (\d+) ((?:certified|separated) .+)", result.stdout)
    if [int(i) for i, _ in records] != list(range(23)):
        sys.exit("Missing, repeated or unexpected Boolean decision")
    lines = ["import PredicateReplay", "open PredicateReplay"]
    for i, term in records:
        lines.extend([f"def decision{i} := {term}", f"#print axioms decision{i}"])
    src = tmp / "SearchReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(records)} Boolean decisions against SQL and SQLX evaluation")


def warehouse_string(points):
    if not isinstance(points, list) or any(
            type(n) is not int or not 0 <= n <= 0x10FFFF or 0xD800 <= n <= 0xDFFF
            for n in points):
        sys.exit("Invalid warehouse scalar")
    return "String.mk [" + ",".join(f"Char.ofNat {n}" for n in points) + "]"


def warehouse_terms():
    def string(s):
        if not isinstance(s, str):
            sys.exit("Expected a warehouse string")
        return "(" + warehouse_string(list(map(ord, s))) + ")"

    def option(s):
        return "none" if s is None else f"(some {string(s)})"

    def boolean(b):
        if type(b) is not bool:
            sys.exit("Expected a warehouse Boolean")
        return str(b).lower()

    def number(n):
        if type(n) is not int or n < 0:
            sys.exit("Expected an unsigned warehouse integer")
        return str(n)

    def value(v):
        if isinstance(v, dict):
            pairs = ",".join(f"({string(k)}, {value(w)})" for k, w in v.items())
            return f".obj [{pairs}]"
        if v is None:
            return ".null"
        if type(v) is bool:
            return ".bool " + boolean(v)
        if isinstance(v, list):
            return ".arr [" + ",".join(map(value, v)) + "]"
        if isinstance(v, str):
            return f".str {string(v)}"
        if type(v) is int and 0 <= v < 2**64:
            return f".uint {v}"
        return ".other"

    return string, option, boolean, number, value


def bounded_posts(tmp):
    """Check production POST order and bodies with synthetic transport replies."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-bq", "--lib",
         "dryrun::tests::bounded_post_replay", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])

    string, option, boolean, number, value = warehouse_terms()

    def post(url, body):
        # Only this fixed synthetic project may have received a request.
        base = "https://bigquery.googleapis.com/bigquery/v2/projects/bill/"
        if url == base + "jobs":
            config = body.pop("configuration")
            query = config.pop("query")
            region = body.pop("jobReference") if "jobReference" in body else None
            location = f"(some {string(region.pop('location'))})" if region is not None else "none"
            term = (f'.jobs "bill" {string(query.pop("query"))} {location} '
                    f'{boolean(config.pop("dryRun"))} {boolean(query.pop("useLegacySql"))}')
            if body or config or region or query:
                sys.exit("Unexpected dry-run request fields")
            return term
        if url != base + "queries":
            sys.exit("Unexpected warehouse URL")
        location = f"(some {string(body.pop('location'))})" if "location" in body else "none"
        labels = body.pop("labels")
        term = (f'.queries "bill" {string(body.pop("query"))} {location} '
                f'{boolean(body.pop("useLegacySql"))} {boolean(body.pop("useQueryCache"))} '
                f'{string(body.pop("maximumBytesBilled"))} {number(body.pop("maxResults"))} '
                f'{number(body.pop("timeoutMs"))} {string(labels.pop("kumosql"))}')
        if labels or body:
            sys.exit("Unexpected execution request fields")
        return term

    lines = ["import RustBounded", "open Bounded"]
    sizes = [0, 0, 0]
    for line in result.stdout.splitlines():
        if "BOUNDED " not in line:
            continue
        (i, sql, project, region, cap, rows, label, cache, tokens, reply,
         posts) = json.loads(line.partition("BOUNDED ")[2])
        if (type(i) is not int or i != sum(sizes) or type(tokens) is not int
                or not 0 <= tokens <= 2 or not isinstance(posts, list) or len(posts) > 2):
            sys.exit("Invalid bounded-query observation")
        sizes[len(posts)] += 1
        answer = "none"
        if reply is not None:
            status, payload = reply
            answer = f"some ⟨{number(status)}, {value(payload)}⟩"
        lines.append(f"def input{i} : Input := ⟨{string(sql)}, {string(project)}, {option(region)}, "
                     f"{number(cap)}, {number(rows)}, {string(label)}, {boolean(cache)}⟩")
        lines.append(f"def env{i} : Env := ⟨{boolean(tokens >= 1)}, {answer}, {boolean(tokens >= 2)}⟩")
        expected = ", ".join(post(*p) for p in posts)
        lines.append(f"#guard trace input{i} env{i} == [{expected}]")
    if sizes != [13, 12, 17]:
        sys.exit("Incomplete bounded-query replay")
    src = tmp / "BoundedReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked bounded requests ({sizes[0]} stopped locally, "
          f"{sizes[1]} dry only, {sizes[2]} executed on the mock)")


def deadlines(tmp):
    """Replay private settlement with synthetic metadata and real nested scopes."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "smt::tests::deadline_observations", "--", "--ignored", "--exact", "--nocapture"])
    string, option, boolean, _, _ = warehouse_terms()
    statuses = {"proven": ".proven", "proven_conditionally": ".conditional",
                "not_equivalent": ".different", "unknown": ".unknown"}
    lines = ["import DeadlineProof", "open ProverTime"]
    seen = set()

    def request(zero):
        if type(zero) is not bool:
            sys.exit("Invalid scope")
        return "⟨0,some 0,1,0⟩" if zero else "⟨0,none,1,0⟩"

    for line in result.stdout.splitlines():
        if "SETTLED " not in line:
            continue
        (outer, inner, status, final, method, witness, labels, count, timeout,
         proven, hit, after) = json.loads(line.partition("SETTLED ")[2])
        key = (outer, inner, status)
        if key in seen or type(count) is not int or count not in (0, 1) or type(witness) is not bool:
            sys.exit("Invalid deadline observation")
        i = len(seen)
        seen.add(key)
        lines.append(f"def caller{i} := enter {{}} {request(outer)}")
        lines.append(f"def scope{i} := enter caller{i} {request(inner)}")
        lines.append(f'def raw{i} : Verdict := ⟨{statuses[status]},some "method",some 1,'
                     '["a","b"],[1],false⟩')
        evidence = "some 1" if witness else "none"
        premises = ",".join(map(string, labels))
        expected = (f"⟨{statuses[final]},{option(method)},{evidence},[{premises}],"
                    f"{'[1]' if count else '[]'},{boolean(timeout)}⟩")
        lines.append(f"#guard settle scope{i} 0 raw{i} == {expected}")
        lines.append(f"#guard proven (settle scope{i} 0 raw{i}) == {boolean(proven)}")
        lines.append(f"#guard (readClock scope{i} 0).hit == {boolean(hit)}")
        lines.append(f"#guard (leave caller{i} (readClock scope{i} 0) {request(inner)}).hit "
                     f"== {boolean(after)}")
    if len(seen) != 16:
        sys.exit("Incomplete settlement replay")
    src = tmp / "DeadlineReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(seen)} deadline settlements and scope restorations")


def spelling(ident):
    name = ident["value"]
    if not name.isascii():
        sys.exit("Expected ASCII identifier in closed replay")
    return name


def normalized(ident):
    return spelling(ident).lower()


def closed_terms(raw=False):
    string, _, boolean, _, _ = warehouse_terms()
    ops = {"Plus": ".math .add", "Minus": ".math .sub", "Multiply": ".math .mul",
           "And": ".logic .conj", "Or": ".logic .disj", "Eq": ".rel .eq",
           "NotEq": ".rel .ne", "Lt": ".rel .lt", "LtEq": ".rel .le",
           "Gt": ".rel .gt", "GtEq": ".rel .ge"}

    def exprs(xs):
        return "[" + ",".join(term(x) for x in xs) + "]"

    def body(q):
        item, = q["body"]["Select"]["projection"]
        return term(item["Expr"]["expr"])

    def term(e):
        match e:
            case {"Identifier": ident} if raw:
                return f".ident {string(spelling(ident))}"
            case {"CompoundIdentifier": parts} if raw:
                return ".path [" + ",".join(string(spelling(p)) for p in parts) + "]"
            case {"Subquery": q} if raw:
                return f".sub ({body(q)})"
            case {"InSubquery": {"expr": x, "subquery": q}} if raw:
                return f".inQuery ({term(x)}) ({body(q)})"
            case {"Function": f} if raw:
                name = ".".join(spelling(n) for n in f["name"]).upper().removeprefix("SAFE.")
                over = f["over"]
                spec = {} if over is None else over["Spec"]
                if spec.get("frame") is not None:
                    sys.exit("Window frame outside shallow replay")
                args = exprs(a["Expr"] for a in f["args"] if a != "Wildcard")
                having = exprs([] if f["having"] is None else [f["having"]["expr"]])
                order = exprs(o["expr"] for o in f["order_by"])
                limit = exprs([] if f["limit"] is None else [f["limit"]])
                parts = exprs(spec.get("partition_by", []))
                keys = exprs(o["expr"] for o in spec.get("order_by", []))
                return (f".call ⟨{string(name)},{boolean(over is not None)}⟩ "
                        f"{args} {having} {order} {limit} {parts} {keys}")
            case {"Identifier": ident}:
                return f".col [{string(normalized(ident))}]"
            case {"CompoundIdentifier": parts}:
                return ".col [" + ",".join(string(normalized(p)) for p in parts) + "]"
            case {"Literal": "Null"}:
                return ".lit .null"
            case {"Literal": {"Int": str(s)}}:
                return f".lit (.int ({int(s, 16 if s.lower().startswith('0x') else 10)}))"
            case {"Literal": {"Bool": b}}:
                return f".lit (.bool {boolean(b)})"
            case {"Literal": {"String": {"value": s}}}:
                return f".lit (.str {string(s)})"
            case {"Nested": inner}:
                return f".nested ({term(inner)})"
            case {"UnaryOp": {"op": op, "expr": inner}}:
                unary = {"Minus": ".minus", "Not": ".neg"}[op]
                return f"{unary} ({term(inner)})"
            case {"IsNull": {"expr": inner, "negated": b}}:
                return f".isNull ({term(inner)}) {boolean(b)}"
            case {"BinaryOp": {"left": l, "op": op, "right": r}}:
                return f".binary ({term(l)}) ({ops[op]}) ({term(r)})"
            case _:
                sys.exit("Unexpected closed projection AST")

    def cell(c):
        match c:
            case ["int", i, _] if type(i) is int:
                return f".int ({i})"
            case ["bool", b]:
                return f".bool {boolean(b)}"
            case ["null"]:
                return ".null"
            case ["str", s, _]:
                return f".str {string(s)}"
            case _:
                sys.exit("Unexpected closed result cell")

    return term, cell, string, boolean


def closed_projections(tmp):
    """Reconstruct types and single-row results from parsed SELECT items."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--test", "closed_bags",
         "closed_projection_observations", "--", "--ignored", "--exact", "--nocapture"])
    term, cell, string, boolean = closed_terms()
    lines = ["import ClosedProjection", "open ClosedKeys ClosedTypes"]

    def projection(name, trace):
        items, result = trace
        es = ",".join(f"({string(n)},{term(e)})" for n, e in items)
        lines.append(f"def {name} : Projection := [{es}]")
        expected = "none"
        if result is not None:
            columns, row = result
            if columns != [n for n, _ in items]:
                sys.exit("Projection output names changed")
            expected = "some [" + ",".join(map(cell, row)) + "]"
        lines.append(f"#guard ({name}.mapM (fun p => ClosedTypes.eval p.2)) == {expected}")
        return int(result is None)

    total = accepted = errors = 0
    for line in result.stdout.splitlines():
        if "PROJECTION " not in line:
            continue
        i, names, left, right, ok = json.loads(line.partition("PROJECTION ")[2])
        if type(i) is not int or i != total:
            sys.exit("Invalid projection index")
        total += 1
        errors += projection(f"l{i}", left) + projection(f"r{i}", right)
        lines.append(f"#guard verify {boolean(names)} l{i} r{i} == {boolean(ok)}")
        accepted += ok
    if (total, accepted, errors) != (21, 10, 5):
        sys.exit(f"Incomplete closed projection replay {total}/{accepted}/{errors}")
    src = tmp / "ClosedProjectionReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {total} closed projection pairs and {errors} evaluation errors")


def closed_unions(tmp):
    closed_trees(tmp, "union", (27, 3))


def closed_sources(tmp):
    closed_trees(tmp, "source", (24, 11))


def closed_layout(tmp):
    closed_trees(tmp, "layout", (14, 8))


def float_walk(tmp):
    """Reconstruct the fixture trees from serde, independently of visitor callbacks."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--test", "containment_admission",
         "float_walk_observations", "--", "--ignored", "--exact", "--nocapture"])
    string, _, boolean, _, _ = warehouse_terms()

    def nodes(xs):
        return "[" + ",".join(xs) + "]"

    def opt(e):
        return "[]" if e is None else nodes([expr(e)])

    def order(o, kind="order"):
        return f".{kind} {opt(o['expr'])} {opt(o['collate'])}"

    def args(f):
        return nodes(expr(a["Expr"]) for a in f["args"] if a != "Wildcard")

    def expr(e):
        match e:
            case {"Parameter": _}:
                return ".expr .parameter []"
            case {"Literal": {"Float": _}}:
                return ".expr .floating []"
            case {"Identifier": _} | {"CompoundIdentifier": _} | {"Literal": {"Int": _}}:
                return ".expr .otherExpr []"
            case {"Cast": {"data_type": "Float64", "expr": v, "format": None, "time_zone": None}}:
                return f".cast .floating {opt(v)} [] []"
            case {"Subquery": q}:
                return f".expr .otherExpr [{query(q)}]"
            case {"BinaryOp": b}:
                div = boolean(b["op"] == "Divide")
                return f".binary {div} {opt(b['left'])} {opt(b['right'])}"
            case {"Function": f} if not (f["having"] or f["order_by"] or f["limit"]):
                win = "[]"
                if f["over"]:
                    spec = f["over"]["Spec"]
                    parts = nodes(map(expr, spec["partition_by"]))
                    orders = nodes(map(order, spec["order_by"]))
                    frame = spec["frame"]
                    if frame["end"] is not None:
                        sys.exit("Unexpected window end")
                    win = f"[.window {parts} {orders} {opt(frame['start']['Preceding'])} []]"
                name = string(f["name"][-1]["value"].upper())
                return f".call {name} {args(f)} [] [] [] {win}"
        sys.exit(f"Unexpected float fixture expression {e}")

    def item(i):
        if "Expr" in i:
            return expr(i["Expr"]["expr"])
        star = i.get("QualifiedWildcard")
        options = star["options"] if star else i["Wildcard"]
        repl = nodes(expr(r["expr"]) for r in options["replace"])
        return f".star {opt(star['qualifier'] if star else None)} {repl}"

    def factor(r):
        if "Derived" in r:
            d = r["Derived"]
            return f".derived [{query(d['subquery'])}] {opt(d['sample'] and d['sample']['size'])}"
        t = r["Table"]
        return f".table {opt(t['system_time'])} {opt(t['sample'] and t['sample']['size'])}"

    def source(t):
        joins = nodes(f".join [{factor(j['relation'])}] {opt(j['constraint']['On'])}"
                      for j in t["joins"])
        return f".fromItem [{factor(t['relation'])}] {joins}"

    def body(b):
        if "SetOperation" in b:
            s = b["SetOperation"]
            return f".setOp [{body(s['left'])}] [{body(s['right'])}]"
        if "From" in b:
            return ".group " + nodes(map(source, b["From"]))
        s = b["Select"]
        if s["group_by"] or s["window"]:
            sys.exit("Unexpected float fixture select")
        return (f".select {nodes(map(item, s['projection']))} {nodes(map(source, s['from']))} "
                f"{opt(s['where_clause'])} [] {opt(s['having'])} {opt(s['qualify'])} []")

    def pipe(p):
        match p:
            case {"Where": e}:
                return expr(e)
            case {"Call": {"function": f}}:
                return ".pipeCall " + args(f)
            case {"Unpivot": {"columns": cs}}:
                return ".unpivot " + nodes(expr(c["alias"]) for c in cs if c["alias"])
            case {"MatchRecognize": {"spec": s}}:
                parts = nodes(map(expr, s["partition_by"]))
                keys = nodes(order(o, "patternOrder") for o in s["order_by"])
                ms = nodes(expr(e) for e, _ in s["measures"])
                if s["define"] or s["options"]:
                    sys.exit("Unexpected pattern clauses")
                return f".patternSpec {parts} {keys} {ms} [] []"
        sys.exit("Unexpected float fixture pipe")

    def query(q):
        cs = nodes(query(c["query"]) for c in q["with"]["ctes"]) if q["with"] else "[]"
        lim = q["limit"]
        return (f".query {cs} [{body(q['body'])}] {nodes(map(order, q['order_by']))} "
                f"{opt(lim and lim['count'])} {opt(lim and lim['offset'])} {nodes(map(pipe, q['pipes']))}")

    lines = ["import FloatWalkProof", "open FloatWalk FloatGuard"]
    rows = [json.loads(s.removeprefix("FLOATWALK ")) for s in result.stdout.splitlines()
            if s.startswith("FLOATWALK ")]
    if len(rows) != 22 or sum(ok for _, _, ok in rows) != 6:
        sys.exit("Incomplete FLOAT64 visitor replay")
    for i, (q, tables, ok) in enumerate(rows):
        if any(t["project"] or t["dataset"] or t["name"] not in {"t", "u"} for t in tables):
            sys.exit("Unexpected table in FLOAT64 fixture")
        ts = nodes(['some [some "INT64", some "INT64"]'] * len(tables))
        lines.append(f"def q{i} : Trace := FloatWalk.trace {ts} ({query(q)})")
        lines.append(f"#guard clear true q{i} == {boolean(ok)}")
        lines.append(f"#guard !clear false q{i}")
    src = tmp / "FloatWalkReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(rows)} FLOAT64 visitor results on parsed trees")


def closed_syntax(tmp):
    closed_trees(tmp, "syntax", (18, 11))


def closed_trees(tmp, kind, expected):
    """Reconstruct parsed query trees. No source offsets, inferred types or row maps as inputs.

    The Lean models describe the bounded evaluator. The route also requires the closed kernel,
    whose decision Rust reports alongside, so each guard checks `model && kernel == route`."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--test", "closed_bags",
         f"closed_{kind}_observations", "--", "--ignored", "--exact", "--nocapture"])
    raw = kind == "syntax"
    term, cell, string, boolean = closed_terms(raw)
    derived = kind in {"source", "layout", "syntax"}
    module, namespace, plan, run, check = (
        ("ClosedDerived", "ClosedDerived", "Plan", "execute", "checkPair") if derived else
        ("ClosedUnionProof", "ClosedUnion", "Tree", "run", "verify"))
    if kind == "layout":
        module, namespace = "ClosedLayoutProof", "ClosedLayout ClosedDerived"
        run, check = "evaluate", "verifyLayout"
    if raw:
        module, namespace, plan = "ClosedSyntaxProof", "ClosedSyntax", "Query"
        run, check = "runQuery", "verifySyntax"
    lines = [f"import {module}", f"open {namespace}"]

    def alias(a):
        if a is None:
            return "none"
        return f"(some {string(spelling(a) if raw else normalized(a))})"

    def query(q):
        header = (q["with"] is not None, bool(q["pipes"]), bool(q["order_by"]), q["limit"] is not None)
        return f".query ⟨{','.join(map(boolean, header))}⟩ ({tree(q['body'])})"

    def inputs(sources):
        result = ".nil"
        for source in reversed(sources):
            d = source["relation"]["Derived"]
            if d["sample"] is not None or source["joins"]:
                sys.exit("Unexpected sample or join in closed source replay")
            result = f".cons {alias(d['alias'])} ({query(d['subquery'])}) ({result})"
        return result

    def tree(t):
        match t:
            case {"Query": q}:
                return query(q)
            case {"SetOperation": s} if s["op"] == "Union":
                flags = (s["quantifier"] == "All", s["mode"] is not None, s["corresponding"] is not None)
                return (f".union {' '.join(map(boolean, flags))} "
                        f"({tree(s['left'])}) ({tree(s['right'])})")
            case {"Select": s} if derived or not s["from"]:
                flags = (s["distinct"], s["select_as"] is not None, s["group_by"] is not None,
                         s["having"] is not None, s["qualify"] is not None, bool(s["window"]))
                items = []
                for item in s["projection"]:
                    if s["from"] and item == {"Wildcard": {"except": [], "replace": []}}:
                        items.append(".star")
                        continue
                    e = item["Expr"]
                    if raw:
                        items.append(f".expr {alias(e['alias'])} ({term(e['expr'])})")
                        continue
                    name = string(normalized(e["alias"]))
                    value = term(e["expr"])
                    items.append(f".expr {name} ({value})" if s["from"] else f"({name},{value})")
                w = s["where_clause"]
                predicate = "none" if w is None else f"(some ({term(w)}))"
                select = f".select ⟨{','.join(map(boolean, flags))}⟩ [{','.join(items)}] {predicate}"
                if raw or s["from"]:
                    return f"{select} ({inputs(s['from'])})"
                return f".leaf ({select})" if derived else select
            case _:
                sys.exit("Unexpected closed query AST")

    def observation(name, trace):
        q, kernel, closed, data = trace
        if closed and not (kernel and data):
            sys.exit("Closed route accepted a query without kernel success or rows")
        lines.append(f"def {name} : {plan} := {query(q)}")
        lines.append(f"#guard (({run} {name}).isSome && {boolean(kernel)}) == {boolean(closed)}")
        if data is None:
            return 0
        names, rows = data
        if closed:
            columns = ",".join(map(string, names))
            values = ",".join("[" + ",".join(map(cell, row)) + "]" for row in rows)
            lines.append(f"#guard ({run} {name}).map (·.names) == some [{columns}]")
            lines.append(f"#guard ({run} {name}).map (·.rows) == some [{values}]")
        return len(rows)

    if raw:
        _, option, _, _, _ = warehouse_terms()
        traces = [json.loads(s.partition("SHALLOW_EXPR ")[2]) for s in result.stdout.splitlines()
                  if s.startswith("SHALLOW_EXPR ")]
        if len(traces) != 17:
            sys.exit("Incomplete shallow traversal replay")
        for i, (expr, label, calls, agg, win) in enumerate(traces):
            pairs = ",".join(f"({string(n)}, {boolean(b)})" for n, b in calls)
            lines.append(f"def e{i} : Expr := {term(expr)}")
            lines.append(f"#guard implicitLabel e{i} == {option(label)}")
            lines.append(f"#guard (ClosedSyntax.trace e{i}).map (fun c => (c.baseName,c.over)) == [{pairs}]")
            lines.append(f"#guard hasAggregate e{i} == {boolean(agg)}")
            lines.append(f"#guard hasWindow e{i} == {boolean(win)}")
    marker = kind.upper() + "_TREE "
    total = accepted = 0
    for line in result.stdout.splitlines():
        if marker not in line:
            continue
        i, names, left, right, kernel, ok = json.loads(line.partition(marker)[2])
        if type(i) is not int or i != total:
            sys.exit("Invalid query index")
        if ok and not kernel:
            sys.exit("Closed route accepted a pair the kernel refuses")
        n = observation(f"l{i}", left)
        observation(f"r{i}", right)
        args = f"{boolean(names)} l{i} r{i}"
        lines.append(f"#guard ({check} {args} {n} && {boolean(kernel)}) == {boolean(ok)}")
        lines.append(f"#guard !{check} {args} {n + 1}")
        accepted += ok
        total += 1
    if (total, accepted) != expected:
        sys.exit(f"Incomplete {kind} replay {total}/{accepted}")
    src = tmp / f"{module}Replay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {total} closed {kind} pairs including {accepted} successes")


def closed_bags(tmp):
    """Replay the closed route and independently compare the typed observations.

    The Lean model describes the bounded evaluator. The route also requires the closed kernel,
    so the evaluator's verdict is checked only where Rust reports a kernel success."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--test", "closed_bags",
         "closed_observations", "--", "--ignored", "--exact", "--nocapture"])
    string, _, boolean, number, _ = warehouse_terms()
    lines = ["import ClosedProof", "open ClosedKeys"]
    decimal, debug = [], []

    def cell(c):
        match c:
            case ["null"]:
                return ".null"
            case ["bool", b]:
                return ".bool " + boolean(b)
            case ["int", i, rendered] if type(i) is int:
                decimal.append(f"({i},{string(rendered)})")
                return f".int ({i})"
            case ["str", s, rendered]:
                debug.append(f"({string(s)},{string(rendered)})")
                return ".str " + string(s)
            case _:
                sys.exit("Invalid closed cell")

    def observation(name, data):
        types, columns, rows = data
        if any(t not in ("int", "bool", "str", "null") for t in types):
            sys.exit("Invalid closed type")
        schema = ",".join("." + t for t in types)
        names = ",".join(map(string, columns))
        values = ",".join("[" + ",".join(map(cell, r)) + "]" for r, _, _ in rows)
        keys = ",".join(string(k) for _, k, _ in rows)
        counts = ",".join(number(n) for _, _, n in rows)
        lines.append(f"def {name} : Observation := ⟨[{schema}],[{names}],[{values}]⟩")
        lines.append(f"#guard valid {name}")
        lines.append(f"def {name}Keys := {name}.rows.map (key fmt)")
        lines.append(f"#guard {name}Keys.map String.mk == [{keys}]")
        lines.append(f"#guard {name}Keys.map (fun k => lookup {name}Keys k 0) == [{counts}]")

    successes = total = 0
    for line in result.stdout.splitlines():
        if "CLOSED " not in line:
            continue
        i, names, left, right, same, kernel, accepted = json.loads(line.partition("CLOSED ")[2])
        if type(i) is not int or i != total:
            sys.exit("Invalid closed trace index")
        if type(kernel) is not bool or (accepted and not kernel):
            sys.exit("Closed route accepted a pair the kernel refuses")
        total += 1
        observation(f"a{i}", left)
        observation(f"b{i}", right)
        lines.append(f"#guard sameBag fmt a{i} b{i} == {boolean(same)}")
        n = len(left[2])
        args = f"{boolean(names)} a{i} b{i}"
        if kernel:
            # With the kernel's success the route's verdict is the evaluator's.
            expected = f"some {n}" if accepted else "none"
            lines.append(f"#guard prove fmt {boolean(names)} (some a{i}) (some b{i}) == {expected}")
            lines.append(f"#guard recheck {args} {n} == {boolean(accepted)}")
        lines.append(f"#guard !recheck {args} {n + 1}")
        successes += accepted
    if (total, successes) != (18, 6):
        sys.exit("Incomplete closed comparison replay")
    lines.insert(2, "def fmt : Codec := ⟨"
                 f"fun i => (([{','.join(decimal)}] : List (Int × String)).lookup i).getD \"\" |>.toList, "
                 f"fun s => (([{','.join(debug)}] : List (String × String)).lookup s).getD \"\" |>.toList⟩")
    src = tmp / "ClosedReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {total} closed comparisons including {successes} successes")


def query_pages(tmp):
    """Replay QueryRun fields, GET parameters, timeouts and row-limit failures."""
    from urllib.parse import parse_qsl, unquote

    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-bq", "--lib",
         "dryrun::tests::page_replay", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    string, option, boolean, number, value = warehouse_terms()

    def get(url):
        root = "https://bigquery.googleapis.com/bigquery/v2/projects/bill/queries/"
        path, _, query = url.partition("?")
        if not path.startswith(root) or "/" in path[len(root):]:
            sys.exit("Unexpected query result path")
        args = parse_qsl(query, keep_blank_values=True, strict_parsing=True)
        params = dict(args)
        if len(params) != len(args):
            sys.exit("Duplicate GET parameter")
        location = option(params.pop("location", None))
        job = f'⟨"bill", some {string(unquote(path[len(root):]))}, {location}⟩'
        if set(params) == {"timeoutMs"}:
            request = f'.poll {string(params["timeoutMs"])}'
        elif set(params) == {"pageToken", "maxResults"}:
            request = f'.page {string(params["pageToken"])} {string(params["maxResults"])}'
        else:
            sys.exit("Unexpected GET parameters")
        return f"({job}, {request})"

    def count(n):
        return "none" if n is None else "some " + number(n)

    def outcome(run):
        if isinstance(run, str) and run in {"failed", "timeout", "overflow"}:
            return "." + run
        job = f'⟨"bill", {option(run["job_id"])}, {option(run["location"])}⟩'
        cols = ",".join(map(string, run["columns"]))
        rows = ",".join("[" + ",".join(map(option, row)) + "]" for row in run["rows"])
        data = f'⟨[{rows}], {count(run["bytes_billed"])}⟩'
        return (f'.ok ⟨{job}, [{cols}], {data}, {count(run["estimated_bytes"])}, '
                f'{boolean(run["cache_hit"])}⟩')

    # Only these non-string/non-null cells occur in the fixtures.
    lines = ["import RustPages", "open Pages Bounded",
             "def fixtureRender : Render",
             "  | .uint n => toString n", "  | .bool b => toString b",
             '  | .arr [.uint 1,.null] => "[1,null]"', '  | _ => "unsupported"']
    sizes = {"failed": 0, "timeout": 0, "overflow": 0, "ok": 0}
    for line in result.stdout.splitlines():
        if "PAGES " not in line:
            continue
        i, limit, expired, plan, frames, urls, run = json.loads(line.partition("PAGES ")[2])
        if type(i) is not int or i != sum(sizes.values()) or type(expired) is not bool:
            sys.exit("Invalid result trace")
        sizes[run if isinstance(run, str) else "ok"] += 1
        lines.append(f'def input{i} : Input := ⟨"SELECT 1", "bill", none, 10, {number(limit)}, '
                     '"test_run", true⟩')
        lines.append(f"def env{i} : Env := ⟨true, some ⟨200, {value(plan)}⟩, true⟩")
        replies = ",".join(f"⟨⟨{number(status)}, {value(body)}⟩, 0⟩" for status, body in frames)
        requests = ",".join(map(get, urls))
        lines.append(f"def frames{i} : List Frame := [{replies}]")
        lines.append(f"#guard Pages.run fixtureRender input{i} env{i} {0 if expired else 1} "
                     f"frames{i} == ⟨[{requests}], {outcome(run)}⟩")
    if sizes != {"failed": 9, "timeout": 1, "overflow": 4, "ok": 10}:
        sys.exit("Incomplete result replay")
    src = tmp / "PageReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked query results and GET traces {sizes}")


def warehouse_text(tmp):
    """Compare exact Rust tokens and both read-only entry points on synthetic SQL."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-bq", "--lib",
         "sql_validation::tests::warehouse_lex_replay", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])

    def token(tag, points):
        if tag not in {"word", "number", "quoted", "str", "symbol"}:
            sys.exit("Invalid warehouse token kind")
        return f"({{ kind := .{tag}, text := {warehouse_string(points)} }} : Token)"

    lines = ["import RustWarehouse", "open WarehouseText RustReadonly"]
    seen = set()
    passed = malformed = 0
    for line in result.stdout.splitlines():
        if "WAREHOUSE " not in line:
            continue
        i, sql, tokens, default, exact, short = json.loads(line.partition("WAREHOUSE ")[2])
        if type(i) is not int or i != len(seen) or any(
                type(b) is not bool for b in (default, exact, short)):
            sys.exit("Invalid warehouse observation")
        lines.append(f"def sql{i} := {warehouse_string(sql)}")
        seen.add(tuple(sql))
        expected = "none" if tokens is None else (
            "some [" + ",".join(token(*t) for t in tokens) + "]")
        lines.append(f"#guard lex sql{i} == {expected}")
        lines.append(f"#guard validateDefault sql{i} == {str(default).lower()}")
        lines.append(f"#guard validateText sql{i} {len(sql)} == {str(exact).lower()}")
        lines.append(f"#guard validateText sql{i} {max(0, len(sql)-1)} == {str(short).lower()}")
        malformed += tokens is None
        passed += default
    if len(seen) != 40 or malformed != 5 or not 0 < passed < len(seen) - malformed:
        sys.exit("Incomplete warehouse replay")
    src = tmp / "WarehouseReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(seen)} SQL token streams and three limits each ({passed} accepted)")


def dynamic_disclosure(tmp):
    """Check public successes, refusals and all labels against independent visits."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--test", "dynamic_identity",
         "disclosure_observations", "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"])
    lines = ["import DisclosureExamples", "open VolatilityGate", "#guard fixtures.length == 12"]
    seen = passed = 0
    # Rust Debug strings on this fixed corpus use only this literal alphabet.
    literal = r'"[A-Za-z0-9_() /.,:\x27-]+"'
    for line in result.stdout.splitlines():
        if "DISCLOSURE " not in line:
            continue
        fields = re.fullmatch(
            rf"(\d+) (true|false) ({literal}) (None|Some\((\[{literal}(?:, {literal})*\])\))",
            line.partition("DISCLOSURE ")[2])
        if not fields or int(fields[1]) != seen:
            sys.exit("Malformed or out-of-order dynamic verdict")
        case = f"replay fixtures[{seen}] {fields[3]} {fields[2]}"
        seen += 1
        if fields[4] == "None":
            lines.extend([f"#guard {case} none", f"#guard !{case} (some [DynamicIdentity.assumption])"])
        else:
            passed += 1
            labels = f"labels{seen}"
            lines.extend([f"def {labels} : List String := {fields[5]}",
                          f"#guard {case} (some {labels})", f"#guard !{case} none",
                          f"#guard !{case} (some {labels}.tail)",
                          f"#guard !{case} (some ({labels} ++ {labels}))",
                          f"#guard {labels}.length == 1 || !{case} (some {labels}.reverse)"])
    if (seen, passed) != (12, 8):
        sys.exit("Unexpected dynamic replay coverage")
    src = tmp / "DisclosureReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked eight ordered assumption lists and four dynamic refusals")


def project_read_trees(statements):
    string, _, boolean, _, _ = warehouse_terms()

    def nodes(xs):
        return "[" + ",".join(xs) + "]"

    def project(x):
        # Collect every nested relation in these syntactic fixtures. Ordinary fields
        # do not change visibility. The map comparison ignores callback order.
        if isinstance(x, list):
            return [child for v in x for child in project(v)]
        if not isinstance(x, dict):
            return []
        if "with" in x and "body" in x:
            parts = [nodes(project(x[k])) for k in ("body", "order_by", "limit", "pipes")]
            body = ".seq (lower (.query " + " ".join(parts) + "))"
            w = x["with"]
            if w is None:
                return [body]
            defs = nodes(f"({string(c['name']['value'])}, .seq {nodes(project(c['query']))})"
                         for c in w["ctes"])
            return [f".scope {boolean(w['recursive'])} {defs} ({body})"]
        if set(x) == {"Table"}:
            table = x["Table"]
            path = table if isinstance(table, list) else table["name"]
            parts = nodes(string(part) for p in path for part in
                          (p["value"].split(".") if p["quoted"] else [p["value"]]) if part)
            leaf = f".leaf (some {parts})"
            if isinstance(table, list):
                return [leaf]
            times = nodes(project(table["system_time"]))
            sample = nodes(project(table["sample"]))
            return [f".seq (lower (.table {times} {sample} [{leaf}]))"]
        children = [child for v in x.values() for child in project(v)]
        if set(x) == {"TableFunction"}:
            children.append(".leaf none")
        return children

    return nodes(f".seq {nodes(project(s['Query']))}" for s in statements)


def read_tree(tmp):
    """Project complete fixed parser trees without borrowing CTE flags or visitor paths."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "sqlx::read_replay::tree_observations", "--", "--ignored", "--exact", "--nocapture"])
    string, _, boolean, number, _ = warehouse_terms()

    def nodes(xs):
        return "[" + ",".join(xs) + "]"

    rows = [json.loads(s.removeprefix("READ_TREE ")) for s in result.stdout.splitlines()
            if s.startswith("READ_TREE ")]
    if len(rows) != 20 or sum(x[-1] for x in rows) != 11 or sum(x[-2] for x in rows) != 2:
        sys.exit("Incomplete read-tree replay")
    lines = ["import ReadTreeProof", "open ReadTree PhysicalRead",
             "def agrees (ts : Parsed) (rows : List (String × Nat)) : Bool :=",
             "  (physical ts).eraseDups.length == rows.length &&",
             "    rows.all fun (k,n) => 0 < n && reads (callbacks ts) k == n",
             "def check (old new : Parsed) (sql k : String) (dyn bound : Bool) : Bool :=",
             '  let input : RustSqlx.Prepared := ⟨"",[],false,[(k,"ref")],[(k,"orders")]⟩',
             "  let b : Document := ⟨input, sql, old, fun _ => false⟩",
             "  let dynamic := (finish (before b)).dynamic",
             '  let ok := !dynamic && bindOk (callbacks old) (callbacks new) [("orders",occurrences sql k)]',
             "  (dynamic == dyn) && (ok == bound)"]
    for i, (key, sql, old, new, orig, final, dyn, ok) in enumerate(rows):
        for name, statements, counts in [(f"old{i}", old, orig), (f"new{i}", new, final)]:
            trees = project_read_trees(statements)
            pairs = nodes(f"({string(k)},{number(v)})" for k, v in counts.items())
            lines.append(f"def {name} : Parsed := some {trees}")
            lines.append(f"#guard agrees {name} {pairs}")
        term = f"check old{i} new{i} {string(sql)} {string(key)} {boolean(dyn)}"
        lines.extend([f"#guard {term} {boolean(ok)}", f"#guard !{term} {boolean(not ok)}"])
    src = tmp / "ReadTreeReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked 40 physical maps, 20 SQLX decisions and rejected flipped bindings")


def substitution(tmp):
    """Compare prepared maps, attempted edits and final concrete text including rejection."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "sqlx::read_replay::substitution_observations", "--", "--ignored", "--exact",
         "--nocapture"])
    string, option, boolean, _, _ = warehouse_terms()

    def entries(mapping):
        return "[" + ",".join(f"({string(k)},{string(v)})" for k, v in mapping.items()) + "]"

    # Supply decoded arguments only. Lean computes the target, including
    # object alias precedence and validation of the rendered path.
    def arguments(raw):
        match = re.fullmatch(r"\${(?:ref|resolve)\(('[-a-z./ ]+'(?:,'[-a-z./ ]+')*)\)\}", raw)
        if match:
            values = [option(x[1:-1]) for x in match[1].split(",")]
            return ".positional [" + ",".join(values) + "]"
        obj = re.fullmatch(r"\${(?:ref|resolve)\(\{([a-z0-9:',]+)\}\)\}", raw)
        if obj:
            fields = []
            for pair in obj[1].split(","):
                k, v = pair.split(":")
                value = option(v[1:-1]) if v.startswith("'") else "none"
                fields.append(f"({string(k)},{value})")
            return ".object [" + ",".join(fields) + "]"
        return {
            "${self()}": ".selfRef",
            "${resolve({name:'orders', extra: 'x'})}":
                '.object [("name",some "orders"),("extra",some "x")]',
            "${ref({name:'orders', extra: f()})}": ".invalid",
            "${ref('orders' + suffix)}": ".invalid",
        }[raw]

    rows = [json.loads(s.removeprefix("SUBSTITUTION ")) for s in result.stdout.splitlines()
            if s.startswith("SUBSTITUTION ")]
    if len(rows) != 30 or sum(x[-1] is not None for x in rows) != 12 or sum(x[-2] for x in rows) != 11:
        sys.exit("Incomplete substitution replay")
    lines = ["""import SubstitutionProof
open Substitution RustSqlx PhysicalRead ReadTree

def compareCase (sql : String) (names targets : Entries) (catalog : List String)
    (args : String → Arguments)
    (old new : Parsed) (attempt : Option String) (dyn : Bool) (result : Option String) :=
  let parse : Parser := fun text =>
    if text == units sql then old else if some text == attempt.map units then new else none
  let doc := document parse ⟨"",[],false,names,[]⟩ sql args
  let p := finish (before doc)
  let proposed := if p.dynamic then none else
    (loop sql catalog.contains p.targets (p.names.map Prod.fst) ⟨units sql, []⟩).map State.sql
  p.targets == targets && p.dynamic == dyn && proposed == attempt.map units &&
    run parse catalog.contains p sql == result.map units
"""]
    for i, (sql, names, targets, known, old, attempt, new, dyn, value) in enumerate(rows):
        args = ".invalid"
        for raw in names.values():
            shape = arguments(raw)
            args = f"if x == {string(raw)} then {shape} else {args}"
        var = "x" if names else "_"
        catalog = "[" + ",".join(map(string, known)) + "]"
        old_tree = f"(some {project_read_trees(old)})"
        new_tree = "none" if new is None else f"(some {project_read_trees(new)})"
        lines.append(f"def check{i} := compareCase {string(sql)} {entries(names)} {entries(targets)} "
                     f"{catalog} (fun {var} => {args}) {old_tree} {new_tree} "
                     f"{option(attempt)} {boolean(dyn)}")
        lines.append(f"#guard check{i} {option(value)}")
        lines.append(f'#guard !check{i} (some "incorrect")')
    src = tmp / "SubstitutionReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked 30 SQLX substitutions, including 12 successes and 18 refusals")


def physical_reads(tmp):
    """Check finite visitor outputs and masked SQL against hand-written scope paths."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "sqlx::read_replay::observations", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    visits, dynamic = [], []
    for line in result.stdout.splitlines():
        match = re.search(r"\b(VISIT|PHYSICAL|DYNAMIC) (.*)", line)
        if not match:
            continue
        kind, rest = match.groups()
        if kind == "VISIT":
            fields = re.fullmatch(r"(\d+) (\d+)", rest)
            if not fields or int(fields[1]) != len(visits):
                sys.exit("Missing or malformed visit")
            visits.append((int(fields[2]), []))
        elif kind == "PHYSICAL":
            fields = re.fullmatch(r"(\d+) ([a-z.]+) ([1-9]\d*)", rest)
            if not fields or int(fields[1]) != len(visits) - 1:
                sys.exit("Unexpected read count")
            visits[-1][1].append(f'("{fields[2]}", {fields[3]})')
        else:
            fields = re.fullmatch(
                r'(\d+) (__sqlx_[0-9a-f]{16}__) (\d+) (true|false) ("[a-zA-Z0-9_ *.]+")', rest)
            if not fields or int(fields[1]) != len(dynamic):
                sys.exit("Missing or malformed dynamic decision")
            dynamic.append(fields.groups())
    if len(visits) != 8 or len(dynamic) != 5 or any(n != len(rows) for n, rows in visits):
        sys.exit("Incomplete SQLX read replay")
    lines = ["import ReadExamples", "open PhysicalRead", "#guard visits.length == 8",
             '#guard (masked "k").length == 5']
    for i, (_, rows) in enumerate(visits):
        lines.append(f"#guard allReads visits[{i}] [{', '.join(rows)}]")
    for i, key, count, flag, sql in dynamic:
        term = f'dynamicCase "{key}" (masked "{key}")[{i}] {sql} {count}'
        lines.extend([f"#guard {term} {flag}", f"#guard !{term} (!{flag})"])
    src = tmp / "PhysicalReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked eight table maps and five SQLX decisions and rejected flipped decisions")


def schema_registry(tmp):
    """Compare every Rust map entry in six fixed catalogs with the Lean projection."""
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "admission::schema_replay::registry_rows", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    cases = [[] for _ in range(6)]
    for record in result.stdout.splitlines():
        if "SCHEMA_ROW " not in record:
            continue
        match = re.fullmatch(r'([0-5]) ([A-Za-z]+) ("[^"\\]*")', record.partition("SCHEMA_ROW ")[2])
        if not match:
            sys.exit("Malformed registry observation")
        index, kind, label = match.groups()
        cases[int(index)].append(f"⟨{label}, .{kind}, []⟩")
    if list(map(len, cases)) != [12, 13, 21, 21, 21, 14]:
        sys.exit("Unexpected Rust schema registry sizes")
    lines = ["import SchemaCertificate", "open PremiseRegistry BoundSchema",
             "#guard replayCases.length == 6"]
    for i, rows in enumerate(cases):
        lines.append(f"def rows{i} : Rows := [{', '.join(rows)}]")
        lines.append(f"#guard exactRows (trace replayCases[{i}]) rows{i}")
        lines.append(f"#guard !exactRows (trace replayCases[{i}]) rows{i}.tail")
    src = tmp / "SchemaReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked six Rust schema registries and rejected each with one entry removed")


def predicate_verdicts(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "smt::lean::replay_verdict", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    records = re.findall(r"VERDICT (\d+) (.+)", result.stdout)
    if [int(i) for i, _ in records] != list(range(5)):
        sys.exit("Missing, repeated or unexpected predicate verdict")
    lines = ["import VerdictAlignment", "open PredicateVerdict"]
    for i, term in records:
        lines.extend([f"theorem observation{i} : alignedReplay {term} = true := by decide",
                      f"#print axioms observation{i}"])
    src = tmp / "VerdictReplay.lean"
    src.write_text("\n".join(lines) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean rechecked {len(records)} aligned Boolean verdicts from Rust")


def partitions(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-rewrite", "--test", "ternary_partition",
         "lean_partition_replay", "--", "--ignored", "--exact", "--nocapture"])
    examples = re.findall(r"TLP (example : Ternary\.replay .+)", result.stdout)
    if len(examples) != 4:
        sys.exit("Incomplete ternary partition replay")
    src = tmp / "PartitionReplay.lean"
    src.write_text("import Ternary\n" + "\n".join(examples) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print("Lean checked three partition variants and eleven rewrites on four inputs")


def union_partition_challenge(lean, tmp):
    """Weakening the #409 union model must break its proofs or its fixtures.

    A control on the Lean model, like check_admission.challenge. The Rust union
    rule is checked separately by kumosql-facts' tests, not replayed here.
    """
    path = HERE / "lean-joins/UnionPartition.lean"
    source = path.read_text(encoding="utf-8")
    mutants = {
        # SQL `=` matching NULL keys.
        "NULL matches under SQL": ("| .sql, a, b => a == b && a.all Option.isSome",
                                   "| .sql, a, b => a == b"),
        # Uniqueness read as a set property: identical rows are not two occurrences.
        "set uniqueness": ("rows.Pairwise fun r s => agrees m (proj ks r) (proj ks s) = false",
                           "rows.Pairwise fun r s => r = s ∨ agrees m (proj ks r) (proj ks s) = false"),
        # Drop within-branch uniqueness to SQL matching.
        "SQL branch key": ("(uniqueR : Unique .nullSafe ks right)", "(uniqueR : Unique .sql ks right)"),
        # Separate the branches only under SQL matching.
        "SQL separation": ("(separated : Disjoint .nullSafe ks ks left right) :",
                           "(separated : Disjoint .sql ks ks left right) :"),
        # Separate on columns the union does not keep in the key.
        "dropped key": ("(sub : ∀ d ∈ ds, d ∈ ks)\n    (uniqueL", "(sub : ∀ d ∈ ds, d < selL.length)\n    (uniqueL"),
        # Read the right branch's separated columns through the left branch's selection.
        "crossed key": ("(separated : Disjoint .nullSafe (through selL ds) (through selR ds) left right)",
                        "(separated : Disjoint .nullSafe (through selL ds) (through selL ds) left right)"),
    }
    env = dict(os.environ, LEAN_PATH=str(tmp))
    env.pop("LEAN_SRC_PATH", None)
    def check_one(item):
        name, (old, new) = item
        if source.count(old) != 1:
            raise RuntimeError(f"Mutation {name!r} does not apply to {path.name}")
        result = subprocess.run(
            [lean, "-j1", "-DwarningAsError=true", "--stdin"], input=source.replace(old, new),
            cwd=path.parent, env=env, capture_output=True, encoding="utf-8", timeout=240,
        )
        if result.returncode != 1 or "error" not in result.stdout + result.stderr:
            raise RuntimeError(f"Lean accepted the {name} mutation of {path.name}")

    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        for fut in [pool.submit(check_one, item) for item in mutants.items()]:
            fut.result()
    _log(f"Lean rejected {len(mutants)} weakened union partition models")


def targets(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-eval", "--lib",
         "sqlx::lean::replay_targets", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    examples = re.findall(r"TARGET (example : replay .+)", result.stdout)
    # 25 positional lists with two functions, 18 objects with three
    # functions, two special calls and 8 databases with 3 paths and 2 functions.
    if len(examples) != 25 * 2 + 18 * 3 + 2 + 8 * 3 * 2:
        sys.exit("Incomplete SQLX target replay")
    src = tmp / "TargetReplay.lean"
    src.write_text("import Resolution\nopen Resolution\n" + "\n".join(examples) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} SQLX targets and lookup outcomes")


def operators(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-sql", "--test", "lean_operators",
         "--", "--ignored", "--nocapture", "--test-threads=1"])
    examples = re.findall(r"OPERATOR (example : .+)", result.stdout)
    # Binary powers, each binary pair parsed and built in both associations,
    # prefix/binary and prefix pairs, predicates, grouping and rejected inputs.
    expected = 18 + 3 * 18**2 + 2 * 18 * 4 + 4**2 + 2 * 12 + 8 + 10
    if len(examples) != expected or len(set(examples)) != expected:
        sys.exit("Incomplete operator replay")
    for i in range(0, len(examples), 200):
        src = tmp / f"OperatorReplay{i}.lean"
        src.write_text("import OperatorTokens\nopen Climb SqlOps\n"
                       + "\n".join(examples[i:i + 200]) + "\n", encoding="utf-8")
        compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} operator precedence, parsing and printing examples")


def literals(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-sql", "--test", "lean_literals",
         "--", "--ignored", "--nocapture", "--test-threads=1"])
    examples = re.findall(r"LITERAL (example : \(spelling .+)", result.stdout)
    # ASCII in 8 chunks, bytes in 16 chunks, 22 mixed strings including
    # raw requests in four styles, and one bytes interpolation case.
    if len(examples) != 8 * 5 + 16 + 22 * 9 + 1:
        sys.exit("Incomplete literal replay")
    if re.findall(r"SCALARS (\d+)", result.stdout) != [str(0x110000 - 0x800 - 128)]:
        sys.exit("Incomplete non-ASCII scalar check")
    src = tmp / "LiteralReplay.lean"
    src.write_text("import LiteralReader\nopen Quoted\n" + "\n".join(examples) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} literal spellings, decoded values and SQLX opener counts")


def sentinels(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-sql", "--test", "lean_sentinels",
         "--", "--ignored", "--nocapture", "--test-threads=1"])
    examples = re.findall(r"SENTINEL (example : inspectMask .+)", result.stdout)
    # Three ordinals, three choices on either side, three positions and six controls.
    if len(examples) != 3**4 + 6 or len(set(examples)) != len(examples):
        sys.exit("Incomplete SQLX sentinel replay")
    rewrites = re.findall(r"REWRITTEN (example : undo .+)", result.stdout)
    if len(rewrites) != 12 or len(set(rewrites)) != 12:
        sys.exit("Incomplete SQLX rewrite replay")
    src = tmp / "SentinelReplay.lean"
    src.write_text("import SentinelRestore\nopen Sentinel\n" + "\n".join(examples + rewrites) + "\n",
                   encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} SQLX masks and {len(rewrites)} strict restorations")


def ordered(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "logic::lean::ordered::replay_ordered", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    formulas = re.findall(r"\bFORMULA (example : Encodes .+)", result.stdout)
    floats = re.findall(r"\bFLOAT (example : observed .+)", result.stdout)
    if len(formulas) != 16 or len(set(formulas)) != 16:
        sys.exit("Incomplete predicate formula replay")
    if len(floats) != 16**2 or len({row.partition(" = ")[0] for row in floats}) != 16**2:
        sys.exit("Incomplete FLOAT64 comparison replay")
    src = tmp / "OrderedExamples.lean"
    src.write_text(
        "import OrderedFormula\nopen OrderedSQL\n" + "\n".join(formulas + floats) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print("Lean checked 16 predicate encodings and 256 nullable FLOAT64 pairs")
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-rewrite", "--test", "lean_ordered",
         "replay_evidence", "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"])
    examples = []
    for tag in ("NANSQL", "NANX"):
        cases = re.findall(rf"\b{tag} (example : plan .+)", result.stdout)
        if len(cases) != 6 * 4**2 or len({c.partition(" = ")[0] for c in cases}) != len(cases):
            sys.exit(f"Incomplete comparison evidence replay for {tag}")
        examples.extend(cases)
        flips = re.findall(rf"\bFLIP{tag} (example : ProofAdmission\.flip .+)", result.stdout)
        if len(flips) != 4 * 6 * 3**2 or len({c.partition(" = ")[0] for c in flips}) != len(flips):
            sys.exit(f"Incomplete comparison authorization replay for {tag}")
        examples.extend(flips)
    policies = re.findall(r"\bPOLICY (example : permits .+)", result.stdout)
    if len(policies) != 2 * 4 * 6 * 4**2:
        sys.exit("Incomplete admission policy replay")
    labels = re.findall(r"\bLABEL (example : (?:bare|trusted) .+)", result.stdout)
    if len(labels) != 15 or len({c.partition(" = ")[0] for c in labels}) != len(labels):
        sys.exit("Incomplete verification label replay")
    src = tmp / "EvidenceExamples.lean"
    src.write_text(
        "import ProofAdmission\nopen OrderedSQL ProofAdmission\n"
        + "\n".join(examples + policies + labels) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} comparison evidence and flip cases, "
          f"{len(policies)} SQL and SQLX policy decisions and {len(labels)} labels")


def grouped_replay(tmp, suite, groups, imports, package="kumosql-eval"):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", package, "--test", f"lean_{suite}",
         f"replay_{suite}", "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"])
    examples = []
    for tag, function, count in groups:
        cases = re.findall(rf"\b{tag} (example : {re.escape(function)} .+)", result.stdout)
        if len(cases) != count or len({c.partition(" = ")[0] for c in cases}) != count:
            sys.exit(f"Incomplete {suite} replay for {tag}")
        examples.extend(cases)
    header = "".join(f"import {name}\n" for name in imports)
    for i in range(0, len(examples), 200):
        src = tmp / f"{suite.title()}Examples{i}.lean"
        src.write_text(header + "\n".join(examples[i:i+200]) + "\n", encoding="utf-8")
        compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} observations for {suite}")


def rule_boundaries(tmp):
    grouped_replay(tmp, "rule_boundaries", [
        ("CAST64", "RuleReplay.cast", 19 * 2),
        ("BOUNDED64", "RuleReplay.boundedCast", 19 * 2),
        ("MONTHS", "RuleReplay.dates", 6 * 2),
        ("DAYS", "RuleReplay.dates", 7 * 2),
        ("EXTREME", "RuleReplay.extreme", 2 * 2),
        ("GROUPS", "RuleReplay.groups", 2 * 4 * 2),
    ], ["RuleReplay"], package="kumosql-prover")


def arrays(tmp):
    groups = [
        ("ENDS", "ArrayAccess.ends", 6),
        ("CONCAT", "ArrayAccess.arrays", 6**2),
        ("POSITION", "ArrayAccess.indices", 6 * 10),
        ("SLICE", "ArrayAccess.sliced", 6 * 10**2),
        ("INCLUDES", "ArrayPredicates.observe", 8**2 * 4),
        ("INTSEQ", "ArrayRange.generate", 18),
        ("NUMSEQ", "ArrayRange.generate", 18),
        ("FLOATSEQ", "ArrayRange.generate", 12),
        ("ROUNDED", "ArrayRange.generate", 8),
        ("STRJOIN", "ArrayText.observe", 12),
        ("BYTEJOIN", "ArrayText.observe", 12),
    ]
    for kind in ("INT", "NUM", "FLOAT"):
        groups.append((kind + "SEQLIMIT", "ArrayRange.plan", 4))
    grouped_replay(tmp, "arrays", groups, ["ArrayText", "ArrayPredicates", "ArrayRange"])


def text_operations(tmp):
    groups = []
    for kind in ("STR", "BYTE"):
        groups.extend([
            (kind + "SLICE", "TextSlice.observe", 5 * 9 * 7),
            (kind + "BASIC", "TextSize.basics", 12),
            (kind + "SPLIT", "TextSplit.observe", 12 * 2),
            (kind + "PAD", "TextSize.observe", 12 * 7),
            (kind + "LIMIT", "TextSize.limits", 16 if kind == "STR" else 4),
            (kind + "SEARCH", "TextSearch.observe", 12 * 9 * 5),
        ])
    grouped_replay(tmp, "text", groups, ["TextSlice", "TextSize", "TextSplit", "TextSearch"])


def codecs(tmp):
    groups = [
        ("ENCODE", "CodecReplay.encoders", 1 + 256 * 3 + 9),
        ("DECODE", "CodecReplay.decoders", 128 + 64 * 2 + 28),
        ("UTF8", "CodecReplay.utf8", 1 + 256 + 12 * 10 * 2 + 8),
        ("TOUTF8", "Utf8SQL.encode", 16),
        ("BYTEPOINTS", "CodecReplay.points", 256 + 12),
        ("STRPOINTS", "CodecReplay.points", 16),
        ("CHR", "CodePoints.single", 19),
        ("ARRAY", "CodePoints.observe", 2 + 20**2),
    ]
    grouped_replay(tmp, "codecs", groups, ["CodecReplay"])


def safe_boundaries(tmp):
    def replay(package_args, test):
        return _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-eval", *package_args,
             test, "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"]).stdout

    messages = replay(["--lib"], "functions::lean::replay_message_boundaries")
    evaluations = replay(["--test", "safe_boundaries"], "replay_safe")
    examples = []
    for source, tag, function, count in (
        (messages, "MARK", "inspect", 10 * 7),
        (evaluations, "UNARY", "unary", 5),
        (evaluations, "BINARY", "binary", 5**2),
    ):
        cases = re.findall(rf"\b{tag} (example : {function} .+)", source)
        if len(cases) != count or len({c.partition(" = ")[0] for c in cases}) != count:
            sys.exit(f"Incomplete SAFE replay for {tag}")
        examples.extend(cases)
    src = tmp / "SafeExamples.lean"
    src.write_text(
        "import SafeBoundary\nopen SafeBoundary\n" + "\n".join(examples) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} message and SQL and SQLX SAFE cases")


def conditionals(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-eval", "--test", "lean_conditionals",
         "replay_conditionals", "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"])
    cases = re.findall(r"\bCHOICE (example : observed .+)", result.stdout)
    if len(cases) != 5**3 or len({c.partition(" = ")[0] for c in cases}) != len(cases):
        sys.exit("Incomplete conditional evaluation replay")
    zeros = re.findall(r"\bZERO (example : zeroResults .+)", result.stdout)
    if len(zeros) != 4 + 4 + 6:
        sys.exit("Incomplete zero conversion replay")
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "logic::lean::replay_choices", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    pairs = re.findall(r"\bBOOLCASE (example : Checked .+)", result.stdout)
    if len(pairs) != 7 or len({c.split()[3] for c in pairs}) != len(pairs):
        sys.exit("Incomplete conditional formula replay")
    src = tmp / "ConditionalExamples.lean"
    src.write_text(
        "import ConditionalFormula\nopen ConditionalEval ConditionalFormula\n"
        + "\n".join(cases + zeros + pairs) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(cases)} SQL and SQLX conditional triples, {len(zeros)} zero cases and "
          f"{len(pairs)} pairs of solver formulas")


def search_predicates(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-eval", "--test", "lean_search",
         "replay_search", "--", "--ignored", "--exact", "--nocapture", "--test-threads=1"])
    cases = re.findall(r"\bSEARCH (example : observed .+)", result.stdout)
    if len(cases) != 5**3 or len({c.partition(" = ")[0] for c in cases}) != len(cases):
        sys.exit("Incomplete membership and range replay")
    for tag in ("LIST", "ARRAY", "QUERY"):
        rows = re.findall(rf"\bEVAL{tag} (example : run .+)", result.stdout)
        if len(rows) != 2 * 4**2 or len({c.partition(" = ")[0] for c in rows}) != len(rows):
            sys.exit(f"Incomplete membership evaluation replay for {tag}")
        cases.extend(rows)
    src = tmp / "SearchExamples.lean"
    src.write_text(
        "import SearchPredicates\nopen SearchPredicates\n" + "\n".join(cases) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(cases)} SQL and SQLX membership and range cases")


def containment(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "search::lean::replay_containment", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    examples = re.findall(r"\bCOMPARE (example : differs .+)", result.stdout)
    if len(examples) != 7**2 * 2 * 3:
        sys.exit("Incomplete row comparison replay")
    checks = []
    for tag in ("SUBSQL", "SUBX"):
        for claim, expected in (("Included", 58), ("Separated", 32)):
            rows = re.findall(rf"\b{tag} (example : {claim} .+)", result.stdout)
            if len(rows) != expected:
                sys.exit(f"Incomplete containment replay for {tag} {claim}")
            examples.extend(rows)
            # Reuse the exact mode, query terms and witness data. The proof
            # is supplied here so the Rust emitter cannot pick a weaker check.
            for row in rows:
                args, sep, _ = row.removeprefix(f"example : {claim} ").partition(" := ")
                if not sep:
                    sys.exit(f"Malformed containment replay for {tag} {claim}")
                if claim == "Included":
                    checks.append(f"example : Included {args} := "
                                  "Directional.recheck_sound 4 _ _ _ (by decide +kernel)")
                else:
                    checks.append(f"example : Directional.Refuted {args} := "
                                  "Directional.separate_checked (by decide +kernel)")
    for claim in ("Stronger", "allowed"):
        rows = re.findall(rf"\bSTAGE (example : {claim} .+)", result.stdout)
        if len(rows) != 8:
            sys.exit(f"Incomplete stage replay for {claim}")
        examples.extend(rows)
    src = tmp / "ContainmentExamples.lean"
    src.write_text(
        "import ContainmentReplay\nimport ContainmentStages\nopen Containment\n"
        + "\n".join(examples) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} result comparisons and containment decisions")
    src = tmp / "ContainmentRecheck.lean"
    src.write_text("import ContainmentSteps\nopen Containment\n" + "\n".join(checks) + "\n",
                   encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean rechecked {len(checks)} SQL and SQLX containment decisions")


def arithmetic(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-prover", "--lib",
         "exact::lean::replay_exact", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    examples = []
    for tag, expected in {"POLY": 9**2 * 3 + 12, "SQLPOLY": 12, "XPOLY": 12}.items():
        rows = re.findall(rf"\b{tag} (example : Equivalent .+)", result.stdout)
        if len(rows) != expected:
            sys.exit(f"Incomplete exact arithmetic replay for {tag}")
        examples.extend(rows)
    src = tmp / "ArithmeticReplay.lean"
    src.write_text(
        "import ExactArithmetic\nopen ExactPoly\n" + "\n".join(examples) + "\n",
        encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean proved {len(examples)} exact arithmetic equivalences")


def verification(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-rewrite", "--lib",
         "rewrite::lean::replay_verification", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    # Include every pair of script structures, both directions for SQL and
    # SQLX, all planner labels, and six variants of each link in eight chains.
    counts = {
        "FOLD": 12, "STRUCT": 12**2, "SQLCHECK": 14 * 2, "XCHECK": 12 * 2,
        "STATUS": 4 * 2 * 2 * 5, "ATTACH": 5 * 4, "CHAIN": 1 + 8 * 6**2,
    }
    examples = []
    for tag, expected in counts.items():
        rows = re.findall(rf"\b{tag} (example : .+)", result.stdout)
        if len(rows) != expected:
            sys.exit(f"Incomplete rewrite verification replay for {tag}")
        examples.extend(rows)
    src = tmp / "VerificationReplay.lean"
    src.write_text(
        "import RewriteGate\nimport RewriteChain\nopen RewriteEvidence RewriteChain\n"
        "def facts (pairs : List (Nat × Nat)) (x y : Nat) := pairs.contains (x,y)\n"
        "def result (same success independent proof : Bool) (p : Plan) :=\n"
        "  let s := verify same success independent proof p\n"
        "  (s, trusted s)\n"
        "def pipeline (steps : List Step) (direct : Bool) :=\n"
        "  let s := combine 0 steps direct\n"
        "  (finish 0 steps, s, steps.all Step.success && trusted s)\n"
        + "\n".join(examples) + "\n", encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(examples)} SQL and SQLX rewrite verification examples")


def scripts(tmp, files):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-sql", "--lib",
         "scripts::lean::replay_scripts", "--", "--ignored", "--exact",
         "--nocapture", "--test-threads=1"])
    cuts = re.findall(r"CUT (example : inspect .+)", result.stdout)
    # All strings of at most three classified tokens, then four nested cases.
    if len(cuts) != sum(7**n for n in range(4)) + 4 or len(set(cuts)) != len(cuts):
        sys.exit("Incomplete script delimiter replay")
    src = tmp / "CutReplay.lean"
    src.write_text(
        "import ScriptCut\nopen ScriptCut\n"
        "def inspect (xs : List Token) :=\n"
        "  ((scan .header zero xs, through .header xs),\n"
        "   (scan .untilEnd zero xs, through .untilEnd xs), simple false xs, simple true xs)\n"
        + "\n".join(cuts) + "\n", encoding="utf-8",
    )
    compile_module(src, tmp, [tmp])
    values = re.findall(r"VALUE (example : ScriptString.value .+)", result.stdout)
    # Four styles, four prefixes, fifteen bodies, with and without a closer.
    if len(values) != 4 * 4 * 15 * 2 or len(set(values)) != len(values):
        sys.exit("Incomplete script string replay")
    src = tmp / "ScriptStringReplay.lean"
    src.write_text("import ScriptString\n" + "\n".join(values) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    synthetic, tracked, masked = [
        re.findall(rf"\b{tag} (example : ScriptWalk.split .+)", result.stdout)
        for tag in ("TREE", "FILETREE", "MASKTREE")
    ]
    # Eight node kinds in five contexts, twelve edge cases, the same tracked
    # files as the fixture replay and every non-block section of valid SQLX.
    if len(synthetic) != 8 * 5 + 12 or len(tracked) != files:
        sys.exit("Incomplete script traversal replay")
    if not masked or re.findall(r"SCRIPT_SECTIONS (\d+)", result.stdout) != [str(len(masked))]:
        sys.exit("Incomplete masked SQLX script replay")
    src = tmp / "ScriptReplay.lean"
    src.write_text("import ScriptWalk\n" + "\n".join(synthetic + tracked + masked) + "\n",
                   encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(cuts)} script boundaries, {len(values)} script string values, "
          f"{len(synthetic)} synthetic scripts, "
          f"{len(tracked)} files and {len(masked)} masked SQLX sections")


def scanner(tmp):
    result = _run_cargo_test(["cargo", "test", "--locked", "-p", "kumosql-pipeline", "--test", "lean_scanner",
         "--", "--ignored", "--nocapture", "--test-threads=1"])
    groups = re.findall(r"GROUP (example : endPos .+)", result.stdout)
    scans = re.findall(r"SCAN (example : observe .+)", result.stdout)
    # Three choices of outer, inner and closing delimiters with four atoms.
    if len(groups) != 3**3 * 4 or len(set(groups)) != len(groups):
        sys.exit("Incomplete JavaScript group replay")
    if len(scans) != 9 * 5 + 6 + 4 + 3 or len(set(scans)) != len(scans):
        sys.exit("Incomplete SQLX scanner replay")
    arguments = re.findall(r"ARGUMENT (example : JsArguments.split .+)", result.stdout)
    if len(arguments) != 18 or len(set(arguments)) != 18:
        sys.exit("Incomplete JavaScript argument replay")
    src = tmp / "ScannerReplay.lean"
    src.write_text("import CommentTemplates\nimport JsArguments\nopen CommentTemplates JsGroup\n"
                   + "\n".join(groups + scans + arguments) + "\n", encoding="utf-8")
    compile_module(src, tmp, [tmp])
    print(f"Lean checked {len(groups)} JS groups, {len(arguments)} argument lists and {len(scans)} SQLX scans")


def active_customer_challenge(lean, tmp):
    """Weakening the #406 model must break its proofs or its examples.

    Like check_admission.challenge, this is a control on a Lean model, not a
    replay of Rust and not production proof coverage.
    """
    path = HERE / "lean-joins/ActiveCustomer.lean"
    source = path.read_text(encoding="utf-8")
    mutants = {
        # Drop `AND c.is_active` from ON, keeping the scoped contract.
        "unfiltered ON": ("sqlEq order c.id && activeTrue c", "sqlEq order c.id"),
        # Let a NULL is_active pass, in both ON and the contract scope.
        "NULL as active": ("c.isActive == some true", "c.isActive != some false"),
        # Scope the contract more widely than the ON filter.
        "mismatched scope": ("customers.filter activeTrue", "customers.filter fun c => c.isActive != some false"),
        # Check uniqueness among all rows, not only active rows.
        "unscoped contract": ("def scope (customers : List Customer) := customers.filter activeTrue",
                              "def scope (customers : List Customer) := customers"),
    }
    env = dict(os.environ, LEAN_PATH=str(tmp))
    env.pop("LEAN_SRC_PATH", None)
    def check_one(item):
        name, (old, new) = item
        if source.count(old) != 1:
            raise RuntimeError(f"Mutation {name!r} does not apply to {path.name}")
        result = subprocess.run(
            [lean, "-j1", "-DwarningAsError=true", "--stdin"], input=source.replace(old, new),
            cwd=path.parent, env=env, capture_output=True, encoding="utf-8", timeout=240,
        )
        if result.returncode != 1 or "error" not in result.stdout + result.stderr:
            raise RuntimeError(f"Lean accepted the {name} mutation of {path.name}")

    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        for fut in [pool.submit(check_one, item) for item in mutants.items()]:
            fut.result()
    _log(f"Lean rejected {len(mutants)} weakened active customer models")


def require_lean():
    global _LEAN_VERSION
    if not LEAN:
        sys.exit(f"Expected Lean {PIN} on PATH")
    version = subprocess.check_output([LEAN, "--version"], text=True).strip()
    if not version.startswith(f"Lean (version {PIN},"):
        sys.exit(f"Expected Lean {PIN} on PATH")
    _LEAN_VERSION = version


def check_rules(tmp, cache_dir=None):
    require_lean()
    sources = [HERE / "sql-foundations/behavior/Aggregates.lean",
               *sorted((HERE / "rule-research").glob("*.lean"))]
    build(sources, tmp, [tmp], cache_dir=cache_dir)
    prebuild_replay_tests([("kumosql-prover", False, ["lean_rule_boundaries"])])
    rule_boundaries(tmp)


def check(tmp, cache_dir=None):
    require_lean()
    # DarwinBridge imports a generated module. Use the experiment's pinned
    # generator, including its proof checks and premise deletion controls.
    sys.path.insert(0, str(HERE / "lean-foundation"))
    from replay import regenerate

    sys.path.insert(0, str(HERE / "proof-coverage"))
    import check_admission
    import check_kernel

    # Build the translator once so verify() and challenge() invoke the binary directly.
    check_admission.build_translator()
    with ThreadPoolExecutor(max_workers=min(3, _workers())) as pool:
        f_adm = pool.submit(check_admission.verify)
        f_ker = pool.submit(check_kernel.verify)
        f_dar = pool.submit(regenerate, Path(LEAN), tmp)
        for fut in (f_adm, f_ker, f_dar):
            fut.result()

    sources = sorted(HERE.rglob("*.lean"))
    special = [p for p in sources if p.parent.name == "prometheus" or p.stem == "PrometheusBridge"]
    main_keys = build(
        [p for p in sources if p not in special] + [tmp / "Darwin.lean"],
        tmp, [tmp], cache_dir=cache_dir,
    )
    # Prometheus and JoinTrial both define a module named Replay.
    other = tmp / "prometheus"
    other.mkdir()
    build(special, other, [other, tmp], cache_dir=cache_dir, external_keys=main_keys)
    _log(f"Checked {len(sources)} source files and generated Darwin.lean")

    # Negative controls: each internally parallelizes across available cores.
    check_admission.challenge(LEAN, tmp)
    check_kernel.challenge(LEAN, tmp)
    active_customer_challenge(LEAN, tmp)
    union_partition_challenge(LEAN, tmp)

    # Prebuild only the Rust test binaries that replays invoke, then run independent replays in parallel.
    prebuild_replay_tests()
    files = observations(tmp)
    replay_jobs = [
        lambda: scripts(tmp, files),
        lambda: verification(tmp),
        lambda: arithmetic(tmp),
        lambda: containment(tmp),
        lambda: ordered(tmp),
        lambda: search_predicates(tmp),
        lambda: conditionals(tmp),
        lambda: safe_boundaries(tmp),
        lambda: rule_boundaries(tmp),
        lambda: arrays(tmp),
        lambda: text_operations(tmp),
        lambda: codecs(tmp),
        lambda: predicates(tmp),
        lambda: schema_registry(tmp),
        lambda: physical_reads(tmp),
        lambda: read_tree(tmp),
        lambda: substitution(tmp),
        lambda: warehouse_text(tmp),
        lambda: bounded_posts(tmp),
        lambda: query_pages(tmp),
        lambda: closed_bags(tmp),
        lambda: closed_projections(tmp),
        lambda: closed_unions(tmp),
        lambda: closed_sources(tmp),
        lambda: closed_layout(tmp),
        lambda: closed_syntax(tmp),
        lambda: float_walk(tmp),
        lambda: deadlines(tmp),
        lambda: dynamic_disclosure(tmp),
        lambda: predicate_verdicts(tmp),
        lambda: partitions(tmp),
        lambda: targets(tmp),
        lambda: operators(tmp),
        lambda: literals(tmp),
        lambda: sentinels(tmp),
        lambda: scanner(tmp),
    ]
    with ThreadPoolExecutor(max_workers=_workers()) as pool:
        for fut in [pool.submit(job) for job in replay_jobs]:
            fut.result()


def _parse_args(argv):
    rule_boundaries_only = False
    cache_dir = None
    no_cache = False
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--rule-boundaries":
            rule_boundaries_only = True
        elif arg == "--no-cache":
            no_cache = True
        elif arg == "--cache-dir":
            if i + 1 >= len(argv):
                sys.exit("Usage: check_lean.py [--rule-boundaries] [--cache-dir DIR | --no-cache]")
            i += 1
            cache_dir = argv[i]
        else:
            sys.exit("Usage: check_lean.py [--rule-boundaries] [--cache-dir DIR | --no-cache]")
        i += 1
    if no_cache:
        cache_dir = None
    elif cache_dir is None:
        env_cache = os.environ.get("KUMOSQL_LEAN_CACHE", "").strip()
        cache_dir = env_cache or None
    return rule_boundaries_only, Path(cache_dir) if cache_dir else None


if __name__ == "__main__":
    rule_boundaries_only, cache_dir = _parse_args(sys.argv[1:])
    try:
        with TemporaryDirectory(prefix="kumosql-lean-") as directory:
            if rule_boundaries_only:
                check_rules(Path(directory), cache_dir=cache_dir)
            else:
                check(Path(directory), cache_dir=cache_dir)
    except RuntimeError as exc:
        sys.exit(str(exc))
