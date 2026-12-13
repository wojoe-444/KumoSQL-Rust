"""Smoke-test the packaged stdio transport. Pass the kumosql executable as argv[1]."""
import json
import subprocess
import sys
from pathlib import Path

orders = "file:///workspace/orders.sql"
mart = "file:///workspace/mart.sqlx"


def frame(method, params, request=None):
    msg = dict(jsonrpc="2.0", method=method, params=params)
    if request is not None:
        msg["id"] = request
    body = json.dumps(msg, ensure_ascii=False).encode()
    return b"Content-Length: %d\r\n\r\n" % len(body) + body


def doc(uri, **fields):
    return {"textDocument": dict(uri=uri, **fields)}


def pos(line, character):
    return {"line": line, "character": character}


def change(version, text, start, end):
    edit = dict(range=dict(start=pos(1, start), end=pos(1, end)), text=text)
    return frame("textDocument/didChange", dict(**doc(mart, version=version), contentChanges=[edit]))


def run():
    # A multi-byte token and a CRLF precede the error. The emoji occupies two UTF-16 units.
    messages = [
        frame("initialize", {"capabilities": {}}, 0),
        frame("initialized", {}),
        frame("textDocument/didOpen", doc(orders, version=1, languageId="sql", text="SELECT 1 AS id")),
        frame("textDocument/didOpen", doc(mart, version=1, languageId="sqlx",
                                         text="-- private\r\nSELECT ('雪😀'")),
        frame("textDocument/codeAction", {**doc(mart), "context": {"diagnostics": []},
              "range": {"start": pos(1, 13), "end": pos(1, 13)}}, 1),
        change(3, ") AS x FROM orders", 13, 13),
        change(2, ")", 0, 13),
        frame("textDocument/definition", {**doc(mart), "position": pos(1, 28)}, 2),
        frame("textDocument/formatting", {**doc(mart), "options": {"tabSize": 2, "insertSpaces": True}}, 3),
        change(4, ")", 13, 31),
        # Queue a request behind a large buffer to exercise cancellation during real I/O.
        frame("textDocument/didOpen", doc("file:///other.sql", version=1, languageId="sql",
                                         text="SELECT '" + "a"*500000 + "' AS x")),
        frame("textDocument/formatting", doc("file:///other.sql"), "cancel"),
        frame("$/cancelRequest", {"id": "cancel"}),
        frame("textDocument/didClose", doc(mart)),
        frame("textDocument/definition", {**doc(mart), "position": pos(1, 28)}, 4),
        frame("shutdown", None, 5),
        frame("exit", None),
    ]
    proc = subprocess.run([str(Path(sys.argv[1]).resolve()), "lsp"], input=b"".join(messages),
                          capture_output=True, timeout=45, check=True)
    assert not proc.stderr
    data = proc.stdout
    replies, reports = {}, []
    while data:
        header, data = data.split(b"\r\n\r\n", 1)
        n = int(header.removeprefix(b"Content-Length: "))
        message, data = json.loads(data[:n]), data[n:]
        assert message["jsonrpc"] == "2.0"
        if "id" in message:
            replies[message["id"]] = message
        else:
            assert message["method"] == "textDocument/publishDiagnostics"
            assert "private" not in str(message)
            if message["params"]["uri"] == mart:
                reports.append(message["params"])
    assert replies[0]["result"]["capabilities"]["positionEncoding"] == "utf-16"
    assert [d.get("version") for d in reports] == [1, 3, 4, None], reports
    assert reports[0]["diagnostics"][0]["code"] == "parse_error"
    change_doc = replies[1]["result"][0]["edit"]["documentChanges"][0]
    assert change_doc["textDocument"] == doc(mart, version=1)["textDocument"]
    assert change_doc["edits"] == [{"range": {"start": pos(1, 13), "end": pos(1, 13)}, "newText": ")"}]
    assert replies[2]["result"]["uri"] == orders, replies[2]
    assert "orders" in replies[3]["result"][0]["newText"]
    assert replies[3]["result"][0]["range"]["end"] == pos(1, 31)
    assert not reports[-1]["diagnostics"]
    assert replies[4]["error"]["code"] == -32602
    assert replies["cancel"]["error"]["code"] == -32800
    assert replies[5]["result"] is None
    print("LSP lifecycle, Unicode, stale edits, definition, quick fix, formatting and cancellation passed")


if __name__ == "__main__":
    run()
