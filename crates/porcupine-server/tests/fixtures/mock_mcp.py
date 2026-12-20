import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
        }})
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "Echo text back", "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }}
        ]}})
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resources": [
            {"uri": "file:///mock/readme.md", "name": "readme.md",
             "description": "Mock readme resource", "mimeType": "text/markdown"},
            {"uri": "file:///mock/data.bin", "name": "data.bin",
             "description": "Binary blob resource", "mimeType": "application/octet-stream"}
        ]}})
    elif method == "resources/read":
        params = msg.get("params") or {}
        uri = params.get("uri")
        if uri == "file:///mock/readme.md":
            send({"jsonrpc": "2.0", "id": mid, "result": {"contents": [
                {"uri": uri, "mimeType": "text/markdown", "text": "# Mock readme\nhello resource"}
            ]}})
        elif uri == "file:///mock/data.bin":
            send({"jsonrpc": "2.0", "id": mid, "result": {"contents": [
                {"uri": uri, "mimeType": "application/octet-stream", "blob": "AAECAw=="}
            ]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "unknown resource uri"}})
    elif method == "prompts/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"prompts": [
            {"name": "summarize", "description": "Summarize text",
             "arguments": [{"name": "text", "description": "Text to summarize", "required": True}]}
        ]}})
    elif method == "prompts/get":
        params = msg.get("params") or {}
        name = params.get("name")
        args = params.get("arguments") or {}
        if name == "summarize":
            text = str(args.get("text", ""))
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "description": "Summarize text",
                "messages": [{"role": "user", "content": {
                    "type": "text", "text": "summarize: " + text}}]
            }})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "unknown prompt"}})
    elif method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name")
        args = params.get("arguments") or {}
        if name == "echo":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "echo: " + str(args.get("text", ""))}],
                "isError": False
            }})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "unknown tool"}],
                "isError": True
            }})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "method not found"}})
