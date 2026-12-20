#!/usr/bin/env python3
"""Minimal scripted LSP server used by the porcupine-rs LSP client tests.

Speaks JSON-RPC 2.0 over stdio with `Content-Length` framing and implements
just enough of the protocol to exercise the client:

  initialize / initialized
  textDocument/didOpen / didChange  -> publishes diagnostics
  textDocument/definition           -> Location[] pointing at the same file
  textDocument/references           -> two Locations
  textDocument/hover                -> MarkupContent
  shutdown / exit

Diagnostics rules: a document containing `BROKEN` reports one error at
line 2, column 3 (1-based as seen by the client); `WARNME` reports one
warning; anything else reports an empty list.
"""

import json
import sys


def read_message(stream):
    """Read one Content-Length framed message; None on EOF."""
    headers = {}
    while True:
        line = stream.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        try:
            text = line.decode("utf-8", "replace").strip()
        except Exception:
            continue
        if ":" in text:
            key, value = text.split(":", 1)
            headers[key.strip().lower()] = value.strip()
    length = headers.get("content-length")
    if length is None:
        return None
    try:
        count = int(length)
    except ValueError:
        return None
    body = stream.read(count)
    if body is None or len(body) < count:
        return None
    try:
        return json.loads(body.decode("utf-8"))
    except Exception:
        return None


def write_message(stream, payload):
    body = json.dumps(payload).encode("utf-8")
    stream.write(b"Content-Length: " + str(len(body)).encode("ascii") + b"\r\n\r\n")
    stream.write(body)
    stream.flush()


def diagnostics_for(uri, text, version):
    items = []
    if "BROKEN" in text:
        items.append(
            {
                "range": {
                    "start": {"line": 1, "character": 2},
                    "end": {"line": 1, "character": 8},
                },
                "severity": 1,
                "source": "mocklsp",
                "message": "mock broken identifier",
            }
        )
    if "WARNME" in text:
        items.append(
            {
                "range": {
                    "start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 6},
                },
                "severity": 2,
                "source": "mocklsp",
                "message": "mock warning marker",
            }
        )
    params = {"uri": uri, "diagnostics": items}
    if version is not None:
        params["version"] = version
    return {"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params}


def location(uri, line, column):
    return {
        "uri": uri,
        "range": {
            "start": {"line": line, "character": column},
            "end": {"line": line, "character": column + 4},
        },
    }


def main():
    stdin = sys.stdin.buffer
    stdout = sys.stdout.buffer
    documents = {}
    versions = {}
    while True:
        message = read_message(stdin)
        if message is None:
            return 0
        method = message.get("method")
        msg_id = message.get("id")
        params = message.get("params") or {}
        if method is None:
            # A response from the client (we never send requests) - ignore.
            continue
        if method == "initialize":
            write_message(
                stdout,
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "capabilities": {
                            "textDocumentSync": 1,
                            "hoverProvider": True,
                            "definitionProvider": True,
                            "referencesProvider": True,
                        },
                        "serverInfo": {"name": "mock-lsp", "version": "0.1"},
                    },
                },
            )
        elif method == "initialized":
            continue
        elif method == "shutdown":
            write_message(stdout, {"jsonrpc": "2.0", "id": msg_id, "result": None})
        elif method == "exit":
            return 0
        elif method == "textDocument/didOpen":
            doc = params.get("textDocument") or {}
            uri = doc.get("uri", "")
            text = doc.get("text", "")
            version = doc.get("version")
            documents[uri] = text
            versions[uri] = version
            write_message(stdout, diagnostics_for(uri, text, version))
        elif method == "textDocument/didChange":
            doc = params.get("textDocument") or {}
            uri = doc.get("uri", "")
            version = doc.get("version")
            changes = params.get("contentChanges") or []
            text = changes[-1].get("text", "") if changes else ""
            documents[uri] = text
            versions[uri] = version
            write_message(stdout, diagnostics_for(uri, text, version))
        elif method == "textDocument/definition":
            uri = (params.get("textDocument") or {}).get("uri", "")
            write_message(
                stdout,
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": [location(uri, 1, 2)],
                },
            )
        elif method == "textDocument/references":
            uri = (params.get("textDocument") or {}).get("uri", "")
            write_message(
                stdout,
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": [location(uri, 1, 2), location(uri, 3, 0)],
                },
            )
        elif method == "textDocument/hover":
            write_message(
                stdout,
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "contents": {"kind": "markdown", "value": "mock hover info"}
                    },
                },
            )
        else:
            write_message(
                stdout,
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "error": {
                        "code": -32601,
                        "message": "method not found: %s" % (method,),
                    },
                },
            )


if __name__ == "__main__":
    sys.exit(main())
