"""Check the compiled C client against concurrent ctypes calls."""

import concurrent.futures
import json
from pathlib import Path
import subprocess
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "examples"))
from client import library, request

lib = library(sys.argv[1])
corpus = HERE.parents[2] / "crates/kumosql-protocol/tests/corpus.json"
cases = json.loads(corpus.read_text(encoding="utf-8"))
payloads = [json.dumps(case["input"], ensure_ascii=False).encode() for case in cases]
expected = []
for case, data in zip(cases, payloads):
    result = subprocess.run(
        [sys.argv[2]], input=data, capture_output=True, check=True, timeout=60
    )
    assert not result.stderr
    doc = json.loads(result.stdout)
    if case["expect"] == "ok":
        assert doc["status"] in {"ok", "partial"}
    else:
        assert doc["code"] == case["expect"]
    expected.append(doc)

golden = json.loads(corpus.with_name("portable-v1.json").read_text(encoding="utf-8"))
shared = [{"input": c["input"], "output": doc} for c, doc in zip(cases, expected)
          if c["input"]["operation"]["op"] in {"analyze", "format"}]
assert shared == golden
with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
    actual = list(pool.map(lambda payload: request(lib, payload), payloads * 4))
assert actual == expected * 4
print(f"{len(cases)} C calls and {len(actual)} concurrent ctypes calls agree")
