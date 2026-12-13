"""Exercise the installed extension with the same fixtures as the Rust host."""

import json
from pathlib import Path

import kumosql

ROOT = Path(__file__).resolve().parents[3]
CASES = ROOT / "crates" / "kumosql-protocol" / "tests" / "corpus.json"


def test_inline_requests():
    for case in json.loads(CASES.read_text(encoding="utf-8")):
        response = kumosql.request_json(json.dumps(case["input"], ensure_ascii=False))
        assert response["version"] == 1
        if case["expect"] == "ok":
            assert response["status"] in {"ok", "partial"}
            assert isinstance(response["report"], dict)
        else:
            assert response == {"version": 1, "status": "error", "code": case["expect"]}
        assert "private_marker" not in json.dumps(response)


def test_shared_reports():
    golden = CASES.with_name("portable-v1.json")
    for case in json.loads(golden.read_text(encoding="utf-8")):
        assert kumosql.request_json(json.dumps(case["input"], ensure_ascii=False)) == case["output"]
    assert kumosql.request_json('{"version":2,"operation":{"op":"format","sql":"select 1"}}')["code"] == "unsupported_version"


def test_lone_surrogates_are_error_data():
    request = '{"version":1,"operation":{"op":"format","sql":"\ud800"}}'
    assert kumosql.request_json(request) == {
        "version": 1, "status": "error", "code": "invalid_request"
    }
    oversized = "\ud800" * (kumosql._native.MAX_REQUEST_BYTES // 3 + 1)
    assert kumosql.request_json(oversized)["code"] == "too_large"


def test_size_limit_counts_utf8_bytes():
    limit = kumosql._native.MAX_REQUEST_BYTES
    assert kumosql.request_json(" " * limit)["code"] == "invalid_request"
    for request in (" " * (limit + 1), "é" * (limit // 2 + 1)):
        assert kumosql.request_json(request)["code"] == "too_large"
