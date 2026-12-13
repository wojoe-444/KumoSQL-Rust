"""Check both schemas and compare the independent Rust example with installed Python."""

import json
import subprocess
import sys
from pathlib import Path

from jsonschema import Draft202012Validator

import kumosql

ROOT = Path(__file__).resolve().parents[1]


def load(name):
    return json.loads((ROOT / name).read_text(encoding="utf-8"))


def validator(name):
    schema = load(name)
    Draft202012Validator.check_schema(schema)
    return Draft202012Validator(schema)


def main():
    request = validator("request.schema.json")
    response = validator("response.schema.json")
    cases = load("tests/corpus.json")
    golden = load("tests/portable-v1.json")
    shared = [case for case in cases if case["input"]["operation"]["op"] in {"analyze", "format"}]
    assert [case["input"] for case in shared] == [case["input"] for case in golden]
    for case in cases:
        payload = case["input"]
        assert request.is_valid(payload) == (case["expect"] != "unsupported")
        text = json.dumps(payload, ensure_ascii=False)
        rust = subprocess.run(
            [sys.argv[1]], input=text.encode(), capture_output=True, check=True, timeout=60
        )
        assert not rust.stderr
        report = json.loads(rust.stdout)
        response.validate(report)
        if case in shared:
            assert report == golden[shared.index(case)]["output"]
        assert report == kumosql.request_json(text)
        if case["expect"] == "ok":
            assert report["status"] in ("ok", "partial")
        else:
            assert report["code"] == case["expect"]
    print(f"Rust and Python agree on {len(cases)} fixtures")


if __name__ == "__main__":
    main()
