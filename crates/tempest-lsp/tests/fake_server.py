"""A stand-in language server for the tests: speaks the wire format and
does a few scripted things."""
import json
import sys

cancelled = []
documents = {}


def send(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()


def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        name, _, value = line.partition(b":")
        if name.lower() == b"content-length":
            length = int(value)
    return json.loads(sys.stdin.buffer.read(length))


sys.stderr.write("fake server starting\n")
sys.stderr.flush()
if "--refuse" in sys.argv:
    message = read()
    send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32603, "message": "no thanks"}})
    sys.exit(0)

while True:
    message = read()
    if message is None:
        break
    method, ident, params = message.get("method"), message.get("id"), message.get("params")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": ident, "result": {
            "capabilities": {"hoverProvider": True, "documentFormattingProvider": True},
            "root": params["rootUri"], "folder": params["workspaceFolders"][0]["name"]}})
    elif method == "initialized":
        send({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": "ready to go"}})
        # Ask the client something, as real servers do; it must answer.
        send({"jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
              "params": {"items": [{"section": "a"}, {"section": "b"}]}})
    elif method is None and ident == "cfg":
        send({"jsonrpc": "2.0", "method": "window/logMessage",
              "params": {"type": 3, "message": "configuration: " + json.dumps(message.get("result"))}})
    elif method == "textDocument/didOpen":
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
            "uri": params["textDocument"]["uri"],
            "diagnostics": [{"message": "seen " + params["textDocument"]["text"]}]}})
    elif method == "textDocument/didChange":
        documents[params["textDocument"]["uri"]] = params["contentChanges"][0]["text"]
    elif method == "textDocument/formatting":
        # "Formats" by upper-casing the first line of what it was last sent.
        text = documents.get(params["textDocument"]["uri"], "")
        first = text.split("\n")[0]
        send({"jsonrpc": "2.0", "id": ident, "result": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": len(first)}},
            "newText": first.upper()}]})
    elif method == "test/echo":
        send({"jsonrpc": "2.0", "id": ident, "result": params})
    elif method == "test/fail":
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32000, "message": "it failed"}})
    elif method == "test/slow":
        pass
    elif method == "$/cancelRequest":
        cancelled.append(params["id"])
    elif method == "test/cancelled":
        send({"jsonrpc": "2.0", "id": ident, "result": cancelled})
    elif method == "test/crash":
        sys.exit(3)
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": ident, "result": None})
    elif method == "exit":
        sys.exit(0)
